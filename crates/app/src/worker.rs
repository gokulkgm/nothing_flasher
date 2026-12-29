use crate::flash_worker::run_isolated_flash;
use nothing_flasher_core::Result;
use nothing_flasher_core::archive::{extract_release_archives, reclaimable_image_bytes};
use nothing_flasher_core::catalog::CatalogClient;
use nothing_flasher_core::device::Fastboot;
use nothing_flasher_core::download::DownloadManager;
use nothing_flasher_core::flash::{build_pong_plan, reboot_system};
use nothing_flasher_core::models::{
    AssetKind, DeviceProfile, FirmwareRelease, FlashOptions, PipelineStage, VerificationReport,
    pong_profile,
};
use nothing_flasher_core::platform_tools::ensure_fastboot;
use nothing_flasher_core::progress::{CoreEvent, EventSink, LogLevel, emit, log};
use nothing_flasher_core::verify::{verify_firmware_images, verify_super_empty};
use std::path::PathBuf;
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
    },
    RebootSystem,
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
    release: FirmwareRelease,
    profile: DeviceProfile,
    report: VerificationReport,
    hash_manifest: PathBuf,
    fastboot: Fastboot,
}

struct WorkerState {
    sink: EventSink,
    prepared: Option<PreparedFirmware>,
    fastboot: Option<Fastboot>,
}

impl WorkerState {
    fn new(sink: EventSink) -> Self {
        Self {
            sink,
            prepared: None,
            fastboot: None,
        }
    }

    async fn handle(&mut self, command: WorkerCommand) {
        let result = match command {
            WorkerCommand::LoadCatalog => self.load_catalog().await,
            WorkerCommand::PrepareFirmware { release } => self.prepare_firmware(release).await,
            WorkerCommand::CheckDevice => self.check_device().await,
            WorkerCommand::BuildPlan { options } => self.build_plan(options),
            WorkerCommand::Flash { options, serial } => self.flash(options, serial).await,
            WorkerCommand::RebootSystem => self.reboot().await,
        };
        if let Err(error) = result {
            let reason = error.to_string();
            log(
                &self.sink,
                LogLevel::Error,
                format!("Operation failed: {reason}"),
            );
            emit(&self.sink, CoreEvent::OperationFailed { reason });
        }
    }

    async fn load_catalog(&mut self) -> Result<()> {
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
        if !release.complete {
            return Err(nothing_flasher_core::CoreError::InvalidState(
                release
                    .unavailable_reason
                    .unwrap_or_else(|| "release is incomplete".into()),
            ));
        }
        let profile = pong_profile();
        let data_root = dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("nothing-flasher")
            .join("firmware")
            .join(&release.tag);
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
        let extracted =
            extract_release_archives(&release, &download_dir, &extract_dir, self.sink.clone())
                .await?;

        downloader
            .download_file(
                profile.super_empty_file_name,
                profile.super_empty_url,
                &extract_dir,
                Some(profile.super_empty_size),
                self.sink.clone(),
            )
            .await?;
        verify_super_empty(
            extract_dir.join(profile.super_empty_file_name),
            profile.super_empty_sha256,
            self.sink.clone(),
        )
        .await?;

        let hash_asset = release.asset(AssetKind::HashManifest).ok_or_else(|| {
            nothing_flasher_core::CoreError::Verification("missing hash asset".into())
        })?;
        let hash_manifest = download_dir.join(&hash_asset.name);
        let report = verify_firmware_images(
            &release.tag,
            &hash_manifest,
            &extracted.directory,
            &profile,
            self.sink.clone(),
        )
        .await?;

        let fastboot = self.ensure_fastboot().await?;
        self.prepared = Some(PreparedFirmware {
            release: release.clone(),
            profile,
            report: report.clone(),
            hash_manifest,
            fastboot,
        });
        emit(
            &self.sink,
            CoreEvent::FirmwarePrepared {
                build: release.tag,
                directory: extracted.directory,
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
            nothing_flasher_core::CoreError::InvalidState(
                "firmware must be downloaded and verified first".into(),
            )
        })?;
        let plan = build_pong_plan(&prepared.report, &prepared.profile, options)?;
        emit(
            &self.sink,
            CoreEvent::PlanPreview {
                lines: plan.preview_lines(),
                warnings: plan.warnings,
            },
        );
        Ok(())
    }

    async fn flash(&mut self, options: FlashOptions, serial: String) -> Result<()> {
        let prepared = self.prepared.as_ref().ok_or_else(|| {
            nothing_flasher_core::CoreError::InvalidState(
                "firmware must be downloaded and verified first".into(),
            )
        })?;

        // Rehash immediately before writing. This keeps the Flash button tied to the exact
        // bytes present on disk rather than a stale earlier verification result.
        let report = verify_firmware_images(
            &prepared.release.tag,
            &prepared.hash_manifest,
            &prepared.report.directory,
            &prepared.profile,
            self.sink.clone(),
        )
        .await?;
        verify_super_empty(
            prepared
                .report
                .directory
                .join(prepared.profile.super_empty_file_name),
            prepared.profile.super_empty_sha256,
            self.sink.clone(),
        )
        .await?;
        run_isolated_flash(
            prepared.fastboot.path().to_path_buf(),
            prepared.profile.clone(),
            report,
            serial,
            options,
            self.sink.clone(),
        )
        .await
    }

    async fn reboot(&mut self) -> Result<()> {
        let fastboot = self.ensure_fastboot().await?;
        reboot_system(&fastboot, self.sink.clone()).await?;
        emit(&self.sink, CoreEvent::Rebooted);
        Ok(())
    }
}
