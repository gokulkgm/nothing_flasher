use crate::error::{CoreError, Result};
use crate::models::{AssetKind, FirmwareRelease};
use crate::progress::{CoreEvent, EventSink, LogLevel, emit, log};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

pub struct ExtractedFirmware {
    pub directory: PathBuf,
    pub images: Vec<String>,
}

pub async fn extract_release_archives(
    release: &FirmwareRelease,
    download_dir: impl AsRef<Path>,
    extract_dir: impl AsRef<Path>,
    sink: EventSink,
) -> Result<ExtractedFirmware> {
    let download_dir = download_dir.as_ref();
    let extract_dir = extract_dir.as_ref();
    prepare_extract_dir(extract_dir)?;
    emit(
        &sink,
        CoreEvent::Stage(crate::models::PipelineStage::Extracting),
    );
    let archive_bytes = release
        .downloadable_assets()
        .into_iter()
        .filter(|asset| asset.kind() != AssetKind::HashManifest)
        .map(|asset| {
            std::fs::metadata(download_dir.join(&asset.name))
                .map(|metadata| metadata.len())
                .unwrap_or(0)
        })
        .sum();
    emit(
        &sink,
        CoreEvent::ExtractionBatchStarted {
            total_bytes: archive_bytes,
        },
    );

    let boot = release
        .asset(AssetKind::BootArchive)
        .ok_or_else(|| CoreError::Archive("missing boot archive metadata".into()))?;
    let firmware = release
        .asset(AssetKind::FirmwareArchive)
        .ok_or_else(|| CoreError::Archive("missing firmware archive metadata".into()))?;

    let mut images = Vec::new();
    extract_named_archive(
        &boot.name,
        &[download_dir.join(&boot.name)],
        extract_dir,
        sink.clone(),
    )
    .await?
    .into_iter()
    .for_each(|name| images.push(name));

    extract_named_archive(
        &firmware.name,
        &[download_dir.join(&firmware.name)],
        extract_dir,
        sink.clone(),
    )
    .await?
    .into_iter()
    .for_each(|name| images.push(name));

    if let Some(logical_single) = release.asset(AssetKind::LogicalArchiveSingle) {
        extract_named_archive(
            &logical_single.name,
            &[download_dir.join(&logical_single.name)],
            extract_dir,
            sink.clone(),
        )
        .await?
        .into_iter()
        .for_each(|name| images.push(name));
    } else {
        let parts = release.logical_parts();
        if parts.is_empty() {
            return Err(CoreError::Archive(
                "release has no logical archive assets".into(),
            ));
        }
        let paths = parts
            .iter()
            .map(|asset| download_dir.join(&asset.name))
            .collect::<Vec<_>>();
        for path in &paths {
            if !path.exists() {
                return Err(CoreError::Archive(format!(
                    "missing logical archive part {}",
                    path.display()
                )));
            }
        }
        let display_name = parts
            .first()
            .map(|asset| asset.name.trim_end_matches(".001").to_string())
            .unwrap_or_else(|| "logical archive".to_string());
        extract_named_archive(&display_name, &paths, extract_dir, sink.clone())
            .await?
            .into_iter()
            .for_each(|name| images.push(name));
    }

    images.sort();
    images.dedup();
    log(
        &sink,
        LogLevel::Info,
        format!("Extraction complete: {} partition images", images.len()),
    );
    Ok(ExtractedFirmware {
        directory: extract_dir.to_path_buf(),
        images,
    })
}

pub fn reclaimable_image_bytes(path: &Path) -> Result<u64> {
    if !path.exists() {
        return Ok(0);
    }
    let mut bytes = 0_u64;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        if entry.file_type()?.is_file() && name.ends_with(".img") {
            bytes = bytes.saturating_add(entry.metadata()?.len());
        }
    }
    Ok(bytes)
}

fn prepare_extract_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)?;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        if entry.file_type()?.is_file() && name.ends_with(".img") {
            std::fs::remove_file(entry.path())?;
        }
    }
    let stale_report = path.join("verification-report.json");
    if stale_report.exists() {
        std::fs::remove_file(stale_report)?;
    }
    Ok(())
}

async fn extract_named_archive(
    display_name: &str,
    paths: &[PathBuf],
    extract_dir: &Path,
    sink: EventSink,
) -> Result<Vec<String>> {
    let total_bytes = paths
        .iter()
        .map(|path| std::fs::metadata(path).map(|metadata| metadata.len()))
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .sum();
    emit(
        &sink,
        CoreEvent::ExtractionStarted {
            archive: display_name.to_string(),
            total_bytes,
        },
    );
    log(&sink, LogLevel::Info, format!("Extracting {display_name}"));

    let progress = Arc::new(AtomicU64::new(0));
    let blocking_progress = Arc::clone(&progress);
    let blocking_paths = paths.to_vec();
    let blocking_dir = extract_dir.to_path_buf();
    let task = tokio::task::spawn_blocking(move || {
        extract_tar_zst(&blocking_paths, &blocking_dir, blocking_progress)
    });

    let monitor_sink = sink.clone();
    let monitor_archive = display_name.to_string();
    let monitor_progress = Arc::clone(&progress);
    let monitor = tokio::spawn(async move {
        loop {
            emit(
                &monitor_sink,
                CoreEvent::ExtractionProgress {
                    archive: monitor_archive.clone(),
                    processed_bytes: monitor_progress.load(Ordering::Relaxed),
                    total_bytes,
                },
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    });

    let result = task.await;
    monitor.abort();
    let images = result??;
    emit(
        &sink,
        CoreEvent::ExtractionFinished {
            archive: display_name.to_string(),
        },
    );
    Ok(images)
}

fn extract_tar_zst(
    paths: &[PathBuf],
    extract_dir: &Path,
    progress: Arc<AtomicU64>,
) -> Result<Vec<String>> {
    let multi = MultiFileReader::open(paths)?;
    let counting = CountingReader::new(multi, progress);
    let decoder = zstd::Decoder::new(counting)?;
    let mut archive = tar::Archive::new(decoder);
    let mut images = Vec::new();

    for entry in archive.entries()? {
        let mut entry = entry?;
        let entry_type = entry.header().entry_type();
        if entry_type != tar::EntryType::Regular && entry_type != tar::EntryType::GNUSparse {
            continue;
        }
        let entry_path = entry.path()?.into_owned();
        let Some(file_name) = validate_archive_entry(&entry_path)? else {
            continue;
        };
        let available = fs2::available_space(extract_dir)?;
        let required = entry.size().saturating_add(128 * 1024 * 1024);
        if available < required {
            return Err(CoreError::Archive(format!(
                "insufficient disk space while extracting {file_name}: need {:.1} GiB including safety margin, have {:.1} GiB",
                required as f64 / 1024.0 / 1024.0 / 1024.0,
                available as f64 / 1024.0 / 1024.0 / 1024.0
            )));
        }
        let output = extract_dir.join(&file_name);
        let mut output_file = File::create(&output)?;
        io::copy(&mut entry, &mut output_file)?;
        images.push(file_name);
    }
    Ok(images)
}

fn validate_archive_entry(path: &Path) -> Result<Option<String>> {
    let raw = path.as_os_str().to_string_lossy();
    let name = raw.strip_prefix("./").unwrap_or(&raw);
    let safe_root_file =
        !name.is_empty() && !name.contains('/') && !name.contains('\\') && !name.starts_with('.');
    if !safe_root_file {
        return Err(CoreError::UnsafeArchiveEntry(path.display().to_string()));
    }
    if !name.ends_with(".img") {
        return Ok(None);
    }
    let valid_image_name = name[..name.len() - 4]
        .bytes()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
    if !valid_image_name {
        return Err(CoreError::UnsafeArchiveEntry(path.display().to_string()));
    }
    Ok(Some(name.to_string()))
}

struct MultiFileReader {
    paths: Vec<PathBuf>,
    current: Option<File>,
    index: usize,
}

impl MultiFileReader {
    fn open(paths: &[PathBuf]) -> Result<Self> {
        if paths.is_empty() {
            return Err(CoreError::Archive("no archive paths supplied".into()));
        }
        Ok(Self {
            paths: paths.to_vec(),
            current: None,
            index: 0,
        })
    }
}

impl Read for MultiFileReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.current.is_none() {
                if self.index >= self.paths.len() {
                    return Ok(0);
                }
                self.current = Some(File::open(&self.paths[self.index])?);
                self.index += 1;
            }
            let file = self.current.as_mut().expect("current file just opened");
            let read = file.read(buffer)?;
            if read > 0 {
                return Ok(read);
            }
            self.current = None;
        }
    }
}

struct CountingReader<R> {
    inner: R,
    progress: Arc<AtomicU64>,
}

impl<R> CountingReader<R> {
    fn new(inner: R, progress: Arc<AtomicU64>) -> Self {
        Self { inner, progress }
    }
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buffer)?;
        self.progress.fetch_add(read as u64, Ordering::Relaxed);
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::validate_archive_entry;
    use std::path::Path;

    #[test]
    fn archive_entry_validation() {
        assert_eq!(
            validate_archive_entry(Path::new("boot.img")).unwrap(),
            Some("boot.img".to_string())
        );
        assert_eq!(
            validate_archive_entry(Path::new("./vendor_boot.img")).unwrap(),
            Some("vendor_boot.img".to_string())
        );
        assert_eq!(
            validate_archive_entry(Path::new("spike0en_nothing_archive.txt")).unwrap(),
            None
        );
        assert!(validate_archive_entry(Path::new("../boot.img")).is_err());
        assert!(validate_archive_entry(Path::new("x/boot.img")).is_err());
    }

    #[test]
    fn skips_non_regular_entries_before_validating_paths() {
        let temp = tempfile::tempdir().unwrap();
        let archive_path = temp.path().join("boot.tar.zst");
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            builder.append_dir("nested_dir", temp.path()).unwrap();
            builder.append_dir(".", temp.path()).unwrap();
            let mut header = tar::Header::new_gnu();
            header.set_size(4);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "./boot.img", &b"boot"[..])
                .unwrap();
            builder.finish().unwrap();
        }
        std::fs::write(
            &archive_path,
            zstd::stream::encode_all(&tar_bytes[..], 3).unwrap(),
        )
        .unwrap();

        let extract_dir = temp.path().join("out");
        std::fs::create_dir_all(&extract_dir).unwrap();
        let images = super::extract_tar_zst(
            std::slice::from_ref(&archive_path),
            &extract_dir,
            std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        )
        .unwrap();
        assert_eq!(images, vec!["boot.img".to_string()]);
        assert_eq!(
            std::fs::read(extract_dir.join("boot.img")).unwrap(),
            b"boot"
        );
    }

    fn octal_field(value: u64) -> [u8; 12] {
        let mut field = [0_u8; 12];
        let encoded = format!("{value:011o}\0");
        field.copy_from_slice(encoded.as_bytes());
        field
    }

    // Old-GNU-format sparse tar entry: data blocks at logical offsets 0 (512
    // bytes) and 7168 (1024 bytes) of an 8192-byte file, with a hole in
    // between. Mirrors how upstream firmware archives store large mostly-zero
    // images such as recovery.img.
    fn sparse_tar_bytes() -> Vec<u8> {
        let first_block: Vec<u8> = (0..512).map(|i| (i % 256) as u8).collect();
        let second_block: Vec<u8> = vec![0xAB; 1024];
        let mut header = [0_u8; 512];
        header[0..12].copy_from_slice(b"recovery.img");
        header[100..108].copy_from_slice(b"0000644\0");
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        header[124..136].copy_from_slice(&octal_field(512 + 1024));
        header[136..148].copy_from_slice(b"00000000000\0");
        header[156] = b'S';
        header[257..263].copy_from_slice(b"ustar ");
        header[263..265].copy_from_slice(b" \0");
        header[386..398].copy_from_slice(&octal_field(0));
        header[398..410].copy_from_slice(&octal_field(512));
        header[410..422].copy_from_slice(&octal_field(7168));
        header[422..434].copy_from_slice(&octal_field(1024));
        header[482] = 0;
        header[483..495].copy_from_slice(&octal_field(8192));
        header[148..156].copy_from_slice(b"        ");
        let checksum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
        header[148..156].copy_from_slice(format!("{checksum:06o}\0 ").as_bytes());

        let mut tar = header.to_vec();
        tar.extend_from_slice(&first_block);
        tar.extend_from_slice(&second_block);
        tar.extend_from_slice(&[0_u8; 512]);
        tar.extend_from_slice(&[0_u8; 1024]);
        tar
    }

    #[test]
    fn extracts_gnu_sparse_entries_with_holes_expanded() {
        let temp = tempfile::tempdir().unwrap();
        let archive_path = temp.path().join("boot.tar.zst");
        std::fs::write(
            &archive_path,
            zstd::stream::encode_all(&sparse_tar_bytes()[..], 3).unwrap(),
        )
        .unwrap();

        let extract_dir = temp.path().join("out");
        std::fs::create_dir_all(&extract_dir).unwrap();
        let images = super::extract_tar_zst(
            std::slice::from_ref(&archive_path),
            &extract_dir,
            std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        )
        .unwrap();
        assert_eq!(images, vec!["recovery.img".to_string()]);
        let extracted = std::fs::read(extract_dir.join("recovery.img")).unwrap();
        assert_eq!(extracted.len(), 8192);
        let expected_prefix: Vec<u8> = (0..512).map(|i| (i % 256) as u8).collect();
        assert_eq!(extracted[..512], expected_prefix[..]);
        assert!(extracted[512..7168].iter().all(|byte| *byte == 0));
        assert!(extracted[7168..].iter().all(|byte| *byte == 0xAB));
    }
}
