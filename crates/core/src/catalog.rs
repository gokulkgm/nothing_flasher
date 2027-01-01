use crate::error::{CoreError, Result};
use crate::models::{AssetKind, FirmwareRelease, ReleaseAsset};
use reqwest::header::{AUTHORIZATION, USER_AGENT};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const RELEASES_URL: &str =
    "https://api.github.com/repos/spike0en/nothing_archive/releases?per_page=100";

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    size: u64,
    browser_download_url: String,
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    published_at: String,
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Serialize, Deserialize)]
struct CachedCatalog {
    releases: Vec<FirmwareRelease>,
}

pub struct CatalogClient {
    http: reqwest::Client,
    cache_path: PathBuf,
}

impl CatalogClient {
    pub fn new(cache_dir: impl AsRef<Path>) -> Result<Self> {
        let cache_dir = cache_dir.as_ref();
        std::fs::create_dir_all(cache_dir)?;
        let http = reqwest::Client::builder()
            .user_agent("nothing-flasher/0.1")
            .connect_timeout(std::time::Duration::from_secs(20))
            .read_timeout(std::time::Duration::from_secs(60))
            .build()?;
        Ok(Self {
            http,
            cache_path: cache_dir.join("pong-catalog.json"),
        })
    }

    pub async fn fetch_pong_releases(&self) -> Result<Vec<FirmwareRelease>> {
        let cached = self.read_cache();
        let mut request = self
            .http
            .get(RELEASES_URL)
            .header(USER_AGENT, "nothing-flasher/0.1");

        if let Ok(token) = std::env::var("GITHUB_TOKEN")
            && !token.trim().is_empty()
        {
            request = request.header(AUTHORIZATION, format!("Bearer {token}"));
        }

        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                if let Some(cached) = cached {
                    return Ok(cached.releases);
                }
                return Err(CoreError::Http(error));
            }
        };

        if !response.status().is_success() {
            if let Some(cached) = cached {
                return Ok(cached.releases);
            }
            let status = response.status();
            let hint = if status == reqwest::StatusCode::FORBIDDEN
                || status == reqwest::StatusCode::TOO_MANY_REQUESTS
            {
                " (GitHub API rate limit may be exhausted; set GITHUB_TOKEN or retry later)"
            } else {
                ""
            };
            return Err(CoreError::Catalog(format!(
                "GitHub releases request failed with HTTP {status}{hint}"
            )));
        }

        let first_page: Vec<GitHubRelease> = match response.json().await {
            Ok(page) => page,
            Err(error) => {
                if let Some(cached) = cached {
                    return Ok(cached.releases);
                }
                return Err(CoreError::Http(error));
            }
        };
        let mut all_releases = first_page;
        let mut complete_pagination = true;

        for page in 2..=5 {
            if all_releases.len() < (page as usize - 1) * 100 {
                break;
            }
            let mut page_request = self
                .http
                .get(format!("{RELEASES_URL}&page={page}"))
                .header(USER_AGENT, "nothing-flasher/0.1");
            if let Ok(token) = std::env::var("GITHUB_TOKEN")
                && !token.trim().is_empty()
            {
                page_request = page_request.header(AUTHORIZATION, format!("Bearer {token}"));
            }
            let page_response = match page_request.send().await {
                Ok(response) if response.status().is_success() => response,
                _ => {
                    complete_pagination = false;
                    break;
                }
            };
            let releases: Vec<GitHubRelease> = match page_response.json().await {
                Ok(releases) => releases,
                Err(_) => {
                    complete_pagination = false;
                    break;
                }
            };
            let done = releases.len() < 100;
            all_releases.extend(releases);
            if done {
                break;
            }
        }

        let releases = all_releases
            .into_iter()
            .filter(|release| release.tag_name.starts_with("Pong_"))
            .map(analyze_release)
            .collect::<Vec<_>>();

        if complete_pagination {
            let cache = CachedCatalog {
                releases: releases.clone(),
            };
            if let Ok(serialized) = serde_json::to_string_pretty(&cache) {
                let tmp = self.cache_path.with_extension("json.tmp");
                if std::fs::write(&tmp, serialized).is_ok() {
                    let _ = std::fs::rename(tmp, &self.cache_path);
                } else {
                    let _ = std::fs::remove_file(tmp);
                }
            }
        }
        Ok(releases)
    }

    fn read_cache(&self) -> Option<CachedCatalog> {
        let content = std::fs::read_to_string(&self.cache_path).ok()?;
        serde_json::from_str(&content).ok()
    }
}

fn analyze_release(release: GitHubRelease) -> FirmwareRelease {
    let assets = release
        .assets
        .into_iter()
        .map(|asset| ReleaseAsset {
            name: asset.name,
            size: asset.size,
            download_url: asset.browser_download_url,
        })
        .collect::<Vec<_>>();

    let has_hash = assets.iter().any(|a| a.kind() == AssetKind::HashManifest);
    let has_boot = assets.iter().any(|a| a.kind() == AssetKind::BootArchive);
    let has_firmware = assets
        .iter()
        .any(|a| a.kind() == AssetKind::FirmwareArchive);
    let has_single_logical = assets
        .iter()
        .any(|a| a.kind() == AssetKind::LogicalArchiveSingle);
    let mut logical_indices = assets
        .iter()
        .filter_map(|asset| match asset.kind() {
            AssetKind::LogicalArchivePart(index) => Some(index),
            _ => None,
        })
        .collect::<Vec<_>>();
    logical_indices.sort_unstable();
    let contiguous_logical = !logical_indices.is_empty()
        && logical_indices[0] == 1
        && logical_indices
            .windows(2)
            .all(|pair| pair[1] == pair[0] + 1);
    let has_logical = has_single_logical || contiguous_logical;
    let has_legacy = assets.iter().any(|a| a.kind() == AssetKind::LegacyArchive);

    let mut missing = Vec::new();
    if !has_hash {
        missing.push("SHA-256 manifest");
    }
    if !has_boot {
        missing.push("boot archive");
    }
    if !has_firmware {
        missing.push("firmware archive");
    }
    if !has_logical {
        missing.push("complete logical archive set");
    }

    let unavailable_reason = if has_legacy && !has_boot {
        Some("Legacy 7z releases are not supported in v1".to_string())
    } else if !missing.is_empty() {
        Some(format!("Missing {}", missing.join(", ")))
    } else {
        None
    };

    let version = release
        .tag_name
        .strip_prefix("Pong_")
        .unwrap_or(&release.tag_name)
        .to_string();

    FirmwareRelease {
        tag: release.tag_name,
        version,
        published_at: release.published_at,
        assets,
        complete: unavailable_reason.is_none(),
        unavailable_reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asset(name: &str) -> GitHubAsset {
        GitHubAsset {
            name: name.to_string(),
            size: 1,
            browser_download_url: format!("https://example.invalid/{name}"),
        }
    }

    #[test]
    fn complete_zst_release_is_available() {
        let release = analyze_release(GitHubRelease {
            tag_name: "Pong_B4.1-261214-1237".into(),
            published_at: "2026-12-22T11:28:57Z".into(),
            assets: vec![
                asset("Pong_B4.1-261214-1237-hash.sha256"),
                asset("Pong_B4.1-261214-1237-image-boot.tar.zst"),
                asset("Pong_B4.1-261214-1237-image-firmware.tar.zst"),
                asset("Pong_B4.1-261214-1237-image-logical.tar.zst.001"),
                asset("Pong_B4.1-261214-1237-image-logical.tar.zst.002"),
            ],
        });
        assert!(release.complete);
        assert_eq!(release.version, "B4.1-261214-1237");
    }

    #[test]
    fn missing_logical_release_is_unavailable() {
        let release = analyze_release(GitHubRelease {
            tag_name: "Pong_B4.1-261014-1615".into(),
            published_at: "2026-10-26T15:09:29Z".into(),
            assets: vec![
                asset("Pong_B4.1-261014-1615-hash.sha256"),
                asset("Pong_B4.1-261014-1615-image-boot.tar.zst"),
                asset("Pong_B4.1-261014-1615-image-firmware.tar.zst"),
            ],
        });
        assert!(!release.complete);
        assert!(release.unavailable_reason.unwrap().contains("logical"));
    }

    #[test]
    fn non_contiguous_logical_release_is_unavailable() {
        let release = analyze_release(GitHubRelease {
            tag_name: "Pong_Test".into(),
            published_at: "".into(),
            assets: vec![
                asset("Pong_Test-hash.sha256"),
                asset("Pong_Test-image-boot.tar.zst"),
                asset("Pong_Test-image-firmware.tar.zst"),
                asset("Pong_Test-image-logical.tar.zst.001"),
                asset("Pong_Test-image-logical.tar.zst.003"),
            ],
        });
        assert!(!release.complete);
    }
}
