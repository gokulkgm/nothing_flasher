use crate::error::{CoreError, Result};
use crate::models::{DeviceProfile, VerificationReport, VerifiedImage};
use crate::progress::{CoreEvent, EventSink, LogLevel, emit, log};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

pub async fn verify_firmware_images(
    build: &str,
    hash_manifest: impl AsRef<Path>,
    extract_dir: impl AsRef<Path>,
    profile: &DeviceProfile,
    sink: EventSink,
) -> Result<VerificationReport> {
    let hash_manifest = hash_manifest.as_ref();
    let extract_dir = extract_dir.as_ref();
    emit(
        &sink,
        CoreEvent::Stage(crate::models::PipelineStage::Verifying),
    );
    log(&sink, LogLevel::Info, "Verifying extracted image checksums");

    let expected_hashes = parse_sha256_manifest(hash_manifest)?;
    let mut extracted = list_extracted_images(extract_dir)?;
    extracted.remove(profile.super_empty_file_name);
    let extracted_names = extracted.keys().cloned().collect::<BTreeSet<_>>();
    let manifest_names = expected_hashes.keys().cloned().collect::<BTreeSet<_>>();

    let missing_from_disk = manifest_names
        .difference(&extracted_names)
        .cloned()
        .collect::<Vec<_>>();
    if !missing_from_disk.is_empty() {
        return Err(CoreError::MissingImages(missing_from_disk.join(", ")));
    }
    let unexpected_on_disk = extracted_names
        .difference(&manifest_names)
        .cloned()
        .collect::<Vec<_>>();
    if !unexpected_on_disk.is_empty() {
        return Err(CoreError::UnexpectedImages(unexpected_on_disk.join(", ")));
    }

    let required = profile
        .required_images()
        .into_iter()
        .collect::<BTreeSet<_>>();
    let missing_required = required
        .difference(&manifest_names)
        .cloned()
        .collect::<Vec<_>>();
    if !missing_required.is_empty() {
        return Err(CoreError::MissingImages(missing_required.join(", ")));
    }
    if manifest_names != required {
        let unexpected = manifest_names
            .difference(&required)
            .cloned()
            .collect::<Vec<_>>();
        if !unexpected.is_empty() {
            return Err(CoreError::UnexpectedImages(unexpected.join(", ")));
        }
    }

    let verification_total_bytes = required
        .iter()
        .map(|file_name| {
            std::fs::metadata(extract_dir.join(file_name))
                .map(|metadata| metadata.len())
                .unwrap_or(0)
        })
        .sum();
    emit(
        &sink,
        CoreEvent::VerificationBatchStarted {
            file_count: required.len(),
            total_bytes: verification_total_bytes,
        },
    );

    let mut verified = Vec::new();
    for file_name in required {
        let path = extract_dir.join(&file_name);
        let expected = expected_hashes
            .get(&file_name)
            .ok_or_else(|| CoreError::Verification(format!("manifest lacks {file_name}")))?
            .clone();
        let size = std::fs::metadata(&path)?.len();
        if size == 0 {
            return Err(CoreError::Verification(format!("{file_name} is empty")));
        }
        let actual = hash_file_with_events(&path, &file_name, size, sink.clone()).await?;
        if actual != expected {
            return Err(CoreError::ChecksumMismatch {
                file: file_name,
                expected,
                actual,
            });
        }
        verified.push(VerifiedImage {
            file_name,
            sha256: actual,
            size,
        });
    }

    let report = VerificationReport {
        build: build.to_string(),
        directory: extract_dir.to_path_buf(),
        files: verified,
    };
    std::fs::write(
        extract_dir.join("verification-report.json"),
        serde_json::to_string_pretty(&report)?,
    )?;
    log(
        &sink,
        LogLevel::Info,
        format!("Verified {} images successfully", report.files.len()),
    );
    Ok(report)
}

pub async fn verify_super_empty(
    path: impl AsRef<Path>,
    expected_sha256: &str,
    sink: EventSink,
) -> Result<()> {
    let path = path.as_ref();
    let size = std::fs::metadata(path)?.len();
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "super_empty.img".to_string());
    let actual = hash_file_with_events(path, &file_name, size, sink).await?;
    if actual != expected_sha256 {
        return Err(CoreError::ChecksumMismatch {
            file: file_name,
            expected: expected_sha256.to_string(),
            actual,
        });
    }
    Ok(())
}

async fn hash_file_with_events(
    path: &Path,
    file_name: &str,
    size: u64,
    sink: EventSink,
) -> Result<String> {
    emit(
        &sink,
        CoreEvent::VerificationStarted {
            file: file_name.to_string(),
            total_bytes: size,
        },
    );
    let progress = Arc::new(AtomicU64::new(0));
    let blocking_path = path.to_path_buf();
    let blocking_progress = Arc::clone(&progress);
    let task = tokio::task::spawn_blocking(move || hash_file(&blocking_path, blocking_progress));

    let monitor_sink = sink.clone();
    let monitor_name = file_name.to_string();
    let monitor_progress = Arc::clone(&progress);
    let monitor = tokio::spawn(async move {
        loop {
            emit(
                &monitor_sink,
                CoreEvent::VerificationProgress {
                    file: monitor_name.clone(),
                    processed_bytes: monitor_progress.load(Ordering::Relaxed),
                    total_bytes: size,
                },
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    });

    let result = task.await?;
    monitor.abort();
    let hash = result?;
    emit(
        &sink,
        CoreEvent::VerificationFinished {
            file: file_name.to_string(),
        },
    );
    Ok(hash)
}

fn hash_file(path: &Path, progress: Arc<AtomicU64>) -> Result<String> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(1024 * 1024, file);
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        progress.fetch_add(read as u64, Ordering::Relaxed);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn parse_sha256_manifest(path: &Path) -> Result<BTreeMap<String, String>> {
    let content = std::fs::read_to_string(path)?;
    let mut entries = BTreeMap::new();
    for (line_number, line) in content.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(raw_name) = parts.next() else {
            return Err(CoreError::Verification(format!(
                "invalid manifest line {}",
                line_number + 1
            )));
        };
        if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(CoreError::Verification(format!(
                "invalid SHA-256 on manifest line {}",
                line_number + 1
            )));
        }
        let without_star = raw_name.strip_prefix('*').unwrap_or(raw_name);
        let without_dot = without_star.strip_prefix("./").unwrap_or(without_star);
        if without_dot.contains('/') || without_dot.contains('\\') || !without_dot.ends_with(".img")
        {
            return Err(CoreError::Verification(format!(
                "unsafe or non-image manifest entry {without_dot}"
            )));
        }
        entries.insert(without_dot.to_string(), hash.to_ascii_lowercase());
    }
    if entries.is_empty() {
        return Err(CoreError::Verification(
            "manifest contains no image checksums".into(),
        ));
    }
    Ok(entries)
}

fn list_extracted_images(extract_dir: &Path) -> Result<BTreeMap<String, PathBuf>> {
    let mut images = BTreeMap::new();
    for entry in std::fs::read_dir(extract_dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(".img") {
            images.insert(name, entry.path());
        }
    }
    Ok(images)
}

#[cfg(test)]
mod tests {
    use super::parse_sha256_manifest;
    use std::io::Write;

    #[test]
    fn parses_upstream_manifest_format() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(file, "# header").unwrap();
        writeln!(
            file,
            "b60d95ccfbdaba1f867439bc877961ca0c70a8fbeedcf0b95ec692c53fce2736 *./abl.img"
        )
        .unwrap();
        let entries = parse_sha256_manifest(file.path()).unwrap();
        assert_eq!(
            entries.get("abl.img").unwrap(),
            "b60d95ccfbdaba1f867439bc877961ca0c70a8fbeedcf0b95ec692c53fce2736"
        );
    }

    #[test]
    fn rejects_non_image_entries() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            file,
            "b60d95ccfbdaba1f867439bc877961ca0c70a8fbeedcf0b95ec692c53fce2736 *./payload.bin"
        )
        .unwrap();
        assert!(parse_sha256_manifest(file.path()).is_err());
    }
}
