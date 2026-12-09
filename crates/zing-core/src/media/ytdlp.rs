use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use url::Url;
use zing_ipc::{
    CookieSpec, DownloadState, DownloadSummary, MediaAudioTrack, MediaManifestSummary,
    MediaPlaylistSummary, MediaSelection, MediaStreamKind, MediaSubtitleTrack, MediaToolSource,
    MediaVideoVariant, PlaylistEntry, ProxyConfig, ProxyKind, ServerEvent, redact_url_userinfo,
    sanitize_error_text,
};

use crate::engine::telemetry::ActiveTelemetry;
use crate::error::CoreError;
use crate::limiter::HierarchicalLimiter;
use crate::media::downloader::compute_stream_key;
use crate::media::ffmpeg::{
    JobObjectGuard, resolve_ffmpeg_binary_with_resources, resolve_ffmpeg_for_clip,
    spawn_in_kill_on_close_job, wait_with_bounded_output,
};
use crate::media::tools_manager::{
    default_managed_tools_dir, managed_ytdlp_path, resolve_quickjs_binary_with_resources,
};
use crate::net::probe::sanitize_windows_filename;
use crate::net::proxy::{percent_encode_userinfo, validate_proxy_host};
use crate::storage::db::StateDb;
use crate::storage::file::{finalize_part_file, to_windows_extended_path};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const CREATE_SUSPENDED: u32 = 0x0000_0004;

/// Maximum JSON output buffered from `yt-dlp --dump-single-json` (32 MiB).
const MAX_YTDLP_JSON_BYTES: usize = 32 * 1024 * 1024;
/// Maximum stderr tail bytes retained from `yt-dlp` subprocesses.
const MAX_YTDLP_STDERR_BYTES: usize = 8192;
/// Maximum playlist items surfaced by `media.probe_playlist`.
const MAX_PLAYLIST_ENTRIES: usize = 200;
/// Maximum number of cached `--dump-single-json` blobs kept for `--load-info-json` reuse.
const YTDLP_INFO_CACHE_MAX_ENTRIES: usize = 8;
/// Maximum age of a cached `yt-dlp` info-json entry before re-extraction is required.
const YTDLP_INFO_CACHE_TTL: Duration = Duration::from_secs(300);
/// Maximum size of a single cached `yt-dlp` info-json blob (8 MiB).
const YTDLP_INFO_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Fixed HTTP range chunk size passed to `yt-dlp` to bypass single-stream YouTube throttling.
const YTDLP_HTTP_CHUNK_SIZE: &str = "10M";

fn is_youtube_host_url(raw_url: &str) -> bool {
    let Ok(parsed) = Url::parse(raw_url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host == "youtu.be"
        || host == "www.youtu.be"
        || host == "youtube.com"
        || host.ends_with(".youtube.com")
        || host == "youtube-nocookie.com"
        || host.ends_with(".youtube-nocookie.com")
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct YtDlpInfoCacheKey {
    url: String,
    context_hash: String,
}

struct YtDlpCachedInfo {
    json_bytes: Arc<Vec<u8>>,
    inserted_at: Instant,
}

static YTDLP_INFO_CACHE: LazyLock<Mutex<HashMap<YtDlpInfoCacheKey, YtDlpCachedInfo>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn ytdlp_info_cache_key(
    url: &str,
    proxy: Option<&ProxyConfig>,
    headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
) -> YtDlpInfoCacheKey {
    let mut ctx = String::new();
    if let Some(p) = proxy {
        ctx.push_str(&format!(
            "p={:?}:{}:{}:{};",
            p.kind,
            p.host,
            p.port,
            p.username.as_deref().unwrap_or("")
        ));
    }
    let mut sorted_hdrs: Vec<(&str, &str)> = headers
        .iter()
        .filter(|(k, _)| {
            matches!(
                k.to_ascii_lowercase().as_str(),
                "referer" | "origin" | "user-agent" | "accept-language"
            )
        })
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    sorted_hdrs.sort_unstable();
    for (k, v) in sorted_hdrs {
        ctx.push_str(&format!("h={}={};", k.to_ascii_lowercase(), v));
    }
    let mut sorted_cookies: Vec<(&str, &str, &str, &str, bool)> = cookies
        .iter()
        .map(|c| {
            (
                c.domain.as_str(),
                c.path.as_str(),
                c.name.as_str(),
                c.value.as_str(),
                c.host_only,
            )
        })
        .collect();
    sorted_cookies.sort_unstable();
    for (d, p, n, v, host_only) in sorted_cookies {
        ctx.push_str(&format!("c={d}:{p}:{n}={v}:{host_only};"));
    }
    YtDlpInfoCacheKey {
        url: url.to_string(),
        context_hash: compute_stream_key(&ctx),
    }
}

fn cache_ytdlp_info_json(key: YtDlpInfoCacheKey, json_bytes: Vec<u8>) {
    if json_bytes.len() > YTDLP_INFO_CACHE_MAX_BYTES {
        return;
    }
    let Ok(mut cache) = YTDLP_INFO_CACHE.lock() else {
        return;
    };
    let now = Instant::now();
    cache.retain(|_, entry| now.duration_since(entry.inserted_at) < YTDLP_INFO_CACHE_TTL);
    if cache.len() >= YTDLP_INFO_CACHE_MAX_ENTRIES && !cache.contains_key(&key) {
        if let Some(oldest_key) = cache
            .iter()
            .min_by_key(|(_, v)| v.inserted_at)
            .map(|(k, _)| k.clone())
        {
            cache.remove(&oldest_key);
        }
    }
    cache.insert(
        key,
        YtDlpCachedInfo {
            json_bytes: Arc::new(json_bytes),
            inserted_at: now,
        },
    );
}

fn get_cached_ytdlp_info_json(key: &YtDlpInfoCacheKey) -> Option<Arc<Vec<u8>>> {
    let Ok(mut cache) = YTDLP_INFO_CACHE.lock() else {
        return None;
    };
    let now = Instant::now();
    if let Some(entry) = cache.get(key) {
        if now.duration_since(entry.inserted_at) < YTDLP_INFO_CACHE_TTL {
            return Some(entry.json_bytes.clone());
        }
        cache.remove(key);
    }
    None
}

fn invalidate_cached_ytdlp_info_json(key: &YtDlpInfoCacheKey) {
    if let Ok(mut cache) = YTDLP_INFO_CACHE.lock() {
        cache.remove(key);
    }
}

/// Evicts all cached `yt-dlp` `--dump-single-json` blobs from RAM.
pub fn clear_ytdlp_info_cache() {
    if let Ok(mut cache) = YTDLP_INFO_CACHE.lock() {
        cache.clear();
    }
}

#[doc(hidden)]
pub fn ytdlp_info_cache_contains_url_for_test(url: &str) -> bool {
    if let Ok(cache) = YTDLP_INFO_CACHE.lock() {
        return cache.keys().any(|k| k.url == url);
    }
    false
}

/// RAII temporary `yt-dlp` `--load-info-json` file stored with restricted owner-only ACLs.
struct TempInfoJsonFile {
    path: PathBuf,
}

impl TempInfoJsonFile {
    fn create(dir: &Path, json_bytes: &[u8]) -> Result<Self, CoreError> {
        let eff_dir = to_windows_extended_path(dir);
        std::fs::create_dir_all(&eff_dir)?;
        let path = dir.join(format!(".zing_info_{}.json", uuid::Uuid::now_v7()));
        let eff_path = to_windows_extended_path(&path);
        let mut file = create_restricted_file(&eff_path)?;
        file.write_all(json_bytes)?;
        file.sync_data()?;
        drop(file);
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempInfoJsonFile {
    fn drop(&mut self) {
        zero_overwrite_and_remove_file(&self.path, 6);
    }
}

fn zero_overwrite_and_remove_file(path: &Path, retries: u32) {
    let eff = to_windows_extended_path(path);
    let zeros = [0u8; 64 * 1024];
    for attempt in 0..retries.max(1) {
        if let Ok(meta) = std::fs::metadata(&eff) {
            let mut remaining = meta.len().min(8 * 1024 * 1024) as usize;
            if remaining > 0
                && let Ok(mut f) = OpenOptions::new().write(true).open(&eff)
            {
                while remaining > 0 {
                    let chunk = remaining.min(zeros.len());
                    if f.write_all(&zeros[..chunk]).is_err() {
                        break;
                    }
                    remaining -= chunk;
                }
                let _ = f.sync_data();
            }
        }
        match std::fs::remove_file(&eff) {
            Ok(()) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(_) if attempt + 1 < retries => {
                std::thread::sleep(Duration::from_millis(15 * u64::from(attempt + 1)));
            }
            Err(_) => break,
        }
    }
}

/// Live hierarchical rate budget shared across concurrent `yt-dlp` downloads.
#[derive(Debug, Clone)]
pub struct YtDlpRateBudget {
    pub limiter: HierarchicalLimiter,
    pub active_global: Arc<AtomicU32>,
    pub active_queue: Arc<AtomicU32>,
}

impl YtDlpRateBudget {
    /// Computes the current fair-share `--limit-rate` (bytes/sec) for one `yt-dlp` subprocess.
    pub fn effective_limit_bps(&self) -> Option<u64> {
        let g_count = u64::from(self.active_global.load(Ordering::Relaxed).max(1));
        let q_count = u64::from(self.active_queue.load(Ordering::Relaxed).max(1));
        let global_share = self.limiter.global.limit().map(|g| (g / g_count).max(1024));
        let queue_share = self.limiter.queue.limit().map(|q| (q / q_count).max(1024));
        let item_cap = self.limiter.item.limit();
        [global_share, queue_share, item_cap]
            .into_iter()
            .flatten()
            .filter(|&v| v > 0)
            .min()
    }
}

struct ActiveCountGuard {
    global: Arc<AtomicU32>,
    queue: Arc<AtomicU32>,
}

impl ActiveCountGuard {
    fn enter(budget: &YtDlpRateBudget) -> Self {
        budget.active_global.fetch_add(1, Ordering::Relaxed);
        budget.active_queue.fetch_add(1, Ordering::Relaxed);
        Self {
            global: budget.active_global.clone(),
            queue: budget.active_queue.clone(),
        }
    }
}

impl Drop for ActiveCountGuard {
    fn drop(&mut self) {
        self.global.fetch_sub(1, Ordering::Relaxed);
        self.queue.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Validates lexical properties of a `yt-dlp` executable path (extension, forbidden shell
/// wrappers/interpreters, and `yt-dlp*` filename stem).
fn validate_ytdlp_path_syntax(exe: &Path) -> Result<(), CoreError> {
    let raw = exe.to_string_lossy();
    if raw.trim().is_empty() || raw.contains('\0') {
        return Err(CoreError::InvalidUrl(
            "yt-dlp executable path is empty or invalid".to_string(),
        ));
    }
    if !exe.is_absolute() {
        return Err(CoreError::InvalidUrl(
            "yt-dlp executable path must be absolute".to_string(),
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
                "refusing to invoke script wrapper '.{ext_lower}' as yt-dlp"
            )));
        }
        #[cfg(windows)]
        if ext_lower != "exe" {
            return Err(CoreError::InvalidUrl(format!(
                "yt-dlp path must be a native .exe binary on Windows, got '.{ext_lower}'"
            )));
        }
    } else {
        #[cfg(windows)]
        return Err(CoreError::InvalidUrl(
            "yt-dlp path must be a native .exe binary on Windows".to_string(),
        ));
    }

    let fname = exe
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| CoreError::InvalidUrl("invalid yt-dlp filename".to_string()))?;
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
            "refusing to invoke shell/script interpreter '{fname}' as yt-dlp"
        )));
    }

    let stem = exe
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let stem_ok = stem == "yt-dlp"
        || stem.starts_with("yt-dlp-")
        || stem.starts_with("yt-dlp_");
    if !stem_ok {
        return Err(CoreError::InvalidUrl(format!(
            "refusing to invoke '{fname}': executable name must start with 'yt-dlp'"
        )));
    }

    Ok(())
}

/// Validates that a `yt-dlp` executable path is a native binary (never a shell script wrapper,
/// shell interpreter, or symlink/reparse point resolving to a disallowed target) whose filename
/// stem matches `yt-dlp` (`yt-dlp`, `yt-dlp-*`, `yt-dlp_*`).
pub fn validate_ytdlp_executable(exe: &Path) -> Result<(), CoreError> {
    validate_ytdlp_path_syntax(exe)?;

    // Resolve symlinks / Windows reparse points on existing entries so a link named `yt-dlp.exe`
    // pointing to `cmd.exe` or a `.bat` wrapper is rejected before spawning.
    if std::fs::symlink_metadata(exe).is_ok() {
        let canonical = std::fs::canonicalize(exe).map_err(|e| {
            CoreError::InvalidUrl(format!(
                "failed to resolve yt-dlp executable '{}': {e}",
                exe.display()
            ))
        })?;
        validate_ytdlp_path_syntax(&canonical)?;
    }

    Ok(())
}

/// Validates a user-configured `AppSettings.ytdlp_path` (either an absolute directory containing
/// `yt-dlp.exe` or an absolute path to a `yt-dlp*.exe` native binary).
pub fn validate_configured_ytdlp_path(raw: &str) -> Result<Option<PathBuf>, CoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.contains('\0') {
        return Err(CoreError::InvalidUrl(
            "ytdlp_path contains invalid NUL byte".to_string(),
        ));
    }
    let p = PathBuf::from(trimmed);
    if !p.is_absolute() {
        return Err(CoreError::InvalidUrl(
            "ytdlp_path must be an absolute path".to_string(),
        ));
    }
    let exe_name = if cfg!(windows) {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    };
    let candidate = if p.is_dir() { p.join(exe_name) } else { p };
    validate_ytdlp_executable(&candidate)?;
    Ok(Some(candidate))
}

/// Verifies that an existing `yt-dlp` binary responds cleanly to `--version` inside a Windows
/// Job Object with `CREATE_NO_WINDOW | CREATE_SUSPENDED`, returning the trimmed version string.
pub async fn verify_ytdlp_binary(bin: &Path) -> Result<String, CoreError> {
    validate_ytdlp_executable(bin)?;
    let mut cmd = Command::new(bin);
    cmd.args(["--ignore-config", "--version"])
        .current_dir(std::env::temp_dir())
        .env("PYTHONUTF8", "1")
        .env("PYTHONIOENCODING", "utf-8")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let (child, job_guard) = spawn_in_kill_on_close_job(&mut cmd).map_err(|e| {
        CoreError::InvalidUrl(format!("failed to execute yt-dlp at {}: {e}", bin.display()))
    })?;
    let (status, stdout_bytes, _stderr) =
        read_bounded_child_output(child, job_guard, 4096, 4096, Duration::from_secs(6))
            .await
            .map_err(|e| CoreError::InvalidUrl(e.to_string()))?;

    if !status.success() {
        return Err(CoreError::InvalidUrl(format!(
            "configured yt-dlp binary exited with status {}",
            status.code().unwrap_or(-1)
        )));
    }
    let version = String::from_utf8_lossy(&stdout_bytes)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if version.is_empty() || version.len() > 64 {
        return Err(CoreError::InvalidUrl(
            "configured binary returned invalid yt-dlp --version output".to_string(),
        ));
    }
    Ok(version)
}

fn run_bounded_sync_version_probe(
    cmd: &mut std::process::Command,
    timeout: Duration,
) -> Option<String> {
    use std::io::Read;

    cmd.current_dir(std::env::temp_dir())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
    }

    let mut child = cmd.spawn().ok()?;
    #[cfg(windows)]
    let _job = {
        let Some(job) = crate::media::ffmpeg::assign_std_child_to_kill_on_close_job(&child) else {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        };
        if crate::media::ffmpeg::resume_process_threads(child.id()).is_err() {
            let _ = child.kill();
            drop(job);
            let _ = child.wait();
            return None;
        }
        job
    };

    let stdout_pipe = child.stdout.take()?;
    let reader_handle = std::thread::spawn(move || -> Vec<u8> {
        let mut buf = Vec::new();
        let _ = stdout_pipe.take(4096).read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    #[cfg(windows)]
                    drop(_job);
                    let _ = reader_handle.join();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let stdout_bytes = reader_handle.join().ok()?;
    if !status.success() {
        return None;
    }
    let version = String::from_utf8_lossy(&stdout_bytes)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if version.is_empty() || version.len() > 64 {
        None
    } else {
        Some(version)
    }
}

/// Synchronous version probe for fast engine startup caching.
pub fn probe_ytdlp_version_sync(bin: &Path) -> Option<String> {
    validate_ytdlp_executable(bin).ok()?;
    let mut cmd = std::process::Command::new(bin);
    cmd.args(["--ignore-config", "--version"]);
    run_bounded_sync_version_probe(&mut cmd, Duration::from_secs(6))
}

/// Resolves `yt-dlp` binary path and source in strict priority:
/// 1. Explicit user-configured path (`AppSettings.ytdlp_path`)
/// 2. Managed directory (`%LOCALAPPDATA%\Zing\bin\yt-dlp.exe`)
/// 3. System `PATH` (absolute entries only)
pub fn resolve_ytdlp_binary_in(
    configured_path: Option<&str>,
    managed_dir: Option<&Path>,
) -> Option<(PathBuf, MediaToolSource)> {
    let path_env = std::env::var_os("PATH");
    resolve_ytdlp_binary_in_with_path(configured_path, managed_dir, path_env.as_deref())
}

fn resolve_ytdlp_binary_in_with_path(
    configured_path: Option<&str>,
    managed_dir: Option<&Path>,
    path_env: Option<&std::ffi::OsStr>,
) -> Option<(PathBuf, MediaToolSource)> {
    let exe_name = if cfg!(windows) {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    };

    if let Some(cfg) = configured_path {
        let trimmed = cfg.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_absolute() {
                let candidate = if p.is_dir() { p.join(exe_name) } else { p };
                if candidate.is_file() && validate_ytdlp_executable(&candidate).is_ok() {
                    return Some((candidate, MediaToolSource::Custom));
                }
            }
        }
    }

    let managed_root = managed_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(default_managed_tools_dir);
    let managed = managed_ytdlp_path(&managed_root);
    if managed.is_file() && validate_ytdlp_executable(&managed).is_ok() {
        return Some((managed, MediaToolSource::Managed));
    }

    if let Some(paths) = path_env {
        for dir in std::env::split_paths(paths) {
            if !dir.is_absolute() {
                continue;
            }
            let candidate = dir.join(exe_name);
            if candidate.is_file() && validate_ytdlp_executable(&candidate).is_ok() {
                return Some((candidate, MediaToolSource::Path));
            }
        }
    }

    None
}

/// Resolves `yt-dlp` binary path: configured path -> managed `%LOCALAPPDATA%\Zing\bin\` -> `PATH`.
pub fn resolve_ytdlp_binary(configured_path: Option<&str>) -> Option<PathBuf> {
    resolve_ytdlp_binary_in(configured_path, None).map(|(p, _)| p)
}

/// Returns `true` when `raw_url` points to a known custom-MSE / video platform watch or media
/// page (YouTube, YouTube Music, SoundCloud, Bilibili, Vimeo, Twitch VOD/clip, TikTok, etc.)
/// that should be routed through `yt-dlp` rather than raw HTTP download.
///
/// Explicitly returns `false` for direct media/archive files (`.mp4`, `.m3u8`, `.mpd`, `.zip`,
/// etc.) and raw `googlevideo.com/videoplayback` MSE chunks.
pub fn is_ytdlp_extractor_url(raw_url: &str) -> bool {
    let Ok(parsed) = Url::parse(raw_url.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let path = parsed.path().to_ascii_lowercase();

    // Never hijack googlevideo MSE chunks or direct downloadable file extensions.
    if host.ends_with("googlevideo.com") {
        return false;
    }
    if let Some(ext) = path.rsplit_once('.').map(|(_, e)| e)
        && matches!(
            ext,
            "m3u8"
                | "mpd"
                | "mp4"
                | "mkv"
                | "webm"
                | "mp3"
                | "m4a"
                | "zip"
                | "7z"
                | "rar"
                | "exe"
                | "msi"
                | "pdf"
                | "iso"
                | "png"
                | "jpg"
                | "jpeg"
                | "webp"
                | "ts"
                | "m4s"
        )
    {
        return false;
    }

    // YouTube / YouTube Music / Shorts / Live / Playlists
    if host == "youtu.be" || host == "www.youtu.be" {
        return path.len() > 1;
    }
    if host == "youtube.com"
        || host.ends_with(".youtube.com")
        || host == "youtube-nocookie.com"
        || host.ends_with(".youtube-nocookie.com")
    {
        return path.starts_with("/watch")
            || path.starts_with("/shorts/")
            || path.starts_with("/live/")
            || path.starts_with("/embed/")
            || path.starts_with("/playlist");
    }

    // SoundCloud tracks & playlists
    if host == "soundcloud.com" || host.ends_with(".soundcloud.com") {
        let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        if segs.len() < 2 {
            return false;
        }
        return !matches!(
            segs[0],
            "discover" | "stream" | "search" | "you" | "charts" | "upload"
        );
    }

    // Bilibili videos & short links
    if host == "b23.tv" {
        return path.len() > 1;
    }
    if host == "bilibili.com" || host.ends_with(".bilibili.com") {
        return path.starts_with("/video/") || path.starts_with("/bangumi/play/");
    }

    // Vimeo
    if host == "vimeo.com" || host.ends_with(".vimeo.com") {
        let trimmed = path.trim_start_matches('/');
        let num_seg = trimmed.strip_prefix("video/").unwrap_or(trimmed);
        let first = num_seg.split('/').next().unwrap_or("");
        return !first.is_empty() && first.chars().all(|c| c.is_ascii_digit());
    }

    // Twitch VODs & clips
    if host == "clips.twitch.tv" {
        return path.len() > 1;
    }
    if host == "twitch.tv" || host.ends_with(".twitch.tv") {
        return path.starts_with("/videos/") || path.contains("/clip/");
    }

    // Dailymotion / TikTok / Rumble / Odysee / X-Twitter video status
    if host == "dai.ly" {
        return path.len() > 1;
    }
    if (host == "dailymotion.com" || host.ends_with(".dailymotion.com"))
        && path.starts_with("/video/")
    {
        return true;
    }
    if (host == "tiktok.com" || host.ends_with(".tiktok.com")) && path.contains("/video/") {
        return true;
    }
    if (host == "x.com" || host.ends_with(".x.com") || host == "twitter.com" || host.ends_with(".twitter.com"))
        && path.contains("/status/")
    {
        return true;
    }
    if (host == "rumble.com" || host.ends_with(".rumble.com")) && path.starts_with("/v") {
        return true;
    }
    if host == "odysee.com" || host.ends_with(".odysee.com") {
        let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        return segs.len() >= 2;
    }

    // Instagram Reels, Posts, IGTV, Stories
    if is_instagram_host(&host) {
        return extract_instagram_shortcode_from_url(&parsed).is_some();
    }

    // Google Drive / Docs file viewer & preview pages (excluding folders, docs/sheets/slides, and /uc direct downloads)
    if host == "drive.google.com" || host == "docs.google.com" {
        return is_google_drive_file_url(&parsed, &host, &path);
    }

    false
}

fn is_instagram_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    lower == "instagram.com" || lower.ends_with(".instagram.com") || lower == "instagr.am"
}

fn extract_instagram_shortcode_from_url(parsed: &Url) -> Option<String> {
    let host = parsed.host_str()?;
    if !is_instagram_host(host) {
        return None;
    }
    let segs: Vec<&str> = parsed.path().split('/').filter(|s| !s.is_empty()).collect();
    if segs.len() < 2 {
        return None;
    }
    let first = segs[0].to_ascii_lowercase();
    if matches!(first.as_str(), "reel" | "p" | "tv") {
        return Some(segs[1].to_string());
    }
    if first == "reels" && !segs[1].eq_ignore_ascii_case("audio") {
        return Some(segs[1].to_string());
    }
    if first == "stories" && segs.len() >= 3 {
        return Some(segs[2].to_string());
    }
    if segs.len() >= 3 {
        let second = segs[1].to_ascii_lowercase();
        if matches!(second.as_str(), "reel" | "p" | "tv")
            || (second == "reels" && !segs[2].eq_ignore_ascii_case("audio"))
        {
            return Some(segs[2].to_string());
        }
    }
    None
}

fn is_valid_gdrive_id(id: &str) -> bool {
    id.len() >= 10
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_google_drive_file_url(parsed: &Url, host: &str, lower_path: &str) -> bool {
    let segs: Vec<&str> = lower_path.split('/').filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        return false;
    }

    // Strip optional multi-account `/u/<idx>/` or workspace `/a/<domain>/` prefix.
    let tail = if segs.len() >= 2 && segs[0] == "u" && segs[1].bytes().all(|b| b.is_ascii_digit())
    {
        &segs[2..]
    } else if segs.len() >= 2 && segs[0] == "a" && !segs[1].is_empty() {
        &segs[2..]
    } else {
        &segs[..]
    };

    // Match `/file/d/<id>[/view|/preview|/edit]`
    if tail.len() >= 3
        && tail[0] == "file"
        && tail[1] == "d"
        && is_valid_gdrive_id(tail[2])
        && (tail.len() == 3 || matches!(tail[3], "view" | "preview" | "edit"))
    {
        return true;
    }

    // Match `drive.google.com/open?id=<id>` (keeping `/uc?export=download` on direct HTTP)
    if host == "drive.google.com" && tail == ["open"] {
        return parsed
            .query_pairs()
            .any(|(k, v)| k == "id" && is_valid_gdrive_id(v.trim()));
    }

    false
}

/// Returns `true` when `raw_url` looks like a playlist or channel video listing URL.
pub fn is_ytdlp_playlist_url(raw_url: &str) -> bool {
    let Ok(parsed) = Url::parse(raw_url.trim()) else {
        return false;
    };
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let path = parsed.path().to_ascii_lowercase();
    let has_list_param = parsed
        .query_pairs()
        .any(|(k, v)| k == "list" && !v.trim().is_empty());

    if host == "youtube.com" || host.ends_with(".youtube.com") {
        if path.starts_with("/playlist") && has_list_param {
            return true;
        }
        if has_list_param && !path.starts_with("/watch") {
            return true;
        }
        if (path.starts_with("/@") || path.starts_with("/channel/") || path.starts_with("/c/"))
            && (path.ends_with("/videos")
                || path.ends_with("/shorts")
                || path.ends_with("/streams")
                || path.ends_with("/playlists"))
        {
            return true;
        }
    }
    if (host == "soundcloud.com" || host.ends_with(".soundcloud.com")) && path.contains("/sets/") {
        return true;
    }
    false
}

/// Returns a per-user private directory (`%LOCALAPPDATA%\Zing\tmp` on Windows) for short-lived
/// sensitive files such as Netscape cookie files so cookies are never placed in user download
/// folders (which may be Public, SMB, removable, or cloud-synced).
pub fn private_cookie_temp_dir() -> PathBuf {
    #[cfg(windows)]
    if let Ok(local) = std::env::var("LOCALAPPDATA")
        && !local.trim().is_empty()
    {
        return PathBuf::from(local).join("Zing").join("tmp");
    }
    std::env::temp_dir().join("zing-private")
}

/// Formats a directory path for `yt-dlp -P` using an explicit `home:` prefix and escaping `%`
/// as `%%` so `yt-dlp` cannot interpret `%(...)s` templates or `[TYPE:]` prefixes in `save_dir`.
pub fn format_ytdlp_home_path_arg(dir: &Path) -> String {
    let raw = dir.to_string_lossy();
    format!("home:{}", raw.replace('%', "%%"))
}

/// Creates a new file with an owner-only protected Win32 DACL (`SYSTEM` + current user SID,
/// inheritance disabled) from the instant of creation (zero TOCTOU window).
#[cfg(windows)]
fn create_restricted_file(path: &Path) -> Result<std::fs::File, CoreError> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{
        GENERIC_WRITE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows_sys::Win32::Storage::FileSystem::{
        CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_TEMPORARY,
    };

    let sid = zing_ipc::current_user_sid();
    if !sid.starts_with("S-1-") {
        return Err(CoreError::Internal(
            "failed to resolve Windows user SID for restricted cookie file ACL".to_string(),
        ));
    }

    let sddl = format!("D:P(A;;GA;;;SY)(A;;GA;;;{sid})");
    let sddl_w: Vec<u16> = OsStr::new(&sddl).encode_wide().chain(Some(0)).collect();
    let path_w: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();

    // SAFETY: `sddl_w` and `path_w` are valid null-terminated UTF-16 strings; `sd` is allocated
    // by Windows and freed immediately after `CreateFileW` via `LocalFree`. On success, the
    // returned Win32 handle is uniquely owned by the returned `std::fs::File`.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_w.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            std::ptr::null_mut(),
        ) == 0
            || sd.is_null()
        {
            return Err(CoreError::Io(std::io::Error::last_os_error()));
        }

        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };

        // Do NOT set `FILE_ATTRIBUTE_HIDDEN`: on Windows, Python/`yt-dlp`'s `save_cookies()`
        // re-opens the cookie file with `open(path, "w")` (`CREATE_ALWAYS` + `FILE_ATTRIBUTE_NORMAL`),
        // which fails with `ERROR_ACCESS_DENIED` (`PermissionError: [Errno 13]`) on hidden files.
        let handle = CreateFileW(
            path_w.as_ptr(),
            GENERIC_WRITE,
            0, // Exclusive while writing cookies
            &sa,
            CREATE_NEW,
            FILE_ATTRIBUTE_TEMPORARY,
            std::ptr::null_mut(),
        );
        let os_err = std::io::Error::last_os_error();
        LocalFree(sd as HLOCAL);

        if handle == INVALID_HANDLE_VALUE {
            return Err(CoreError::Io(os_err));
        }

        Ok(std::fs::File::from_raw_handle(handle as _))
    }
}

#[cfg(not(windows))]
fn create_restricted_file(path: &Path) -> Result<std::fs::File, CoreError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        return Ok(OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?);
    }
    #[cfg(not(unix))]
    {
        Ok(OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?)
    }
}

/// RAII temporary Netscape cookie file created with restricted owner-only permissions that
/// overwrites its contents with zeroes and deletes itself immediately upon `Drop` (on success,
/// pause, cancellation, error, or panic).
pub struct TempCookieFile {
    path: PathBuf,
}

impl TempCookieFile {
    /// Creates a Netscape-format cookie file inside `dir` containing `cookies` with an explicit
    /// owner-only Win32 DACL (`D:P(A;;GA;;;SY)(A;;GA;;;{sid})`). Returns `Ok(None)` if empty.
    pub fn create(dir: &Path, cookies: &[CookieSpec]) -> Result<Option<Self>, CoreError> {
        if cookies.is_empty() {
            return Ok(None);
        }
        let eff_dir = to_windows_extended_path(dir);
        std::fs::create_dir_all(&eff_dir)?;
        let path = dir.join(format!(".zing_cookies_{}.txt", uuid::Uuid::now_v7()));
        let eff_path = to_windows_extended_path(&path);

        let mut buf = zeroize::Zeroizing::new(String::from("# Netscape HTTP Cookie File\n"));
        for c in cookies {
            // Strip tabs/newlines to prevent Netscape record injection
            let clean = |s: &str| zeroize::Zeroizing::new(s.replace(['\r', '\n', '\t'], ""));
            let raw_domain = clean(&c.domain);
            if raw_domain.is_empty() {
                continue;
            }
            let name = clean(&c.name);
            let is_host_only = c.host_only || name.starts_with("__Host-");
            let domain = if is_host_only {
                zeroize::Zeroizing::new(raw_domain.trim_start_matches('.').to_string())
            } else {
                raw_domain
            };
            if domain.is_empty() {
                continue;
            }
            let include_subdomains = if !is_host_only && domain.starts_with('.') {
                "TRUE"
            } else {
                "FALSE"
            };
            let cookie_path = clean(&c.path);
            let effective_path = if cookie_path.is_empty() {
                "/"
            } else {
                cookie_path.as_str()
            };
            let secure = if c.secure { "TRUE" } else { "FALSE" };
            let expires_secs = c
                .expires_at_ms
                .map(|ms| (ms / 1000).max(0))
                .unwrap_or(0);
            let value = clean(&c.value);
            if name.is_empty() {
                continue;
            }
            use std::fmt::Write as _;
            let _ = writeln!(
                *buf,
                "{}\t{include_subdomains}\t{effective_path}\t{secure}\t{expires_secs}\t{}\t{}",
                domain.as_str(),
                name.as_str(),
                value.as_str()
            );
        }

        let mut file = create_restricted_file(&eff_path)?;
        file.write_all(buf.as_bytes())?;
        file.sync_data()?;
        drop(file);

        Ok(Some(Self { path }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempCookieFile {
    fn drop(&mut self) {
        zero_overwrite_and_remove_file(&self.path, 6);
    }
}

/// Startup sweep that zero-overwrites and deletes any stale `.zing_cookies_*.txt` or
/// `.zing_info_*.json` files left in `dir` after a previous crash or `panic = "abort"`.
pub fn cleanup_stale_temp_files_in(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(to_windows_extended_path(dir)) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        let is_cookie_tmp = name.starts_with(".zing_cookies_") && name.ends_with(".txt");
        let is_info_tmp = name.starts_with(".zing_info_") && name.ends_with(".json");
        if !is_cookie_tmp && !is_info_tmp {
            continue;
        }
        zero_overwrite_and_remove_file(&p, 2);
    }
}

/// Startup sweep that zero-overwrites and deletes any stale `.zing_cookies_*.txt` or
/// `.zing_info_*.json` files left in the private cookie temp dir after a previous crash or `panic = "abort"`.
pub fn cleanup_stale_temp_cookie_files() {
    cleanup_stale_temp_files_in(&private_cookie_temp_dir());
}

fn validate_http_target_url(raw_url: &str) -> Result<Url, CoreError> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return Err(CoreError::InvalidUrl(
            "target URL must start with http:// or https://".to_string(),
        ));
    }
    let parsed = Url::parse(trimmed)
        .map_err(|e| CoreError::InvalidUrl(sanitize_error_text(&e.to_string())))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(CoreError::InvalidUrl(format!(
            "yt-dlp extractor only supports http:// and https:// URLs, got '{}'",
            parsed.scheme()
        )));
    }
    Ok(parsed)
}

fn format_ytdlp_proxy_arg(proxy: &ProxyConfig) -> Result<Option<String>, CoreError> {
    let scheme = match proxy.kind {
        ProxyKind::None => return Ok(Some(String::new())),
        ProxyKind::System => return Ok(None),
        ProxyKind::Http => "http",
        ProxyKind::Https => "https",
        ProxyKind::Socks4 => "socks4",
        ProxyKind::Socks5 => "socks5h",
    };
    if proxy.port == 0 {
        return Err(CoreError::Proxy("proxy port must be non-zero".to_string()));
    }
    let host = validate_proxy_host(&proxy.host)?;
    let uri = match (&proxy.username, &proxy.password) {
        (Some(u), Some(p)) if !u.is_empty() => format!(
            "{scheme}://{}:{}@{host}:{}",
            percent_encode_userinfo(u),
            percent_encode_userinfo(p),
            proxy.port
        ),
        (Some(u), None) if !u.is_empty() => {
            format!("{scheme}://{}@{host}:{}", percent_encode_userinfo(u), proxy.port)
        }
        _ => format!("{scheme}://{host}:{}", proxy.port),
    };
    Ok(Some(uri))
}

fn resolve_executable_on_path_or_bin(stem: &str) -> Option<PathBuf> {
    let exe_name = if cfg!(windows) {
        format!("{stem}.exe")
    } else {
        stem.to_string()
    };
    if let Ok(current_exe) = std::env::current_exe()
        && let Some(dir) = current_exe.parent()
    {
        for candidate in [dir.join(&exe_name), dir.join("bin").join(&exe_name)] {
            if candidate.is_absolute() && candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            if !dir.is_absolute() {
                continue;
            }
            let candidate = dir.join(&exe_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Computes the `--js-runtimes` argument for `yt-dlp`, checking custom, managed, bundled
/// (`<resource_dir>\tools\qjs.exe`, `<exe_dir>\tools\qjs.exe`), and `PATH`.
/// If QuickJS is missing, falls back to `deno` (if present on `PATH`/bin) -> `node` -> `bun`.
pub fn detect_ytdlp_js_runtime_arg_with_resources(
    quickjs_path_cfg: Option<&str>,
    managed_dir: Option<&Path>,
    resource_dir: Option<&Path>,
) -> Option<String> {
    if let Some((qjs_bin, _)) =
        resolve_quickjs_binary_with_resources(quickjs_path_cfg, managed_dir, resource_dir)
    {
        return Some(format!("quickjs:{}", qjs_bin.display()));
    }
    for stem in ["deno", "node", "bun"] {
        if let Some(bin) = resolve_executable_on_path_or_bin(stem) {
            return Some(format!("{stem}:{}", bin.display()));
        }
    }
    None
}

/// Computes the `--js-runtimes` argument for `yt-dlp` without an explicit `resource_dir`.
pub fn detect_ytdlp_js_runtime_arg_for(
    quickjs_path_cfg: Option<&str>,
    managed_dir: Option<&Path>,
) -> Option<String> {
    detect_ytdlp_js_runtime_arg_with_resources(quickjs_path_cfg, managed_dir, None)
}

/// Detects the default `--js-runtimes` argument using default managed dir, exe dir, and `PATH`.
pub fn detect_ytdlp_js_runtime_arg() -> Option<String> {
    detect_ytdlp_js_runtime_arg_with_resources(None, None, None)
}

fn apply_common_ytdlp_args(
    cmd: &mut Command,
    headers: &HashMap<String, String>,
    proxy: Option<&ProxyConfig>,
    cookie_file: Option<&TempCookieFile>,
    ephemeral_session: bool,
    quickjs_path_cfg: Option<&str>,
    managed_dir: Option<&Path>,
    resource_dir: Option<&Path>,
) -> Result<(), CoreError> {
    // Force UTF-8 and unbuffered stdout/stderr on Windows so non-ASCII paths never emit OEM/ANSI
    // bytes and piped progress lines flush immediately.
    cmd.env("PYTHONUTF8", "1")
        .env("PYTHONIOENCODING", "utf-8")
        .env("PYTHONUNBUFFERED", "1");

    if ephemeral_session {
        cmd.arg("--no-cache-dir");
    }

    if let Some(js_rt) =
        detect_ytdlp_js_runtime_arg_with_resources(quickjs_path_cfg, managed_dir, resource_dir)
    {
        cmd.arg("--js-runtimes").arg(js_rt);
    }

    if let Some(p) = proxy
        && let Some(proxy_uri) = format_ytdlp_proxy_arg(p)?
    {
        let has_creds = p.kind != ProxyKind::None
            && (p.username.as_deref().is_some_and(|u| !u.is_empty())
                || p.password.as_deref().is_some_and(|pw| !pw.is_empty()));
        if has_creds {
            // Keep authenticated proxy credentials out of process argv (visible to Task Manager,
            // WMI, and Sysmon); yt-dlp honors HTTP_PROXY / HTTPS_PROXY / ALL_PROXY env vars.
            cmd.env("HTTP_PROXY", &proxy_uri)
                .env("HTTPS_PROXY", &proxy_uri)
                .env("ALL_PROXY", &proxy_uri);
        } else {
            cmd.arg("--proxy").arg(proxy_uri);
        }
    }

    for (k, v) in headers {
        let lower = k.to_ascii_lowercase();
        // Forward only safe presentation headers; cookies travel via TempCookieFile.
        if matches!(
            lower.as_str(),
            "referer" | "origin" | "user-agent" | "accept-language"
        ) && !v.contains(['\r', '\n', '\0'])
        {
            cmd.arg("--add-header").arg(format!("{k}:{v}"));
        }
    }

    if let Some(cf) = cookie_file {
        cmd.arg("--cookies").arg(cf.path());
    }

    Ok(())
}

/// Concurrently reads bounded `stdout` (strictly capped at `max_stdout` bytes before buffering
/// unbounded memory) and rolling-tail `stderr` from a spawned `yt-dlp` child process with a
/// timeout and guaranteed Job Object teardown on overflow or timeout.
async fn read_bounded_child_output(
    child: Child,
    job_guard: Option<JobObjectGuard>,
    max_stdout: usize,
    max_stderr: usize,
    timeout: Duration,
) -> Result<(std::process::ExitStatus, Vec<u8>, String), CoreError> {
    wait_with_bounded_output(child, job_guard, max_stdout, max_stderr, timeout, "yt-dlp").await
}

fn stderr_indicates_js_runtime_issue(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("javascript runtime")
        || lower.contains("js runtime")
        || lower.contains("n challenge")
        || lower.contains("yt-dlp-ejs")
        || lower.contains("ejs")
}

fn stderr_indicates_drm(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("drm protected")
        || lower.contains("has drm")
        || lower.contains("widevine")
        || lower.contains("playready")
        || lower.contains("fairplay")
        || lower.contains("known to be drm")
}

/// Runs `yt-dlp --ignore-config --dump-single-json --no-playlist --skip-download` and maps
/// formats, subtitles, duration, thumbnail, and DRM markers into `MediaManifestSummary`.
#[allow(clippy::too_many_arguments)]
pub async fn extract_ytdlp_manifest(
    ytdlp_bin: &Path,
    raw_url: &str,
    title_hint: Option<&str>,
    proxy: Option<&ProxyConfig>,
    headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    scratch_parent: &Path,
    ephemeral_session: bool,
    quickjs_path_cfg: Option<&str>,
    managed_dir: Option<&Path>,
    resource_dir: Option<&Path>,
) -> Result<MediaManifestSummary, CoreError> {
    validate_ytdlp_executable(ytdlp_bin)?;
    let parsed_url = validate_http_target_url(raw_url)?;
    let safe_url = redact_url_userinfo(parsed_url.as_str());

    let _cookie_guard = TempCookieFile::create(scratch_parent, cookies)?;

    let mut cmd = Command::new(ytdlp_bin);
    cmd.args([
        "--ignore-config",
        "--dump-single-json",
        "--no-playlist",
        "--skip-download",
    ]);
    cmd.current_dir(std::env::temp_dir());
    apply_common_ytdlp_args(
        &mut cmd,
        headers,
        proxy,
        _cookie_guard.as_ref(),
        ephemeral_session,
        quickjs_path_cfg,
        managed_dir,
        resource_dir,
    )?;
    // Mandatory `--` separator prevents argument injection from hostile URLs.
    cmd.arg("--").arg(parsed_url.as_str());
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let (child, job_guard) = spawn_in_kill_on_close_job(&mut cmd).map_err(|e| {
        CoreError::Media(format!(
            "failed to spawn yt-dlp at {}: {e}",
            ytdlp_bin.display()
        ))
    })?;

    let (status, stdout_bytes, stderr_str) = read_bounded_child_output(
        child,
        job_guard,
        MAX_YTDLP_JSON_BYTES,
        MAX_YTDLP_STDERR_BYTES,
        Duration::from_secs(45),
    )
    .await?;

    if !status.success() {
        if stderr_indicates_drm(&stderr_str) {
            return Ok(MediaManifestSummary {
                stream_key: compute_stream_key(&safe_url),
                stream_type: MediaStreamKind::Extractor,
                manifest_url: safe_url,
                title: title_hint.unwrap_or("DRM Protected Media").to_string(),
                thumbnail: None,
                duration_seconds: None,
                is_live: false,
                drm_protected: true,
                drm_system: Some("DRM".to_string()),
                aes_128_encrypted: false,
                video_variants: Vec::new(),
                audio_tracks: Vec::new(),
                subtitle_tracks: Vec::new(),
            });
        }
        let js_hint = if stderr_indicates_js_runtime_issue(&stderr_str) {
            " (Hint: install QuickJS or Deno/Node.js + yt-dlp-ejs for YouTube JS challenge solving)"
        } else {
            ""
        };
        return Err(CoreError::Media(format!(
            "yt-dlp metadata extraction failed (exit {}): {}{js_hint}",
            status.code().unwrap_or(-1),
            sanitize_error_text(stderr_str.trim())
        )));
    }

    let raw: YtDlpManifestRaw = serde_json::from_slice(&stdout_bytes)
        .map_err(|e| CoreError::Media(format!("invalid JSON from yt-dlp: {e}")))?;

    // Cache only real extractor payloads (containing `webpage_url` and direct HTTP stream URLs)
    // and skip caching during ephemeral sessions so `--load-info-json` avoids a duplicate extract.
    let cacheable = !ephemeral_session && is_cacheable_ytdlp_manifest(&raw, stdout_bytes.len());
    let summary = parse_ytdlp_manifest_raw(raw, &safe_url, title_hint)?;
    if cacheable {
        let key = ytdlp_info_cache_key(parsed_url.as_str(), proxy, headers, cookies);
        cache_ytdlp_info_json(key, stdout_bytes);
    } else {
        drop(stdout_bytes);
    }
    if !summary.drm_protected
        && summary.video_variants.is_empty()
        && summary.audio_tracks.is_empty()
        && stderr_indicates_js_runtime_issue(&stderr_str)
    {
        return Err(CoreError::Media(
            "yt-dlp returned no downloadable formats because no supported JavaScript runtime was found (install QuickJS or Deno/Node.js + yt-dlp-ejs)".to_string(),
        ));
    }
    Ok(summary)
}

const COMMON_AUTO_LANGS: &[&str] = &[
    "en", "en-orig", "es", "fr", "de", "ja", "ko", "zh", "zh-Hans", "ar", "ur", "hi", "pt", "ru",
];

fn de_opt_string<'de, D>(de: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OptStrVisitor;
    impl<'de> Visitor<'de> for OptStrVisitor {
        type Value = Option<String>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("optional string")
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }
        fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
            Ok(Some(v))
        }
        fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(None)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(None)
        }
    }
    de.deserialize_any(OptStrVisitor)
}

fn de_opt_f64<'de, D>(de: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OptF64Visitor;
    impl<'de> Visitor<'de> for OptF64Visitor {
        type Value = Option<f64>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("optional f64")
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
            Ok(Some(v as f64))
        }
        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v as f64))
        }
        fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
            Ok(Some(v))
        }
        fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(None)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(None)
        }
    }
    de.deserialize_any(OptF64Visitor)
}

fn de_opt_u64<'de, D>(de: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OptU64Visitor;
    impl<'de> Visitor<'de> for OptU64Visitor {
        type Value = Option<u64>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("optional u64")
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v))
        }
        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
            Ok(u64::try_from(v).ok())
        }
        fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(None)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(None)
        }
    }
    de.deserialize_any(OptU64Visitor)
}

fn de_opt_bool<'de, D>(de: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OptBoolVisitor;
    impl<'de> Visitor<'de> for OptBoolVisitor {
        type Value = bool;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("optional bool")
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(false)
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(false)
        }
        fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
            Ok(v)
        }
        fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok(false)
        }
        fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok(false)
        }
        fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok(false)
        }
        fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
            Ok(false)
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(false)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(false)
        }
    }
    de.deserialize_any(OptBoolVisitor)
}

#[derive(Debug, Default, Deserialize)]
struct YtDlpSubtitleEntryRaw {
    #[serde(default, deserialize_with = "de_opt_string")]
    ext: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    name: Option<String>,
}

fn de_subtitle_map_inner<'de, D>(
    de: D,
    only_common_auto: bool,
) -> Result<HashMap<String, Vec<YtDlpSubtitleEntryRaw>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct SubMapVisitor {
        only_common_auto: bool,
    }
    impl<'de> Visitor<'de> for SubMapVisitor {
        type Value = HashMap<String, Vec<YtDlpSubtitleEntryRaw>>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("optional subtitle map")
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(HashMap::new())
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(HashMap::new())
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut out = HashMap::new();
            while let Some(lang) = map.next_key::<String>()? {
                if self.only_common_auto && !COMMON_AUTO_LANGS.contains(&lang.as_str()) {
                    let _ = map.next_value::<IgnoredAny>()?;
                    continue;
                }
                let entries = map
                    .next_value::<Option<Vec<YtDlpSubtitleEntryRaw>>>()?
                    .unwrap_or_default();
                out.insert(lang, entries);
            }
            Ok(out)
        }
    }
    de.deserialize_any(SubMapVisitor { only_common_auto })
}

fn de_manual_subtitles<'de, D>(
    de: D,
) -> Result<HashMap<String, Vec<YtDlpSubtitleEntryRaw>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    de_subtitle_map_inner(de, false)
}

fn de_filtered_auto_captions<'de, D>(
    de: D,
) -> Result<HashMap<String, Vec<YtDlpSubtitleEntryRaw>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    de_subtitle_map_inner(de, true)
}

fn de_opt_formats<'de, D>(de: D) -> Result<Vec<YtDlpFormatRaw>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<Vec<YtDlpFormatRaw>>::deserialize(de)?.unwrap_or_default())
}

#[derive(Debug, Default, Deserialize)]
struct YtDlpFormatRaw {
    #[serde(default, deserialize_with = "de_opt_bool")]
    has_drm: bool,
    #[serde(default, rename = "_has_drm", deserialize_with = "de_opt_bool")]
    _has_drm: bool,
    #[serde(default, deserialize_with = "de_opt_string")]
    format_id: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    vcodec: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    acodec: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    ext: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    protocol: Option<String>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    tbr: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    vbr: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    abr: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    filesize: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    filesize_approx: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    width: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    height: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    fps: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_string")]
    language: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    format_note: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct YtDlpManifestRaw {
    #[serde(default, deserialize_with = "de_opt_string")]
    id: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    webpage_url: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    extractor_key: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    title: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    description: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    uploader: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    uploader_id: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    thumbnail: Option<String>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    duration: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_bool")]
    is_live: bool,
    #[serde(default, rename = "_has_drm", deserialize_with = "de_opt_bool")]
    _has_drm: bool,
    #[serde(default, deserialize_with = "de_opt_formats")]
    formats: Vec<YtDlpFormatRaw>,
    #[serde(default, deserialize_with = "de_manual_subtitles")]
    subtitles: HashMap<String, Vec<YtDlpSubtitleEntryRaw>>,
    #[serde(default, deserialize_with = "de_filtered_auto_captions")]
    automatic_captions: HashMap<String, Vec<YtDlpSubtitleEntryRaw>>,
}

/// Typed streaming JSON slice parser converting `yt-dlp --dump-single-json` output directly into
/// `MediaManifestSummary` without building a full untyped `serde_json::Value` DOM tree.
pub fn parse_ytdlp_manifest_slice(
    bytes: &[u8],
    safe_url: &str,
    title_hint: Option<&str>,
) -> Result<MediaManifestSummary, CoreError> {
    let raw: YtDlpManifestRaw = serde_json::from_slice(bytes)
        .map_err(|e| CoreError::Media(format!("invalid JSON from yt-dlp: {e}")))?;
    parse_ytdlp_manifest_raw(raw, safe_url, title_hint)
}

fn is_cacheable_ytdlp_manifest(raw: &YtDlpManifestRaw, byte_len: usize) -> bool {
    byte_len <= YTDLP_INFO_CACHE_MAX_BYTES
        && raw
            .webpage_url
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        && raw.formats.iter().any(|f| {
            f.url
                .as_deref()
                .is_some_and(|u| u.starts_with("http://") || u.starts_with("https://"))
        })
}

fn is_direct_http_protocol(protocol: Option<&str>) -> bool {
    let Some(p) = protocol.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let lower = p.to_ascii_lowercase();
    matches!(lower.as_str(), "http" | "https" | "http_dash_segments")
}

/// Pure JSON parser converting `yt-dlp --dump-single-json` output into `MediaManifestSummary`.
pub fn parse_ytdlp_manifest_json(
    json: &Value,
    safe_url: &str,
    title_hint: Option<&str>,
) -> Result<MediaManifestSummary, CoreError> {
    let raw: YtDlpManifestRaw = serde_json::from_value(json.clone())
        .map_err(|e| CoreError::Media(format!("invalid JSON from yt-dlp: {e}")))?;
    parse_ytdlp_manifest_raw(raw, safe_url, title_hint)
}

fn is_url_token(tok: &str) -> bool {
    let lower = tok.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("www.")
}

fn is_generic_media_title(title: &str) -> bool {
    let t = title.trim();
    if t.is_empty() {
        return true;
    }
    let lower = t.to_ascii_lowercase();
    if matches!(lower.as_str(), "instagram" | "video" | "stream") {
        return true;
    }
    if lower.starts_with("instagram •")
        || lower.starts_with("instagram -")
        || lower.starts_with("instagram |")
        || lower.starts_with("instagram:")
        || lower.ends_with("• instagram")
        || lower.ends_with("• instagram photos and videos")
    {
        return true;
    }
    let first_two: Vec<&str> = lower.split_whitespace().take(2).collect();
    matches!(
        first_two.as_slice(),
        ["video" | "reel" | "post" | "story" | "photo", "by"]
    )
}

/// Formats a caption into a short, readable, Windows-safe title using the first `max_words`
/// words (capped at `max_chars` Unicode scalar values on a word boundary).
pub fn format_caption_title(
    raw_caption: &str,
    max_words: usize,
    max_chars: usize,
) -> Option<String> {
    if max_words == 0 || max_chars == 0 {
        return None;
    }
    let mut tokens: Vec<String> = raw_caption
        .split_whitespace()
        .filter(|tok| !tok.is_empty() && !is_url_token(tok))
        .map(ToString::to_string)
        .collect();
    if tokens.is_empty() {
        return None;
    }

    let has_non_hashtag = tokens.iter().any(|t| !t.starts_with('#'));
    if has_non_hashtag {
        while tokens.len() > 1 && tokens.last().is_some_and(|t| t.starts_with('#')) {
            tokens.pop();
        }
    } else {
        tokens = tokens
            .into_iter()
            .map(|t| t.trim_start_matches('#').to_string())
            .filter(|t| !t.is_empty())
            .collect();
    }
    if tokens.is_empty() {
        return None;
    }

    let mut chosen: Vec<String> = Vec::new();
    let mut current_chars = 0usize;
    for tok in tokens {
        if chosen.len() >= max_words {
            break;
        }
        let tok_chars = tok.chars().count();
        let next_chars = if chosen.is_empty() {
            tok_chars
        } else {
            current_chars + 1 + tok_chars
        };
        if next_chars > max_chars {
            if chosen.is_empty() {
                chosen.push(tok.chars().take(max_chars).collect());
            }
            break;
        }
        chosen.push(tok);
        current_chars = next_chars;
    }

    // Replace path separators before `sanitize_windows_filename` because it takes the last
    // path segment (for traversal defense), which would otherwise drop caption words before `/`.
    let joined = chosen.join(" ").replace(['/', '\\'], "_");
    let sanitized = sanitize_windows_filename(&joined).trim().to_string();
    if sanitized.is_empty()
        || sanitized
            .chars()
            .all(|c| c == '_' || c == '.' || c.is_whitespace())
    {
        return None;
    }
    Some(sanitized)
}

fn parse_ytdlp_manifest_raw(
    raw: YtDlpManifestRaw,
    safe_url: &str,
    title_hint: Option<&str>,
) -> Result<MediaManifestSummary, CoreError> {
    let is_instagram = raw
        .extractor_key
        .as_deref()
        .is_some_and(|k| k.to_ascii_lowercase().starts_with("instagram"))
        || raw
            .webpage_url
            .as_deref()
            .and_then(|u| Url::parse(u).ok())
            .and_then(|u| u.host_str().map(is_instagram_host))
            .unwrap_or(false)
        || Url::parse(safe_url)
            .ok()
            .and_then(|u| u.host_str().map(is_instagram_host))
            .unwrap_or(false);

    let raw_title = raw.title.as_deref().map(str::trim).unwrap_or("");
    let clean_hint = title_hint
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_generic_media_title(s))
        .and_then(|s| format_caption_title(s, 7, 60));

    let title = if is_instagram || is_generic_media_title(raw_title) {
        raw.description
            .as_deref()
            .and_then(|d| format_caption_title(d, 7, 60))
            .or(clean_hint)
            .or_else(|| {
                (!raw_title.is_empty() && !is_generic_media_title(raw_title))
                    .then(|| raw_title.to_string())
            })
            .unwrap_or_else(|| {
                let owner = raw
                    .uploader_id
                    .as_deref()
                    .or(raw.uploader.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(if is_instagram { "Instagram" } else { "video" });
                let shortcode = raw
                    .id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .or_else(|| {
                        raw.webpage_url
                            .as_deref()
                            .and_then(|u| Url::parse(u).ok())
                            .and_then(|u| extract_instagram_shortcode_from_url(&u))
                    })
                    .or_else(|| {
                        Url::parse(safe_url)
                            .ok()
                            .and_then(|u| extract_instagram_shortcode_from_url(&u))
                    });
                let fallback = match shortcode {
                    Some(sc) => format!("{owner} - {sc}"),
                    None => owner.to_string(),
                };
                let sanitized = sanitize_windows_filename(&fallback);
                if sanitized.is_empty() {
                    "video".to_string()
                } else {
                    sanitized
                }
            })
    } else {
        raw_title.to_string()
    };

    let thumbnail = raw
        .thumbnail
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let duration_seconds = raw.duration.filter(|d| d.is_finite() && *d > 0.0);
    let is_live = raw.is_live;
    let root_drm = raw._has_drm;

    let mut video_candidates: Vec<(MediaVideoVariant, bool, bool)> = Vec::new();
    let mut audio_candidates: Vec<(MediaAudioTrack, Option<u64>)> = Vec::new();
    let mut any_non_drm_format = false;
    let mut any_drm_format = root_drm;

    for fmt in &raw.formats {
        if fmt.has_drm || fmt._has_drm {
            any_drm_format = true;
            continue;
        }

        let Some(fmt_id) = fmt.format_id.as_deref() else {
            continue;
        };
        let vcodec = fmt.vcodec.as_deref().unwrap_or("none");
        let acodec = fmt.acodec.as_deref().unwrap_or("none");

        // Skip storyboard / image-only pseudo-formats
        let ext = fmt.ext.as_deref().unwrap_or("");
        if matches!(ext, "mhtml" | "jpg" | "jpeg" | "png" | "webp") {
            continue;
        }

        let tbr_kbps = fmt.tbr.or(fmt.vbr).or(fmt.abr).unwrap_or(0.0);
        let bandwidth_bps = (tbr_kbps.max(0.0) * 1000.0).round() as u64;
        let has_exact_filesize = fmt.filesize.is_some();
        let is_direct_http = is_direct_http_protocol(fmt.protocol.as_deref());

        let estimated_bytes = fmt.filesize.or(fmt.filesize_approx).or_else(|| {
            duration_seconds
                .filter(|_| bandwidth_bps > 0)
                .map(|dur| ((dur * bandwidth_bps as f64) / 8.0) as u64)
        });

        let has_video = vcodec != "none" && !vcodec.is_empty();
        let has_audio = acodec != "none" && !acodec.is_empty();

        if has_video {
            any_non_drm_format = true;
            let width = fmt.width.unwrap_or(0) as u32;
            let height = fmt.height.unwrap_or(0) as u32;
            let fps = fmt.fps.filter(|f| f.is_finite() && *f > 0.0);
            video_candidates.push((
                MediaVideoVariant {
                    variant_id: fmt_id.to_string(),
                    width,
                    height,
                    fps,
                    vcodec: vcodec.to_string(),
                    acodec: if has_audio {
                        Some(acodec.to_string())
                    } else {
                        None
                    },
                    bandwidth_bps,
                    estimated_bytes,
                },
                has_exact_filesize,
                is_direct_http,
            ));
        } else if has_audio {
            any_non_drm_format = true;
            let abr_kbps = fmt.abr.unwrap_or(tbr_kbps);
            let audio_bps = (abr_kbps.max(0.0) * 1000.0).round() as u64;
            let lang = fmt.language.as_deref().unwrap_or("und").to_string();
            let note = fmt.format_note.as_deref().unwrap_or("").trim();
            let label = if !note.is_empty() {
                format!("{note} ({ext}, {}k)", audio_bps / 1000)
            } else {
                format!("{ext} ({}k)", audio_bps / 1000)
            };
            let audio_est = fmt.filesize.or(fmt.filesize_approx).or_else(|| {
                duration_seconds
                    .filter(|_| audio_bps > 0)
                    .map(|dur| ((dur * audio_bps as f64) / 8.0) as u64)
            });
            audio_candidates.push((
                MediaAudioTrack {
                    track_id: fmt_id.to_string(),
                    language: lang,
                    label,
                    acodec: acodec.to_string(),
                    bandwidth_bps: audio_bps,
                },
                audio_est,
            ));
        }
    }

    // Sort video variants descending: resolution (height) -> fps -> direct-HTTP + exact filesize ->
    // exact filesize -> direct-HTTP -> bandwidth so m3u8 HLS streams do not displace exact HTTP
    // DASH/progressive formats at the same resolution/codec.
    video_candidates.sort_by(|a, b| {
        let a_fps = a.0.fps.map(|f| f.round() as u32).unwrap_or(0);
        let b_fps = b.0.fps.map(|f| f.round() as u32).unwrap_or(0);
        b.0.height
            .cmp(&a.0.height)
            .then_with(|| b_fps.cmp(&a_fps))
            .then_with(|| (b.2 && b.1).cmp(&(a.2 && a.1)))
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| b.0.bandwidth_bps.cmp(&a.0.bandwidth_bps))
    });
    let mut video_variants: Vec<MediaVideoVariant> =
        video_candidates.into_iter().map(|(v, _, _)| v).collect();

    // Deduplicate identical (height, fps_bucket, codec_family) keeping the preferred stream
    let mut seen_video = HashSet::new();
    video_variants.retain(|v| {
        let fps_key = v.fps.map(|f| f.round() as u32).unwrap_or(0);
        let codec_fam = v.vcodec.split('.').next().unwrap_or(&v.vcodec).to_string();
        seen_video.insert((v.height, fps_key, codec_fam))
    });

    // Sort audio tracks descending by bitrate
    audio_candidates.sort_by(|a, b| b.0.bandwidth_bps.cmp(&a.0.bandwidth_bps));
    let best_audio_bytes = audio_candidates.first().and_then(|(_, est)| *est).unwrap_or(0);
    let audio_tracks: Vec<MediaAudioTrack> =
        audio_candidates.into_iter().map(|(a, _)| a).collect();

    // Add best audio size estimate onto video-only variants so the user sees accurate final muxed size
    for v in &mut video_variants {
        if v.acodec.is_none()
            && let Some(vb) = v.estimated_bytes
        {
            v.estimated_bytes = Some(vb.saturating_add(best_audio_bytes));
        }
    }

    // Parse manual subtitles + curated automatic captions
    let mut subtitle_tracks: Vec<MediaSubtitleTrack> = Vec::new();
    let mut seen_sub_langs: HashSet<String> = HashSet::new();
    collect_subtitles(
        &raw.subtitles,
        false,
        &mut seen_sub_langs,
        &mut subtitle_tracks,
    );
    collect_subtitles(
        &raw.automatic_captions,
        true,
        &mut seen_sub_langs,
        &mut subtitle_tracks,
    );

    let drm_protected = root_drm || (any_drm_format && !any_non_drm_format);

    Ok(MediaManifestSummary {
        stream_key: compute_stream_key(safe_url),
        stream_type: MediaStreamKind::Extractor,
        manifest_url: safe_url.to_string(),
        title,
        thumbnail,
        duration_seconds,
        is_live,
        drm_protected,
        drm_system: if drm_protected {
            Some("DRM".to_string())
        } else {
            None
        },
        aes_128_encrypted: false,
        video_variants,
        audio_tracks,
        subtitle_tracks,
    })
}

fn collect_subtitles(
    map: &HashMap<String, Vec<YtDlpSubtitleEntryRaw>>,
    is_auto: bool,
    seen: &mut HashSet<String>,
    out: &mut Vec<MediaSubtitleTrack>,
) {
    for (lang, entries) in map {
        if is_auto && !COMMON_AUTO_LANGS.contains(&lang.as_str()) {
            continue;
        }
        if !seen.insert(lang.clone()) {
            continue;
        }
        let format = entries
            .iter()
            .filter_map(|e| e.ext.as_deref())
            .find(|ext| matches!(*ext, "vtt" | "ttml" | "srt"))
            .unwrap_or("vtt")
            .to_string();
        let label = entries
            .first()
            .and_then(|e| e.name.as_deref())
            .map(|n| {
                if is_auto {
                    format!("{n} (Auto)")
                } else {
                    n.to_string()
                }
            })
            .unwrap_or_else(|| {
                if is_auto {
                    format!("{lang} (Auto)")
                } else {
                    lang.clone()
                }
            });
        out.push(MediaSubtitleTrack {
            track_id: if is_auto {
                format!("auto:{lang}")
            } else {
                lang.clone()
            },
            language: lang.clone(),
            label,
            format,
        });
    }
    out.sort_by(|a, b| a.language.cmp(&b.language));
}

/// Runs `yt-dlp --flat-playlist --dump-single-json` to expand a YouTube playlist or channel
/// into selectable `PlaylistEntry` items.
#[allow(clippy::too_many_arguments)]
pub async fn extract_ytdlp_playlist(
    ytdlp_bin: &Path,
    raw_url: &str,
    proxy: Option<&ProxyConfig>,
    headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    scratch_parent: &Path,
    ephemeral_session: bool,
    quickjs_path_cfg: Option<&str>,
    managed_dir: Option<&Path>,
    resource_dir: Option<&Path>,
) -> Result<MediaPlaylistSummary, CoreError> {
    validate_ytdlp_executable(ytdlp_bin)?;
    let parsed_url = validate_http_target_url(raw_url)?;
    let safe_url = redact_url_userinfo(parsed_url.as_str());

    let _cookie_guard = TempCookieFile::create(scratch_parent, cookies)?;

    let mut cmd = Command::new(ytdlp_bin);
    cmd.args([
        "--ignore-config",
        "--flat-playlist",
        "--dump-single-json",
        "--skip-download",
        "--playlist-end",
        &MAX_PLAYLIST_ENTRIES.to_string(),
    ]);
    cmd.current_dir(std::env::temp_dir());
    apply_common_ytdlp_args(
        &mut cmd,
        headers,
        proxy,
        _cookie_guard.as_ref(),
        ephemeral_session,
        quickjs_path_cfg,
        managed_dir,
        resource_dir,
    )?;
    cmd.arg("--").arg(parsed_url.as_str());
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let (child, job_guard) = spawn_in_kill_on_close_job(&mut cmd).map_err(|e| {
        CoreError::Media(format!(
            "failed to spawn yt-dlp for playlist probe at {}: {e}",
            ytdlp_bin.display()
        ))
    })?;

    let (status, stdout_bytes, stderr_str) = read_bounded_child_output(
        child,
        job_guard,
        MAX_YTDLP_JSON_BYTES,
        MAX_YTDLP_STDERR_BYTES,
        Duration::from_secs(45),
    )
    .await?;

    if !status.success() {
        return Err(CoreError::Media(format!(
            "yt-dlp playlist probe failed (exit {}): {}",
            status.code().unwrap_or(-1),
            sanitize_error_text(stderr_str.trim())
        )));
    }

    let json: Value = serde_json::from_slice(&stdout_bytes)
        .map_err(|e| CoreError::Media(format!("invalid playlist JSON from yt-dlp: {e}")))?;

    parse_ytdlp_playlist_json(&json, &safe_url)
}

/// Pure JSON parser converting `yt-dlp --flat-playlist --dump-single-json` into `MediaPlaylistSummary`.
pub fn parse_ytdlp_playlist_json(
    json: &Value,
    safe_url: &str,
) -> Result<MediaPlaylistSummary, CoreError> {
    let title = json
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Playlist")
        .to_string();
    let uploader = json
        .get("uploader")
        .or_else(|| json.get("channel"))
        .and_then(Value::as_str)
        .map(ToString::to_string);

    let raw_entries = json
        .get("entries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut entries = Vec::with_capacity(raw_entries.len().min(MAX_PLAYLIST_ENTRIES));
    for (idx, item) in raw_entries.iter().take(MAX_PLAYLIST_ENTRIES).enumerate() {
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let entry_url = item
            .get("webpage_url")
            .or_else(|| item.get("url"))
            .and_then(Value::as_str)
            .map(|u| {
                if u.starts_with("http://") || u.starts_with("https://") {
                    u.to_string()
                } else if !id.is_empty() && safe_url.contains("youtube") {
                    format!("https://www.youtube.com/watch?v={id}")
                } else {
                    u.to_string()
                }
            })
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"));

        let Some(url) = entry_url else {
            continue;
        };

        let entry_title = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Untitled")
            .to_string();
        let duration_seconds = item
            .get("duration")
            .and_then(Value::as_f64)
            .filter(|d| d.is_finite() && *d > 0.0);
        let thumbnail = item
            .get("thumbnail")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .or_else(|| {
                item.get("thumbnails")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.last())
                    .and_then(|t| t.get("url"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            });
        let entry_uploader = item
            .get("uploader")
            .or_else(|| item.get("channel"))
            .and_then(Value::as_str)
            .map(ToString::to_string);

        entries.push(PlaylistEntry {
            index: (idx + 1) as u32,
            id,
            url,
            title: entry_title,
            duration_seconds,
            thumbnail,
            uploader: entry_uploader,
        });
    }

    Ok(MediaPlaylistSummary {
        url: safe_url.to_string(),
        title,
        uploader,
        entries,
    })
}

/// Parsed live progress sample from `yt-dlp --newline --progress-template` or `ffmpeg` stderr
/// status lines during `--download-sections` partial clip downloads.
#[derive(Debug, Clone, PartialEq)]
pub enum YtDlpProgressLine {
    Download {
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        total_is_estimated: bool,
        speed_bps: u64,
        eta_seconds: Option<u64>,
        stream_key: Option<String>,
    },
    ClipProgress {
        out_time_secs: f64,
        size_bytes: Option<u64>,
        bitrate_bps: Option<u64>,
        speed_x: Option<f64>,
    },
    PostProcess {
        status: String,
    },
    FinalPath(PathBuf),
}

/// Maximum allowed clip timestamp (7 days in seconds).
pub const MAX_CLIP_TIMESTAMP_SECS: f64 = 7.0 * 86_400.0;

/// Validated partial video/audio time range for `yt-dlp --download-sections`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ValidatedClipRange {
    pub start_secs: Option<f64>,
    pub end_secs: Option<f64>,
    pub force_keyframes_at_cuts: bool,
}

impl ValidatedClipRange {
    /// Formats strictly as a numeric `yt-dlp --download-sections` time-range spec (`*START-END`).
    pub fn to_ytdlp_section_arg(&self) -> String {
        let start = self.start_secs.unwrap_or(0.0);
        match self.end_secs {
            Some(end) => format!("*{start:.3}-{end:.3}"),
            None => format!("*{start:.3}-inf"),
        }
    }

    /// Returns the expected clipped duration in seconds when an end bound is set.
    pub fn duration_secs(&self) -> Option<f64> {
        let end = self.end_secs?;
        let start = self.start_secs.unwrap_or(0.0);
        let dur = end - start;
        (dur.is_finite() && dur > 0.0).then_some(dur)
    }
}

/// Validates optional `clip_start_secs` / `clip_end_secs` on `MediaSelection`.
/// Returns `Ok(None)` when no partial clip range is requested (or full `0..inf`).
pub fn validate_clip_range(sel: &MediaSelection) -> Result<Option<ValidatedClipRange>, CoreError> {
    let start = sel.clip_start_secs;
    let end = sel.clip_end_secs;
    if start.is_none() && end.is_none() {
        return Ok(None);
    }

    if let Some(s) = start
        && (!s.is_finite() || s < 0.0 || s > MAX_CLIP_TIMESTAMP_SECS)
    {
        return Err(CoreError::InvalidUrl(format!(
            "invalid clip_start_secs '{s}': must be finite and within 0..={MAX_CLIP_TIMESTAMP_SECS}"
        )));
    }
    if let Some(e) = end
        && (!e.is_finite() || e <= 0.0 || e > MAX_CLIP_TIMESTAMP_SECS)
    {
        return Err(CoreError::InvalidUrl(format!(
            "invalid clip_end_secs '{e}': must be finite and > 0"
        )));
    }
    if let (Some(s), Some(e)) = (start, end)
        && e - s < 0.1
    {
        return Err(CoreError::InvalidUrl(format!(
            "clip_end_secs ({e}) must be greater than clip_start_secs ({s})"
        )));
    }

    // `start = 0` with no end bound downloads the entire video — use the native fast path.
    if start.is_some_and(|s| s <= 0.0) && end.is_none() {
        return Ok(None);
    }

    Ok(Some(ValidatedClipRange {
        start_secs: start,
        end_secs: end,
        force_keyframes_at_cuts: sel.force_keyframes_at_cuts.unwrap_or(true),
    }))
}

fn parse_ffmpeg_hhmmss(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.eq_ignore_ascii_case("n/a") {
        return None;
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.len() != 3 {
        return None;
    }
    let h: f64 = parts[0].parse().ok()?;
    let m: f64 = parts[1].parse().ok()?;
    let s: f64 = parts[2].parse().ok()?;
    let total = h * 3600.0 + m * 60.0 + s;
    (total.is_finite() && total >= 0.0).then_some(total)
}

fn extract_ffmpeg_kv<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let idx = line.find(key)?;
    let rest = line[idx + key.len()..].trim_start();
    let tok = rest.split_whitespace().next()?;
    (!tok.is_empty()).then_some(tok)
}

fn parse_ffmpeg_size_bytes(raw: &str) -> Option<u64> {
    let lower = raw.trim().to_ascii_lowercase();
    let (num, mult) = if let Some(n) = lower.strip_suffix("kib").or_else(|| lower.strip_suffix("kb")) {
        (n, 1024.0)
    } else if let Some(n) = lower.strip_suffix("mib").or_else(|| lower.strip_suffix("mb")) {
        (n, 1024.0 * 1024.0)
    } else if let Some(n) = lower.strip_suffix("gib").or_else(|| lower.strip_suffix("gb")) {
        (n, 1024.0 * 1024.0 * 1024.0)
    } else if let Some(n) = lower.strip_suffix('b') {
        (n, 1.0)
    } else {
        (lower.as_str(), 1.0)
    };
    let val: f64 = num.trim().parse().ok()?;
    (val.is_finite() && val >= 0.0).then_some((val * mult).round() as u64)
}

fn parse_ffmpeg_bitrate_bps(raw: &str) -> Option<u64> {
    let lower = raw.trim().to_ascii_lowercase();
    let (num, mult) = if let Some(n) = lower.strip_suffix("kbits/s") {
        (n, 1000.0 / 8.0)
    } else if let Some(n) = lower.strip_suffix("mbits/s") {
        (n, 1_000_000.0 / 8.0)
    } else if let Some(n) = lower.strip_suffix("bits/s") {
        (n, 1.0 / 8.0)
    } else {
        return None;
    };
    let val: f64 = num.trim().parse().ok()?;
    (val.is_finite() && val > 0.0).then_some((val * mult).round() as u64)
}

/// Parses an `ffmpeg` live progress status line emitted on `stderr` during `--download-sections`.
/// Example: `frame=  120 fps= 45 q=28.0 size=    2048KiB time=00:00:05.00 bitrate=3355.4kbits/s speed=1.85x`
pub fn parse_ffmpeg_clip_progress_line(line: &str) -> Option<YtDlpProgressLine> {
    let time_tok = extract_ffmpeg_kv(line, "time=")?;
    let out_time_secs = parse_ffmpeg_hhmmss(time_tok)?;
    let size_bytes = extract_ffmpeg_kv(line, "size=").and_then(parse_ffmpeg_size_bytes);
    let bitrate_bps = extract_ffmpeg_kv(line, "bitrate=").and_then(parse_ffmpeg_bitrate_bps);
    let speed_x = extract_ffmpeg_kv(line, "speed=")
        .and_then(|s| s.trim().strip_suffix('x'))
        .and_then(|n| n.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0);
    Some(YtDlpProgressLine::ClipProgress {
        out_time_secs,
        size_bytes,
        bitrate_bps,
        speed_x,
    })
}

fn validate_ytdlp_selector_id(raw: &str, field: &str) -> Result<String, CoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(CoreError::Media(format!(
            "invalid yt-dlp {field} selector '{}': allowed characters are [A-Za-z0-9._-]",
            trimmed
        )));
    }
    Ok(trimmed.to_string())
}

fn parse_ytdlp_subtitle_selector(raw: &str) -> Result<(bool, String), CoreError> {
    let trimmed = raw.trim();
    if let Some(lang) = trimmed.strip_prefix("auto:") {
        Ok((true, validate_ytdlp_selector_id(lang, "subtitle_track_id")?))
    } else {
        Ok((
            false,
            validate_ytdlp_selector_id(trimmed, "subtitle_track_id")?,
        ))
    }
}

fn check_ytdlp_ffmpeg_requirement(
    needs_ffmpeg: bool,
    resolved: Option<PathBuf>,
) -> Result<Option<PathBuf>, CoreError> {
    if needs_ffmpeg && resolved.is_none() {
        return Err(CoreError::FfmpegMissing(
            "ffmpeg.exe not found on PATH or in Settings; required for yt-dlp muxing, container remuxing, audio extraction, or subtitle embedding".to_string(),
        ));
    }
    Ok(resolved)
}

fn stderr_indicates_ffmpeg_missing(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("ffmpeg not found")
        || lower.contains("ffprobe and ffmpeg not found")
        || lower.contains("ffmpeg is not installed")
        || (lower.contains("ffmpeg")
            && (lower.contains("please install")
                || lower.contains("aborting")
                || lower.contains("not found")))
}

fn parse_opt_u64(raw: &str) -> Option<u64> {
    let trimmed = raw.trim().trim_start_matches('~').trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("na")
        || trimmed.eq_ignore_ascii_case("n/a")
        || trimmed.eq_ignore_ascii_case("none")
    {
        return None;
    }
    trimmed
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v.round() as u64)
}

/// Generates an unpredictable per-invocation hex nonce embedded in `--print after_move:` so
/// untrusted remote metadata/warnings cannot forge `ZING_FINAL` lines.
fn generate_ytdlp_final_nonce() -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(uuid::Uuid::now_v7().as_bytes());
    hasher.update(uuid::Uuid::now_v7().as_bytes());
    let digest = hasher.finalize();
    hex::encode(&digest[..16])
}

/// Parses a single line emitted by `yt-dlp` using Zing's structured `--progress-template`
/// and `--print after_move:` format.
///
/// When `final_nonce` is `Some(nonce)`, only `ZING_FINAL_<nonce>|<path>` is accepted for
/// `FinalPath` (used on `stdout` during live downloads). When `final_nonce` is `None`,
/// `FinalPath` is never parsed (used on `stderr`).
fn parse_ytdlp_line_with_nonce(line: &str, final_nonce: Option<&str>) -> Option<YtDlpProgressLine> {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix("ZING_DL|") {
        let parts: Vec<&str> = rest.split('|').collect();
        if parts.len() >= 5 {
            let downloaded_bytes = parse_opt_u64(parts[0]).unwrap_or(0);
            let exact_total = parse_opt_u64(parts[1]);
            let est_total = parse_opt_u64(parts[2]);
            let (total_bytes, total_is_estimated) = match exact_total {
                Some(t) => (Some(t), false),
                None => (est_total, est_total.is_some()),
            };
            let speed_bps = parse_opt_u64(parts[3]).unwrap_or(0);
            let eta_seconds = parse_opt_u64(parts[4]);
            let stream_key = if parts.len() >= 6 {
                let raw_name = parts[5..].join("|");
                let name = raw_name.trim();
                if name.is_empty()
                    || name.eq_ignore_ascii_case("na")
                    || name.eq_ignore_ascii_case("n/a")
                    || name.eq_ignore_ascii_case("none")
                {
                    None
                } else {
                    Some(name.to_string())
                }
            } else {
                None
            };
            return Some(YtDlpProgressLine::Download {
                downloaded_bytes,
                total_bytes,
                total_is_estimated,
                speed_bps,
                eta_seconds,
                stream_key,
            });
        }
    } else if let Some(status) = trimmed.strip_prefix("ZING_PP|") {
        return Some(YtDlpProgressLine::PostProcess {
            status: status.trim().to_ascii_lowercase(),
        });
    } else if let Some(nonce) = final_nonce {
        let prefix = format!("ZING_FINAL_{nonce}|");
        if let Some(path_str) = trimmed.strip_prefix(&prefix) {
            let p = path_str.trim();
            if !p.is_empty() {
                return Some(YtDlpProgressLine::FinalPath(PathBuf::from(p)));
            }
        }
    }
    None
}

/// Parses a single stdout line emitted by `yt-dlp` using Zing's structured `--progress-template`
/// and legacy `--print after_move:ZING_FINAL|` format.
pub fn parse_ytdlp_stdout_line(line: &str) -> Option<YtDlpProgressLine> {
    if let Some(parsed) = parse_ytdlp_line_with_nonce(line, None) {
        return Some(parsed);
    }
    let trimmed = line.trim();
    if let Some(path_str) = trimmed.strip_prefix("ZING_FINAL|") {
        let p = path_str.trim();
        if !p.is_empty() {
            return Some(YtDlpProgressLine::FinalPath(PathBuf::from(p)));
        }
    }
    None
}

/// Rounds an estimated byte total to a human-friendly bucket (e.g. nearest 5 MiB in the
/// 50–500 MiB range so a 135–145 MiB estimate displays steadily as `~140 MB`).
pub fn round_estimated_size_bytes(bytes: u64) -> u64 {
    if bytes == 0 {
        return 0;
    }
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    let step = if bytes < 200 * KIB {
        10 * KIB
    } else if bytes < MIB {
        50 * KIB
    } else if bytes < 10 * MIB {
        512 * KIB
    } else if bytes < 50 * MIB {
        MIB
    } else if bytes < 500 * MIB {
        5 * MIB
    } else if bytes < GIB {
        10 * MIB
    } else {
        GIB / 10
    };
    let rounded = ((bytes + step / 2) / step) * step;
    rounded.max(step)
}

#[derive(Debug, Default)]
struct EstimatedSizeStabilizer {
    ewma_bytes: Option<f64>,
    published_bytes: Option<u64>,
    last_published_at: Option<Instant>,
}

impl EstimatedSizeStabilizer {
    fn update(&mut self, raw_est: u64, min_floor_bytes: u64, now: Instant) -> Option<u64> {
        if raw_est == 0 {
            return None;
        }
        let ewma = match self.ewma_bytes {
            Some(prev) => prev * 0.85 + (raw_est as f64) * 0.15,
            None => raw_est as f64,
        };
        self.ewma_bytes = Some(ewma);
        let snapped = round_estimated_size_bytes(ewma.round().max(0.0) as u64);

        match self.published_bytes {
            None => {
                let initial = snapped
                    .max(round_estimated_size_bytes(min_floor_bytes))
                    .max(min_floor_bytes);
                self.published_bytes = Some(initial);
                self.last_published_at = Some(now);
                Some(initial)
            }
            Some(pub_b) if min_floor_bytes > pub_b => {
                let bumped = round_estimated_size_bytes(min_floor_bytes.max(snapped))
                    .max(min_floor_bytes);
                self.published_bytes = Some(bumped);
                self.last_published_at = Some(now);
                Some(bumped)
            }
            Some(pub_b) => {
                let drift = (ewma - pub_b as f64).abs() / (pub_b as f64).max(1.0);
                let elapsed_ok = self
                    .last_published_at
                    .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(4));
                if drift >= 0.15 && elapsed_ok && snapped != pub_b {
                    let next = snapped.max(min_floor_bytes);
                    self.published_bytes = Some(next);
                    self.last_published_at = Some(now);
                    Some(next)
                } else {
                    None
                }
            }
        }
    }
}

/// Expected stream byte sizes extracted from a cached `yt-dlp` info-json manifest.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct ManifestStreamPlan {
    expected_video_bytes: Option<u64>,
    expected_audio_bytes: Option<u64>,
}

impl ManifestStreamPlan {
    fn total_expected_bytes(&self) -> Option<u64> {
        match (self.expected_video_bytes, self.expected_audio_bytes) {
            (Some(v), Some(a)) => Some(v.saturating_add(a)),
            (Some(v), None) => Some(v),
            (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }
}

fn format_expected_bytes(fmt: &YtDlpFormatRaw, duration_seconds: Option<f64>) -> Option<u64> {
    fmt.filesize.or(fmt.filesize_approx).or_else(|| {
        let tbr_kbps = fmt.tbr.or(fmt.vbr).or(fmt.abr).unwrap_or(0.0);
        let bps = (tbr_kbps.max(0.0) * 1000.0).round() as u64;
        duration_seconds
            .filter(|_| bps > 0)
            .map(|dur| ((dur * bps as f64) / 8.0) as u64)
    })
}

fn extract_manifest_stream_plan(
    info_json: &[u8],
    video_id: Option<&str>,
    audio_id: Option<&str>,
    is_audio_only: bool,
) -> ManifestStreamPlan {
    let Ok(raw) = serde_json::from_slice::<YtDlpManifestRaw>(info_json) else {
        return ManifestStreamPlan::default();
    };
    let duration_seconds = raw.duration.filter(|d| d.is_finite() && *d > 0.0);

    let find_fmt = |id: &str| {
        raw.formats
            .iter()
            .find(|f| f.format_id.as_deref() == Some(id))
    };

    let best_audio_bytes = audio_id
        .and_then(find_fmt)
        .and_then(|f| format_expected_bytes(f, duration_seconds))
        .or_else(|| {
            raw.formats
                .iter()
                .filter(|f| {
                    let v = f.vcodec.as_deref().unwrap_or("none");
                    let a = f.acodec.as_deref().unwrap_or("none");
                    (v == "none" || v.is_empty()) && a != "none" && !a.is_empty()
                })
                .max_by(|a, b| {
                    let ab = a.abr.or(a.tbr).unwrap_or(0.0);
                    let bb = b.abr.or(b.tbr).unwrap_or(0.0);
                    ab.partial_cmp(&bb).unwrap_or(std::cmp::Ordering::Equal)
                })
                .and_then(|f| format_expected_bytes(f, duration_seconds))
        });

    if is_audio_only {
        return ManifestStreamPlan {
            expected_video_bytes: None,
            expected_audio_bytes: best_audio_bytes,
        };
    }

    let video_fmt = video_id.and_then(find_fmt);
    let expected_video_bytes = video_fmt.and_then(|f| format_expected_bytes(f, duration_seconds));
    let needs_separate_audio = video_fmt.is_some_and(|f| {
        let a = f.acodec.as_deref().unwrap_or("none");
        a == "none" || a.is_empty()
    });

    ManifestStreamPlan {
        expected_video_bytes,
        expected_audio_bytes: if needs_separate_audio {
            best_audio_bytes
        } else {
            None
        },
    }
}

fn is_subtitle_stream_key(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    [
        ".vtt", ".srt", ".ass", ".ssa", ".ttml", ".srv1", ".srv2", ".srv3", ".json3",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

#[derive(Debug, Default)]
struct FullSizeDamper {
    ewma_bytes: Option<f64>,
    published_bytes: Option<u64>,
    last_published_at: Option<Instant>,
}

impl FullSizeDamper {
    fn update(
        &mut self,
        raw_est: u64,
        min_floor_bytes: u64,
        seed_hint: Option<u64>,
        now: Instant,
    ) -> u64 {
        if raw_est == 0 {
            return self.published_bytes.unwrap_or(min_floor_bytes);
        }
        let ewma = match self.ewma_bytes {
            Some(prev) => prev * 0.85 + (raw_est as f64) * 0.15,
            None => seed_hint.unwrap_or(raw_est) as f64,
        };
        self.ewma_bytes = Some(ewma);

        match self.published_bytes {
            None => {
                let initial = seed_hint.unwrap_or(raw_est).max(min_floor_bytes);
                self.published_bytes = Some(initial);
                self.last_published_at = Some(now);
                initial
            }
            Some(pub_b) if min_floor_bytes > pub_b => {
                self.published_bytes = Some(min_floor_bytes);
                self.last_published_at = Some(now);
                min_floor_bytes
            }
            Some(pub_b) => {
                let drift = (ewma - pub_b as f64).abs() / (pub_b as f64).max(1.0);
                let elapsed_ok = self
                    .last_published_at
                    .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(3));
                if drift >= 0.10 && elapsed_ok {
                    let next = (ewma.round().max(0.0) as u64).max(min_floor_bytes);
                    self.published_bytes = Some(next);
                    self.last_published_at = Some(now);
                    next
                } else {
                    pub_b
                }
            }
        }
    }
}

#[derive(Debug, Default)]
struct YtDlpStreamProgress {
    downloaded: u64,
    exact_total: Option<u64>,
    estimated_total: Option<u64>,
    clip_stabilizer: EstimatedSizeStabilizer,
    full_damper: FullSizeDamper,
    is_subtitle: bool,
}

impl YtDlpStreamProgress {
    fn resolved_total(&self) -> Option<u64> {
        self.exact_total
            .or(self.estimated_total)
            .map(|t| t.max(self.downloaded))
    }
}

/// Aggregates `yt-dlp` download progress across concurrent fragments and sequential
/// video/audio/subtitle streams without double-counting or bouncing totals.
struct YtDlpProgressAccumulator {
    is_clip_run: bool,
    manifest_plan: ManifestStreamPlan,
    streams: HashMap<String, YtDlpStreamProgress>,
    stream_order: Vec<String>,
}

impl YtDlpProgressAccumulator {
    fn new(is_clip_run: bool, manifest_plan: ManifestStreamPlan) -> Self {
        Self {
            is_clip_run,
            manifest_plan: if is_clip_run {
                ManifestStreamPlan::default()
            } else {
                manifest_plan
            },
            streams: HashMap::new(),
            stream_order: Vec::new(),
        }
    }

    fn seed_hint_for_new_stream(&self, is_subtitle: bool) -> Option<u64> {
        if is_subtitle || self.is_clip_run {
            return None;
        }
        let media_count = self
            .stream_order
            .iter()
            .filter(|k| self.streams.get(*k).is_some_and(|s| !s.is_subtitle))
            .count();
        match media_count {
            0 => self
                .manifest_plan
                .expected_video_bytes
                .or(self.manifest_plan.expected_audio_bytes),
            1 if self.manifest_plan.expected_video_bytes.is_some() => {
                self.manifest_plan.expected_audio_bytes
            }
            _ => None,
        }
    }

    fn update(
        &mut self,
        stream_key: Option<&str>,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        total_is_estimated: bool,
        now: Instant,
    ) -> (u64, Option<u64>, bool) {
        let key = stream_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("__default__")
            .to_string();
        let is_new = !self.streams.contains_key(&key);
        let is_subtitle = is_subtitle_stream_key(&key);
        let seed_hint = if is_new {
            self.seed_hint_for_new_stream(is_subtitle)
        } else {
            None
        };

        if is_new {
            self.stream_order.push(key.clone());
        }
        let entry = self.streams.entry(key).or_default();
        entry.is_subtitle = is_subtitle;
        entry.downloaded = entry.downloaded.max(downloaded_bytes);

        if let Some(tot) = total_bytes {
            if !total_is_estimated {
                entry.exact_total = Some(tot);
                entry.estimated_total = None;
            } else if entry.exact_total.is_none() {
                if self.is_clip_run {
                    if let Some(stable) = entry.clip_stabilizer.update(tot, entry.downloaded, now) {
                        entry.estimated_total = Some(stable);
                    }
                } else {
                    let damped =
                        entry
                            .full_damper
                            .update(tot, entry.downloaded, seed_hint, now);
                    entry.estimated_total = Some(damped);
                }
            }
        }

        let agg_dl: u64 = self.streams.values().map(|s| s.downloaded).sum();

        let mut media_streams_count = 0usize;
        let mut media_total_sum = 0u64;
        let mut any_media_total = false;
        let mut any_media_estimated = false;

        for k in &self.stream_order {
            if let Some(s) = self.streams.get(k)
                && !s.is_subtitle
            {
                media_streams_count += 1;
                if let Some(t) = s.resolved_total() {
                    media_total_sum = media_total_sum.saturating_add(t);
                    any_media_total = true;
                } else if s.downloaded > 0 {
                    media_total_sum = media_total_sum.saturating_add(s.downloaded);
                }
                if self.is_clip_run && s.exact_total.is_none() && s.estimated_total.is_some() {
                    any_media_estimated = true;
                }
            }
        }

        // If only the first media stream (e.g. video) has started and we know a separate audio
        // stream's expected size from the manifest, include it so the total doesn't jump later.
        if !self.is_clip_run
            && any_media_total
            && media_streams_count == 1
            && self.manifest_plan.expected_video_bytes.is_some()
            && let Some(audio_b) = self.manifest_plan.expected_audio_bytes
        {
            media_total_sum = media_total_sum.saturating_add(audio_b);
        }

        let agg_total = if any_media_total {
            Some(media_total_sum.max(agg_dl))
        } else {
            self.manifest_plan
                .total_expected_bytes()
                .map(|m| m.max(agg_dl))
        };

        (agg_dl, agg_total, self.is_clip_run && any_media_estimated)
    }
}

fn scratch_dir_active_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(to_windows_extended_path(dir)) else {
        return 0;
    };
    let mut sum = 0u64;
    for entry in entries.flatten() {
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            sum = sum.saturating_add(meta.len());
        }
    }
    sum
}

/// Executes a `yt-dlp` media download inside `<save_dir>/.zing_<id>` with live progress streaming,
/// speed limits, proxy, `ffmpeg` muxing / audio extraction / subtitle embedding, `.part` resume,
/// and secure RAII cookie cleanup. Moves the final media file into `part_path` so `DownloadSupervisor`
/// can complete `Scanning` + atomic rename into the final destination path.
#[allow(clippy::too_many_arguments)]
pub async fn run_ytdlp_download(
    summary: &mut DownloadSummary,
    part_path: &Path,
    media_selection: Option<&MediaSelection>,
    ytdlp_path_cfg: Option<&str>,
    ffmpeg_path_cfg: Option<&str>,
    quickjs_path_cfg: Option<&str>,
    managed_dir: Option<&Path>,
    resource_dir: Option<&Path>,
    proxy: Option<&ProxyConfig>,
    headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    ephemeral_session: bool,
    rate_budget: &YtDlpRateBudget,
    max_connections_live: &Arc<AtomicU32>,
    db: &StateDb,
    checkpoint_interval_ms: u64,
    telemetry: &Arc<ActiveTelemetry>,
    events_tx: &broadcast::Sender<ServerEvent>,
    cancel: &CancellationToken,
) -> Result<DownloadState, CoreError> {
    let (ytdlp_bin, _) = resolve_ytdlp_binary_in(ytdlp_path_cfg, managed_dir).ok_or_else(|| {
        CoreError::Media(
            "yt-dlp executable not found. Install media tools in Settings -> General or configure its path."
                .to_string(),
        )
    })?;
    validate_ytdlp_executable(&ytdlp_bin)?;
    let parsed_url = validate_http_target_url(&summary.url)?;

    let scratch_dir = PathBuf::from(&summary.save_dir).join(format!(".zing_{}", summary.id));
    tokio::fs::create_dir_all(to_windows_extended_path(&scratch_dir)).await?;

    let _active_guard = ActiveCountGuard::enter(rate_budget);

    // Write temporary Netscape cookie file inside per-user private temp dir with restricted ACL
    // (never inside `save_dir`; zeroed & removed automatically on drop!).
    let _cookie_guard = TempCookieFile::create(&private_cookie_temp_dir(), cookies)?;

    // Transition -> Downloading
    let prev_state = summary.state;
    summary.state = DownloadState::Downloading;
    telemetry.set_state(DownloadState::Downloading);
    telemetry.active_connections.store(1, Ordering::Relaxed);
    let _ = db
        .update_download_state_async(summary.id, DownloadState::Downloading, None, None)
        .await;
    crate::engine::emit_state_changed(events_tx, summary.id, prev_state, summary);

    let container = media_selection
        .map(|m| m.container.trim().to_ascii_lowercase())
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| "mp4".to_string());
    let is_audio_only = matches!(container.as_str(), "mp3" | "m4a")
        || media_selection
            .is_some_and(|m| m.video_variant_id.is_none() && m.audio_track_id.is_some());

    let validated_video_id = media_selection
        .and_then(|sel| sel.video_variant_id.as_deref())
        .filter(|s| !s.trim().is_empty())
        .map(|s| validate_ytdlp_selector_id(s, "video_variant_id"))
        .transpose()?;
    let validated_audio_id = media_selection
        .and_then(|sel| sel.audio_track_id.as_deref())
        .filter(|s| !s.trim().is_empty())
        .map(|s| validate_ytdlp_selector_id(s, "audio_track_id"))
        .transpose()?;

    let mut wants_manual_subs = false;
    let mut wants_auto_subs = false;
    let mut validated_sub_langs: Vec<String> = Vec::new();
    if let Some(sel) = media_selection {
        for raw_sub in &sel.subtitle_track_ids {
            if raw_sub.trim().is_empty() {
                continue;
            }
            let (is_auto, lang) = parse_ytdlp_subtitle_selector(raw_sub)?;
            if is_auto {
                wants_auto_subs = true;
            } else {
                wants_manual_subs = true;
            }
            if !validated_sub_langs.contains(&lang) {
                validated_sub_langs.push(lang);
            }
        }
    }

    let validated_clip_range = media_selection
        .map(validate_clip_range)
        .transpose()?
        .flatten();
    let clip_duration_secs = validated_clip_range.and_then(|r| r.duration_secs());

    // Audio extraction (`-x`), subtitle embedding (`--embed-subs`), container normalization
    // (`--merge-output-format` + `--remux-video`), and partial clips (`--download-sections`)
    // all rely on `ffmpeg`; fail early with `FfmpegMissing` or resolve a clip-capable FFmpeg
    // (HTTPS + video encoders when exact cuts are requested, falling back past a stripped bundled build).
    let needs_ffmpeg =
        is_audio_only || !validated_sub_langs.is_empty() || validated_clip_range.is_some() || !is_audio_only;
    let resolved_ffmpeg = if let Some(clip) = validated_clip_range {
        let require_video_enc = clip.force_keyframes_at_cuts && !is_audio_only;
        let (clip_ffmpeg, _caps) = resolve_ffmpeg_for_clip(
            ffmpeg_path_cfg,
            managed_dir,
            resource_dir,
            require_video_enc,
        )
        .await?;
        Some(clip_ffmpeg)
    } else {
        check_ytdlp_ffmpeg_requirement(
            needs_ffmpeg,
            resolve_ffmpeg_binary_with_resources(ffmpeg_path_cfg, managed_dir, resource_dir)
                .map(|(p, _)| p),
        )?
    };

    let mut final_output_path: Option<PathBuf>;
    let mut current_state = DownloadState::Downloading;
    let mut last_checkpoint = Instant::now();
    let checkpoint_dur = Duration::from_millis(checkpoint_interval_ms.max(200));
    telemetry
        .external_rate_eta
        .store(validated_clip_range.is_some(), Ordering::Relaxed);
    let final_nonce = generate_ytdlp_final_nonce();
    let final_print_tpl = format!("after_move:ZING_FINAL_{final_nonce}|%(filepath)s");
    let info_cache_key = ytdlp_info_cache_key(parsed_url.as_str(), proxy, headers, cookies);
    let mut cached_info_json = if ephemeral_session {
        None
    } else {
        get_cached_ytdlp_info_json(&info_cache_key)
    };
    let manifest_plan = if validated_clip_range.is_none() {
        cached_info_json
            .as_deref()
            .map(|bytes| {
                extract_manifest_stream_plan(
                    bytes,
                    validated_video_id.as_deref(),
                    validated_audio_id.as_deref(),
                    is_audio_only,
                )
            })
            .unwrap_or_default()
    } else {
        ManifestStreamPlan::default()
    };
    if summary.total_bytes.is_none()
        && let Some(planned_total) = manifest_plan.total_expected_bytes()
    {
        summary.total_bytes = Some(planned_total);
        telemetry.set_total_bytes(Some(planned_total));
    }

    // Loop allows seamless `--continue` restart when global/queue/item speed limits change mid-download,
    // or fallback to live `-- <url>` extraction if cached `--load-info-json` fails.
    let (status, stderr_text) = 'spawn_loop: loop {
        final_output_path = None;
        let spawned_limit_bps = rate_budget.effective_limit_bps();
        let frag_conns = max_connections_live.load(Ordering::Relaxed).clamp(1, 8);
        telemetry.active_connections.store(frag_conns, Ordering::Relaxed);

        // Partial clip downloads run via yt-dlp's external ffmpeg downloader, where `--continue`
        // is unsupported and stale partial files from a prior failed attempt can corrupt output.
        if validated_clip_range.is_some()
            && let Ok(mut entries) = tokio::fs::read_dir(to_windows_extended_path(&scratch_dir)).await
        {
            while let Ok(Some(entry)) = entries.next_entry().await {
                let p = entry.path();
                if let Ok(ft) = entry.file_type().await
                    && ft.is_file()
                {
                    let _ = tokio::fs::remove_file(to_windows_extended_path(&p)).await;
                }
            }
        }

        let mut cmd = Command::new(&ytdlp_bin);
        cmd.args([
            "--ignore-config",
            "--no-playlist",
            "--progress",
            "--newline",
        ]);
        if validated_clip_range.is_none() {
            cmd.args([
                "--continue",
                "--concurrent-fragments",
                &frag_conns.to_string(),
            ]);
            if is_youtube_host_url(&summary.url) {
                cmd.args(["--http-chunk-size", YTDLP_HTTP_CHUNK_SIZE]);
            }
        } else {
            cmd.args(["--concurrent-fragments", &frag_conns.to_string()]);
        }
        cmd.args([
            "--progress-template",
            "download:ZING_DL|%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s|%(progress.speed)s|%(progress.eta)s|%(progress.filename)s",
            "--progress-template",
            "postprocess:ZING_PP|%(progress.status)s",
            "--print",
            final_print_tpl.as_str(),
        ]);

        if let Some(clip) = validated_clip_range {
            cmd.args([
                "--download-sections",
                &clip.to_ytdlp_section_arg(),
                "--downloader-args",
                "ffmpeg:-loglevel warning -stats",
            ]);
            if clip.force_keyframes_at_cuts {
                cmd.arg("--force-keyframes-at-cuts");
            }
        }

        if let Some(limit) = spawned_limit_bps
            && limit > 0
        {
            cmd.arg("--limit-rate").arg(limit.to_string());
        }

        if let Some(ref ffmpeg_bin) = resolved_ffmpeg
            && let Some(ffmpeg_dir) = ffmpeg_bin.parent()
        {
            cmd.arg("--ffmpeg-location").arg(ffmpeg_dir);
        }

        if is_audio_only {
            let fmt_expr = validated_audio_id
                .as_deref()
                .map(|id| format!("{id}/bestaudio/best"))
                .unwrap_or_else(|| "bestaudio/best".to_string());
            let audio_fmt = if container == "mp3" { "mp3" } else { "m4a" };
            cmd.args(["-f", &fmt_expr, "-x", "--audio-format", audio_fmt]);
        } else {
            let fmt_expr = match (validated_video_id.as_deref(), validated_audio_id.as_deref()) {
                (Some(v), Some(a)) => format!("{v}+{a}/{v}/bestvideo+bestaudio/best"),
                (Some(v), None) => format!("{v}+bestaudio/{v}/bestvideo+bestaudio/best"),
                (None, Some(a)) => format!("bestvideo+{a}/bestvideo+bestaudio/best"),
                (None, None) => "bestvideo+bestaudio/best".to_string(),
            };
            let merge_fmt = if container == "mkv" { "mkv" } else { "mp4" };
            cmd.args([
                "-f",
                &fmt_expr,
                "--merge-output-format",
                merge_fmt,
                "--remux-video",
                merge_fmt,
            ]);
        }

        if !validated_sub_langs.is_empty() {
            if wants_manual_subs {
                cmd.arg("--write-subs");
            }
            if wants_auto_subs {
                cmd.arg("--write-auto-subs");
            }
            cmd.args(["--embed-subs", "--sub-langs"])
                .arg(validated_sub_langs.join(","));
        }

        apply_common_ytdlp_args(
            &mut cmd,
            headers,
            proxy,
            _cookie_guard.as_ref(),
            ephemeral_session,
            quickjs_path_cfg,
            managed_dir,
            resource_dir,
        )?;

        let _info_json_guard = match cached_info_json.as_deref() {
            Some(bytes) => Some(TempInfoJsonFile::create(&private_cookie_temp_dir(), bytes)?),
            None => None,
        };
        let used_info_json = _info_json_guard.is_some();

        cmd.current_dir(&scratch_dir)
            .arg("-P")
            .arg(format_ytdlp_home_path_arg(&scratch_dir))
            .arg("-o")
            .arg("output.%(ext)s");
        if let Some(ref info_guard) = _info_json_guard {
            cmd.arg("--load-info-json").arg(info_guard.path());
        } else {
            cmd.arg("--").arg(parsed_url.as_str());
        }
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

        let (mut child, mut job_guard) = spawn_in_kill_on_close_job(&mut cmd).map_err(|e| {
            CoreError::Media(format!(
                "failed to spawn yt-dlp at {}: {e}",
                ytdlp_bin.display()
            ))
        })?;

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        // Real `yt-dlp` routes `postprocess:ZING_PP|...` (and some progress/status templates when
        // combined with `--print`) to `stderr`, so parse structured `ZING_*` lines from `stderr`
        // while still retaining the bounded rolling stderr tail for diagnostics.
        let is_clip_run = validated_clip_range.is_some();
        let (stderr_progress_tx, mut stderr_progress_rx) =
            tokio::sync::mpsc::channel::<YtDlpProgressLine>(64);
        let stderr_task = tokio::spawn(async move {
            let Some(mut err_io) = stderr else {
                return String::new();
            };
            let mut chunk = [0u8; 4096];
            let mut line_buf = Vec::with_capacity(256);
            let mut tail_lines: std::collections::VecDeque<String> =
                std::collections::VecDeque::new();
            let mut total_bytes = 0usize;

            let mut flush_line = |raw_bytes: &mut Vec<u8>, is_cr: bool| {
                if raw_bytes.is_empty() {
                    return;
                }
                let mut line = String::from_utf8_lossy(raw_bytes).into_owned();
                raw_bytes.clear();
                // Never parse `ZING_FINAL` from `stderr` — only progress/postprocess lines.
                if let Some(parsed) = parse_ytdlp_line_with_nonce(&line, None) {
                    let _ = stderr_progress_tx.try_send(parsed);
                    return;
                }
                if is_clip_run
                    && let Some(parsed) = parse_ffmpeg_clip_progress_line(&line)
                {
                    let _ = stderr_progress_tx.try_send(parsed);
                    return;
                }
                if !is_cr && !line.ends_with('\n') {
                    line.push('\n');
                }
                if line.len() > MAX_YTDLP_STDERR_BYTES {
                    let mut start = line.len().saturating_sub(MAX_YTDLP_STDERR_BYTES);
                    while start < line.len() && !line.is_char_boundary(start) {
                        start += 1;
                    }
                    line = line[start..].to_string();
                }
                total_bytes = total_bytes.saturating_add(line.len());
                tail_lines.push_back(line);
                while total_bytes > MAX_YTDLP_STDERR_BYTES && tail_lines.len() > 1 {
                    if let Some(front) = tail_lines.pop_front() {
                        total_bytes = total_bytes.saturating_sub(front.len());
                    } else {
                        break;
                    }
                }
            };

            loop {
                match err_io.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        for &b in &chunk[..n] {
                            if b == b'\n' || b == b'\r' {
                                flush_line(&mut line_buf, b == b'\r');
                            } else {
                                if line_buf.len() >= 16 * 1024 {
                                    flush_line(&mut line_buf, false);
                                }
                                line_buf.push(b);
                            }
                        }
                    }
                }
            }
            flush_line(&mut line_buf, false);

            let mut out = String::with_capacity(total_bytes.min(MAX_YTDLP_STDERR_BYTES));
            for line in tail_lines {
                out.push_str(&line);
            }
            out
        });

        let mut rate_tick = tokio::time::interval(Duration::from_millis(350));
        rate_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Consume immediate first tick
        rate_tick.tick().await;
        let mut pending_rate_change: Option<(Option<u64>, Instant)> = None;

        let mut stdout_reader = stdout.map(BufReader::new);
        let mut raw_line = Vec::with_capacity(256);
        let mut stdout_done = stdout_reader.is_none();
        let mut stderr_done = false;
        let mut progress_acc = YtDlpProgressAccumulator::new(is_clip_run, manifest_plan);
        let clip_started_at = Instant::now();
        let mut prev_clip_dl = 0u64;
        let mut prev_clip_sample_at: Option<Instant> = None;
        let mut clip_size_stabilizer = EstimatedSizeStabilizer::default();

        while !stdout_done || !stderr_done {
            let parsed_event: Option<YtDlpProgressLine> = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let _ = child.kill().await;
                    if let Some(job) = job_guard.take() {
                        job.terminate_and_wait(Duration::from_secs(2)).await;
                    }
                    stderr_task.abort();
                    telemetry.active_connections.store(0, Ordering::Relaxed);
    telemetry.external_rate_eta.store(false, Ordering::Relaxed);
    telemetry.total_is_estimated.store(false, Ordering::Relaxed);
    telemetry.set_stage_pct(None);
                    return Err(CoreError::Cancelled);
                }
                _ = rate_tick.tick(), if current_state == DownloadState::Downloading && validated_clip_range.is_none() => {
                    let cur_limit = rate_budget.effective_limit_bps();
                    if cur_limit == spawned_limit_bps {
                        pending_rate_change = None;
                    } else {
                        let now = Instant::now();
                        match pending_rate_change {
                            Some((prev_target, since)) if prev_target == cur_limit => {
                                // Coalesce rapid slider drags / concurrent job churn with 750ms debounce.
                                if now.duration_since(since) >= Duration::from_millis(750) {
                                    let _ = child.kill().await;
                                    if let Some(job) = job_guard.take() {
                                        job.terminate_and_wait(Duration::from_secs(2)).await;
                                    }
                                    stderr_task.abort();
                                    continue 'spawn_loop;
                                }
                            }
                            _ => {
                                pending_rate_change = Some((cur_limit, now));
                            }
                        }
                    }
                    continue;
                }
                maybe_err_evt = stderr_progress_rx.recv(), if !stderr_done => {
                    match maybe_err_evt {
                        Some(evt) => Some(evt),
                        None => {
                            stderr_done = true;
                            None
                        }
                    }
                }
                res = async {
                    let reader = stdout_reader.as_mut().expect("stdout_reader present when !stdout_done");
                    reader.read_until(b'\n', &mut raw_line).await
                }, if !stdout_done => {
                    match res {
                        Ok(0) | Err(_) => {
                            stdout_done = true;
                            raw_line.clear();
                            None
                        }
                        Ok(_) => {
                            let parsed = parse_ytdlp_line_with_nonce(
                                &String::from_utf8_lossy(&raw_line),
                                Some(&final_nonce),
                            );
                            raw_line.clear();
                            parsed
                        }
                    }
                }
            };

            match parsed_event {
                Some(YtDlpProgressLine::Download {
                    downloaded_bytes,
                    total_bytes,
                    total_is_estimated,
                    speed_bps,
                    eta_seconds,
                    stream_key,
                }) => {
                    let (raw_agg_dl, agg_total, mark_estimated) = progress_acc.update(
                        stream_key.as_deref(),
                        downloaded_bytes,
                        total_bytes,
                        total_is_estimated,
                        Instant::now(),
                    );
                    let agg_dl = raw_agg_dl.max(summary.downloaded_bytes);

                    summary.downloaded_bytes = agg_dl;
                    if let Some(tot) = agg_total {
                        let tot = tot.max(agg_dl);
                        summary.total_bytes = Some(tot);
                        telemetry.set_total_bytes(Some(tot));
                        telemetry
                            .total_is_estimated
                            .store(mark_estimated, Ordering::Relaxed);
                    }
                    summary.resumable = true;
                    telemetry.set_downloaded_bytes(agg_dl);
                    telemetry.speed_bps.store(speed_bps, Ordering::Relaxed);
                    telemetry.set_eta_seconds(eta_seconds);

                    if last_checkpoint.elapsed() >= checkpoint_dur {
                        last_checkpoint = Instant::now();
                        let _ = db
                            .checkpoint_segments_async(summary.id, agg_dl, Vec::new())
                            .await;
                    }
                }
                Some(YtDlpProgressLine::ClipProgress {
                    out_time_secs,
                    size_bytes,
                    bitrate_bps,
                    speed_x,
                }) => {
                    let measured_dl = size_bytes.filter(|&b| b > 0).unwrap_or_else(|| {
                        let fs_bytes = scratch_dir_active_bytes(&scratch_dir);
                        if fs_bytes > 0 { fs_bytes } else { 0 }
                    });
                    if measured_dl > 0 {
                        let agg_dl = measured_dl.max(summary.downloaded_bytes);
                        summary.downloaded_bytes = agg_dl;
                        telemetry.set_downloaded_bytes(agg_dl);
                    }

                    let elapsed_secs = clip_started_at.elapsed().as_secs_f64();
                    let effective_speed_x = speed_x.or_else(|| {
                        (out_time_secs > 0.0 && elapsed_secs >= 0.5)
                            .then(|| out_time_secs / elapsed_secs)
                    });

                    if let Some(clip_dur) = clip_duration_secs
                        && clip_dur > 0.0
                    {
                        let frac = (out_time_secs / clip_dur).clamp(0.0, 0.995);
                        telemetry.set_stage_pct(Some((frac * 100.0) as f32));
                        if summary.downloaded_bytes > 0
                            && (frac >= 0.05 || (frac >= 0.02 && elapsed_secs >= 1.5))
                        {
                            let raw_est =
                                ((summary.downloaded_bytes as f64) / frac).round() as u64;
                            if let Some(stable_est) = clip_size_stabilizer.update(
                                raw_est,
                                summary.downloaded_bytes,
                                Instant::now(),
                            ) {
                                summary.total_bytes = Some(stable_est);
                                telemetry.set_total_bytes(Some(stable_est));
                                telemetry.total_is_estimated.store(true, Ordering::Relaxed);
                            }
                        }
                        if let Some(sx) = effective_speed_x
                            && sx > 0.0
                        {
                            let rem = (clip_dur - out_time_secs).max(0.0);
                            telemetry.set_eta_seconds(Some((rem / sx).ceil() as u64));
                        }
                    }

                    let computed_bps = match (bitrate_bps, effective_speed_x) {
                        (Some(br), Some(sx)) if br > 0 && sx > 0.0 => {
                            Some(((br as f64) * sx).round() as u64)
                        }
                        _ => {
                            let now = Instant::now();
                            if summary.downloaded_bytes > prev_clip_dl {
                                let bps = prev_clip_sample_at.and_then(|prev_t| {
                                    let dt = now.duration_since(prev_t).as_secs_f64();
                                    (dt >= 0.25).then(|| {
                                        ((summary.downloaded_bytes - prev_clip_dl) as f64 / dt)
                                            .round() as u64
                                    })
                                });
                                prev_clip_dl = summary.downloaded_bytes;
                                prev_clip_sample_at = Some(now);
                                bps
                            } else {
                                if prev_clip_sample_at.is_none() {
                                    prev_clip_sample_at = Some(now);
                                }
                                None
                            }
                        }
                    };
                    if let Some(bps) = computed_bps
                        && bps > 0
                    {
                        telemetry.speed_bps.store(bps, Ordering::Relaxed);
                    }
                    if last_checkpoint.elapsed() >= checkpoint_dur {
                        last_checkpoint = Instant::now();
                        let _ = db
                            .checkpoint_segments_async(
                                summary.id,
                                summary.downloaded_bytes,
                                Vec::new(),
                            )
                            .await;
                    }
                }
                Some(YtDlpProgressLine::PostProcess { status }) => {
                    if current_state != DownloadState::Merging {
                        let prev = current_state;
                        current_state = DownloadState::Merging;
                        summary.state = DownloadState::Merging;
                        telemetry.set_state(DownloadState::Merging);
                        telemetry.set_stage_pct(Some(50.0));
                        let _ = db
                            .update_download_state_async(
                                summary.id,
                                DownloadState::Merging,
                                None,
                                None,
                            )
                            .await;
                        crate::engine::emit_state_changed(events_tx, summary.id, prev, summary);
                    }
                    if status == "finished" {
                        telemetry.set_stage_pct(Some(100.0));
                    }
                }
                Some(YtDlpProgressLine::FinalPath(p)) => {
                    final_output_path = Some(p);
                }
                None => {}
            }
        }

        let status = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let _ = child.kill().await;
                if let Some(job) = job_guard.take() {
                    job.terminate_and_wait(Duration::from_secs(2)).await;
                }
                stderr_task.abort();
                telemetry.active_connections.store(0, Ordering::Relaxed);
    telemetry.external_rate_eta.store(false, Ordering::Relaxed);
    telemetry.total_is_estimated.store(false, Ordering::Relaxed);
    telemetry.set_stage_pct(None);
                return Err(CoreError::Cancelled);
            }
            res = child.wait() => res.map_err(|e| CoreError::Media(format!("yt-dlp wait error: {e}")))?,
        };
        let stderr_text = stderr_task.await.unwrap_or_default();
        if !status.success()
            && used_info_json
            && !stderr_indicates_drm(&stderr_text)
            && !stderr_indicates_ffmpeg_missing(&stderr_text)
        {
            tracing::debug!(
                url = %redact_url_userinfo(parsed_url.as_str()),
                exit_code = status.code().unwrap_or(-1),
                "yt-dlp --load-info-json failed; invalidating cache and retrying live extraction"
            );
            invalidate_cached_ytdlp_info_json(&info_cache_key);
            cached_info_json = None;
            continue 'spawn_loop;
        }
        break (status, stderr_text);
    };
    telemetry.active_connections.store(0, Ordering::Relaxed);
    telemetry.external_rate_eta.store(false, Ordering::Relaxed);
    telemetry.total_is_estimated.store(false, Ordering::Relaxed);
    telemetry.set_stage_pct(None);

    if !status.success() {
        if stderr_indicates_drm(&stderr_text) {
            return Err(CoreError::DrmProtected(
                "This media stream is DRM protected and cannot be downloaded.".to_string(),
            ));
        }
        if stderr_indicates_ffmpeg_missing(&stderr_text) {
            return Err(CoreError::FfmpegMissing(format!(
                "ffmpeg unavailable during yt-dlp execution: {}",
                sanitize_error_text(stderr_text.trim())
            )));
        }
        return Err(CoreError::Media(format!(
            "yt-dlp exited with status {}: {}",
            status.code().unwrap_or(-1),
            sanitize_error_text(stderr_text.trim())
        )));
    }

    // Locate the produced file (prefer nonce-authenticated `ZING_FINAL_<nonce>|...` strictly
    // confined inside `scratch_dir`, fallback to scanning regular non-symlink files in `scratch_dir`).
    let produced = match final_output_path
        .as_deref()
        .and_then(|p| validate_ytdlp_produced_path(p, &scratch_dir))
    {
        Some(p) => p,
        None => find_produced_media_file(&scratch_dir).ok_or_else(|| {
            CoreError::Media("yt-dlp completed but no output media file was found".to_string())
        })?,
    };

    let final_size = tokio::fs::metadata(to_windows_extended_path(&produced))
        .await
        .map(|m| m.len())
        .unwrap_or(summary.downloaded_bytes);
    summary.total_bytes = Some(final_size);
    summary.downloaded_bytes = final_size;
    telemetry.set_total_bytes(Some(final_size));
    telemetry.set_downloaded_bytes(final_size);

    // Move produced output into `part_path` so supervisor's `Scanning` + atomic rename runs uniformly.
    let src_move = produced.clone();
    let dst_move = part_path.to_path_buf();
    tokio::task::spawn_blocking(move || finalize_part_file(&src_move, &dst_move))
        .await
        .map_err(|e| CoreError::Internal(e.to_string()))??;

    // Drop cookie guard explicitly before removing scratch_dir
    drop(_cookie_guard);
    let _ = tokio::fs::remove_dir_all(to_windows_extended_path(&scratch_dir)).await;

    Ok(current_state)
}

/// Verifies that a `yt-dlp`-reported output path is a regular, non-symlink/non-reparse-point file
/// whose canonical path is strictly confined inside `scratch_dir`.
fn validate_ytdlp_produced_path(candidate: &Path, scratch_dir: &Path) -> Option<PathBuf> {
    let ext_candidate = to_windows_extended_path(candidate);
    let meta = std::fs::symlink_metadata(&ext_candidate).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return None;
        }
    }

    let canon_scratch = std::fs::canonicalize(to_windows_extended_path(scratch_dir)).ok()?;
    let canon_candidate = std::fs::canonicalize(&ext_candidate).ok()?;
    if canon_candidate == canon_scratch || !canon_candidate.starts_with(&canon_scratch) {
        return None;
    }
    Some(canon_candidate)
}

fn find_produced_media_file(scratch_dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(to_windows_extended_path(scratch_dir)).ok()?;
    let mut best: Option<(u64, PathBuf)> = None;
    for entry in entries.flatten() {
        let p = entry.path();
        let Some(confined) = validate_ytdlp_produced_path(&p, scratch_dir) else {
            continue;
        };
        let name = confined
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if name.starts_with(".zing_cookies_") || name.ends_with(".part") || name.ends_with(".ytdl") {
            continue;
        }
        let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
        if best.as_ref().is_none_or(|(b_len, _)| len > *b_len) {
            best = Some((len, confined));
        }
    }
    best.map(|(_, p)| p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_ytdlp_executable_and_rejects_shell_wrappers() {
        #[cfg(windows)]
        {
            assert!(validate_ytdlp_executable(Path::new(r"C:\tools\yt-dlp.exe")).is_ok());
            assert!(validate_ytdlp_executable(Path::new(r"C:\tools\yt-dlp_x86.exe")).is_ok());
            assert!(validate_ytdlp_executable(Path::new(r"C:\tools\yt-dlp-mock.exe")).is_ok());
            assert!(validate_ytdlp_executable(Path::new(r"C:\tools\yt-dlp.bat")).is_err());
            assert!(validate_ytdlp_executable(Path::new(r"C:\tools\yt-dlp.cmd")).is_err());
            assert!(validate_ytdlp_executable(Path::new(r"C:\tools\yt-dlp.ps1")).is_err());
            assert!(validate_ytdlp_executable(Path::new(r"C:\Windows\System32\cmd.exe")).is_err());
            assert!(
                validate_ytdlp_executable(Path::new(r"C:\Windows\System32\powershell.exe"))
                    .is_err()
            );
            assert!(validate_ytdlp_executable(Path::new(r"C:\tools\not-ytdlp.exe")).is_err());
            assert!(validate_ytdlp_executable(Path::new("yt-dlp.exe")).is_err());
        }
    }

    #[test]
    fn socks5_proxy_uses_socks5h_and_skips_relative_path_entries() {
        let proxy = ProxyConfig {
            kind: ProxyKind::Socks5,
            host: "127.0.0.1".to_string(),
            port: 1080,
            username: None,
            password: None,
            no_proxy: Vec::new(),
            fallback_proxies: Vec::new(),
            fallback_to_direct: false,
        };
        assert_eq!(
            format_ytdlp_proxy_arg(&proxy).expect("socks5h"),
            Some("socks5h://127.0.0.1:1080".to_string())
        );

        let missing_managed = std::env::temp_dir().join("zing_missing_managed_dir_aud040");
        let rel_path = std::ffi::OsStr::new(".;");
        assert!(resolve_ytdlp_binary_in_with_path(None, Some(&missing_managed), Some(rel_path)).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn bounded_sync_version_probe_times_out_and_reaps_stalled_child() {
        let mut cmd = std::process::Command::new("cmd.exe");
        cmd.args(["/C", "ping", "-n", "10", "127.0.0.1", ">nul"]);
        let started = Instant::now();
        let res = run_bounded_sync_version_probe(&mut cmd, Duration::from_millis(300));
        assert!(res.is_none());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "sync probe took too long to time out: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn detects_extractor_urls_without_hijacking_direct_files_or_googlevideo() {
        assert!(is_ytdlp_extractor_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(is_ytdlp_extractor_url("https://youtu.be/dQw4w9WgXcQ"));
        assert!(is_ytdlp_extractor_url("https://youtube.com/shorts/abc12345"));
        assert!(is_ytdlp_extractor_url("https://music.youtube.com/watch?v=xyz"));
        assert!(is_ytdlp_extractor_url("https://soundcloud.com/artist/track-name"));
        assert!(is_ytdlp_extractor_url("https://www.bilibili.com/video/BV1xx411c7mD"));
        assert!(is_ytdlp_extractor_url("https://drive.google.com/file/d/1AbCdEfGhIjKlMnOpQrStUvWxYz/view?usp=sharing"));
        assert!(is_ytdlp_extractor_url("https://drive.google.com/u/0/file/d/1AbCdEfGhIjKlMnOpQrStUvWxYz/preview"));
        assert!(is_ytdlp_extractor_url("https://drive.google.com/open?id=1AbCdEfGhIjKlMnOpQrStUvWxYz"));
        assert!(is_ytdlp_extractor_url("https://docs.google.com/file/d/1AbCdEfGhIjKlMnOpQrStUvWxYz/view"));

        // Must NOT hijack googlevideo chunks, Drive folders/direct downloads, or direct files/HLS/DASH
        assert!(!is_ytdlp_extractor_url("https://drive.google.com/drive/folders/1AbCdEfGhIjKlMnOp"));
        assert!(!is_ytdlp_extractor_url("https://drive.google.com/uc?export=download&id=1AbCdEfGhIjKlMnOp"));
        assert!(!is_ytdlp_extractor_url("https://docs.google.com/document/d/1AbCdEfGhIjKlMnOp/edit"));
        assert!(!is_ytdlp_extractor_url(
            "https://rr1---sn-abc.googlevideo.com/videoplayback?expire=123&range=0-65535"
        ));
        assert!(!is_ytdlp_extractor_url("https://cdn.example.com/movie.mp4"));
        assert!(!is_ytdlp_extractor_url("https://vod.example.com/master.m3u8"));
        assert!(!is_ytdlp_extractor_url("https://vod.example.com/manifest.mpd"));
        assert!(!is_ytdlp_extractor_url("https://example.com/archive.zip"));

        assert!(is_ytdlp_playlist_url(
            "https://www.youtube.com/playlist?list=PL1234567890"
        ));
        assert!(!is_ytdlp_playlist_url(
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        ));
    }

    #[test]
    fn parses_structured_ytdlp_progress_lines() {
        let dl = parse_ytdlp_stdout_line("ZING_DL|524288|1048576|NA|262144.5|2.0");
        assert_eq!(
            dl,
            Some(YtDlpProgressLine::Download {
                downloaded_bytes: 524_288,
                total_bytes: Some(1_048_576),
                total_is_estimated: false,
                speed_bps: 262_145,
                eta_seconds: Some(2),
                stream_key: None,
            })
        );

        let dl_est = parse_ytdlp_stdout_line(
            "ZING_DL|524288|NA|~146800640|262144|5|output.f137.mp4",
        );
        assert_eq!(
            dl_est,
            Some(YtDlpProgressLine::Download {
                downloaded_bytes: 524_288,
                total_bytes: Some(146_800_640),
                total_is_estimated: true,
                speed_bps: 262_144,
                eta_seconds: Some(5),
                stream_key: Some("output.f137.mp4".to_string()),
            })
        );

        let pp = parse_ytdlp_stdout_line("ZING_PP|started");
        assert_eq!(
            pp,
            Some(YtDlpProgressLine::PostProcess {
                status: "started".to_string()
            })
        );

        let fin = parse_ytdlp_stdout_line(r"ZING_FINAL|C:\Downloads\.zing_1\output.mp4");
        assert_eq!(
            fin,
            Some(YtDlpProgressLine::FinalPath(PathBuf::from(
                r"C:\Downloads\.zing_1\output.mp4"
            )))
        );
    }

    #[test]
    fn estimated_size_stabilizer_prevents_jitter_and_snaps_cleanly() {
        const MIB: u64 = 1024 * 1024;
        let t0 = Instant::now();
        let mut stab = EstimatedSizeStabilizer::default();

        // Initial estimate at 140 MiB locks to 140 MiB
        assert_eq!(stab.update(140 * MIB, 5 * MIB, t0), Some(140 * MIB));

        // Fluctuations between 135 MiB and 145 MiB (< 15% drift) must NOT shift the displayed size
        for (i, mb) in [135, 145, 136, 144, 138, 142].iter().enumerate() {
            let t = t0 + Duration::from_secs(i as u64 + 1);
            assert_eq!(stab.update(mb * MIB, 20 * MIB, t), None);
        }

        // Large drift (>15%) before 4s cooldown must wait, then update once >= 4s has passed
        let mut stab2 = EstimatedSizeStabilizer::default();
        assert_eq!(stab2.update(100 * MIB, 5 * MIB, t0), Some(100 * MIB));
        assert_eq!(
            stab2.update(160 * MIB, 10 * MIB, t0 + Duration::from_secs(2)),
            None
        );
        // Feed 160 MiB repeatedly after 4s until EWMA crosses 15% drift
        let mut updated = None;
        for step in 5..20 {
            if let Some(v) = stab2.update(160 * MIB, 10 * MIB, t0 + Duration::from_secs(step)) {
                updated = Some(v);
                break;
            }
        }
        assert!(updated.is_some_and(|v| v > 100 * MIB));

        // If actual downloaded bytes exceed published estimate, it bumps at least to `min_floor_bytes`
        assert_eq!(
            stab.update(138 * MIB, 142 * MIB, t0 + Duration::from_secs(2)),
            Some(142 * MIB)
        );
    }

    #[test]
    fn parse_ytdlp_manifest_prefers_direct_http_exact_filesize_over_hls_m3u8() {
        let json = serde_json::json!({
            "title": "Test Video",
            "duration": 120.0,
            "formats": [
                {
                    "format_id": "270",
                    "vcodec": "avc1.640028",
                    "acodec": "none",
                    "ext": "mp4",
                    "protocol": "m3u8_native",
                    "width": 1920,
                    "height": 1080,
                    "fps": 30.0,
                    "tbr": 4500.0,
                    "filesize_approx": 67_500_000
                },
                {
                    "format_id": "137",
                    "vcodec": "avc1.640028",
                    "acodec": "none",
                    "ext": "mp4",
                    "protocol": "https",
                    "width": 1920,
                    "height": 1080,
                    "fps": 30.0,
                    "tbr": 3200.0,
                    "filesize": 48_000_000
                },
                {
                    "format_id": "140",
                    "vcodec": "none",
                    "acodec": "mp4a.40.2",
                    "ext": "m4a",
                    "protocol": "https",
                    "abr": 128.0,
                    "filesize": 2_000_000
                }
            ]
        });
        let summary = parse_ytdlp_manifest_json(&json, "https://www.youtube.com/watch?v=abc", None)
            .expect("manifest");
        assert_eq!(summary.video_variants.len(), 1);
        assert_eq!(summary.video_variants[0].variant_id, "137");
        assert_eq!(summary.video_variants[0].estimated_bytes, Some(50_000_000));
    }

    #[test]
    fn progress_accumulator_never_double_counts_out_of_order_fragments() {
        let t0 = Instant::now();
        let mut acc = YtDlpProgressAccumulator::new(false, ManifestStreamPlan::default());

        let (dl1, tot1, est1) = acc.update(
            Some("output.f137.mp4"),
            10_000_000,
            Some(50_000_000),
            false,
            t0,
        );
        assert_eq!((dl1, tot1, est1), (10_000_000, Some(50_000_000), false));

        // Concurrent fragment worker emits a smaller downloaded_bytes value for the same stream_key
        let (dl2, tot2, est2) = acc.update(
            Some("output.f137.mp4"),
            6_000_000,
            Some(50_000_000),
            false,
            t0 + Duration::from_millis(200),
        );
        assert_eq!((dl2, tot2, est2), (10_000_000, Some(50_000_000), false));
    }

    #[test]
    fn progress_accumulator_keeps_combined_video_audio_steady_and_ignores_subtitles() {
        let t0 = Instant::now();
        let plan = ManifestStreamPlan {
            expected_video_bytes: Some(50_000_000),
            expected_audio_bytes: Some(2_000_000),
        };
        let mut acc = YtDlpProgressAccumulator::new(false, plan);

        // Video stream active: total includes manifest audio size upfront (52 MB)
        let (dl1, tot1, est1) = acc.update(
            Some("output.f137.mp4"),
            20_000_000,
            Some(50_000_000),
            false,
            t0,
        );
        assert_eq!((dl1, tot1, est1), (20_000_000, Some(52_000_000), false));

        // Subtitle (.vtt) downloads: must not replace or shrink the 52 MB video+audio total
        let (dl_sub, tot_sub, est_sub) = acc.update(
            Some("output.en.vtt"),
            4_000,
            Some(4_000),
            false,
            t0 + Duration::from_millis(200),
        );
        assert_eq!((dl_sub, tot_sub, est_sub), (20_004_000, Some(52_000_000), false));

        // Video finishes and audio stream starts: total remains 52 MB without jumping
        let (_, _, _) = acc.update(
            Some("output.f137.mp4"),
            50_000_000,
            Some(50_000_000),
            false,
            t0 + Duration::from_secs(1),
        );
        let (dl_aud, tot_aud, est_aud) = acc.update(
            Some("output.f140.m4a"),
            500_000,
            Some(2_000_000),
            false,
            t0 + Duration::from_secs(2),
        );
        assert_eq!((dl_aud, tot_aud, est_aud), (50_504_000, Some(52_000_000), false));
    }

    #[test]
    fn progress_accumulator_damps_hls_estimates_on_full_videos_without_marking_estimated() {
        let t0 = Instant::now();
        let mut full_acc = YtDlpProgressAccumulator::new(false, ManifestStreamPlan::default());
        let (_, tot1, est1) = full_acc.update(
            Some("output.mp4"),
            1_000_000,
            Some(100_000_000),
            true,
            t0,
        );
        assert_eq!((tot1, est1), (Some(100_000_000), false));

        // Wild bounce within <3s or <10% EWMA drift must NOT jump the displayed total
        let (_, tot2, est2) = full_acc.update(
            Some("output.mp4"),
            2_000_000,
            Some(180_000_000),
            true,
            t0 + Duration::from_secs(1),
        );
        assert_eq!((tot2, est2), (Some(100_000_000), false));

        // Clip runs still use EstimatedSizeStabilizer and report total_is_estimated = true
        let mut clip_acc = YtDlpProgressAccumulator::new(true, ManifestStreamPlan::default());
        let (_, clip_tot, clip_est) = clip_acc.update(
            Some("output.mp4"),
            1_000_000,
            Some(142_345_678),
            true,
            t0,
        );
        assert_eq!((clip_tot, clip_est), (Some(round_estimated_size_bytes(142_345_678)), true));
    }

    #[test]
    fn temp_cookie_file_is_deleted_on_drop() {
        let tmp = tempfile::TempDir::new().expect("tmp");
        let path = {
            let guard = TempCookieFile::create(
                tmp.path(),
                &[CookieSpec {
                    name: "SID".to_string(),
                    value: "super_secret_token".to_string(),
                    domain: ".youtube.com".to_string(),
                    path: "/".to_string(),
                    secure: true,
                    http_only: true,
                    host_only: false,
                    expires_at_ms: Some(1_900_000_000_000),
                },
                CookieSpec {
                    name: "__Host-token".to_string(),
                    value: "host_secret".to_string(),
                    domain: ".youtube.com".to_string(),
                    path: "/".to_string(),
                    secure: true,
                    http_only: true,
                    host_only: true,
                    expires_at_ms: Some(1_900_000_000_000),
                }],
            )
            .expect("create cookie file")
            .expect("some cookie file");
            let p = guard.path().to_path_buf();
            assert!(p.is_file());
            let body = std::fs::read_to_string(&p).expect("read cookies");
            assert!(body.contains("# Netscape HTTP Cookie File"));
            assert!(body.contains(".youtube.com\tTRUE\t/\tTRUE\t1900000000\tSID\tsuper_secret_token"));
            assert!(body.contains("youtube.com\tFALSE\t/\tTRUE\t1900000000\t__Host-token\thost_secret"));
            p
        };
        assert!(!path.exists(), "cookie file must be deleted immediately on Drop");
    }

    #[test]
    fn escapes_percent_and_prefixes_home_in_ytdlp_paths_arg() {
        let dir = Path::new(r"C:\Downloads\100% Free %(title)s\.zing_123");
        assert_eq!(
            format_ytdlp_home_path_arg(dir),
            r"home:C:\Downloads\100%% Free %%(title)s\.zing_123"
        );
        let rel_like = Path::new("temp:foo%bar");
        assert_eq!(format_ytdlp_home_path_arg(rel_like), "home:temp:foo%%bar");
    }

    #[test]
    fn rejects_relative_configured_ytdlp_paths() {
        assert!(validate_configured_ytdlp_path("yt-dlp.exe").is_err());
        assert!(validate_configured_ytdlp_path(r".\bin\yt-dlp.exe").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn temp_cookie_file_has_protected_owner_only_dacl() {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::{HLOCAL, LocalFree};
        use windows_sys::Win32::Security::Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
            SDDL_REVISION_1, SE_FILE_OBJECT,
        };
        use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};

        let tmp = tempfile::TempDir::new().expect("tmp");
        let guard = TempCookieFile::create(
            tmp.path(),
            &[CookieSpec {
                name: "SAPISID".to_string(),
                value: "secret".to_string(),
                domain: ".youtube.com".to_string(),
                path: "/".to_string(),
                secure: true,
                http_only: true,
                host_only: false,
                expires_at_ms: None,
            }],
        )
        .expect("create cookie file")
        .expect("some cookie file");

        let path_w: Vec<u16> = guard
            .path()
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        let sddl = unsafe {
            let rc = GetNamedSecurityInfoW(
                path_w.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut sd,
            );
            assert_eq!(rc, 0, "GetNamedSecurityInfoW failed: {rc}");
            let mut str_ptr: *mut u16 = std::ptr::null_mut();
            let mut str_len: u32 = 0;
            let ok = ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut str_ptr,
                &mut str_len,
            );
            assert_ne!(ok, 0, "ConvertSecurityDescriptorToStringSecurityDescriptorW failed");
            let slice = std::slice::from_raw_parts(str_ptr, str_len as usize);
            let s = String::from_utf16_lossy(slice);
            LocalFree(str_ptr as HLOCAL);
            LocalFree(sd as HLOCAL);
            s
        };

        let sid = zing_ipc::current_user_sid();
        assert!(sddl.starts_with("D:P"), "DACL must be protected (no inheritance): {sddl}");
        assert!(sddl.contains(&sid), "DACL must include current user SID {sid}: {sddl}");
        assert!(!sddl.contains(";;;WD)"), "DACL must not grant Everyone access: {sddl}");
        assert!(!sddl.contains(";;;BU)"), "DACL must not grant Users group access: {sddl}");
    }

    #[test]
    fn rate_budget_fair_shares_global_and_queue_caps_across_concurrent_jobs() {
        use crate::limiter::TokenBucket;

        let global = Arc::new(TokenBucket::new(Some(1_000_000)));
        let queue = Arc::new(TokenBucket::new(Some(600_000)));
        let item = Arc::new(TokenBucket::new(None));
        let active_global = Arc::new(AtomicU32::new(2));
        let active_queue = Arc::new(AtomicU32::new(2));

        let budget = YtDlpRateBudget {
            limiter: HierarchicalLimiter {
                global: global.clone(),
                queue: queue.clone(),
                item: item.clone(),
            },
            active_global: active_global.clone(),
            active_queue: active_queue.clone(),
        };
        // min(1_000_000/2 = 500_000, 600_000/2 = 300_000) == 300_000
        assert_eq!(budget.effective_limit_bps(), Some(300_000));

        // Item cap tighter than fair-shared queue cap wins
        item.set_limit(Some(150_000));
        assert_eq!(budget.effective_limit_bps(), Some(150_000));

        // Lifting item and queue caps falls back to fair-shared global cap (1_000_000 / 4 = 250_000)
        item.set_limit(None);
        queue.set_limit(None);
        active_global.store(4, Ordering::Relaxed);
        assert_eq!(budget.effective_limit_bps(), Some(250_000));

        // Unlimited across all tiers returns None
        global.set_limit(None);
        assert_eq!(budget.effective_limit_bps(), None);
    }

    #[test]
    fn detects_js_runtime_diagnostics_and_aligned_extractor_domains() {
        assert!(stderr_indicates_js_runtime_issue(
            "WARNING: [youtube] No supported JavaScript runtime could be found. Only limited formats available."
        ));
        assert!(stderr_indicates_js_runtime_issue(
            "ERROR: [youtube] n challenge solving failed; install deno or pass --js-runtimes node"
        ));
        assert!(!stderr_indicates_js_runtime_issue("ERROR: HTTP Error 404: Not Found"));

        // P1-8 unified extractor & playlist URL parity
        assert!(is_ytdlp_extractor_url("https://dai.ly/x8abcde"));
        assert!(is_ytdlp_extractor_url("https://odysee.com/@channel/video-slug"));
        assert!(is_ytdlp_extractor_url("https://x.com/user/status/1234567890"));
        assert!(is_ytdlp_extractor_url("https://twitter.com/user/status/1234567890"));
        assert!(is_ytdlp_extractor_url("https://www.bilibili.com/bangumi/play/ep12345"));
        assert!(is_ytdlp_extractor_url("https://player.vimeo.com/video/123456789"));
        assert!(!is_ytdlp_extractor_url("https://soundcloud.com/discover/sets"));
        assert!(is_ytdlp_playlist_url("https://www.youtube.com/@ZingDev/streams"));
        assert!(is_ytdlp_playlist_url("https://www.youtube.com/@ZingDev/playlists"));

        // Verify `--js-runtimes quickjs:<path>` emission when a custom/managed qjs.exe exists
        let tmp = tempfile::TempDir::new().expect("tmp");
        let qjs_name = if cfg!(windows) { "qjs.exe" } else { "qjs" };
        let qjs_path = tmp.path().join(qjs_name);
        std::fs::write(&qjs_path, b"stub").expect("write stub qjs");
        assert_eq!(
            detect_ytdlp_js_runtime_arg_for(qjs_path.to_str(), Some(tmp.path())),
            Some(format!("quickjs:{}", qjs_path.display()))
        );
        assert_eq!(
            detect_ytdlp_js_runtime_arg_for(None, Some(tmp.path())),
            Some(format!("quickjs:{}", qjs_path.display()))
        );

        // Verify `<resource_dir>/tools/qjs.exe` and `<resource_dir>/tools/ffmpeg.exe` resolution + argv injection
        let res_root = tmp.path().join("res");
        let tools_dir = res_root.join("tools");
        std::fs::create_dir_all(&tools_dir).expect("create tools_dir");
        let res_qjs = tools_dir.join(qjs_name);
        let ffm_name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
        let res_ffm = tools_dir.join(ffm_name);
        std::fs::write(&res_qjs, b"stub qjs").expect("write res qjs");
        std::fs::write(&res_ffm, b"stub ffmpeg").expect("write res ffmpeg");

        let empty_managed = tmp.path().join("empty-managed");
        std::fs::create_dir_all(&empty_managed).expect("empty_managed");
        assert_eq!(
            detect_ytdlp_js_runtime_arg_with_resources(
                None,
                Some(&empty_managed),
                Some(&res_root)
            ),
            Some(format!("quickjs:{}", res_qjs.display()))
        );
        let resolved_ffm =
            resolve_ffmpeg_binary_with_resources(None, Some(&empty_managed), Some(&res_root))
                .map(|(p, _)| p);
        assert_eq!(resolved_ffm.as_deref(), Some(res_ffm.as_path()));
        assert_eq!(
            resolved_ffm.as_ref().and_then(|p| p.parent()),
            Some(tools_dir.as_path())
        );

        let mut cmd = Command::new("yt-dlp");
        apply_common_ytdlp_args(
            &mut cmd,
            &HashMap::new(),
            None,
            None,
            false,
            None,
            Some(&empty_managed),
            Some(&res_root),
        )
        .expect("apply_common_ytdlp_args");
        let argv: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let js_idx = argv
            .iter()
            .position(|a| a == "--js-runtimes")
            .expect("--js-runtimes must be present");
        assert_eq!(argv[js_idx + 1], format!("quickjs:{}", res_qjs.display()));
    }

    #[test]
    fn p2_validates_selectors_parses_tilde_estimates_and_flags_missing_ffmpeg() {
        assert_eq!(
            validate_ytdlp_selector_id("299_dash-1.mp4", "video_variant_id").unwrap(),
            "299_dash-1.mp4"
        );
        assert!(validate_ytdlp_selector_id("299+140/--exec calc", "video_variant_id").is_err());
        assert!(validate_ytdlp_selector_id("best[ext=mp4]", "audio_track_id").is_err());
        assert!(parse_ytdlp_subtitle_selector("en,.*").is_err());
        assert_eq!(
            parse_ytdlp_subtitle_selector("auto:en-orig").unwrap(),
            (true, "en-orig".to_string())
        );
        assert_eq!(
            parse_ytdlp_subtitle_selector("en").unwrap(),
            (false, "en".to_string())
        );

        assert_eq!(parse_opt_u64("~12345"), Some(12345));
        assert_eq!(parse_opt_u64("~987.6"), Some(988));
        assert_eq!(parse_opt_u64("N/A"), None);

        assert!(matches!(
            check_ytdlp_ffmpeg_requirement(true, None),
            Err(CoreError::FfmpegMissing(_))
        ));
        assert!(stderr_indicates_ffmpeg_missing(
            "ERROR: Postprocessing: ffprobe and ffmpeg not found. Please install or provide the path using --ffmpeg-location"
        ));
    }

    #[test]
    fn p0_2_ytdlp_final_path_requires_matching_nonce_and_scratch_dir_confinement() {
        let nonce = generate_ytdlp_final_nonce();
        assert_eq!(nonce.len(), 32);

        // `stderr` passes `final_nonce = None` -> must NEVER parse `FinalPath`, even with nonce.
        assert!(parse_ytdlp_line_with_nonce("ZING_FINAL|C:\\victim.txt", None).is_none());
        assert!(
            parse_ytdlp_line_with_nonce(&format!("ZING_FINAL_{nonce}|C:\\victim.txt"), None)
                .is_none()
        );
        // Progress lines still parse on stderr.
        assert!(matches!(
            parse_ytdlp_line_with_nonce("ZING_PP|finished", None),
            Some(YtDlpProgressLine::PostProcess { .. })
        ));

        // `stdout` passes `Some(&nonce)` -> rejects forged/unauthenticated prefixes, accepts exact nonce.
        assert!(parse_ytdlp_line_with_nonce("ZING_FINAL|C:\\victim.txt", Some(&nonce)).is_none());
        assert!(
            parse_ytdlp_line_with_nonce("ZING_FINAL_wrongnonce|C:\\victim.txt", Some(&nonce))
                .is_none()
        );
        assert_eq!(
            parse_ytdlp_line_with_nonce(&format!("ZING_FINAL_{nonce}|C:\\scratch\\out.mp4"), Some(&nonce)),
            Some(YtDlpProgressLine::FinalPath(PathBuf::from(r"C:\scratch\out.mp4")))
        );

        // Confinement check: reject files outside `scratch_dir` and accept regular files inside it.
        let base = std::env::temp_dir().join(format!("zing_p0_2_test_{}", uuid::Uuid::now_v7()));
        let scratch = base.join(".zing_scratch");
        let outside = base.join("victim.txt");
        let inside = scratch.join("output.mp4");
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(&outside, b"do-not-move").unwrap();
        std::fs::write(&inside, b"video-bytes").unwrap();

        assert!(
            validate_ytdlp_produced_path(&outside, &scratch).is_none(),
            "must reject file outside scratch_dir"
        );
        assert!(
            validate_ytdlp_produced_path(&scratch, &scratch).is_none(),
            "must reject scratch_dir itself"
        );
        let confined = validate_ytdlp_produced_path(&inside, &scratch)
            .expect("must accept regular file strictly inside scratch_dir");
        assert!(confined.ends_with("output.mp4"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn typed_manifest_slice_ignores_bloated_unknown_fields_and_unlisted_auto_captions() {
        let json = br#"{
            "title": "Typed Test Video",
            "duration": 120.5,
            "is_live": false,
            "heatmap": [{"start_time": 0, "end_time": 10, "value": 0.9}],
            "thumbnails": [{"url": "https://img.example.invalid/1.jpg", "width": 1920}],
            "chapters": [{"title": "Intro", "start_time": 0, "end_time": 30}],
            "formats": [
                {"format_id": "137", "vcodec": "avc1.640028", "acodec": "none", "ext": "mp4", "width": 1920, "height": 1080, "fps": 60, "tbr": 4200, "filesize": 63000000},
                {"format_id": "140", "vcodec": "none", "acodec": "mp4a.40.2", "ext": "m4a", "abr": 128, "language": "en", "format_note": "Default"}
            ],
            "subtitles": {
                "es": [{"ext": "vtt", "name": "Spanish", "url": "https://subs.example.invalid/es.vtt"}]
            },
            "automatic_captions": {
                "en": [{"ext": "ttml", "name": "English", "url": "https://subs.example.invalid/en.ttml"}],
                "tlh-unused": [{"ext": "vtt", "name": "Klingon", "url": "https://subs.example.invalid/tlh.vtt"}]
            }
        }"#;
        let summary = parse_ytdlp_manifest_slice(json, "https://youtube.com/watch?v=test", None)
            .expect("parse typed slice");
        assert_eq!(summary.title, "Typed Test Video");
        assert_eq!(summary.video_variants.len(), 1);
        assert_eq!(summary.video_variants[0].height, 1080);
        assert_eq!(summary.audio_tracks.len(), 1);
        assert_eq!(summary.subtitle_tracks.len(), 2);
        assert!(summary.subtitle_tracks.iter().any(|s| s.track_id == "es"));
        assert!(summary.subtitle_tracks.iter().any(|s| s.track_id == "auto:en"));
        assert!(!summary.subtitle_tracks.iter().any(|s| s.language == "tlh-unused"));
    }

    #[test]
    fn ytdlp_info_cache_bounds_ttl_and_live_url_gating() {
        let mock_no_url = br#"{
            "title": "Mock Video",
            "formats": [
                {"format_id": "137", "vcodec": "avc1", "acodec": "none", "ext": "mp4", "height": 1080}
            ]
        }"#;
        let parsed_mock: YtDlpManifestRaw = serde_json::from_slice(mock_no_url).unwrap();
        assert!(
            !is_cacheable_ytdlp_manifest(&parsed_mock, mock_no_url.len()),
            "responses without webpage_url and direct format url must not be cached"
        );

        let real_like = br#"{
            "webpage_url": "https://www.youtube.com/watch?v=cachetest",
            "title": "Real Video",
            "formats": [
                {"format_id": "137", "vcodec": "avc1", "acodec": "none", "ext": "mp4", "height": 1080, "url": "https://rr1.googlevideo.com/videoplayback?id=1"}
            ]
        }"#;
        let parsed_real: YtDlpManifestRaw = serde_json::from_slice(real_like).unwrap();
        assert!(is_cacheable_ytdlp_manifest(&parsed_real, real_like.len()));

        let headers = HashMap::new();
        let mut keys = Vec::new();
        for idx in 0..=YTDLP_INFO_CACHE_MAX_ENTRIES {
            let k = ytdlp_info_cache_key(
                &format!("https://example.invalid/watch?v=unit_{idx}"),
                None,
                &headers,
                &[],
            );
            cache_ytdlp_info_json(k.clone(), real_like.to_vec());
            keys.push(k);
            // Tiny sleep so timestamps strictly order eviction of the oldest entry.
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(get_cached_ytdlp_info_json(&keys[0]).is_none(), "oldest entry evicted");
        assert!(get_cached_ytdlp_info_json(&keys[1]).is_some());
        invalidate_cached_ytdlp_info_json(&keys[1]);
        assert!(get_cached_ytdlp_info_json(&keys[1]).is_none());

        let temp_dir = std::env::temp_dir().join(format!("zing_info_test_{}", uuid::Uuid::now_v7()));
        let guard = TempInfoJsonFile::create(&temp_dir, real_like).expect("create info json file");
        let path = guard.path().to_path_buf();
        assert_eq!(std::fs::read(&path).unwrap(), real_like);
        drop(guard);
        assert!(!path.exists(), "TempInfoJsonFile must delete on drop");
        let _ = std::fs::remove_dir_all(&temp_dir);
        for k in keys {
            invalidate_cached_ytdlp_info_json(&k);
        }
    }

    #[test]
    fn instagram_extractor_routing_and_caption_naming() {
        // Extractor URL allowlist parity
        assert!(is_ytdlp_extractor_url(
            "https://www.instagram.com/reel/Cx9AbCdEfGh/?igsh=abc"
        ));
        assert!(is_ytdlp_extractor_url(
            "https://www.instagram.com/reels/Cx9AbCdEfGh/"
        ));
        assert!(is_ytdlp_extractor_url(
            "https://www.instagram.com/p/Cx9AbCdEfGh/?img_index=2"
        ));
        assert!(is_ytdlp_extractor_url(
            "https://www.instagram.com/tv/Cx9AbCdEfGh/"
        ));
        assert!(is_ytdlp_extractor_url(
            "https://www.instagram.com/stories/natgeo/34567890123/"
        ));
        assert!(is_ytdlp_extractor_url(
            "https://www.instagram.com/natgeo/reel/Cx9AbCdEfGh/"
        ));
        assert!(is_ytdlp_extractor_url("https://instagr.am/p/Cx9AbCdEfGh/"));

        assert!(!is_ytdlp_extractor_url("https://www.instagram.com/"));
        assert!(!is_ytdlp_extractor_url("https://www.instagram.com/reels/"));
        assert!(!is_ytdlp_extractor_url(
            "https://www.instagram.com/reels/audio/123456789/"
        ));
        assert!(!is_ytdlp_extractor_url("https://www.instagram.com/explore/"));

        // Caption formatting edge cases
        assert_eq!(
            format_caption_title("How I built this desk #woodworking #reels", 7, 60).as_deref(),
            Some("How I built this desk")
        );
        assert_eq!(
            format_caption_title("#woodworking #diy #reels", 7, 60).as_deref(),
            Some("woodworking diy reels")
        );
        assert_eq!(
            format_caption_title("Wait: what?! 🔥\nLine 2 / test", 7, 60).as_deref(),
            Some("Wait_ what_! 🔥 Line 2 _ test")
        );
        assert_eq!(
            format_caption_title("One two three four five six seven eight nine", 7, 60).as_deref(),
            Some("One two three four five six seven")
        );
        assert_eq!(
            format_caption_title("https://example.com/only-url", 7, 60),
            None
        );

        // Instagram manifest with generic `Video by ...` title prefers `description` caption
        let ig_with_caption = r#"
        {
            "id": "Cx9AbCdEfGh",
            "extractor_key": "Instagram",
            "webpage_url": "https://www.instagram.com/reel/Cx9AbCdEfGh/",
            "title": "Video by natgeo",
            "description": "Inside the Arctic ice cave 🧊\nShot on location #arctic #nature",
            "uploader": "National Geographic",
            "uploader_id": "natgeo",
            "formats": [
                {"format_id": "dash-v", "vcodec": "avc1", "acodec": "none", "ext": "mp4", "width": 1080, "height": 1920},
                {"format_id": "dash-a", "vcodec": "none", "acodec": "mp4a.40.2", "ext": "m4a", "abr": 128}
            ]
        }"#
        .as_bytes();
        let summary = parse_ytdlp_manifest_slice(
            ig_with_caption,
            "https://www.instagram.com/reel/Cx9AbCdEfGh/",
            Some("Instagram"),
        )
        .expect("parse instagram caption manifest");
        assert_eq!(summary.title, "Inside the Arctic ice cave 🧊 Shot");

        // Hashtag-only caption strips `#` instead of dropping everything
        let ig_hashtags_only = r##"
        {
            "id": "Cx9Hashtag1",
            "extractor_key": "Instagram",
            "webpage_url": "https://www.instagram.com/reel/Cx9Hashtag1/",
            "title": "Reel by creator",
            "description": "#sunset #ocean #timelapse",
            "uploader_id": "creator",
            "formats": []
        }"##
        .as_bytes();
        let summary_hash = parse_ytdlp_manifest_slice(
            ig_hashtags_only,
            "https://www.instagram.com/reel/Cx9Hashtag1/",
            None,
        )
        .expect("parse instagram hashtag-only manifest");
        assert_eq!(summary_hash.title, "sunset ocean timelapse");

        // Empty caption falls back to non-generic DOM title_hint, then `<uploader> - <shortcode>`
        let ig_no_caption = br#"{
            "id": "Cx9EmptyCap",
            "extractor_key": "Instagram",
            "webpage_url": "https://www.instagram.com/reel/Cx9EmptyCap/",
            "title": "Video by alex",
            "description": "",
            "uploader_id": "alex",
            "formats": []
        }"#;
        let summary_hint = parse_ytdlp_manifest_slice(
            ig_no_caption,
            "https://www.instagram.com/reel/Cx9EmptyCap/",
            Some("Morning espresso workflow"),
        )
        .expect("parse instagram hint fallback");
        assert_eq!(summary_hint.title, "Morning espresso workflow");

        let summary_shortcode = parse_ytdlp_manifest_slice(
            ig_no_caption,
            "https://www.instagram.com/reel/Cx9EmptyCap/",
            Some("Instagram"),
        )
        .expect("parse instagram shortcode fallback");
        assert_eq!(summary_shortcode.title, "alex - Cx9EmptyCap");
    }

    #[test]
    fn scopes_http_chunk_size_strictly_to_youtube_hosts() {
        assert!(is_youtube_host_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(is_youtube_host_url("https://youtu.be/dQw4w9WgXcQ"));
        assert!(is_youtube_host_url("https://music.youtube.com/watch?v=xyz"));
        assert!(is_youtube_host_url("https://www.youtube-nocookie.com/embed/abc"));

        assert!(!is_youtube_host_url("https://dl3.sendgb.com/stream-resumable?token=123"));
        assert!(!is_youtube_host_url("https://vimeo.com/123456"));
        assert!(!is_youtube_host_url("https://example.com/youtube.com/video.mp4"));
        assert!(!is_youtube_host_url("not-a-url"));
    }

    #[test]
    fn cleanup_stale_temp_files_sweeps_both_cookies_and_info_json() {
        let tmp = std::env::temp_dir().join(format!("zing_sweep_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&tmp).expect("mkdir");
        let stale_cookie = tmp.join(".zing_cookies_test.txt");
        let stale_info = tmp.join(".zing_info_test.json");
        let keep_other = tmp.join("keep.txt");
        std::fs::write(&stale_cookie, b"secret-cookie").expect("write cookie");
        std::fs::write(&stale_info, br#"{"url":"https://cdn.example/token=secret"}"#)
            .expect("write info");
        std::fs::write(&keep_other, b"unrelated").expect("write keep");

        cleanup_stale_temp_files_in(&tmp);
        assert!(!stale_cookie.exists());
        assert!(!stale_info.exists());
        assert!(keep_other.exists());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
