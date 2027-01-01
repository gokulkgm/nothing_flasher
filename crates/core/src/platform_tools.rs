use crate::error::{CoreError, Result};
use crate::progress::{EventSink, LogLevel, log};
use crate::verify::sha256_file_sync;
use sha1::{Digest, Sha1};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const REPOSITORY_XML: &str = "https://dl.google.com/android/repository/repository2-3.xml";
const REPOSITORY_BASE: &str = "https://dl.google.com/android/repository/";
const MIN_PLATFORM_TOOLS: (u64, u64, u64) = (29, 0, 0);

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

fn host_os_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "macosx"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    }
}

fn fastboot_file_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "fastboot.exe"
    } else {
        "fastboot"
    }
}

pub async fn ensure_fastboot(
    cache_dir: impl AsRef<Path>,
    sink: EventSink,
) -> Result<FastbootInstallation> {
    if let Some(path) = find_fastboot_in_path() {
        match validate_fastboot(&path) {
            Ok(()) => {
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
            Err(error) => {
                log(
                    &sink,
                    LogLevel::Warning,
                    format!(
                        "Ignoring fastboot on PATH ({}); downloading official platform-tools",
                        error
                    ),
                );
            }
        }
    }

    let cache_dir = cache_dir.as_ref().join("platform-tools");
    std::fs::create_dir_all(&cache_dir)?;
    let fastboot_path = cache_dir.join(fastboot_file_name());
    let sidecar_path = cache_dir.join(format!("{}.sha256", fastboot_file_name()));
    if fastboot_path.exists()
        && cached_binary_matches(&fastboot_path, &sidecar_path)
        && validate_fastboot(&fastboot_path).is_ok()
    {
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
        "Downloading official Google platform-tools",
    );
    let http = reqwest::Client::builder()
        .user_agent("nothing-flasher/0.1")
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(120))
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
    let binary_sha256 = sha256_file_sync(&fastboot_path)?;
    std::fs::write(&sidecar_path, format!("{binary_sha256}\n"))?;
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

fn cached_binary_matches(binary: &Path, sidecar: &Path) -> bool {
    let expected = match std::fs::read_to_string(sidecar) {
        Ok(text) => text.trim().to_ascii_lowercase(),
        Err(_) => return false,
    };
    match sha256_file_sync(binary) {
        Ok(actual) => actual.eq_ignore_ascii_case(&expected),
        Err(_) => false,
    }
}

pub fn parse_platform_tools_xml(xml: &str) -> Result<PlatformToolsPackage> {
    parse_platform_tools_xml_for_host(xml, host_os_name())
}

fn parse_platform_tools_xml_for_host(xml: &str, host_os: &str) -> Result<PlatformToolsPackage> {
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
                    .and_then(|node| node.text())
                    .map(str::trim);
                let minor = revision
                    .children()
                    .find(|child| child.has_tag_name("minor"))
                    .and_then(|node| node.text())
                    .map(str::trim);
                let micro = revision
                    .children()
                    .find(|child| child.has_tag_name("micro"))
                    .and_then(|node| node.text())
                    .map(str::trim);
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
            let archive_host_os = archive
                .children()
                .find(|child| child.has_tag_name("host-os"))
                .and_then(|node| node.text())
                .map(str::trim);
            if archive_host_os != Some(host_os) {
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
            if sha1.len() != 40 || !sha1.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(CoreError::PlatformTools(
                    "platform-tools checksum is not a valid SHA-1".into(),
                ));
            }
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
    Err(CoreError::PlatformTools(format!(
        "no stable platform-tools package found for host '{host_os}'"
    )))
}

fn child_text<'a>(node: &roxmltree::Node<'a, 'a>, name: &str) -> Option<&'a str> {
    node.children()
        .find(|child| child.has_tag_name(name))
        .and_then(|child| child.text())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn extract_fastboot_binary(archive: &[u8], output: &Path) -> Result<()> {
    let cursor = Cursor::new(archive);
    let mut zip = zip::ZipArchive::new(cursor).map_err(|error| {
        CoreError::PlatformTools(format!("invalid platform-tools zip: {error}"))
    })?;
    let entry_name = format!("platform-tools/{}", fastboot_file_name());
    let mut binary = zip
        .by_name(&entry_name)
        .map_err(|error| CoreError::PlatformTools(format!("fastboot missing in zip: {error}")))?;
    let tmp = output.with_extension("tmp");
    let write_result = (|| -> Result<()> {
        let mut output_file = std::fs::File::create(&tmp)?;
        std::io::copy(&mut binary, &mut output_file)?;
        std::fs::rename(&tmp, output)?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(error);
    }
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
    let mut child = std::process::Command::new(path)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| {
            CoreError::PlatformTools(format!("failed to execute {}: {error}", path.display()))
        })?;

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(CoreError::PlatformTools(format!(
                        "{} --version timed out",
                        path.display()
                    )));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(CoreError::PlatformTools(format!(
                    "failed waiting for {} --version: {error}",
                    path.display()
                )));
            }
        }
    }

    let output = child.wait_with_output().map_err(|error| {
        CoreError::PlatformTools(format!("failed reading fastboot output: {error}"))
    })?;
    if !output.status.success() {
        return Err(CoreError::PlatformTools(format!(
            "{} --version failed: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let version = parse_fastboot_version(&stdout).ok_or_else(|| {
        CoreError::PlatformTools(format!(
            "unrecognized fastboot --version output: {}",
            stdout.trim()
        ))
    })?;
    if version < MIN_PLATFORM_TOOLS {
        return Err(CoreError::PlatformTools(format!(
            "fastboot {} is older than required minimum {}.{}.{}",
            version_label(version),
            MIN_PLATFORM_TOOLS.0,
            MIN_PLATFORM_TOOLS.1,
            MIN_PLATFORM_TOOLS.2
        )));
    }
    Ok(())
}

fn parse_fastboot_version(output: &str) -> Option<(u64, u64, u64)> {
    let line = output
        .lines()
        .find(|line| line.trim().starts_with("fastboot version "))?;
    let rest = line.trim().strip_prefix("fastboot version ")?;
    let version_token = rest.split_whitespace().next()?;
    let numbers = version_token.split('-').next()?;
    let mut parts = numbers.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let micro = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, micro))
}

fn version_label(version: (u64, u64, u64)) -> String {
    format!("{}.{}.{}", version.0, version.1, version.2)
}

fn find_fastboot_in_path() -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&paths) {
        let candidate = directory.join(fastboot_file_name());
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
    use super::{parse_fastboot_version, parse_platform_tools_xml_for_host, version_label};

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
        let package = parse_platform_tools_xml_for_host(xml, "macosx").unwrap();
        assert_eq!(package.revision, "37.0.3");
        assert_eq!(package.sha1, "d48920e2650321710b4d15d3acd9e277d59cd55b");
        assert_eq!(package.size, 16597626);
    }

    #[test]
    fn parses_whitespace_formatted_linux_package() {
        let xml = r#"
          <remotePackage path="platform-tools">
            <revision>
              <major> 37 </major>
              <minor> 0 </minor>
              <micro> 4 </micro>
            </revision>
            <channelRef ref="channel-0"/>
            <archives>
              <archive>
                <complete>
                  <size> 9562182 </size>
                  <checksum type="sha1"> EA47CB02C83C6194957D618FE62C3D68BCCD7F38 </checksum>
                  <url> platform-tools_r37.0.4-linux.zip </url>
                </complete>
                <host-os> linux </host-os>
              </archive>
            </archives>
          </remotePackage>
        "#;
        let package = parse_platform_tools_xml_for_host(xml, "linux").unwrap();
        assert_eq!(package.revision, "37.0.4");
        assert_eq!(package.size, 9562182);
        assert_eq!(package.sha1, "ea47cb02c83c6194957d618fe62c3d68bccd7f38");
        assert!(parse_platform_tools_xml_for_host(xml, "macosx").is_err());
    }

    #[test]
    fn fastboot_version_parser_enforces_minimum_format() {
        let version = parse_fastboot_version("fastboot version 37.0.3-16887417\nInstalled as /x\n");
        assert_eq!(version.map(version_label), Some("37.0.3".to_string()));
        assert!(parse_fastboot_version("unexpected").is_none());
        assert!(parse_fastboot_version("fastboot version 37-123").is_none());
    }
}
