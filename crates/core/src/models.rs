use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct DeviceProfile {
    pub codename: &'static str,
    pub display_name: &'static str,
    pub boot_partitions: &'static [&'static str],
    pub firmware_partitions: &'static [&'static str],
    pub logical_partitions: &'static [&'static str],
    pub vbmeta_partitions: &'static [&'static str],
    pub super_empty_url: &'static str,
    pub super_empty_file_name: &'static str,
    pub super_empty_sha256: &'static str,
    pub super_empty_size: u64,
}

impl DeviceProfile {
    pub fn required_images(&self) -> Vec<String> {
        self.boot_partitions
            .iter()
            .chain(self.firmware_partitions.iter())
            .chain(self.logical_partitions.iter())
            .chain(self.vbmeta_partitions.iter())
            .chain(["vbmeta"].iter())
            .map(|name| format!("{name}.img"))
            .collect()
    }
}

pub fn pong_profile() -> DeviceProfile {
    DeviceProfile {
        codename: "pong",
        display_name: "Nothing Phone (2)",
        boot_partitions: &["boot", "vendor_boot", "dtbo", "recovery"],
        firmware_partitions: &[
            "abl",
            "aop",
            "aop_config",
            "bluetooth",
            "cpucp",
            "devcfg",
            "dsp",
            "featenabler",
            "hyp",
            "imagefv",
            "keymaster",
            "modem",
            "multiimgoem",
            "multiimgqti",
            "qupfw",
            "qweslicstore",
            "shrm",
            "tz",
            "uefi",
            "uefisecapp",
            "xbl",
            "xbl_config",
            "xbl_ramdump",
        ],
        logical_partitions: &[
            "system",
            "system_ext",
            "product",
            "vendor",
            "vendor_dlkm",
            "odm",
        ],
        vbmeta_partitions: &["vbmeta_system", "vbmeta_vendor"],
        super_empty_url: "https://archive.org/download/nothing-archive/spike0en/fullota/pong/super_empty_pong.img",
        super_empty_file_name: "super_empty_pong.img",
        super_empty_sha256: "f0bc199485ea7d8cf9ae60deb09590db4aed666b830e72620fa426e842bfbadc",
        super_empty_size: 5184,
    }
}

pub fn device_registry() -> Vec<DeviceProfile> {
    vec![pong_profile()]
}

pub fn profile_for_codename(codename: &str) -> Option<DeviceProfile> {
    device_registry()
        .into_iter()
        .find(|profile| profile.codename.eq_ignore_ascii_case(codename))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub size: u64,
    pub download_url: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum AssetKind {
    HashManifest,
    BootArchive,
    FirmwareArchive,
    LogicalArchiveSingle,
    LogicalArchivePart(u32),
    LegacyArchive,
    Other,
}

impl ReleaseAsset {
    pub fn kind(&self) -> AssetKind {
        if self.name.ends_with("-hash.sha256") {
            return AssetKind::HashManifest;
        }
        if self.name.ends_with("-image-boot.tar.zst") {
            return AssetKind::BootArchive;
        }
        if self.name.ends_with("-image-firmware.tar.zst") {
            return AssetKind::FirmwareArchive;
        }
        if self.name.ends_with("-image-logical.tar.zst") {
            return AssetKind::LogicalArchiveSingle;
        }
        if self.name.contains("-image-logical.tar.zst.")
            && let Some(raw) = self.name.rsplit('.').next()
            && raw.len() == 3
            && raw.bytes().all(|b| b.is_ascii_digit())
            && let Ok(index) = raw.parse::<u32>()
        {
            return AssetKind::LogicalArchivePart(index);
        }
        if self.name.ends_with(".7z") || self.name.contains(".7z.") {
            return AssetKind::LegacyArchive;
        }
        AssetKind::Other
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FirmwareRelease {
    pub tag: String,
    pub version: String,
    pub published_at: String,
    pub assets: Vec<ReleaseAsset>,
    pub complete: bool,
    pub unavailable_reason: Option<String>,
}

impl FirmwareRelease {
    pub fn asset(&self, kind: AssetKind) -> Option<&ReleaseAsset> {
        self.assets.iter().find(|asset| asset.kind() == kind)
    }

    pub fn logical_parts(&self) -> Vec<&ReleaseAsset> {
        let mut parts: Vec<_> = self
            .assets
            .iter()
            .filter(|asset| matches!(asset.kind(), AssetKind::LogicalArchivePart(_)))
            .collect();
        parts.sort_by_key(|asset| match asset.kind() {
            AssetKind::LogicalArchivePart(index) => index,
            _ => u32::MAX,
        });
        parts
    }

    pub fn downloadable_assets(&self) -> Vec<&ReleaseAsset> {
        self.assets
            .iter()
            .filter(|asset| {
                matches!(
                    asset.kind(),
                    AssetKind::HashManifest
                        | AssetKind::BootArchive
                        | AssetKind::FirmwareArchive
                        | AssetKind::LogicalArchiveSingle
                        | AssetKind::LogicalArchivePart(_)
                )
            })
            .collect()
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FlashOptions {
    pub wipe_data: bool,
    pub flash_both_slots: bool,
    pub disable_avb: bool,
}

impl Default for FlashOptions {
    fn default() -> Self {
        Self {
            wipe_data: true,
            flash_both_slots: false,
            disable_avb: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VerificationReport {
    pub build: String,
    pub directory: PathBuf,
    pub files: Vec<VerifiedImage>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VerifiedImage {
    pub file_name: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PipelineStage {
    Idle,
    CatalogReady,
    Downloading,
    Extracting,
    Verifying,
    FirmwareReady,
    DevicePreflight,
    PlanConfirmed,
    FlashingBootloader,
    WaitingForFastbootd,
    FlashingFirmware,
    FlashingLogical,
    Success,
    Aborted,
}

impl PipelineStage {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::CatalogReady => "Catalog ready",
            Self::Downloading => "Downloading",
            Self::Extracting => "Extracting",
            Self::Verifying => "Verifying",
            Self::FirmwareReady => "Firmware ready",
            Self::DevicePreflight => "Device preflight",
            Self::PlanConfirmed => "Plan confirmed",
            Self::FlashingBootloader => "Flashing bootloader partitions",
            Self::WaitingForFastbootd => "Waiting for fastbootd",
            Self::FlashingFirmware => "Flashing firmware partitions",
            Self::FlashingLogical => "Flashing logical partitions",
            Self::Success => "Success",
            Self::Aborted => "Aborted",
        }
    }
}
