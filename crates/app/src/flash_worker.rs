use nothing_flasher_core::device::Fastboot;
use nothing_flasher_core::error::{CoreError, Result};
use nothing_flasher_core::flash::{FlashIoPaths, execute_flash_plan_at, plan_fingerprint};
use nothing_flasher_core::models::{
    DeviceProfile, FlashOptions, VerificationReport, profile_for_codename,
};
use nothing_flasher_core::progress::{CoreEvent, EventSink, emit};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

const HELPER_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);
const STDERR_CAPTURE_LIMIT: usize = 64 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FlashJob {
    fastboot_path: PathBuf,
    profile_codename: String,
    report: VerificationReport,
    original_directory: PathBuf,
    lock_root: PathBuf,
    expected_serial: String,
    options: FlashOptions,
    plan_fingerprint: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum FlashWorkerMessage {
    Event(CoreEvent),
    Error(String),
    Finished,
}

pub async fn run_isolated_flash(
    fastboot_path: PathBuf,
    profile: DeviceProfile,
    report: VerificationReport,
    expected_serial: String,
    options: FlashOptions,
    lock_root: PathBuf,
    sink: EventSink,
) -> Result<()> {
    let work_root = lock_root.join("flash-work");
    let work_dir = create_flash_workdir(&report, &profile, &work_root)?;
    let mut cleanup = WorkDirCleanup::new(work_dir.clone());

    let mut isolated_report = report.clone();
    isolated_report.directory = work_dir.clone();
    let job = FlashJob {
        fastboot_path,
        profile_codename: profile.codename.to_string(),
        plan_fingerprint: plan_fingerprint(&report, &profile, options)?,
        report: isolated_report,
        original_directory: report.directory.clone(),
        lock_root,
        expected_serial,
        options,
    };
    let job_path = work_dir.join("flash-job.json");
    write_job_atomic(&job_path, &job)?;

    let executable = std::env::current_exe()?;
    let mut child = Command::new(executable)
        .arg("--flash-worker")
        .arg(&job_path)
        .process_group(0)
        .kill_on_drop(false)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            CoreError::Flash(format!("failed to start isolated flash helper: {error}"))
        })?;

    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            let _ = child.kill().await;
            return Err(CoreError::Flash("flash helper stdout was not piped".into()));
        }
    };
    let stderr = match child.stderr.take() {
        Some(stderr) => stderr,
        None => {
            let _ = child.kill().await;
            return Err(CoreError::Flash("flash helper stderr was not piped".into()));
        }
    };

    let event_sink = sink.clone();
    let mut stdout_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        let mut outcome = StdoutOutcome::default();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => match serde_json::from_str::<FlashWorkerMessage>(&line) {
                    Ok(FlashWorkerMessage::Event(event)) => emit(&event_sink, event),
                    Ok(FlashWorkerMessage::Error(reason)) => {
                        if outcome.terminal_error.is_none() {
                            outcome.terminal_error = Some(reason);
                        }
                    }
                    Ok(FlashWorkerMessage::Finished) => outcome.saw_finished = true,
                    Err(_) => emit(&event_sink, CoreEvent::FlashOutput { line }),
                },
                Ok(None) => break,
                Err(error) => {
                    outcome.read_error = Some(error.to_string());
                    break;
                }
            }
        }
        outcome
    });
    let mut stderr_task = tokio::spawn(async move {
        let mut stderr = stderr;
        let mut captured = Vec::new();
        let mut buffer = [0_u8; 4096];
        loop {
            match stderr.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let remaining = STDERR_CAPTURE_LIMIT.saturating_sub(captured.len());
                    if remaining > 0 {
                        captured.extend_from_slice(&buffer[..read.min(remaining)]);
                    }
                }
            }
        }
        String::from_utf8_lossy(&captured).to_string()
    });

    let status = match tokio::time::timeout(HELPER_WATCHDOG_TIMEOUT, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(error)) => {
            let _ = child.kill().await;
            return Err(CoreError::Flash(format!(
                "failed waiting for flash helper: {error}"
            )));
        }
        Err(_) => {
            cleanup.armed = false;
            return Err(CoreError::Flash(
                "flash helper exceeded watchdog timeout; helper is left running under the flash lock and further flashes are blocked until it finishes"
                    .into(),
            ));
        }
    };

    let stdout_outcome = await_task(&mut stdout_task).await?;
    let stderr_output = match tokio::time::timeout(Duration::from_secs(30), &mut stderr_task).await
    {
        Ok(Ok(text)) => text,
        _ => {
            stderr_task.abort();
            String::new()
        }
    };

    if let Some(reason) = stdout_outcome.terminal_error {
        let detail = stderr_output.trim();
        if detail.is_empty() {
            return Err(CoreError::Flash(reason));
        }
        return Err(CoreError::Flash(format!("{reason}\n{detail}")));
    }
    if let Some(read_error) = stdout_outcome.read_error {
        return Err(CoreError::Flash(format!(
            "failed reading flash helper output: {read_error}"
        )));
    }
    if !status.success() {
        let detail = stderr_output.trim();
        if detail.is_empty() {
            return Err(CoreError::Flash(format!(
                "flash helper exited unexpectedly with {status}"
            )));
        }
        return Err(CoreError::Flash(format!(
            "flash helper exited unexpectedly with {status}: {detail}"
        )));
    }
    if !stdout_outcome.saw_finished {
        return Err(CoreError::Flash(
            "flash helper exited 0 without reporting flash completion; treating result as failed"
                .into(),
        ));
    }
    Ok(())
}

#[derive(Default)]
struct StdoutOutcome {
    terminal_error: Option<String>,
    saw_finished: bool,
    read_error: Option<String>,
}

async fn await_task<T>(handle: &mut tokio::task::JoinHandle<T>) -> Result<T> {
    tokio::time::timeout(Duration::from_secs(30), &mut *handle)
        .await
        .map_err(|_| CoreError::Flash("timed out draining flash helper output".into()))?
        .map_err(CoreError::Join)
}

pub async fn flash_worker_main(job_path: PathBuf) -> Result<()> {
    let serialized = std::fs::read_to_string(&job_path)?;
    let job: FlashJob = serde_json::from_str(&serialized)?;
    let profile = profile_for_codename(&job.profile_codename).ok_or_else(|| {
        CoreError::InvalidState(format!("unknown device profile '{}'", job.profile_codename))
    })?;
    if plan_fingerprint(&job.report, &profile, job.options)? != job.plan_fingerprint {
        return Err(CoreError::InvalidState(
            "flash job fingerprint does not match its options/report".into(),
        ));
    }

    let work_dir = job.report.directory.clone();
    let io_paths = FlashIoPaths {
        checkpoint_path: job.original_directory.join("flash-checkpoint.json"),
        lock_root: job.lock_root.clone(),
    };
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    let writer = tokio::spawn(async move {
        while let Some(event) = event_rx.recv().await {
            write_message(&FlashWorkerMessage::Event(event));
        }
    });

    let result = execute_flash_plan_at(
        Fastboot::new(job.fastboot_path),
        profile,
        job.report.clone(),
        &job.expected_serial,
        job.options,
        io_paths,
        event_tx.clone(),
    )
    .await;
    drop(event_tx);
    let _ = writer.await;

    let _ = std::fs::remove_dir_all(&work_dir);

    match result {
        Ok(()) => {
            write_message(&FlashWorkerMessage::Finished);
            Ok(())
        }
        Err(error) => {
            write_message(&FlashWorkerMessage::Error(error.to_string()));
            Err(error)
        }
    }
}

fn write_job_atomic(path: &Path, job: &FlashJob) -> Result<()> {
    let serialized = serde_json::to_string_pretty(job)?;
    let tmp = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(serialized.as_bytes())?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

struct WorkDirCleanup {
    path: PathBuf,
    armed: bool,
}

impl WorkDirCleanup {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }
}

impl Drop for WorkDirCleanup {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

fn create_flash_workdir(
    report: &VerificationReport,
    profile: &DeviceProfile,
    work_root: &Path,
) -> Result<PathBuf> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    std::fs::create_dir_all(work_root)?;
    let work_dir = work_root.join(format!(".flash-work-{}-{timestamp}", std::process::id()));
    std::fs::create_dir_all(&work_dir)?;
    set_private_permissions(&work_dir)?;

    let populate = || -> Result<()> {
        let mut file_names = profile.required_images();
        file_names.push(profile.super_empty_file_name.to_string());
        for file_name in file_names {
            let source = report.directory.join(&file_name);
            if !source.is_file() {
                return Err(CoreError::NotAFile(source));
            }
            let destination = work_dir.join(&file_name);
            std::fs::copy(&source, &destination).map_err(|error| {
                CoreError::Flash(format!(
                    "failed to isolate {} for flashing: {error}",
                    source.display()
                ))
            })?;
        }
        Ok(())
    };

    if let Err(error) = populate() {
        let _ = std::fs::remove_dir_all(&work_dir);
        return Err(error);
    }
    Ok(work_dir)
}

#[cfg(unix)]
fn set_private_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_private_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

fn write_message(message: &FlashWorkerMessage) {
    if let Ok(line) = serde_json::to_string(message) {
        let stdout = std::io::stdout();
        let mut stdout = stdout.lock();
        let _ = writeln!(stdout, "{line}");
        let _ = stdout.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::create_flash_workdir;
    use nothing_flasher_core::models::{VerificationReport, VerifiedImage, pong_profile};

    fn make_report(
        root: &std::path::Path,
        profile: &nothing_flasher_core::DeviceProfile,
    ) -> VerificationReport {
        for image in profile.required_images() {
            std::fs::write(root.join(&image), format!("bytes-{image}")).unwrap();
        }
        std::fs::write(root.join(profile.super_empty_file_name), b"super").unwrap();
        VerificationReport {
            build: "test".into(),
            directory: root.to_path_buf(),
            files: profile
                .required_images()
                .into_iter()
                .map(|file_name| VerifiedImage {
                    file_name,
                    sha256: "unused".into(),
                    size: 1,
                })
                .collect(),
        }
    }

    #[test]
    fn copied_workdir_survives_in_place_source_modification() {
        let temp = tempfile::tempdir().unwrap();
        let profile = pong_profile();
        let source_dir = temp.path().join("extracted");
        std::fs::create_dir_all(&source_dir).unwrap();
        let report = make_report(&source_dir, &profile);

        let work_dir = create_flash_workdir(&report, &profile, &temp.path().join("work")).unwrap();
        std::fs::write(source_dir.join("boot.img"), b"tampered-bytes").unwrap();
        std::fs::remove_file(source_dir.join("vendor.img")).unwrap();

        assert_eq!(
            std::fs::read(work_dir.join("boot.img")).unwrap(),
            b"bytes-boot.img"
        );
        assert_eq!(
            std::fs::read(work_dir.join("vendor.img")).unwrap(),
            b"bytes-vendor.img"
        );

        std::fs::remove_dir_all(&work_dir).unwrap();
    }

    #[test]
    fn workdir_failure_removes_partial_directory() {
        let temp = tempfile::tempdir().unwrap();
        let profile = pong_profile();
        let report = make_report(temp.path(), &profile);
        std::fs::remove_file(temp.path().join("modem.img")).unwrap();

        let work_root = temp.path().join("work");
        assert!(create_flash_workdir(&report, &profile, &work_root).is_err());
        let leftovers = std::fs::read_dir(&work_root)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".flash-work-"))
            .count();
        assert_eq!(leftovers, 0);
    }
}
