use crate::error::{CoreError, Result};
use crate::models::{AssetKind, FirmwareRelease, ReleaseAsset};
use crate::progress::{CoreEvent, EventSink, LogLevel, emit, log};
use crate::verify::sha256_file_sync;
use futures_util::{StreamExt, stream};
use reqwest::header::{CONTENT_RANGE, RANGE};
use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

const PARALLEL_DOWNLOADS: usize = 2;
const EXTRACT_SPACE_MARGIN: u64 = 256 * 1024 * 1024;
const UNCACHED_COMPRESSION_RATIO: u64 = 3;

#[derive(Clone, Debug, Default)]
pub struct FileDownloadOptions {
    pub expected_size: Option<u64>,
    pub expected_sha256: Option<String>,
    pub force_refresh: bool,
}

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
                .connect_timeout(Duration::from_secs(20))
                .read_timeout(Duration::from_secs(120))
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
        if release.asset(AssetKind::LogicalArchiveSingle).is_some() {
            assets.retain(|asset| !matches!(asset.kind(), AssetKind::LogicalArchivePart(_)));
        }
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
            async move {
                self.download_asset_with_size(
                    asset,
                    &destination,
                    &FileDownloadOptions::default(),
                    sink,
                )
                .await
            }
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
        options: FileDownloadOptions,
        sink: EventSink,
    ) -> Result<PathBuf> {
        let asset = ReleaseAsset {
            name: name.to_string(),
            size: options.expected_size.unwrap_or(0),
            download_url: url.to_string(),
        };
        self.download_asset_with_size(&asset, destination.as_ref(), &options, sink)
            .await
    }

    async fn download_asset_with_size(
        &self,
        asset: &ReleaseAsset,
        destination: &Path,
        options: &FileDownloadOptions,
        sink: EventSink,
    ) -> Result<PathBuf> {
        validate_file_name(&asset.name)?;
        std::fs::create_dir_all(destination)?;
        let final_path = destination.join(&asset.name);
        let part_path = destination.join(format!("{}.part", asset.name));
        let expected_size = options
            .expected_size
            .or_else(|| (asset.size > 0).then_some(asset.size));

        if !options.force_refresh && final_path.exists() {
            let existing_size = std::fs::metadata(&final_path)?.len();
            let size_ok = expected_size
                .map(|size| existing_size == size)
                .unwrap_or(true);
            if size_ok {
                let hash_ok = match &options.expected_sha256 {
                    Some(expected_hash) => {
                        sha256_file_sync(&final_path)?.eq_ignore_ascii_case(expected_hash)
                    }
                    None => true,
                };
                if hash_ok {
                    emit_cached_download(&sink, &asset.name, existing_size);
                    return Ok(final_path);
                }
            }
            log(
                &sink,
                LogLevel::Warning,
                format!(
                    "Cached {} failed size or hash check; downloading a fresh copy",
                    asset.name
                ),
            );
            std::fs::remove_file(&final_path)?;
        }

        emit(
            &sink,
            CoreEvent::DownloadStarted {
                asset: asset.name.clone(),
                total_bytes: expected_size.unwrap_or(0),
            },
        );

        let mut resume_from = std::fs::metadata(&part_path)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        if let Some(expected) = expected_size
            && resume_from >= expected
        {
            if resume_from == expected {
                let hash_ok = match &options.expected_sha256 {
                    Some(expected_hash) => {
                        sha256_file_sync(&part_path)?.eq_ignore_ascii_case(expected_hash)
                    }
                    None => true,
                };
                if hash_ok {
                    std::fs::rename(&part_path, &final_path)?;
                    emit(
                        &sink,
                        CoreEvent::DownloadFinished {
                            asset: asset.name.clone(),
                        },
                    );
                    return Ok(final_path);
                }
            }
            std::fs::remove_file(&part_path).ok();
            resume_from = 0;
        }

        let mut last_stream_error: Option<reqwest::Error> = None;
        for attempt in 0..3 {
            if resume_from > 0 {
                log(
                    &sink,
                    LogLevel::Info,
                    format!("Resuming {} at {} bytes", asset.name, resume_from),
                );
            }
            let mut request = self.http.get(&asset.download_url);
            if resume_from > 0 {
                request = request.header(RANGE, format!("bytes={resume_from}-"));
            }
            let response = request.send().await.map_err(CoreError::Http)?;
            let status = response.status();

            if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && resume_from > 0 {
                log(
                    &sink,
                    LogLevel::Warning,
                    format!(
                        "Server rejected resume range for {}; restarting",
                        asset.name
                    ),
                );
                std::fs::remove_file(&part_path).ok();
                resume_from = 0;
                continue;
            }
            if !status.is_success() {
                return Err(CoreError::Download(format!(
                    "{} failed with HTTP {status}",
                    asset.name
                )));
            }

            let mut append = resume_from > 0 && status == reqwest::StatusCode::PARTIAL_CONTENT;
            if append {
                let content_range = response
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|value| value.to_str().ok());
                if !valid_content_range(content_range, resume_from, expected_size) {
                    log(
                        &sink,
                        LogLevel::Warning,
                        format!(
                            "Server returned invalid Content-Range for {}; restarting from byte 0",
                            asset.name
                        ),
                    );
                    std::fs::remove_file(&part_path).ok();
                    resume_from = 0;
                    continue;
                }
            }
            if resume_from > 0 && !append {
                log(
                    &sink,
                    LogLevel::Warning,
                    format!("Server did not honor resume for {}; restarting", asset.name),
                );
            }
            if !append {
                resume_from = 0;
            }
            append = append && resume_from > 0;
            let mut downloaded = resume_from;
            let mut file = tokio::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .append(append)
                .truncate(!append)
                .open(&part_path)
                .await?;

            let mut byte_stream = response.bytes_stream();
            let mut last_progress = Instant::now() - Duration::from_secs(1);
            let mut failed = None;
            while let Some(chunk) = byte_stream.next().await {
                match chunk {
                    Ok(chunk) => {
                        file.write_all(&chunk).await?;
                        downloaded += chunk.len() as u64;
                        if last_progress.elapsed() >= Duration::from_millis(100) {
                            last_progress = Instant::now();
                            emit(
                                &sink,
                                CoreEvent::DownloadProgress {
                                    asset: asset.name.clone(),
                                    downloaded_bytes: downloaded,
                                    total_bytes: expected_size.unwrap_or(0),
                                },
                            );
                        }
                    }
                    Err(error) => {
                        failed = Some(error);
                        break;
                    }
                }
            }
            file.flush().await?;
            drop(file);

            if let Some(error) = failed {
                last_stream_error = Some(error);
                resume_from = std::fs::metadata(&part_path)
                    .map(|metadata| metadata.len())
                    .unwrap_or(0);
                if attempt < 2 {
                    log(
                        &sink,
                        LogLevel::Warning,
                        format!(
                            "Download stream for {} interrupted; resuming (attempt {})",
                            asset.name,
                            attempt + 2
                        ),
                    );
                    continue;
                }
            } else {
                last_stream_error = None;
                break;
            }
        }

        if let Some(error) = last_stream_error {
            return Err(CoreError::Http(error));
        }

        if let Some(expected) = expected_size {
            let actual = std::fs::metadata(&part_path)?.len();
            if actual != expected {
                let _ = std::fs::remove_file(&part_path);
                return Err(CoreError::Download(format!(
                    "{} size mismatch: expected {expected} bytes, got {actual}",
                    asset.name
                )));
            }
        }

        if let Some(expected_hash) = &options.expected_sha256 {
            let actual = sha256_file_sync(&part_path)?;
            if !actual.eq_ignore_ascii_case(expected_hash) {
                let _ = std::fs::remove_file(&part_path);
                return Err(CoreError::ChecksumMismatch {
                    file: asset.name.clone(),
                    expected: expected_hash.clone(),
                    actual,
                });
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

fn emit_cached_download(sink: &EventSink, asset_name: &str, size: u64) {
    emit(
        sink,
        CoreEvent::DownloadStarted {
            asset: asset_name.to_string(),
            total_bytes: size,
        },
    );
    emit(
        sink,
        CoreEvent::DownloadProgress {
            asset: asset_name.to_string(),
            downloaded_bytes: size,
            total_bytes: size,
        },
    );
    emit(
        sink,
        CoreEvent::DownloadFinished {
            asset: asset_name.to_string(),
        },
    );
}

fn parse_content_range(value: &str) -> Option<(u64, Option<u64>)> {
    let rest = value.trim().strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start = start.parse::<u64>().ok()?;
    let end = end.parse::<u64>().ok()?;
    if end < start {
        return None;
    }
    let total = if total.trim() == "*" {
        None
    } else {
        Some(total.trim().parse::<u64>().ok()?)
    };
    Some((start, total))
}

fn valid_content_range(value: Option<&str>, resume_from: u64, expected_size: Option<u64>) -> bool {
    let Some(raw) = value else {
        return false;
    };
    let Some((start, total)) = parse_content_range(raw) else {
        return false;
    };
    if start != resume_from {
        return false;
    }
    match (total, expected_size) {
        (Some(total), Some(expected)) => total == expected,
        _ => true,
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
    let uncompressed_estimate = estimate_uncompressed_total(assets, destination, compressed_total);
    let extraction_increment = uncompressed_estimate
        .saturating_sub(reclaimable_extraction_bytes.min(uncompressed_estimate));
    download_increment
        .saturating_add(extraction_increment)
        .saturating_add(EXTRACT_SPACE_MARGIN)
}

fn estimate_uncompressed_total(
    assets: &[&ReleaseAsset],
    destination: &Path,
    compressed_total: u64,
) -> u64 {
    let mut multipart_groups = BTreeSet::new();
    let mut handled_multipart = BTreeSet::new();
    let mut total = 0_u64;

    for asset in assets {
        if matches!(asset.kind(), AssetKind::LogicalArchivePart(_))
            && let Some((base, _)) = asset.name.rsplit_once('.')
        {
            multipart_groups.insert(base.to_string());
        }
    }

    let mut base_sizes: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
    for asset in assets {
        if let Some((base, _)) = asset.name.rsplit_once('.')
            && multipart_groups.contains(base)
        {
            *base_sizes.entry(base.to_string()).or_insert(0) += asset.size;
        }
    }

    for asset in assets {
        if let Some((base, _)) = asset.name.rsplit_once('.')
            && multipart_groups.contains(base)
        {
            if handled_multipart.contains(base) {
                continue;
            }
            handled_multipart.insert(base.to_string());
            let group_first = destination.join(format!("{base}.001"));
            let compressed_group = base_sizes.get(base).copied().unwrap_or(asset.size);
            total = total
                .saturating_add(frame_content_size(&group_first, asset.size).unwrap_or_else(
                    || compressed_group.saturating_mul(UNCACHED_COMPRESSION_RATIO),
                ));
            continue;
        }

        let path = destination.join(&asset.name);
        let cached_complete = std::fs::metadata(&path)
            .map(|m| m.is_file() && m.len() == asset.size)
            .unwrap_or(false);
        let exact = if cached_complete {
            frame_content_size(&path, asset.size)
        } else {
            None
        };
        total = total.saturating_add(
            exact.unwrap_or_else(|| asset.size.saturating_mul(UNCACHED_COMPRESSION_RATIO)),
        );
    }

    total.max(compressed_total)
}

fn frame_content_size(path: &Path, expected_size: u64) -> Option<u64> {
    if expected_size == 0 || !path.is_file() {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    let mut header = [0_u8; 32];
    let read = file.read(&mut header).ok()?;
    if read < 5 {
        return None;
    }
    match zstd::zstd_safe::get_frame_content_size(&header[..read]) {
        Ok(Some(size)) if size > 0 => Some(size),
        _ => None,
    }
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
    use super::{
        EXTRACT_SPACE_MARGIN, conservative_space_requirement, parse_content_range,
        valid_content_range, validate_file_name,
    };
    use crate::models::ReleaseAsset;
    use std::io::Write;

    #[test]
    fn rejects_unsafe_names() {
        assert!(validate_file_name("../x").is_err());
        assert!(validate_file_name("a/b").is_err());
        assert!(validate_file_name("a\\b").is_err());
        assert!(validate_file_name("ok.tar.zst.001").is_ok());
    }

    #[test]
    fn space_requirement_accounts_for_uncompressed_size_and_cached_archives() {
        let temp = tempfile::tempdir().unwrap();
        let asset = ReleaseAsset {
            name: "firmware.tar.zst".into(),
            size: 100,
            download_url: "https://example.invalid/firmware.tar.zst".into(),
        };
        let assets = vec![&asset];
        assert_eq!(
            conservative_space_requirement(&assets, temp.path(), 0),
            100 + 300 + EXTRACT_SPACE_MARGIN
        );

        std::fs::write(temp.path().join(&asset.name), vec![0_u8; 100]).unwrap();
        assert_eq!(
            conservative_space_requirement(&assets, temp.path(), 0),
            300 + EXTRACT_SPACE_MARGIN
        );

        let raw = vec![7_u8; 1000];
        let mut encoder = zstd::Encoder::new(Vec::new(), 3).unwrap();
        encoder
            .set_pledged_src_size(Some(raw.len() as u64))
            .unwrap();
        encoder.write_all(&raw).unwrap();
        let compressed = encoder.finish().unwrap();
        assert!(compressed.len() < 1000);
        let cached_asset = ReleaseAsset {
            name: "boot.tar.zst".into(),
            size: compressed.len() as u64,
            download_url: "https://example.invalid/boot.tar.zst".into(),
        };
        std::fs::write(temp.path().join(&cached_asset.name), &compressed).unwrap();
        assert_eq!(
            conservative_space_requirement(&[&cached_asset], temp.path(), 1000),
            EXTRACT_SPACE_MARGIN
        );
    }

    #[test]
    fn content_range_validation_rejects_mismatched_offsets() {
        assert_eq!(
            parse_content_range("bytes 100-199/200"),
            Some((100, Some(200)))
        );
        assert_eq!(parse_content_range("bytes 100-*/200"), None);
        assert!(valid_content_range(
            Some("bytes 100-199/200"),
            100,
            Some(200)
        ));
        assert!(!valid_content_range(
            Some("bytes 50-199/200"),
            100,
            Some(200)
        ));
        assert!(!valid_content_range(
            Some("bytes 100-199/500"),
            100,
            Some(200)
        ));
        assert!(!valid_content_range(None, 100, Some(200)));
    }
}

#[cfg(test)]
mod http_tests {
    use super::{DownloadManager, FileDownloadOptions};
    use crate::error::CoreError;
    use sha2::{Digest, Sha256};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;

    struct RecordedRequest {
        path: String,
        range: Option<String>,
    }

    fn spawn_scripted_server<F>(handler: F) -> (String, Arc<Mutex<Vec<RecordedRequest>>>)
    where
        F: Fn(usize, Option<&str>) -> (u16, Vec<(String, String)>, Vec<u8>) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);

        std::thread::spawn(move || {
            for (index, stream) in listener.incoming().enumerate() {
                let Ok(mut stream) = stream else { break };
                let mut header_buf = Vec::new();
                let mut chunk = [0_u8; 512];
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            header_buf.extend_from_slice(&chunk[..n]);
                            if header_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                let headers = String::from_utf8_lossy(&header_buf).to_string();
                let mut lines = headers.lines();
                let request_line = lines.next().unwrap_or("");
                let path = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("")
                    .to_string();
                let range = lines.find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    if name.trim().eq_ignore_ascii_case("range") {
                        Some(value.trim().to_string())
                    } else {
                        None
                    }
                });

                let range_for_handler = range.clone();
                recorded
                    .lock()
                    .unwrap()
                    .push(RecordedRequest { path, range });
                let (status, extra_headers, body) = handler(index, range_for_handler.as_deref());

                let reason = match status {
                    200 => "OK",
                    206 => "Partial Content",
                    416 => "Range Not Satisfiable",
                    _ => "Test Status",
                };
                let mut response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (k, v) in extra_headers {
                    response.push_str(&format!("{k}: {v}\r\n"));
                }
                response.push_str("\r\n");
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });

        (format!("http://{addr}"), requests)
    }

    #[tokio::test]
    async fn resume_with_wrong_content_range_restarts_from_zero() {
        let (base, requests) = spawn_scripted_server(|index, range| match index {
            0 => {
                assert_eq!(range, Some("bytes=100-"));
                (
                    206,
                    vec![("Content-Range".into(), "bytes 50-249/200".into())],
                    vec![0xAA; 200],
                )
            }
            _ => (200, vec![], vec![0x42; 200]),
        });

        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("pkg.tar.zst.part"), vec![0x11; 100]).unwrap();

        let (tx, _rx) = mpsc::unbounded_channel();
        let path = DownloadManager::new()
            .download_file(
                "pkg.tar.zst",
                &format!("{base}/pkg.tar.zst"),
                temp.path(),
                FileDownloadOptions {
                    expected_size: Some(200),
                    expected_sha256: None,
                    force_refresh: false,
                },
                tx,
            )
            .await
            .unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), vec![0x42; 200]);
        let reqs = requests.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].path, "/pkg.tar.zst");
        assert_eq!(reqs[0].range.as_deref(), Some("bytes=100-"));
        assert_eq!(reqs[1].range, None);
    }

    #[tokio::test]
    async fn range_not_satisfiable_restarts_cleanly() {
        let (base, requests) = spawn_scripted_server(|index, range| match index {
            0 => {
                assert_eq!(range, Some("bytes=150-"));
                (416, vec![], Vec::new())
            }
            _ => {
                assert_eq!(range, None);
                (200, vec![], vec![0x77; 200])
            }
        });

        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("pkg.tar.zst.part"), vec![0x22; 150]).unwrap();

        let (tx, _rx) = mpsc::unbounded_channel();
        let path = DownloadManager::new()
            .download_file(
                "pkg.tar.zst",
                &format!("{base}/pkg.tar.zst"),
                temp.path(),
                FileDownloadOptions {
                    expected_size: Some(200),
                    expected_sha256: None,
                    force_refresh: false,
                },
                tx,
            )
            .await
            .unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), vec![0x77; 200]);
        assert_eq!(requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn sha256_mismatch_is_rejected_and_poisoned_cache_is_refreshed() {
        let good = b"real-manifest-contents".to_vec();
        let good_sha = hex::encode(Sha256::digest(&good));
        let (base, requests) = spawn_scripted_server({
            let good = good.clone();
            move |_index, _range| (200, vec![], good.clone())
        });

        let temp = tempfile::tempdir().unwrap();
        let final_file = temp.path().join("manifest.sha256");
        std::fs::write(&final_file, b"bad-manifest-contents").unwrap();

        let (tx, _rx) = mpsc::unbounded_channel();
        let path = DownloadManager::new()
            .download_file(
                "manifest.sha256",
                &format!("{base}/manifest.sha256"),
                temp.path(),
                FileDownloadOptions {
                    expected_size: Some(good.len() as u64),
                    expected_sha256: Some(good_sha.clone()),
                    force_refresh: false,
                },
                tx,
            )
            .await
            .unwrap();
        assert_eq!(std::fs::read(path).unwrap(), good);

        // Force refresh must hit network even when cached file is valid.
        let (tx2, _rx2) = mpsc::unbounded_channel();
        DownloadManager::new()
            .download_file(
                "manifest.sha256",
                &format!("{base}/manifest.sha256"),
                temp.path(),
                FileDownloadOptions {
                    expected_size: Some(good.len() as u64),
                    expected_sha256: Some(good_sha),
                    force_refresh: true,
                },
                tx2,
            )
            .await
            .unwrap();
        assert!(requests.lock().unwrap().len() >= 2);
        let paths = requests
            .lock()
            .unwrap()
            .iter()
            .all(|r| r.path == "/manifest.sha256");
        assert!(paths);

        // A download whose bytes fail the expected hash must not be renamed into place.
        let (bad_base, _bad_reqs) =
            spawn_scripted_server(|_index, _| (200, vec![], b"wrong-bytes".to_vec()));
        let temp2 = tempfile::tempdir().unwrap();
        let (tx3, _rx3) = mpsc::unbounded_channel();
        let result = DownloadManager::new()
            .download_file(
                "super_empty_pong.img",
                &format!("{bad_base}/super_empty_pong.img"),
                temp2.path(),
                FileDownloadOptions {
                    expected_size: Some(b"wrong-bytes".len() as u64),
                    expected_sha256: Some(good_sha_for_zero()),
                    force_refresh: false,
                },
                tx3,
            )
            .await;
        assert!(matches!(result, Err(CoreError::ChecksumMismatch { .. })));
        assert!(!temp2.path().join("super_empty_pong.img").exists());
        assert!(!temp2.path().join("super_empty_pong.img.part").exists());
    }

    fn good_sha_for_zero() -> String {
        hex::encode(Sha256::digest(b"expected-zero"))
    }

    #[tokio::test]
    async fn valid_resume_appends_expected_range() {
        let full: Vec<u8> = (0..200_u8).collect();
        let expected_range = full[100..].to_vec();
        let (base, requests) = spawn_scripted_server(move |index, range| {
            assert_eq!(index, 0);
            assert_eq!(range, Some("bytes=100-"));
            (
                206,
                vec![("Content-Range".into(), "bytes 100-199/200".into())],
                expected_range.clone(),
            )
        });

        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("pkg.tar.zst.part"), &full[..100]).unwrap();

        let (tx, _rx) = mpsc::unbounded_channel();
        let path = DownloadManager::new()
            .download_file(
                "pkg.tar.zst",
                &format!("{base}/pkg.tar.zst"),
                temp.path(),
                FileDownloadOptions {
                    expected_size: Some(200),
                    expected_sha256: None,
                    force_refresh: false,
                },
                tx,
            )
            .await
            .unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), full);
        assert_eq!(requests.lock().unwrap().len(), 1);
    }
}
