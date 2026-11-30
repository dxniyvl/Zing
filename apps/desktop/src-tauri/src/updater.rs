use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use url::Url;
use zing_core::net::proxy::{
    build_http_client_no_redirect_with_proxy, build_http_client_with_proxy_and_roots,
};
use zing_ipc::ProxyConfig;

use crate::shell;

pub const GITHUB_LATEST_RELEASE_URL: &str = "https://github.com/dxniyvl/Zing/releases/latest";
const GITHUB_RELEASE_DOWNLOAD_BASE: &str = "https://github.com/dxniyvl/Zing/releases/download/";
const GITHUB_RELEASE_TAG_BASE: &str = "https://github.com/dxniyvl/Zing/releases/tag/";
const MAX_CHECKSUM_DOC_BYTES: usize = 64 * 1024;
const MAX_INSTALLER_BYTES: u64 = 128 * 1024 * 1024;

/// Metadata describing a newer Zing GitHub Release discovered on launch or manual check.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppUpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub tag_name: String,
    pub release_url: String,
    pub installer_filename: Option<String>,
    pub installer_url: Option<String>,
    pub installer_sha256: Option<String>,
    pub is_portable: bool,
    pub can_auto_install: bool,
}

/// Response returned to the UI by `check_app_update`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppUpdateCheckResult {
    pub current_version: String,
    pub update: Option<AppUpdateInfo>,
    pub dismissed: bool,
}

/// Incremental progress event streamed while downloading and verifying an installer update.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppUpdateProgress {
    pub stage: String,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
}

/// Parses `major.minor.patch` (with optional leading `v`/`V`, `-prerelease`, `+build`) into a
/// sortable tuple where `is_stable` is `true` only when no `-prerelease` suffix is present.
pub(crate) fn parse_semver(raw: &str) -> Option<(u64, u64, u64, bool)> {
    let trimmed = raw.trim();
    let no_v = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let no_build = no_v.split('+').next().unwrap_or(no_v);
    let (core, is_stable) = match no_build.split_once('-') {
        Some((c, pre)) if !pre.is_empty() => (c, false),
        Some(_) => return None,
        None => (no_build, true),
    };

    let mut parts = core.split('.');
    let major = parts.next().filter(|s| !s.is_empty())?.parse::<u64>().ok()?;
    let minor = parts.next().filter(|s| !s.is_empty())?.parse::<u64>().ok()?;
    let patch = parts.next().filter(|s| !s.is_empty())?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }

    Some((major, minor, patch, is_stable))
}

/// Returns `true` strictly when `candidate` represents a newer semantic version than `current`.
pub(crate) fn is_newer_version(current: &str, candidate: &str) -> bool {
    match (parse_semver(current), parse_semver(candidate)) {
        (Some(cur), Some(cand)) => cand > cur,
        _ => false,
    }
}

fn is_safe_tag(tag: &str) -> bool {
    !tag.is_empty()
        && !tag.contains("..")
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
}

/// Extracts and validates the release tag from a `releases/latest` `Location` header targeting
/// `https://github.com/dxniyvl/Zing/releases/tag/<tag>`.
pub(crate) fn extract_release_tag_from_location(location: &str) -> Option<String> {
    let base = Url::parse(GITHUB_LATEST_RELEASE_URL).ok()?;
    let resolved = base.join(location.trim()).ok()?;
    if resolved.scheme() != "https" {
        return None;
    }
    if !resolved
        .host_str()
        .is_some_and(|h| h.eq_ignore_ascii_case("github.com"))
    {
        return None;
    }

    let path = resolved.path();
    let lower = path.to_ascii_lowercase();
    let prefix = "/dxniyvl/zing/releases/tag/";
    if !lower.starts_with(prefix) {
        return None;
    }

    let rest = &path[prefix.len()..];
    let tag = rest.split('/').next().unwrap_or("");
    let has_extra_segments =
        rest.len() > tag.len() && !rest[tag.len()..].trim_matches('/').is_empty();
    if has_extra_segments || !is_safe_tag(tag) {
        return None;
    }
    Some(tag.to_string())
}

fn is_safe_nsis_filename(name: &str) -> bool {
    if name.is_empty() || name.contains("..") || name.contains('/') || name.contains('\\') {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    lower.starts_with("zing_")
        && lower.ends_with("_x64-setup.exe")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Parses GNU `SHA256SUMS.txt` and extracts the `(filename, sha256_hex)` pair for Zing's NSIS
/// setup executable (`Zing_*_x64-setup.exe`), rejecting path traversal or malformed digests.
pub(crate) fn parse_nsis_installer_from_sha256sums(body: &str) -> Option<(String, String)> {
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, |c: char| c.is_ascii_whitespace());
        let Some(hash_raw) = parts.next() else {
            continue;
        };
        let Some(rest) = parts.next() else {
            continue;
        };
        let hash_trim = hash_raw.trim();
        if hash_trim.len() != 64 || !hash_trim.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let filename = rest.trim().trim_start_matches('*');
        if is_safe_nsis_filename(filename) {
            return Some((filename.to_string(), hash_trim.to_ascii_lowercase()));
        }
    }
    None
}

async fn fetch_checksum_manifest(proxy: Option<&ProxyConfig>, tag: &str) -> Option<(String, String)> {
    let checksum_url = format!("{GITHUB_RELEASE_DOWNLOAD_BASE}{tag}/SHA256SUMS.txt");
    let client = build_http_client_with_proxy_and_roots(proxy, &[]).ok()?;
    let resp = client
        .get(&checksum_url)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    if let Some(len) = resp.content_length()
        && len > MAX_CHECKSUM_DOC_BYTES as u64
    {
        return None;
    }

    let mut bytes = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.ok()?;
        if bytes.len().saturating_add(chunk.len()) > MAX_CHECKSUM_DOC_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    let body = String::from_utf8(bytes).ok()?;
    parse_nsis_installer_from_sha256sums(&body)
}

/// Performs a single rate-limit-free HEAD check against GitHub `releases/latest` (redirect tag
/// inspection) and fetches `SHA256SUMS.txt` only when a newer release exists.
pub async fn check_latest_release(
    proxy: Option<&ProxyConfig>,
) -> Result<Option<AppUpdateInfo>, String> {
    let current_version = env!("CARGO_PKG_VERSION").to_string();
    let client = build_http_client_no_redirect_with_proxy(proxy).map_err(|e| e.to_string())?;
    let resp = client
        .head(GITHUB_LATEST_RELEASE_URL)
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .map_err(|e| format!("failed to contact GitHub releases: {e}"))?;

    let status = resp.status();
    if !matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
        return Err(format!(
            "unexpected HTTP status {} from releases endpoint",
            status.as_u16()
        ));
    }

    let location = resp
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| "missing Location header on GitHub latest release redirect".to_string())?;

    let tag_name = extract_release_tag_from_location(location)
        .ok_or_else(|| "unrecognized GitHub release redirect target".to_string())?;

    let latest_version = tag_name
        .strip_prefix('v')
        .or_else(|| tag_name.strip_prefix('V'))
        .unwrap_or(&tag_name)
        .to_string();

    if !is_newer_version(&current_version, &latest_version) {
        return Ok(None);
    }

    let release_url = format!("{GITHUB_RELEASE_TAG_BASE}{tag_name}");
    let is_portable = shell::is_portable_mode();
    let checksum_hit = fetch_checksum_manifest(proxy, &tag_name).await;

    let (installer_filename, installer_url, installer_sha256) = match checksum_hit {
        Some((filename, sha256)) => {
            let url = format!("{GITHUB_RELEASE_DOWNLOAD_BASE}{tag_name}/{filename}");
            (Some(filename), Some(url), Some(sha256))
        }
        None => (None, None, None),
    };

    let can_auto_install = !is_portable && installer_url.is_some() && installer_sha256.is_some();

    Ok(Some(AppUpdateInfo {
        current_version,
        latest_version,
        tag_name,
        release_url,
        installer_filename,
        installer_url,
        installer_sha256,
        is_portable,
        can_auto_install,
    }))
}

/// Downloads the verified NSIS installer to `<data_dir>/tmp/<filename>`, checks SHA-256 against
/// `info.installer_sha256`, and returns the verified local installer path.
pub async fn download_and_verify_installer<F>(
    info: &AppUpdateInfo,
    data_dir: &Path,
    proxy: Option<&ProxyConfig>,
    mut on_progress: F,
) -> Result<PathBuf, String>
where
    F: FnMut(AppUpdateProgress),
{
    if info.is_portable || !info.can_auto_install {
        return Err("automatic install is unavailable for this build".to_string());
    }
    let filename = info
        .installer_filename
        .as_deref()
        .filter(|n| is_safe_nsis_filename(n))
        .ok_or_else(|| "invalid installer filename".to_string())?;
    let installer_url = info
        .installer_url
        .as_deref()
        .filter(|u| u.starts_with(GITHUB_RELEASE_DOWNLOAD_BASE))
        .ok_or_else(|| "invalid installer download URL".to_string())?;
    let expected_sha256 = info
        .installer_sha256
        .as_deref()
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| "missing expected SHA-256 digest".to_string())?
        .to_ascii_lowercase();

    let tmp_dir = data_dir.join("tmp");
    tokio::fs::create_dir_all(&tmp_dir)
        .await
        .map_err(|e| format!("failed to prepare updater temp folder: {e}"))?;

    let final_path = tmp_dir.join(filename);
    let part_path = tmp_dir.join(format!("{filename}.part"));
    shell::reject_unc_path(&final_path)?;

    let client = build_http_client_with_proxy_and_roots(proxy, &[]).map_err(|e| e.to_string())?;
    let resp = client
        .get(installer_url)
        .timeout(Duration::from_secs(300))
        .send()
        .await
        .map_err(|e| format!("failed to download update installer: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!(
            "installer download returned HTTP {}",
            resp.status().as_u16()
        ));
    }

    let total_bytes = resp.content_length();
    if let Some(total) = total_bytes
        && total > MAX_INSTALLER_BYTES
    {
        return Err("installer exceeds maximum permitted size (128 MiB)".to_string());
    }

    let mut file = tokio::fs::File::create(&part_path)
        .await
        .map_err(|e| format!("failed to create staging installer file: {e}"))?;

    let mut hasher = Sha256::new();
    let mut downloaded_bytes: u64 = 0;
    let mut last_emit = Instant::now()
        .checked_sub(Duration::from_millis(200))
        .unwrap_or_else(Instant::now);

    on_progress(AppUpdateProgress {
        stage: "downloading".to_string(),
        downloaded_bytes: 0,
        total_bytes,
    });

    let mut stream = resp.bytes_stream();
    while let Some(chunk_res) = stream.next().await {
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(e) => {
                drop(file);
                let _ = tokio::fs::remove_file(&part_path).await;
                return Err(format!("installer download interrupted: {e}"));
            }
        };

        downloaded_bytes = downloaded_bytes.saturating_add(chunk.len() as u64);
        if downloaded_bytes > MAX_INSTALLER_BYTES {
            drop(file);
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err("installer exceeded maximum permitted size (128 MiB)".to_string());
        }

        if let Err(e) = file.write_all(&chunk).await {
            drop(file);
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(format!("failed writing installer staging file: {e}"));
        }
        hasher.update(&chunk);

        if last_emit.elapsed() >= Duration::from_millis(150) {
            on_progress(AppUpdateProgress {
                stage: "downloading".to_string(),
                downloaded_bytes,
                total_bytes,
            });
            last_emit = Instant::now();
        }
    }

    if let Err(e) = file.flush().await {
        drop(file);
        let _ = tokio::fs::remove_file(&part_path).await;
        return Err(format!("failed flushing installer staging file: {e}"));
    }
    drop(file);

    on_progress(AppUpdateProgress {
        stage: "verifying".to_string(),
        downloaded_bytes,
        total_bytes,
    });

    let actual_sha256 = hex::encode(hasher.finalize());
    if actual_sha256 != expected_sha256 {
        let _ = tokio::fs::remove_file(&part_path).await;
        return Err(format!(
            "installer SHA-256 verification failed (expected {expected_sha256}, got {actual_sha256})"
        ));
    }

    let _ = tokio::fs::remove_file(&final_path).await;
    tokio::fs::rename(&part_path, &final_path)
        .await
        .map_err(|e| format!("failed finalizing verified installer: {e}"))?;

    Ok(final_path)
}

/// Removes leftover `Zing_*_x64-setup.exe` and `.part` staging files from `<data_dir>/tmp`.
pub fn cleanup_stale_installers(data_dir: &Path) {
    let tmp_dir = data_dir.join("tmp");
    let Ok(entries) = std::fs::read_dir(&tmp_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        let clean_name = lower.strip_suffix(".part").unwrap_or(&lower);
        if clean_name.starts_with("zing_") && clean_name.ends_with("_x64-setup.exe") {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_handles_v_prefix_multi_digit_and_prerelease() {
        assert!(is_newer_version("1.0.1", "1.0.2"));
        assert!(is_newer_version("v1.0.1", "v1.0.10"));
        assert!(is_newer_version("1.0.2-rc.1", "1.0.2"));
        assert!(is_newer_version("1.0.2-beta", "v1.0.2+2026"));
        assert!(!is_newer_version("1.0.1", "v1.0.1"));
        assert!(!is_newer_version("1.0.1", "v1.0.0"));
        assert!(!is_newer_version("1.0.2", "1.0.2-rc.1"));
        assert!(!is_newer_version("1.0.1", "not-a-version"));
        assert_eq!(parse_semver("v2.10.3+build1"), Some((2, 10, 3, true)));
        assert_eq!(parse_semver("V1.2.3-alpha.1"), Some((1, 2, 3, false)));
        assert_eq!(parse_semver("1.2"), None);
    }

    #[test]
    fn extract_release_tag_accepts_github_absolute_and_relative_and_rejects_foreign_hosts() {
        assert_eq!(
            extract_release_tag_from_location("https://github.com/dxniyvl/Zing/releases/tag/v1.0.2"),
            Some("v1.0.2".to_string())
        );
        assert_eq!(
            extract_release_tag_from_location("/dxniyvl/zing/releases/tag/v1.0.10-rc.1"),
            Some("v1.0.10-rc.1".to_string())
        );
        assert_eq!(
            extract_release_tag_from_location("https://evil.example/dxniyvl/Zing/releases/tag/v9.9.9"),
            None
        );
        assert_eq!(
            extract_release_tag_from_location("http://github.com/dxniyvl/Zing/releases/tag/v1.0.2"),
            None
        );
        assert_eq!(
            extract_release_tag_from_location("https://github.com/other/repo/releases/tag/v1.0.2"),
            None
        );
        assert_eq!(
            extract_release_tag_from_location("https://github.com/dxniyvl/Zing/releases/tag/v1.0.2/extra"),
            None
        );
    }

    #[test]
    fn sha256sums_parser_selects_nsis_installer_and_rejects_path_traversal() {
        let sample = "\
85c475c709f615e8f0ad7d0dec8a3c6622581a5248e87e04773983743c3d7a27  Zing-Extension-v1.0.2-chrome.zip
6E87391E2A15BAC1F4D1A830F59CC932A3DF10C477472817D774979D94FE070E  Zing_1.0.2_x64-setup.exe
ca0e9ac4c352c5179a7a0eb56c534522f41e33f84e54929c456c41a6c6179da9  Zing_1.0.2_x64_en-US.msi
";
        assert_eq!(
            parse_nsis_installer_from_sha256sums(sample),
            Some((
                "Zing_1.0.2_x64-setup.exe".to_string(),
                "6e87391e2a15bac1f4d1a830f59cc932a3df10c477472817d774979d94fe070e".to_string()
            ))
        );

        let traversal = "\
6e87391e2a15bac1f4d1a830f59cc932a3df10c477472817d774979d94fe070e  ../Zing_1.0.2_x64-setup.exe
6e87391e2a15bac1f4d1a830f59cc932a3df10c477472817d774979d94fe070e  sub/Zing_1.0.2_x64-setup.exe
short_hash  Zing_1.0.2_x64-setup.exe
";
        assert_eq!(parse_nsis_installer_from_sha256sums(traversal), None);
    }
}
