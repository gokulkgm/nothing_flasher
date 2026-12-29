use crate::error::{CoreError, Result};
use crate::models::{FirmwareRelease, ReleaseAsset};
use crate::progress::{CoreEvent, EventSink, LogLevel, emit, log};
use futures_util::{StreamExt, stream};
use reqwest::header::RANGE;
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

const PARALLEL_DOWNLOADS: usize = 2;
const EXTRACT_SPACE_MARGIN: u64 = 64 * 1024 * 1024;

pub struct DownloadManager {
    http: reqwest::Client,
}

impl Default for DownloadManager {
    fn default() -> Self {
        Self::new()
    }
}

impl DownloadManager {
    pub fn new() -> Self {
        Self {
            http: reqwest::Client::builder()
                .user_agent("nothing-flasher/0.1")
                .build()
                .expect("reqwest client builder must build"),
        }
    }

    pub async fn download_release_assets(
        &self,
        release: &FirmwareRelease,
        destination: impl AsRef<Path>,
        reclaimable_extraction_bytes: u64,
        sink: EventSink,
    ) -> Result<Vec<PathBuf>> {
        let destination = destination.as_ref();
        std::fs::create_dir_all(destination)?;
        let mut assets = release.downloadable_assets();
        assets.sort_by_key(|asset| match asset.kind() {
            crate::models::AssetKind::HashManifest => 0,
            crate::models::AssetKind::BootArchive => 1,
            crate::models::AssetKind::FirmwareArchive => 2,
            crate::models::AssetKind::LogicalArchiveSingle => 3,
            crate::models::AssetKind::LogicalArchivePart(index) => 4 + index,
            _ => u32::MAX,
        });

        let compressed_total: u64 = assets.iter().map(|asset| asset.size).sum();
        let conservative_required =
            conservative_space_requirement(&assets, destination, reclaimable_extraction_bytes);
        let available = fs2::available_space(destination)?;
        if available < conservative_required {
            return Err(CoreError::Download(format!(
                "insufficient disk space: need at least {:.1} GiB free for download and extraction, have {:.1} GiB",
                conservative_required as f64 / 1024.0 / 1024.0 / 1024.0,
                available as f64 / 1024.0 / 1024.0 / 1024.0
            )));
        }

        emit(
            &sink,
            CoreEvent::Stage(crate::models::PipelineStage::Downloading),
        );
        emit(
            &sink,
            CoreEvent::DownloadBatchStarted {
                asset_count: assets.len(),
                total_bytes: compressed_total,
            },
        );
        log(
            &sink,
            LogLevel::Info,
            format!(
                "Downloading {} assets ({:.2} GiB compressed)",
                assets.len(),
                compressed_total as f64 / 1_000_000_000.0
            ),
        );

        let results = stream::iter(assets.into_iter().map(|asset| {
            let destination = destination.to_path_buf();
            let sink = sink.clone();
            async move { self.download_asset(asset, &destination, sink).await }
        }))
        .buffer_unordered(PARALLEL_DOWNLOADS)
        .collect::<Vec<_>>()
        .await;

        let mut paths = Vec::new();
        for result in results {
            paths.push(result?);
        }
        Ok(paths)
    }

    pub async fn download_file(
        &self,
        name: &str,
        url: &str,
        destination: impl AsRef<Path>,
        expected_size: Option<u64>,
        sink: EventSink,
    ) -> Result<PathBuf> {
        let asset = ReleaseAsset {
            name: name.to_string(),
            size: expected_size.unwrap_or(0),
            download_url: url.to_string(),
        };
        self.download_asset_with_size(&asset, destination.as_ref(), expected_size, sink)
            .await
    }

    async fn download_asset(
        &self,
        asset: &ReleaseAsset,
        destination: &Path,
        sink: EventSink,
    ) -> Result<PathBuf> {
        self.download_asset_with_size(asset, destination, Some(asset.size), sink)
            .await
    }

    async fn download_asset_with_size(
        &self,
        asset: &ReleaseAsset,
        destination: &Path,
        expected_size: Option<u64>,
        sink: EventSink,
    ) -> Result<PathBuf> {
        validate_file_name(&asset.name)?;
        std::fs::create_dir_all(destination)?;
        let final_path = destination.join(&asset.name);
        let part_path = destination.join(format!("{}.part", asset.name));

        if let Some(expected) = expected_size {
            if final_path.exists() && std::fs::metadata(&final_path)?.len() == expected {
                log(
                    &sink,
                    LogLevel::Info,
                    format!("{} already downloaded; reusing it", asset.name),
                );
                return Ok(final_path);
            }
        } else if final_path.exists() {
            return Ok(final_path);
        }

        let mut resume_from = std::fs::metadata(&part_path)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        if let Some(expected) = expected_size
            && resume_from >= expected
        {
            std::fs::remove_file(&part_path).ok();
            resume_from = 0;
        }

        emit(
            &sink,
            CoreEvent::DownloadStarted {
                asset: asset.name.clone(),
                total_bytes: expected_size.unwrap_or(0),
            },
        );

        let mut request = self.http.get(&asset.download_url);
        if resume_from > 0 {
            request = request.header(RANGE, format!("bytes={resume_from}-"));
        }
        let response = request.send().await.map_err(CoreError::Http)?;
        let status = response.status();
        if !status.is_success() {
            return Err(CoreError::Download(format!(
                "{} failed with HTTP {status}",
                asset.name
            )));
        }

        let append = resume_from > 0 && status == reqwest::StatusCode::PARTIAL_CONTENT;
        if resume_from > 0 && !append {
            log(
                &sink,
                LogLevel::Warning,
                format!("Server did not honor resume for {}; restarting", asset.name),
            );
        }
        let mut downloaded = if append { resume_from } else { 0 };
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(append)
            .truncate(!append)
            .open(&part_path)
            .await?;

        let mut byte_stream = response.bytes_stream();
        while let Some(chunk) = byte_stream.next().await {
            let chunk = chunk.map_err(CoreError::Http)?;
            file.write_all(&chunk).await?;
            downloaded += chunk.len() as u64;
            emit(
                &sink,
                CoreEvent::DownloadProgress {
                    asset: asset.name.clone(),
                    downloaded_bytes: downloaded,
                    total_bytes: expected_size.unwrap_or(0),
                },
            );
        }
        file.flush().await?;
        drop(file);

        if let Some(expected) = expected_size {
            let actual = std::fs::metadata(&part_path)?.len();
            if actual != expected {
                return Err(CoreError::Download(format!(
                    "{} size mismatch: expected {expected} bytes, got {actual}",
                    asset.name
                )));
            }
        }

        std::fs::rename(&part_path, &final_path)?;
        emit(
            &sink,
            CoreEvent::DownloadFinished {
                asset: asset.name.clone(),
            },
        );
        Ok(final_path)
    }
}

fn conservative_space_requirement(
    assets: &[&ReleaseAsset],
    destination: &Path,
    reclaimable_extraction_bytes: u64,
) -> u64 {
    let compressed_total: u64 = assets.iter().map(|asset| asset.size).sum();
    let already_cached = assets.iter().fold(0_u64, |total, asset| {
        let path = destination.join(&asset.name);
        match std::fs::metadata(path) {
            Ok(metadata) if metadata.is_file() && metadata.len() == asset.size => {
                total.saturating_add(asset.size)
            }
            _ => total,
        }
    });
    let download_increment = compressed_total.saturating_sub(already_cached);
    let extraction_increment =
        compressed_total.saturating_sub(reclaimable_extraction_bytes.min(compressed_total));
    download_increment
        .saturating_add(extraction_increment)
        .saturating_add(EXTRACT_SPACE_MARGIN)
}

fn validate_file_name(name: &str) -> Result<()> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name == "." || name == ".." {
        return Err(CoreError::Download(format!(
            "unsafe download file name: {name}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{EXTRACT_SPACE_MARGIN, conservative_space_requirement, validate_file_name};
    use crate::models::ReleaseAsset;

    #[test]
    fn rejects_unsafe_names() {
        assert!(validate_file_name("../x").is_err());
        assert!(validate_file_name("a/b").is_err());
        assert!(validate_file_name("a\\b").is_err());
        assert!(validate_file_name("ok.tar.zst.001").is_ok());
    }

    #[test]
    fn cached_archives_and_reclaimable_images_reduce_space_requirement() {
        let temp = tempfile::tempdir().unwrap();
        let asset = ReleaseAsset {
            name: "firmware.tar.zst".into(),
            size: 100,
            download_url: "https://example.invalid/firmware.tar.zst".into(),
        };
        let assets = vec![&asset];
        assert_eq!(
            conservative_space_requirement(&assets, temp.path(), 0),
            200 + EXTRACT_SPACE_MARGIN
        );

        std::fs::write(temp.path().join(&asset.name), vec![0_u8; 100]).unwrap();
        assert_eq!(
            conservative_space_requirement(&assets, temp.path(), 0),
            100 + EXTRACT_SPACE_MARGIN
        );
        assert_eq!(
            conservative_space_requirement(&assets, temp.path(), 100),
            EXTRACT_SPACE_MARGIN
        );
    }
}
