use crate::error::{CoreError, Result};
use crate::progress::{EventSink, LogLevel, log};
use sha1::{Digest, Sha1};
use std::io::Cursor;
use std::path::{Path, PathBuf};

const REPOSITORY_XML: &str = "https://dl.google.com/android/repository/repository2-3.xml";
const REPOSITORY_BASE: &str = "https://dl.google.com/android/repository/";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlatformToolsPackage {
    pub revision: String,
    pub url: String,
    pub sha1: String,
    pub size: u64,
}

pub struct FastbootInstallation {
    pub fastboot_path: PathBuf,
    pub source: FastbootSource,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FastbootSource {
    SystemPath,
    DownloadedCache,
}

pub async fn ensure_fastboot(
    cache_dir: impl AsRef<Path>,
    sink: EventSink,
) -> Result<FastbootInstallation> {
    if let Some(path) = find_fastboot_in_path() {
        validate_fastboot(&path)?;
        log(
            &sink,
            LogLevel::Info,
            format!("Using existing fastboot at {}", path.display()),
        );
        return Ok(FastbootInstallation {
            fastboot_path: path,
            source: FastbootSource::SystemPath,
        });
    }

    let cache_dir = cache_dir.as_ref().join("platform-tools");
    std::fs::create_dir_all(&cache_dir)?;
    let fastboot_path = cache_dir.join("fastboot");
    if fastboot_path.exists() && validate_fastboot(&fastboot_path).is_ok() {
        log(
            &sink,
            LogLevel::Info,
            format!("Using cached fastboot at {}", fastboot_path.display()),
        );
        return Ok(FastbootInstallation {
            fastboot_path,
            source: FastbootSource::DownloadedCache,
        });
    }

    log(
        &sink,
        LogLevel::Info,
        "fastboot was not found; downloading official Google platform-tools",
    );
    let http = reqwest::Client::builder()
        .user_agent("nothing-flasher/0.1")
        .build()?;
    let xml = http
        .get(REPOSITORY_XML)
        .send()
        .await
        .map_err(CoreError::Http)?
        .error_for_status()
        .map_err(CoreError::Http)?
        .text()
        .await
        .map_err(CoreError::Http)?;
    let package = parse_platform_tools_xml(&xml)?;
    let archive_url = format!("{REPOSITORY_BASE}{}", package.url);
    let archive = http
        .get(&archive_url)
        .send()
        .await
        .map_err(CoreError::Http)?
        .error_for_status()
        .map_err(CoreError::Http)?
        .bytes()
        .await
        .map_err(CoreError::Http)?;

    if archive.len() as u64 != package.size {
        return Err(CoreError::PlatformTools(format!(
            "platform-tools size mismatch: expected {}, got {}",
            package.size,
            archive.len()
        )));
    }
    let actual_sha1 = hex::encode(Sha1::digest(&archive));
    if actual_sha1 != package.sha1 {
        return Err(CoreError::PlatformTools(format!(
            "platform-tools checksum mismatch: expected {}, got {}",
            package.sha1, actual_sha1
        )));
    }

    extract_fastboot_binary(&archive, &fastboot_path)?;
    validate_fastboot(&fastboot_path)?;
    log(
        &sink,
        LogLevel::Info,
        format!("Downloaded platform-tools {}", package.revision),
    );
    Ok(FastbootInstallation {
        fastboot_path,
        source: FastbootSource::DownloadedCache,
    })
}

pub fn parse_platform_tools_xml(xml: &str) -> Result<PlatformToolsPackage> {
    let document = roxmltree::Document::parse(xml).map_err(|error| {
        CoreError::PlatformTools(format!("invalid SDK repository XML: {error}"))
    })?;
    for package in document.descendants().filter(|node| {
        node.has_tag_name("remotePackage") && node.attribute("path") == Some("platform-tools")
    }) {
        let stable = package.children().any(|child| {
            child.has_tag_name("channelRef") && child.attribute("ref") == Some("channel-0")
        });
        if !stable {
            continue;
        }
        let revision = package
            .children()
            .find(|child| child.has_tag_name("revision"))
            .and_then(|revision| {
                let major = revision
                    .children()
                    .find(|child| child.has_tag_name("major"))
                    .and_then(|node| node.text());
                let minor = revision
                    .children()
                    .find(|child| child.has_tag_name("minor"))
                    .and_then(|node| node.text());
                let micro = revision
                    .children()
                    .find(|child| child.has_tag_name("micro"))
                    .and_then(|node| node.text());
                match (major, minor, micro) {
                    (Some(major), Some(minor), Some(micro)) => {
                        Some(format!("{major}.{minor}.{micro}"))
                    }
                    _ => None,
                }
            })
            .unwrap_or_else(|| "unknown".to_string());
        for archive in package
            .descendants()
            .filter(|node| node.has_tag_name("archive"))
        {
            let host_os = archive
                .children()
                .find(|child| child.has_tag_name("host-os"))
                .and_then(|node| node.text());
            if host_os != Some("macosx") {
                continue;
            }
            let complete = archive
                .children()
                .find(|child| child.has_tag_name("complete"))
                .ok_or_else(|| {
                    CoreError::PlatformTools("platform-tools archive lacks complete block".into())
                })?;
            let size = child_text(&complete, "size")
                .and_then(|value| value.parse::<u64>().ok())
                .ok_or_else(|| {
                    CoreError::PlatformTools("platform-tools archive lacks valid size".into())
                })?;
            let sha1 = child_text(&complete, "checksum")
                .ok_or_else(|| {
                    CoreError::PlatformTools("platform-tools archive lacks checksum".into())
                })?
                .to_ascii_lowercase();
            let url = child_text(&complete, "url")
                .ok_or_else(|| CoreError::PlatformTools("platform-tools archive lacks URL".into()))?
                .to_string();
            return Ok(PlatformToolsPackage {
                revision,
                url,
                sha1,
                size,
            });
        }
    }
    Err(CoreError::PlatformTools(
        "no stable macOS platform-tools package found".into(),
    ))
}

fn child_text<'a>(node: &roxmltree::Node<'a, 'a>, name: &str) -> Option<&'a str> {
    node.children()
        .find(|child| child.has_tag_name(name))
        .and_then(|child| child.text())
}

fn extract_fastboot_binary(archive: &[u8], output: &Path) -> Result<()> {
    let cursor = Cursor::new(archive);
    let mut zip = zip::ZipArchive::new(cursor).map_err(|error| {
        CoreError::PlatformTools(format!("invalid platform-tools zip: {error}"))
    })?;
    let mut binary = zip
        .by_name("platform-tools/fastboot")
        .map_err(|error| CoreError::PlatformTools(format!("fastboot missing in zip: {error}")))?;
    let mut output_file = std::fs::File::create(output)?;
    std::io::copy(&mut binary, &mut output_file)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(output)?.permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(output, permissions)?;
    }
    Ok(())
}

fn validate_fastboot(path: &Path) -> Result<()> {
    let output = std::process::Command::new(path)
        .arg("--version")
        .output()
        .map_err(|error| {
            CoreError::PlatformTools(format!("failed to execute {}: {error}", path.display()))
        })?;
    if !output.status.success() {
        return Err(CoreError::PlatformTools(format!(
            "{} --version failed: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(())
}

fn find_fastboot_in_path() -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&paths) {
        let candidate = directory.join("fastboot");
        if candidate.is_file() && is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::parse_platform_tools_xml;

    #[test]
    fn parses_stable_macos_package() {
        let xml = r##"
        <sdk:sdk-repository xmlns:sdk="http://schemas.android.com/sdk/android/repo/repository2/03">
          <remotePackage path="platform-tools">
            <revision><major>37</major><minor>0</minor><micro>3</micro></revision>
            <channelRef ref="channel-0"/>
            <archives><archive><complete><size>16597626</size><checksum type="sha1">d48920e2650321710b4d15d3acd9e277d59cd55b</checksum><url>platform-tools_r37.0.3-darwin.zip</url></complete><host-os>macosx</host-os></archive></archives>
          </remotePackage>
        </sdk:sdk-repository>
        "##;
        let package = parse_platform_tools_xml(xml).unwrap();
        assert_eq!(package.revision, "37.0.3");
        assert_eq!(package.sha1, "d48920e2650321710b4d15d3acd9e277d59cd55b");
        assert_eq!(package.size, 16597626);
    }
}
