use nothing_flasher_core::device::Fastboot;
use nothing_flasher_core::error::{CoreError, Result};
use nothing_flasher_core::flash::execute_flash_plan;
use nothing_flasher_core::models::{DeviceProfile, FlashOptions, VerificationReport, pong_profile};
use nothing_flasher_core::progress::{CoreEvent, EventSink, emit};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FlashJob {
    fastboot_path: PathBuf,
    report: VerificationReport,
    original_directory: PathBuf,
    expected_serial: String,
    options: FlashOptions,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum FlashWorkerMessage {
    Event(CoreEvent),
    Error(String),
}

pub async fn run_isolated_flash(
    fastboot_path: PathBuf,
    profile: DeviceProfile,
    report: VerificationReport,
    expected_serial: String,
    options: FlashOptions,
    sink: EventSink,
) -> Result<()> {
    let work_dir = create_flash_workdir(&report, &profile)?;
    let mut isolated_report = report.clone();
    isolated_report.directory = work_dir;
    let job = FlashJob {
        fastboot_path,
        report: isolated_report,
        original_directory: report.directory.clone(),
        expected_serial,
        options,
    };
    let job_path = report.directory.join("flash-job.json");
    if let Err(error) = std::fs::write(&job_path, serde_json::to_string_pretty(&job)?) {
        let _ = std::fs::remove_dir_all(&job.report.directory);
        return Err(error.into());
    }

    let executable = std::env::current_exe()?;
    let mut child = Command::new(executable)
        .arg("--flash-worker")
        .arg(&job_path)
        .process_group(0)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| CoreError::Flash("flash helper stdout was not piped".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| CoreError::Flash("flash helper stderr was not piped".into()))?;

    let event_sink = sink.clone();
    let stdout_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        let mut terminal_error = None;
        while let Ok(Some(line)) = lines.next_line().await {
            match serde_json::from_str::<FlashWorkerMessage>(&line) {
                Ok(FlashWorkerMessage::Event(event)) => emit(&event_sink, event),
                Ok(FlashWorkerMessage::Error(reason)) => terminal_error = Some(reason),
                Err(_) => emit(&event_sink, CoreEvent::FlashOutput { line }),
            }
        }
        terminal_error
    });
    let stderr_task = tokio::spawn(async move {
        let mut stderr = stderr;
        let mut output = String::new();
        let _ = stderr.read_to_string(&mut output).await;
        output
    });

    let status = child.wait().await?;
    let terminal_error = stdout_task.await?;
    let stderr_output = stderr_task.await?;

    if let Some(reason) = terminal_error {
        return Err(CoreError::Flash(reason));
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
    Ok(())
}

pub async fn flash_worker_main(job_path: PathBuf) -> Result<()> {
    let serialized = std::fs::read_to_string(&job_path)?;
    let job: FlashJob = serde_json::from_str(&serialized)?;
    let work_dir = job.report.directory.clone();
    let original_directory = job.original_directory.clone();
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    let writer = tokio::spawn(async move {
        while let Some(event) = event_rx.recv().await {
            write_message(&FlashWorkerMessage::Event(event));
        }
    });

    let result = execute_flash_plan(
        Fastboot::new(job.fastboot_path),
        pong_profile(),
        job.report,
        &job.expected_serial,
        job.options,
        event_tx.clone(),
    )
    .await;
    drop(event_tx);
    let _ = writer.await;

    let checkpoint = work_dir.join("flash-checkpoint.json");
    let checkpoint_exists = checkpoint.exists();
    let checkpoint_copied =
        std::fs::copy(checkpoint, original_directory.join("flash-checkpoint.json")).is_ok();
    if checkpoint_copied || !checkpoint_exists {
        let _ = std::fs::remove_dir_all(work_dir);
    }
    if let Err(error) = result {
        write_message(&FlashWorkerMessage::Error(error.to_string()));
    }
    Ok(())
}

fn create_flash_workdir(report: &VerificationReport, profile: &DeviceProfile) -> Result<PathBuf> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let work_root = report
        .directory
        .parent()
        .unwrap_or(report.directory.as_path());
    let work_dir = work_root.join(format!(".flash-work-{}-{timestamp}", std::process::id()));
    std::fs::create_dir_all(&work_dir)?;

    let mut file_names = profile.required_images();
    file_names.push(profile.super_empty_file_name.to_string());
    for file_name in file_names {
        let source = report.directory.join(&file_name);
        let destination = work_dir.join(&file_name);
        std::fs::hard_link(&source, &destination).map_err(|error| {
            CoreError::Flash(format!(
                "failed to isolate {} for flashing: {error}",
                source.display()
            ))
        })?;
    }
    Ok(work_dir)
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
    use nothing_flasher_core::models::{VerifiedImage, pong_profile};

    #[test]
    fn hardlinked_workdir_survives_source_image_removal() {
        let temp = tempfile::tempdir().unwrap();
        let profile = pong_profile();
        for image in profile.required_images() {
            std::fs::write(temp.path().join(image), b"image").unwrap();
        }
        std::fs::write(temp.path().join(profile.super_empty_file_name), b"super").unwrap();
        let report = nothing_flasher_core::models::VerificationReport {
            build: "test".into(),
            directory: temp.path().to_path_buf(),
            files: profile
                .required_images()
                .into_iter()
                .map(|file_name| VerifiedImage {
                    file_name,
                    sha256: "unused".into(),
                    size: 1,
                })
                .collect(),
        };

        let work_dir = create_flash_workdir(&report, &profile).unwrap();
        std::fs::remove_file(temp.path().join("boot.img")).unwrap();
        assert_eq!(std::fs::read(work_dir.join("boot.img")).unwrap(), b"image");
    }
}
