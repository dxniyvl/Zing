use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;
use zing_ipc::MediaToolSource;

use crate::error::CoreError;
use crate::media::tools_manager::{
    default_managed_tools_dir, managed_ffmpeg_path, managed_ffprobe_path,
};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const CREATE_SUSPENDED: u32 = 0x0000_0004;

fn validate_ffmpeg_executable_single(exe: &Path, expected_tool: &str) -> Result<(), CoreError> {
    let raw = exe.to_string_lossy();
    if raw.trim().is_empty() || raw.contains('\0') {
        return Err(CoreError::InvalidUrl(format!(
            "{expected_tool} executable path is empty or invalid"
        )));
    }
    if !exe.is_absolute() {
        return Err(CoreError::InvalidUrl(format!(
            "{expected_tool} executable path must be an absolute path"
        )));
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
        ) {
            return Err(CoreError::InvalidUrl(format!(
                "refusing to invoke shell script wrapper '.{ext_lower}' as {expected_tool}"
            )));
        }
        #[cfg(windows)]
        if ext_lower != "exe" {
            return Err(CoreError::InvalidUrl(format!(
                "{expected_tool} path must be a native .exe binary on Windows, got '.{ext_lower}'"
            )));
        }
    } else {
        #[cfg(windows)]
        return Err(CoreError::InvalidUrl(format!(
            "{expected_tool} path must be a native .exe binary on Windows"
        )));
    }

    let fname = exe
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| CoreError::InvalidUrl(format!("invalid {expected_tool} filename")))?;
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
    ) {
        return Err(CoreError::InvalidUrl(format!(
            "refusing to invoke shell interpreter '{fname}' as {expected_tool}"
        )));
    }

    let stem = exe
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let expected = expected_tool.to_ascii_lowercase();
    let stem_ok = stem == expected
        || stem.starts_with(&format!("{expected}-"))
        || stem.starts_with(&format!("{expected}_"));
    if !stem_ok {
        return Err(CoreError::InvalidUrl(format!(
            "refusing to invoke '{fname}': executable name must match '{expected_tool}'"
        )));
    }

    Ok(())
}

/// Validates that an `ffmpeg` / `ffprobe` executable path is an absolute native binary (never a
/// shell script, shell interpreter, or symlink/reparse point resolving to one) whose filename
/// matches `expected_tool` (`"ffmpeg"` or `"ffprobe"`).
pub fn validate_ffmpeg_executable(exe: &Path, expected_tool: &str) -> Result<(), CoreError> {
    validate_ffmpeg_executable_single(exe, expected_tool)?;
    if std::fs::symlink_metadata(exe).is_ok() {
        let canonical = std::fs::canonicalize(exe).map_err(|e| {
            CoreError::InvalidUrl(format!(
                "failed to canonicalize {expected_tool} path {}: {e}",
                exe.display()
            ))
        })?;
        validate_ffmpeg_executable_single(&canonical, expected_tool)?;
    }
    Ok(())
}

/// Validates a user-configured `AppSettings.ffmpeg_path` (either a directory containing `ffmpeg`
/// or a direct path to the `ffmpeg` binary).
pub fn validate_configured_ffmpeg_path(raw: &str) -> Result<Option<PathBuf>, CoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.contains('\0') {
        return Err(CoreError::InvalidUrl(
            "ffmpeg_path contains invalid NUL byte".to_string(),
        ));
    }
    let p = PathBuf::from(trimmed);
    let exe_name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    let candidate = if p.is_dir() { p.join(exe_name) } else { p };
    validate_ffmpeg_executable(&candidate, "ffmpeg")?;
    Ok(Some(candidate))
}

/// Parses a concise version string from `ffmpeg -version` or `ffprobe -version` stdout.
pub fn parse_ffmpeg_version_banner(stdout: &str, expected_tool: &str) -> Option<String> {
    let first = stdout.lines().next()?.trim();
    let lower = first.to_ascii_lowercase();
    let prefix = format!("{expected_tool} version ");
    if !lower.starts_with(&prefix) {
        return None;
    }
    let rest = first[prefix.len()..].trim();
    let ver = rest.split_whitespace().next().unwrap_or("").trim();
    if ver.is_empty() || ver.len() > 64 {
        None
    } else {
        Some(ver.to_string())
    }
}

/// Verifies that an existing `ffmpeg` binary responds with a valid `ffmpeg version` banner
/// and returns the extracted version string.
pub async fn verify_ffmpeg_version(bin: &Path) -> Result<String, CoreError> {
    validate_ffmpeg_executable(bin, "ffmpeg")?;
    let mut cmd = Command::new(bin);
    cmd.arg("-version")
        .current_dir(std::env::temp_dir())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let (child, job_guard) = spawn_in_kill_on_close_job(&mut cmd).map_err(|e| {
        CoreError::InvalidUrl(format!("failed to execute ffmpeg at {}: {e}", bin.display()))
    })?;
    let (status, stdout_bytes, _) = wait_with_bounded_output(
        child,
        job_guard,
        64 * 1024,
        0,
        std::time::Duration::from_secs(8),
        "ffmpeg -version",
    )
    .await
    .map_err(|e| CoreError::InvalidUrl(e.to_string()))?;

    if !status.success() {
        return Err(CoreError::InvalidUrl(format!(
            "configured ffmpeg binary exited with status {}",
            status.code().unwrap_or(-1)
        )));
    }
    let stdout = String::from_utf8_lossy(&stdout_bytes);
    parse_ffmpeg_version_banner(&stdout, "ffmpeg").ok_or_else(|| {
        CoreError::InvalidUrl(
            "configured binary does not appear to be ffmpeg (missing 'ffmpeg version' output)"
                .to_string(),
        )
    })
}

/// Verifies that an existing `ffprobe` binary responds with a valid `ffprobe version` banner.
pub async fn verify_ffprobe_binary(bin: &Path) -> Result<String, CoreError> {
    validate_ffmpeg_executable(bin, "ffprobe")?;
    let mut cmd = Command::new(bin);
    cmd.arg("-version")
        .current_dir(std::env::temp_dir())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let (child, job_guard) = spawn_in_kill_on_close_job(&mut cmd).map_err(|e| {
        CoreError::InvalidUrl(format!("failed to execute ffprobe at {}: {e}", bin.display()))
    })?;
    let (status, stdout_bytes, _) = wait_with_bounded_output(
        child,
        job_guard,
        64 * 1024,
        0,
        std::time::Duration::from_secs(8),
        "ffprobe -version",
    )
    .await
    .map_err(|e| CoreError::InvalidUrl(e.to_string()))?;

    if !status.success() {
        return Err(CoreError::InvalidUrl(format!(
            "ffprobe binary exited with status {}",
            status.code().unwrap_or(-1)
        )));
    }
    let stdout = String::from_utf8_lossy(&stdout_bytes);
    parse_ffmpeg_version_banner(&stdout, "ffprobe").ok_or_else(|| {
        CoreError::InvalidUrl(
            "binary does not appear to be ffprobe (missing 'ffprobe version' output)".to_string(),
        )
    })
}

/// Verifies that an existing `ffmpeg` binary responds with a valid `ffmpeg version` banner.
pub async fn verify_ffmpeg_binary(bin: &Path) -> Result<(), CoreError> {
    verify_ffmpeg_version(bin).await.map(|_| ())
}

fn resolve_bundled_ffmpeg_tool(
    resource_dir: Option<&Path>,
    exe_dir: Option<&Path>,
    binary_name: &str,
) -> Option<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(res) = resource_dir {
        dirs.push(res.join("tools"));
        dirs.push(res.join("tools").join("ffmpeg"));
        dirs.push(res.join("bin").join("ffmpeg"));
        dirs.push(res.join("bin").join("ffmpeg").join("bin"));
    }
    if let Some(dir) = exe_dir {
        dirs.push(dir.join("tools"));
        dirs.push(dir.join("tools").join("ffmpeg"));
        if dir
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("bin"))
            && let Some(parent) = dir.parent()
        {
            dirs.push(parent.join("tools"));
            dirs.push(parent.join("tools").join("ffmpeg"));
        }
        dirs.push(dir.join("bin").join("ffmpeg"));
        dirs.push(dir.join("bin").join("ffmpeg").join("bin"));
        if dir
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("bin"))
        {
            dirs.push(dir.join("ffmpeg"));
            dirs.push(dir.join("ffmpeg").join("bin"));
        }
    }
    let expected = if binary_name.starts_with("ffprobe") {
        "ffprobe"
    } else {
        "ffmpeg"
    };
    for dir in dirs {
        let candidate = dir.join(binary_name);
        if candidate.is_file() && validate_ffmpeg_executable(&candidate, expected).is_ok() {
            return Some(candidate);
        }
    }
    None
}

/// Resolves `ffmpeg` binary path and source in strict priority:
/// 1. Explicit user-configured path (`AppSettings.ffmpeg_path`)
/// 2. Managed directory (`%LOCALAPPDATA%\Zing\bin\ffmpeg\ffmpeg.exe`)
/// 3. Bundled app resources (`<resource_dir>\tools\ffmpeg.exe`)
/// 4. Portable folder next to executable (`<exe_dir>\tools\ffmpeg.exe`, with legacy `bin\ffmpeg\` fallback)
/// 5. System `PATH`
pub fn resolve_ffmpeg_binary_in_dirs(
    configured_path: Option<&str>,
    managed_dir: Option<&Path>,
    resource_dir: Option<&Path>,
    exe_dir: Option<&Path>,
    path_env: Option<&std::ffi::OsStr>,
) -> Option<(PathBuf, MediaToolSource)> {
    let exe_name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    if let Some(cfg) = configured_path {
        let trimmed = cfg.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            let candidate = if p.is_dir() { p.join(exe_name) } else { p };
            if candidate.is_file() && validate_ffmpeg_executable(&candidate, "ffmpeg").is_ok() {
                return Some((candidate, MediaToolSource::Custom));
            }
        }
    }

    let managed_root = managed_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(default_managed_tools_dir);
    let managed = managed_ffmpeg_path(&managed_root);
    if managed.is_file() && validate_ffmpeg_executable(&managed, "ffmpeg").is_ok() {
        return Some((managed, MediaToolSource::Managed));
    }

    if let Some(bundled) = resolve_bundled_ffmpeg_tool(resource_dir, exe_dir, exe_name) {
        return Some((bundled, MediaToolSource::Bundled));
    }

    if let Some(paths) = path_env {
        for dir in std::env::split_paths(paths) {
            if !dir.is_absolute() {
                continue;
            }
            let candidate = dir.join(exe_name);
            if candidate.is_file() && validate_ffmpeg_executable(&candidate, "ffmpeg").is_ok() {
                return Some((candidate, MediaToolSource::Path));
            }
        }
    }

    None
}

/// Resolves `ffmpeg` binary path and source using an explicit `exe_dir` and `PATH`.
pub fn resolve_ffmpeg_binary_with_dirs(
    configured_path: Option<&str>,
    managed_dir: Option<&Path>,
    exe_dir: Option<&Path>,
    path_env: Option<&std::ffi::OsStr>,
) -> Option<(PathBuf, MediaToolSource)> {
    resolve_ffmpeg_binary_in_dirs(configured_path, managed_dir, None, exe_dir, path_env)
}

/// Resolves `ffmpeg` binary path and source using an explicit `exe_dir` and `PATH`.
pub fn resolve_ffmpeg_binary_with_exe_dir(
    configured_path: Option<&str>,
    managed_dir: Option<&Path>,
    exe_dir: Option<&Path>,
) -> Option<(PathBuf, MediaToolSource)> {
    let path_env = std::env::var_os("PATH");
    resolve_ffmpeg_binary_in_dirs(
        configured_path,
        managed_dir,
        None,
        exe_dir,
        path_env.as_deref(),
    )
}

/// Resolves `ffmpeg` binary path and source using `resource_dir`, `current_exe`, and `PATH`.
pub fn resolve_ffmpeg_binary_with_resources(
    configured_path: Option<&str>,
    managed_dir: Option<&Path>,
    resource_dir: Option<&Path>,
) -> Option<(PathBuf, MediaToolSource)> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let path_env = std::env::var_os("PATH");
    resolve_ffmpeg_binary_in_dirs(
        configured_path,
        managed_dir,
        resource_dir,
        exe_dir.as_deref(),
        path_env.as_deref(),
    )
}

/// Resolves `ffmpeg` binary path and source using default `current_exe` and `PATH`.
pub fn resolve_ffmpeg_binary_in(
    configured_path: Option<&str>,
    managed_dir: Option<&Path>,
) -> Option<(PathBuf, MediaToolSource)> {
    resolve_ffmpeg_binary_with_resources(configured_path, managed_dir, None)
}

/// Resolves `ffmpeg` binary path: configured -> managed -> bundled -> `PATH`.
pub fn resolve_ffmpeg_binary(configured_path: Option<&str>) -> Option<PathBuf> {
    resolve_ffmpeg_binary_in(configured_path, None).map(|(p, _)| p)
}

/// Capabilities probed from an `ffmpeg` binary (`-protocols` and `-encoders`) for partial clip
/// downloads (`yt-dlp --download-sections` + `--force-keyframes-at-cuts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FfmpegCapabilities {
    pub has_https: bool,
    pub has_video_encoder: bool,
    pub has_h264_encoder: bool,
    pub has_vp9_encoder: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FfmpegCapCacheKey {
    path: PathBuf,
    len: u64,
    mtime_nanos: u128,
}

static FFMPEG_CAP_CACHE: LazyLock<Mutex<HashMap<FfmpegCapCacheKey, FfmpegCapabilities>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn ffmpeg_cap_cache_key(bin: &Path) -> FfmpegCapCacheKey {
    let canon = std::fs::canonicalize(bin).unwrap_or_else(|_| bin.to_path_buf());
    let (len, mtime_nanos) = std::fs::metadata(&canon)
        .map(|m| {
            let mt = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            (m.len(), mt)
        })
        .unwrap_or((0, 0));
    FfmpegCapCacheKey {
        path: canon,
        len,
        mtime_nanos,
    }
}

/// Parses `ffmpeg -hide_banner -protocols` stdout and returns `true` when `https` is listed
/// under `Input:` protocols (required for `yt-dlp --download-sections`).
pub fn parse_ffmpeg_protocols_output(output: &str) -> bool {
    let mut in_input = false;
    for raw_line in output.lines() {
        let trimmed = raw_line.trim();
        if trimmed.eq_ignore_ascii_case("Input:") {
            in_input = true;
            continue;
        }
        if trimmed.eq_ignore_ascii_case("Output:") {
            in_input = false;
            continue;
        }
        if in_input && trimmed.eq_ignore_ascii_case("https") {
            return true;
        }
    }
    false
}

/// Parses `ffmpeg -hide_banner -encoders` stdout and returns `(has_video_encoder, has_h264_encoder, has_vp9_encoder)`.
pub fn parse_ffmpeg_video_encoders_output(output: &str) -> (bool, bool, bool) {
    let mut has_video = false;
    let mut has_h264 = false;
    let mut has_vp9 = false;
    let mut past_sep = false;
    for raw_line in output.lines() {
        let trimmed = raw_line.trim();
        if !past_sep {
            if trimmed.starts_with("------") {
                past_sep = true;
            }
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(flags) = parts.next() else {
            continue;
        };
        let Some(name) = parts.next() else {
            continue;
        };
        if !flags.starts_with('V') {
            continue;
        }
        has_video = true;
        let lower = name.to_ascii_lowercase();
        if lower == "libx264"
            || lower == "libx264rgb"
            || lower == "libopenh264"
            || lower == "h264_mf"
            || lower == "h264_nvenc"
            || lower == "h264_qsv"
            || lower == "h264_amf"
        {
            has_h264 = true;
        }
        if lower == "libvpx-vp9" || lower == "libvpx_vp9" || lower == "vp9_qsv" || lower == "vp9_vaapi" {
            has_vp9 = true;
        }
    }
    (has_video, has_h264, has_vp9)
}

/// Probes and caches an `ffmpeg` binary's HTTPS input protocol and video encoder capabilities.
pub async fn probe_ffmpeg_capabilities(bin: &Path) -> FfmpegCapabilities {
    let key = ffmpeg_cap_cache_key(bin);
    if let Ok(guard) = FFMPEG_CAP_CACHE.lock()
        && let Some(&cached) = guard.get(&key)
    {
        return cached;
    }

    let mut caps = FfmpegCapabilities::default();

    let run_query = |arg: &'static str| async move {
        let mut cmd = Command::new(bin);
        cmd.args(["-hide_banner", arg])
            .current_dir(std::env::temp_dir())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let Ok((child, job_guard)) = spawn_in_kill_on_close_job(&mut cmd) else {
            return None;
        };
        let (status, stdout, _) =
            wait_with_bounded_output(child, job_guard, 256 * 1024, 4096, Duration::from_secs(4), "ffmpeg-probe")
                .await
                .ok()?;
        status
            .success()
            .then(|| String::from_utf8_lossy(&stdout).into_owned())
    };

    if let Some(proto_out) = run_query("-protocols").await {
        caps.has_https = parse_ffmpeg_protocols_output(&proto_out);
    }
    if let Some(enc_out) = run_query("-encoders").await {
        let (has_video, has_h264, has_vp9) = parse_ffmpeg_video_encoders_output(&enc_out);
        caps.has_video_encoder = has_video;
        caps.has_h264_encoder = has_h264;
        caps.has_vp9_encoder = has_vp9;
    }

    if let Ok(mut guard) = FFMPEG_CAP_CACHE.lock() {
        guard.insert(key, caps);
    }
    caps
}

/// Collects all valid unique `ffmpeg` candidates in strict priority order:
/// `Custom -> Managed -> Bundled -> PATH`.
pub fn collect_ffmpeg_candidates_in_dirs(
    configured_path: Option<&str>,
    managed_dir: Option<&Path>,
    resource_dir: Option<&Path>,
    exe_dir: Option<&Path>,
    path_env: Option<&std::ffi::OsStr>,
) -> Vec<(PathBuf, MediaToolSource)> {
    let exe_name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push_if_valid = |candidate: PathBuf, source: MediaToolSource| {
        if !candidate.is_file() || validate_ffmpeg_executable(&candidate, "ffmpeg").is_err() {
            return;
        }
        let canon = std::fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
        if seen.insert(canon) {
            out.push((candidate, source));
        }
    };

    if let Some(cfg) = configured_path {
        let trimmed = cfg.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            let candidate = if p.is_dir() { p.join(exe_name) } else { p };
            push_if_valid(candidate, MediaToolSource::Custom);
        }
    }

    let managed_root = managed_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(default_managed_tools_dir);
    push_if_valid(managed_ffmpeg_path(&managed_root), MediaToolSource::Managed);

    if let Some(bundled) = resolve_bundled_ffmpeg_tool(resource_dir, exe_dir, exe_name) {
        push_if_valid(bundled, MediaToolSource::Bundled);
    }

    if let Some(paths) = path_env {
        for dir in std::env::split_paths(paths) {
            if !dir.is_absolute() {
                continue;
            }
            push_if_valid(dir.join(exe_name), MediaToolSource::Path);
        }
    }

    out
}

/// Resolves an `ffmpeg` binary capable of `yt-dlp --download-sections` clipping (requires `https`
/// input protocol, and a video encoder when `require_video_encoder` is `true`).
/// Automatically falls back past a stripped bundled `ffmpeg.exe` to a full `ffmpeg.exe` on `PATH`
/// (or configured/managed) if present, and returns a clear diagnostic error if none is capable.
pub async fn resolve_ffmpeg_for_clip(
    configured_path: Option<&str>,
    managed_dir: Option<&Path>,
    resource_dir: Option<&Path>,
    require_video_encoder: bool,
) -> Result<(PathBuf, FfmpegCapabilities), CoreError> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let path_env = std::env::var_os("PATH");
    let candidates = collect_ffmpeg_candidates_in_dirs(
        configured_path,
        managed_dir,
        resource_dir,
        exe_dir.as_deref(),
        path_env.as_deref(),
    );
    if candidates.is_empty() {
        return Err(CoreError::FfmpegMissing(
            "ffmpeg.exe not found; required for trimmed/clip downloads.".to_string(),
        ));
    }

    let mut saw_missing_https = false;
    let mut saw_missing_video_enc = false;
    let mut fallback_match: Option<(PathBuf, FfmpegCapabilities)> = None;

    for (candidate, _source) in candidates {
        let caps = probe_ffmpeg_capabilities(&candidate).await;
        if !caps.has_https {
            saw_missing_https = true;
            continue;
        }
        if require_video_encoder && !caps.has_video_encoder {
            saw_missing_video_enc = true;
            continue;
        }
        if !require_video_encoder || (caps.has_h264_encoder && caps.has_vp9_encoder) {
            return Ok((candidate, caps));
        }
        if fallback_match.is_none() {
            fallback_match = Some((candidate, caps));
        }
    }

    if let Some(found) = fallback_match {
        return Ok(found);
    }

    let detail = if saw_missing_https && require_video_encoder {
        "the detected FFmpeg build lacks HTTPS networking and video encoders required for exact-timestamp clip downloads"
    } else if saw_missing_https {
        "the detected FFmpeg build was compiled without HTTPS network support required for partial clip downloads"
    } else if saw_missing_video_enc {
        "the detected FFmpeg build lacks video encoders required for exact-timestamp cuts (re-encoding)"
    } else {
        "no FFmpeg binary with clip support was found"
    };

    Err(CoreError::Media(format!(
        "Cannot download trimmed clip: {detail}. Install a full FFmpeg build (e.g. 'winget install Gyan.FFmpeg') or configure a full ffmpeg.exe in Settings -> General."
    )))
}

/// Resolves `ffprobe` binary path: sibling of configured `ffmpeg` -> managed -> bundled -> `PATH`.
pub fn resolve_ffprobe_binary_in_dirs(
    configured_ffmpeg_path: Option<&str>,
    managed_dir: Option<&Path>,
    resource_dir: Option<&Path>,
    exe_dir: Option<&Path>,
    path_env: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    let probe_name = if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" };
    if let Some(cfg) = configured_ffmpeg_path
        && !cfg.trim().is_empty()
    {
        let p = PathBuf::from(cfg.trim());
        let dir = if p.is_dir() {
            Some(p.as_path())
        } else {
            p.parent()
        };
        if let Some(parent) = dir {
            let sibling = parent.join(probe_name);
            if sibling.is_file() && validate_ffmpeg_executable(&sibling, "ffprobe").is_ok() {
                return Some(sibling);
            }
        }
    }

    let managed_root = managed_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(default_managed_tools_dir);
    let managed = managed_ffprobe_path(&managed_root);
    if managed.is_file() && validate_ffmpeg_executable(&managed, "ffprobe").is_ok() {
        return Some(managed);
    }

    if let Some(bundled) = resolve_bundled_ffmpeg_tool(resource_dir, exe_dir, probe_name) {
        return Some(bundled);
    }

    if let Some(paths) = path_env {
        for dir in std::env::split_paths(paths) {
            if !dir.is_absolute() {
                continue;
            }
            let candidate = dir.join(probe_name);
            if candidate.is_file() && validate_ffmpeg_executable(&candidate, "ffprobe").is_ok() {
                return Some(candidate);
            }
        }
    }

    None
}

/// Resolves `ffprobe` binary path using an explicit `exe_dir` and `PATH`.
pub fn resolve_ffprobe_binary_with_dirs(
    configured_ffmpeg_path: Option<&str>,
    managed_dir: Option<&Path>,
    exe_dir: Option<&Path>,
    path_env: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    resolve_ffprobe_binary_in_dirs(configured_ffmpeg_path, managed_dir, None, exe_dir, path_env)
}

/// Resolves `ffprobe` binary path using an explicit `exe_dir` and `PATH`.
pub fn resolve_ffprobe_binary_with_exe_dir(
    configured_ffmpeg_path: Option<&str>,
    managed_dir: Option<&Path>,
    exe_dir: Option<&Path>,
) -> Option<PathBuf> {
    let path_env = std::env::var_os("PATH");
    resolve_ffprobe_binary_in_dirs(
        configured_ffmpeg_path,
        managed_dir,
        None,
        exe_dir,
        path_env.as_deref(),
    )
}

/// Resolves `ffprobe` binary path using `resource_dir`, `current_exe`, and `PATH`.
pub fn resolve_ffprobe_binary_with_resources(
    configured_ffmpeg_path: Option<&str>,
    managed_dir: Option<&Path>,
    resource_dir: Option<&Path>,
) -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let path_env = std::env::var_os("PATH");
    resolve_ffprobe_binary_in_dirs(
        configured_ffmpeg_path,
        managed_dir,
        resource_dir,
        exe_dir.as_deref(),
        path_env.as_deref(),
    )
}

/// Resolves `ffprobe` binary path: sibling of configured `ffmpeg` -> managed -> bundled -> `PATH`.
pub fn resolve_ffprobe_binary_in(
    configured_ffmpeg_path: Option<&str>,
    managed_dir: Option<&Path>,
) -> Option<PathBuf> {
    resolve_ffprobe_binary_with_resources(configured_ffmpeg_path, managed_dir, None)
}

/// Resolves `ffprobe` binary path: sibling of configured `ffmpeg` -> managed -> bundled -> `PATH`.
pub fn resolve_ffprobe_binary(configured_ffmpeg_path: Option<&str>) -> Option<PathBuf> {
    resolve_ffprobe_binary_in(configured_ffmpeg_path, None)
}

#[cfg(windows)]
pub(crate) struct JobObjectGuard(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for JobObjectGuard {}

#[cfg(windows)]
impl JobObjectGuard {
    /// Terminates every process assigned to this Job Object (including grandchildren such as
    /// PyInstaller inner `yt-dlp.exe` and `ffmpeg.exe`) and waits asynchronously up to `timeout`
    /// until `ActiveProcesses == 0` so temporary files (e.g. cookies, `.zing_<id>`) are unlocked.
    pub(crate) async fn terminate_and_wait(self, timeout: std::time::Duration) {
        use windows_sys::Win32::System::JobObjects::{
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
            QueryInformationJobObject, TerminateJobObject,
        };

        if self.0.is_null() {
            return;
        }
        // SAFETY: `self.0` is a valid Job Object handle owned by `self` until `Drop`.
        unsafe {
            let _ = TerminateJobObject(self.0, 1);
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let active = unsafe {
                let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
                let ok = QueryInformationJobObject(
                    self.0,
                    JobObjectBasicAccountingInformation,
                    (&raw mut info).cast(),
                    std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    std::ptr::null_mut(),
                );
                if ok == 0 { 0 } else { info.ActiveProcesses }
            };
            if active == 0 || tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
}

#[cfg(windows)]
impl Drop for JobObjectGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

#[cfg(windows)]
fn assign_raw_handle_to_kill_on_close_job(
    raw_handle: Option<std::os::windows::io::RawHandle>,
    pid: Option<u32>,
) -> Option<JobObjectGuard> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&raw const info).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if ok == 0 {
            CloseHandle(job);
            return None;
        }

        // Prefer the direct process handle owned by `Child` (zero PID-reuse race, no `OpenProcess`).
        let assigned = if let Some(raw_h) = raw_handle {
            AssignProcessToJobObject(job, raw_h as windows_sys::Win32::Foundation::HANDLE)
        } else if let Some(pid) = pid {
            let proc_handle = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if proc_handle.is_null() {
                CloseHandle(job);
                return None;
            }
            let res = AssignProcessToJobObject(job, proc_handle);
            CloseHandle(proc_handle);
            res
        } else {
            0
        };

        if assigned == 0 {
            CloseHandle(job);
            return None;
        }
        Some(JobObjectGuard(job))
    }
}

#[cfg(windows)]
pub(crate) fn assign_kill_on_close_job(child: &Child) -> Option<JobObjectGuard> {
    assign_raw_handle_to_kill_on_close_job(child.raw_handle(), child.id())
}

#[cfg(windows)]
pub(crate) fn assign_std_child_to_kill_on_close_job(
    child: &std::process::Child,
) -> Option<JobObjectGuard> {
    use std::os::windows::io::AsRawHandle;
    assign_raw_handle_to_kill_on_close_job(Some(child.as_raw_handle()), Some(child.id()))
}

#[cfg(windows)]
pub(crate) fn resume_process_threads(pid: u32) -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::Threading::{
        OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
    };

    if pid == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cannot resume threads for pid 0",
        ));
    }

    // SAFETY: Standard Win32 Toolhelp snapshot enumerating threads owned by `pid` to resume
    // a process spawned with `CREATE_SUSPENDED` immediately after Job Object assignment.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let mut resumed_count: usize = 0;
        if Thread32First(snap, &mut entry) != 0 {
            loop {
                if entry.th32OwnerProcessID == pid {
                    let th = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if !th.is_null() {
                        if ResumeThread(th) != u32::MAX {
                            resumed_count += 1;
                        }
                        CloseHandle(th);
                    }
                }
                if Thread32Next(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        if resumed_count == 0 {
            return Err(std::io::Error::other(format!(
                "failed to resume any thread for suspended process {pid}"
            )));
        }
        Ok(())
    }
}

/// Spawns `cmd` with `CREATE_NO_WINDOW | CREATE_SUSPENDED` on Windows, assigns it to a
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Job Object BEFORE a single instruction runs (eliminating
/// the spawn-before-assign race for multi-process wrappers like PyInstaller `yt-dlp.exe`), and
/// then resumes the child process cleanly.
pub(crate) fn spawn_in_kill_on_close_job(
    cmd: &mut Command,
) -> std::io::Result<(Child, Option<JobObjectGuard>)> {
    cmd.kill_on_drop(true);
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
        let mut child = cmd.spawn()?;
        let Some(job) = assign_kill_on_close_job(&child) else {
            let _ = child.start_kill();
            return Err(std::io::Error::other(
                "failed to assign child process to Windows kill-on-close Job Object",
            ));
        };
        let Some(pid) = child.id() else {
            let _ = child.start_kill();
            drop(job);
            return Err(std::io::Error::other(
                "spawned child process has no PID for thread resume",
            ));
        };
        if let Err(err) = resume_process_threads(pid) {
            let _ = child.start_kill();
            drop(job);
            return Err(err);
        }
        Ok((child, Some(job)))
    }
    #[cfg(not(windows))]
    {
        let child = cmd.spawn()?;
        Ok((child, None))
    }
}

/// Drains a byte stream in fixed 4 KiB chunks into a bounded ring buffer (`max_bytes`) and
/// decodes lossy UTF-8 once at EOF. Guarantees strictly O(1) memory even when a subprocess
/// emits gigabytes of `\r`-delimited progress lines without newlines or non-UTF-8 OEM bytes.
pub(crate) async fn drain_stderr_tail<R: AsyncRead + Unpin>(
    mut err_io: R,
    max_bytes: usize,
) -> String {
    let mut ring: VecDeque<u8> = VecDeque::with_capacity(max_bytes.min(16 * 1024));
    let mut chunk = [0u8; 4096];

    loop {
        match err_io.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if max_bytes == 0 {
                    continue;
                }
                let slice = if n >= max_bytes {
                    ring.clear();
                    &chunk[n - max_bytes..n]
                } else {
                    let overflow = ring.len().saturating_add(n).saturating_sub(max_bytes);
                    if overflow > 0 {
                        ring.drain(..overflow);
                    }
                    &chunk[..n]
                };
                ring.extend(slice.iter().copied());
            }
        }
    }

    let bytes: Vec<u8> = ring.into_iter().collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Concurrently drains bounded `stdout` (strictly capped at `max_stdout` bytes) and rolling-tail
/// `stderr` (`max_stderr` bytes) from a spawned child process with timeout and guaranteed
/// child + Job Object + reader-task cleanup on timeout or overflow.
pub(crate) async fn wait_with_bounded_output(
    mut child: Child,
    mut job_guard: Option<JobObjectGuard>,
    max_stdout: usize,
    max_stderr: usize,
    timeout: std::time::Duration,
    label: &str,
) -> Result<(std::process::ExitStatus, Vec<u8>, String), CoreError> {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let mut stdout_task = tokio::spawn(async move {
        let mut out = Vec::new();
        if let Some(out_io) = stdout {
            let mut limited = out_io.take((max_stdout as u64).saturating_add(1));
            limited.read_to_end(&mut out).await?;
        }
        Ok::<Vec<u8>, std::io::Error>(out)
    });

    let mut stderr_task = tokio::spawn(async move {
        if let Some(err_io) = stderr {
            drain_stderr_tail(err_io, max_stderr).await
        } else {
            String::new()
        }
    });

    let wait_res = tokio::time::timeout(timeout, async {
        let out_res = (&mut stdout_task)
            .await
            .map_err(|e| CoreError::Media(format!("{label} stdout task error: {e}")))?
            .map_err(|e| CoreError::Media(format!("{label} stdout read error: {e}")))?;
        if out_res.len() > max_stdout {
            let _ = child.kill().await;
            if let Some(job) = job_guard.take() {
                job.terminate_and_wait(std::time::Duration::from_secs(2)).await;
            }
            stderr_task.abort();
            return Err(CoreError::Media(format!(
                "{label} output exceeded {} KiB safety limit",
                (max_stdout / 1024).max(1)
            )));
        }
        let status = child
            .wait()
            .await
            .map_err(|e| CoreError::Media(format!("{label} wait error: {e}")))?;
        let stderr_str = (&mut stderr_task).await.unwrap_or_default();
        Ok((status, out_res, stderr_str))
    })
    .await;

    match wait_res {
        Ok(res) => res,
        Err(_) => {
            stdout_task.abort();
            stderr_task.abort();
            let _ = child.kill().await;
            if let Some(job) = job_guard.take() {
                job.terminate_and_wait(std::time::Duration::from_secs(2)).await;
            }
            Err(CoreError::Media(format!(
                "timed out waiting for {label} subprocess"
            )))
        }
    }
}

#[cfg(not(windows))]
pub(crate) struct JobObjectGuard;

#[cfg(not(windows))]
impl JobObjectGuard {
    pub(crate) async fn terminate_and_wait(self, _timeout: std::time::Duration) {}
}

#[cfg(not(windows))]
pub(crate) fn assign_kill_on_close_job(_child: &Child) -> Option<JobObjectGuard> {
    None
}

pub struct MuxRequest<'a> {
    pub ffmpeg_bin: &'a Path,
    pub video_input: Option<&'a Path>,
    pub audio_input: Option<&'a Path>,
    pub subtitle_inputs: &'a [PathBuf],
    pub output_path: &'a Path,
    pub container: &'a str,
    pub expected_duration_secs: Option<f64>,
}

/// Losslessly remuxes (or extracts audio for `mp3`/`m4a`, falling back to AAC transcoding
/// when `m4a` source audio like Opus/Vorbis cannot be stream-copied into an M4A container).
pub async fn mux_media_streams<F>(
    req: MuxRequest<'_>,
    cancel: CancellationToken,
    on_progress: F,
) -> Result<(), CoreError>
where
    F: Fn(f32) + Send + Sync,
{
    let res = run_ffmpeg_mux(&req, false, &cancel, &on_progress).await;
    if res.is_err()
        && !cancel.is_cancelled()
        && req.container.eq_ignore_ascii_case("m4a")
    {
        // Opus/Vorbis audio cannot be stream-copied into M4A (`ipod`); fall back to AAC transcode.
        return run_ffmpeg_mux(&req, true, &cancel, &on_progress).await;
    }
    res
}

/// Concatenates discontinuous HLS/fMP4 track parts using `ffmpeg -f concat` into `output_path`
/// (`matroska`) so codec parameter or timestamp resets across discontinuities remux cleanly.
pub async fn run_ffmpeg_concat(
    ffmpeg_bin: &Path,
    concat_list_path: &Path,
    output_path: &Path,
    cancel: &CancellationToken,
) -> Result<(), CoreError> {
    validate_ffmpeg_executable(ffmpeg_bin, "ffmpeg")?;
    let mut cmd = Command::new(ffmpeg_bin);
    cmd.current_dir(std::env::temp_dir());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    cmd.args([
        "-hide_banner",
        "-nostdin",
        "-y",
        "-fflags",
        "+genpts",
        "-protocol_whitelist",
        "file,pipe",
        "-f",
        "concat",
        "-safe",
        "1",
        "-i",
    ])
    .arg(safe_ffmpeg_local_path(concat_list_path))
    .args(["-c", "copy", "-f", "matroska"])
    .arg(safe_ffmpeg_local_path(output_path))
    .stdout(Stdio::null())
    .stderr(Stdio::piped());

    let (mut child, mut job_guard) = spawn_in_kill_on_close_job(&mut cmd).map_err(|e| {
        CoreError::Media(format!("failed to spawn ffmpeg concat at {}: {e}", ffmpeg_bin.display()))
    })?;
    let stderr = child.stderr.take();
    let stderr_task = tokio::spawn(async move {
        if let Some(err_io) = stderr {
            drain_stderr_tail(err_io, 8192).await
        } else {
            String::new()
        }
    });

    let status = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            let _ = child.kill().await;
            if let Some(job) = job_guard.take() {
                job.terminate_and_wait(std::time::Duration::from_secs(2)).await;
            }
            stderr_task.abort();
            return Err(CoreError::Cancelled);
        }
        res = child.wait() => res.map_err(|e| CoreError::Media(format!("ffmpeg concat wait error: {e}")))?,
    };
    let stderr_text = stderr_task.await.unwrap_or_default();
    if !status.success() {
        return Err(CoreError::Media(format!(
            "ffmpeg concat exited with status {}: {}",
            status.code().unwrap_or(-1),
            stderr_text.trim()
        )));
    }
    Ok(())
}

/// Guards relative local paths starting with `-` against `ffmpeg`/`ffprobe` option injection.
fn safe_ffmpeg_local_path(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if path.is_relative() && raw.starts_with('-') {
        Path::new(".").join(path)
    } else {
        path.to_path_buf()
    }
}

/// Guards non-URL `ffprobe` targets starting with `-` against option injection.
fn safe_ffprobe_target(target: &str) -> String {
    if !target.contains("://") && target.starts_with('-') {
        format!("./{target}")
    } else {
        target.to_string()
    }
}

async fn run_ffmpeg_mux<F>(
    req: &MuxRequest<'_>,
    transcode_m4a_to_aac: bool,
    cancel: &CancellationToken,
    on_progress: &F,
) -> Result<(), CoreError>
where
    F: Fn(f32) + Send + Sync,
{
    validate_ffmpeg_executable(req.ffmpeg_bin, "ffmpeg")?;
    let mut cmd = Command::new(req.ffmpeg_bin);
    cmd.current_dir(std::env::temp_dir());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    cmd.arg("-hide_banner")
        .arg("-nostdin")
        .arg("-y")
        .arg("-progress")
        .arg("pipe:1");

    let mut input_count = 0usize;
    let mut video_idx = None;
    let mut audio_idx = None;

    if let Some(v) = req.video_input {
        cmd.args(["-protocol_whitelist", "file,pipe", "-i"])
            .arg(safe_ffmpeg_local_path(v));
        video_idx = Some(input_count);
        input_count += 1;
    }
    if let Some(a) = req.audio_input {
        cmd.args(["-protocol_whitelist", "file,pipe", "-i"])
            .arg(safe_ffmpeg_local_path(a));
        audio_idx = Some(input_count);
        input_count += 1;
    }
    let sub_start_idx = input_count;
    for sub in req.subtitle_inputs {
        cmd.args(["-protocol_whitelist", "file,pipe", "-i"])
            .arg(safe_ffmpeg_local_path(sub));
    }

    if input_count == 0 {
        return Err(CoreError::Media("no media inputs provided to ffmpeg".to_string()));
    }

    let container_lower = req.container.to_ascii_lowercase();
    match container_lower.as_str() {
        "mp3" => {
            if let Some(ai) = audio_idx {
                cmd.arg("-map").arg(format!("{ai}:a:0?"));
            } else if let Some(vi) = video_idx {
                cmd.arg("-map").arg(format!("{vi}:a:0?"));
            }
            cmd.args(["-vn", "-c:a", "libmp3lame", "-q:a", "2", "-f", "mp3"]);
        }
        "m4a" => {
            if let Some(ai) = audio_idx {
                cmd.arg("-map").arg(format!("{ai}:a:0?"));
            } else if let Some(vi) = video_idx {
                cmd.arg("-map").arg(format!("{vi}:a:0?"));
            }
            if transcode_m4a_to_aac {
                cmd.args(["-vn", "-c:a", "aac", "-b:a", "192k", "-f", "ipod"]);
            } else {
                cmd.args(["-vn", "-c:a", "copy", "-f", "ipod"]);
            }
        }
        "mkv" => {
            if let (Some(vi), Some(ai)) = (video_idx, audio_idx) {
                cmd.arg("-map").arg(format!("{vi}:v:0"))
                    .arg("-map").arg(format!("{ai}:a:0"));
            } else if let Some(vi) = video_idx {
                cmd.arg("-map").arg(format!("{vi}:v:0?"))
                    .arg("-map").arg(format!("{vi}:a:0?"));
            } else if let Some(ai) = audio_idx {
                cmd.arg("-map").arg(format!("{ai}:a:0"));
            }
            for idx in 0..req.subtitle_inputs.len() {
                cmd.arg("-map").arg(format!("{}:s:0?", sub_start_idx + idx));
            }
            cmd.args(["-c", "copy", "-f", "matroska"]);
        }
        _ => {
            // Default: mp4
            if let (Some(vi), Some(ai)) = (video_idx, audio_idx) {
                cmd.arg("-map").arg(format!("{vi}:v:0"))
                    .arg("-map").arg(format!("{ai}:a:0"));
            } else if let Some(vi) = video_idx {
                cmd.arg("-map").arg(format!("{vi}:v:0?"))
                    .arg("-map").arg(format!("{vi}:a:0?"));
            } else if let Some(ai) = audio_idx {
                cmd.arg("-map").arg(format!("{ai}:a:0"));
            }
            for idx in 0..req.subtitle_inputs.len() {
                cmd.arg("-map").arg(format!("{}:s:0?", sub_start_idx + idx));
            }
            cmd.args(["-c", "copy"]);
            if !req.subtitle_inputs.is_empty() {
                cmd.args(["-c:s", "mov_text"]);
            }
            cmd.args(["-movflags", "+faststart", "-f", "mp4"]);
        }
    }

    cmd.arg(safe_ffmpeg_local_path(req.output_path))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let (mut child, mut job_guard) = spawn_in_kill_on_close_job(&mut cmd).map_err(|e| {
        CoreError::Media(format!("failed to spawn ffmpeg at {}: {e}", req.ffmpeg_bin.display()))
    })?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let stderr_task = tokio::spawn(async move {
        if let Some(err_io) = stderr {
            drain_stderr_tail(err_io, 8192).await
        } else {
            String::new()
        }
    });

    if let Some(out_io) = stdout {
        let mut reader = BufReader::new(out_io);
        let mut raw_line = Vec::with_capacity(256);
        loop {
            raw_line.clear();
            let next = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let _ = child.kill().await;
                    if let Some(job) = job_guard.take() {
                        job.terminate_and_wait(std::time::Duration::from_secs(2)).await;
                    }
                    stderr_task.abort();
                    return Err(CoreError::Cancelled);
                }
                res = reader.read_until(b'\n', &mut raw_line) => res,
            };
            match next {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&raw_line);
                    if let Some(us_str) = line.strip_prefix("out_time_us=")
                        && let Ok(us) = us_str.trim().parse::<f64>()
                        && let Some(dur) = req.expected_duration_secs
                        && dur > 0.0
                    {
                        let pct = ((us / 1_000_000.0) / dur * 100.0).clamp(0.0, 99.9) as f32;
                        on_progress(pct);
                    } else if line.trim() == "progress=end" {
                        on_progress(100.0);
                    }
                }
            }
        }
    }

    let status = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            let _ = child.kill().await;
            if let Some(job) = job_guard.take() {
                job.terminate_and_wait(std::time::Duration::from_secs(2)).await;
            }
            stderr_task.abort();
            return Err(CoreError::Cancelled);
        }
        res = child.wait() => res.map_err(|e| CoreError::Media(format!("ffmpeg wait error: {e}")))?,
    };
    let stderr_text = stderr_task.await.unwrap_or_default();

    if !status.success() {
        return Err(CoreError::Media(format!(
            "ffmpeg exited with status {}: {}",
            status.code().unwrap_or(-1),
            stderr_text.trim()
        )));
    }
    on_progress(100.0);
    Ok(())
}

/// Optional `ffprobe` metadata summary for a media URL or local file.
#[derive(Debug, Clone)]
pub struct FfprobeSummary {
    pub duration_seconds: Option<f64>,
    pub has_video: bool,
    pub has_audio: bool,
}

/// Runs `ffprobe` on a local file or URL inside a Windows Job Object with timeout & option guard.
pub async fn probe_with_ffprobe(
    ffprobe_bin: &Path,
    target: &str,
) -> Result<FfprobeSummary, CoreError> {
    validate_ffmpeg_executable(ffprobe_bin, "ffprobe")?;
    let is_url = target.contains("://");
    if is_url {
        let parsed = url::Url::parse(target).map_err(|e| {
            CoreError::InvalidUrl(format!("invalid ffprobe URL: {e}"))
        })?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(CoreError::InvalidUrl(
                "ffprobe URL target must use http:// or https:// scheme".to_string(),
            ));
        }
        crate::net::probe::validate_ssrf_url_host(&parsed).await?;
    }
    let safe_target = safe_ffprobe_target(target);
    let mut cmd = Command::new(ffprobe_bin);
    cmd.current_dir(std::env::temp_dir());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    cmd.args([
        "-v",
        "quiet",
        "-protocol_whitelist",
        if is_url { "http,https,tcp,tls" } else { "file" },
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
        "--",
    ])
    .arg(&safe_target)
    .stdout(Stdio::piped())
    .stderr(Stdio::null());

    let (child, job_guard) = spawn_in_kill_on_close_job(&mut cmd).map_err(|e| {
        CoreError::Media(format!("failed to spawn ffprobe at {}: {e}", ffprobe_bin.display()))
    })?;
    let (status, stdout_bytes, _) = wait_with_bounded_output(
        child,
        job_guard,
        4 * 1024 * 1024,
        0,
        std::time::Duration::from_secs(30),
        "ffprobe",
    )
    .await?;
    if !status.success() {
        return Err(CoreError::Media(format!(
            "ffprobe exited with status {}",
            status.code().unwrap_or(-1)
        )));
    }
    let json: serde_json::Value = serde_json::from_slice(&stdout_bytes)
        .map_err(|e| CoreError::Media(format!("invalid ffprobe JSON: {e}")))?;

    let duration_seconds = json
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(|d| d.as_str())
        .and_then(|s| s.parse::<f64>().ok());

    let streams = json
        .get("streams")
        .and_then(|s| s.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let has_video = streams
        .iter()
        .any(|s| s.get("codec_type").and_then(|v| v.as_str()) == Some("video"));
    let has_audio = streams
        .iter()
        .any(|s| s.get("codec_type").and_then(|v| v.as_str()) == Some("audio"));

    Ok(FfprobeSummary {
        duration_seconds,
        has_video,
        has_audio,
    })
}

#[cfg(test)]
mod tests {
    use super::{drain_stderr_tail, safe_ffmpeg_local_path, safe_ffprobe_target};
    use std::path::Path;

    #[test]
    fn guards_leading_dash_relative_paths_for_ffmpeg_and_ffprobe() {
        assert_eq!(
            safe_ffmpeg_local_path(Path::new("-out/video.mp4")),
            Path::new("./-out/video.mp4")
        );
        assert_eq!(
            safe_ffmpeg_local_path(Path::new("normal/video.mp4")),
            Path::new("normal/video.mp4")
        );
        assert_eq!(safe_ffprobe_target("-vf.mp4"), "./-vf.mp4");
        assert_eq!(
            safe_ffprobe_target("https://example.com/-video.mp4"),
            "https://example.com/-video.mp4"
        );
    }

    #[test]
    fn parses_ffmpeg_protocols_and_video_encoders_for_clip_capability_detection() {
        let slim_protocols = "\
Supported file protocols:
Input:
  file
  pipe
  concat
Output:
  file
  pipe
";
        assert!(!super::parse_ffmpeg_protocols_output(slim_protocols));

        let full_protocols = "\
Supported file protocols:
Input:
  crypto
  file
  http
  https
  tls
Output:
  file
  http
";
        assert!(super::parse_ffmpeg_protocols_output(full_protocols));

        let slim_encoders = "\
Encoders:
 V..... = Video
 ------
 A....D aac
 A....D libmp3lame
 S..... mov_text
";
        assert_eq!(
            super::parse_ffmpeg_video_encoders_output(slim_encoders),
            (false, false, false)
        );

        let lgpl_clip_encoders = "\
Encoders:
 V..... = Video
 ------
 V....D h264_mf              H264 via MediaFoundation
 V....D libvpx-vp9           libvpx VP9
 A....D aac
";
        assert_eq!(
            super::parse_ffmpeg_video_encoders_output(lgpl_clip_encoders),
            (true, true, true)
        );
    }

    #[tokio::test]
    async fn drain_stderr_tail_survives_invalid_utf8_and_keeps_trailing_error() {
        let mut payload = Vec::new();
        for i in 0..200 {
            payload.extend_from_slice(format!("banner line {i:03} padding metadata abcdefghijklmnopqrstuvwxyz\n").as_bytes());
        }
        // Inject raw non-UTF-8 OEM/Latin-1 bytes mid-stream
        payload.extend_from_slice(b"Stream metadata title: caf\xe9 \xff\xfe invalid utf8\n");
        payload.extend_from_slice(b"ERROR: final mux failure at tail\n");

        let cursor = std::io::Cursor::new(payload);
        let tail = drain_stderr_tail(cursor, 512).await;
        assert!(
            tail.contains("ERROR: final mux failure at tail"),
            "rolling tail must retain final error line, got: {tail}"
        );
        assert!(
            tail.contains("invalid utf8"),
            "non-UTF-8 line must be lossy-decoded instead of aborting drainer, got: {tail}"
        );
        assert!(
            !tail.contains("banner line 000"),
            "older banner lines should be evicted from rolling tail"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn spawn_in_kill_on_close_job_resumes_child_and_rejects_invalid_pid() {
        assert!(super::resume_process_threads(0).is_err());
        let mut cmd = tokio::process::Command::new("cmd.exe");
        cmd.args(["/C", "exit", "0"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let (mut child, job) = super::spawn_in_kill_on_close_job(&mut cmd).expect("spawn in job");
        assert!(job.is_some());
        let status = child.wait().await.expect("wait");
        assert!(status.success());
    }

    #[tokio::test]
    async fn probe_with_ffprobe_blocks_loopback_and_metadata_ssrf_urls() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let fake_ffprobe = dir.path().join("ffprobe.exe");
        std::fs::write(&fake_ffprobe, b"stub").expect("write stub");

        let loopback_err = super::probe_with_ffprobe(&fake_ffprobe, "http://127.0.0.1:8080/a.mp4")
            .await
            .expect_err("loopback URL must be blocked");
        assert!(matches!(loopback_err, super::CoreError::InvalidUrl(_)));

        let metadata_err = super::probe_with_ffprobe(
            &fake_ffprobe,
            "http://169.254.169.254/latest/meta-data",
        )
        .await
        .expect_err("metadata URL must be blocked");
        assert!(matches!(metadata_err, super::CoreError::InvalidUrl(_)));
    }
}
