use std::path::PathBuf;
use thiserror::Error;

pub type Result<T> = std::result::Result<T, CoreError>;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("catalog error: {0}")]
    Catalog(String),
    #[error("download error: {0}")]
    Download(String),
    #[error("archive error: {0}")]
    Archive(String),
    #[error("verification error: {0}")]
    Verification(String),
    #[error("checksum mismatch for {file}: expected {expected}, got {actual}")]
    ChecksumMismatch {
        file: String,
        expected: String,
        actual: String,
    },
    #[error("missing required partition images: {0}")]
    MissingImages(String),
    #[error("unexpected partition images in extraction directory: {0}")]
    UnexpectedImages(String),
    #[error("platform-tools error: {0}")]
    PlatformTools(String),
    #[error("device error: {0}")]
    Device(String),
    #[error("fastboot command failed ({command}): {output}")]
    Fastboot { command: String, output: String },
    #[error("invalid flashing state: {0}")]
    InvalidState(String),
    #[error("another operation holds the device lock: {0}")]
    Busy(String),
    #[error("flash error: {0}")]
    Flash(String),
    #[error("unsafe archive entry: {0}")]
    UnsafeArchiveEntry(String),
    #[error("path is not a file: {0}")]
    NotAFile(PathBuf),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("task join error: {0}")]
    Join(#[from] tokio::task::JoinError),
}
