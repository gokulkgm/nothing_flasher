mod flash_worker;
mod worker;

use gpui::{
    App, Bounds, Context, Div, Render, Stateful, Window, WindowBounds, WindowOptions, div,
    prelude::*, px, relative, rgb, size,
};
use gpui_platform::application;
use nothing_flasher_core::models::{FirmwareRelease, FlashOptions, PipelineStage};
use nothing_flasher_core::progress::{CoreEvent, LogLevel};
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use worker::{CoreBridge, WorkerCommand};

const BG: u32 = 0x090b10;
const PANEL: u32 = 0x11151d;
const PANEL_ALT: u32 = 0x171c26;
const BORDER: u32 = 0x2a3342;
const TEXT: u32 = 0xe6edf7;
const MUTED: u32 = 0x8f9bad;
const ACCENT: u32 = 0x4f8cff;
const SUCCESS: u32 = 0x38b26f;
const WARNING: u32 = 0xd69a2d;
const DANGER: u32 = 0xd95757;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation {
    Idle,
    LoadingCatalog,
    PreparingFirmware,
    CheckingDevice,
    BuildingPlan,
    Flashing,
    Rebooting,
}

impl Operation {
    fn busy(self) -> bool {
        self != Self::Idle
    }
}

#[derive(Clone, Copy, Debug)]
enum ToggleKind {
    WipeData,
    BothSlots,
    DisableAvb,
    Acknowledge,
}

struct FlasherApp {
    bridge: CoreBridge,
    releases: Vec<FirmwareRelease>,
    selected_release: Option<usize>,
    stage: PipelineStage,
    operation: Operation,
    options: FlashOptions,
    download_progress: BTreeMap<String, (u64, u64)>,
    extraction_progress: BTreeMap<String, (u64, u64)>,
    verification_progress: BTreeMap<String, (u64, u64)>,
    download_total: u64,
    extraction_total: u64,
    verification_total: u64,
    logs: VecDeque<String>,
    device: Option<DeviceStatus>,
    firmware: Option<FirmwareStatus>,
    plan_lines: Vec<String>,
    plan_warnings: Vec<String>,
    plan_acknowledged: bool,
    plan_id: Option<String>,
    plan_valid_for_flash: bool,
    last_flash_serial: Option<String>,
    flash_step: Option<(usize, usize, String)>,
    flash_complete: bool,
    last_device_poll: Instant,
}

#[derive(Clone, Debug)]
struct DeviceStatus {
    serial: String,
    product: Option<String>,
    userspace_fastboot: bool,
    validation_error: Option<String>,
}

#[derive(Clone, Debug)]
struct FirmwareStatus {
    build: String,
    directory: PathBuf,
    image_count: usize,
}

impl FlasherApp {
    fn new(bridge: CoreBridge, cx: &mut Context<Self>) -> Self {
        let mut app = Self {
            bridge,
            releases: Vec::new(),
            selected_release: None,
            stage: PipelineStage::Idle,
            operation: Operation::LoadingCatalog,
            options: FlashOptions::default(),
            download_progress: BTreeMap::new(),
            extraction_progress: BTreeMap::new(),
            verification_progress: BTreeMap::new(),
            download_total: 0,
            extraction_total: 0,
            verification_total: 0,
            logs: VecDeque::new(),
            device: None,
            firmware: None,
            plan_lines: Vec::new(),
            plan_warnings: Vec::new(),
            plan_acknowledged: false,
            plan_id: None,
            plan_valid_for_flash: false,
            last_flash_serial: None,
            flash_step: None,
            flash_complete: false,
            last_device_poll: Instant::now() - Duration::from_secs(10),
        };
        app.bridge
            .commands
            .send(WorkerCommand::LoadCatalog)
            .expect("worker command channel must accept LoadCatalog");
        app.push_log("Loading Nothing Archive release catalog");

        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(150))
                    .await;
                let alive = this.update(cx, |app, cx| {
                    let events = app.bridge.drain_events();
                    if !events.is_empty() {
                        for event in events {
                            app.handle_event(event);
                        }
                        cx.notify();
                    }
                    app.poll_device_if_needed();
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();

        app
    }

    fn push_log(&mut self, message: impl Into<String>) {
        self.logs.push_front(message.into());
        while self.logs.len() > 400 {
            self.logs.pop_back();
        }
    }

    fn poll_device_if_needed(&mut self) {
        if self.operation != Operation::Idle
            || self.last_device_poll.elapsed() < Duration::from_secs(3)
        {
            return;
        }
        self.last_device_poll = Instant::now();
        let _ = self.bridge.commands.send(WorkerCommand::CheckDevice);
    }

    fn send_operation(&mut self, operation: Operation, command: WorkerCommand) {
        if self.operation.busy() {
            self.push_log("Another operation is already running");
            return;
        }
        if self.bridge.commands.send(command).is_ok() {
            self.operation = operation;
        } else {
            self.push_log("Core worker is unavailable");
        }
    }

    fn handle_event(&mut self, event: CoreEvent) {
        match event {
            CoreEvent::Log { level, message } => {
                let prefix = match level {
                    LogLevel::Info => "info",
                    LogLevel::Warning => "warning",
                    LogLevel::Error => "error",
                };
                self.push_log(format!("[{prefix}] {message}"));
            }
            CoreEvent::Stage(stage) => {
                self.stage = stage;
                self.push_log(format!("Stage: {}", stage.label()));
            }
            CoreEvent::CatalogLoaded { total, complete } => {
                self.operation = Operation::Idle;
                self.push_log(format!(
                    "Catalog loaded: {complete} flashable of {total} Pong releases"
                ));
                if self.selected_release.is_none() {
                    self.selected_release =
                        self.releases.iter().position(|release| release.complete);
                }
            }
            CoreEvent::CatalogReleases { releases } => {
                self.releases = releases;
            }
            CoreEvent::FirmwarePrepared {
                build,
                directory,
                image_count,
            } => {
                self.operation = Operation::Idle;
                self.flash_complete = false;
                self.clear_plan();
                self.flash_step = None;
                self.firmware = Some(FirmwareStatus {
                    build: build.clone(),
                    directory,
                    image_count,
                });
                self.push_log(format!(
                    "Firmware {build} is verified and ready ({image_count} images)"
                ));
            }
            CoreEvent::PlanPreview {
                lines,
                warnings,
                plan_id,
            } => {
                self.operation = Operation::Idle;
                self.plan_lines = lines;
                self.plan_warnings = warnings;
                self.plan_id = Some(plan_id);
                self.plan_valid_for_flash = true;
                self.plan_acknowledged = false;
                self.push_log("Flash plan generated; review it before confirming");
            }
            CoreEvent::DownloadBatchStarted { total_bytes, .. } => {
                self.download_total = total_bytes;
            }
            CoreEvent::ExtractionBatchStarted { total_bytes } => {
                self.extraction_total = total_bytes;
            }
            CoreEvent::VerificationBatchStarted { total_bytes, .. } => {
                self.verification_total = total_bytes;
                self.verification_progress.clear();
            }
            CoreEvent::DownloadStarted { asset, total_bytes } => {
                self.download_progress.insert(asset, (0, total_bytes));
            }
            CoreEvent::DownloadProgress {
                asset,
                downloaded_bytes,
                total_bytes,
            } => {
                self.download_progress
                    .insert(asset, (downloaded_bytes, total_bytes));
            }
            CoreEvent::DownloadFinished { asset } => {
                if let Some((_, total)) = self.download_progress.get(&asset).copied() {
                    self.download_progress.insert(asset.clone(), (total, total));
                }
                self.push_log(format!("Downloaded {asset}"));
            }
            CoreEvent::ExtractionStarted {
                archive,
                total_bytes,
            } => {
                self.extraction_progress.insert(archive, (0, total_bytes));
            }
            CoreEvent::ExtractionProgress {
                archive,
                processed_bytes,
                total_bytes,
            } => {
                self.extraction_progress
                    .insert(archive, (processed_bytes, total_bytes));
            }
            CoreEvent::ExtractionFinished { archive } => {
                if let Some((_, total)) = self.extraction_progress.get(&archive).copied() {
                    self.extraction_progress
                        .insert(archive.clone(), (total, total));
                }
                self.push_log(format!("Extracted {archive}"));
            }
            CoreEvent::VerificationStarted { file, total_bytes } => {
                self.verification_progress.insert(file, (0, total_bytes));
            }
            CoreEvent::VerificationProgress {
                file,
                processed_bytes,
                total_bytes,
            } => {
                self.verification_progress
                    .insert(file, (processed_bytes, total_bytes));
            }
            CoreEvent::VerificationFinished { file } => {
                if let Some((_, total)) = self.verification_progress.get(&file).copied() {
                    self.verification_progress
                        .insert(file.clone(), (total, total));
                }
            }
            CoreEvent::DeviceWaiting => {
                self.device = None;
            }
            CoreEvent::DeviceConnected {
                serial,
                product,
                userspace_fastboot,
                validation_error,
            } => {
                if self.operation == Operation::CheckingDevice {
                    self.operation = Operation::Idle;
                }
                self.device = Some(DeviceStatus {
                    serial,
                    product,
                    userspace_fastboot,
                    validation_error,
                });
            }
            CoreEvent::DeviceDisconnected => {
                if self.operation == Operation::CheckingDevice {
                    self.operation = Operation::Idle;
                }
                self.device = None;
            }
            CoreEvent::FlashStepStarted {
                index,
                total,
                description,
            } => {
                self.flash_step = Some((index, total, description.clone()));
                self.push_log(format!("Flash step {index}/{total}: {description}"));
            }
            CoreEvent::FlashStepFinished { .. } => {}
            CoreEvent::FlashOutput { line } => {
                for line in line.replace('\r', "\n").lines() {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        self.push_log(trimmed.to_string());
                    }
                }
            }
            CoreEvent::FlashFinished => {
                self.operation = Operation::Idle;
                self.flash_complete = true;
                self.plan_acknowledged = false;
                self.plan_valid_for_flash = false;
                self.plan_id = None;
                self.push_log(
                    "Flashing completed successfully. Generate and confirm a fresh plan before flashing again.",
                );
            }
            CoreEvent::FlashAborted { reason } => {
                self.operation = Operation::Idle;
                self.stage = PipelineStage::Aborted;
                self.flash_complete = false;
                self.plan_acknowledged = false;
                self.plan_valid_for_flash = false;
                self.plan_id = None;
                self.push_log(format!("Flashing aborted: {reason}"));
            }
            CoreEvent::OperationFailed { .. } => {
                if self.operation != Operation::Flashing {
                    self.operation = Operation::Idle;
                }
            }
            CoreEvent::Rebooted => {
                self.operation = Operation::Idle;
                self.device = None;
                self.push_log("Reboot command completed");
            }
        }
    }

    fn selected_release(&self) -> Option<&FirmwareRelease> {
        self.selected_release
            .and_then(|index| self.releases.get(index))
    }

    fn clear_plan(&mut self) {
        self.plan_lines.clear();
        self.plan_warnings.clear();
        self.plan_acknowledged = false;
        self.plan_id = None;
        self.plan_valid_for_flash = false;
        self.flash_complete = false;
    }

    fn invalidate_plan_acknowledgement(&mut self) {
        self.plan_acknowledged = false;
        self.plan_id = None;
        self.plan_valid_for_flash = false;
    }

    fn set_toggle(&mut self, kind: ToggleKind) {
        match kind {
            ToggleKind::WipeData => {
                self.options.wipe_data = !self.options.wipe_data;
                self.clear_plan();
            }
            ToggleKind::BothSlots => {
                self.options.flash_both_slots = !self.options.flash_both_slots;
                self.clear_plan();
            }
            ToggleKind::DisableAvb => {
                self.options.disable_avb = !self.options.disable_avb;
                self.clear_plan();
            }
            ToggleKind::Acknowledge => {
                if !self.plan_lines.is_empty() && self.plan_valid_for_flash {
                    self.plan_acknowledged = !self.plan_acknowledged;
                }
            }
        }
    }

    fn device_ready(&self) -> bool {
        self.device
            .as_ref()
            .map(|device| {
                device.validation_error.is_none()
                    && device
                        .product
                        .as_deref()
                        .map(|product| !product.trim().is_empty())
                        .unwrap_or(false)
            })
            .unwrap_or(false)
    }

    fn can_flash(&self) -> bool {
        self.firmware.is_some()
            && self.device_ready()
            && !self.plan_lines.is_empty()
            && self.plan_acknowledged
            && self.plan_valid_for_flash
            && self.plan_id.is_some()
            && !self.operation.busy()
    }

    fn aggregate_progress(map: &BTreeMap<String, (u64, u64)>) -> (u64, u64) {
        map.values()
            .fold((0, 0), |(done, total), (d, t)| (done + d, total + t))
    }
}

fn card() -> Div {
    div()
        .flex()
        .flex_col()
        .gap_3()
        .p_4()
        .bg(rgb(PANEL))
        .border_1()
        .border_color(rgb(BORDER))
        .rounded_lg()
}

fn button(label: &'static str, enabled: bool, destructive: bool) -> Div {
    let color = if !enabled {
        rgb(0x202632)
    } else if destructive {
        rgb(DANGER)
    } else {
        rgb(ACCENT)
    };
    div()
        .px_3()
        .py_2()
        .rounded_md()
        .bg(color)
        .text_color(rgb(if enabled { 0xffffff } else { MUTED }))
        .text_sm()
        .when(enabled, |this| {
            this.cursor_pointer().hover(|style| style.opacity(0.86))
        })
        .child(label)
}

fn section_title(title: &'static str) -> Div {
    div().text_sm().text_color(rgb(MUTED)).child(title)
}

fn progress_bar(fraction: f32) -> Div {
    div().h_2().w_full().rounded_full().bg(rgb(0x252b36)).child(
        div()
            .h_full()
            .w(relative(fraction.clamp(0.0, 1.0)))
            .rounded_full()
            .bg(rgb(ACCENT)),
    )
}

fn progress_line(label: String, map: &BTreeMap<String, (u64, u64)>, batch_total: u64) -> Div {
    let (done, item_total) = FlasherApp::aggregate_progress(map);
    let total = batch_total.max(item_total);
    let fraction = if total > 0 {
        done as f32 / total as f32
    } else {
        0.0
    };
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex()
                .justify_between()
                .text_xs()
                .text_color(rgb(MUTED))
                .child(label)
                .child(format!(
                    "{:.1}% ({:.2}/{:.2} GiB)",
                    fraction * 100.0,
                    done as f64 / 1_073_741_824.0,
                    total as f64 / 1_073_741_824.0
                )),
        )
        .child(progress_bar(fraction))
}

fn toggle_row(
    label: &'static str,
    detail: &'static str,
    value: bool,
    kind: ToggleKind,
    cx: &mut Context<FlasherApp>,
) -> Stateful<Div> {
    div()
        .id(match kind {
            ToggleKind::WipeData => "toggle-wipe",
            ToggleKind::BothSlots => "toggle-slots",
            ToggleKind::DisableAvb => "toggle-avb",
            ToggleKind::Acknowledge => "toggle-acknowledge",
        })
        .flex()
        .items_center()
        .gap_3()
        .p_2()
        .rounded_md()
        .cursor_pointer()
        .hover(|style| style.bg(rgb(PANEL_ALT)))
        .on_click(cx.listener(move |this, _, _, cx| {
            if !this.operation.busy() {
                this.set_toggle(kind);
                cx.notify();
            }
        }))
        .child(
            div()
                .w_5()
                .h_5()
                .rounded_sm()
                .border_1()
                .border_color(rgb(if value { ACCENT } else { BORDER }))
                .bg(rgb(if value { ACCENT } else { PANEL_ALT }))
                .flex()
                .justify_center()
                .items_center()
                .text_xs()
                .text_color(rgb(0xffffff))
                .child(if value { "✓" } else { "" }),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .child(div().text_sm().text_color(rgb(TEXT)).child(label))
                .child(div().text_xs().text_color(rgb(MUTED)).child(detail)),
        )
}

impl Render for FlasherApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.operation.busy();
        let selected = self.selected_release().cloned();
        let firmware_ready = self.firmware.is_some();
        let device_ready = self.device_ready();
        let can_download = selected
            .as_ref()
            .map(|release| release.complete)
            .unwrap_or(false)
            && !busy;
        let can_plan = firmware_ready && !busy;
        let can_flash = self.can_flash();

        let release_rows = self
            .releases
            .iter()
            .enumerate()
            .map(|(index, release)| {
                let selected_row = self.selected_release == Some(index);
                let complete = release.complete;
                div()
                    .id(("release", index))
                    .p_3()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(if selected_row { ACCENT } else { BORDER }))
                    .bg(rgb(if selected_row { 0x182234 } else { PANEL_ALT }))
                    .cursor_pointer()
                    .when(!complete, |this| this.opacity(0.45))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if complete && !busy {
                            if this.selected_release != Some(index) {
                                this.firmware = None;
                                this.device = None;
                                this.flash_complete = false;
                                this.flash_step = None;
                            }
                            this.selected_release = Some(index);
                            this.clear_plan();
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(TEXT))
                                    .child(release.version.clone()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(if complete { SUCCESS } else { WARNING }))
                                    .child(if complete { "flashable" } else { "incomplete" }),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .child(release.published_at.chars().take(10).collect::<String>()),
                    )
                    .when_some(release.unavailable_reason.clone(), |this, reason| {
                        this.child(div().text_xs().text_color(rgb(WARNING)).child(reason))
                    })
            })
            .collect::<Vec<_>>();

        let plan_preview = if self.plan_lines.is_empty() {
            div().text_sm().text_color(rgb(MUTED)).child(
                "Generate a flash plan after firmware verification. The exact fastboot sequence will appear here.",
            )
        } else {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .children(self.plan_warnings.iter().map(|warning| {
                    div()
                        .text_xs()
                        .text_color(rgb(WARNING))
                        .child(format!("Warning: {warning}"))
                }))
                .child(
                    div().flex().flex_col().gap_1().children(
                        self.plan_lines
                            .iter()
                            .map(|line| div().text_xs().text_color(rgb(TEXT)).child(line.clone())),
                    ),
                )
        };

        let log_rows = self.logs.iter().map(|line| {
            div()
                .text_xs()
                .text_color(rgb(0xb9c2cf))
                .child(line.clone())
        });

        let mut root = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .p_4()
            .gap_4()
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(div().text_xl().child("Nothing Flasher"))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(MUTED))
                                    .child("Nothing Phone (2) • Pong • strict fastboot mode"),
                            ),
                    )
                    .child(
                        div()
                            .px_3()
                            .py_1()
                            .rounded_full()
                            .bg(rgb(PANEL_ALT))
                            .text_xs()
                            .text_color(rgb(match self.stage {
                                PipelineStage::Success => SUCCESS,
                                PipelineStage::Aborted => DANGER,
                                _ => ACCENT,
                            }))
                            .child(self.stage.label()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap_4()
                    .flex_grow(1.0)
                    .min_h(px(0.))
                    .child(
                        card()
                            .w(px(330.))
                            .min_h(px(0.))
                            .child(section_title("AVAILABLE NOTHING OS BUILDS"))
                            .child(
                                div()
                                    .id("release-list")
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .overflow_scroll()
                                    .flex_grow(1.0)
                                    .children(release_rows),
                            )
                            .child(
                                div()
                                    .id("download-button")
                                    .when(can_download, |this| {
                                        this.on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(release) = this.selected_release().cloned() {
                                                this.download_progress.clear();
                                                this.extraction_progress.clear();
                                                this.verification_progress.clear();
                                                this.clear_plan();
                                                this.flash_step = None;
                                                this.firmware = None;
                                                this.send_operation(
                                                    Operation::PreparingFirmware,
                                                    WorkerCommand::PrepareFirmware { release },
                                                );
                                                cx.notify();
                                            }
                                        }))
                                    })
                                    .child(button("Download, extract & verify", can_download, false)),
                            )
                            .child(
                                div()
                                    .id("reload-catalog")
                                    .when(!busy, |this| {
                                        this.on_click(cx.listener(|this, _, _, cx| {
                                            this.releases.clear();
                                            this.selected_release = None;
                                            this.clear_plan();
                                            this.firmware = None;
                                            this.device = None;
                                            this.flash_complete = false;
                                            this.send_operation(
                                                Operation::LoadingCatalog,
                                                WorkerCommand::LoadCatalog,
                                            );
                                            cx.notify();
                                        }))
                                    })
                                    .child(button("Reload catalog", !busy, false)),
                            ),
                    )
                    .child(
                        div()
                            .id("right-pane")
                            .overflow_scroll()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .flex_grow(1.0)
                            .min_w(px(0.))
                            .min_h(px(0.))
                            .child(
                                card()
                                    .child(section_title("PREPARATION PROGRESS"))
                                    .child(progress_line(
                                        "Downloads".into(),
                                        &self.download_progress,
                                        self.download_total,
                                    ))
                                    .child(progress_line(
                                        "Extraction".into(),
                                        &self.extraction_progress,
                                        self.extraction_total,
                                    ))
                                    .child(progress_line(
                                        "SHA-256 verification".into(),
                                        &self.verification_progress,
                                        self.verification_total,
                                    ))
                                    .when_some(self.firmware.clone(), |this, firmware| {
                                        this.child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(SUCCESS))
                                                .child(format!(
                                                    "Ready: {} • {} verified images • {}",
                                                    firmware.build,
                                                    firmware.image_count,
                                                    firmware.directory.display()
                                                )),
                                        )
                                    }),
                            )
                            .child(
                                card()
                                    .child(section_title("DEVICE"))
                                    .child(
                                        div()
                                            .flex()
                                            .justify_between()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .text_color(rgb(if device_ready { SUCCESS } else { WARNING }))
                                                    .child(if let Some(device) = &self.device {
                                                        format!(
                                                            "{} • {} • {}",
                                                            device.serial,
                                                            device.product.as_deref().unwrap_or("unknown product"),
                                                            if device.userspace_fastboot { "fastbootd" } else { "bootloader fastboot" }
                                                        )
                                                    } else {
                                                        "No compatible fastboot device detected".to_string()
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(WARNING))
                                                    .child(
                                                        self.device
                                                            .as_ref()
                                                            .and_then(|device| device.validation_error.clone())
                                                            .unwrap_or_default(),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .id("check-device")
                                                    .when(!busy, |this| {
                                                        this.on_click(cx.listener(|this, _, _, cx| {
                                                            this.last_device_poll = Instant::now();
                                                            this.send_operation(
                                                                Operation::CheckingDevice,
                                                                WorkerCommand::CheckDevice,
                                                            );
                                                            cx.notify();
                                                        }))
                                                    })
                                                    .child(button("Refresh", !busy, false)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(MUTED))
                                            .child("Connect the phone in fastboot mode with an unlocked bootloader. The app validates product=pong before flashing."),
                                    ),
                            )
                            .child(
                                card()
                                    .child(section_title("EXPERT FLASH OPTIONS"))
                                    .child(toggle_row(
                                        "Wipe userdata and metadata",
                                        "Recommended for stock restoration; destroys all user data",
                                        self.options.wipe_data,
                                        ToggleKind::WipeData,
                                        cx,
                                    ))
                                    .child(toggle_row(
                                        "Flash boot/firmware/vbmeta on both slots",
                                        "Mirrors upstream behavior; logical images still flash only to slot A",
                                        self.options.flash_both_slots,
                                        ToggleKind::BothSlots,
                                        cx,
                                    ))
                                    .child(toggle_row(
                                        "Disable Android Verified Boot",
                                        "Required only for modified images; prevents safe bootloader relocking",
                                        self.options.disable_avb,
                                        ToggleKind::DisableAvb,
                                        cx,
                                    ))
                                    .child(
                                        div()
                                            .flex()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .id("build-plan")
                                                    .when(can_plan, |this| {
                                                        this.on_click(cx.listener(|this, _, _, cx| {
                                                            let options = this.options;
                                                            this.send_operation(
                                                                Operation::BuildingPlan,
                                                                WorkerCommand::BuildPlan { options },
                                                            );
                                                            cx.notify();
                                                        }))
                                                    })
                                                    .child(button("Generate exact flash plan", can_plan, false)),
                                            )
                                            .child(
                                                div()
                                                    .id("confirm-flash")
                                                    .when(can_flash, |this| {
                                                        this.on_click(cx.listener(|this, _, _, cx| {
                                                            if !this.can_flash() {
                                                                return;
                                                            }
                                                            let options = this.options;
                                                            let Some(serial) = this
                                                                .device
                                                                .as_ref()
                                                                .map(|device| device.serial.clone())
                                                            else {
                                                                this.push_log("Cannot flash without a validated connected device");
                                                                cx.notify();
                                                                return;
                                                            };
                                                            let Some(plan_id) = this.plan_id.clone() else {
                                                                this.push_log("Cannot flash without a generated plan");
                                                                cx.notify();
                                                                return;
                                                            };
                                                            this.flash_complete = false;
                                                            this.verification_progress.clear();
                                                            this.invalidate_plan_acknowledgement();
                                                            this.last_flash_serial = Some(serial.clone());
                                                            this.send_operation(
                                                                Operation::Flashing,
                                                                WorkerCommand::Flash { options, serial, plan_id },
                                                            );
                                                            cx.notify();
                                                        }))
                                                    })
                                                    .child(button("CONFIRM FLASH", can_flash, true)),
                                            ),
                                    ),
                            )
                            .child(
                                card()
                                    .child(section_title("FLASH PLAN REVIEW"))
                                    .child(plan_preview)
                                    .when(!self.plan_lines.is_empty(), |this| {
                                        this.child(toggle_row(
                                            "I reviewed the exact plan and accept the risk",
                                            "Strict mode aborts on the first failure; no continue-after-error override exists",
                                            self.plan_acknowledged,
                                            ToggleKind::Acknowledge,
                                            cx,
                                        ))
                                    })
                                    .when_some(self.flash_step.clone(), |this, (index, total, description)| {
                                        this.child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .gap_1()
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .text_color(rgb(ACCENT))
                                                        .child(format!("Step {index}/{total}: {description}")),
                                                )
                                                .child(progress_bar(index as f32 / total as f32)),
                                        )
                                    })
                                    .when(self.flash_complete, |this| {
                                        this.child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_3()
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .text_color(rgb(SUCCESS))
                                                        .child("Flash completed successfully"),
                                                )
                                                .child(
                                                    div()
                                                        .id("reboot-system")
                                                        .when(!busy, |this| {
                                                            this.on_click(cx.listener(|this, _, _, cx| {
                                                                let serial = this.last_flash_serial.clone().or_else(|| {
                                                                    this.device.as_ref().map(|device| device.serial.clone())
                                                                });
                                                                if let Some(serial) = serial {
                                                                    this.send_operation(
                                                                        Operation::Rebooting,
                                                                        WorkerCommand::RebootSystem { serial },
                                                                    );
                                                                } else {
                                                                    this.push_log("No flashed device serial available to reboot");
                                                                }
                                                                cx.notify();
                                                            }))
                                                        })
                                                        .child(button("Reboot system", !busy, false)),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(rgb(MUTED))
                                                        .child("or leave the phone in fastboot mode"),
                                                ),
                                        )
                                    }),
                            ),
                    ),
            )
            .child(
                card()
                    .h(px(190.))
                    .child(section_title("LIVE LOG"))
                    .child(
                        div()
                            .id("log-view")
                            .overflow_scroll()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .children(log_rows),
                    ),
            );

        root = root.child(div().h(px(0.)));
        root
    }
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("--flash-worker") {
        let Some(job_path) = args.next() else {
            eprintln!("usage: nothing-flasher --flash-worker <flash-job.json>");
            std::process::exit(2);
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("flash worker runtime must start");
        if let Err(error) =
            runtime.block_on(flash_worker::flash_worker_main(PathBuf::from(job_path)))
        {
            eprintln!("flash worker failed: {error}");
            std::process::exit(1);
        }
        return;
    }

    application().run(|cx: &mut App| {
        let bridge = CoreBridge::start();
        let bounds = Bounds::centered(None, size(px(1220.), px(860.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            move |window, cx| {
                let view = cx.new(|cx| FlasherApp::new(bridge.clone(), cx));
                let weak_view = view.downgrade();
                window.on_window_should_close(cx, move |_, cx| {
                    weak_view
                        .update(cx, |app, cx| {
                            if app.operation == Operation::Flashing {
                                app.push_log("Window close is disabled while flashing; an isolated helper continues safely even if the app exits");
                                cx.notify();
                                false
                            } else {
                                true
                            }
                        })
                        .unwrap_or(true)
                });
                view
            },
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app() -> FlasherApp {
        FlasherApp {
            bridge: CoreBridge::start(),
            releases: Vec::new(),
            selected_release: None,
            stage: PipelineStage::FirmwareReady,
            operation: Operation::Idle,
            options: FlashOptions::default(),
            download_progress: BTreeMap::new(),
            extraction_progress: BTreeMap::new(),
            verification_progress: BTreeMap::new(),
            download_total: 0,
            extraction_total: 0,
            verification_total: 0,
            logs: VecDeque::new(),
            device: Some(DeviceStatus {
                serial: "SERIAL1".into(),
                product: Some("pong".into()),
                userspace_fastboot: false,
                validation_error: None,
            }),
            firmware: Some(FirmwareStatus {
                build: "Pong_test".into(),
                directory: PathBuf::from("/tmp/test"),
                image_count: 36,
            }),
            plan_lines: Vec::new(),
            plan_warnings: Vec::new(),
            plan_acknowledged: false,
            plan_id: None,
            plan_valid_for_flash: false,
            last_flash_serial: None,
            flash_step: None,
            flash_complete: false,
            last_device_poll: Instant::now(),
        }
    }

    fn plan_preview(id: &str) -> CoreEvent {
        CoreEvent::PlanPreview {
            lines: vec!["1. Set active slot to A".into()],
            warnings: vec![],
            plan_id: id.into(),
        }
    }

    #[test]
    fn confirm_flash_requires_plan_and_acknowledgement() {
        let mut app = test_app();
        assert!(!app.can_flash());

        app.handle_event(plan_preview("plan-1"));
        assert!(!app.can_flash());

        app.set_toggle(ToggleKind::Acknowledge);
        assert!(app.can_flash());
    }

    #[test]
    fn flash_success_and_abort_invalidate_confirmation() {
        let mut app = test_app();
        app.handle_event(plan_preview("plan-1"));
        app.set_toggle(ToggleKind::Acknowledge);
        assert!(app.can_flash());

        app.handle_event(CoreEvent::FlashFinished);
        assert!(!app.can_flash());
        assert!(app.flash_complete);
        assert!(!app.plan_acknowledged);

        app.handle_event(plan_preview("plan-2"));
        app.set_toggle(ToggleKind::Acknowledge);
        assert!(app.can_flash());

        app.handle_event(CoreEvent::FlashAborted {
            reason: "boom".into(),
        });
        assert!(!app.can_flash());
        assert!(!app.flash_complete);
        assert_eq!(app.stage, PipelineStage::Aborted);
    }

    #[test]
    fn option_or_firmware_change_clears_plan() {
        let mut app = test_app();
        app.handle_event(plan_preview("plan-1"));
        app.set_toggle(ToggleKind::Acknowledge);
        assert!(app.can_flash());

        app.set_toggle(ToggleKind::DisableAvb);
        assert!(!app.can_flash());
        assert!(app.plan_lines.is_empty());

        app.handle_event(plan_preview("plan-3"));
        app.set_toggle(ToggleKind::Acknowledge);
        assert!(app.can_flash());
        app.handle_event(CoreEvent::FirmwarePrepared {
            build: "Pong_other".into(),
            directory: PathBuf::from("/tmp/other"),
            image_count: 36,
        });
        assert!(!app.can_flash());
        assert!(app.plan_lines.is_empty());
    }

    #[test]
    fn core_validation_error_blocks_flash_even_when_product_is_pong() {
        let mut app = test_app();
        app.handle_event(plan_preview("plan-1"));
        app.set_toggle(ToggleKind::Acknowledge);

        app.device.as_mut().unwrap().validation_error = Some("bootloader locked".into());
        assert!(!app.can_flash());

        app.device.as_mut().unwrap().validation_error = None;
        app.device.as_mut().unwrap().product = None;
        assert!(!app.can_flash());
    }

    #[test]
    fn unrelated_operation_failed_does_not_unlock_flashing_state() {
        let mut app = test_app();
        app.handle_event(plan_preview("plan-1"));
        app.set_toggle(ToggleKind::Acknowledge);
        app.operation = Operation::Flashing;

        app.handle_event(CoreEvent::OperationFailed {
            reason: "stale device check".into(),
        });
        assert_eq!(app.operation, Operation::Flashing);

        app.handle_event(CoreEvent::FlashAborted {
            reason: "flash failed".into(),
        });
        assert_eq!(app.operation, Operation::Idle);
        assert!(!app.can_flash());
    }
}
