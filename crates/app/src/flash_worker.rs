use nothing_flasher_core::device::Fastboot;
use nothing_flasher_core::error::{CoreError, Result};
use nothing_flasher_core::flash::execute_flash_plan;
use nothing_flasher_core::models::{FlashOptions, VerificationReport, pong_profile};
use nothing_flasher_core::progress::{CoreEvent, EventSink, emit};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::PathBuf;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FlashJob {
    fastboot_path: PathBuf,
    report: VerificationReport,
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
    report: VerificationReport,
    expected_serial: String,
    options: FlashOptions,
    sink: EventSink,
) -> Result<()> {
    let job = FlashJob {
        fastboot_path,
        report: report.clone(),
        expected_serial,
        options,
    };
    let job_path = report.directory.join("flash-job.json");
    std::fs::write(&job_path, serde_json::to_string_pretty(&job)?)?;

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

    if let Err(error) = result {
        write_message(&FlashWorkerMessage::Error(error.to_string()));
    }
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
