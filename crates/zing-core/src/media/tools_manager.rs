use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use crc32fast::Hasher as Crc32Hasher;
use flate2::read::DeflateDecoder;
use futures_util::StreamExt;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::process::Command;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;
use zing_ipc::{
    MediaToolKind, MediaToolSource, MediaToolStatusEntry, MediaToolsStatus, ProxyConfig,
    ServerEvent, ToolInstallStage,
};

use crate::error::CoreError;
use crate::media::ffmpeg::{
    resolve_ffmpeg_binary_with_resources, spawn_in_kill_on_close_job, verify_ffmpeg_version,
    verify_ffprobe_binary, wait_with_bounded_output,
};
use crate::media::ytdlp::{resolve_ytdlp_binary_in, verify_ytdlp_binary};
use crate::net::proxy::{
    build_http_client_no_redirect_with_proxy, build_http_client_with_proxy,
};
use crate::storage::file::{move_file_ex_replace, to_windows_extended_path};

/// Release download base for Zing-hosted media tool binaries (`qjs.exe` and stripped LGPL FFmpeg).
const MEDIA_TOOLS_RELEASE_BASE: &str =
    "https://github.com/dxniyvl/Zing/releases/latest/download";
/// Maximum checksum document size (2 MiB).
const MAX_CHECKSUM_BYTES: usize = 2 * 1024 * 1024;
/// Maximum total uncompressed size extracted from a single tool archive (64 MiB).
pub const DEFAULT_MAX_EXTRACT_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum asset download size (512 MiB).
const MAX_ASSET_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;
/// Maximum ZIP central directory entries permitted in a tool archive.
const MAX_ZIP_ENTRIES: usize = 8_192;

/// Default managed tools directory: `%LOCALAPPDATA%\Zing\bin` on Windows.
pub fn default_managed_tools_dir() -> PathBuf {
    #[cfg(windows)]
    if let Ok(local) = std::env::var("LOCALAPPDATA")
        && !local.trim().is_empty()
    {
        return PathBuf::from(local).join("Zing").join("bin");
    }
    #[cfg(not(windows))]
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("zing").join("bin");
    }
    std::env::temp_dir().join("zing-bin")
}

/// Managed `yt-dlp` binary path inside `managed_dir`.
pub fn managed_ytdlp_path(managed_dir: &Path) -> PathBuf {
    let exe = if cfg!(windows) {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    };
    managed_dir.join(exe)
}

/// Managed `quickjs` (`qjs.exe`) binary path inside `managed_dir`.
pub fn managed_quickjs_path(managed_dir: &Path) -> PathBuf {
    let exe = if cfg!(windows) { "qjs.exe" } else { "qjs" };
    managed_dir.join(exe)
}

/// Best-effort cleanup of stale legacy `deno.exe` / `deno` inside `managed_dir`.
fn cleanup_stale_managed_deno(managed_dir: &Path) {
    for name in ["deno.exe", "deno"] {
        let legacy = managed_dir.join(name);
        let eff = to_windows_extended_path(&legacy);
        if eff.is_file() {
            let _ = std::fs::remove_file(&eff);
        }
    }
}

/// Managed `ffmpeg` directory inside `managed_dir` (`<managed_dir>/ffmpeg`).
pub fn managed_ffmpeg_dir(managed_dir: &Path) -> PathBuf {
    managed_dir.join("ffmpeg")
}

/// Managed `ffmpeg` binary path inside `managed_dir` (`<managed_dir>/ffmpeg/ffmpeg.exe`).
pub fn managed_ffmpeg_path(managed_dir: &Path) -> PathBuf {
    let exe = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    managed_ffmpeg_dir(managed_dir).join(exe)
}

/// Managed `ffprobe` binary path inside `managed_dir` (`<managed_dir>/ffmpeg/ffprobe.exe`).
pub fn managed_ffprobe_path(managed_dir: &Path) -> PathBuf {
    let exe = if cfg!(windows) {
        "ffprobe.exe"
    } else {
        "ffprobe"
    };
    managed_ffmpeg_dir(managed_dir).join(exe)
}

/// Validates lexical properties of a `quickjs` executable path (native `.exe` on Windows,
/// rejects shell/script wrappers & interpreters, enforces `qjs` or `quickjs` filename stem).
fn validate_quickjs_path_syntax(exe: &Path) -> Result<(), CoreError> {
    let raw = exe.to_string_lossy();
    if raw.trim().is_empty() || raw.contains('\0') {
        return Err(CoreError::InvalidUrl(
            "quickjs executable path is empty or invalid".to_string(),
        ));
    }
    if !exe.is_absolute() {
        return Err(CoreError::InvalidUrl(
            "quickjs executable path must be absolute".to_string(),
        ));
    }

    if let Some(ext) = exe.extension().and_then(|e| e.to_str()) {
        let ext_lower = ext.to_ascii_lowercase();
        if matches!(
            ext_lower.as_str(),
            "bat"
                | "cmd"
                | "ps1"
                | "vbs"
                | "vbe"
                | "js"
                | "jse"
                | "wsf"
                | "wsh"
                | "com"
                | "msi"
                | "scr"
                | "hta"
                | "lnk"
                | "py"
                | "pyw"
        ) {
            return Err(CoreError::InvalidUrl(format!(
                "refusing to invoke script wrapper '.{ext_lower}' as quickjs"
            )));
        }
        #[cfg(windows)]
        if ext_lower != "exe" {
            return Err(CoreError::InvalidUrl(format!(
                "quickjs path must be a native .exe binary on Windows, got '.{ext_lower}'"
            )));
        }
    } else {
        #[cfg(windows)]
        return Err(CoreError::InvalidUrl(
            "quickjs path must be a native .exe binary on Windows".to_string(),
        ));
    }

    let fname = exe
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| CoreError::InvalidUrl("invalid quickjs filename".to_string()))?;
    let fname_lower = fname.to_ascii_lowercase();
    if matches!(
        fname_lower.as_str(),
        "cmd"
            | "cmd.exe"
            | "command.com"
            | "powershell"
            | "powershell.exe"
            | "pwsh"
            | "pwsh.exe"
            | "wscript"
            | "wscript.exe"
            | "cscript"
            | "cscript.exe"
            | "sh"
            | "bash"
            | "bash.exe"
            | "wsl"
            | "wsl.exe"
            | "python"
            | "python.exe"
            | "python3"
            | "python3.exe"
    ) {
        return Err(CoreError::InvalidUrl(format!(
            "refusing to invoke shell/script interpreter '{fname}' as quickjs"
        )));
    }

    let stem = exe
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let stem_ok = stem == "qjs"
        || stem.starts_with("qjs-")
        || stem.starts_with("qjs_")
        || stem == "quickjs"
        || stem.starts_with("quickjs-")
        || stem.starts_with("quickjs_");
    if !stem_ok {
        return Err(CoreError::InvalidUrl(format!(
            "refusing to invoke '{fname}': executable name must start with 'qjs' or 'quickjs'"
        )));
    }

    Ok(())
}

/// Validates that a `quickjs` executable path is a native binary (never a shell script wrapper,
/// shell interpreter, or symlink/reparse point resolving to a disallowed target).
pub fn validate_quickjs_executable(exe: &Path) -> Result<(), CoreError> {
    validate_quickjs_path_syntax(exe)?;
    if std::fs::symlink_metadata(exe).is_ok() {
        let canonical = std::fs::canonicalize(exe).map_err(|e| {
            CoreError::InvalidUrl(format!(
                "failed to resolve quickjs executable '{}': {e}",
                exe.display()
            ))
        })?;
        validate_quickjs_path_syntax(&canonical)?;
    }
    Ok(())
}

/// Validates a user-configured `AppSettings.quickjs_path` (absolute directory containing `qjs.exe`
/// or `quickjs.exe`, or absolute path to a `qjs*.exe` / `quickjs*.exe` native binary).
pub fn validate_configured_quickjs_path(raw: &str) -> Result<Option<PathBuf>, CoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.contains('\0') {
        return Err(CoreError::InvalidUrl(
            "quickjs_path contains invalid NUL byte".to_string(),
        ));
    }
    let p = PathBuf::from(trimmed);
    if !p.is_absolute() {
        return Err(CoreError::InvalidUrl(
            "quickjs_path must be an absolute path".to_string(),
        ));
    }
    let candidate = if p.is_dir() {
        let primary = p.join(if cfg!(windows) { "qjs.exe" } else { "qjs" });
        let fallback = p.join(if cfg!(windows) {
            "quickjs.exe"
        } else {
            "quickjs"
        });
        if primary.is_file() || !fallback.is_file() {
            primary
        } else {
            fallback
        }
    } else {
        p
    };
    validate_quickjs_executable(&candidate)?;
    Ok(Some(candidate))
}

fn bundled_quickjs_candidates(
    resource_dir: Option<&Path>,
    exe_dir: Option<&Path>,
    exe_name: &str,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(res) = resource_dir {
        out.push(res.join("tools").join(exe_name));
        out.push(res.join("bin").join(exe_name));
    }
    if let Some(dir) = exe_dir {
        out.push(dir.join("tools").join(exe_name));
        if dir
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("bin"))
            && let Some(parent) = dir.parent()
        {
            out.push(parent.join("tools").join(exe_name));
        }
        out.push(dir.join("bin").join(exe_name));
        if dir
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("bin"))
        {
            out.push(dir.join(exe_name));
        }
    }
    out
}

/// Resolves `quickjs` (`qjs.exe`) binary path and source in strict priority:
/// 1. Explicit user-configured path (`AppSettings.quickjs_path`)
/// 2. Managed directory (`%LOCALAPPDATA%\Zing\bin\qjs.exe`)
/// 3. Bundled app resources (`<resource_dir>\tools\qjs.exe`)
/// 4. Portable folder next to executable (`<exe_dir>\tools\qjs.exe`, with legacy `bin\` fallback)
/// 5. System `PATH` (`qjs.exe`)
pub fn resolve_quickjs_binary_in_dirs(
    configured_path: Option<&str>,
    managed_dir: Option<&Path>,
    resource_dir: Option<&Path>,
    exe_dir: Option<&Path>,
    path_env: Option<&std::ffi::OsStr>,
) -> Option<(PathBuf, MediaToolSource)> {
    if let Some(cfg) = configured_path
        && let Ok(Some(candidate)) = validate_configured_quickjs_path(cfg)
        && candidate.is_file()
    {
        return Some((candidate, MediaToolSource::Custom));
    }

    let managed_root = managed_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(default_managed_tools_dir);
    let managed = managed_quickjs_path(&managed_root);
    if managed.is_file() && validate_quickjs_executable(&managed).is_ok() {
        return Some((managed, MediaToolSource::Managed));
    }

    let exe_name = if cfg!(windows) { "qjs.exe" } else { "qjs" };
    for candidate in bundled_quickjs_candidates(resource_dir, exe_dir, exe_name) {
        if candidate.is_file() && validate_quickjs_executable(&candidate).is_ok() {
            return Some((candidate, MediaToolSource::Bundled));
        }
    }

    if let Some(paths) = path_env {
        for dir in std::env::split_paths(paths) {
            if !dir.is_absolute() {
                continue;
            }
            let candidate = dir.join(exe_name);
            if candidate.is_file() && validate_quickjs_executable(&candidate).is_ok() {
                return Some((candidate, MediaToolSource::Path));
            }
        }
    }

    None
}

/// Resolves `quickjs` (`qjs.exe`) binary path and source using an explicit `exe_dir` and `PATH`.
pub fn resolve_quickjs_binary_with_dirs(
    configured_path: Option<&str>,
    managed_dir: Option<&Path>,
    exe_dir: Option<&Path>,
    path_env: Option<&std::ffi::OsStr>,
) -> Option<(PathBuf, MediaToolSource)> {
    resolve_quickjs_binary_in_dirs(configured_path, managed_dir, None, exe_dir, path_env)
}

/// Resolves `quickjs` (`qjs.exe`) binary path and source using an explicit `exe_dir` and `PATH`.
pub fn resolve_quickjs_binary_with_exe_dir(
    configured_path: Option<&str>,
    managed_dir: Option<&Path>,
    exe_dir: Option<&Path>,
) -> Option<(PathBuf, MediaToolSource)> {
    let path_env = std::env::var_os("PATH");
    resolve_quickjs_binary_in_dirs(
        configured_path,
        managed_dir,
        None,
        exe_dir,
        path_env.as_deref(),
    )
}

/// Resolves `quickjs` (`qjs.exe`) binary path and source using `resource_dir`, `current_exe`, and `PATH`.
pub fn resolve_quickjs_binary_with_resources(
    configured_path: Option<&str>,
    managed_dir: Option<&Path>,
    resource_dir: Option<&Path>,
) -> Option<(PathBuf, MediaToolSource)> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let path_env = std::env::var_os("PATH");
    resolve_quickjs_binary_in_dirs(
        configured_path,
        managed_dir,
        resource_dir,
        exe_dir.as_deref(),
        path_env.as_deref(),
    )
}

/// Resolves `quickjs` (`qjs.exe`) binary path and source in strict priority:
/// 1. Explicit user-configured path (`AppSettings.quickjs_path`)
/// 2. Managed directory (`%LOCALAPPDATA%\Zing\bin\qjs.exe`)
/// 3. Bundled installation directory (`tools\qjs.exe` or legacy `bin\qjs.exe`)
/// 4. System `PATH` (`qjs.exe`)
pub fn resolve_quickjs_binary_in(
    configured_path: Option<&str>,
    managed_dir: Option<&Path>,
) -> Option<(PathBuf, MediaToolSource)> {
    resolve_quickjs_binary_with_resources(configured_path, managed_dir, None)
}

/// Resolves `quickjs` binary path: configured -> managed -> bundled -> `PATH`.
pub fn resolve_quickjs_binary(configured_path: Option<&str>) -> Option<PathBuf> {
    resolve_quickjs_binary_in(configured_path, None).map(|(p, _)| p)
}

/// Parses a version string from `qjs --version` output
/// (e.g. `0.18.0`, `v0.18.0`, `quickjs-ng 0.18.0`, `QuickJS-NG version 0.18.0`).
pub fn parse_quickjs_version_output(stdout: &str) -> Option<String> {
    let first = stdout.lines().find(|l| !l.trim().is_empty())?.trim();
    if first.is_empty() || first.len() > 128 {
        return None;
    }
    let mut rest = first;
    for prefix in ["quickjs-ng", "quickjs"] {
        if rest
            .get(..prefix.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
        {
            let after = rest.get(prefix.len()..).unwrap_or("").trim_start();
            if after.is_empty()
                || after.starts_with(char::is_whitespace)
                || rest.len() > prefix.len()
            {
                rest = after;
                if rest
                    .get(..7)
                    .is_some_and(|s| s.eq_ignore_ascii_case("version"))
                {
                    rest = rest.get(7..).unwrap_or("").trim_start();
                }
                break;
            }
        }
    }
    let token = rest.split_whitespace().next().unwrap_or("").trim();
    let cleaned = token
        .strip_prefix(['v', 'V'])
        .filter(|s| s.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .unwrap_or(token);
    if cleaned.is_empty()
        || cleaned.len() > 64
        || !cleaned.chars().next().is_some_and(|c| c.is_ascii_digit())
    {
        None
    } else {
        Some(cleaned.to_string())
    }
}

fn parse_quickjs_semver(version: &str) -> Option<(u64, u64, u64)> {
    let stripped = version.trim().trim_start_matches(['v', 'V']);
    let core = stripped.split(['-', '+']).next()?.trim();
    let mut parts = core.split('.');
    let major_s = parts.next()?;
    let minor_s = parts.next()?;
    let patch_s = parts.next();
    if parts.next().is_some() {
        return None;
    }
    let is_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !is_digits(major_s) || !is_digits(minor_s) {
        return None;
    }
    let major = major_s.parse::<u64>().ok()?;
    let minor = minor_s.parse::<u64>().ok()?;
    let patch = match patch_s {
        Some(p) => {
            if !is_digits(p) {
                return None;
            }
            p.parse::<u64>().ok()?
        }
        None => 0,
    };
    Some((major, minor, patch))
}

/// Verifies that an existing `qjs` binary responds cleanly to `--version` inside a Windows
/// Job Object with `CREATE_NO_WINDOW | CREATE_SUSPENDED` and enforces QuickJS-NG >= 0.12.0
/// whenever semver parses.
pub async fn verify_quickjs_binary(bin: &Path) -> Result<String, CoreError> {
    validate_quickjs_executable(bin)?;
    let mut cmd = Command::new(bin);
    cmd.arg("--version")
        .current_dir(std::env::temp_dir())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let (child, job_guard) = spawn_in_kill_on_close_job(&mut cmd).map_err(|e| {
        CoreError::InvalidUrl(format!("failed to execute quickjs at {}: {e}", bin.display()))
    })?;
    let (status, stdout_bytes, _) = wait_with_bounded_output(
        child,
        job_guard,
        64 * 1024,
        0,
        Duration::from_secs(8),
        "qjs --version",
    )
    .await
    .map_err(|e| CoreError::InvalidUrl(e.to_string()))?;

    if !status.success() {
        return Err(CoreError::InvalidUrl(format!(
            "quickjs binary exited with status {}",
            status.code().unwrap_or(-1)
        )));
    }
    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let version = parse_quickjs_version_output(&stdout).ok_or_else(|| {
        CoreError::InvalidUrl(
            "binary returned empty or invalid qjs --version output".to_string(),
        )
    })?;
    if let Some((major, minor, _)) = parse_quickjs_semver(&version)
        && (major, minor) < (0, 12)
    {
        return Err(CoreError::InvalidUrl(format!(
            "quickjs version '{version}' is below minimum required 0.12.0"
        )));
    }
    Ok(version)
}

/// Upstream source descriptor for one managed media tool.
#[derive(Debug, Clone)]
pub struct ToolAssetSource {
    /// Optional `releases/latest` URL to follow `302` redirect and lock the release tag before
    /// fetching checksum + asset (avoids `api.github.com` rate limits and mid-release skew).
    pub latest_release_url: Option<String>,
    /// Direct fallback asset URL when tag locking is not used.
    pub asset_url: String,
    /// Direct fallback checksum URL when tag locking is not used.
    pub checksum_url: String,
    /// Exact asset filename expected inside checksum documents and release tag URLs.
    pub asset_filename: String,
    /// Exact checksum filename expected inside release tag URLs.
    pub checksum_filename: String,
}

/// Configurable upstream endpoints for all three managed media tools (overridable in tests).
#[derive(Debug, Clone)]
pub struct ToolEndpoints {
    pub ytdlp: ToolAssetSource,
    pub quickjs: ToolAssetSource,
    pub ffmpeg: ToolAssetSource,
    pub max_extract_bytes: u64,
}

impl Default for ToolEndpoints {
    fn default() -> Self {
        Self {
            ytdlp: ToolAssetSource {
                latest_release_url: Some(
                    "https://github.com/yt-dlp/yt-dlp/releases/latest".to_string(),
                ),
                asset_url: "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe"
                    .to_string(),
                checksum_url:
                    "https://github.com/yt-dlp/yt-dlp/releases/latest/download/SHA2-256SUMS"
                        .to_string(),
                asset_filename: "yt-dlp.exe".to_string(),
                checksum_filename: "SHA2-256SUMS".to_string(),
            },
            quickjs: ToolAssetSource {
                latest_release_url: Some(
                    "https://github.com/dxniyvl/Zing/releases/latest".to_string(),
                ),
                asset_url: format!("{MEDIA_TOOLS_RELEASE_BASE}/qjs.exe"),
                checksum_url: format!("{MEDIA_TOOLS_RELEASE_BASE}/MEDIA_TOOLS_SHA256SUMS.txt"),
                asset_filename: "qjs.exe".to_string(),
                checksum_filename: "MEDIA_TOOLS_SHA256SUMS.txt".to_string(),
            },
            ffmpeg: ToolAssetSource {
                latest_release_url: Some(
                    "https://github.com/dxniyvl/Zing/releases/latest".to_string(),
                ),
                asset_url: format!("{MEDIA_TOOLS_RELEASE_BASE}/zing-ffmpeg-win64-lgpl.zip"),
                checksum_url: format!("{MEDIA_TOOLS_RELEASE_BASE}/MEDIA_TOOLS_SHA256SUMS.txt"),
                asset_filename: "zing-ffmpeg-win64-lgpl.zip".to_string(),
                checksum_filename: "MEDIA_TOOLS_SHA256SUMS.txt".to_string(),
            },
            max_extract_bytes: DEFAULT_MAX_EXTRACT_BYTES,
        }
    }
}

impl ToolEndpoints {
    pub fn source_for(&self, tool: MediaToolKind) -> &ToolAssetSource {
        match tool {
            MediaToolKind::Ytdlp => &self.ytdlp,
            MediaToolKind::Quickjs => &self.quickjs,
            MediaToolKind::Ffmpeg => &self.ffmpeg,
        }
    }
}

/// Persisted metadata record for one managed tool in `%LOCALAPPDATA%\Zing\bin\manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedToolRecord {
    pub version: String,
    #[serde(default)]
    pub release_tag: Option<String>,
    pub sha256: String,
    pub installed_at_ms: i64,
}

/// Persisted manifest file stored at `<managed_dir>/manifest.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ManagedToolsManifest {
    #[serde(default)]
    pub tools: HashMap<String, ManagedToolRecord>,
}

fn tool_manifest_key(tool: MediaToolKind) -> &'static str {
    match tool {
        MediaToolKind::Ytdlp => "ytdlp",
        MediaToolKind::Ffmpeg => "ffmpeg",
        MediaToolKind::Quickjs => "quickjs",
    }
}

/// Loads `<managed_dir>/manifest.json` if present, returning an empty manifest otherwise.
pub fn load_managed_manifest(managed_dir: &Path) -> ManagedToolsManifest {
    let path = managed_dir.join("manifest.json");
    let eff = to_windows_extended_path(&path);
    std::fs::read_to_string(&eff)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// Atomically writes `<managed_dir>/manifest.json` via temp file + rename.
fn save_managed_manifest(
    managed_dir: &Path,
    manifest: &ManagedToolsManifest,
) -> Result<(), CoreError> {
    let eff_dir = to_windows_extended_path(managed_dir);
    std::fs::create_dir_all(&eff_dir)?;
    let tmp = managed_dir.join(format!(".manifest-{}.tmp", Uuid::now_v7()));
    let dst = managed_dir.join("manifest.json");
    let bytes = serde_json::to_vec_pretty(manifest)
        .map_err(|e| CoreError::Internal(format!("failed to serialize tool manifest: {e}")))?;
    let eff_tmp = to_windows_extended_path(&tmp);
    let mut file = File::create(&eff_tmp)?;
    file.write_all(&bytes)?;
    file.sync_data()?;
    drop(file);
    let eff_dst = to_windows_extended_path(&dst);
    if let Err(err) = move_file_ex_replace(&eff_tmp, &eff_dst) {
        let _ = std::fs::remove_file(&eff_tmp);
        return Err(err.into());
    }
    Ok(())
}

/// Returns `true` iff `token` is strictly 64 ASCII hexadecimal characters.
pub fn is_valid_sha256_hex(token: &str) -> bool {
    let t = token.trim();
    t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit())
}

fn filename_basename(raw: &str) -> &str {
    let trimmed = raw.trim().trim_start_matches('*').trim();
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .trim()
}

/// Parses a SHA-256 checksum document in either:
/// 1. Windows PowerShell `Get-FileHash` format (`Algorithm : SHA256` / `Hash : <64-hex>` / `Path : ...`
///    or tabular `SHA256 <64-hex> <path>`), OR
/// 2. GNU `sha256sum` / `SHA2-256SUMS` format (`<64-hex>  <filename>` or `<64-hex> *<filename>`), OR
/// 3. Bare single-line `<64-hex>` format.
///
/// Strictly validates 64 hexadecimal characters before trusting any hash token (never accepts
/// header tokens such as `"Algorithm"` or `"SHA256"`).
pub fn parse_sha256_checksum(
    text: &str,
    expected_filename: Option<&str>,
) -> Result<String, CoreError> {
    let cleaned = text.trim_start_matches('\u{feff}');
    let target_lower = expected_filename.map(|f| filename_basename(f).to_ascii_lowercase());

    // Pass 1: PowerShell `Get-FileHash` key-value blocks (`Hash : <64-hex>`, optional `Path : ...`)
    let mut ps_hash: Option<String> = None;
    let mut ps_path: Option<String> = None;
    let mut ps_blocks: Vec<(Option<String>, String)> = Vec::new();

    for line in cleaned.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if let Some(h) = ps_hash.take() {
                ps_blocks.push((ps_path.take(), h));
            } else {
                ps_path = None;
            }
            continue;
        }
        // PowerShell tabular Get-FileHash: `SHA256   <64-hex>   <path>`
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() >= 2
            && parts[0].eq_ignore_ascii_case("sha256")
            && is_valid_sha256_hex(parts[1])
        {
            let path_opt = if parts.len() >= 3 {
                Some(parts[2..].join(" "))
            } else {
                None
            };
            ps_blocks.push((path_opt, parts[1].to_ascii_lowercase()));
            continue;
        }

        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "hash" && is_valid_sha256_hex(val) {
                ps_hash = Some(val.to_ascii_lowercase());
            } else if key == "path" && !val.is_empty() {
                ps_path = Some(val.to_string());
            }
            continue;
        }
    }
    if let Some(h) = ps_hash.take() {
        ps_blocks.push((ps_path.take(), h));
    }

    if !ps_blocks.is_empty() {
        if let Some(ref target) = target_lower {
            if let Some((_, hash)) = ps_blocks.iter().find(|(p, _)| {
                p.as_deref()
                    .is_some_and(|raw| filename_basename(raw).to_ascii_lowercase() == *target)
            }) {
                return Ok(hash.clone());
            }
            if ps_blocks.len() == 1 && ps_blocks[0].0.is_none() {
                return Ok(ps_blocks[0].1.clone());
            }
            return Err(CoreError::Media(format!(
                "PowerShell checksum document did not contain a matching SHA-256 entry for '{target}'"
            )));
        }
        return Ok(ps_blocks[0].1.clone());
    }

    // Pass 2: GNU `<64-hex>  <filename>` / `<64-hex> *<filename>` or bare `<64-hex>`
    let mut gnu_entries: Vec<(Option<String>, String)> = Vec::new();
    for line in cleaned.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut iter = trimmed.splitn(2, char::is_whitespace);
        let first = iter.next().unwrap_or("").trim();
        if !is_valid_sha256_hex(first) {
            continue;
        }
        let rest = iter.next().map(str::trim).filter(|s| !s.is_empty());
        gnu_entries.push((
            rest.map(|r| filename_basename(r).to_string()),
            first.to_ascii_lowercase(),
        ));
    }

    if let Some(ref target) = target_lower {
        if let Some((_, hash)) = gnu_entries.iter().find(|(fname, _)| {
            fname
                .as_deref()
                .is_some_and(|f| f.to_ascii_lowercase() == *target)
        }) {
            return Ok(hash.clone());
        }
        // Accept bare single-hash file only when no filenames were listed at all
        if gnu_entries.len() == 1 && gnu_entries[0].0.is_none() {
            return Ok(gnu_entries[0].1.clone());
        }
        return Err(CoreError::Media(format!(
            "SHA-256 checksum file did not contain a valid 64-hex entry for '{target}'"
        )));
    }

    gnu_entries
        .into_iter()
        .next()
        .map(|(_, h)| h)
        .ok_or_else(|| {
            CoreError::Media("checksum file contained no valid 64-character SHA-256 hex digest".to_string())
        })
}

/// Extraction target filter for managed tool ZIP archives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZipExtractTarget {
    Ffmpeg,
}

/// Validates a single ZIP entry path against Zip-Slip traversal, absolute paths, drive letters,
/// and NUL bytes. Returns the normalized forward-slash relative path.
fn validate_zip_entry_path(raw: &str) -> Result<String, CoreError> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(CoreError::Media(
            "ZIP archive contains empty or NUL entry path".to_string(),
        ));
    }
    let normalized = raw.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(CoreError::Media(format!(
            "Zip-Slip rejected: absolute entry path '{raw}'"
        )));
    }
    if normalized.as_bytes().get(1) == Some(&b':')
        || normalized
            .split('/')
            .any(|seg| seg == ".." || seg.contains(':'))
    {
        return Err(CoreError::Media(format!(
            "Zip-Slip rejected: unsafe path traversal in ZIP entry '{raw}'"
        )));
    }
    Ok(normalized)
}

fn match_zip_extract_filename(normalized_path: &str, target: ZipExtractTarget) -> Option<String> {
    if normalized_path.ends_with('/') {
        return None;
    }
    let segments: Vec<&str> = normalized_path
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let file_name = *segments.last()?;
    let lower = file_name.to_ascii_lowercase();

    match target {
        ZipExtractTarget::Ffmpeg => {
            if lower == "copying.lgplv2.1" {
                return Some("COPYING.LGPLv2.1".to_string());
            }
            let parent_is_bin = segments
                .len()
                .checked_sub(2)
                .and_then(|idx| segments.get(idx))
                .is_some_and(|parent| parent.eq_ignore_ascii_case("bin"));
            if !parent_is_bin {
                return None;
            }
            let allowed = if cfg!(windows) {
                lower == "ffmpeg.exe" || lower == "ffprobe.exe" || lower.ends_with(".dll")
            } else {
                lower == "ffmpeg"
                    || lower == "ffprobe"
                    || lower.ends_with(".so")
                    || lower.ends_with(".dylib")
                    || lower.ends_with(".dll")
            };
            if allowed {
                Some(file_name.to_string())
            } else {
                None
            }
        }
    }
}

fn read_u16_le(slice: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(slice.get(off..off + 2)?.try_into().ok()?))
}

fn read_u32_le(slice: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(slice.get(off..off + 4)?.try_into().ok()?))
}

fn read_u64_le(slice: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(slice.get(off..off + 8)?.try_into().ok()?))
}

/// Extracts only allowed tool binaries from a local ZIP archive into `dest_dir` with strict
/// Zip-Slip rejection across ALL archive entries, CRC-32 verification, and total extracted byte cap.
pub fn extract_zip_filtered(
    zip_path: &Path,
    dest_dir: &Path,
    target: ZipExtractTarget,
    max_total_bytes: u64,
) -> Result<Vec<PathBuf>, CoreError> {
    extract_zip_filtered_cancellable(zip_path, dest_dir, target, max_total_bytes, None)
}

pub fn extract_zip_filtered_cancellable(
    zip_path: &Path,
    dest_dir: &Path,
    target: ZipExtractTarget,
    max_total_bytes: u64,
    cancel: Option<&CancellationToken>,
) -> Result<Vec<PathBuf>, CoreError> {
    let eff_zip = to_windows_extended_path(zip_path);
    let mut file = File::open(&eff_zip)?;
    let file_len = file.metadata()?.len();
    if file_len < 22 {
        return Err(CoreError::Media("ZIP archive is truncated".to_string()));
    }

    // Locate EOCD signature `0x06054b50` within last 65,557 bytes.
    let tail_len = file_len.min(65_557) as usize;
    let tail_start = file_len - tail_len as u64;
    file.seek(SeekFrom::Start(tail_start))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)?;

    let eocd_rel = (0..=tail_len - 22)
        .rev()
        .find(|&i| read_u32_le(&tail, i) == Some(0x0605_4b50))
        .ok_or_else(|| CoreError::Media("invalid ZIP archive: missing EOCD signature".to_string()))?;

    let mut total_entries = u64::from(read_u16_le(&tail, eocd_rel + 10).unwrap_or(0));
    let mut cd_size = u64::from(read_u32_le(&tail, eocd_rel + 12).unwrap_or(0));
    let mut cd_offset = u64::from(read_u32_le(&tail, eocd_rel + 16).unwrap_or(0));

    // Handle ZIP64 End of Central Directory Locator (`0x07064b50`) if present.
    let eocd_abs = tail_start + eocd_rel as u64;
    if eocd_abs >= 20 {
        let mut loc = [0u8; 20];
        file.seek(SeekFrom::Start(eocd_abs - 20))?;
        if file.read_exact(&mut loc).is_ok() && read_u32_le(&loc, 0) == Some(0x0706_4b50) {
            let z64_off = read_u64_le(&loc, 8).unwrap_or(0);
            if z64_off.checked_add(56).is_some_and(|end| end <= file_len) {
                let mut z64 = [0u8; 56];
                file.seek(SeekFrom::Start(z64_off))?;
                file.read_exact(&mut z64)?;
                if read_u32_le(&z64, 0) == Some(0x0606_4b50) {
                    if total_entries == 0xFFFF {
                        total_entries = read_u64_le(&z64, 32).unwrap_or(total_entries);
                    }
                    if cd_size == 0xFFFF_FFFF {
                        cd_size = read_u64_le(&z64, 40).unwrap_or(cd_size);
                    }
                    if cd_offset == 0xFFFF_FFFF {
                        cd_offset = read_u64_le(&z64, 48).unwrap_or(cd_offset);
                    }
                }
            }
        }
    }

    if total_entries as usize > MAX_ZIP_ENTRIES {
        return Err(CoreError::Media(format!(
            "ZIP archive exceeds maximum entry limit ({total_entries} > {MAX_ZIP_ENTRIES})"
        )));
    }
    if cd_offset.saturating_add(cd_size) > file_len || cd_size > 32 * 1024 * 1024 {
        return Err(CoreError::Media(
            "ZIP central directory bounds are invalid or exceed safety limit".to_string(),
        ));
    }

    file.seek(SeekFrom::Start(cd_offset))?;
    let mut cd = vec![0u8; cd_size as usize];
    file.read_exact(&mut cd)?;

    struct MatchedEntry {
        out_name: String,
        compression_method: u16,
        expected_crc: u32,
        compressed_size: u64,
        uncompressed_size: u64,
        local_header_offset: u64,
    }

    let mut matched: Vec<MatchedEntry> = Vec::new();
    let mut cursor = 0usize;
    for _ in 0..total_entries {
        if cursor + 46 > cd.len() {
            return Err(CoreError::Media(
                "truncated ZIP central directory header".to_string(),
            ));
        }
        if read_u32_le(&cd, cursor) != Some(0x0201_4b50) {
            return Err(CoreError::Media(
                "invalid ZIP central directory entry signature".to_string(),
            ));
        }
        let compression_method = read_u16_le(&cd, cursor + 10).unwrap_or(0);
        let expected_crc = read_u32_le(&cd, cursor + 16).unwrap_or(0);
        let mut compressed_size = u64::from(read_u32_le(&cd, cursor + 20).unwrap_or(0));
        let mut uncompressed_size = u64::from(read_u32_le(&cd, cursor + 24).unwrap_or(0));
        let name_len = usize::from(read_u16_le(&cd, cursor + 28).unwrap_or(0));
        let extra_len = usize::from(read_u16_le(&cd, cursor + 30).unwrap_or(0));
        let comment_len = usize::from(read_u16_le(&cd, cursor + 32).unwrap_or(0));
        let mut local_header_offset = u64::from(read_u32_le(&cd, cursor + 42).unwrap_or(0));

        let name_start = cursor + 46;
        let extra_start = name_start + name_len;
        let next_cursor = extra_start + extra_len + comment_len;
        if next_cursor > cd.len() {
            return Err(CoreError::Media(
                "truncated ZIP central directory entry payload".to_string(),
            ));
        }

        // Parse ZIP64 extra field (`0x0001`) when 32-bit sentinels are present.
        if uncompressed_size == 0xFFFF_FFFF
            || compressed_size == 0xFFFF_FFFF
            || local_header_offset == 0xFFFF_FFFF
        {
            let extra = &cd[extra_start..extra_start + extra_len];
            let mut ex = 0usize;
            while ex + 4 <= extra.len() {
                let id = read_u16_le(extra, ex).unwrap_or(0);
                let sz = usize::from(read_u16_le(extra, ex + 2).unwrap_or(0));
                if ex + 4 + sz > extra.len() {
                    break;
                }
                if id == 0x0001 {
                    let mut p = ex + 4;
                    if uncompressed_size == 0xFFFF_FFFF && p + 8 <= ex + 4 + sz {
                        uncompressed_size = read_u64_le(extra, p).unwrap_or(uncompressed_size);
                        p += 8;
                    }
                    if compressed_size == 0xFFFF_FFFF && p + 8 <= ex + 4 + sz {
                        compressed_size = read_u64_le(extra, p).unwrap_or(compressed_size);
                        p += 8;
                    }
                    if local_header_offset == 0xFFFF_FFFF && p + 8 <= ex + 4 + sz {
                        local_header_offset = read_u64_le(extra, p).unwrap_or(local_header_offset);
                    }
                    break;
                }
                ex += 4 + sz;
            }
        }

        let raw_name = String::from_utf8_lossy(&cd[name_start..extra_start]);
        // Validate EVERY entry path against Zip-Slip before extracting anything.
        let normalized = validate_zip_entry_path(&raw_name)?;

        if let Some(out_name) = match_zip_extract_filename(&normalized, target) {
            matched.push(MatchedEntry {
                out_name,
                compression_method,
                expected_crc,
                compressed_size,
                uncompressed_size,
                local_header_offset,
            });
        }

        cursor = next_cursor;
    }

    if matched.is_empty() {
        return Err(CoreError::Media(
            "ZIP archive did not contain any expected tool executables".to_string(),
        ));
    }

    let eff_dest = to_windows_extended_path(dest_dir);
    std::fs::create_dir_all(&eff_dest)?;

    let mut extracted_paths = Vec::with_capacity(matched.len());
    let mut total_written = 0u64;
    let mut copy_buf = vec![0u8; 64 * 1024];

    for entry in matched {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(CoreError::Cancelled);
        }
        if entry.uncompressed_size > max_total_bytes
            || total_written.saturating_add(entry.uncompressed_size) > max_total_bytes
        {
            return Err(CoreError::Media(format!(
                "ZIP extraction aborted: uncompressed size exceeds {} byte safety cap",
                max_total_bytes
            )));
        }

        if entry
            .local_header_offset
            .checked_add(30)
            .is_none_or(|end| end > file_len)
        {
            return Err(CoreError::Media(
                "ZIP local file header offset out of bounds".to_string(),
            ));
        }
        file.seek(SeekFrom::Start(entry.local_header_offset))?;
        let mut lfh = [0u8; 30];
        file.read_exact(&mut lfh)?;
        if read_u32_le(&lfh, 0) != Some(0x0403_4b50) {
            return Err(CoreError::Media(
                "invalid ZIP local file header signature".to_string(),
            ));
        }
        let lfh_name_len = u64::from(read_u16_le(&lfh, 26).unwrap_or(0));
        let lfh_extra_len = u64::from(read_u16_le(&lfh, 28).unwrap_or(0));
        let data_start = entry
            .local_header_offset
            .saturating_add(30)
            .saturating_add(lfh_name_len)
            .saturating_add(lfh_extra_len);
        if data_start.saturating_add(entry.compressed_size) > file_len {
            return Err(CoreError::Media(
                "ZIP entry compressed payload out of bounds".to_string(),
            ));
        }

        // Strict single-segment output filename directly inside `dest_dir`.
        let out_path = dest_dir.join(&entry.out_name);
        let eff_out = to_windows_extended_path(&out_path);
        let mut out_file = File::create(&eff_out)?;

        file.seek(SeekFrom::Start(data_start))?;
        let mut compressed_reader = (&mut file).take(entry.compressed_size);
        let mut crc = Crc32Hasher::new();
        let mut entry_written = 0u64;

        let remaining_cap = max_total_bytes.saturating_sub(total_written);
        let mut write_stream = |reader: &mut dyn Read| -> Result<(), CoreError> {
            loop {
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(CoreError::Cancelled);
                }
                let n = reader.read(&mut copy_buf)?;
                if n == 0 {
                    break;
                }
                entry_written = entry_written.saturating_add(n as u64);
                if entry_written > remaining_cap {
                    return Err(CoreError::Media(format!(
                        "ZIP extraction aborted: decompressed payload exceeded {} byte safety cap",
                        max_total_bytes
                    )));
                }
                crc.update(&copy_buf[..n]);
                out_file.write_all(&copy_buf[..n])?;
            }
            Ok(())
        };

        match entry.compression_method {
            0 => write_stream(&mut compressed_reader)?,
            8 => {
                let mut decoder = DeflateDecoder::new(compressed_reader);
                write_stream(&mut decoder)?;
            }
            other => {
                return Err(CoreError::Media(format!(
                    "unsupported ZIP compression method {other} for '{}'",
                    entry.out_name
                )));
            }
        }
        out_file.sync_data()?;
        drop(out_file);

        let actual_crc = crc.finalize();
        if actual_crc != entry.expected_crc {
            return Err(CoreError::ChecksumMismatch {
                expected: format!("{:08x}", entry.expected_crc),
                actual: format!("{actual_crc:08x}"),
            });
        }
        total_written = total_written.saturating_add(entry_written);
        extracted_paths.push(out_path);
    }

    // Confirm required binaries are present after extraction.
    match target {
        ZipExtractTarget::Ffmpeg => {
            let ffmpeg_exe = if cfg!(windows) {
                "ffmpeg.exe"
            } else {
                "ffmpeg"
            };
            let ffprobe_exe = if cfg!(windows) {
                "ffprobe.exe"
            } else {
                "ffprobe"
            };
            if !to_windows_extended_path(&dest_dir.join(ffmpeg_exe)).is_file()
                || !to_windows_extended_path(&dest_dir.join(ffprobe_exe)).is_file()
            {
                return Err(CoreError::Media(
                    "FFmpeg archive did not contain both bin/ffmpeg and bin/ffprobe".to_string(),
                ));
            }
        }
    }

    Ok(extracted_paths)
}

/// RAII guard that removes a staging directory on drop (success, error, cancel, or panic).
struct StagingDirGuard {
    path: PathBuf,
}

impl StagingDirGuard {
    fn create(managed_dir: &Path) -> Result<Self, CoreError> {
        let staging = managed_dir.join(format!(".staging-{}", Uuid::now_v7()));
        std::fs::create_dir_all(to_windows_extended_path(&staging))?;
        Ok(Self { path: staging })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        let eff = to_windows_extended_path(&self.path);
        for attempt in 0..5u32 {
            match std::fs::remove_dir_all(&eff) {
                Ok(()) => break,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(_) if attempt < 4 => {
                    std::thread::sleep(Duration::from_millis(25 * u64::from(attempt + 1)));
                }
                Err(_) => break,
            }
        }
    }
}

const MAX_TOOL_REDIRECT_HOPS: usize = 10;

fn is_loopback_tool_host(host: &str) -> bool {
    let clean = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    clean == "localhost"
        || clean == "127.0.0.1"
        || clean == "::1"
}

fn is_allowed_github_tool_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "github.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
            | "github-releases.githubusercontent.com"
            | "raw.githubusercontent.com"
    )
}

/// Validates that a tool checksum/asset URL (or redirect hop) preserves HTTPS and stays on the
/// pinned official GitHub release hosts (or the same loopback test host during local tests).
fn validate_tool_fetch_url(initial: &Url, target: &Url) -> Result<(), CoreError> {
    let init_host = initial.host_str().unwrap_or_default();
    let target_host = target.host_str().unwrap_or_default();
    if is_loopback_tool_host(init_host) {
        if !matches!(target.scheme(), "http" | "https")
            || !target_host.eq_ignore_ascii_case(init_host)
        {
            return Err(CoreError::Network(format!(
                "refused tool redirect from loopback '{init_host}' to '{}'",
                target.origin().ascii_serialization()
            )));
        }
        return Ok(());
    }

    if target.scheme() != "https" {
        return Err(CoreError::Network(format!(
            "refused non-HTTPS tool download URL (scheme '{}')",
            target.scheme()
        )));
    }
    if !is_allowed_github_tool_host(target_host) && !target_host.eq_ignore_ascii_case(init_host) {
        return Err(CoreError::Network(format!(
            "refused tool download redirect to untrusted host '{target_host}'"
        )));
    }
    Ok(())
}

/// Sends a GET request following at most `MAX_TOOL_REDIRECT_HOPS` redirects while enforcing
/// HTTPS-only and pinned upstream host validation on every hop.
async fn send_pinned_tool_get(
    proxy: Option<&ProxyConfig>,
    raw_url: &str,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, CoreError> {
    let initial = Url::parse(raw_url)
        .map_err(|e| CoreError::InvalidUrl(format!("invalid tool URL '{raw_url}': {e}")))?;
    validate_tool_fetch_url(&initial, &initial)?;

    let no_redirect = build_http_client_no_redirect_with_proxy(proxy)?;
    let mut current = initial.clone();

    for _ in 0..=MAX_TOOL_REDIRECT_HOPS {
        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(CoreError::Cancelled),
            r = no_redirect.get(current.as_str()).send() => {
                r.map_err(|e| CoreError::Network(format!("tool request failed for '{current}': {e}")))?
            }
        };

        if resp.status().is_redirection() {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| {
                    CoreError::Network(format!("tool redirect missing Location header for '{current}'"))
                })?;
            let next = current
                .join(loc.trim())
                .map_err(|e| CoreError::Network(format!("invalid tool redirect Location: {e}")))?;
            validate_tool_fetch_url(&initial, &next)?;
            current = next;
            continue;
        }

        return Ok(resp);
    }

    Err(CoreError::Network(format!(
        "tool download exceeded maximum redirect hops ({MAX_TOOL_REDIRECT_HOPS})"
    )))
}

/// Follows a `302` redirect on `releases/latest` (never calling `api.github.com`) to lock a
/// concrete release tag (`.../releases/tag/<TAG>`) and derive matched checksum + asset URLs.
async fn resolve_locked_release_urls(
    source: &ToolAssetSource,
    proxy: Option<&ProxyConfig>,
    cancel: &CancellationToken,
) -> Result<(Option<String>, String, String), CoreError> {
    let Some(ref latest_url) = source.latest_release_url else {
        return Ok((
            None,
            source.checksum_url.clone(),
            source.asset_url.clone(),
        ));
    };

    let base = Url::parse(latest_url)
        .map_err(|e| CoreError::InvalidUrl(format!("invalid latest_release_url: {e}")))?;
    validate_tool_fetch_url(&base, &base)?;

    let probe_client = build_http_client_no_redirect_with_proxy(proxy)?;
    let resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(CoreError::Cancelled),
        r = probe_client.head(latest_url).send() => r.map_err(|e| CoreError::Network(format!("failed resolving latest release redirect: {e}")))?,
    };

    let resp = if resp.status() == StatusCode::METHOD_NOT_ALLOWED {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(CoreError::Cancelled),
            r = probe_client.get(latest_url).send() => r.map_err(|e| CoreError::Network(format!("failed resolving latest release redirect: {e}")))?,
        }
    } else {
        resp
    };

    if resp.status().is_redirection()
        && let Some(loc_hdr) = resp.headers().get(reqwest::header::LOCATION)
        && let Ok(loc_str) = loc_hdr.to_str()
        && let Ok(target) = base.join(loc_str.trim())
    {
        if target.scheme() != base.scheme()
            || target.host_str() != base.host_str()
            || target.port_or_known_default() != base.port_or_known_default()
        {
            return Err(CoreError::Network(format!(
                "refused cross-origin or scheme-downgraded latest release redirect to '{}'",
                target.origin().ascii_serialization()
            )));
        }
        if let Some((prefix, raw_tag)) = target.path().rsplit_once("/releases/tag/") {
            let tag = raw_tag.trim_matches('/').to_string();
            if !tag.is_empty() && !tag.contains('/') {
                let origin = target.origin().ascii_serialization();
                let dl_base = format!("{origin}{prefix}/releases/download/{tag}");
                let checksum_url = format!("{dl_base}/{}", source.checksum_filename);
                let asset_url = format!("{dl_base}/{}", source.asset_filename);
                return Ok((Some(tag), checksum_url, asset_url));
            }
        }
    }

    Ok((
        None,
        source.checksum_url.clone(),
        source.asset_url.clone(),
    ))
}

async fn fetch_checksum_text(
    _client: &Client,
    proxy: Option<&ProxyConfig>,
    url: &str,
    cancel: &CancellationToken,
) -> Result<String, CoreError> {
    let resp = send_pinned_tool_get(proxy, url, cancel).await?;
    if !resp.status().is_success() {
        return Err(CoreError::HttpStatus {
            status: resp.status().as_u16(),
            message: format!("checksum fetch failed for '{url}'"),
        });
    }
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::new();
    while let Some(chunk_res) = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(CoreError::Cancelled),
        next = stream.next() => next,
    } {
        let chunk = chunk_res
            .map_err(|e| CoreError::Network(format!("checksum stream error: {e}")))?;
        if buf.len().saturating_add(chunk.len()) > MAX_CHECKSUM_BYTES {
            return Err(CoreError::Media(
                "checksum file exceeded 2 MiB safety limit".to_string(),
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Downloads `url` into `dest_path` while computing its SHA-256 digest in a single streaming pass.
async fn download_and_hash_asset(
    _client: &Client,
    proxy: Option<&ProxyConfig>,
    url: &str,
    dest_path: &Path,
    tool: MediaToolKind,
    events_tx: &broadcast::Sender<ServerEvent>,
    cancel: &CancellationToken,
) -> Result<(u64, Option<u64>, String), CoreError> {
    let resp = send_pinned_tool_get(proxy, url, cancel).await?;
    if !resp.status().is_success() {
        return Err(CoreError::HttpStatus {
            status: resp.status().as_u16(),
            message: format!("asset download failed for '{url}'"),
        });
    }
    let total_bytes = resp.content_length();
    if let Some(tot) = total_bytes
        && tot > MAX_ASSET_DOWNLOAD_BYTES
    {
        return Err(CoreError::Media(format!(
            "tool asset size ({tot} bytes) exceeds safety limit"
        )));
    }

    let eff_dest = to_windows_extended_path(dest_path);
    let mut out = tokio::fs::File::create(&eff_dest).await?;
    let mut hasher = Sha256::new();
    let mut downloaded = 0u64;
    let mut last_emit = Instant::now();

    let _ = events_tx.send(ServerEvent::ToolsInstallProgress {
        tool,
        stage: ToolInstallStage::Downloading,
        downloaded_bytes: 0,
        total_bytes,
        error: None,
    });

    let mut stream = resp.bytes_stream();
    while let Some(chunk_res) = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(CoreError::Cancelled),
        next = stream.next() => next,
    } {
        let chunk =
            chunk_res.map_err(|e| CoreError::Network(format!("download stream error: {e}")))?;
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded > MAX_ASSET_DOWNLOAD_BYTES {
            return Err(CoreError::Media(
                "tool download exceeded maximum allowed size".to_string(),
            ));
        }
        hasher.update(&chunk);
        tokio::io::AsyncWriteExt::write_all(&mut out, &chunk).await?;

        if last_emit.elapsed() >= Duration::from_millis(80) {
            last_emit = Instant::now();
            let _ = events_tx.send(ServerEvent::ToolsInstallProgress {
                tool,
                stage: ToolInstallStage::Downloading,
                downloaded_bytes: downloaded,
                total_bytes,
                error: None,
            });
        }
    }
    tokio::io::AsyncWriteExt::flush(&mut out).await?;
    out.sync_data().await?;
    drop(out);

    let _ = events_tx.send(ServerEvent::ToolsInstallProgress {
        tool,
        stage: ToolInstallStage::Downloading,
        downloaded_bytes: downloaded,
        total_bytes: total_bytes.or(Some(downloaded)),
        error: None,
    });

    let actual_hex = hex::encode(hasher.finalize());
    Ok((downloaded, total_bytes.or(Some(downloaded)), actual_hex))
}

/// Atomically swaps a single staged binary into `target_path` (using `MoveFileExW` on Windows
/// with `MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH`, or rename+rollback on Unix).
fn atomic_swap_file(staged_file: &Path, target_path: &Path) -> Result<(), CoreError> {
    let parent = target_path.parent().ok_or_else(|| {
        CoreError::Internal("invalid target binary path without parent directory".to_string())
    })?;
    std::fs::create_dir_all(to_windows_extended_path(parent))?;

    let eff_staged = to_windows_extended_path(staged_file);
    let eff_target = to_windows_extended_path(target_path);

    #[cfg(windows)]
    {
        move_file_ex_replace(&eff_staged, &eff_target).map_err(|e| {
            CoreError::Media(format!(
                "cannot replace '{}' (file may be in use by an active download): {e}",
                target_path.display()
            ))
        })?;
        Ok(())
    }

    #[cfg(not(windows))]
    {
        let backup = parent.join(format!(
            ".{}.bak-{}",
            target_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("tool"),
            Uuid::now_v7()
        ));
        let eff_backup = to_windows_extended_path(&backup);

        let had_old = eff_target.exists();
        if had_old {
            std::fs::rename(&eff_target, &eff_backup).map_err(|e| {
                CoreError::Media(format!(
                    "cannot replace '{}' (file may be in use by an active download): {e}",
                    target_path.display()
                ))
            })?;
        }

        if let Err(err) = std::fs::rename(&eff_staged, &eff_target) {
            if had_old {
                let _ = std::fs::rename(&eff_backup, &eff_target);
            }
            return Err(CoreError::Media(format!(
                "failed to install '{}': {err}",
                target_path.display()
            )));
        }

        if had_old {
            let _ = std::fs::remove_file(&eff_backup);
        }
        Ok(())
    }
}

/// Atomically swaps a staged directory (`<staging>/ffmpeg`) into `target_dir` (`<managed>/ffmpeg`)
/// with automatic rollback if a file is temporarily locked.
fn atomic_swap_dir(staged_dir: &Path, target_dir: &Path) -> Result<(), CoreError> {
    let parent = target_dir.parent().ok_or_else(|| {
        CoreError::Internal("invalid target directory path without parent".to_string())
    })?;
    std::fs::create_dir_all(to_windows_extended_path(parent))?;

    let eff_staged = to_windows_extended_path(staged_dir);
    let eff_target = to_windows_extended_path(target_dir);
    let backup = parent.join(format!(".ffmpeg.bak-{}", Uuid::now_v7()));
    let eff_backup = to_windows_extended_path(&backup);

    let had_old = eff_target.exists();
    if had_old {
        std::fs::rename(&eff_target, &eff_backup).map_err(|e| {
            CoreError::Media(format!(
                "cannot replace managed ffmpeg directory (a file may be locked by an active mux): {e}"
            ))
        })?;
    }

    if let Err(err) = std::fs::rename(&eff_staged, &eff_target) {
        if had_old {
            let _ = std::fs::rename(&eff_backup, &eff_target);
        }
        return Err(CoreError::Media(format!(
            "failed to install managed ffmpeg directory: {err}"
        )));
    }

    if had_old {
        let _ = std::fs::remove_dir_all(&eff_backup);
    }
    Ok(())
}

/// Cached upstream latest metadata used to determine whether installed tools are up to date.
#[derive(Debug, Clone)]
struct UpstreamLatest {
    /// Latest release tag (e.g. `"2026.11.23"` for yt-dlp, `"v2.9.8"` for deno).
    tag: Option<String>,
    /// Latest asset SHA-256 (used for rolling-tag tools like `FFmpeg-Builds/latest`).
    sha256: Option<String>,
}

const UPSTREAM_CACHE_TTL: Duration = Duration::from_secs(300);

fn normalize_version_token(raw: &str) -> String {
    raw.trim()
        .trim_start_matches(['v', 'V'])
        .trim()
        .to_ascii_lowercase()
}

/// Serialized manager for installing, updating, verifying, and querying managed media tools.
pub struct ToolsManager {
    managed_dir: PathBuf,
    resource_dir: Option<PathBuf>,
    endpoints: ToolEndpoints,
    install_lock: Arc<tokio::sync::Mutex<()>>,
    installing: Arc<AtomicBool>,
    active_cancel: Arc<Mutex<Option<CancellationToken>>>,
    upstream_cache: Arc<Mutex<HashMap<MediaToolKind, (Instant, UpstreamLatest)>>>,
}

impl ToolsManager {
    pub fn new(managed_dir: PathBuf, endpoints: ToolEndpoints) -> Self {
        Self {
            managed_dir,
            resource_dir: None,
            endpoints,
            install_lock: Arc::new(tokio::sync::Mutex::new(())),
            installing: Arc::new(AtomicBool::new(false)),
            active_cancel: Arc::new(Mutex::new(None)),
            upstream_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_resource_dir(mut self, resource_dir: Option<PathBuf>) -> Self {
        self.resource_dir = resource_dir;
        self
    }

    pub fn resource_dir(&self) -> Option<&Path> {
        self.resource_dir.as_deref()
    }

    pub fn managed_dir(&self) -> &Path {
        &self.managed_dir
    }

    pub fn is_installing(&self) -> bool {
        self.installing.load(Ordering::Relaxed)
    }

    /// Cancels any currently running tool install. Returns `true` if an install was active.
    pub fn cancel_install(&self) -> bool {
        if let Ok(guard) = self.active_cancel.lock()
            && let Some(tok) = guard.as_ref()
        {
            tok.cancel();
            return true;
        }
        false
    }

    fn cached_upstream(&self, tool: MediaToolKind) -> Option<UpstreamLatest> {
        self.upstream_cache
            .lock()
            .ok()
            .and_then(|map| {
                map.get(&tool)
                    .filter(|(ts, _)| ts.elapsed() < UPSTREAM_CACHE_TTL)
                    .map(|(_, info)| info.clone())
            })
    }

    fn store_upstream(&self, tool: MediaToolKind, latest: UpstreamLatest) {
        if let Ok(mut map) = self.upstream_cache.lock() {
            map.insert(tool, (Instant::now(), latest));
        }
    }

    /// Lightweight upstream check (no `api.github.com` calls):
    /// - `yt-dlp` / `deno`: single `HEAD` `302` redirect check on `releases/latest`
    /// - `ffmpeg`: fetches `checksums.sha256` (~2 KiB) to compare rolling `latest` SHA-256
    async fn probe_upstream_latest(
        &self,
        tool: MediaToolKind,
        client: &Client,
        proxy: Option<&ProxyConfig>,
    ) -> Option<UpstreamLatest> {
        if let Some(cached) = self.cached_upstream(tool) {
            return Some(cached);
        }
        let source = self.endpoints.source_for(tool);
        let cancel = CancellationToken::new();
        let probe = async {
            if source.latest_release_url.is_some() {
                let (tag, locked_checksum_url, _) =
                    resolve_locked_release_urls(source, proxy, &cancel)
                        .await
                        .ok()?;
                let tag = tag?;
                let sha256 = if matches!(tool, MediaToolKind::Ffmpeg | MediaToolKind::Quickjs) {
                    fetch_checksum_text(client, proxy, &locked_checksum_url, &cancel)
                        .await
                        .ok()
                        .and_then(|text| {
                            parse_sha256_checksum(&text, Some(&source.asset_filename)).ok()
                        })
                } else {
                    None
                };
                Some(UpstreamLatest {
                    tag: Some(tag),
                    sha256,
                })
            } else {
                let text = fetch_checksum_text(client, proxy, &source.checksum_url, &cancel)
                    .await
                    .ok()?;
                let sha = parse_sha256_checksum(&text, Some(&source.asset_filename)).ok()?;
                Some(UpstreamLatest {
                    tag: None,
                    sha256: Some(sha),
                })
            }
        };
        let result = tokio::time::timeout(Duration::from_secs(8), probe)
            .await
            .ok()
            .flatten()?;
        self.store_upstream(tool, result.clone());
        Some(result)
    }

    /// Inspects current tool availability, resolution source (`custom | managed | path | missing`),
    /// resolved path, live version, managed manifest metadata, and optional upstream up-to-date
    /// status for all three tools (`ytdlp`, `ffmpeg`, `quickjs`).
    #[allow(clippy::too_many_arguments)]
    pub async fn status(
        &self,
        ytdlp_cfg: Option<&str>,
        ffmpeg_cfg: Option<&str>,
        quickjs_cfg: Option<&str>,
        check_updates: bool,
        base_client: &Client,
        proxy: Option<&ProxyConfig>,
    ) -> MediaToolsStatus {
        if managed_quickjs_path(&self.managed_dir).is_file() {
            cleanup_stale_managed_deno(&self.managed_dir);
        }
        let manifest = load_managed_manifest(&self.managed_dir);

        let ytdlp_resolved = resolve_ytdlp_binary_in(ytdlp_cfg, Some(&self.managed_dir));
        let ffmpeg_resolved = resolve_ffmpeg_binary_with_resources(
            ffmpeg_cfg,
            Some(&self.managed_dir),
            self.resource_dir.as_deref(),
        );
        let quickjs_resolved = resolve_quickjs_binary_with_resources(
            quickjs_cfg,
            Some(&self.managed_dir),
            self.resource_dir.as_deref(),
        );

        let http_client = if check_updates {
            proxy
                .and_then(|p| build_http_client_with_proxy(Some(p)).ok())
                .unwrap_or_else(|| base_client.clone())
        } else {
            base_client.clone()
        };

        let (ytdlp_ver, ffmpeg_ver, quickjs_ver, ytdlp_up, ffmpeg_up, quickjs_up) = tokio::join!(
            async {
                match ytdlp_resolved.as_ref() {
                    Some((p, _)) => verify_ytdlp_binary(p).await.ok(),
                    None => None,
                }
            },
            async {
                match ffmpeg_resolved.as_ref() {
                    Some((p, _)) => verify_ffmpeg_version(p).await.ok(),
                    None => None,
                }
            },
            async {
                match quickjs_resolved.as_ref() {
                    Some((p, _)) => verify_quickjs_binary(p).await.ok(),
                    None => None,
                }
            },
            async {
                if check_updates {
                    self.probe_upstream_latest(MediaToolKind::Ytdlp, &http_client, proxy)
                        .await
                } else {
                    self.cached_upstream(MediaToolKind::Ytdlp)
                }
            },
            async {
                if check_updates {
                    self.probe_upstream_latest(MediaToolKind::Ffmpeg, &http_client, proxy)
                        .await
                } else {
                    self.cached_upstream(MediaToolKind::Ffmpeg)
                }
            },
            async {
                if check_updates {
                    self.probe_upstream_latest(MediaToolKind::Quickjs, &http_client, proxy)
                        .await
                } else {
                    self.cached_upstream(MediaToolKind::Quickjs)
                }
            },
        );

        let build_entry = |tool: MediaToolKind,
                           resolved: Option<(PathBuf, MediaToolSource)>,
                           live_version: Option<String>,
                           upstream: Option<UpstreamLatest>| {
            let rec = manifest.tools.get(tool_manifest_key(tool));
            let latest_version = upstream
                .as_ref()
                .and_then(|u| u.tag.as_deref())
                .map(|t| t.trim_start_matches(['v', 'V']).to_string());

            match resolved {
                Some((path, source)) => {
                    let eff_version = live_version.or_else(|| {
                        if source == MediaToolSource::Managed {
                            rec.map(|r| r.version.clone())
                        } else {
                            None
                        }
                    });
                    let up_to_date = compute_tool_up_to_date(
                        tool,
                        source,
                        eff_version.as_deref(),
                        rec,
                        upstream.as_ref(),
                    );

                    MediaToolStatusEntry {
                        tool,
                        installed: true,
                        source,
                        path: Some(path.to_string_lossy().into_owned()),
                        version: eff_version,
                        managed_version: rec.map(|r| r.version.clone()),
                        latest_version,
                        up_to_date,
                        installed_at_ms: rec.map(|r| r.installed_at_ms),
                    }
                }
                None => MediaToolStatusEntry {
                    tool,
                    installed: false,
                    source: MediaToolSource::Missing,
                    path: None,
                    version: None,
                    managed_version: None,
                    latest_version,
                    up_to_date: Some(false),
                    installed_at_ms: None,
                },
            }
        };

        MediaToolsStatus {
            managed_dir: self.managed_dir.to_string_lossy().into_owned(),
            installing: self.is_installing(),
            ytdlp: build_entry(MediaToolKind::Ytdlp, ytdlp_resolved, ytdlp_ver, ytdlp_up),
            ffmpeg: build_entry(MediaToolKind::Ffmpeg, ffmpeg_resolved, ffmpeg_ver, ffmpeg_up),
            quickjs: build_entry(
                MediaToolKind::Quickjs,
                quickjs_resolved,
                quickjs_ver,
                quickjs_up,
            ),
        }
    }

    /// Installs or updates the requested `tools` sequentially under an async mutex so concurrent
    /// calls or double-clicks never race. Streams live `ServerEvent::ToolsInstallProgress` events.
    #[allow(clippy::too_many_arguments)]
    pub async fn install_tools<F>(
        &self,
        tools: &[MediaToolKind],
        base_client: &Client,
        proxy: Option<&ProxyConfig>,
        events_tx: &broadcast::Sender<ServerEvent>,
        shutdown: &CancellationToken,
        has_active_media_task: F,
    ) -> Result<Vec<(MediaToolKind, ManagedToolRecord)>, CoreError>
    where
        F: Fn() -> bool,
    {
        if tools.is_empty() {
            return Ok(Vec::new());
        }

        // Deduplicate while preserving order
        let mut unique_tools = Vec::with_capacity(tools.len());
        for &t in tools {
            if !unique_tools.contains(&t) {
                unique_tools.push(t);
            }
        }

        // Fail fast if another install is already running rather than queuing behind it
        // (and potentially running after the user cancelled the first install).
        let _guard = self.install_lock.try_lock().map_err(|_| {
            CoreError::Media("A media tools installation is already in progress.".to_string())
        })?;
        if shutdown.is_cancelled() {
            return Err(CoreError::Cancelled);
        }

        let install_cancel = shutdown.child_token();
        if let Ok(mut slot) = self.active_cancel.lock() {
            *slot = Some(install_cancel.clone());
        }
        self.installing.store(true, Ordering::Relaxed);

        struct InstallStateReset {
            installing: Arc<AtomicBool>,
            active_cancel: Arc<Mutex<Option<CancellationToken>>>,
        }
        impl Drop for InstallStateReset {
            fn drop(&mut self) {
                self.installing.store(false, Ordering::Relaxed);
                if let Ok(mut slot) = self.active_cancel.lock() {
                    *slot = None;
                }
            }
        }
        let _reset = InstallStateReset {
            installing: self.installing.clone(),
            active_cancel: self.active_cancel.clone(),
        };

        let client = match proxy {
            Some(p) => build_http_client_with_proxy(Some(p))?,
            None => base_client.clone(),
        };

        let mut installed_records = Vec::with_capacity(unique_tools.len());
        for tool in unique_tools {
            match self
                .install_single_tool(
                    tool,
                    &client,
                    proxy,
                    events_tx,
                    &install_cancel,
                    &has_active_media_task,
                )
                .await
            {
                Ok(rec) => installed_records.push((tool, rec)),
                Err(err) => {
                    let _ = events_tx.send(ServerEvent::ToolsInstallProgress {
                        tool,
                        stage: ToolInstallStage::Error,
                        downloaded_bytes: 0,
                        total_bytes: None,
                        error: Some(err.to_string()),
                    });
                    return Err(err);
                }
            }
        }

        Ok(installed_records)
    }

    async fn install_single_tool<F>(
        &self,
        tool: MediaToolKind,
        client: &Client,
        proxy: Option<&ProxyConfig>,
        events_tx: &broadcast::Sender<ServerEvent>,
        cancel: &CancellationToken,
        has_active_media_task: &F,
    ) -> Result<ManagedToolRecord, CoreError>
    where
        F: Fn() -> bool,
    {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        if has_active_media_task() {
            return Err(CoreError::Media(
                "Cannot install or update media tools while an active media download or mux is running. Pause or wait for active media downloads to finish first.".to_string(),
            ));
        }

        let _ = events_tx.send(ServerEvent::ToolsInstallProgress {
            tool,
            stage: ToolInstallStage::Resolving,
            downloaded_bytes: 0,
            total_bytes: None,
            error: None,
        });

        let source = self.endpoints.source_for(tool);
        let (release_tag, checksum_url, asset_url) =
            resolve_locked_release_urls(source, proxy, cancel).await?;

        let checksum_text = fetch_checksum_text(client, proxy, &checksum_url, cancel).await?;
        let expected_sha256 =
            parse_sha256_checksum(&checksum_text, Some(&source.asset_filename))?;

        let staging = StagingDirGuard::create(&self.managed_dir)?;
        let staged_asset_path = staging.path().join(&source.asset_filename);

        let (dl_bytes, total_bytes, actual_sha256) = download_and_hash_asset(
            client,
            proxy,
            &asset_url,
            &staged_asset_path,
            tool,
            events_tx,
            cancel,
        )
        .await?;

        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }

        let _ = events_tx.send(ServerEvent::ToolsInstallProgress {
            tool,
            stage: ToolInstallStage::Verifying,
            downloaded_bytes: dl_bytes,
            total_bytes,
            error: None,
        });

        if !actual_sha256.eq_ignore_ascii_case(&expected_sha256) {
            return Err(CoreError::ChecksumMismatch {
                expected: expected_sha256,
                actual: actual_sha256,
            });
        }

        let max_extract = self.endpoints.max_extract_bytes;
        let version = match tool {
            MediaToolKind::Ytdlp => {
                // Smoke-test staged binary before moving into place (cancellable via Job Object drop).
                let ver = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(CoreError::Cancelled),
                    res = verify_ytdlp_binary(&staged_asset_path) => res?,
                };
                if cancel.is_cancelled() {
                    return Err(CoreError::Cancelled);
                }
                if has_active_media_task() {
                    return Err(CoreError::Media(
                        "Cannot swap yt-dlp while an active media download is running.".to_string(),
                    ));
                }
                let target = managed_ytdlp_path(&self.managed_dir);
                let src = staged_asset_path.clone();
                tokio::task::spawn_blocking(move || atomic_swap_file(&src, &target))
                    .await
                    .map_err(|e| CoreError::Internal(e.to_string()))??;
                ver
            }
            MediaToolKind::Quickjs => {
                // Smoke-test staged qjs.exe before moving into place (cancellable via Job Object drop).
                let ver = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(CoreError::Cancelled),
                    res = verify_quickjs_binary(&staged_asset_path) => res?,
                };
                if cancel.is_cancelled() {
                    return Err(CoreError::Cancelled);
                }
                if has_active_media_task() {
                    return Err(CoreError::Media(
                        "Cannot swap quickjs while an active media download is running."
                            .to_string(),
                    ));
                }
                let target = managed_quickjs_path(&self.managed_dir);
                let src = staged_asset_path.clone();
                let managed_dir_for_cleanup = self.managed_dir.clone();
                tokio::task::spawn_blocking(move || {
                    atomic_swap_file(&src, &target)?;
                    cleanup_stale_managed_deno(&managed_dir_for_cleanup);
                    Ok::<(), CoreError>(())
                })
                .await
                .map_err(|e| CoreError::Internal(e.to_string()))??;
                ver
            }
            MediaToolKind::Ffmpeg => {
                let _ = events_tx.send(ServerEvent::ToolsInstallProgress {
                    tool,
                    stage: ToolInstallStage::Extracting,
                    downloaded_bytes: dl_bytes,
                    total_bytes,
                    error: None,
                });
                let extract_dir = staging.path().join("ffmpeg");
                let zip_clone = staged_asset_path.clone();
                let dir_clone = extract_dir.clone();
                let cancel_extract = cancel.clone();
                tokio::task::spawn_blocking(move || {
                    extract_zip_filtered_cancellable(
                        &zip_clone,
                        &dir_clone,
                        ZipExtractTarget::Ffmpeg,
                        max_extract,
                        Some(&cancel_extract),
                    )
                })
                .await
                .map_err(|e| CoreError::Internal(e.to_string()))??;

                let ffmpeg_exe = if cfg!(windows) {
                    "ffmpeg.exe"
                } else {
                    "ffmpeg"
                };
                let ffprobe_exe = if cfg!(windows) {
                    "ffprobe.exe"
                } else {
                    "ffprobe"
                };
                let staged_ffmpeg = extract_dir.join(ffmpeg_exe);
                let staged_ffprobe = extract_dir.join(ffprobe_exe);
                let ver = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(CoreError::Cancelled),
                    res = verify_ffmpeg_version(&staged_ffmpeg) => res?,
                };
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(CoreError::Cancelled),
                    res = verify_ffprobe_binary(&staged_ffprobe) => res?,
                };
                if cancel.is_cancelled() {
                    return Err(CoreError::Cancelled);
                }
                if has_active_media_task() {
                    return Err(CoreError::Media(
                        "Cannot swap ffmpeg while an active media download or mux is running."
                            .to_string(),
                    ));
                }
                let target_dir = managed_ffmpeg_dir(&self.managed_dir);
                tokio::task::spawn_blocking(move || atomic_swap_dir(&extract_dir, &target_dir))
                    .await
                    .map_err(|e| CoreError::Internal(e.to_string()))??;
                ver
            }
        };

        let record = ManagedToolRecord {
            version,
            release_tag: release_tag.clone(),
            sha256: expected_sha256.clone(),
            installed_at_ms: Utc::now().timestamp_millis(),
        };

        // Seed upstream cache with the exact tag/hash we just installed so immediate `tools.status`
        // reflects `up_to_date = true` without an extra network round-trip.
        self.store_upstream(
            tool,
            UpstreamLatest {
                tag: release_tag,
                sha256: Some(expected_sha256),
            },
        );

        let managed_dir_clone = self.managed_dir.clone();
        let rec_clone = record.clone();
        tokio::task::spawn_blocking(move || {
            let mut manifest = load_managed_manifest(&managed_dir_clone);
            manifest.tools.remove("deno");
            manifest
                .tools
                .insert(tool_manifest_key(tool).to_string(), rec_clone);
            save_managed_manifest(&managed_dir_clone, &manifest)
        })
        .await
        .map_err(|e| CoreError::Internal(e.to_string()))??;

        let _ = events_tx.send(ServerEvent::ToolsInstallProgress {
            tool,
            stage: ToolInstallStage::Completed,
            downloaded_bytes: dl_bytes,
            total_bytes: total_bytes.or(Some(dl_bytes)),
            error: None,
        });

        Ok(record)
    }
}

/// Evaluates whether an installed tool matches upstream without confusing binary `--version`
/// strings (`FFmpeg 9.1`, `QuickJS 0.18.0`) against Zing repository release tags (`v1.2.0`).
fn compute_tool_up_to_date(
    tool: MediaToolKind,
    source: MediaToolSource,
    eff_version: Option<&str>,
    rec: Option<&ManagedToolRecord>,
    upstream: Option<&UpstreamLatest>,
) -> Option<bool> {
    let u = upstream?;
    match source {
        MediaToolSource::Managed => {
            if let (Some(up_sha), Some(r)) = (u.sha256.as_deref(), rec)
                && !up_sha.is_empty()
            {
                return Some(r.sha256.eq_ignore_ascii_case(up_sha));
            }
            if let (Some(up_tag), Some(rec_tag)) =
                (u.tag.as_deref(), rec.and_then(|r| r.release_tag.as_deref()))
            {
                let latest_norm = normalize_version_token(up_tag);
                let local_norm = normalize_version_token(rec_tag);
                if !latest_norm.is_empty() && !local_norm.is_empty() {
                    return Some(local_norm == latest_norm);
                }
            }
            if tool == MediaToolKind::Ytdlp
                && let (Some(up_tag), Some(loc_ver)) = (u.tag.as_deref(), eff_version)
            {
                let latest_norm = normalize_version_token(up_tag);
                let local_norm = normalize_version_token(loc_ver);
                if !latest_norm.is_empty() && !local_norm.is_empty() {
                    return Some(local_norm == latest_norm);
                }
            }
            None
        }
        MediaToolSource::Bundled if tool != MediaToolKind::Ytdlp => {
            let up_tag = u.tag.as_deref()?;
            let up_ver = parse_quickjs_semver(up_tag)?;
            let app_ver = parse_quickjs_semver(env!("CARGO_PKG_VERSION"))?;
            Some(up_ver <= app_ver)
        }
        _ if tool == MediaToolKind::Ytdlp => {
            let up_tag = u.tag.as_deref()?;
            let loc_ver = eff_version?;
            let latest_norm = normalize_version_token(up_tag);
            let local_norm = normalize_version_token(loc_ver);
            Some(!latest_norm.is_empty() && local_norm == latest_norm)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_media_tools_sha256sums_with_exact_filename_match() {
        let qjs_hash = "cba84b26e0df5ae7f74fc66b86a95b866872a86292ebd84fa1e959927edd93bf";
        let ffmpeg_hash = "1111111111111111111111111111111111111111111111111111111111111111";
        let decoys = "0000000000000000000000000000000000000000000000000000000000000000";

        let sums_doc = format!(
            "{decoys}  not-qjs.exe\n\
             {decoys}  qjs.exe.sig\n\
             {qjs_hash}  qjs.exe\n\
             {decoys}  zing-ffmpeg-win64-lgpl.zip.sha256\n\
             {ffmpeg_hash}  zing-ffmpeg-win64-lgpl.zip\n"
        );
        assert_eq!(
            parse_sha256_checksum(&sums_doc, Some("qjs.exe")).expect("exact qjs.exe match"),
            qjs_hash
        );
        assert_eq!(
            parse_sha256_checksum(&sums_doc, Some("zing-ffmpeg-win64-lgpl.zip"))
                .expect("exact zing-ffmpeg-win64-lgpl.zip match"),
            ffmpeg_hash
        );
        assert!(parse_sha256_checksum(&sums_doc, Some("missing.exe")).is_err());

        let gnu_doc = format!(
            "{decoys}  other.exe\n\
             {qjs_hash}  yt-dlp.exe\n"
        );
        assert_eq!(
            parse_sha256_checksum(&gnu_doc, Some("yt-dlp.exe")).expect("parse gnu checksum"),
            qjs_hash
        );

        // Must never treat "Algorithm" or "SHA256" as a valid hash
        let broken_ps = "Algorithm : SHA256\nHash      : Algorithm\nPath      : qjs.exe\n";
        assert!(parse_sha256_checksum(broken_ps, Some("qjs.exe")).is_err());
        assert!(!is_valid_sha256_hex("Algorithm"));
        assert!(!is_valid_sha256_hex("SHA256"));
    }

    #[test]
    fn validates_quickjs_executable_and_rejects_shell_wrappers() {
        #[cfg(windows)]
        {
            assert!(validate_quickjs_executable(Path::new(r"C:\tools\qjs.exe")).is_ok());
            assert!(validate_quickjs_executable(Path::new(r"C:\tools\quickjs.exe")).is_ok());
            assert!(validate_quickjs_executable(Path::new(r"C:\tools\qjs-ng.exe")).is_ok());
            assert!(validate_quickjs_executable(Path::new(r"C:\tools\qjs.bat")).is_err());
            assert!(validate_quickjs_executable(Path::new(r"C:\tools\qjs.cmd")).is_err());
            assert!(validate_quickjs_executable(Path::new(r"C:\tools\qjs.ps1")).is_err());
            assert!(validate_quickjs_executable(Path::new(r"C:\Windows\System32\cmd.exe")).is_err());
            assert!(
                validate_quickjs_executable(Path::new(r"C:\Windows\System32\powershell.exe"))
                    .is_err()
            );
            assert!(validate_quickjs_executable(Path::new(r"C:\tools\deno.exe")).is_err());
            assert!(validate_quickjs_executable(Path::new(r"C:\tools\node.exe")).is_err());
            assert!(validate_quickjs_executable(Path::new("qjs.exe")).is_err());
        }
        let missing_managed = std::env::temp_dir().join("zing_missing_qjs_managed_aud040");
        assert!(
            resolve_quickjs_binary_in_dirs(
                None,
                Some(&missing_managed),
                None,
                None,
                Some(std::ffi::OsStr::new(".;"))
            )
            .is_none()
        );
    }

    #[test]
    fn parses_quickjs_version_and_checks_minimum_semver() {
        assert_eq!(parse_quickjs_version_output("0.18.0\n").as_deref(), Some("0.18.0"));
        assert_eq!(
            parse_quickjs_version_output("quickjs-ng version 0.18.0\n").as_deref(),
            Some("0.18.0")
        );
        assert_eq!(
            parse_quickjs_version_output("v0.12.0\n").as_deref(),
            Some("0.12.0")
        );
        assert_eq!(parse_quickjs_version_output("   \n"), None);
        assert_eq!(parse_quickjs_version_output("😀😀😀😀"), None);
        assert_eq!(parse_quickjs_version_output("ééééééé"), None);
        assert_eq!(parse_quickjs_version_output("quickjs-ng éééé"), None);
        assert_eq!(parse_quickjs_semver("0.11.9"), Some((0, 11, 9)));
        assert_eq!(parse_quickjs_semver("0.18.0"), Some((0, 18, 0)));
        assert!(parse_quickjs_semver("0.11.9").is_some_and(|(maj, min, _)| (maj, min) < (0, 12)));
        assert!(!parse_quickjs_semver("0.12.0").is_some_and(|(maj, min, _)| (maj, min) < (0, 12)));
    }

    #[test]
    fn legacy_manifest_with_deno_entry_deserializes_cleanly() {
        let legacy = r#"{
            "tools": {
                "deno": {
                    "version": "2.9.8",
                    "release_tag": "v2.9.8",
                    "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "installed_at_ms": 1700000000000
                },
                "ytdlp": {
                    "version": "2026.11.23",
                    "release_tag": "2026.11.23",
                    "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                    "installed_at_ms": 1700000000000
                }
            }
        }"#;
        let parsed: ManagedToolsManifest =
            serde_json::from_str(legacy).expect("legacy manifest.json must deserialize");
        assert!(parsed.tools.contains_key("ytdlp"));
        assert!(!parsed.tools.contains_key("quickjs"));
    }

    #[test]
    fn computes_managed_and_bundled_up_to_date_across_zing_release_tags_and_sha256() {
        let managed_rec = ManagedToolRecord {
            version: "9.1".to_string(),
            release_tag: Some("v1.1.0".to_string()),
            sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            installed_at_ms: 1700000000000,
        };
        let upstream_same_tag_no_sha = UpstreamLatest {
            tag: Some("v1.1.0".to_string()),
            sha256: None,
        };
        // FFmpeg live version "9.1" must NOT falsely mismatch Zing release tag "v1.1.0"
        assert_eq!(
            compute_tool_up_to_date(
                MediaToolKind::Ffmpeg,
                MediaToolSource::Managed,
                Some("9.1"),
                Some(&managed_rec),
                Some(&upstream_same_tag_no_sha),
            ),
            Some(true)
        );

        // Legacy manifest entry with `release_tag: None` still reports up_to_date via SHA-256
        let legacy_rec = ManagedToolRecord {
            version: "0.18.0".to_string(),
            release_tag: None,
            sha256: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
            installed_at_ms: 1700000000000,
        };
        let upstream_same_sha = UpstreamLatest {
            tag: Some("v1.1.0".to_string()),
            sha256: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string()),
        };
        assert_eq!(
            compute_tool_up_to_date(
                MediaToolKind::Quickjs,
                MediaToolSource::Managed,
                Some("0.18.0"),
                Some(&legacy_rec),
                Some(&upstream_same_sha),
            ),
            Some(true)
        );

        // Newer upstream hash marks Managed tool as needing Update (`Some(false)`)
        let upstream_newer = UpstreamLatest {
            tag: Some("v99.0.0".to_string()),
            sha256: Some("cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc".to_string()),
        };
        assert_eq!(
            compute_tool_up_to_date(
                MediaToolKind::Ffmpeg,
                MediaToolSource::Managed,
                Some("9.1"),
                Some(&managed_rec),
                Some(&upstream_newer),
            ),
            Some(false)
        );

        // System PATH yt-dlp matches against its own upstream release tag
        let ytdlp_upstream = UpstreamLatest {
            tag: Some("2026.11.23".to_string()),
            sha256: None,
        };
        assert_eq!(
            compute_tool_up_to_date(
                MediaToolKind::Ytdlp,
                MediaToolSource::Path,
                Some("2026.11.23"),
                None,
                Some(&ytdlp_upstream),
            ),
            Some(true)
        );

        // Bundled FFmpeg / QuickJS in v1.2.0 reports up-to-date when upstream tag <= 1.2.0
        assert_eq!(
            compute_tool_up_to_date(
                MediaToolKind::Ffmpeg,
                MediaToolSource::Bundled,
                Some("9.1"),
                None,
                Some(&upstream_same_tag_no_sha),
            ),
            Some(true)
        );
    }

    #[test]
    fn rejects_zip_slip_paths() {
        assert!(validate_zip_entry_path("../evil.exe").is_err());
        assert!(validate_zip_entry_path("ffmpeg/bin/../../evil.dll").is_err());
        assert!(validate_zip_entry_path("/etc/passwd").is_err());
        assert!(validate_zip_entry_path(r"C:\Windows\evil.exe").is_err());
        assert!(validate_zip_entry_path("ffmpeg-master/bin/ffmpeg.exe").is_ok());
        assert_eq!(
            match_zip_extract_filename("COPYING.LGPLv2.1", ZipExtractTarget::Ffmpeg).as_deref(),
            Some("COPYING.LGPLv2.1")
        );
        assert_eq!(
            match_zip_extract_filename("bin/avutil-60.dll", ZipExtractTarget::Ffmpeg).as_deref(),
            Some("avutil-60.dll")
        );
        assert_eq!(
            match_zip_extract_filename("doc/README.txt", ZipExtractTarget::Ffmpeg),
            None
        );
    }

    #[tokio::test]
    async fn concurrent_install_tools_fails_fast_with_try_lock() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let mgr = ToolsManager::new(dir.path().to_path_buf(), ToolEndpoints::default());
        let _held = mgr.install_lock.lock().await;
        let client = Client::new();
        let (tx, _rx) = broadcast::channel(8);
        let cancel = CancellationToken::new();
        let err = mgr
            .install_tools(&[MediaToolKind::Ytdlp], &client, None, &tx, &cancel, || false)
            .await
            .expect_err("second concurrent install must fail fast");
        assert!(matches!(err, CoreError::Media(_)));
    }
}
