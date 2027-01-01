use crate::flash_worker::run_isolated_flash;
use nothing_flasher_core::CoreError;
use nothing_flasher_core::Result;
use nothing_flasher_core::archive::{extract_release_archives, reclaimable_image_bytes};
use nothing_flasher_core::catalog::CatalogClient;
use nothing_flasher_core::device::Fastboot;
use nothing_flasher_core::download::{DownloadManager, FileDownloadOptions};
use nothing_flasher_core::flash::{build_pong_plan, plan_fingerprint, reboot_system};
use nothing_flasher_core::lock::{
    LockMode, acquire_flash_lock, acquire_prepare_locks, acquire_staging_lock,
};
use nothing_flasher_core::models::{
    AssetKind, DeviceProfile, FirmwareRelease, FlashOptions, PipelineStage, VerificationReport,
    pong_profile,
};
use nothing_flasher_core::platform_tools::ensure_fastboot;
use nothing_flasher_core::power::WakeLock;
use nothing_flasher_core::progress::{CoreEvent, EventSink, LogLevel, emit, log};
use nothing_flasher_core::verify::{
    verify_firmware_images, verify_report_files, verify_super_empty,
};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

#[derive(Clone, Debug)]
pub enum WorkerCommand {
    LoadCatalog,
    PrepareFirmware {
        release: FirmwareRelease,
    },
    CheckDevice,
    BuildPlan {
        options: FlashOptions,
    },
    Flash {
        options: FlashOptions,
        serial: String,
        plan_id: String,
    },
    RebootSystem {
        serial: String,
    },
}

#[derive(Clone)]
pub struct CoreBridge {
    pub commands: UnboundedSender<WorkerCommand>,
    events: Arc<Mutex<UnboundedReceiver<CoreEvent>>>,
}

impl CoreBridge {
    pub fn start() -> Self {
        let (commands, mut command_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
        let events = Arc::new(Mutex::new(event_rx));

        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("core runtime must start");
            runtime.block_on(async move {
                let mut worker = WorkerState::new(event_tx.clone());
                while let Some(command) = command_rx.recv().await {
                    worker.handle(command).await;
                }
            });
        });

        Self { commands, events }
    }

    pub fn drain_events(&self) -> Vec<CoreEvent> {
        let mut drained = Vec::new();
        if let Ok(receiver) = self.events.lock() {
            let mut receiver = receiver;
            while let Ok(event) = receiver.try_recv() {
                drained.push(event);
            }
        }
        drained
    }
}

struct PreparedFirmware {
    profile: DeviceProfile,
    report: VerificationReport,
    fastboot: Fastboot,
}

struct WorkerState {
    sink: EventSink,
    prepared: Option<PreparedFirmware>,
    fastboot: Option<Fastboot>,
    confirmed_plan: Option<(String, FlashOptions)>,
}

impl WorkerState {
    fn new(sink: EventSink) -> Self {
        Self {
            sink,
            prepared: None,
            fastboot: None,
            confirmed_plan: None,
        }
    }

    async fn handle(&mut self, command: WorkerCommand) {
        let is_flash = matches!(command, WorkerCommand::Flash { .. });
        let result = match command {
            WorkerCommand::LoadCatalog => self.load_catalog().await,
            WorkerCommand::PrepareFirmware { release } => self.prepare_firmware(release).await,
            WorkerCommand::CheckDevice => self.check_device().await,
            WorkerCommand::BuildPlan { options } => self.build_plan(options),
            WorkerCommand::Flash {
                options,
                serial,
                plan_id,
            } => self.flash(options, serial, plan_id).await,
            WorkerCommand::RebootSystem { serial } => self.reboot(&serial).await,
        };
        if let Err(error) = result {
            let reason = error.to_string();
            log(
                &self.sink,
                LogLevel::Error,
                format!("Operation failed: {reason}"),
            );
            if is_flash {
                emit(&self.sink, CoreEvent::FlashAborted { reason });
            } else {
                emit(&self.sink, CoreEvent::OperationFailed { reason });
            }
        }
    }

    async fn load_catalog(&mut self) -> Result<()> {
        self.confirmed_plan = None;
        let cache = dirs::cache_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("nothing-flasher");
        let catalog = CatalogClient::new(cache)?;
        let releases = catalog.fetch_pong_releases().await?;
        let complete = releases.iter().filter(|release| release.complete).count();
        emit(
            &self.sink,
            CoreEvent::CatalogReleases {
                releases: releases.clone(),
            },
        );
        emit(
            &self.sink,
            CoreEvent::CatalogLoaded {
                total: releases.len(),
                complete,
            },
        );
        emit(&self.sink, CoreEvent::Stage(PipelineStage::CatalogReady));
        Ok(())
    }

    async fn prepare_firmware(&mut self, release: FirmwareRelease) -> Result<()> {
        self.prepared = None;
        self.confirmed_plan = None;
        if !release.complete {
            return Err(CoreError::InvalidState(
                release
                    .unavailable_reason
                    .unwrap_or_else(|| "release is incomplete".into()),
            ));
        }

        let profile = pong_profile();
        let app_root = app_data_root();
        let data_root = app_root.join("firmware").join(&release.tag);
        std::fs::create_dir_all(&data_root)?;

        let _locks = acquire_prepare_locks(&app_root)?;
        remove_stale_workdirs(&app_root.join("flash-work"));
        let _wake_lock = WakeLock::new();

        let fastboot = self.ensure_fastboot().await?;
        let download_dir = data_root.join("archives");
        let extract_dir = data_root.join("extracted");
        let downloader = DownloadManager::new();

        let reclaimable_extraction_bytes = reclaimable_image_bytes(&extract_dir)?;
        downloader
            .download_release_assets(
                &release,
                &download_dir,
                reclaimable_extraction_bytes,
                self.sink.clone(),
            )
            .await?;

        let extracted = match extract_release_archives(
            &release,
            &download_dir,
            &extract_dir,
            self.sink.clone(),
        )
        .await
        {
            Ok(extracted) => extracted,
            Err(error) => {
                if should_invalidate_archives_on_extract_error(&error) {
                    invalidate_cached_archives(&release, &download_dir);
                    log(
                        &self.sink,
                        LogLevel::Warning,
                        "Removed cached firmware archives after archive corruption failure so the next attempt re-downloads them cleanly",
                    );
                }
                return Err(error);
            }
        };

        // Auxiliary super_empty and manifest downloads never invalidate verified archives.
        downloader
            .download_file(
                profile.super_empty_file_name,
                profile.super_empty_url,
                &extracted.directory,
                FileDownloadOptions {
                    expected_size: Some(profile.super_empty_size),
                    expected_sha256: Some(profile.super_empty_sha256.to_string()),
                    force_refresh: false,
                },
                self.sink.clone(),
            )
            .await?;
        if let Err(error) = verify_super_empty(
            extract_dir.join(profile.super_empty_file_name),
            profile.super_empty_sha256,
            self.sink.clone(),
        )
        .await
        {
            let _ = std::fs::remove_file(extract_dir.join(profile.super_empty_file_name));
            return Err(error);
        }

        let hash_asset = release
            .asset(AssetKind::HashManifest)
            .ok_or_else(|| CoreError::Verification("missing hash asset".into()))?;
        downloader
            .download_file(
                &hash_asset.name,
                &hash_asset.download_url,
                &download_dir,
                FileDownloadOptions {
                    expected_size: Some(hash_asset.size),
                    expected_sha256: None,
                    force_refresh: true,
                },
                self.sink.clone(),
            )
            .await?;
        let hash_manifest = download_dir.join(&hash_asset.name);

        let report = match verify_firmware_images(
            &release.tag,
            &hash_manifest,
            &extracted.directory,
            &profile,
            self.sink.clone(),
        )
        .await
        {
            Ok(report) => report,
            Err(error) => {
                invalidate_cached_archives(&release, &download_dir);
                log(
                    &self.sink,
                    LogLevel::Warning,
                    "Removed cached firmware archives after checksum/set verification failure so the next attempt re-downloads them cleanly",
                );
                return Err(error);
            }
        };

        self.prepared = Some(PreparedFirmware {
            profile,
            report: report.clone(),
            fastboot,
        });
        emit(
            &self.sink,
            CoreEvent::FirmwarePrepared {
                build: release.tag,
                directory: report.directory.clone(),
                image_count: report.files.len(),
            },
        );
        emit(&self.sink, CoreEvent::Stage(PipelineStage::FirmwareReady));
        Ok(())
    }

    async fn ensure_fastboot(&mut self) -> Result<Fastboot> {
        if let Some(fastboot) = &self.fastboot {
            return Ok(fastboot.clone());
        }
        let cache = dirs::cache_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("nothing-flasher");
        let installation = ensure_fastboot(cache, self.sink.clone()).await?;
        let fastboot = Fastboot::new(installation.fastboot_path);
        self.fastboot = Some(fastboot.clone());
        Ok(fastboot)
    }

    async fn check_device(&mut self) -> Result<()> {
        let fastboot = self.ensure_fastboot().await?;
        match fastboot.snapshot().await {
            Ok(snapshot) => {
                let validation_error = snapshot
                    .validate_for_profile(&pong_profile())
                    .err()
                    .map(|error| error.to_string());
                if let Some(error) = &validation_error {
                    log(&self.sink, LogLevel::Warning, error.clone());
                }
                emit(
                    &self.sink,
                    CoreEvent::DeviceConnected {
                        serial: snapshot.serial.clone(),
                        product: snapshot.product.clone(),
                        userspace_fastboot: snapshot.userspace_fastboot,
                        validation_error,
                    },
                );
            }
            Err(error) => {
                emit(&self.sink, CoreEvent::DeviceDisconnected);
                let message = error.to_string();
                if message != "device error: no fastboot device connected" {
                    log(&self.sink, LogLevel::Warning, message);
                }
            }
        }
        Ok(())
    }

    fn build_plan(&mut self, options: FlashOptions) -> Result<()> {
        let prepared = self.prepared.as_ref().ok_or_else(|| {
            CoreError::InvalidState("firmware must be downloaded and verified first".into())
        })?;
        let plan = build_pong_plan(&prepared.report, &prepared.profile, options)?;
        let plan_id = plan_fingerprint(&prepared.report, &prepared.profile, options)?;
        self.confirmed_plan = Some((plan_id.clone(), options));
        emit(
            &self.sink,
            CoreEvent::PlanPreview {
                lines: plan.preview_lines(),
                warnings: plan.warnings,
                plan_id,
            },
        );
        Ok(())
    }

    async fn flash(
        &mut self,
        options: FlashOptions,
        serial: String,
        plan_id: String,
    ) -> Result<()> {
        match &self.confirmed_plan {
            Some((confirmed_id, confirmed_options))
                if confirmed_id == &plan_id && *confirmed_options == options => {}
            _ => {
                return Err(CoreError::InvalidState(
                    "flash plan is not confirmed or options changed since preview; generate and acknowledge a fresh plan"
                        .into(),
                ));
            }
        }
        self.confirmed_plan = None;

        let prepared = self.prepared.as_ref().ok_or_else(|| {
            CoreError::InvalidState("firmware must be downloaded and verified first".into())
        })?;

        let lock_root = app_data_root();
        // Hold the exclusive prepare/staging lock continuously from rehash/copy through helper
        // exit so preparation cleanup can never delete a live staging directory in the window
        // before the helper acquires the exclusive flash lock itself.
        let staging_lock = acquire_staging_lock(&lock_root)?;
        drop(acquire_flash_lock(&lock_root, LockMode::Exclusive)?);

        let report =
            verify_report_files(&prepared.report, &prepared.profile, self.sink.clone()).await?;
        if plan_fingerprint(&report, &prepared.profile, options)? != plan_id {
            return Err(CoreError::InvalidState(
                "verified firmware bytes no longer match the confirmed flash plan; re-verify and regenerate the plan"
                    .into(),
            ));
        }

        emit(&self.sink, CoreEvent::Stage(PipelineStage::PlanConfirmed));
        let result = run_isolated_flash(
            prepared.fastboot.path().to_path_buf(),
            prepared.profile.clone(),
            report,
            serial,
            options,
            lock_root,
            self.sink.clone(),
        )
        .await;
        drop(staging_lock);
        result
    }

    async fn reboot(&mut self, serial: &str) -> Result<()> {
        let fastboot = self.ensure_fastboot().await?;
        reboot_system(&fastboot, serial, &pong_profile(), self.sink.clone()).await?;
        emit(&self.sink, CoreEvent::Rebooted);
        Ok(())
    }
}

fn app_data_root() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("nothing-flasher")
}

fn remove_stale_workdirs(data_root: &Path) {
    let Ok(entries) = std::fs::read_dir(data_root) else {
        return;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with(".flash-work-") {
            continue;
        }
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn invalidate_cached_archives(release: &FirmwareRelease, download_dir: &Path) {
    for asset in release.downloadable_assets() {
        if !matches!(
            asset.kind(),
            AssetKind::BootArchive
                | AssetKind::FirmwareArchive
                | AssetKind::LogicalArchiveSingle
                | AssetKind::LogicalArchivePart(_)
        ) {
            continue;
        }
        let path = download_dir.join(&asset.name);
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn should_invalidate_archives_on_extract_error(error: &CoreError) -> bool {
    match error {
        CoreError::Archive(message) => !message.starts_with("insufficient disk space"),
        CoreError::UnsafeArchiveEntry(_) => true,
        CoreError::Io(err) => matches!(
            err.kind(),
            std::io::ErrorKind::InvalidData | std::io::ErrorKind::UnexpectedEof
        ),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::{invalidate_cached_archives, should_invalidate_archives_on_extract_error};
    use nothing_flasher_core::CoreError;
    use nothing_flasher_core::models::{FirmwareRelease, ReleaseAsset};

    #[test]
    fn archive_invalidation_removes_only_archives() {
        let temp = tempfile::tempdir().unwrap();
        let asset = |name: &str| ReleaseAsset {
            name: name.to_string(),
            size: 10,
            download_url: format!("https://example.invalid/{name}"),
        };
        let release = FirmwareRelease {
            tag: "Pong_test".into(),
            version: "test".into(),
            published_at: "".into(),
            assets: vec![
                asset("Pong_test-hash.sha256"),
                asset("Pong_test-image-boot.tar.zst"),
                asset("Pong_test-image-firmware.tar.zst"),
                asset("Pong_test-image-logical.tar.zst.001"),
            ],
            complete: true,
            unavailable_reason: None,
        };
        for name in [
            "Pong_test-hash.sha256",
            "Pong_test-image-boot.tar.zst",
            "Pong_test-image-firmware.tar.zst",
            "Pong_test-image-logical.tar.zst.001",
            "notes.txt",
        ] {
            std::fs::write(temp.path().join(name), b"content").unwrap();
        }

        invalidate_cached_archives(&release, temp.path());

        assert!(!temp.path().join("Pong_test-image-boot.tar.zst").exists());
        assert!(
            !temp
                .path()
                .join("Pong_test-image-firmware.tar.zst")
                .exists()
        );
        assert!(
            !temp
                .path()
                .join("Pong_test-image-logical.tar.zst.001")
                .exists()
        );
        assert!(temp.path().join("Pong_test-hash.sha256").exists());
        assert!(temp.path().join("notes.txt").exists());
    }

    #[test]
    fn archive_invalidation_ignores_environmental_extract_errors() {
        assert!(!should_invalidate_archives_on_extract_error(
            &CoreError::Archive("insufficient disk space while extracting boot.img".into())
        ));
        assert!(!should_invalidate_archives_on_extract_error(
            &CoreError::Io(std::io::Error::from(std::io::ErrorKind::StorageFull))
        ));
        assert!(should_invalidate_archives_on_extract_error(&CoreError::Io(
            std::io::Error::from(std::io::ErrorKind::InvalidData)
        )));
        assert!(should_invalidate_archives_on_extract_error(
            &CoreError::UnsafeArchiveEntry("../evil.img".into())
        ));
        assert!(should_invalidate_archives_on_extract_error(
            &CoreError::Archive("missing logical archive part".into())
        ));
    }
}
