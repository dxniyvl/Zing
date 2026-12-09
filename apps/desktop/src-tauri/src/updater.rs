use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::Engine as _;
use futures_util::StreamExt;
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use url::Url;
use zing_core::net::proxy::{
    build_http_client_no_redirect_with_proxy, expand_proxy_candidates,
};
use zing_ipc::ProxyConfig;

use crate::shell;

pub const GITHUB_LATEST_RELEASE_URL: &str = "https://github.com/dxniyvl/Zing/releases/latest";
const GITHUB_RELEASE_DOWNLOAD_BASE: &str = "https://github.com/dxniyvl/Zing/releases/download/";
const GITHUB_RELEASE_TAG_BASE: &str = "https://github.com/dxniyvl/Zing/releases/tag/";
const MAX_CHECKSUM_DOC_BYTES: usize = 64 * 1024;
const MAX_INSTALLER_BYTES: u64 = 128 * 1024 * 1024;
const MAX_UPDATE_REDIRECTS: usize = 5;
const PINNED_RELEASE_PUBKEY_B64: Option<&str> = option_env!("ZING_UPDATE_PUBKEY_B64");

pub(crate) fn verify_ed25519_manifest_signature(
    manifest_bytes: &[u8],
    sig_text: &str,
    pubkey_b64: &str,
) -> Result<(), String> {
    let pubkey = base64::engine::general_purpose::STANDARD
        .decode(pubkey_b64.trim())
        .map_err(|e| format!("invalid pinned update public key: {e}"))?;
    if pubkey.len() != 32 {
        return Err("invalid pinned update public key length".to_string());
    }

    let trimmed_sig = sig_text.trim();
    let sig_bytes = if trimmed_sig.len() == 128 && trimmed_sig.bytes().all(|b| b.is_ascii_hexdigit()) {
        hex::decode(trimmed_sig).map_err(|e| format!("invalid hex update signature: {e}"))?
    } else {
        base64::engine::general_purpose::STANDARD
            .decode(trimmed_sig)
            .map_err(|e| format!("invalid base64 update signature: {e}"))?
    };
    if sig_bytes.len() != 64 {
        return Err("invalid update manifest signature length".to_string());
    }

    UnparsedPublicKey::new(&ED25519, &pubkey)
        .verify(manifest_bytes, &sig_bytes)
        .map_err(|_| "update manifest Ed25519 signature verification failed".to_string())
}

/// Re-opens `path` read-only with `FILE_SHARE_READ` (blocking concurrent writers/replacers on
/// Windows), streams SHA-256 directly from the locked handle, and returns the open handle so
/// callers can hold it across installer launch to prevent TOCTOU swaps.
pub fn reverify_and_lock_installer(
    path: &Path,
    expected_sha256: &str,
) -> Result<std::fs::File, String> {
    shell::reject_unc_path(path)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // FILE_SHARE_READ (0x1): allow child installer/msiexec reads, block concurrent writes/deletes.
        opts.share_mode(1);
    }
    let mut file = opts
        .open(path)
        .map_err(|e| format!("failed to lock verified installer: {e}"))?;

    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("failed reading installer for SHA-256 re-verification: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = hex::encode(hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected_sha256.trim()) {
        return Err(format!(
            "installer SHA-256 re-verification failed before launch (expected {expected_sha256}, got {actual})"
        ));
    }
    Ok(file)
}

pub(crate) fn is_allowed_update_asset_url(url: &Url) -> bool {
    if !url.scheme().eq_ignore_ascii_case("https") {
        return false;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let Some(host) = url
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
    else {
        return false;
    };
    matches!(
        host.as_str(),
        "github.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
            | "github-releases.githubusercontent.com"
    )
}

enum RedirectFetchError {
    Transport(String),
    Policy(String),
}

async fn get_following_allowed_redirects<F>(
    client: &reqwest::Client,
    initial_url: &str,
    timeout: Duration,
    mut is_allowed_hop: F,
) -> Result<reqwest::Response, RedirectFetchError>
where
    F: FnMut(&Url) -> bool,
{
    let mut current = Url::parse(initial_url)
        .map_err(|e| RedirectFetchError::Policy(format!("invalid update URL: {e}")))?;

    for hops in 0..=MAX_UPDATE_REDIRECTS {
        let resp = client
            .get(current.clone())
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| RedirectFetchError::Transport(e.to_string()))?;

        if matches!(resp.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            if hops == MAX_UPDATE_REDIRECTS {
                return Err(RedirectFetchError::Policy(
                    "too many update redirects".to_string(),
                ));
            }
            let location = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| {
                    RedirectFetchError::Policy(
                        "missing Location header on update redirect".to_string(),
                    )
                })?;
            let next = current.join(location.trim()).map_err(|e| {
                RedirectFetchError::Policy(format!("invalid update redirect Location: {e}"))
            })?;
            if !is_allowed_hop(&next) {
                return Err(RedirectFetchError::Policy(format!(
                    "refused update redirect to disallowed target '{}'",
                    next.host_str().unwrap_or("<unknown>")
                )));
            }
            drop(resp);
            current = next;
            continue;
        }

        return Ok(resp);
    }

    Err(RedirectFetchError::Policy(
        "too many update redirects".to_string(),
    ))
}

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
    #[serde(default)]
    pub managed_by_store: bool,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpdatePackageKind {
    Nsis,
    Msi,
    Portable,
}

fn exe_is_in_program_files(exe_path: &Path) -> bool {
    let exe_norm = exe_path.to_string_lossy().to_ascii_lowercase();
    for env_var in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Ok(dir) = std::env::var(env_var) {
            let trimmed = dir.trim().trim_end_matches(['\\', '/']).to_ascii_lowercase();
            if !trimmed.is_empty() && exe_norm.starts_with(&format!("{trimmed}\\")) {
                return true;
            }
        }
    }
    false
}

#[cfg(windows)]
fn is_msi_installed_at(exe_dir: Option<&Path>) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD, REG_SZ, RegCloseKey,
        RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW,
    };

    let Some(dir) = exe_dir else {
        return false;
    };
    let target_dir = dir
        .to_string_lossy()
        .trim()
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase();
    if target_dir.is_empty() {
        return false;
    }

    fn read_reg_string(hkey: HKEY, name: &str) -> Option<String> {
        let wide_name: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let mut val_type: u32 = 0;
        let mut buf = vec![0u16; 512];
        let mut byte_len = (buf.len() * 2) as u32;
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                wide_name.as_ptr(),
                std::ptr::null(),
                &mut val_type,
                buf.as_mut_ptr() as *mut u8,
                &mut byte_len,
            )
        };
        if rc != ERROR_SUCCESS || val_type != REG_SZ {
            return None;
        }
        let words = (byte_len as usize) / 2;
        let s = String::from_utf16_lossy(&buf[..words.min(buf.len())]);
        Some(s.trim_end_matches('\0').to_string())
    }

    fn read_reg_dword(hkey: HKEY, name: &str) -> Option<u32> {
        let wide_name: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let mut val_type: u32 = 0;
        let mut data: u32 = 0;
        let mut byte_len: u32 = 4;
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                wide_name.as_ptr(),
                std::ptr::null(),
                &mut val_type,
                &mut data as *mut u32 as *mut u8,
                &mut byte_len,
            )
        };
        if rc == ERROR_SUCCESS && val_type == REG_DWORD {
            Some(data)
        } else {
            None
        }
    }

    let subkey: Vec<u16> = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    for root in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
        let mut uninstall_key: HKEY = std::ptr::null_mut();
        if unsafe { RegOpenKeyExW(root, subkey.as_ptr(), 0, KEY_READ, &mut uninstall_key) }
            != ERROR_SUCCESS
        {
            continue;
        }
        let mut idx: u32 = 0;
        loop {
            let mut name_buf = [0u16; 256];
            let mut name_len: u32 = name_buf.len() as u32;
            let rc = unsafe {
                RegEnumKeyExW(
                    uninstall_key,
                    idx,
                    name_buf.as_mut_ptr(),
                    &mut name_len,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if rc != ERROR_SUCCESS {
                break;
            }
            idx += 1;

            let mut entry_key: HKEY = std::ptr::null_mut();
            let wide_entry: Vec<u16> = name_buf[..name_len as usize]
                .iter()
                .copied()
                .chain(std::iter::once(0))
                .collect();
            if unsafe {
                RegOpenKeyExW(
                    uninstall_key,
                    wide_entry.as_ptr(),
                    0,
                    KEY_READ,
                    &mut entry_key,
                )
            } != ERROR_SUCCESS
            {
                continue;
            }

            let is_msi = read_reg_dword(entry_key, "WindowsInstaller") == Some(1);
            let matches_dir = is_msi
                && read_reg_string(entry_key, "InstallLocation").is_some_and(|loc| {
                    loc.trim()
                        .trim_end_matches(['\\', '/'])
                        .to_ascii_lowercase()
                        == target_dir
                })
                && read_reg_string(entry_key, "DisplayName")
                    .is_some_and(|dn| dn.to_ascii_lowercase().contains("zing"));
            unsafe { RegCloseKey(entry_key) };
            if matches_dir {
                unsafe { RegCloseKey(uninstall_key) };
                return true;
            }
        }
        unsafe { RegCloseKey(uninstall_key) };
    }
    let _ = std::ffi::OsStr::new("").encode_wide();
    false
}

#[cfg(not(windows))]
fn is_msi_installed_at(_exe_dir: Option<&Path>) -> bool {
    false
}

pub(crate) fn detect_update_package_kind_for_exe(
    exe_path: &Path,
    is_portable: bool,
) -> UpdatePackageKind {
    if is_portable {
        return UpdatePackageKind::Portable;
    }
    if exe_path
        .parent()
        .is_some_and(|d| d.join("uninstall.exe").is_file())
    {
        return UpdatePackageKind::Nsis;
    }
    if exe_is_in_program_files(exe_path) || is_msi_installed_at(exe_path.parent()) {
        return UpdatePackageKind::Msi;
    }
    UpdatePackageKind::Nsis
}

pub(crate) fn detect_update_package_kind() -> UpdatePackageKind {
    if shell::is_portable_mode() {
        return UpdatePackageKind::Portable;
    }
    if let Ok(exe) = std::env::current_exe() {
        return detect_update_package_kind_for_exe(&exe, false);
    }
    UpdatePackageKind::Nsis
}

fn is_safe_base_filename(name: &str) -> bool {
    !name.is_empty()
        && !name.contains("..")
        && !name.contains('/')
        && !name.contains('\\')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_safe_nsis_filename(name: &str) -> bool {
    if !is_safe_base_filename(name) {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    lower.starts_with("zing_") && lower.ends_with("_x64-setup.exe")
}

fn is_safe_msi_filename(name: &str) -> bool {
    if !is_safe_base_filename(name) {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    lower.starts_with("zing_")
        && (lower.ends_with("_x64_en-us.msi") || lower.ends_with("_x64.msi"))
}

fn is_safe_portable_filename(name: &str) -> bool {
    if !is_safe_base_filename(name) {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    lower.starts_with("zing-") && lower.ends_with("-windows-x64-portable.zip")
}

fn is_safe_update_filename(name: &str, is_portable: bool) -> bool {
    if is_portable {
        is_safe_portable_filename(name)
    } else {
        is_safe_nsis_filename(name) || is_safe_msi_filename(name)
    }
}

pub(crate) fn canonical_update_filename(
    tag_name: &str,
    latest_version: &str,
    kind: UpdatePackageKind,
) -> String {
    match kind {
        UpdatePackageKind::Portable => format!("Zing-{tag_name}-windows-x64-portable.zip"),
        UpdatePackageKind::Msi => format!("Zing_{latest_version}_x64_en-US.msi"),
        UpdatePackageKind::Nsis => format!("Zing_{latest_version}_x64-setup.exe"),
    }
}

/// Parses GNU `SHA256SUMS.txt` and extracts the `(filename, sha256_hex)` pair matching `kind`
/// (`Portable` -> `-windows-x64-portable.zip`, `Msi` -> `_x64_en-US.msi` with NSIS fallback,
/// `Nsis` -> `_x64-setup.exe`), rejecting path traversal or malformed digests.
pub(crate) fn parse_update_asset_from_sha256sums(
    body: &str,
    kind: UpdatePackageKind,
) -> Option<(String, String)> {
    let mut entries: Vec<(String, String)> = Vec::new();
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
        if is_safe_base_filename(filename) {
            entries.push((filename.to_string(), hash_trim.to_ascii_lowercase()));
        }
    }

    match kind {
        UpdatePackageKind::Portable => entries
            .into_iter()
            .find(|(name, _)| is_safe_portable_filename(name)),
        UpdatePackageKind::Msi => entries
            .iter()
            .find(|(name, _)| is_safe_msi_filename(name))
            .cloned()
            .or_else(|| {
                entries
                    .into_iter()
                    .find(|(name, _)| is_safe_nsis_filename(name))
            }),
        UpdatePackageKind::Nsis => entries
            .into_iter()
            .find(|(name, _)| is_safe_nsis_filename(name)),
    }
}

/// Parses GNU `SHA256SUMS.txt` and extracts the `(filename, sha256_hex)` pair for Zing's NSIS
/// setup executable (`Zing_*_x64-setup.exe`), rejecting path traversal or malformed digests.
#[allow(dead_code)]
pub(crate) fn parse_nsis_installer_from_sha256sums(body: &str) -> Option<(String, String)> {
    parse_update_asset_from_sha256sums(body, UpdatePackageKind::Nsis)
}

async fn fetch_bounded_doc(
    client: &reqwest::Client,
    url: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, RedirectFetchError> {
    let resp = get_following_allowed_redirects(
        client,
        url,
        Duration::from_secs(10),
        is_allowed_update_asset_url,
    )
    .await?;
    if !resp.status().is_success() {
        return Ok(None);
    }
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else {
            return Ok(None);
        };
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Ok(None);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Some(bytes))
}

async fn fetch_checksum_manifest(
    proxy: Option<&ProxyConfig>,
    tag: &str,
    kind: UpdatePackageKind,
) -> Option<(String, String)> {
    let checksum_url = format!("{GITHUB_RELEASE_DOWNLOAD_BASE}{tag}/SHA256SUMS.txt");
    let sig_url = format!("{GITHUB_RELEASE_DOWNLOAD_BASE}{tag}/SHA256SUMS.txt.sig");
    for cand_proxy in expand_proxy_candidates(proxy) {
        let Ok(client) = build_http_client_no_redirect_with_proxy(cand_proxy.as_ref()) else {
            continue;
        };
        let bytes = match fetch_bounded_doc(&client, &checksum_url, MAX_CHECKSUM_DOC_BYTES).await {
            Ok(Some(b)) => b,
            Ok(None) => continue,
            Err(RedirectFetchError::Policy(_)) => return None,
            Err(RedirectFetchError::Transport(_)) => continue,
        };
        if let Some(pubkey_b64) = PINNED_RELEASE_PUBKEY_B64.map(str::trim).filter(|s| !s.is_empty()) {
            let sig_bytes = match fetch_bounded_doc(&client, &sig_url, 4096).await {
                Ok(Some(b)) => b,
                Ok(None) => return None,
                Err(RedirectFetchError::Policy(_)) => return None,
                Err(RedirectFetchError::Transport(_)) => continue,
            };
            let Ok(sig_text) = String::from_utf8(sig_bytes) else {
                return None;
            };
            if verify_ed25519_manifest_signature(&bytes, &sig_text, pubkey_b64).is_err() {
                return None;
            }
        } else {
            tracing::warn!(
                "ZING_UPDATE_PUBKEY_B64 not embedded at build time; auto-update manifest signature verification is disabled"
            );
            if matches!(option_env!("ZING_REQUIRE_SIGNED_UPDATES"), Some("1" | "true")) {
                return None;
            }
        }
        let Ok(body) = String::from_utf8(bytes) else {
            continue;
        };
        if let Some(hit) = parse_update_asset_from_sha256sums(&body, kind) {
            return Some(hit);
        }
    }
    None
}

/// Performs a single rate-limit-free HEAD check against GitHub `releases/latest` (redirect tag
/// inspection) and fetches `SHA256SUMS.txt` only when a newer release exists.
pub async fn check_latest_release(
    proxy: Option<&ProxyConfig>,
) -> Result<Option<AppUpdateInfo>, String> {
    let current_version = env!("CARGO_PKG_VERSION").to_string();
    let mut last_err: Option<String> = None;
    let mut resp_opt = None;
    for cand_proxy in expand_proxy_candidates(proxy) {
        let client = match build_http_client_no_redirect_with_proxy(cand_proxy.as_ref()) {
            Ok(c) => c,
            Err(e) => {
                last_err = Some(e.to_string());
                continue;
            }
        };
        match client
            .head(GITHUB_LATEST_RELEASE_URL)
            .timeout(Duration::from_secs(8))
            .send()
            .await
        {
            Ok(r) => {
                resp_opt = Some(r);
                break;
            }
            Err(e) => {
                last_err = Some(format!("failed to contact GitHub releases: {e}"));
            }
        }
    }
    let resp = resp_opt
        .ok_or_else(|| last_err.unwrap_or_else(|| "failed to contact GitHub releases".to_string()))?;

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
    let kind = detect_update_package_kind();
    let is_portable = kind == UpdatePackageKind::Portable;
    let checksum_hit = fetch_checksum_manifest(proxy, &tag_name, kind).await;

    let (installer_filename, installer_url, installer_sha256) = match checksum_hit {
        Some((filename, sha256)) => {
            let url = format!("{GITHUB_RELEASE_DOWNLOAD_BASE}{tag_name}/{filename}");
            (Some(filename), Some(url), Some(sha256))
        }
        None => {
            let fallback = canonical_update_filename(&tag_name, &latest_version, kind);
            if is_safe_update_filename(&fallback, is_portable) {
                let url = format!("{GITHUB_RELEASE_DOWNLOAD_BASE}{tag_name}/{fallback}");
                (Some(fallback), Some(url), None)
            } else {
                (None, None, None)
            }
        }
    };

    // Fail closed: only enable automatic in-app download & launch when SHA-256 is available.
    let can_auto_install = installer_url.is_some() && installer_sha256.is_some();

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

/// Downloads the release package (NSIS `.exe`, MSI `.msi`, or Portable `.zip`) into `download_dir`,
/// verifies SHA-256 against `info.installer_sha256` (or fetches `SHA256SUMS.txt` if missing), and
/// returns the finalized local file path.
/// Downloads the update package to `download_dir`, verifies its SHA-256 against `SHA256SUMS.txt`,
/// and returns `(verified_path, expected_sha256)`.
pub async fn download_and_verify_installer_with_digest<F>(
    info: &AppUpdateInfo,
    download_dir: &Path,
    proxy: Option<&ProxyConfig>,
    mut on_progress: F,
) -> Result<(PathBuf, String), String>
where
    F: FnMut(AppUpdateProgress),
{
    download_and_verify_installer_inner(info, download_dir, proxy, &mut on_progress).await
}

pub async fn download_and_verify_installer<F>(
    info: &AppUpdateInfo,
    download_dir: &Path,
    proxy: Option<&ProxyConfig>,
    mut on_progress: F,
) -> Result<PathBuf, String>
where
    F: FnMut(AppUpdateProgress),
{
    download_and_verify_installer_inner(info, download_dir, proxy, &mut on_progress)
        .await
        .map(|(path, _)| path)
}

async fn download_and_verify_installer_inner<F>(
    info: &AppUpdateInfo,
    download_dir: &Path,
    proxy: Option<&ProxyConfig>,
    on_progress: &mut F,
) -> Result<(PathBuf, String), String>
where
    F: FnMut(AppUpdateProgress),
{
    if !info.can_auto_install {
        return Err("automatic install is unavailable for this build".to_string());
    }
    let filename = info
        .installer_filename
        .as_deref()
        .filter(|n| is_safe_update_filename(n, info.is_portable))
        .ok_or_else(|| "invalid update package filename".to_string())?;
    let installer_url = info
        .installer_url
        .as_deref()
        .filter(|u| u.starts_with(GITHUB_RELEASE_DOWNLOAD_BASE))
        .ok_or_else(|| "invalid update download URL".to_string())?;
    let mut expected_sha256 = info
        .installer_sha256
        .as_deref()
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|s| s.to_ascii_lowercase());
    if expected_sha256.is_none() {
        let kind = if info.is_portable {
            UpdatePackageKind::Portable
        } else if is_safe_msi_filename(filename) {
            UpdatePackageKind::Msi
        } else {
            UpdatePackageKind::Nsis
        };
        if let Some((manifest_name, digest)) =
            fetch_checksum_manifest(proxy, &info.tag_name, kind).await
            && manifest_name == filename
        {
            expected_sha256 = Some(digest);
        }
    }

    let expected_sha256 = expected_sha256
        .ok_or_else(|| "unable to verify update SHA-256 checksum from GitHub Releases".to_string())?;

    tokio::fs::create_dir_all(download_dir)
        .await
        .map_err(|e| format!("failed to prepare update download folder: {e}"))?;

    let final_path = download_dir.join(filename);
    let part_path = download_dir.join(format!("{filename}.part"));
    shell::reject_unc_path(&final_path)?;

    let mut resp_opt = None;
    let mut last_err: Option<String> = None;
    for cand_proxy in expand_proxy_candidates(proxy) {
        let client = match build_http_client_no_redirect_with_proxy(cand_proxy.as_ref()) {
            Ok(c) => c,
            Err(e) => {
                last_err = Some(e.to_string());
                continue;
            }
        };
        match get_following_allowed_redirects(
            &client,
            installer_url,
            Duration::from_secs(300),
            is_allowed_update_asset_url,
        )
        .await
        {
            Ok(r) => {
                resp_opt = Some(r);
                break;
            }
            Err(RedirectFetchError::Policy(msg)) => {
                return Err(msg);
            }
            Err(RedirectFetchError::Transport(msg)) => {
                last_err = Some(format!("failed to download update installer: {msg}"));
            }
        }
    }
    let resp = resp_opt
        .ok_or_else(|| last_err.unwrap_or_else(|| "failed to download update installer".to_string()))?;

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

    if let Some(total) = total_bytes
        && downloaded_bytes != total
    {
        let _ = tokio::fs::remove_file(&part_path).await;
        return Err(format!(
            "update download truncated ({downloaded_bytes} of {total} bytes)"
        ));
    }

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

    Ok((final_path, expected_sha256))
}

/// Removes leftover `Zing_*_x64-setup.exe` and `.part` staging files from `<data_dir>/updates`
/// and legacy `<data_dir>/tmp`.
pub fn cleanup_stale_installers(data_dir: &Path) {
    for dir_name in ["updates", "tmp"] {
        let dir = data_dir.join(dir_name);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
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
            if is_safe_nsis_filename(clean_name) || is_safe_msi_filename(clean_name) {
                let _ = std::fs::remove_file(path);
            }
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

    #[test]
    fn sha256sums_parser_selects_portable_and_msi_and_canonical_fallbacks() {
        let sample = "\
59f8594cb7dd189e0edaed57e5b3a8097ff3727189ffe8b3b3f3e6857c268865  Zing_1.2.12_x64.msix
0d7cfda8bd2c1cc4e949821c585ab1a533aa433ae94d5e74b158a3bef914e556  Zing_1.2.12_x64_en-US.msi
d94b536df90c4c4d8d1b878e1e4f5cf2c830c2445c33206daf2f322bc9a7d7dd  Zing_1.2.12_x64-setup.exe
6604a9da12f2f51d34fa95550af0442bc1dd8977f1282b64d60cab0f5bf60705  Zing-v1.2.12-windows-x64-portable.zip
";
        assert_eq!(
            parse_update_asset_from_sha256sums(sample, UpdatePackageKind::Portable),
            Some((
                "Zing-v1.2.12-windows-x64-portable.zip".to_string(),
                "6604a9da12f2f51d34fa95550af0442bc1dd8977f1282b64d60cab0f5bf60705".to_string()
            ))
        );
        assert_eq!(
            parse_update_asset_from_sha256sums(sample, UpdatePackageKind::Msi),
            Some((
                "Zing_1.2.12_x64_en-US.msi".to_string(),
                "0d7cfda8bd2c1cc4e949821c585ab1a533aa433ae94d5e74b158a3bef914e556".to_string()
            ))
        );
        assert_eq!(
            canonical_update_filename("v1.2.12", "1.2.12", UpdatePackageKind::Portable),
            "Zing-v1.2.12-windows-x64-portable.zip"
        );
        assert_eq!(
            canonical_update_filename("v1.2.12", "1.2.12", UpdatePackageKind::Msi),
            "Zing_1.2.12_x64_en-US.msi"
        );
        assert_eq!(
            canonical_update_filename("v1.2.12", "1.2.12", UpdatePackageKind::Nsis),
            "Zing_1.2.12_x64-setup.exe"
        );
    }

    #[test]
    fn detects_nsis_vs_msi_vs_portable_package_kind() {
        let tmp = std::env::temp_dir().join(format!("zing_pkg_kind_{}", uuid::Uuid::now_v7()));
        let nsis_dir = tmp.join("nsis");
        std::fs::create_dir_all(&nsis_dir).expect("create nsis dir");
        std::fs::write(nsis_dir.join("uninstall.exe"), b"stub").expect("write uninstall");
        assert_eq!(
            detect_update_package_kind_for_exe(&nsis_dir.join("zing-desktop.exe"), false),
            UpdatePackageKind::Nsis
        );
        assert_eq!(
            detect_update_package_kind_for_exe(&nsis_dir.join("zing-desktop.exe"), true),
            UpdatePackageKind::Portable
        );

        if let Ok(pf) = std::env::var("ProgramFiles") {
            let pf_exe = PathBuf::from(pf).join("Zing").join("zing-desktop.exe");
            assert_eq!(
                detect_update_package_kind_for_exe(&pf_exe, false),
                UpdatePackageKind::Msi
            );
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn download_and_verify_installer_fails_closed_without_sha256() {
        let info = AppUpdateInfo {
            current_version: "1.2.12".to_string(),
            latest_version: "1.2.20".to_string(),
            tag_name: "v0.0.0-nonexistent-tag".to_string(),
            release_url: "https://github.com/dxniyvl/Zing/releases/tag/v0.0.0-nonexistent-tag"
                .to_string(),
            installer_filename: Some("Zing_1.2.20_x64-setup.exe".to_string()),
            installer_url: Some(
                "https://github.com/dxniyvl/Zing/releases/download/v0.0.0-nonexistent-tag/Zing_1.2.20_x64-setup.exe"
                    .to_string(),
            ),
            installer_sha256: None,
            is_portable: false,
            can_auto_install: true,
        };
        let tmp = std::env::temp_dir().join(format!("zing_sha_fail_closed_{}", uuid::Uuid::now_v7()));
        let err = download_and_verify_installer(&info, &tmp, None, |_| {})
            .await
            .expect_err("must refuse unverified installer");
        assert!(err.contains("SHA-256"), "unexpected error: {err}");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn update_asset_url_allowlist_permits_github_cdn_and_rejects_downgrade_or_foreign_hosts() {
        for allowed in [
            "https://github.com/dxniyvl/Zing/releases/download/v1.2.20/SHA256SUMS.txt",
            "https://objects.githubusercontent.com/github-production-release-asset-2e65be/abc",
            "https://release-assets.githubusercontent.com/github-production-release-asset/abc",
            "https://github-releases.githubusercontent.com/12345/abc",
        ] {
            let url = Url::parse(allowed).expect("valid url");
            assert!(is_allowed_update_asset_url(&url), "should allow {allowed}");
        }

        for rejected in [
            "http://github.com/dxniyvl/Zing/releases/download/v1.2.20/SHA256SUMS.txt",
            "https://objects.githubusercontent.com.evil.example/payload",
            "https://evil.example/payload",
            "https://user:pass@objects.githubusercontent.com/payload",
        ] {
            let url = Url::parse(rejected).expect("valid url");
            assert!(!is_allowed_update_asset_url(&url), "should reject {rejected}");
        }
    }

    #[tokio::test]
    async fn get_following_allowed_redirects_follows_cross_origin_302_and_blocks_disallowed_targets() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn spawn_one_shot(response: &'static str) -> std::net::SocketAddr {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let addr = listener.local_addr().expect("addr");
            tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock.write_all(response.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
            });
            addr
        }

        let origin2 = spawn_one_shot(
            "HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\nverified-body",
        )
        .await;
        let redir_resp: &'static str = Box::leak(
            format!(
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{}/payload\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                origin2.port()
            )
            .into_boxed_str(),
        );
        let origin1 = spawn_one_shot(redir_resp).await;
        let client = build_http_client_no_redirect_with_proxy(None).expect("client");

        let start_url = format!("http://127.0.0.1:{}/start", origin1.port());
        let allowed_port = origin2.port();
        let resp = get_following_allowed_redirects(
            &client,
            &start_url,
            Duration::from_secs(5),
            |u| u.port() == Some(allowed_port),
        )
        .await
        .ok()
        .expect("should follow cross-origin 302 to allowed target");
        assert_eq!(resp.status().as_u16(), 200);
        let body = resp.text().await.expect("body");
        assert_eq!(body, "verified-body");

        let err = match get_following_allowed_redirects(
            &client,
            &start_url,
            Duration::from_secs(5),
            |_| false,
        )
        .await
        {
            Ok(_) => panic!("disallowed redirect must be rejected"),
            Err(e) => e,
        };
        match err {
            RedirectFetchError::Policy(msg) => {
                assert!(msg.contains("refused update redirect"), "msg={msg}");
            }
            RedirectFetchError::Transport(msg) => panic!("expected Policy, got Transport: {msg}"),
        }

        // Self-redirect loop must abort after MAX_UPDATE_REDIRECTS
        let loop_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loop");
        let loop_addr = loop_listener.local_addr().expect("loop addr");
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = loop_listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{}/loop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    loop_addr.port()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        let loop_url = format!("http://127.0.0.1:{}/loop", loop_addr.port());
        let loop_err = match get_following_allowed_redirects(
            &client,
            &loop_url,
            Duration::from_secs(5),
            |_| true,
        )
        .await
        {
            Ok(_) => panic!("redirect loop must fail"),
            Err(e) => e,
        };
        match loop_err {
            RedirectFetchError::Policy(msg) => {
                assert!(msg.contains("too many update redirects"), "msg={msg}");
            }
            RedirectFetchError::Transport(msg) => panic!("expected Policy, got Transport: {msg}"),
        }
    }

    #[test]
    fn ed25519_manifest_signature_fails_closed_on_tampered_or_malformed_input() {
        use ring::rand::SystemRandom;
        use ring::signature::{Ed25519KeyPair, KeyPair as _};

        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("keygen");
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("from_pkcs8");
        let pubkey_b64 = base64::engine::general_purpose::STANDARD.encode(pair.public_key().as_ref());

        let manifest = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  Zing_1.2.20_x64-setup.exe\n";
        let sig = pair.sign(manifest);
        let sig_b64 = base64::engine::general_purpose::STANDARD.encode(sig.as_ref());
        let sig_hex = hex::encode(sig.as_ref());

        assert!(verify_ed25519_manifest_signature(manifest, &sig_b64, &pubkey_b64).is_ok());
        assert!(verify_ed25519_manifest_signature(manifest, &sig_hex, &pubkey_b64).is_ok());

        let tampered = b"ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff  Zing_1.2.20_x64-setup.exe\n";
        assert!(verify_ed25519_manifest_signature(tampered, &sig_b64, &pubkey_b64).is_err());
        assert!(verify_ed25519_manifest_signature(manifest, "", &pubkey_b64).is_err());
        assert!(verify_ed25519_manifest_signature(manifest, "not-valid-sig", &pubkey_b64).is_err());
    }

    #[test]
    fn reverify_and_lock_installer_verifies_digest_and_blocks_concurrent_writers() {
        let tmp = std::env::temp_dir().join(format!("zing_reverify_lock_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&tmp).expect("mkdir");
        let exe_path = tmp.join("Zing_1.2.20_x64-setup.exe");
        let payload = b"MZ-verified-installer-payload";
        std::fs::write(&exe_path, payload).expect("write");
        let expected_sha = hex::encode(Sha256::digest(payload));

        assert!(reverify_and_lock_installer(&exe_path, &"0".repeat(64)).is_err());

        let locked = reverify_and_lock_installer(&exe_path, &expected_sha).expect("lock ok");
        #[cfg(windows)]
        {
            // While `locked` (FILE_SHARE_READ only) is held, opening for write must fail.
            assert!(
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&exe_path)
                    .is_err(),
                "concurrent writer must be blocked while installer lock handle is held"
            );
        }
        drop(locked);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
