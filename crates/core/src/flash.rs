use crate::device::{DeviceSnapshot, Fastboot};
use crate::error::{CoreError, Result};
use crate::models::{DeviceProfile, FlashOptions, PipelineStage, VerificationReport};
use crate::progress::{CoreEvent, EventSink, LogLevel, emit, log};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct PlannedStep {
    pub description: String,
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
                                    std::path::Path::new(text.as_ref())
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
        vec!["set_active".into(), "a".into()],
        Duration::from_secs(30),
    );

    if options.wipe_data {
        for partition in ["userdata", "metadata"] {
            push_command(
                &mut steps,
                &format!("Erase {partition}"),
                vec!["erase".into(), partition.into()],
                Duration::from_secs(120),
            );
        }
    }

    let slots: &[&str] = if options.flash_both_slots {
        &["a", "b"]
    } else {
        &["a"]
    };

    for partition in profile.boot_partitions {
        for slot in slots {
            push_flash(
                &mut steps,
                extract_dir,
                partition,
                &format!("{partition}_{slot}"),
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
            options.disable_avb,
            false,
        );
    }

    push_command(
        &mut steps,
        "Reboot into userspace fastboot (fastbootd)",
        vec!["reboot".into(), "fastboot".into()],
        Duration::from_secs(30),
    );
    steps.push(PlannedStep {
        description: "Wait for the same device to reappear in fastbootd".into(),
        kind: PlannedStepKind::WaitForMode {
            userspace_fastboot: true,
        },
    });

    for partition in profile.firmware_partitions {
        for slot in slots {
            push_flash(
                &mut steps,
                extract_dir,
                partition,
                &format!("{partition}_{slot}"),
                false,
                false,
            );
        }
    }

    let super_empty = extract_dir.join(profile.super_empty_file_name);
    push_command(
        &mut steps,
        "Reset dynamic super partition layout",
        vec!["wipe-super".into(), super_empty.into_os_string()],
        Duration::from_secs(120),
    );

    // This intentionally mirrors the upstream Pong script: even when the expert both-slots
    // option is selected, logical images are flashed only to slot A.
    for partition in profile.logical_partitions {
        push_flash(
            &mut steps,
            extract_dir,
            partition,
            &format!("{partition}_a"),
            false,
            true,
        );
    }

    for partition in profile.vbmeta_partitions {
        push_flash(
            &mut steps,
            extract_dir,
            partition,
            &format!("{partition}_a"),
            options.disable_avb,
            false,
        );
    }

    let mut warnings = vec![
        "Do not disconnect the phone or close the app while flashing is running.".to_string(),
        "Once flashing starts, cancellation is disabled because interrupting a write can leave the device partially flashed.".to_string(),
    ];
    if options.flash_both_slots {
        warnings.push(
            "Both-slots mode mirrors the upstream script: boot, vbmeta, and firmware images are written to A and B; logical images are still written only to slot A."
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
    emit(&sink, CoreEvent::Stage(PipelineStage::DevicePreflight));
    let initial = match fastboot
        .wait_for_device(
            false,
            Some(expected_serial),
            Duration::from_secs(2),
            sink.clone(),
        )
        .await
    {
        Ok(snapshot) => snapshot,
        Err(_) => {
            // The confirmed device may already be in fastbootd. Normalize it back to bootloader mode.
            fastboot_wait_in_either_mode(&fastboot, expected_serial, &sink)
                .await
                .map_err(|error| {
                    CoreError::Device(format!(
                        "confirmed device {expected_serial} is unavailable; refusing to flash a replacement device: {error}"
                    ))
                })?
        }
    };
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
            "Connected device {} reports product {}",
            initial.serial,
            initial.product.as_deref().unwrap_or("unknown")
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
                Duration::from_secs(60),
                sink.clone(),
            )
            .await?
            .validate_for_profile(&profile)?;
    }

    let plan = build_pong_plan(&report, &profile, options)?;
    let checkpoint_path = report.directory.join("flash-checkpoint.json");
    write_checkpoint(
        &checkpoint_path,
        FlashCheckpoint {
            status: "running".into(),
            current_step: 0,
            total_steps: plan.steps.len(),
            last_completed_step: None,
            error: None,
        },
    )?;

    emit(&sink, CoreEvent::Stage(PipelineStage::FlashingBootloader));
    let total = plan.steps.len();
    for (index, step) in plan.steps.iter().enumerate() {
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
            write_checkpoint(
                &checkpoint_path,
                FlashCheckpoint {
                    status: "aborted".into(),
                    current_step: index + 1,
                    total_steps: total,
                    last_completed_step: plan
                        .steps
                        .get(index.wrapping_sub(1))
                        .map(|step| step.description.clone()),
                    error: Some(reason.clone()),
                },
            )?;
            emit(&sink, CoreEvent::Stage(PipelineStage::Aborted));
            emit(
                &sink,
                CoreEvent::FlashAborted {
                    reason: reason.clone(),
                },
            );
            return Err(error);
        }

        write_checkpoint(
            &checkpoint_path,
            FlashCheckpoint {
                status: "running".into(),
                current_step: index + 1,
                total_steps: total,
                last_completed_step: Some(step.description.clone()),
                error: None,
            },
        )?;
        emit(
            &sink,
            CoreEvent::FlashStepFinished {
                index: index + 1,
                total,
                description: step.description.clone(),
            },
        );
        if matches!(
            step.kind,
            PlannedStepKind::WaitForMode {
                userspace_fastboot: true
            }
        ) {
            emit(&sink, CoreEvent::Stage(PipelineStage::FlashingLogical));
        }
    }

    write_checkpoint(
        &checkpoint_path,
        FlashCheckpoint {
            status: "success".into(),
            current_step: total,
            total_steps: total,
            last_completed_step: plan.steps.last().map(|step| step.description.clone()),
            error: None,
        },
    )?;
    emit(&sink, CoreEvent::Stage(PipelineStage::Success));
    emit(&sink, CoreEvent::FlashFinished);
    Ok(())
}

pub async fn reboot_system(fastboot: &Fastboot, sink: EventSink) -> Result<()> {
    fastboot
        .run_strict(["reboot"], Duration::from_secs(30), Some(sink))
        .await?;
    Ok(())
}

async fn fastboot_wait_in_either_mode(
    fastboot: &Fastboot,
    expected_serial: &str,
    sink: &EventSink,
) -> Result<DeviceSnapshot> {
    fastboot
        .wait_for_device(
            true,
            Some(expected_serial),
            Duration::from_secs(2),
            sink.clone(),
        )
        .await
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
            let mut scoped_args = vec![OsString::from("-s"), OsString::from(serial)];
            scoped_args.extend(args.iter().cloned());
            fastboot
                .run_strict(scoped_args, *timeout, Some(sink))
                .await?;
        }
        PlannedStepKind::WaitForMode { userspace_fastboot } => {
            if *userspace_fastboot {
                emit(&sink, CoreEvent::Stage(PipelineStage::WaitingForFastbootd));
            }
            fastboot
                .wait_for_device(
                    *userspace_fastboot,
                    Some(serial),
                    Duration::from_secs(90),
                    sink.clone(),
                )
                .await?
                .validate_for_profile(profile)?;
        }
    }
    Ok(())
}

fn validate_report_paths(report: &VerificationReport, profile: &DeviceProfile) -> Result<()> {
    let mut missing = Vec::new();
    for image in profile.required_images() {
        let path = report.directory.join(&image);
        let valid = report
            .files
            .iter()
            .any(|verified| verified.file_name == image)
            && path.is_file()
            && std::fs::metadata(&path)
                .map(|metadata| metadata.len() > 0)
                .unwrap_or(false);
        if !valid {
            missing.push(image);
        }
    }
    let super_empty = report.directory.join(profile.super_empty_file_name);
    if !super_empty.is_file() {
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
    args: Vec<OsString>,
    timeout: Duration,
) {
    steps.push(PlannedStep {
        description: description.to_string(),
        kind: PlannedStepKind::FastbootCommand { args, timeout },
    });
}

fn push_flash(
    steps: &mut Vec<PlannedStep>,
    extract_dir: &std::path::Path,
    image: &str,
    partition: &str,
    disable_avb: bool,
    large_image: bool,
) {
    let mut args = vec!["flash".into(), partition.into()];
    if disable_avb {
        args.push("--disable-verity".into());
        args.push("--disable-verification".into());
    }
    args.push(extract_dir.join(format!("{image}.img")).into_os_string());
    push_command(
        steps,
        &format!("Flash {partition} from {image}.img"),
        args,
        if large_image {
            Duration::from_secs(900)
        } else {
            Duration::from_secs(180)
        },
    );
}

fn write_checkpoint(path: &std::path::Path, checkpoint: FlashCheckpoint) -> Result<()> {
    std::fs::write(path, serde_json::to_string_pretty(&checkpoint)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::build_pong_plan;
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

    #[test]
    fn default_plan_matches_upstream_slot_a_scope() {
        let temp = tempfile::tempdir().unwrap();
        let profile = pong_profile();
        for image in profile.required_images() {
            std::fs::write(temp.path().join(image), b"x").unwrap();
        }
        std::fs::write(temp.path().join(profile.super_empty_file_name), b"super").unwrap();
        let mut valid_report = report();
        valid_report.directory = temp.path().to_path_buf();
        valid_report.files = profile
            .required_images()
            .into_iter()
            .map(|file_name| VerifiedImage {
                file_name,
                sha256: "unused-in-plan".into(),
                size: 1,
            })
            .collect();

        let plan = build_pong_plan(&valid_report, &profile, FlashOptions::default()).unwrap();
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
    fn expert_plan_mirrors_upstream_both_slots_and_avb_flags() {
        let temp = tempfile::tempdir().unwrap();
        let profile = pong_profile();
        for image in profile.required_images() {
            std::fs::write(temp.path().join(image), b"x").unwrap();
        }
        std::fs::write(temp.path().join(profile.super_empty_file_name), b"super").unwrap();
        let mut valid_report = report();
        valid_report.directory = temp.path().to_path_buf();
        valid_report.files = profile
            .required_images()
            .into_iter()
            .map(|file_name| VerifiedImage {
                file_name,
                sha256: "unused-in-plan".into(),
                size: 1,
            })
            .collect();
        let options = FlashOptions {
            wipe_data: false,
            flash_both_slots: true,
            disable_avb: true,
        };

        let plan = build_pong_plan(&valid_report, &profile, options).unwrap();
        assert_eq!(plan.steps.len(), 68);
        let descriptions = plan
            .steps
            .iter()
            .map(|step| step.description.as_str())
            .collect::<Vec<_>>();
        assert!(!descriptions.contains(&"Erase userdata"));
        assert!(descriptions.contains(&"Flash boot_b from boot.img"));
        assert!(descriptions.contains(&"Flash abl_b from abl.img"));
        assert!(descriptions.contains(&"Flash vbmeta_b from vbmeta.img"));
        assert!(!descriptions.contains(&"Flash system_b from system.img"));

        let vbmeta = plan
            .steps
            .iter()
            .find(|step| step.description == "Flash vbmeta_a from vbmeta.img")
            .unwrap();
        let crate::flash::PlannedStepKind::FastbootCommand { args, .. } = &vbmeta.kind else {
            panic!("vbmeta step must be a fastboot command");
        };
        let rendered = args
            .iter()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>();
        assert!(rendered.iter().any(|arg| arg == "--disable-verity"));
        assert!(rendered.iter().any(|arg| arg == "--disable-verification"));
    }
}
