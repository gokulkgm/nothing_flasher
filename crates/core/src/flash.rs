use crate::device::{DeviceSnapshot, Fastboot};
use crate::error::{CoreError, Result};
use crate::lock::{LockMode, acquire_flash_lock};
use crate::models::{DeviceProfile, FlashOptions, PipelineStage, VerificationReport};
use crate::power::WakeLock;
use crate::progress::{CoreEvent, EventSink, LogLevel, emit, log};
use crate::verify::verify_report_files;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct PlannedStep {
    pub description: String,
    pub stage: PipelineStage,
    pub verify_mode: Option<bool>,
    pub kind: PlannedStepKind,
}

#[derive(Clone, Debug)]
pub enum PlannedStepKind {
    FastbootCommand {
        args: Vec<OsString>,
        timeout: Duration,
    },
    WaitForMode {
        userspace_fastboot: bool,
    },
}

#[derive(Clone, Debug)]
pub struct FlashPlan {
    pub steps: Vec<PlannedStep>,
    pub warnings: Vec<String>,
}

impl FlashPlan {
    pub fn preview_lines(&self) -> Vec<String> {
        self.steps
            .iter()
            .enumerate()
            .map(|(index, step)| {
                let base = format!("{}. {}", index + 1, step.description);
                match &step.kind {
                    PlannedStepKind::FastbootCommand { args, .. } => {
                        let rendered = args
                            .iter()
                            .map(|arg| {
                                let text = arg.to_string_lossy();
                                if text.ends_with(".img") {
                                    Path::new(text.as_ref())
                                        .file_name()
                                        .map(|name| name.to_string_lossy().to_string())
                                        .unwrap_or_else(|| text.to_string())
                                } else {
                                    text.to_string()
                                }
                            })
                            .collect::<Vec<_>>()
                            .join(" ");
                        format!("{base} — fastboot -s <connected-serial> {rendered}")
                    }
                    PlannedStepKind::WaitForMode { .. } => base,
                }
            })
            .collect()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct FlashCheckpoint {
    status: String,
    current_step: usize,
    total_steps: usize,
    last_completed_step: Option<String>,
    error: Option<String>,
    serial: String,
    build: String,
    options: FlashOptions,
    updated_at_unix: u64,
}

pub fn plan_fingerprint(
    report: &VerificationReport,
    profile: &DeviceProfile,
    options: FlashOptions,
) -> Result<String> {
    let mut files: Vec<(String, String, u64)> = report
        .files
        .iter()
        .map(|image| {
            (
                image.file_name.clone(),
                image.sha256.to_ascii_lowercase(),
                image.size,
            )
        })
        .collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let canonical = (
        &report.build,
        profile.codename,
        options.wipe_data,
        options.flash_both_slots,
        options.disable_avb,
        profile.super_empty_sha256.to_ascii_lowercase(),
        files,
    );
    let bytes = serde_json::to_vec(&canonical)?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

pub fn build_pong_plan(
    report: &VerificationReport,
    profile: &DeviceProfile,
    options: FlashOptions,
) -> Result<FlashPlan> {
    validate_report_paths(report, profile)?;
    let extract_dir = &report.directory;
    let mut steps = Vec::new();

    push_command(
        &mut steps,
        "Set active slot to A",
        PipelineStage::FlashingBootloader,
        None,
        vec!["set_active".into(), "a".into()],
        Duration::from_secs(30),
    );

    if options.wipe_data {
        for partition in ["userdata", "metadata"] {
            push_command(
                &mut steps,
                &format!("Erase {partition}"),
                PipelineStage::FlashingBootloader,
                None,
                vec!["erase".into(), partition.into()],
                Duration::from_secs(180),
            );
        }
    }

    let slots: &[&str] = if options.flash_both_slots {
        &["a", "b"]
    } else {
        &["a"]
    };

    for slot in slots {
        for partition in profile.boot_partitions {
            push_flash(
                &mut steps,
                extract_dir,
                partition,
                &format!("{partition}_{slot}"),
                PipelineStage::FlashingBootloader,
                None,
                false,
                false,
            );
        }
    }

    for slot in slots {
        push_flash(
            &mut steps,
            extract_dir,
            "vbmeta",
            &format!("vbmeta_{slot}"),
            PipelineStage::FlashingBootloader,
            None,
            options.disable_avb,
            false,
        );
    }

    push_command(
        &mut steps,
        "Reboot into userspace fastboot (fastbootd)",
        PipelineStage::WaitingForFastbootd,
        None,
        vec!["reboot".into(), "fastboot".into()],
        Duration::from_secs(60),
    );
    steps.push(PlannedStep {
        description: "Wait for the same device to reappear in fastbootd".into(),
        stage: PipelineStage::WaitingForFastbootd,
        verify_mode: None,
        kind: PlannedStepKind::WaitForMode {
            userspace_fastboot: true,
        },
    });

    for slot in slots {
        for partition in profile.firmware_partitions {
            push_flash(
                &mut steps,
                extract_dir,
                partition,
                &format!("{partition}_{slot}"),
                PipelineStage::FlashingFirmware,
                None,
                false,
                false,
            );
        }
    }

    let super_empty = extract_dir.join(profile.super_empty_file_name);
    push_command(
        &mut steps,
        "Reset dynamic super partition layout",
        PipelineStage::FlashingFirmware,
        Some(true),
        vec!["wipe-super".into(), super_empty.into_os_string()],
        Duration::from_secs(300),
    );

    for (index, partition) in profile.logical_partitions.iter().enumerate() {
        push_flash(
            &mut steps,
            extract_dir,
            partition,
            &format!("{partition}_a"),
            PipelineStage::FlashingLogical,
            if index == 0 { Some(true) } else { None },
            false,
            true,
        );
    }

    for (index, partition) in profile.vbmeta_partitions.iter().enumerate() {
        push_flash(
            &mut steps,
            extract_dir,
            partition,
            &format!("{partition}_a"),
            PipelineStage::FlashingLogical,
            if index == 0 { Some(true) } else { None },
            options.disable_avb,
            false,
        );
    }

    let mut warnings = vec![
        "Do not disconnect the phone while flashing is running. Interruption during bootloader or firmware writes can brick the device."
            .to_string(),
        "Once flashing starts, cancellation is disabled because interrupting a write can leave the device partially flashed."
            .to_string(),
    ];
    if options.flash_both_slots {
        warnings.push(
            "Both-slots mode writes boot and vbmeta images for slot A then slot B, and firmware images for slot A before slot B, but still writes logical images only to slot A. A failure during slot B writes can leave slot A complete and slot B mixed."
                .to_string(),
        );
    }
    if options.disable_avb {
        warnings.push(
            "Android Verified Boot will be disabled; the bootloader cannot safely be relocked afterward."
                .to_string(),
        );
    }
    if options.wipe_data {
        warnings.push("Userdata and metadata will be erased.".to_string());
    }

    Ok(FlashPlan { steps, warnings })
}

pub async fn execute_flash_plan(
    fastboot: Fastboot,
    profile: DeviceProfile,
    report: VerificationReport,
    expected_serial: &str,
    options: FlashOptions,
    sink: EventSink,
) -> Result<()> {
    let checkpoint_path = report.directory.join("flash-checkpoint.json");
    let lock_root = report
        .directory
        .parent()
        .unwrap_or(report.directory.as_path())
        .to_path_buf();
    execute_flash_plan_at(
        fastboot,
        profile,
        report,
        expected_serial,
        options,
        FlashIoPaths {
            checkpoint_path,
            lock_root,
        },
        sink,
    )
    .await
}

#[derive(Clone, Debug)]
pub struct FlashIoPaths {
    pub checkpoint_path: PathBuf,
    pub lock_root: PathBuf,
}

pub async fn execute_flash_plan_at(
    fastboot: Fastboot,
    profile: DeviceProfile,
    report: VerificationReport,
    expected_serial: &str,
    options: FlashOptions,
    io: FlashIoPaths,
    sink: EventSink,
) -> Result<()> {
    let checkpoint_path = io.checkpoint_path;
    emit(&sink, CoreEvent::Stage(PipelineStage::DevicePreflight));
    let _flash_lock = acquire_flash_lock(&io.lock_root, LockMode::Exclusive)?;
    let _wake_lock = WakeLock::new();
    let _signal_guards = SignalGuards::install(&sink);

    let plan = build_pong_plan(&report, &profile, options)?;
    let total = plan.steps.len();
    write_checkpoint_best_effort(
        &checkpoint_path,
        make_checkpoint(
            "running",
            0,
            total,
            None,
            None,
            expected_serial,
            &report,
            options,
        ),
        &sink,
    );

    let preflight: Result<DeviceSnapshot> = async {
        verify_report_files(&report, &profile, sink.clone()).await?;

        let initial = wait_for_expected_device(
            &fastboot,
            expected_serial,
            &profile,
            Duration::from_secs(15),
        )
        .await
        .map_err(|error| {
            CoreError::Device(format!(
                "confirmed device {expected_serial} is unavailable; refusing to flash a replacement device ({error})"
            ))
        })?;
        if initial.serial != expected_serial {
            return Err(CoreError::Device(format!(
                "confirmed device {expected_serial} was replaced by {}; refusing to flash",
                initial.serial
            )));
        }
        initial.validate_for_profile(&profile)?;
        log(
            &sink,
            LogLevel::Info,
            format!(
                "Connected device {} reports product {} (current slot: {})",
                initial.serial,
                initial.product.as_deref().unwrap_or("unknown"),
                initial.current_slot.as_deref().unwrap_or("unknown")
            ),
        );

        if initial.userspace_fastboot {
            log(
                &sink,
                LogLevel::Info,
                "Device is in fastbootd; rebooting to bootloader before flashing",
            );
            fastboot
                .run_strict(
                    [
                        OsString::from("-s"),
                        OsString::from(&initial.serial),
                        OsString::from("reboot"),
                        OsString::from("bootloader"),
                    ],
                    Duration::from_secs(30),
                    Some(sink.clone()),
                )
                .await?;
            fastboot
                .wait_for_device(
                    false,
                    Some(&initial.serial),
                    &profile,
                    Duration::from_secs(90),
                    sink.clone(),
                )
                .await?;
        }
        Ok(initial)
    }
    .await;

    let initial = match preflight {
        Ok(ok) => ok,
        Err(error) => {
            write_checkpoint_best_effort(
                &checkpoint_path,
                make_checkpoint(
                    "aborted",
                    0,
                    total,
                    None,
                    Some(error.to_string()),
                    expected_serial,
                    &report,
                    options,
                ),
                &sink,
            );
            emit(&sink, CoreEvent::Stage(PipelineStage::Aborted));
            return Err(error);
        }
    };

    let mut current_stage = PipelineStage::FlashingBootloader;
    emit(&sink, CoreEvent::Stage(current_stage));
    for (index, step) in plan.steps.iter().enumerate() {
        if step.stage != current_stage {
            current_stage = step.stage;
            emit(&sink, CoreEvent::Stage(current_stage));
        }
        emit(
            &sink,
            CoreEvent::FlashStepStarted {
                index: index + 1,
                total,
                description: step.description.clone(),
            },
        );
        let result = execute_step(&fastboot, step, &initial.serial, &profile, sink.clone()).await;
        if let Err(error) = result {
            let reason = error.to_string();
            write_checkpoint_best_effort(
                &checkpoint_path,
                make_checkpoint(
                    "aborted",
                    index + 1,
                    total,
                    index
                        .checked_sub(1)
                        .and_then(|i| plan.steps.get(i))
                        .map(|step| step.description.clone()),
                    Some(reason),
                    expected_serial,
                    &report,
                    options,
                ),
                &sink,
            );
            emit(&sink, CoreEvent::Stage(PipelineStage::Aborted));
            return Err(error);
        }

        write_checkpoint_best_effort(
            &checkpoint_path,
            make_checkpoint(
                "running",
                index + 1,
                total,
                Some(step.description.clone()),
                None,
                expected_serial,
                &report,
                options,
            ),
            &sink,
        );
        emit(
            &sink,
            CoreEvent::FlashStepFinished {
                index: index + 1,
                total,
                description: step.description.clone(),
            },
        );
    }

    write_checkpoint_best_effort(
        &checkpoint_path,
        make_checkpoint(
            "success",
            total,
            total,
            plan.steps.last().map(|step| step.description.clone()),
            None,
            expected_serial,
            &report,
            options,
        ),
        &sink,
    );
    emit(&sink, CoreEvent::Stage(PipelineStage::Success));
    emit(&sink, CoreEvent::FlashFinished);
    Ok(())
}

pub async fn reboot_system(
    fastboot: &Fastboot,
    serial: &str,
    profile: &DeviceProfile,
    sink: EventSink,
) -> Result<()> {
    let snapshot = fastboot.snapshot().await?;
    if snapshot.serial != serial {
        return Err(CoreError::Device(format!(
            "refusing to reboot serial {serial}: connected device is {}",
            snapshot.serial
        )));
    }
    snapshot.validate_for_profile(profile)?;
    fastboot
        .run_strict(
            ["-s", serial, "reboot"],
            Duration::from_secs(30),
            Some(sink),
        )
        .await?;
    Ok(())
}

async fn wait_for_expected_device(
    fastboot: &Fastboot,
    expected_serial: &str,
    profile: &DeviceProfile,
    timeout: Duration,
) -> Result<DeviceSnapshot> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let last_error = match fastboot.snapshot().await {
            Ok(snapshot) if snapshot.serial == expected_serial => {
                snapshot.validate_for_profile(profile)?;
                return Ok(snapshot);
            }
            Ok(snapshot) => {
                return Err(CoreError::Device(format!(
                    "connected device serial {} does not match confirmed serial {expected_serial}",
                    snapshot.serial
                )));
            }
            Err(error) => error.to_string(),
        };
        if tokio::time::Instant::now() >= deadline {
            return Err(CoreError::Device(last_error));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn execute_step(
    fastboot: &Fastboot,
    step: &PlannedStep,
    serial: &str,
    profile: &DeviceProfile,
    sink: EventSink,
) -> Result<()> {
    match &step.kind {
        PlannedStepKind::FastbootCommand { args, timeout } => {
            if let Some(expected_userspace) = step.verify_mode {
                let snapshot = fastboot.snapshot().await?;
                if snapshot.serial != serial {
                    return Err(CoreError::Device(format!(
                        "expected device {serial}, found {}; aborting",
                        snapshot.serial
                    )));
                }
                if snapshot.userspace_fastboot != expected_userspace {
                    return Err(CoreError::Device(format!(
                        "device {serial} is in unexpected fastboot mode (userspace={}); aborting",
                        snapshot.userspace_fastboot
                    )));
                }
                snapshot.validate_for_profile(profile)?;
            }

            let mut scoped_args = vec![OsString::from("-s"), OsString::from(serial)];
            scoped_args.extend(args.iter().cloned());
            fastboot
                .run_strict(scoped_args, *timeout, Some(sink))
                .await?;

            if args
                .first()
                .is_some_and(|arg| arg.as_os_str() == "set_active")
                && let Some(target_slot) = args.get(1)
            {
                let current = fastboot.getvar("current-slot", Some(serial)).await?;
                let normalized = current
                    .as_deref()
                    .map(|value| value.trim_start_matches('_'))
                    .unwrap_or("");
                if normalized != target_slot.to_string_lossy() {
                    return Err(CoreError::Device(format!(
                        "set_active {} did not take effect (device reports current-slot: {})",
                        target_slot.to_string_lossy(),
                        current.as_deref().unwrap_or("unknown")
                    )));
                }
            }
            Ok(())
        }
        PlannedStepKind::WaitForMode { userspace_fastboot } => {
            fastboot
                .wait_for_device(
                    *userspace_fastboot,
                    Some(serial),
                    profile,
                    Duration::from_secs(90),
                    sink,
                )
                .await?;
            Ok(())
        }
    }
}

fn validate_report_paths(report: &VerificationReport, profile: &DeviceProfile) -> Result<()> {
    let required = profile.required_images();
    let required_set = required.iter().collect::<std::collections::BTreeSet<_>>();
    let mut by_name = BTreeMap::new();
    for verified in &report.files {
        if by_name
            .insert(verified.file_name.as_str(), verified)
            .is_some()
        {
            return Err(CoreError::InvalidState(format!(
                "verification report lists {} more than once",
                verified.file_name
            )));
        }
    }

    let mut missing = Vec::new();
    for image in &required {
        let Some(verified) = by_name.get(image.as_str()) else {
            missing.push(image.clone());
            continue;
        };
        let path = report.directory.join(image);
        let valid = path.is_file()
            && std::fs::metadata(&path)
                .map(|metadata| metadata.len() > 0 && metadata.len() == verified.size)
                .unwrap_or(false);
        if !valid {
            missing.push(image.clone());
        }
    }
    if report.files.len() != required_set.len() {
        for verified in &report.files {
            if !required_set.contains(&verified.file_name) {
                missing.push(format!("unexpected report entry {}", verified.file_name));
            }
        }
    }
    let super_empty = report.directory.join(profile.super_empty_file_name);
    if !super_empty.is_file()
        || std::fs::metadata(&super_empty)
            .map(|metadata| metadata.len() == 0)
            .unwrap_or(true)
    {
        missing.push(profile.super_empty_file_name.to_string());
    }
    if !missing.is_empty() {
        return Err(CoreError::MissingImages(missing.join(", ")));
    }
    Ok(())
}

fn push_command(
    steps: &mut Vec<PlannedStep>,
    description: &str,
    stage: PipelineStage,
    verify_mode: Option<bool>,
    args: Vec<OsString>,
    timeout: Duration,
) {
    steps.push(PlannedStep {
        description: description.to_string(),
        stage,
        verify_mode,
        kind: PlannedStepKind::FastbootCommand { args, timeout },
    });
}

#[allow(clippy::too_many_arguments)]
fn push_flash(
    steps: &mut Vec<PlannedStep>,
    extract_dir: &Path,
    image: &str,
    partition: &str,
    stage: PipelineStage,
    verify_mode: Option<bool>,
    disable_avb: bool,
    large_image: bool,
) {
    let mut args = Vec::new();
    if disable_avb {
        args.push("--disable-verity".into());
        args.push("--disable-verification".into());
    }
    args.push("flash".into());
    args.push(partition.into());
    args.push(extract_dir.join(format!("{image}.img")).into_os_string());
    push_command(
        steps,
        &format!("Flash {partition} from {image}.img"),
        stage,
        verify_mode,
        args,
        if large_image {
            Duration::from_secs(1800)
        } else {
            Duration::from_secs(600)
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn make_checkpoint(
    status: &str,
    current_step: usize,
    total_steps: usize,
    last_completed_step: Option<String>,
    error: Option<String>,
    serial: &str,
    report: &VerificationReport,
    options: FlashOptions,
) -> FlashCheckpoint {
    FlashCheckpoint {
        status: status.to_string(),
        current_step,
        total_steps,
        last_completed_step,
        error,
        serial: serial.to_string(),
        build: report.build.clone(),
        options,
        updated_at_unix: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    }
}

fn write_checkpoint_best_effort(path: &Path, checkpoint: FlashCheckpoint, sink: &EventSink) {
    if let Err(error) = write_checkpoint_atomic(path, &checkpoint) {
        log(
            sink,
            LogLevel::Warning,
            format!(
                "Could not write flash checkpoint {}: {error}. Flash state is unaffected; continuing.",
                path.display()
            ),
        );
    }
}

fn write_checkpoint_atomic(path: &Path, checkpoint: &FlashCheckpoint) -> Result<()> {
    let tmp_path = match path.file_name() {
        Some(name) => path.with_file_name(format!("{}.tmp", name.to_string_lossy())),
        None => {
            return Err(CoreError::Io(std::io::Error::other(
                "invalid checkpoint path",
            )));
        }
    };
    let write_result = (|| -> Result<()> {
        let mut file = std::fs::File::create(&tmp_path)?;
        let serialized = serde_json::to_string_pretty(&checkpoint)?;
        file.write_all(serialized.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(error);
    }
    Ok(())
}

struct SignalGuards {
    handles: Vec<tokio::task::JoinHandle<()>>,
}

impl SignalGuards {
    #[cfg(unix)]
    fn install(sink: &EventSink) -> Self {
        use tokio::signal::unix::{SignalKind, signal};
        let mut handles = Vec::new();
        for (kind, label) in [
            (SignalKind::interrupt(), "SIGINT"),
            (SignalKind::terminate(), "SIGTERM"),
            (SignalKind::hangup(), "SIGHUP"),
            (SignalKind::quit(), "SIGQUIT"),
        ] {
            if let Ok(mut stream) = signal(kind) {
                let sink = sink.clone();
                handles.push(tokio::spawn(async move {
                    while stream.recv().await.is_some() {
                        log(
                            &sink,
                            LogLevel::Warning,
                            format!(
                                "Ignoring {label} while flash is running to protect the device"
                            ),
                        );
                    }
                }));
            }
        }
        Self { handles }
    }

    #[cfg(not(unix))]
    fn install(_sink: &EventSink) -> Self {
        Self {
            handles: Vec::new(),
        }
    }
}

impl Drop for SignalGuards {
    fn drop(&mut self) {
        for handle in &self.handles {
            handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{build_pong_plan, plan_fingerprint};
    use crate::models::{FlashOptions, VerificationReport, VerifiedImage, pong_profile};
    use std::path::PathBuf;

    fn report() -> VerificationReport {
        VerificationReport {
            build: "test".into(),
            directory: PathBuf::from("/does/not/exist"),
            files: vec![VerifiedImage {
                file_name: "boot.img".into(),
                sha256: "x".into(),
                size: 1,
            }],
        }
    }

    #[test]
    fn invalid_report_is_rejected() {
        assert!(build_pong_plan(&report(), &pong_profile(), FlashOptions::default()).is_err());
    }

    fn valid_report(temp: &tempfile::TempDir) -> VerificationReport {
        let profile = pong_profile();
        for image in profile.required_images() {
            std::fs::write(temp.path().join(image), b"x").unwrap();
        }
        std::fs::write(temp.path().join(profile.super_empty_file_name), b"super").unwrap();
        VerificationReport {
            build: "Pong_test".into(),
            directory: temp.path().to_path_buf(),
            files: profile
                .required_images()
                .into_iter()
                .map(|file_name| VerifiedImage {
                    file_name,
                    sha256: "unused-in-plan".into(),
                    size: 1,
                })
                .collect(),
        }
    }

    #[test]
    fn default_plan_matches_upstream_slot_a_scope() {
        let temp = tempfile::tempdir().unwrap();
        let plan = build_pong_plan(
            &valid_report(&temp),
            &pong_profile(),
            FlashOptions::default(),
        )
        .unwrap();
        assert_eq!(plan.steps.len(), 42);
        let descriptions = plan
            .steps
            .iter()
            .map(|step| step.description.as_str())
            .collect::<Vec<_>>();
        assert_eq!(descriptions[0], "Set active slot to A");
        assert!(descriptions.contains(&"Erase userdata"));
        assert!(descriptions.contains(&"Flash boot_a from boot.img"));
        assert!(!descriptions.contains(&"Flash boot_b from boot.img"));
        assert!(descriptions.contains(&"Flash system_a from system.img"));
        assert!(!descriptions.contains(&"Flash system_b from system.img"));
    }

    #[test]
    fn expert_plan_flashes_slot_a_completely_before_slot_b_and_places_flags_globally() {
        let temp = tempfile::tempdir().unwrap();
        let profile = pong_profile();
        let options = FlashOptions {
            wipe_data: false,
            flash_both_slots: true,
            disable_avb: true,
        };
        let plan = build_pong_plan(&valid_report(&temp), &profile, options).unwrap();
        assert_eq!(plan.steps.len(), 68);
        let descriptions = plan
            .steps
            .iter()
            .map(|step| step.description.as_str())
            .collect::<Vec<_>>();
        assert!(!descriptions.contains(&"Erase userdata"));
        let pos = |needle: &str| descriptions.iter().position(|d| *d == needle).unwrap();
        assert!(pos("Flash recovery_a from recovery.img") < pos("Flash boot_b from boot.img"));
        assert!(pos("Flash vbmeta_a from vbmeta.img") < pos("Flash vbmeta_b from vbmeta.img"));
        assert!(pos("Flash xbl_ramdump_a from xbl_ramdump.img") < pos("Flash abl_b from abl.img"));
        assert!(!descriptions.contains(&"Flash system_b from system.img"));

        let wipe_super = plan
            .steps
            .iter()
            .find(|s| s.description == "Reset dynamic super partition layout")
            .unwrap();
        assert_eq!(wipe_super.verify_mode, Some(true));

        for name in [
            "Flash vbmeta_a from vbmeta.img",
            "Flash vbmeta_system_a from vbmeta_system.img",
        ] {
            let vbmeta = plan.steps.iter().find(|s| s.description == name).unwrap();
            let super::PlannedStepKind::FastbootCommand { args, .. } = &vbmeta.kind else {
                panic!("vbmeta step must be a fastboot command");
            };
            let rendered = args
                .iter()
                .map(|arg| arg.to_string_lossy().to_string())
                .collect::<Vec<_>>();
            let flash_pos = rendered.iter().position(|a| a == "flash").unwrap();
            assert!(
                rendered
                    .iter()
                    .position(|a| a == "--disable-verity")
                    .unwrap()
                    < flash_pos
            );
            assert!(
                rendered
                    .iter()
                    .position(|a| a == "--disable-verification")
                    .unwrap()
                    < flash_pos
            );
        }
    }

    #[test]
    fn plan_fingerprint_changes_with_options_and_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let report = valid_report(&temp);
        let profile = pong_profile();
        let options = FlashOptions::default();
        let base = plan_fingerprint(&report, &profile, options).unwrap();

        let mut different_options = options;
        different_options.wipe_data = false;
        assert_ne!(
            base,
            plan_fingerprint(&report, &profile, different_options).unwrap()
        );

        let mut different_bytes = report.clone();
        different_bytes.files[0].sha256 = "ff".repeat(32);
        assert_ne!(
            base,
            plan_fingerprint(&different_bytes, &profile, options).unwrap()
        );

        let mut different_build = report.clone();
        different_build.build = "Pong_other".into();
        assert_ne!(
            base,
            plan_fingerprint(&different_build, &profile, options).unwrap()
        );
    }
}
