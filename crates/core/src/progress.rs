use crate::models::{FirmwareRelease, PipelineStage};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tokio::sync::mpsc::UnboundedSender;

pub type EventSink = UnboundedSender<CoreEvent>;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum CoreEvent {
    Log {
        level: LogLevel,
        message: String,
    },
    Stage(PipelineStage),
    CatalogLoaded {
        total: usize,
        complete: usize,
    },
    CatalogReleases {
        releases: Vec<FirmwareRelease>,
    },
    FirmwarePrepared {
        build: String,
        directory: PathBuf,
        image_count: usize,
    },
    PlanPreview {
        lines: Vec<String>,
        warnings: Vec<String>,
        plan_id: String,
    },
    DownloadBatchStarted {
        asset_count: usize,
        total_bytes: u64,
    },
    ExtractionBatchStarted {
        total_bytes: u64,
    },
    VerificationBatchStarted {
        file_count: usize,
        total_bytes: u64,
    },
    DownloadStarted {
        asset: String,
        total_bytes: u64,
    },
    DownloadProgress {
        asset: String,
        downloaded_bytes: u64,
        total_bytes: u64,
    },
    DownloadFinished {
        asset: String,
    },
    ExtractionStarted {
        archive: String,
        total_bytes: u64,
    },
    ExtractionProgress {
        archive: String,
        processed_bytes: u64,
        total_bytes: u64,
    },
    ExtractionFinished {
        archive: String,
    },
    VerificationStarted {
        file: String,
        total_bytes: u64,
    },
    VerificationProgress {
        file: String,
        processed_bytes: u64,
        total_bytes: u64,
    },
    VerificationFinished {
        file: String,
    },
    DeviceWaiting,
    DeviceConnected {
        serial: String,
        product: Option<String>,
        userspace_fastboot: bool,
        validation_error: Option<String>,
    },
    DeviceDisconnected,
    FlashStepStarted {
        index: usize,
        total: usize,
        description: String,
    },
    FlashStepFinished {
        index: usize,
        total: usize,
        description: String,
    },
    FlashOutput {
        line: String,
    },
    FlashFinished,
    FlashAborted {
        reason: String,
    },
    OperationFailed {
        reason: String,
    },
    Rebooted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogLevel {
    Info,
    Warning,
    Error,
}

pub fn emit(sink: &EventSink, event: CoreEvent) {
    let _ = sink.send(event);
}

pub fn log(sink: &EventSink, level: LogLevel, message: impl Into<String>) {
    emit(
        sink,
        CoreEvent::Log {
            level,
            message: message.into(),
        },
    );
}
