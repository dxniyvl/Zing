use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::ErrorCode;

/// Canonical 8-state download lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadState {
    Queued,
    Probing,
    Downloading,
    Paused,
    Error,
    Merging,
    Scanning,
    Completed,
}

impl DownloadState {
    /// Returns true if the download is currently occupying active transfer/processing work.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Probing | Self::Downloading | Self::Merging | Self::Scanning
        )
    }

    /// Returns true if the download is in a terminal state.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Error)
    }
}

/// Built-in category classifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CategoryKind {
    Compressed,
    Documents,
    Music,
    Programs,
    Video,
    #[default]
    General,
}

/// Media/transfer source classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    #[default]
    Http,
    Ftp,
    Hls,
    Dash,
    Batch,
    YtDlp,
    Torrent,
}

/// Supported proxy transport protocols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProxyKind {
    #[default]
    System,
    None,
    Http,
    Https,
    Socks4,
    Socks5,
}

/// Proxy configuration with redacted password in `Debug` output.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ProxyConfig {
    pub kind: ProxyKind,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub no_proxy: Vec<String>,
    /// Ordered backup proxies tried automatically if the primary proxy is unreachable.
    #[serde(default)]
    pub fallback_proxies: Vec<ProxyConfig>,
    /// When `true`, automatically falls back to a direct connection if all configured proxies fail.
    #[serde(default)]
    pub fallback_to_direct: bool,
}

impl Drop for ProxyConfig {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.host.zeroize();
        if let Some(ref mut u) = self.username {
            u.zeroize();
        }
        if let Some(ref mut p) = self.password {
            p.zeroize();
        }
        self.no_proxy.clear();
        self.fallback_proxies.clear();
    }
}

impl zeroize::ZeroizeOnDrop for ProxyConfig {}

impl std::fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyConfig")
            .field("kind", &self.kind)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field("no_proxy", &self.no_proxy)
            .field("fallback_proxies", &self.fallback_proxies)
            .field("fallback_to_direct", &self.fallback_to_direct)
            .finish()
    }
}

/// Supported site and proxy authentication schemes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthScheme {
    Basic,
    Digest,
}

/// FTP data channel mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FtpMode {
    #[default]
    Passive,
    Active,
}

/// Metadata for a single entry inside a remote ZIP archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZipEntryInfo {
    pub index: usize,
    pub name: String,
    pub is_dir: bool,
    pub compression_method: u16,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub crc32: u32,
    pub modified_timestamp_ms: Option<i64>,
    pub local_header_offset: u64,
}

/// Pre-download remote ZIP inspection result fetched via HTTP `Range` requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZipArchivePreview {
    pub url: String,
    pub total_archive_bytes: u64,
    pub bytes_fetched: u64,
    pub is_zip64: bool,
    pub comment: String,
    pub entries: Vec<ZipEntryInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_token: Option<String>,
}

/// Filename collision resolution policy when target file already exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    #[default]
    AutoRename,
    Overwrite,
    Prompt,
    ResumeExisting,
}

/// Configurable category rule supporting extension, MIME, and URL/domain wildcard matching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryRule {
    pub id: String,
    pub name: String,
    pub kind: CategoryKind,
    pub save_dir: String,
    #[serde(default)]
    pub extensions: Vec<String>,
    #[serde(default)]
    pub mime_patterns: Vec<String>,
    #[serde(default)]
    pub domain_patterns: Vec<String>,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub builtin: bool,
}

/// Day of week for recurring queue schedules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Weekday {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

/// One-shot and recurring daily/weekly schedule configuration for a queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ScheduleConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub start_at_ms: Option<i64>,
    #[serde(default)]
    pub recurring_days: Vec<Weekday>,
    /// Daily start time as `(hour, minute)` in 24-hour clock (`0..=23`, `0..=59`).
    #[serde(default)]
    pub daily_start_hhmm: Option<(u8, u8)>,
    /// Daily stop time as `(hour, minute)`; supports overnight wrap-around (`23:00` -> `06:00`).
    #[serde(default)]
    pub daily_stop_hhmm: Option<(u8, u8)>,
}

/// System/app action triggered when all items in a queue complete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum PostQueueAction {
    #[default]
    None,
    ExitApp,
    Sleep,
    Hibernate,
    Shutdown,
    DisableNetworkAdapter { adapter_name: String },
}

/// Named download queue configuration persisted in SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueConfig {
    pub id: String,
    pub name: String,
    pub max_concurrent: u32,
    pub max_retries: u32,
    #[serde(default)]
    pub speed_limit_bps: Option<u64>,
    #[serde(default)]
    pub schedule: ScheduleConfig,
    #[serde(default)]
    pub post_action: PostQueueAction,
    #[serde(default = "default_grace_secs")]
    pub post_action_grace_secs: u32,
    #[serde(default)]
    pub running: bool,
}

fn default_grace_secs() -> u32 {
    30
}

/// Lifecycle state of a scheduled future download link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ScheduledDownloadStatus {
    #[default]
    Pending,
    Triggered,
    Failed,
}

/// A download link scheduled for a specific future local date & time inside a queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledDownload {
    pub id: String,
    pub queue_id: String,
    pub url: String,
    pub scheduled_at_ms: i64,
    #[serde(default)]
    pub speed_limit_bps: Option<u64>,
    #[serde(default)]
    pub status: ScheduledDownloadStatus,
    #[serde(default)]
    pub download_id: Option<String>,
    #[serde(default)]
    pub error_message: Option<String>,
    pub created_at_ms: i64,
    #[serde(default)]
    pub triggered_at_ms: Option<i64>,
}

/// Parameters for `scheduler.schedule_download`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateScheduledDownloadParams {
    pub queue_id: String,
    pub url: String,
    pub scheduled_at_ms: i64,
    #[serde(default)]
    pub speed_limit_bps: Option<u64>,
}

/// Preview entry emitted by the Batch URL Pattern Expander.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchPreviewItem {
    pub url: String,
    pub suggested_filename: String,
}

/// Entry representing a single `< ... >` block in an IDM-compatible `.ef2` file.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Ef2Entry {
    pub url: String,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub cookies: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub save_dir: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
}

impl Drop for Ef2Entry {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.url.zeroize();
        for opt in [
            &mut self.referer,
            &mut self.cookies,
            &mut self.user_agent,
            &mut self.description,
            &mut self.filename,
            &mut self.save_dir,
            &mut self.username,
            &mut self.password,
        ]
        .into_iter()
        .flatten()
        {
            opt.zeroize();
        }
    }
}

impl zeroize::ZeroizeOnDrop for Ef2Entry {}

impl std::fmt::Debug for Ef2Entry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ef2Entry")
            .field("url", &redact_url_userinfo(&self.url))
            .field("referer", &self.referer.as_deref().map(redact_url_userinfo))
            .field("cookies", &self.cookies.as_ref().map(|_| "[REDACTED]"))
            .field("user_agent", &self.user_agent)
            .field("description", &self.description)
            .field("filename", &self.filename)
            .field("save_dir", &self.save_dir)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Post-download antivirus scanning configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AntivirusConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Path to scanner executable (`None` auto-discovers Windows Defender `MpCmdRun.exe`).
    #[serde(default)]
    pub executable_path: Option<String>,
    /// Argument template with `{file}` placeholder.
    #[serde(default = "default_av_args")]
    pub args_template: Vec<String>,
    /// Quarantine/rename infected file when scanner exits non-zero.
    #[serde(default = "default_true")]
    pub quarantine_on_detect: bool,
    #[serde(default = "default_av_timeout")]
    pub timeout_secs: u64,
}

fn default_av_args() -> Vec<String> {
    vec![
        "-Scan".to_string(),
        "-ScanType".to_string(),
        "3".to_string(),
        "-File".to_string(),
        "{file}".to_string(),
    ]
}

fn default_true() -> bool {
    true
}

fn default_av_timeout() -> u64 {
    120
}

impl Default for AntivirusConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            executable_path: None,
            args_template: default_av_args(),
            quarantine_on_detect: true,
            timeout_secs: default_av_timeout(),
        }
    }
}

/// Outcome of scanning a downloaded file with the configured antivirus CLI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AntivirusScanOutcome {
    Skipped,
    Clean,
    ThreatDetected {
        exit_code: i32,
        quarantined_path: Option<String>,
        details: String,
    },
    ScanError {
        exit_code: i32,
        details: String,
    },
}

/// Delegation hint returned for legacy streaming protocols (e.g. `mms://`, `rtsp://`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FfmpegDelegationHint {
    pub scheme: String,
    pub input_url: String,
    pub suggested_args: Vec<String>,
}

/// Initial scheduling directive when adding a download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StartMode {
    #[default]
    Now,
    Queue,
    Paused,
}

/// Supported integrity digest algorithms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChecksumAlgo {
    Sha256,
    Md5,
}

/// Expected checksum specification for post-download verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecksumSpec {
    pub algo: ChecksumAlgo,
    pub hex: String,
}

/// Diagnostic error metadata persisted on a download in `Error` state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadErrorInfo {
    pub code: ErrorCode,
    pub http_status: Option<u16>,
    pub message: String,
    pub occurred_at_ms: i64,
    pub attempts: u32,
}

/// Strips embedded `user:pass@` userinfo from a URL string so credentials never leak
/// into persisted history, summaries, logs, or error diagnostics.
pub fn redact_url_userinfo(raw: &str) -> String {
    if let Ok(mut parsed) = url::Url::parse(raw) {
        if !parsed.username().is_empty() || parsed.password().is_some() {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            return parsed.to_string();
        }
        return raw.to_string();
    }
    // Fallback string redaction when `raw` is not a strictly valid URL (e.g., malformed input).
    if let Some(scheme_pos) = raw.find("://") {
        let authority_start = scheme_pos + 3;
        let rest = &raw[authority_start..];
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            let mut out = String::with_capacity(raw.len());
            out.push_str(&raw[..authority_start]);
            out.push_str(&rest[at_pos + 1..]);
            return out;
        }
    }
    raw.to_string()
}

/// Strips `user:pass@` userinfo from any URLs embedded inside free-form error messages.
pub fn sanitize_error_text(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    let mut rest = msg;
    while let Some(scheme_idx) = rest.find("://") {
        let authority_start = scheme_idx + 3;
        out.push_str(&rest[..authority_start]);
        let after = &rest[authority_start..];
        let token_end = after
            .find(|c: char| {
                c.is_whitespace() || matches!(c, ')' | ']' | '}' | '"' | '\'' | '<' | '>' | ',')
            })
            .unwrap_or(after.len());
        let url_tail = &after[..token_end];
        let authority_end = url_tail.find(['/', '?', '#']).unwrap_or(url_tail.len());
        let authority = &url_tail[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            out.push_str(&url_tail[at_pos + 1..]);
        } else {
            out.push_str(url_tail);
        }
        rest = &after[token_end..];
    }
    out.push_str(rest);
    out
}

/// Returns true if an HTTP header name may carry authentication or session secrets.
pub fn is_sensitive_header_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "x-auth-token"
            | "x-amz-security-token"
    ) || lower.contains("auth")
        || lower.contains("cookie")
        || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("password")
        || lower.contains("session")
        || lower.contains("api-key")
        || lower.contains("apikey")
        || lower.contains("signature")
        || lower.contains("credential")
}

/// Helper wrapper for `Debug` formatting header maps with secret header values redacted.
pub struct RedactedHeaders<'a>(pub &'a HashMap<String, String>);

impl std::fmt::Debug for RedactedHeaders<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut map = f.debug_map();
        for (k, v) in self.0 {
            if is_sensitive_header_name(k) {
                map.entry(k, &"[REDACTED]");
            } else {
                map.entry(k, v);
            }
        }
        map.finish()
    }
}

/// HTTP cookie passed from browser extension or CLI.
/// Custom `Debug` always redacts `value`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookieSpec {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    #[serde(default)]
    pub host_only: bool,
    pub expires_at_ms: Option<i64>,
}

impl Drop for CookieSpec {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.name.zeroize();
        self.value.zeroize();
        self.domain.zeroize();
        self.path.zeroize();
    }
}

impl zeroize::ZeroizeOnDrop for CookieSpec {}

impl std::fmt::Debug for CookieSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CookieSpec")
            .field("name", &self.name)
            .field("value", &"[REDACTED]")
            .field("domain", &self.domain)
            .field("path", &self.path)
            .field("secure", &self.secure)
            .field("http_only", &self.http_only)
            .field("host_only", &self.host_only)
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

/// Optional HLS/DASH/yt-dlp variant and clip-range selection attached to `AddDownloadParams`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaSelection {
    pub stream_key: String,
    #[serde(default)]
    pub video_variant_id: Option<String>,
    #[serde(default)]
    pub audio_track_id: Option<String>,
    #[serde(default)]
    pub subtitle_track_ids: Vec<String>,
    #[serde(default = "default_media_container")]
    pub container: String,
    /// Optional start timestamp (seconds from 0) for partial `yt-dlp` clip downloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip_start_secs: Option<f64>,
    /// Optional end timestamp (seconds) for partial `yt-dlp` clip downloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip_end_secs: Option<f64>,
    /// When `true` (default for trimmed downloads), passes `--force-keyframes-at-cuts` to `yt-dlp`
    /// so start/end timestamps are exact rather than snapping to keyframes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub force_keyframes_at_cuts: Option<bool>,
}

impl Default for MediaSelection {
    fn default() -> Self {
        Self {
            stream_key: String::new(),
            video_variant_id: None,
            audio_track_id: None,
            subtitle_track_ids: Vec::new(),
            container: default_media_container(),
            clip_start_secs: None,
            clip_end_secs: None,
            force_keyframes_at_cuts: None,
        }
    }
}

fn default_media_container() -> String {
    "mp4".to_string()
}

/// BitTorrent post-completion seeding behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SeedingMode {
    StopAt100,
    #[default]
    SeedUntilRatio,
    SeedUntilTime,
    Unlimited,
}

fn default_ratio_limit_percent() -> u32 {
    100
}

fn default_time_limit_secs() -> u64 {
    3600
}

fn default_max_peers_per_torrent() -> u32 {
    50
}

/// Per-torrent or global default seeding stop policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SeedingPolicy {
    #[serde(default)]
    pub mode: SeedingMode,
    /// Target share ratio in percent (`100` = `1.00x`, `150` = `1.50x`).
    #[serde(default = "default_ratio_limit_percent")]
    pub ratio_limit_percent: u32,
    #[serde(default = "default_time_limit_secs")]
    pub time_limit_secs: u64,
}

impl Default for SeedingPolicy {
    fn default() -> Self {
        Self {
            mode: SeedingMode::SeedUntilRatio,
            ratio_limit_percent: default_ratio_limit_percent(),
            time_limit_secs: default_time_limit_secs(),
        }
    }
}

/// Global BitTorrent engine settings persisted inside `AppSettings`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentSettings {
    #[serde(default)]
    pub default_seeding_policy: SeedingPolicy,
    #[serde(default)]
    pub global_upload_limit_bps: Option<u64>,
    #[serde(default)]
    pub listen_port: Option<u16>,
    #[serde(default = "default_true")]
    pub enable_dht: bool,
    #[serde(default = "default_true")]
    pub enable_pex: bool,
    #[serde(default = "default_true")]
    pub enable_upnp: bool,
    #[serde(default = "default_max_peers_per_torrent")]
    pub max_peers_per_torrent: u32,
    #[serde(default = "default_true")]
    pub clipboard_capture_magnets: bool,
    #[serde(default)]
    pub sequential_default: bool,
}

impl Default for TorrentSettings {
    fn default() -> Self {
        Self {
            default_seeding_policy: SeedingPolicy::default(),
            global_upload_limit_bps: None,
            listen_port: None,
            enable_dht: true,
            enable_pex: true,
            enable_upnp: true,
            max_peers_per_torrent: default_max_peers_per_torrent(),
            clipboard_capture_magnets: true,
            sequential_default: false,
        }
    }
}

/// Single file entry within a BitTorrent torrent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentFileInfo {
    pub index: u32,
    pub path: String,
    pub size_bytes: u64,
    #[serde(default)]
    pub downloaded_bytes: u64,
    #[serde(default = "default_true")]
    pub selected: bool,
    #[serde(default)]
    pub priority: u8,
}

/// Pre-download torrent metadata preview returned to the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentPreview {
    pub info_hash: String,
    pub name: String,
    pub total_bytes: u64,
    pub selected_bytes: u64,
    pub piece_length: u64,
    pub piece_count: u32,
    pub private_torrent: bool,
    pub trackers: Vec<String>,
    pub files: Vec<TorrentFileInfo>,
    #[serde(default)]
    pub disk_free_bytes: Option<u64>,
    #[serde(default)]
    pub duplicate_of_id: Option<Uuid>,
    pub preview_token: String,
}

/// Optional BitTorrent file selection and seeding options attached to `AddDownloadParams`.
/// Custom `Debug` prints `torrent_base64` byte length instead of raw base64.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TorrentSelection {
    #[serde(default)]
    pub info_hash: Option<String>,
    #[serde(default)]
    pub selected_file_indices: Option<Vec<u32>>,
    #[serde(default)]
    pub torrent_base64: Option<String>,
    #[serde(default)]
    pub seeding_policy: Option<SeedingPolicy>,
    #[serde(default)]
    pub sequential: bool,
    #[serde(default)]
    pub preview_token: Option<String>,
}

impl std::fmt::Debug for TorrentSelection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TorrentSelection")
            .field("info_hash", &self.info_hash)
            .field("selected_file_indices", &self.selected_file_indices)
            .field(
                "torrent_base64_bytes",
                &self.torrent_base64.as_ref().map(|s| s.len()),
            )
            .field("seeding_policy", &self.seeding_policy)
            .field("sequential", &self.sequential)
            .field("preview_token", &self.preview_token)
            .finish()
    }
}

/// BitTorrent summary metadata attached to `DownloadSummary` when `source_kind == Torrent`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentSummaryMeta {
    pub info_hash: String,
    pub seeding: bool,
    pub uploaded_bytes: u64,
    pub upload_bps: u64,
    pub ratio_percent: u32,
    pub peers: u32,
    pub seeds: u32,
    pub piece_count: u32,
    pub pieces_completed: u32,
    pub seeding_policy: SeedingPolicy,
    pub private_torrent: bool,
}

/// Live peer telemetry entry shown in the torrent inspector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentPeerInfo {
    pub addr: String,
    #[serde(default)]
    pub client: Option<String>,
    pub dl_bps: u64,
    pub up_bps: u64,
    pub progress_percent: u8,
    pub flags: String,
}

/// Tracker announce status entry shown in the torrent inspector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentTrackerInfo {
    pub url: String,
    pub status: String,
    #[serde(default)]
    pub peers: Option<u32>,
    #[serde(default)]
    pub seeds: Option<u32>,
    #[serde(default)]
    pub next_announce_secs: Option<u64>,
    #[serde(default)]
    pub last_error: Option<String>,
}

/// Detailed BitTorrent state returned inside `DownloadInspectorDetail`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentInspectorDetail {
    pub info_hash: String,
    #[serde(default)]
    pub magnet_uri: Option<String>,
    pub piece_count: u32,
    pub piece_length: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub piece_states: Vec<u8>,
    pub files: Vec<TorrentFileInfo>,
    pub peers: Vec<TorrentPeerInfo>,
    pub trackers: Vec<TorrentTrackerInfo>,
    pub dht_enabled: bool,
    pub pex_enabled: bool,
    pub uploaded_bytes: u64,
    pub upload_bps: u64,
    pub seeding: bool,
    pub seeding_policy: SeedingPolicy,
    pub sequential: bool,
    pub logs: Vec<String>,
}

/// OS `.torrent` file and `magnet:` URI handler registration status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentAssociationStatus {
    pub is_portable: bool,
    pub torrent_registered: bool,
    pub magnet_registered: bool,
    #[serde(default)]
    pub registered_command: Option<String>,
    pub current_exe: String,
}

/// Request payload for `download.add`.
/// Custom `Debug` redacts URL userinfo, sensitive headers, cookies, and proxy credentials.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct AddDownloadParams {
    pub url: String,
    #[serde(default)]
    pub source_page_url: Option<String>,
    #[serde(default)]
    pub filename_override: Option<String>,
    #[serde(default)]
    pub save_dir_override: Option<String>,
    #[serde(default)]
    pub category_override: Option<CategoryKind>,
    #[serde(default = "default_queue_id")]
    pub queue_id: String,
    #[serde(default)]
    pub start_mode: StartMode,
    #[serde(default)]
    pub max_connections: Option<u32>,
    #[serde(default)]
    pub speed_limit_bps: Option<u64>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub cookies: Vec<CookieSpec>,
    #[serde(default)]
    pub expected_checksum: Option<ChecksumSpec>,
    #[serde(default)]
    pub proxy: Option<ProxyConfig>,
    #[serde(default)]
    pub ftp_mode: FtpMode,
    #[serde(default)]
    pub conflict_policy: ConflictPolicy,
    /// When `true` (e.g. Incognito/Private browser tab), headers, cookies, and `source_page_url`
    /// are held strictly in RAM and never written to SQLite (even DPAPI-encrypted).
    #[serde(default)]
    pub ephemeral_session: bool,
    /// Optional HLS/DASH stream variant selection (`docs/PROTOCOL.md` §4.3).
    #[serde(default)]
    pub media_selection: Option<MediaSelection>,
    /// Optional BitTorrent file selection and seeding options.
    #[serde(default)]
    pub torrent_selection: Option<TorrentSelection>,
    /// Optional short-lived opaque token referencing browser-supplied headers/cookies stashed in
    /// engine RAM by `ext.open_add_dialog` so cookies are never exposed to WebView JS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_token: Option<String>,
}

impl std::fmt::Debug for AddDownloadParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AddDownloadParams")
            .field("url", &redact_url_userinfo(&self.url))
            .field(
                "source_page_url",
                &self.source_page_url.as_deref().map(redact_url_userinfo),
            )
            .field("filename_override", &self.filename_override)
            .field("save_dir_override", &self.save_dir_override)
            .field("category_override", &self.category_override)
            .field("queue_id", &self.queue_id)
            .field("start_mode", &self.start_mode)
            .field("max_connections", &self.max_connections)
            .field("speed_limit_bps", &self.speed_limit_bps)
            .field("headers", &RedactedHeaders(&self.headers))
            .field("cookies", &self.cookies)
            .field("expected_checksum", &self.expected_checksum)
            .field("proxy", &self.proxy)
            .field("ftp_mode", &self.ftp_mode)
            .field("conflict_policy", &self.conflict_policy)
            .field("ephemeral_session", &self.ephemeral_session)
            .field("media_selection", &self.media_selection)
            .field("torrent_selection", &self.torrent_selection)
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

fn default_queue_id() -> String {
    "main".to_string()
}

impl AddDownloadParams {
    /// Creates a minimal `AddDownloadParams` for the given URL with sensible defaults.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            source_page_url: None,
            filename_override: None,
            save_dir_override: None,
            category_override: None,
            queue_id: default_queue_id(),
            start_mode: StartMode::Now,
            max_connections: None,
            speed_limit_bps: None,
            headers: HashMap::new(),
            cookies: Vec::new(),
            expected_checksum: None,
            proxy: None,
            ftp_mode: FtpMode::Passive,
            conflict_policy: ConflictPolicy::AutoRename,
            ephemeral_session: false,
            media_selection: None,
            torrent_selection: None,
            session_token: None,
        }
    }
}

/// Canonical summary snapshot of a download item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadSummary {
    pub id: Uuid,
    pub url: String,
    pub source_page_url: Option<String>,
    pub filename: String,
    pub save_dir: String,
    pub category: CategoryKind,
    pub queue_id: String,
    pub state: DownloadState,
    pub total_bytes: Option<u64>,
    pub downloaded_bytes: u64,
    pub resumable: bool,
    pub max_connections: u32,
    pub active_connections: u32,
    pub speed_bps: u64,
    pub eta_seconds: Option<u64>,
    pub speed_limit_bps: Option<u64>,
    pub source_kind: SourceKind,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub expected_checksum: Option<ChecksumSpec>,
    pub error: Option<DownloadErrorInfo>,
    pub link_refresh_armed: bool,
    pub created_at_ms: i64,
    pub completed_at_ms: Option<i64>,
    #[serde(default)]
    pub ephemeral_session: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent: Option<TorrentSummaryMeta>,
}

/// Byte-range segment descriptor for inspector display and persistence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentSpan {
    pub index: u32,
    pub start_byte: u64,
    pub end_byte: u64,
    pub downloaded_bytes: u64,
    pub active: bool,
}

/// Non-committal metadata returned by `download.probe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeResult {
    pub final_url: String,
    pub filename: String,
    pub total_bytes: Option<u64>,
    pub resumable: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_type: Option<String>,
    pub category: CategoryKind,
    #[serde(default)]
    pub disk_free_bytes: Option<u64>,
    #[serde(default)]
    pub duplicate_of_id: Option<Uuid>,
}

/// Detailed inspector snapshot returned by `download.inspect`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadInspectorDetail {
    pub item: DownloadSummary,
    pub segments: Vec<SegmentSpan>,
    /// Request headers with sensitive values (`Authorization`, `Cookie`, etc.) redacted.
    pub request_headers: HashMap<String, String>,
    pub retry_log: Vec<String>,
    pub mux_log: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent: Option<TorrentInspectorDetail>,
}

/// Persisted application settings returned and updated via `settings.get` / `settings.update`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default = "default_accent_hex")]
    pub accent_hex: String,
    #[serde(default = "default_locale")]
    pub locale: String,
    #[serde(default = "default_backdrop_mode")]
    pub backdrop_mode: String,
    #[serde(default = "default_reduced_motion")]
    pub reduced_motion: String,
    #[serde(default = "default_ui_scale_percent")]
    pub ui_scale_percent: u32,
    #[serde(default)]
    pub default_save_dir: String,
    #[serde(default = "default_connections_setting")]
    pub default_connections: u32,
    #[serde(default)]
    pub global_speed_limit_bps: Option<u64>,
    #[serde(default = "default_true")]
    pub auto_route_categories: bool,
    #[serde(default)]
    pub default_proxy: Option<ProxyConfig>,
    #[serde(default)]
    pub antivirus: AntivirusConfig,
    #[serde(default)]
    pub capture_extensions: Vec<String>,
    #[serde(default)]
    pub bypass_domains: Vec<String>,
    #[serde(default)]
    pub clipboard_watcher: bool,
    #[serde(default)]
    pub show_drop_basket: bool,
    #[serde(default = "default_true")]
    pub show_complete_dialog: bool,
    #[serde(default = "default_true")]
    pub close_to_tray: bool,
    #[serde(default)]
    pub launch_on_startup: bool,
    #[serde(default = "default_toolbar_items")]
    pub toolbar_items: Vec<String>,
    #[serde(default)]
    pub ffmpeg_path: Option<String>,
    #[serde(default)]
    pub ytdlp_path: Option<String>,
    #[serde(default)]
    pub quickjs_path: Option<String>,
    #[serde(default = "default_true")]
    pub ytdlp_enabled: bool,
    #[serde(default)]
    pub torrent: TorrentSettings,
}

fn default_theme() -> String {
    "system".to_string()
}

fn default_accent_hex() -> String {
    "#71717A".to_string()
}

fn default_locale() -> String {
    "en".to_string()
}

fn default_backdrop_mode() -> String {
    "auto".to_string()
}

fn default_reduced_motion() -> String {
    "system".to_string()
}

fn default_ui_scale_percent() -> u32 {
    100
}

fn default_connections_setting() -> u32 {
    8
}

fn default_toolbar_items() -> Vec<String> {
    vec![
        "add_url".to_string(),
        "resume".to_string(),
        "pause".to_string(),
        "stop_all".to_string(),
        "delete".to_string(),
        "batch".to_string(),
        "scheduler".to_string(),
        "grabber".to_string(),
        "settings".to_string(),
    ]
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme: default_theme(),
            accent_hex: default_accent_hex(),
            locale: default_locale(),
            backdrop_mode: default_backdrop_mode(),
            reduced_motion: default_reduced_motion(),
            ui_scale_percent: default_ui_scale_percent(),
            default_save_dir: String::new(),
            default_connections: default_connections_setting(),
            global_speed_limit_bps: None,
            auto_route_categories: true,
            default_proxy: None,
            antivirus: AntivirusConfig::default(),
            capture_extensions: Vec::new(),
            bypass_domains: Vec::new(),
            clipboard_watcher: false,
            show_drop_basket: false,
            show_complete_dialog: true,
            close_to_tray: true,
            launch_on_startup: false,
            toolbar_items: default_toolbar_items(),
            ffmpeg_path: None,
            ytdlp_path: None,
            quickjs_path: None,
            ytdlp_enabled: true,
            torrent: TorrentSettings::default(),
        }
    }
}

/// Request payload sent by the browser extension over Native Messaging for `ext.intercept_download`.
/// Custom `Debug` redacts URL userinfo, sensitive headers, and cookies.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtInterceptParams {
    pub url: String,
    #[serde(default)]
    pub final_url: Option<String>,
    #[serde(default = "default_http_get")]
    pub method: String,
    #[serde(default)]
    pub tab_url: Option<String>,
    #[serde(default)]
    pub tab_title: Option<String>,
    #[serde(default)]
    pub referrer: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub suggested_filename: Option<String>,
    #[serde(default)]
    pub content_length: Option<u64>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub request_headers: HashMap<String, String>,
    #[serde(default)]
    pub cookies: Vec<CookieSpec>,
    #[serde(default)]
    pub ephemeral_session: bool,
    #[serde(default = "default_ui_behavior")]
    pub ui_behavior: String,
}

fn default_http_get() -> String {
    "GET".to_string()
}

fn default_ui_behavior() -> String {
    "auto_start".to_string()
}

impl std::fmt::Debug for ExtInterceptParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtInterceptParams")
            .field("url", &redact_url_userinfo(&self.url))
            .field(
                "final_url",
                &self.final_url.as_deref().map(redact_url_userinfo),
            )
            .field("method", &self.method)
            .field("tab_url", &self.tab_url.as_deref().map(redact_url_userinfo))
            .field("suggested_filename", &self.suggested_filename)
            .field("content_length", &self.content_length)
            .field("request_headers", &RedactedHeaders(&self.request_headers))
            .field("cookies", &self.cookies)
            .field("ephemeral_session", &self.ephemeral_session)
            .field("ui_behavior", &self.ui_behavior)
            .finish()
    }
}

/// Decision returned by `ext.intercept_download`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtInterceptAction {
    TakeOver,
    MatchedRefresh,
    Ignore,
}

/// Response payload returned to the browser extension from `ext.intercept_download`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtInterceptResult {
    pub action: ExtInterceptAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Active expired-link refresh watcher exposed to the desktop UI and browser extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkRefreshWatcherInfo {
    pub download_id: Uuid,
    pub source_page_url: Option<String>,
    pub filename: String,
    pub total_bytes: Option<u64>,
    pub etag: Option<String>,
    pub armed_at_ms: i64,
    pub expires_at_ms: i64,
}

/// Supported Windows browsers for Native Messaging Host registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserTarget {
    Chrome,
    Edge,
    Brave,
    Firefox,
}

/// Registration status for a single browser's Native Messaging Host entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserRegistrationStatus {
    pub browser: BrowserTarget,
    pub registry_key: String,
    pub manifest_path: String,
    pub installed: bool,
    pub manifest_exists: bool,
    pub host_binary_exists: bool,
    #[serde(default)]
    pub path_matches_current: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registered_host_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
}

/// Aggregate status of Windows Native Messaging Host integration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserIntegrationStatus {
    pub host_name: String,
    pub host_binary_path: String,
    pub browsers: Vec<BrowserRegistrationStatus>,
}

/// Stream container/manifest classification for media detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaStreamKind {
    Hls,
    Dash,
    Progressive,
    #[serde(alias = "ytdlp", alias = "yt_dlp")]
    Extractor,
}

/// Single video quality variant parsed from an HLS master playlist or DASH MPD.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaVideoVariant {
    pub variant_id: String,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub fps: Option<f64>,
    pub vcodec: String,
    #[serde(default)]
    pub acodec: Option<String>,
    pub bandwidth_bps: u64,
    #[serde(default)]
    pub estimated_bytes: Option<u64>,
}

/// Isolated audio rendition parsed from an HLS `#EXT-X-MEDIA` or DASH `AdaptationSet`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaAudioTrack {
    pub track_id: String,
    pub language: String,
    pub label: String,
    pub acodec: String,
    pub bandwidth_bps: u64,
}

/// Subtitle/caption track parsed from an HLS or DASH manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaSubtitleTrack {
    pub track_id: String,
    pub language: String,
    pub label: String,
    pub format: String,
}

/// Parsed HLS/DASH/progressive media manifest summary (`docs/PROTOCOL.md` §4.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaManifestSummary {
    pub stream_key: String,
    pub stream_type: MediaStreamKind,
    pub manifest_url: String,
    pub title: String,
    #[serde(default)]
    pub thumbnail: Option<String>,
    #[serde(default)]
    pub duration_seconds: Option<f64>,
    #[serde(default)]
    pub is_live: bool,
    #[serde(default)]
    pub drm_protected: bool,
    #[serde(default)]
    pub drm_system: Option<String>,
    #[serde(default)]
    pub aes_128_encrypted: bool,
    #[serde(default)]
    pub video_variants: Vec<MediaVideoVariant>,
    #[serde(default)]
    pub audio_tracks: Vec<MediaAudioTrack>,
    #[serde(default)]
    pub subtitle_tracks: Vec<MediaSubtitleTrack>,
}

/// Single entry discovered by `media.probe_playlist` (`yt-dlp --flat-playlist`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaylistEntry {
    pub index: u32,
    pub id: String,
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub duration_seconds: Option<f64>,
    #[serde(default)]
    pub thumbnail: Option<String>,
    #[serde(default)]
    pub uploader: Option<String>,
}

/// Expanded playlist/channel metadata returned by `media.probe_playlist`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaPlaylistSummary {
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub uploader: Option<String>,
    #[serde(default)]
    pub entries: Vec<PlaylistEntry>,
}

/// Request payload sent by `@zing/extension` for `ext.report_media_stream`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtReportMediaStreamParams {
    #[serde(default)]
    pub tab_id: i64,
    #[serde(default)]
    pub tab_url: Option<String>,
    #[serde(default)]
    pub page_title: Option<String>,
    pub manifest_url: String,
    pub stream_type: MediaStreamKind,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub content_length: Option<u64>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub cookies: Vec<CookieSpec>,
    #[serde(default)]
    pub ephemeral_session: bool,
}

impl std::fmt::Debug for ExtReportMediaStreamParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtReportMediaStreamParams")
            .field("tab_id", &self.tab_id)
            .field("tab_url", &self.tab_url.as_deref().map(redact_url_userinfo))
            .field("page_title", &self.page_title)
            .field("manifest_url", &redact_url_userinfo(&self.manifest_url))
            .field("stream_type", &self.stream_type)
            .field("mime_type", &self.mime_type)
            .field("content_length", &self.content_length)
            .field("headers", &RedactedHeaders(&self.headers))
            .field("cookies", &self.cookies)
            .field("ephemeral_session", &self.ephemeral_session)
            .finish()
    }
}

/// Request payload sent by `@zing/extension` for `ext.open_add_dialog` (e.g., clicking "Trim / Clip"
/// in the floating video pill to open Zing's Download File Info modal pre-filled).
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtOpenAddDialogParams {
    pub url: String,
    #[serde(default)]
    pub source_page_url: Option<String>,
    #[serde(default)]
    pub manifest: Option<MediaManifestSummary>,
    #[serde(default)]
    pub focus_trim: bool,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub cookies: Vec<CookieSpec>,
    #[serde(default)]
    pub ephemeral_session: bool,
}

impl std::fmt::Debug for ExtOpenAddDialogParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtOpenAddDialogParams")
            .field("url", &redact_url_userinfo(&self.url))
            .field(
                "source_page_url",
                &self.source_page_url.as_deref().map(redact_url_userinfo),
            )
            .field("has_manifest", &self.manifest.is_some())
            .field("focus_trim", &self.focus_trim)
            .field("headers", &RedactedHeaders(&self.headers))
            .field("cookies", &self.cookies)
            .field("ephemeral_session", &self.ephemeral_session)
            .finish()
    }
}

/// Predefined Site Grabber wizard templates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum GrabberTemplate {
    #[default]
    AllImages,
    AllMedia,
    AllDocuments,
    OfflineMirror,
    Custom,
}

/// Domain traversal scope for the website spider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DomainScope {
    #[default]
    SameDomain,
    AllowSubdomains,
    ExternalLimited,
}

/// Periodic synchronization schedule cadence for Grabber Projects and tracked URLs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SyncFrequency {
    #[default]
    Manual,
    Hourly,
    Daily,
    Weekly,
}

impl SyncFrequency {
    /// Returns the interval in milliseconds between scheduled sync runs, or `None` for `Manual`.
    pub fn interval_ms(self) -> Option<i64> {
        match self {
            Self::Manual => None,
            Self::Hourly => Some(60 * 60 * 1000),
            Self::Daily => Some(24 * 60 * 60 * 1000),
            Self::Weekly => Some(7 * 24 * 60 * 60 * 1000),
        }
    }
}

/// Periodic synchronization schedule state attached to a Grabber Project or tracked URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PeriodicSyncConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub frequency: SyncFrequency,
    #[serde(default)]
    pub last_sync_ms: Option<i64>,
    #[serde(default)]
    pub next_sync_ms: Option<i64>,
}

/// Lifecycle state of a Site Grabber project run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum GrabberRunState {
    #[default]
    Idle,
    Crawling,
    Downloading,
    Rewriting,
    Completed,
    Cancelled,
    Error,
}

fn default_max_depth() -> u32 {
    2
}

fn default_external_max_depth() -> u32 {
    1
}

fn default_grabber_concurrency() -> u32 {
    4
}

fn default_request_delay_ms() -> u64 {
    150
}

fn default_grabber_max_files() -> u32 {
    500
}

/// Persisted Site Grabber project configuration and last-run progress summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrabberProject {
    pub id: String,
    pub name: String,
    pub start_url: String,
    pub save_dir: String,
    #[serde(default)]
    pub template: GrabberTemplate,
    #[serde(default = "default_max_depth")]
    pub max_depth: u32,
    #[serde(default)]
    pub domain_scope: DomainScope,
    #[serde(default = "default_external_max_depth")]
    pub external_max_depth: u32,
    #[serde(default)]
    pub include_extensions: Vec<String>,
    #[serde(default)]
    pub exclude_extensions: Vec<String>,
    #[serde(default)]
    pub include_mime_patterns: Vec<String>,
    #[serde(default)]
    pub exclude_mime_patterns: Vec<String>,
    #[serde(default)]
    pub min_file_bytes: Option<u64>,
    #[serde(default)]
    pub max_file_bytes: Option<u64>,
    #[serde(default = "default_true")]
    pub respect_robots_txt: bool,
    #[serde(default = "default_grabber_concurrency")]
    pub concurrency: u32,
    #[serde(default = "default_request_delay_ms")]
    pub request_delay_ms: u64,
    #[serde(default = "default_grabber_max_files")]
    pub max_files: u32,
    #[serde(default)]
    pub rewrite_links_offline: bool,
    #[serde(default)]
    pub sync: PeriodicSyncConfig,
    #[serde(default)]
    pub state: GrabberRunState,
    #[serde(default)]
    pub pages_crawled: u32,
    #[serde(default)]
    pub assets_matched: u32,
    #[serde(default)]
    pub assets_downloaded: u32,
    #[serde(default)]
    pub assets_skipped_unchanged: u32,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub last_run_at_ms: Option<i64>,
}

/// Discovered remote link recorded on a mirrored HTML/CSS `GrabberAsset` so
/// `304 Not Modified` sync runs traverse the original remote URLs instead of rewritten local paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrabberDiscoveredLink {
    pub url: String,
    #[serde(default)]
    pub is_embedded_asset: bool,
}

/// Metadata for a single asset discovered or mirrored by a Site Grabber project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrabberAsset {
    pub url: String,
    pub local_rel_path: String,
    #[serde(default)]
    pub content_type: Option<String>,
    #[serde(default)]
    pub size_bytes: Option<u64>,
    #[serde(default)]
    pub depth: u32,
    pub status: String,
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub last_modified: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub discovered_links: Vec<GrabberDiscoveredLink>,
}

/// Summary report emitted upon completion of a Site Grabber run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrabberRunReport {
    pub project_id: String,
    pub state: GrabberRunState,
    pub pages_crawled: u32,
    pub assets_matched: u32,
    pub assets_downloaded: u32,
    pub assets_skipped_unchanged: u32,
    pub links_rewritten: u32,
    #[serde(default)]
    pub assets: Vec<GrabberAsset>,
    #[serde(default)]
    pub error: Option<String>,
}

/// Individual URL tracked for periodic conditional synchronization (`If-None-Match` / `If-Modified-Since` / `HEAD`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncTrackedUrl {
    pub id: String,
    pub url: String,
    #[serde(default)]
    pub filename: Option<String>,
    pub save_dir: String,
    #[serde(default = "default_queue_id")]
    pub queue_id: String,
    #[serde(default)]
    pub sync: PeriodicSyncConfig,
    #[serde(default)]
    pub last_etag: Option<String>,
    #[serde(default)]
    pub last_modified: Option<String>,
    #[serde(default)]
    pub last_content_length: Option<u64>,
    #[serde(default = "default_sync_status")]
    pub last_status: String,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub last_download_id: Option<Uuid>,
    #[serde(default)]
    pub created_at_ms: i64,
}

fn default_sync_status() -> String {
    "never".to_string()
}

/// Result returned when checking/syncing a single tracked URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncCheckOutcome {
    pub id: String,
    pub url: String,
    pub updated: bool,
    pub status: String,
    #[serde(default)]
    pub download_id: Option<Uuid>,
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub last_modified: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

/// Managed third-party media tool identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaToolKind {
    Ytdlp,
    Ffmpeg,
    Quickjs,
}

/// Resolution source for an external media tool binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaToolSource {
    Custom,
    Managed,
    Bundled,
    Path,
    Missing,
}

/// Progress stage reported by `evt.tools_install_progress`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolInstallStage {
    Resolving,
    Downloading,
    Verifying,
    Extracting,
    Completed,
    Error,
}

/// Resolved status of one managed/discovered media tool (`tools.status`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaToolStatusEntry {
    pub tool: MediaToolKind,
    pub installed: bool,
    pub source: MediaToolSource,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub managed_version: Option<String>,
    #[serde(default)]
    pub latest_version: Option<String>,
    #[serde(default)]
    pub up_to_date: Option<bool>,
    #[serde(default)]
    pub installed_at_ms: Option<i64>,
}

/// Aggregate status of all managed media tools returned by `tools.status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaToolsStatus {
    pub managed_dir: String,
    pub installing: bool,
    pub ytdlp: MediaToolStatusEntry,
    pub ffmpeg: MediaToolStatusEntry,
    pub quickjs: MediaToolStatusEntry,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_v1_0_1_settings_with_deno_path_deserialize_cleanly() {
        let legacy_json = r#"{
            "theme": "dark",
            "default_connections": 8,
            "ffmpeg_path": "C:\\Tools\\ffmpeg.exe",
            "ytdlp_path": "C:\\Tools\\yt-dlp.exe",
            "deno_path": "C:\\Users\\alice\\AppData\\Local\\Zing\\bin\\deno.exe",
            "ytdlp_enabled": true
        }"#;
        let parsed: AppSettings =
            serde_json::from_str(legacy_json).expect("legacy 1.0.1 AppSettings must deserialize");
        assert_eq!(parsed.theme, "dark");
        assert_eq!(parsed.ffmpeg_path.as_deref(), Some("C:\\Tools\\ffmpeg.exe"));
        assert_eq!(parsed.ytdlp_path.as_deref(), Some("C:\\Tools\\yt-dlp.exe"));
        assert_eq!(
            parsed.quickjs_path, None,
            "legacy deno_path must be silently ignored and never copied into quickjs_path"
        );
    }

    #[test]
    fn media_tool_kind_serializes_quickjs() {
        assert_eq!(
            serde_json::to_string(&MediaToolKind::Quickjs).expect("serialize Quickjs"),
            "\"quickjs\""
        );
        assert_eq!(
            serde_json::from_str::<MediaToolKind>("\"quickjs\"").expect("deserialize quickjs"),
            MediaToolKind::Quickjs
        );
    }
}
