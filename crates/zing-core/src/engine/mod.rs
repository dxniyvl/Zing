pub mod segment;
pub mod supervisor;
pub mod telemetry;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{Local, Utc};
use reqwest::Client;
use serde_json::Value;
use tokio::sync::{Notify, broadcast, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zing_ipc::{
    AddDownloadParams, AntivirusConfig, AppSettings, CategoryKind, CategoryRule, ConflictPolicy,
    CookieSpec, CreateScheduledDownloadParams, DownloadInspectorDetail, DownloadState,
    DownloadSummary, ExtInterceptAction, ExtInterceptParams, ExtInterceptResult, FtpMode,
    GrabberAsset, GrabberProject, GrabberRunReport, GrabberRunState, LinkRefreshWatcherInfo,
    PostQueueAction, ProbeResult, ProgressTick, ProxyConfig, QueueConfig, ScheduledDownload,
    ScheduledDownloadStatus, SeedingPolicy, SegmentSpan, ServerEvent, SourceKind, StartMode,
    SyncCheckOutcome, SyncFrequency, SyncTrackedUrl, TelemetryMode, TorrentFileInfo,
    TorrentInspectorDetail, TorrentPeerInfo, TorrentPreview, TorrentSelection, TorrentSettings,
    TorrentTrackerInfo, ZipArchivePreview, ZipEntryInfo, is_sensitive_header_name,
    redact_url_userinfo,
};
#[cfg(windows)]
use zing_ipc::SingleInstanceGuard;

use crate::categories::{match_category, resolve_category_save_dir};
use crate::engine::supervisor::{PendingSyncCommit, SupervisorConfig, run_download_supervisor};
use crate::engine::telemetry::{ActiveTelemetry, TelemetryController};
use crate::error::CoreError;
use crate::limiter::{HierarchicalLimiter, TokenBucket};
use crate::link_refresh::{
    DEFAULT_REFRESH_TTL_MS, RefreshCandidate, score_refresh_candidate, verify_canary_integrity,
};
use crate::net::auth::build_basic_header;
use crate::net::{build_http_client, build_http1_bulk_client};
use crate::net::probe::{
    infer_category, percent_decode, probe_url_with_context, sanitize_windows_filename,
};
use crate::net::proxy::{
    build_http_client_with_proxy_and_roots, build_http1_bulk_client_with_proxy_and_roots,
};
use crate::scheduler::{
    PowerActionExecutor, ScheduleDecision, WindowsPowerExecutor, active_window_key,
    disarm_one_shot, evaluate_schedule_window,
};
use crate::storage::db::{
    PersistedDownload, StateDb, redact_error_for_ephemeral, scrub_urls_for_ephemeral,
};
use crate::storage::file::{free_disk_space_bytes, part_path_for};
use crate::storage::vault::{CredentialEntry, CredentialScope, CredentialVault};
use crate::zip_preview::{extract_zip_entry, extract_zip_entry_to_root, zip_preview};

/// Eviction TTL for staged torrent file selections waiting for task start (1 hour).
const PENDING_TORRENT_SELECTION_TTL: Duration = Duration::from_secs(3600);

fn prune_pending_selections_locked(
    guard: &mut HashMap<Uuid, (TorrentSelection, std::time::Instant)>,
) -> std::time::Instant {
    let now = std::time::Instant::now();
    guard.retain(|_, (_, inserted_at)| {
        now.saturating_duration_since(*inserted_at) < PENDING_TORRENT_SELECTION_TTL
    });
    now
}

/// Configuration for initializing `DownloadEngine`.
#[derive(Clone)]
pub struct EngineConfig {
    pub db_path: PathBuf,
    pub default_save_dir: PathBuf,
    pub default_connections: u32,
    pub max_retries: u32,
    pub retry_base_delay_ms: u64,
    pub checkpoint_interval_ms: u64,
    pub global_speed_limit_bps: Option<u64>,
    pub default_proxy: Option<ProxyConfig>,
    pub auto_route_categories: bool,
    pub antivirus: AntivirusConfig,
    pub scheduler_tick_ms: u64,
    /// When `false` (default), post-queue power actions (Sleep/Hibernate/Shutdown/etc.) are
    /// suppressed if 0 items completed and every item in the run ended in `Error`.
    pub trigger_post_action_on_all_failed: bool,
    pub power_executor: Arc<dyn PowerActionExecutor>,
    /// Optional override for the managed media tools directory (defaults to `%LOCALAPPDATA%\Zing\bin`).
    pub managed_tools_dir: Option<PathBuf>,
    /// Optional bundled app resources directory (e.g. Tauri `app.path().resource_dir()`).
    pub resource_dir: Option<PathBuf>,
    /// Optional override for upstream managed tool endpoints (used in deterministic tests).
    pub tool_endpoints: Option<crate::media::ToolEndpoints>,
    /// Optional extra DER root CA certificates trusted by HTTP clients (used in tests/private CAs).
    pub extra_ca_der: Vec<Vec<u8>>,
    /// Optional allocator / host-level memory trim hook invoked after idle cache and SQLite trims.
    pub on_idle_trim: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl std::fmt::Debug for EngineConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineConfig")
            .field("db_path", &self.db_path)
            .field("default_save_dir", &self.default_save_dir)
            .field("default_connections", &self.default_connections)
            .field("max_retries", &self.max_retries)
            .field("retry_base_delay_ms", &self.retry_base_delay_ms)
            .field("checkpoint_interval_ms", &self.checkpoint_interval_ms)
            .field("global_speed_limit_bps", &self.global_speed_limit_bps)
            .field("default_proxy", &self.default_proxy)
            .field("auto_route_categories", &self.auto_route_categories)
            .field("antivirus", &self.antivirus)
            .field("scheduler_tick_ms", &self.scheduler_tick_ms)
            .field(
                "trigger_post_action_on_all_failed",
                &self.trigger_post_action_on_all_failed,
            )
            .field("managed_tools_dir", &self.managed_tools_dir)
            .field("resource_dir", &self.resource_dir)
            .field("tool_endpoints", &self.tool_endpoints)
            .field("extra_ca_der_count", &self.extra_ca_der.len())
            .field("has_on_idle_trim", &self.on_idle_trim.is_some())
            .finish()
    }
}

impl EngineConfig {
    pub fn new(db_path: PathBuf, default_save_dir: PathBuf) -> Self {
        Self {
            db_path,
            default_save_dir,
            default_connections: 8,
            max_retries: 8,
            retry_base_delay_ms: 80,
            checkpoint_interval_ms: 1000,
            global_speed_limit_bps: None,
            default_proxy: None,
            auto_route_categories: true,
            antivirus: AntivirusConfig::default(),
            scheduler_tick_ms: 500,
            trigger_post_action_on_all_failed: false,
            power_executor: WindowsPowerExecutor::arc(),
            managed_tools_dir: None,
            resource_dir: None,
            tool_endpoints: None,
            extra_ca_der: Vec::new(),
            on_idle_trim: None,
        }
    }
}

/// Query filters and cursor pagination parameters for `download.list`.
#[derive(Debug, Clone, Default)]
pub struct ListDownloadsQuery {
    pub filter_state: Option<DownloadState>,
    pub category: Option<CategoryKind>,
    pub queue_id: Option<String>,
    pub search: Option<String>,
    pub cursor: Option<Uuid>,
    pub limit: Option<usize>,
}

/// Redacts URL, source page, filename, save directory, error details, and torrent infohash
/// from a `DownloadSummary` before broadcasting on the global IPC `EventBus` when `ephemeral_session == true`.
pub(crate) fn redact_summary_for_event(summary: &DownloadSummary) -> DownloadSummary {
    if !summary.ephemeral_session {
        return summary.clone();
    }
    let mut safe = summary.clone();
    safe.url = "ephemeral://redacted".to_string();
    safe.source_page_url = None;
    let orig_filename = summary.filename.as_str();
    let orig_save_dir = summary.save_dir.as_str();
    if !safe.filename.is_empty() {
        safe.filename = "ephemeral".to_string();
    }
    safe.save_dir.clear();
    safe.error = safe.error.as_ref().map(|err| {
        let mut scrubbed = redact_error_for_ephemeral(err);
        if !orig_filename.is_empty() {
            scrubbed.message = scrubbed.message.replace(orig_filename, "ephemeral");
        }
        if !orig_save_dir.is_empty() {
            scrubbed.message = scrubbed.message.replace(orig_save_dir, "ephemeral");
        }
        scrubbed
    });
    if let Some(ref mut tm) = safe.torrent {
        tm.info_hash = "ephemeral".to_string();
    }
    safe
}

pub(crate) fn emit_item_added(events_tx: &broadcast::Sender<ServerEvent>, summary: &DownloadSummary) {
    let _ = events_tx.send(ServerEvent::ItemAdded {
        item: redact_summary_for_event(summary),
    });
}

pub(crate) fn emit_state_changed(
    events_tx: &broadcast::Sender<ServerEvent>,
    id: Uuid,
    prev_state: DownloadState,
    summary: &DownloadSummary,
) {
    let _ = events_tx.send(ServerEvent::StateChanged {
        id,
        prev_state,
        item: redact_summary_for_event(summary),
    });
}

#[derive(Clone)]
struct EphemeralSecrets {
    url: String,
    headers: HashMap<String, String>,
    cookies: Vec<CookieSpec>,
    media_selection: Option<zing_ipc::MediaSelection>,
    torrent_selection: Option<TorrentSelection>,
}

impl std::fmt::Debug for EphemeralSecrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EphemeralSecrets")
            .field("url", &zing_ipc::redact_url_userinfo(&self.url))
            .field("headers", &zing_ipc::RedactedHeaders(&self.headers))
            .field("cookie_count", &self.cookies.len())
            .field("has_media_selection", &self.media_selection.is_some())
            .field("has_torrent_selection", &self.torrent_selection.is_some())
            .finish()
    }
}

impl Drop for EphemeralSecrets {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.url.zeroize();
        for (_, mut v) in self.headers.drain() {
            v.zeroize();
        }
        for c in &mut self.cookies {
            c.name.zeroize();
            c.value.zeroize();
            c.domain.zeroize();
            c.path.zeroize();
        }
    }
}

const PROMPT_SESSION_TTL: Duration = Duration::from_secs(600);
const MAX_PENDING_PROMPT_SESSIONS: usize = 16;
const ZIP_PREVIEW_CACHE_TTL: Duration = Duration::from_secs(900);
const MAX_ZIP_PREVIEW_CACHE: usize = 16;

struct CachedZipPreview {
    url: String,
    entries: Vec<ZipEntryInfo>,
    created_at: Instant,
}

/// Short-lived RAM-only browser headers & cookies stashed by `ext.open_add_dialog` so
/// `AddDownloadModal` can submit or re-probe authenticated video pages without exposing raw
/// browser cookies to WebView JS.
#[derive(Clone)]
struct PendingPromptSession {
    headers: HashMap<String, String>,
    cookies: Vec<CookieSpec>,
    ephemeral_session: bool,
    created_at: Instant,
}

impl Drop for PendingPromptSession {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        for (_, mut v) in self.headers.drain() {
            v.zeroize();
        }
        for c in &mut self.cookies {
            c.name.zeroize();
            c.value.zeroize();
            c.domain.zeroize();
            c.path.zeroize();
        }
    }
}

#[derive(Debug, Clone, Default)]
struct YtDlpStatusCache {
    probed_path: Option<PathBuf>,
    available: bool,
    version: Option<String>,
}

#[derive(Debug, Default, Clone, Copy)]
struct QueueRunStats {
    started: u32,
    completed: u32,
    failed: u32,
    paused: u32,
}

struct RunningTask {
    run_id: u64,
    queue_id: Arc<Mutex<String>>,
    source_kind: SourceKind,
    cancel: CancellationToken,
    handle: Option<JoinHandle<()>>,
    done_rx: tokio::sync::watch::Receiver<bool>,
    item_limiter: Arc<TokenBucket>,
    max_connections: Arc<AtomicU32>,
    max_connections_notify: Arc<Notify>,
}

struct RunningTaskExitGuard {
    inner_weak: std::sync::Weak<EngineInner>,
    id: Uuid,
    run_id: u64,
    done_tx: tokio::sync::watch::Sender<bool>,
}

impl Drop for RunningTaskExitGuard {
    fn drop(&mut self) {
        if let Some(inner) = self.inner_weak.upgrade()
            && let Ok(mut guard) = inner.running.lock()
            && guard.get(&self.id).is_some_and(|t| t.run_id == self.run_id)
        {
            guard.remove(&self.id);
        }
        let _ = self.done_tx.send(true);
    }
}

struct RuntimeSettings {
    default_save_dir: PathBuf,
    default_connections: u32,
    auto_route_categories: bool,
    default_proxy: Option<ProxyConfig>,
    ffmpeg_path: Option<String>,
    ytdlp_path: Option<String>,
    quickjs_path: Option<String>,
    ytdlp_enabled: bool,
    torrent: TorrentSettings,
}

struct EngineInner {
    cfg: EngineConfig,
    runtime_settings: Mutex<RuntimeSettings>,
    ytdlp_status: Mutex<YtDlpStatusCache>,
    quickjs_status: Mutex<YtDlpStatusCache>,
    tools_manager: Arc<crate::media::ToolsManager>,
    client: Client,
    bulk_client: Client,
    /// Declared BEFORE `_instance_guard` so SQLite connections close before releasing the OS mutex.
    db: StateDb,
    #[cfg(windows)]
    _instance_guard: Option<SingleInstanceGuard>,
    global_limiter: Arc<TokenBucket>,
    queue_limiters: Mutex<HashMap<String, Arc<TokenBucket>>>,
    active_ytdlp_global: Arc<AtomicU32>,
    active_ytdlp_queues: Mutex<HashMap<String, Arc<AtomicU32>>>,
    next_run_id: AtomicU64,
    running: Mutex<HashMap<Uuid, RunningTask>>,
    item_lifecycle_locks: Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>,
    promote_lock: tokio::sync::Mutex<()>,
    active_telemetry: Arc<Mutex<HashMap<Uuid, Arc<ActiveTelemetry>>>>,
    queued_count: Arc<AtomicU32>,
    telemetry_ctrl: Arc<TelemetryController>,
    events_tx: broadcast::Sender<ServerEvent>,
    antivirus: Mutex<AntivirusConfig>,
    scheduler_wake: Arc<Notify>,
    queue_run_stats: Mutex<HashMap<String, QueueRunStats>>,
    suppressed_schedule_windows: Mutex<HashMap<String, String>>,
    post_action_seq: AtomicU64,
    post_action_cancels: Mutex<HashMap<String, (u64, CancellationToken)>>,
    /// RAM-only headers & cookies for `ephemeral_session == true` downloads (never persisted to SQLite).
    ephemeral_secrets: Mutex<HashMap<Uuid, EphemeralSecrets>>,
    /// Short-lived RAM-only browser sessions keyed by opaque token for `ext.open_add_dialog`.
    pending_prompt_sessions: Mutex<HashMap<String, PendingPromptSession>>,
    /// Armed expired-link refresh watchers (`download_id -> watcher`).
    refresh_watchers: Mutex<HashMap<Uuid, LinkRefreshWatcherInfo>>,
    /// Active Site Grabber crawl cancellation tokens (`project_id -> (run_id, token)`).
    running_grabbers: Mutex<HashMap<String, (Uuid, CancellationToken)>>,
    /// Active periodic sync item checks (`sync_id`) to prevent concurrent overwrite races.
    running_syncs: Mutex<std::collections::HashSet<String>>,
    /// Bounded concurrency gates for background periodic syncs and scheduled Site Grabber crawls
    /// to prevent wake-from-sleep thundering-herd spikes.
    bg_sync_sem: Arc<tokio::sync::Semaphore>,
    bg_grabber_sem: Arc<tokio::sync::Semaphore>,
    /// Pending validator commits (`download_id -> PendingSyncCommit`) committed only once the sync download completes.
    pending_sync_commits: Arc<Mutex<HashMap<Uuid, PendingSyncCommit>>>,
    torrent_runtime: tokio::sync::Mutex<Option<Arc<crate::torrent::runtime::TorrentRuntime>>>,
    torrent_runtime_active: AtomicBool,
    torrent_preview_gen: AtomicU64,
    torrent_preview_cache: Arc<crate::torrent::preview::PreviewCache>,
    pending_torrent_selections: Mutex<HashMap<Uuid, (TorrentSelection, std::time::Instant)>>,
    zip_previews: Mutex<HashMap<String, CachedZipPreview>>,
    idle_trim_seq: AtomicU64,
    shutdown: CancellationToken,
}

/// Core headless download engine owning HTTP/FTP pool, SQLite WAL state, queues/scheduler,
/// categories, antivirus scanner, limiters, and telemetry.
pub struct DownloadEngine {
    inner: Arc<EngineInner>,
}

impl DownloadEngine {
    /// Creates a new `DownloadEngine`, opens SQLite WAL, recovers interrupted rows, and spawns
    /// background telemetry & queue scheduler loops.
    pub fn new(cfg: EngineConfig) -> Result<Self, CoreError> {
        #[cfg(windows)]
        {
            Self::new_internal(cfg, None)
        }
        #[cfg(not(windows))]
        {
            Self::new_internal(cfg)
        }
    }

    /// Creates a `DownloadEngine` bound to an acquired `SingleInstanceGuard`, guaranteeing the
    /// SQLite database is closed before the OS single-instance mutex is released on drop.
    #[cfg(windows)]
    pub fn new_with_guard(
        cfg: EngineConfig,
        guard: SingleInstanceGuard,
    ) -> Result<Self, CoreError> {
        Self::new_internal(cfg, Some(guard))
    }

    fn new_internal(
        cfg: EngineConfig,
        #[cfg(windows)] instance_guard: Option<SingleInstanceGuard>,
    ) -> Result<Self, CoreError> {
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(CoreError::Internal(
                "DownloadEngine::new must be called within an active Tokio runtime context"
                    .to_string(),
            ));
        }

        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        crate::media::ytdlp::cleanup_stale_temp_cookie_files();
        let extra_ca_refs: Vec<&[u8]> = cfg.extra_ca_der.iter().map(Vec::as_slice).collect();
        let client = if extra_ca_refs.is_empty() {
            build_http_client()?
        } else {
            build_http_client_with_proxy_and_roots(None, &extra_ca_refs)?
        };
        let bulk_client = if extra_ca_refs.is_empty() {
            build_http1_bulk_client()?
        } else {
            build_http1_bulk_client_with_proxy_and_roots(None, &extra_ca_refs)?
        };
        let db = StateDb::open_with_save_dir(&cfg.db_path, &cfg.default_save_dir)?;
        db.recover_interrupted_on_startup()?;
        let initial_queued = db.count_queued_downloads().unwrap_or(0);
        let persisted_settings = db.load_settings().ok().flatten();
        cleanup_stale_zing_temp_dirs(
            &cfg.default_save_dir,
            persisted_settings
                .as_ref()
                .map(|s| s.default_save_dir.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(Path::new),
            &db,
        );

        let effective_global_limit = cfg
            .global_speed_limit_bps
            .or_else(|| persisted_settings.as_ref().and_then(|s| s.global_speed_limit_bps));
        let global_limiter = Arc::new(TokenBucket::new(effective_global_limit));
        let mut initial_queue_limiters = HashMap::new();
        if let Ok(queues) = db.list_queues() {
            for q in queues {
                initial_queue_limiters
                    .insert(q.id, Arc::new(TokenBucket::new(q.speed_limit_bps)));
            }
        }
        let active_telemetry = Arc::new(Mutex::new(HashMap::new()));
        let queued_count = Arc::new(AtomicU32::new(initial_queued));
        let shutdown = CancellationToken::new();
        let telemetry_ctrl = TelemetryController::spawn(
            active_telemetry.clone(),
            queued_count.clone(),
            shutdown.clone(),
        );
        let (events_tx, _) = broadcast::channel(128);
        let av = if cfg.antivirus != AntivirusConfig::default() {
            cfg.antivirus.clone()
        } else {
            persisted_settings
                .as_ref()
                .map(|s| s.antivirus.clone())
                .unwrap_or_else(|| cfg.antivirus.clone())
        };
        let runtime_settings = match persisted_settings.as_ref() {
            Some(saved) => {
                let mut torrent = saved.torrent.clone();
                torrent.max_peers_per_torrent = torrent.max_peers_per_torrent.clamp(5, 200);
                torrent.default_seeding_policy.ratio_limit_percent = torrent
                    .default_seeding_policy
                    .ratio_limit_percent
                    .min(10_000);
                RuntimeSettings {
                    default_save_dir: if saved.default_save_dir.is_empty() {
                        cfg.default_save_dir.clone()
                    } else {
                        PathBuf::from(&saved.default_save_dir)
                    },
                    default_connections: saved.default_connections.clamp(1, 32),
                    auto_route_categories: saved.auto_route_categories,
                    default_proxy: cfg
                        .default_proxy
                        .clone()
                        .or_else(|| saved.default_proxy.clone()),
                    ffmpeg_path: saved.ffmpeg_path.clone(),
                    ytdlp_path: saved.ytdlp_path.clone(),
                    quickjs_path: saved.quickjs_path.clone(),
                    ytdlp_enabled: saved.ytdlp_enabled,
                    torrent,
                }
            }
            None => RuntimeSettings {
                default_save_dir: cfg.default_save_dir.clone(),
                default_connections: cfg.default_connections.clamp(1, 32),
                auto_route_categories: cfg.auto_route_categories,
                default_proxy: cfg.default_proxy.clone(),
                ffmpeg_path: None,
                ytdlp_path: None,
                quickjs_path: None,
                ytdlp_enabled: true,
                torrent: TorrentSettings::default(),
            },
        };
        let managed_tools_dir = cfg
            .managed_tools_dir
            .clone()
            .unwrap_or_else(crate::media::default_managed_tools_dir);
        let tool_endpoints = cfg.tool_endpoints.clone().unwrap_or_default();
        let tools_manager = Arc::new(
            crate::media::ToolsManager::new(managed_tools_dir.clone(), tool_endpoints)
                .with_resource_dir(cfg.resource_dir.clone()),
        );
        let initial_ytdlp_bin = crate::media::resolve_ytdlp_binary_in(
            runtime_settings.ytdlp_path.as_deref(),
            Some(&managed_tools_dir),
        )
        .map(|(p, _)| p);
        let initial_quickjs_bin = crate::media::resolve_quickjs_binary_with_resources(
            runtime_settings.quickjs_path.as_deref(),
            Some(&managed_tools_dir),
            cfg.resource_dir.as_deref(),
        )
        .map(|(p, _)| p);

        let inner = Arc::new(EngineInner {
            cfg,
            runtime_settings: Mutex::new(runtime_settings),
            ytdlp_status: Mutex::new(YtDlpStatusCache::default()),
            quickjs_status: Mutex::new(YtDlpStatusCache::default()),
            tools_manager,
            client,
            bulk_client,
            db,
            #[cfg(windows)]
            _instance_guard: instance_guard,
            global_limiter,
            queue_limiters: Mutex::new(initial_queue_limiters),
            active_ytdlp_global: Arc::new(AtomicU32::new(0)),
            active_ytdlp_queues: Mutex::new(HashMap::new()),
            next_run_id: AtomicU64::new(1),
            running: Mutex::new(HashMap::new()),
            item_lifecycle_locks: Mutex::new(HashMap::new()),
            promote_lock: tokio::sync::Mutex::new(()),
            active_telemetry,
            queued_count,
            telemetry_ctrl,
            events_tx,
            antivirus: Mutex::new(av),
            scheduler_wake: Arc::new(Notify::new()),
            queue_run_stats: Mutex::new(HashMap::new()),
            suppressed_schedule_windows: Mutex::new(HashMap::new()),
            post_action_seq: AtomicU64::new(0),
            post_action_cancels: Mutex::new(HashMap::new()),
            ephemeral_secrets: Mutex::new(HashMap::new()),
            pending_prompt_sessions: Mutex::new(HashMap::new()),
            refresh_watchers: Mutex::new(HashMap::new()),
            running_grabbers: Mutex::new(HashMap::new()),
            running_syncs: Mutex::new(std::collections::HashSet::new()),
            bg_sync_sem: Arc::new(tokio::sync::Semaphore::new(4)),
            bg_grabber_sem: Arc::new(tokio::sync::Semaphore::new(2)),
            pending_sync_commits: Arc::new(Mutex::new(HashMap::new())),
            torrent_runtime: tokio::sync::Mutex::new(None),
            torrent_runtime_active: AtomicBool::new(false),
            torrent_preview_gen: AtomicU64::new(0),
            torrent_preview_cache: Arc::new(crate::torrent::preview::PreviewCache::new()),
            pending_torrent_selections: Mutex::new(HashMap::new()),
            zip_previews: Mutex::new(HashMap::new()),
            idle_trim_seq: AtomicU64::new(0),
            shutdown,
        });

        // Probe `yt-dlp --version` and `qjs --version` asynchronously inside Windows Job Objects
        // with timeout instead of blocking GUI / engine startup synchronously.
        if let Some(bin_path) = initial_ytdlp_bin {
            let probe_inner = inner.clone();
            tokio::spawn(async move {
                let (avail, ver) = match crate::media::verify_ytdlp_binary(&bin_path).await {
                    Ok(v) => (true, Some(v)),
                    Err(_) => (false, None),
                };
                if let Ok(mut g) = probe_inner.ytdlp_status.lock()
                    && g.probed_path.is_none()
                {
                    *g = YtDlpStatusCache {
                        probed_path: Some(bin_path),
                        available: avail,
                        version: ver,
                    };
                }
            });
        }
        if let Some(bin_path) = initial_quickjs_bin {
            let probe_inner = inner.clone();
            tokio::spawn(async move {
                let (avail, ver) = match crate::media::verify_quickjs_binary(&bin_path).await {
                    Ok(v) => (true, Some(v)),
                    Err(_) => (false, None),
                };
                if let Ok(mut g) = probe_inner.quickjs_status.lock()
                    && g.probed_path.is_none()
                {
                    *g = YtDlpStatusCache {
                        probed_path: Some(bin_path),
                        available: avail,
                        version: ver,
                    };
                }
            });
        }

        let sched_inner = inner.clone();
        tokio::spawn(async move {
            run_scheduler_loop(sched_inner).await;
        });

        Ok(Self { inner })
    }

    /// Returns whether `ffmpeg` is currently resolved via custom path, managed dir, bundled tools, or `PATH`.
    pub fn ffmpeg_available(&self) -> bool {
        crate::media::resolve_ffmpeg_binary_with_resources(
            self.inner.ffmpeg_path().as_deref(),
            Some(self.inner.tools_manager.managed_dir()),
            self.inner.tools_manager.resource_dir(),
        )
        .is_some()
    }

    /// Returns cached `(ytdlp_available, ytdlp_version)` without blocking the calling thread.
    pub fn ytdlp_status(&self) -> (bool, Option<String>) {
        let Some((bin_path, _)) = crate::media::resolve_ytdlp_binary_in(
            self.inner.ytdlp_path().as_deref(),
            Some(self.inner.tools_manager.managed_dir()),
        ) else {
            return (false, None);
        };
        if let Ok(g) = self.inner.ytdlp_status.lock()
            && g.probed_path.as_deref() == Some(bin_path.as_path())
        {
            return (g.available, g.version.clone());
        }
        (true, None)
    }

    /// Asynchronously verifies `(ytdlp_available, ytdlp_version)` inside a Job Object with
    /// timeout, caching both successes and failures per binary path so `system.ping` never
    /// blocks Tokio workers or repeatedly spawns broken binaries.
    pub async fn ytdlp_status_async(&self) -> (bool, Option<String>) {
        let Some((bin_path, _)) = crate::media::resolve_ytdlp_binary_in(
            self.inner.ytdlp_path().as_deref(),
            Some(self.inner.tools_manager.managed_dir()),
        ) else {
            if let Ok(mut g) = self.inner.ytdlp_status.lock() {
                *g = YtDlpStatusCache::default();
            }
            return (false, None);
        };
        if let Ok(g) = self.inner.ytdlp_status.lock()
            && g.probed_path.as_deref() == Some(bin_path.as_path())
        {
            return (g.available, g.version.clone());
        }
        let (avail, ver) = match crate::media::verify_ytdlp_binary(&bin_path).await {
            Ok(v) => (true, Some(v)),
            Err(_) => (false, None),
        };
        if let Ok(mut g) = self.inner.ytdlp_status.lock() {
            *g = YtDlpStatusCache {
                probed_path: Some(bin_path),
                available: avail,
                version: ver.clone(),
            };
        }
        (avail, ver)
    }

    /// Asynchronously verifies `(quickjs_available, quickjs_version)` inside a Job Object with timeout.
    pub async fn quickjs_status_async(&self) -> (bool, Option<String>) {
        let Some((bin_path, _)) = crate::media::resolve_quickjs_binary_with_resources(
            self.inner.quickjs_path().as_deref(),
            Some(self.inner.tools_manager.managed_dir()),
            self.inner.tools_manager.resource_dir(),
        ) else {
            if let Ok(mut g) = self.inner.quickjs_status.lock() {
                *g = YtDlpStatusCache::default();
            }
            return (false, None);
        };
        if let Ok(g) = self.inner.quickjs_status.lock()
            && g.probed_path.as_deref() == Some(bin_path.as_path())
        {
            return (g.available, g.version.clone());
        }
        let (avail, ver) = match crate::media::verify_quickjs_binary(&bin_path).await {
            Ok(v) => (true, Some(v)),
            Err(_) => (false, None),
        };
        if let Ok(mut g) = self.inner.quickjs_status.lock() {
            *g = YtDlpStatusCache {
                probed_path: Some(bin_path),
                available: avail,
                version: ver.clone(),
            };
        }
        (avail, ver)
    }

    /// Returns resolved status, source (`custom | managed | path | missing`), path, version,
    /// and optional upstream up-to-date status for `yt-dlp`, `ffmpeg`, and `quickjs` (`tools.status`).
    pub async fn tools_status_async(&self, check_updates: bool) -> zing_ipc::MediaToolsStatus {
        let proxy = self.inner.default_proxy();
        self.inner
            .tools_manager
            .status(
                self.inner.ytdlp_path().as_deref(),
                self.inner.ffmpeg_path().as_deref(),
                self.inner.quickjs_path().as_deref(),
                check_updates,
                &self.inner.client,
                proxy.as_ref(),
            )
            .await
    }

    /// Installs or updates the specified managed media tools into `%LOCALAPPDATA%\Zing\bin\`,
    /// emitting live `evt.tools_install_progress` events and refreshing tool caches.
    pub async fn install_tools_async(
        &self,
        tools: &[zing_ipc::MediaToolKind],
    ) -> Result<zing_ipc::MediaToolsStatus, CoreError> {
        let proxy = self.inner.default_proxy();
        let inner_ref = self.inner.clone();
        self.inner
            .tools_manager
            .install_tools(
                tools,
                &self.inner.client,
                proxy.as_ref(),
                &self.inner.events_tx,
                &self.inner.shutdown,
                move || inner_ref.has_active_media_task(),
            )
            .await?;

        // Invalidate cached probes so `system.ping` and `tools.status` immediately reflect newly
        // installed or updated managed binaries.
        if let Ok(mut g) = self.inner.ytdlp_status.lock() {
            *g = YtDlpStatusCache::default();
        }
        if let Ok(mut g) = self.inner.quickjs_status.lock() {
            *g = YtDlpStatusCache::default();
        }
        Ok(self.tools_status_async(false).await)
    }

    /// Cancels any currently running managed tool installation (`tools.cancel`).
    pub fn cancel_tools_install(&self) -> bool {
        self.inner.tools_manager.cancel_install()
    }

    /// Returns whether `yt-dlp` extraction is enabled in Settings.
    pub fn ytdlp_enabled(&self) -> bool {
        self.inner.ytdlp_enabled()
    }

    /// Probes an HLS (`.m3u8`), DASH (`.mpd`), or `yt-dlp` extractor page URL into `MediaManifestSummary`.
    pub async fn probe_media_manifest_async(
        &self,
        manifest_url: &str,
        stream_hint: Option<zing_ipc::MediaStreamKind>,
        title_hint: Option<&str>,
        headers: &HashMap<String, String>,
        cookies: &[CookieSpec],
        proxy: Option<&ProxyConfig>,
    ) -> Result<zing_ipc::MediaManifestSummary, CoreError> {
        self.probe_media_manifest_with_privacy_async(
            manifest_url,
            stream_hint,
            title_hint,
            headers,
            cookies,
            proxy,
            false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn probe_media_manifest_with_privacy_async(
        &self,
        manifest_url: &str,
        stream_hint: Option<zing_ipc::MediaStreamKind>,
        title_hint: Option<&str>,
        headers: &HashMap<String, String>,
        cookies: &[CookieSpec],
        proxy: Option<&ProxyConfig>,
        ephemeral_session: bool,
    ) -> Result<zing_ipc::MediaManifestSummary, CoreError> {
        let eff_proxy = proxy.cloned().or_else(|| self.inner.default_proxy());
        let use_ytdlp = matches!(stream_hint, Some(zing_ipc::MediaStreamKind::Extractor))
            || (stream_hint.is_none()
                && self.inner.ytdlp_enabled()
                && crate::media::is_ytdlp_extractor_url(manifest_url));

        if use_ytdlp {
            if !self.inner.ytdlp_enabled() {
                return Err(CoreError::Media(
                    "yt-dlp extractor is disabled in Settings -> General.".to_string(),
                ));
            }
            let managed_dir = self.inner.tools_manager.managed_dir();
            let (ytdlp_bin, _) = crate::media::resolve_ytdlp_binary_in(
                self.inner.ytdlp_path().as_deref(),
                Some(managed_dir),
            )
            .ok_or_else(|| {
                CoreError::Media(
                    "yt-dlp executable not found. Install media tools in Settings -> General or configure its path."
                        .to_string(),
                )
            })?;
            let cookie_dir = crate::media::private_cookie_temp_dir();
            let quickjs_cfg = self.inner.quickjs_path();
            return crate::media::extract_ytdlp_manifest(
                &ytdlp_bin,
                manifest_url,
                title_hint,
                eff_proxy.as_ref(),
                headers,
                cookies,
                &cookie_dir,
                ephemeral_session,
                quickjs_cfg.as_deref(),
                Some(managed_dir),
                self.inner.tools_manager.resource_dir(),
            )
            .await;
        }

        let client = self.inner.http_client_for_proxy(eff_proxy.as_ref())?;
        let vault = self.inner.db.vault()?;
        crate::media::probe_media_manifest(
            &client,
            manifest_url,
            stream_hint,
            title_hint,
            eff_proxy.as_ref(),
            headers,
            cookies,
            &vault,
        )
        .await
    }

    /// Probes a playlist/channel URL using `yt-dlp --flat-playlist --dump-single-json`.
    pub async fn probe_media_playlist_async(
        &self,
        playlist_url: &str,
        headers: &HashMap<String, String>,
        cookies: &[CookieSpec],
        proxy: Option<&ProxyConfig>,
    ) -> Result<zing_ipc::MediaPlaylistSummary, CoreError> {
        self.probe_media_playlist_with_privacy_async(playlist_url, headers, cookies, proxy, false)
            .await
    }

    /// Probes a playlist/channel URL while respecting Incognito `ephemeral_session` caching/disk privacy.
    pub async fn probe_media_playlist_with_privacy_async(
        &self,
        playlist_url: &str,
        headers: &HashMap<String, String>,
        cookies: &[CookieSpec],
        proxy: Option<&ProxyConfig>,
        ephemeral_session: bool,
    ) -> Result<zing_ipc::MediaPlaylistSummary, CoreError> {
        if !self.inner.ytdlp_enabled() {
            return Err(CoreError::Media(
                "yt-dlp extractor is disabled in Settings -> General.".to_string(),
            ));
        }
        let managed_dir = self.inner.tools_manager.managed_dir();
        let (ytdlp_bin, _) = crate::media::resolve_ytdlp_binary_in(
            self.inner.ytdlp_path().as_deref(),
            Some(managed_dir),
        )
        .ok_or_else(|| {
            CoreError::Media(
                "yt-dlp executable not found. Install media tools in Settings -> General or configure its path."
                    .to_string(),
            )
        })?;
        let eff_proxy = proxy.cloned().or_else(|| self.inner.default_proxy());
        let cookie_dir = crate::media::private_cookie_temp_dir();
        let quickjs_cfg = self.inner.quickjs_path();
        crate::media::extract_ytdlp_playlist(
            &ytdlp_bin,
            playlist_url,
            eff_proxy.as_ref(),
            headers,
            cookies,
            &cookie_dir,
            ephemeral_session,
            quickjs_cfg.as_deref(),
            Some(managed_dir),
            self.inner.tools_manager.resource_dir(),
        )
        .await
    }

    /// Handles `ext.report_media_stream` from `@zing/extension`, parsing the manifest and
    /// broadcasting `evt.media_detected` (suppressed when `ephemeral_session == true` so
    /// Incognito URLs/titles are never leaked over the global desktop event bus).
    pub async fn report_media_stream_async(
        &self,
        params: zing_ipc::ExtReportMediaStreamParams,
    ) -> Result<zing_ipc::MediaManifestSummary, CoreError> {
        let summary = self
            .probe_media_manifest_with_privacy_async(
                &params.manifest_url,
                Some(params.stream_type),
                params.page_title.as_deref(),
                &params.headers,
                &params.cookies,
                None,
                params.ephemeral_session,
            )
            .await?;
        if !params.ephemeral_session {
            let _ = self.inner.events_tx.send(ServerEvent::MediaDetected {
                tab_id: params.tab_id,
                summary: summary.clone(),
            });
        }
        Ok(summary)
    }

    /// Performs a non-committal probe (`download.probe`) returning metadata, free disk space,
    /// and optional duplicate match against persisted downloads.
    pub async fn probe_download(
        &self,
        url: &str,
        headers: &HashMap<String, String>,
        cookies: &[CookieSpec],
        proxy: Option<&ProxyConfig>,
        ftp_mode: FtpMode,
    ) -> Result<ProbeResult, CoreError> {
        let rt_proxy = self.inner.default_proxy();
        let eff_proxy = proxy.or(rt_proxy.as_ref());
        let client = self.inner.http_client_for_proxy(eff_proxy)?;
        let vault = self.inner.db.vault()?;
        let mut res = probe_url_with_context(
            &client,
            url,
            headers,
            cookies,
            ftp_mode,
            eff_proxy,
            Some(&vault),
        )
        .await?;

        let save_dir = self.inner.default_save_dir();
        let free_bytes =
            tokio::task::spawn_blocking(move || free_disk_space_bytes(&save_dir))
                .await
                .ok()
                .flatten();
        res.disk_free_bytes = free_bytes;
        res.duplicate_of_id = self
            .inner
            .db
            .find_duplicate_by_url_async(res.final_url.clone())
            .await
            .ok()
            .flatten();
        Ok(res)
    }

    /// Adds a new download and starts it immediately when `start_mode == Now`.
    pub fn add_download(&self, mut params: AddDownloadParams) -> Result<DownloadSummary, CoreError> {
        if let Some(ref sel) = params.media_selection {
            crate::media::validate_clip_range(sel)?;
        }
        self.inner.apply_prompt_session_token(&mut params);
        let categories = self.inner.db.list_categories().unwrap_or_default();
        let start_mode = params.start_mode;
        let (rec, vault_entry, ephemeral) = self.inner.prepare_download_record(params, &categories);

        if let Some(entry) = vault_entry {
            let vault = self.inner.db.vault()?;
            vault.save(&entry)?;
        }

        self.inner.db.upsert_download(&rec)?;

        if let Some(secrets) = ephemeral
            && let Ok(mut guard) = self.inner.ephemeral_secrets.lock()
        {
            guard.insert(rec.summary.id, secrets);
        }

        let summary = rec.summary.clone();
        emit_item_added(&self.inner.events_tx, &summary);

        if start_mode != StartMode::Paused {
            self.inner.cancel_post_queue_action(&rec.summary.queue_id);
        }
        if start_mode == StartMode::Now {
            self.inner.spawn_supervisor(rec, false, None)?;
        } else if start_mode == StartMode::Queue {
            self.inner.queued_count.fetch_add(1, Ordering::Relaxed);
            self.inner.scheduler_wake.notify_one();
        }

        Ok(summary)
    }

    /// Async counterpart of `add_download` avoiding any blocking SQLite calls on Tokio workers.
    pub async fn add_download_async(
        &self,
        params: AddDownloadParams,
    ) -> Result<DownloadSummary, CoreError> {
        self.inner.add_download_async(params).await
    }

    /// Adds a batch of downloads atomically inside a single SQLite transaction.
    pub fn add_batch(
        &self,
        items: Vec<AddDownloadParams>,
    ) -> Result<Vec<DownloadSummary>, CoreError> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let categories = self.inner.db.list_categories().unwrap_or_default();
        let mut prepared = Vec::with_capacity(items.len());
        let mut recs = Vec::with_capacity(items.len());
        let mut vault_entries = Vec::new();

        for mut item in items {
            if let Some(ref sel) = item.media_selection {
                crate::media::validate_clip_range(sel)?;
            }
            self.inner.apply_prompt_session_token(&mut item);
            let start_mode = item.start_mode;
            let (rec, vault_entry, ephemeral) =
                self.inner.prepare_download_record(item, &categories);
            if let Some(entry) = vault_entry {
                vault_entries.push(entry);
            }
            recs.push(rec.clone());
            prepared.push((rec, start_mode, ephemeral));
        }

        if !vault_entries.is_empty() {
            let vault = self.inner.db.vault()?;
            for entry in vault_entries {
                vault.save(&entry)?;
            }
        }

        // Single atomic SQLite transaction for the entire batch!
        self.inner.db.upsert_downloads_batch(&recs)?;

        let mut added = Vec::with_capacity(prepared.len());
        let mut any_queued = false;
        for (rec, start_mode, ephemeral) in prepared {
            if let Some(secrets) = ephemeral
                && let Ok(mut guard) = self.inner.ephemeral_secrets.lock()
            {
                guard.insert(rec.summary.id, secrets);
            }
            let summary = rec.summary.clone();
            emit_item_added(&self.inner.events_tx, &summary);
            if start_mode == StartMode::Now {
                self.inner.spawn_supervisor(rec, false, None)?;
            } else if start_mode == StartMode::Queue {
                self.inner.queued_count.fetch_add(1, Ordering::Relaxed);
                any_queued = true;
            }
            added.push(summary);
        }
        if any_queued {
            self.inner.scheduler_wake.notify_one();
        }
        if added.len() >= 10 {
            schedule_debounced_idle_trim(self.inner.clone(), Duration::from_secs(7));
        }

        Ok(added)
    }

    /// Async counterpart of `add_batch` inserting all items in a single SQLite transaction.
    pub async fn add_batch_async(
        &self,
        items: Vec<AddDownloadParams>,
    ) -> Result<Vec<DownloadSummary>, CoreError> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let categories = self
            .inner
            .db
            .list_categories_async()
            .await
            .unwrap_or_default();
        let mut prepared = Vec::with_capacity(items.len());
        let mut recs = Vec::with_capacity(items.len());
        let mut vault_entries = Vec::new();

        for mut item in items {
            if let Some(ref sel) = item.media_selection {
                crate::media::validate_clip_range(sel)?;
            }
            self.inner.apply_prompt_session_token(&mut item);
            let start_mode = item.start_mode;
            let (rec, vault_entry, ephemeral) =
                self.inner.prepare_download_record(item, &categories);
            if let Some(entry) = vault_entry {
                vault_entries.push(entry);
            }
            recs.push(rec.clone());
            prepared.push((rec, start_mode, ephemeral));
        }

        if !vault_entries.is_empty() {
            let vault = self.inner.db.vault()?;
            for entry in vault_entries {
                vault.save_async(entry).await?;
            }
        }

        self.inner.db.upsert_downloads_batch_async(recs).await?;

        let mut added = Vec::with_capacity(prepared.len());
        let mut any_queued = false;
        for (rec, start_mode, ephemeral) in prepared {
            if let Some(secrets) = ephemeral
                && let Ok(mut guard) = self.inner.ephemeral_secrets.lock()
            {
                guard.insert(rec.summary.id, secrets);
            }
            let summary = rec.summary.clone();
            emit_item_added(&self.inner.events_tx, &summary);
            if start_mode == StartMode::Now {
                self.inner.spawn_supervisor_async(rec, false, None).await?;
            } else if start_mode == StartMode::Queue {
                self.inner.queued_count.fetch_add(1, Ordering::Relaxed);
                any_queued = true;
            }
            added.push(summary);
        }
        if any_queued {
            self.inner.scheduler_wake.notify_one();
        }
        if added.len() >= 10 {
            schedule_debounced_idle_trim(self.inner.clone(), Duration::from_secs(7));
        }

        Ok(added)
    }

    /// Pauses an active download cleanly, flushing disk buffers and SQLite segment offsets.
    pub async fn pause(&self, id: Uuid) -> Result<(), CoreError> {
        let life_lock = self.inner.lifecycle_lock(id);
        let _life_guard = life_lock.lock().await;
        self.pause_locked(id).await
    }

    async fn pause_locked(&self, id: Uuid) -> Result<(), CoreError> {
        if self.inner.cancel_and_await_running_task(id).await {
            self.inner.maybe_teardown_idle_torrent_runtime().await;
            self.inner.scheduler_wake.notify_one();
            return Ok(());
        }

        let seeder_stopped = {
            let rt = self.inner.torrent_runtime.lock().await.as_ref().cloned();
            if let Some(rt) = rt {
                rt.stop_seeding(
                    id,
                    &self.inner.db,
                    &self.inner.active_telemetry,
                    &self.inner.events_tx,
                )
                .await?
            } else {
                false
            }
        };
        if seeder_stopped {
            self.inner.maybe_teardown_idle_torrent_runtime().await;
            return Ok(());
        }

        let Some(rec) = self.inner.db.load_download_async(id).await? else {
            return Err(CoreError::NotFound(id));
        };
        if rec.summary.state == DownloadState::Queued {
            self.inner.decrement_queued();
            self.inner
                .db
                .update_download_state_async(id, DownloadState::Paused, None, None)
                .await?;
            let mut updated = rec.summary.clone();
            updated.state = DownloadState::Paused;
            emit_state_changed(&self.inner.events_tx, id, DownloadState::Queued, &updated);
        }
        Ok(())
    }

    /// Resumes a `Paused`, `Queued`, or `Error` download from persisted byte offsets immediately.
    pub fn resume(&self, id: Uuid) -> Result<(), CoreError> {
        if self
            .inner
            .running
            .lock()
            .map(|g| g.contains_key(&id))
            .unwrap_or(false)
        {
            return Ok(());
        }

        let mut rec = self
            .inner
            .db
            .load_download(id)?
            .ok_or(CoreError::NotFound(id))?;
        self.inner.attach_ephemeral_secrets(&mut rec);
        if rec.summary.state == DownloadState::Completed {
            return Err(CoreError::InvalidStateTransition {
                from: DownloadState::Completed,
                to: DownloadState::Downloading,
            });
        }
        self.cancel_post_queue_action(&rec.summary.queue_id);
        if rec.summary.state == DownloadState::Queued {
            self.inner.decrement_queued();
        }

        let media_scratch_exists = matches!(
            rec.summary.source_kind,
            SourceKind::YtDlp | SourceKind::Hls | SourceKind::Dash
        ) && !rec.summary.save_dir.is_empty()
            && crate::storage::file::to_windows_extended_path(
                &PathBuf::from(&rec.summary.save_dir).join(format!(".zing_{}", rec.summary.id)),
            )
            .exists();
        let part_exists = !rec.part_path.is_empty()
            && crate::storage::file::to_windows_extended_path(Path::new(&rec.part_path)).exists();
        let is_resume = compute_is_resume(
            rec.summary.source_kind,
            rec.summary.downloaded_bytes,
            media_scratch_exists,
            part_exists,
        );
        self.inner.spawn_supervisor(rec, is_resume, None)
    }

    /// Async resume supporting `force == true` (start immediately bypassing queue cap)
    /// and `force == false` (enqueue cleanly respecting queue concurrency).
    pub async fn resume_async(&self, id: Uuid, force: bool) -> Result<(), CoreError> {
        let life_lock = self.inner.lifecycle_lock(id);
        let _life_guard = life_lock.lock().await;
        self.resume_locked(id, force).await
    }

    async fn resume_locked(&self, id: Uuid, force: bool) -> Result<(), CoreError> {
        if self
            .inner
            .running
            .lock()
            .map(|g| g.contains_key(&id))
            .unwrap_or(false)
        {
            return Ok(());
        }

        let mut rec = self
            .inner
            .db
            .load_download_async(id)
            .await?
            .ok_or(CoreError::NotFound(id))?;
        self.inner.attach_ephemeral_secrets(&mut rec);
        if rec.summary.state == DownloadState::Completed {
            return Err(CoreError::InvalidStateTransition {
                from: DownloadState::Completed,
                to: DownloadState::Downloading,
            });
        }
        self.cancel_post_queue_action(&rec.summary.queue_id);

        if !force {
            if rec.summary.state != DownloadState::Queued {
                let prev = rec.summary.state;
                self.inner
                    .db
                    .update_download_state_async(id, DownloadState::Queued, None, None)
                    .await?;
                self.inner.queued_count.fetch_add(1, Ordering::Relaxed);
                rec.summary.state = DownloadState::Queued;
                rec.summary.error = None;
                emit_state_changed(&self.inner.events_tx, id, prev, &rec.summary);
                self.inner.scheduler_wake.notify_one();
            }
            return Ok(());
        }

        if rec.summary.state == DownloadState::Queued {
            self.inner.decrement_queued();
        }

        let part_exists = if rec.part_path.is_empty() {
            false
        } else {
            tokio::fs::try_exists(crate::storage::file::to_windows_extended_path(Path::new(
                &rec.part_path,
            )))
            .await
            .unwrap_or(false)
        };
        let media_scratch_exists = matches!(
            rec.summary.source_kind,
            SourceKind::YtDlp | SourceKind::Hls | SourceKind::Dash
        ) && !rec.summary.save_dir.is_empty()
            && tokio::fs::try_exists(crate::storage::file::to_windows_extended_path(
                &PathBuf::from(&rec.summary.save_dir).join(format!(".zing_{}", rec.summary.id)),
            ))
            .await
            .unwrap_or(false);
        let is_resume = compute_is_resume(
            rec.summary.source_kind,
            rec.summary.downloaded_bytes,
            media_scratch_exists,
            part_exists,
        );
        self.inner
            .spawn_supervisor_async(rec, is_resume, None)
            .await
    }

    /// Retries a download currently in `Error` (or `Paused`) state.
    pub fn retry(&self, id: Uuid) -> Result<(), CoreError> {
        self.resume(id)
    }

    /// Async retry for `download.retry` RPC.
    pub async fn retry_async(&self, id: Uuid) -> Result<(), CoreError> {
        self.resume_async(id, true).await
    }

    /// Pauses every currently active download cleanly (cancelling all tasks upfront concurrently).
    pub async fn pause_all_async(&self) -> Result<Vec<Uuid>, CoreError> {
        let active_ids: Vec<Uuid> = {
            let Ok(guard) = self.inner.running.lock() else {
                return Ok(Vec::new());
            };
            for task in guard.values() {
                task.cancel.cancel();
            }
            guard.keys().copied().collect()
        };
        for id in &active_ids {
            let _ = self.pause(*id).await;
        }
        Ok(active_ids)
    }

    /// Resumes all paused or errored downloads (up to queue or force-start semantics).
    pub async fn resume_all_async(&self) -> Result<Vec<Uuid>, CoreError> {
        let ids = self.inner.db.load_resumable_download_ids_async().await?;
        let mut resumed = Vec::new();
        for id in ids {
            if self.resume_async(id, true).await.is_ok() {
                resumed.push(id);
            }
        }
        Ok(resumed)
    }

    /// Reassigns a download to a different named queue and notifies subscribers.
    pub async fn move_download_to_queue_async(
        &self,
        id: Uuid,
        queue_id: &str,
    ) -> Result<DownloadSummary, CoreError> {
        if self.inner.db.get_queue_async(queue_id).await?.is_none() {
            return Err(CoreError::InvalidUrl(format!("unknown queue '{queue_id}'")));
        }
        self.inner
            .db
            .update_download_queue_async(id, queue_id.to_string())
            .await?;
        let moved_queue_pair = if let Ok(running) = self.inner.running.lock()
            && let Some(task) = running.get(&id)
            && let Ok(mut q_guard) = task.queue_id.lock()
        {
            let old_q = std::mem::replace(&mut *q_guard, queue_id.to_string());
            Some(old_q)
        } else {
            None
        };
        if let Some(old_q) = moved_queue_pair
            && old_q != queue_id
            && let Ok(mut stats) = self.inner.queue_run_stats.lock()
        {
            if let Some(old_entry) = stats.get_mut(&old_q) {
                old_entry.paused = old_entry.paused.saturating_add(1);
            }
            if let Some(new_entry) = stats.get_mut(queue_id) {
                new_entry.started = new_entry.started.saturating_add(1);
            }
        }
        let mut summary = self
            .inner
            .db
            .load_download_async(id)
            .await?
            .map(|r| r.summary.clone())
            .ok_or(CoreError::NotFound(id))?;
        self.inner.overlay_live_telemetry(&mut summary);
        emit_state_changed(&self.inner.events_tx, id, summary.state, &summary);
        self.inner.scheduler_wake.notify_one();
        Ok(summary)
    }

    /// Arms an expired-link refresh watcher (10-minute TTL) for `id`, persists
    /// `link_refresh_armed = true`, and emits `ServerEvent::StateChanged`.
    pub async fn arm_link_refresh_async(
        &self,
        id: Uuid,
    ) -> Result<LinkRefreshWatcherInfo, CoreError> {
        let mut rec = self
            .inner
            .db
            .load_download_async(id)
            .await?
            .ok_or(CoreError::NotFound(id))?;
        let now_ms = Utc::now().timestamp_millis();
        let watcher = LinkRefreshWatcherInfo {
            download_id: id,
            source_page_url: if rec.ephemeral_session {
                None
            } else {
                rec.summary.source_page_url.clone()
            },
            filename: if rec.ephemeral_session {
                "ephemeral".to_string()
            } else {
                rec.summary.filename.clone()
            },
            total_bytes: rec.summary.total_bytes,
            etag: if rec.ephemeral_session {
                None
            } else {
                rec.summary.etag.clone()
            },
            armed_at_ms: now_ms,
            expires_at_ms: now_ms + DEFAULT_REFRESH_TTL_MS,
        };

        self.inner
            .db
            .update_download_url_async(id, None, true)
            .await?;

        if let Ok(mut guard) = self.inner.refresh_watchers.lock() {
            guard.insert(id, watcher.clone());
        }

        rec.summary.link_refresh_armed = true;
        self.inner.overlay_live_telemetry(&mut rec.summary);
        emit_state_changed(&self.inner.events_tx, id, rec.summary.state, &rec.summary);
        Ok(watcher)
    }

    /// Returns all currently active (non-expired, non-ephemeral) expired-link refresh watchers.
    pub fn list_refresh_watchers(&self) -> Vec<LinkRefreshWatcherInfo> {
        let now_ms = Utc::now().timestamp_millis();
        let ephemeral_ids: std::collections::HashSet<Uuid> = self
            .inner
            .ephemeral_secrets
            .lock()
            .map(|g| g.keys().copied().collect())
            .unwrap_or_default();
        if let Ok(mut guard) = self.inner.refresh_watchers.lock() {
            guard.retain(|_, w| w.expires_at_ms > now_ms);
            return guard
                .values()
                .filter(|w| !ephemeral_ids.contains(&w.download_id) && w.filename != "ephemeral")
                .cloned()
                .collect();
        }
        Vec::new()
    }

    /// Updates a download's URL (or arms link refresh when `new_url` is `None`) and optionally resumes.
    pub async fn refresh_download_address_async(
        &self,
        id: Uuid,
        new_url: Option<String>,
        resume: bool,
    ) -> Result<DownloadSummary, CoreError> {
        self.refresh_download_address_with_context_async(id, new_url, None, None, resume)
            .await
    }

    /// Updates a download's URL alongside fresh browser headers & cookies, enforcing the
    /// mandatory 64-byte canary integrity check against existing `.zingpart` bytes before
    /// swapping URL and resuming.
    pub async fn refresh_download_address_with_context_async(
        &self,
        id: Uuid,
        new_url: Option<String>,
        headers: Option<HashMap<String, String>>,
        cookies: Option<Vec<CookieSpec>>,
        resume: bool,
    ) -> Result<DownloadSummary, CoreError> {
        self.refresh_download_address_with_ephemeral_async(
            id, new_url, headers, cookies, resume, false,
        )
        .await
    }

    /// Returns `true` if `id` is currently armed for browser link refresh with a live watcher.
    pub async fn is_link_refresh_armed_async(&self, id: Uuid) -> bool {
        let now = chrono::Utc::now().timestamp_millis();
        let watcher_live = self
            .inner
            .refresh_watchers
            .lock()
            .ok()
            .is_some_and(|g| g.get(&id).is_some_and(|w| w.expires_at_ms > now));
        if !watcher_live {
            return false;
        }
        self.inner
            .db
            .load_download_async(id)
            .await
            .ok()
            .flatten()
            .is_some_and(|r| r.summary.link_refresh_armed)
    }

    pub async fn refresh_download_address_with_ephemeral_async(
        &self,
        id: Uuid,
        new_url: Option<String>,
        headers: Option<HashMap<String, String>>,
        cookies: Option<Vec<CookieSpec>>,
        resume: bool,
        ephemeral_session: bool,
    ) -> Result<DownloadSummary, CoreError> {
        let Some(raw_url) = new_url else {
            let _ = self.arm_link_refresh_async(id).await?;
            return self.get_download_async(id).await;
        };

        let parsed = url::Url::parse(&raw_url)
            .map_err(|e| CoreError::InvalidUrl(format!("invalid refresh URL: {e}")))?;
        if !matches!(parsed.scheme(), "http" | "https" | "ftp" | "ftps") {
            return Err(CoreError::InvalidUrl(format!(
                "unsupported scheme '{}'",
                parsed.scheme()
            )));
        }

        let life_lock = self.inner.lifecycle_lock(id);
        let (mut rec, segments) = {
            let _life_guard = life_lock.lock().await;
            let mut rec = self
                .inner
                .db
                .load_download_async(id)
                .await?
                .ok_or(CoreError::NotFound(id))?;
            self.inner.attach_ephemeral_secrets(&mut rec);
            if ephemeral_session && !rec.ephemeral_session {
                return Err(CoreError::InvalidUrl(
                    "cannot refresh a persistent download from an incognito/ephemeral session"
                        .to_string(),
                ));
            }
            if rec.summary.downloaded_bytes == 0
                && let Ok(old_parsed) = url::Url::parse(&rec.summary.url)
                && old_parsed.origin() != parsed.origin()
            {
                return Err(CoreError::InvalidUrl(
                    "cannot change download URL origin on a 0-byte download without canary verification"
                        .to_string(),
                ));
            }
            // Pause any active supervisor only after validation succeeds.
            let _ = self.pause_locked(id).await;
            // Re-load post-pause record so downloaded_bytes/state reflect flushed checkpoint.
            let mut rec = self
                .inner
                .db
                .load_download_async(id)
                .await?
                .ok_or(CoreError::NotFound(id))?;
            self.inner.attach_ephemeral_secrets(&mut rec);
            let segments = self.inner.db.load_segments_async(id).await?;
            (rec, segments)
        };

        let origin_changed = url::Url::parse(&rec.summary.url)
            .ok()
            .is_some_and(|old_parsed| {
                !old_parsed.scheme().eq_ignore_ascii_case(parsed.scheme())
                    || old_parsed.host_str().map(|h| h.to_ascii_lowercase())
                        != parsed.host_str().map(|h| h.to_ascii_lowercase())
                    || old_parsed.port_or_known_default() != parsed.port_or_known_default()
            });

        // Merge fresh headers/cookies while keeping existing values for keys not replaced,
        // stripping old-origin sensitive headers & host-only cookies on cross-origin refresh.
        let mut effective_headers = if rec.ephemeral_session {
            self.inner
                .ephemeral_secrets
                .lock()
                .ok()
                .and_then(|g| g.get(&id).map(|s| s.headers.clone()))
                .unwrap_or_default()
        } else {
            rec.headers.clone()
        };
        if origin_changed {
            effective_headers.retain(|k, _| !zing_ipc::is_sensitive_header_name(k));
        }
        if let Some(new_h) = headers {
            for (k, v) in new_h {
                effective_headers.insert(k, v);
            }
        }
        let effective_cookies = match cookies {
            Some(new_c) => new_c,
            None => {
                let mut inherited = if rec.ephemeral_session {
                    self.inner
                        .ephemeral_secrets
                        .lock()
                        .ok()
                        .and_then(|g| g.get(&id).map(|s| s.cookies.clone()))
                        .unwrap_or_default()
                } else {
                    rec.cookies.clone()
                };
                if origin_changed {
                    inherited.retain(|c| !c.domain.trim().is_empty());
                }
                inherited
            }
        };

        // Mandatory canary check against `.zingpart` whenever partial bytes exist on disk.
        let mut canary_verified = false;
        if rec.summary.downloaded_bytes > 0 && !rec.part_path.is_empty() {
            if !matches!(parsed.scheme(), "http" | "https") {
                let same_origin_ftp = url::Url::parse(&rec.summary.url)
                    .ok()
                    .is_some_and(|old| old.origin() == parsed.origin());
                if !same_origin_ftp {
                    return Err(CoreError::InvalidUrl(
                        "cannot refresh a partially downloaded file to a different FTP/FTPS origin without HTTP range canary verification".to_string(),
                    ));
                }
            } else {
                let proxy = rec.proxy.clone().or_else(|| self.inner.default_proxy());
                let client = self.inner.http_client_for_proxy(proxy.as_ref())?;
                let vault = self.inner.db.vault()?;
                verify_canary_integrity(
                    &client,
                    &raw_url,
                    &effective_headers,
                    &effective_cookies,
                    proxy.as_ref(),
                    Some(&vault),
                    Path::new(&rec.part_path),
                    &segments,
                    rec.summary.downloaded_bytes,
                    rec.summary.total_bytes,
                )
                .await?;
                canary_verified = true;
            }
        }

        let prev_state = rec.summary.state;
        let new_safe_url = redact_url_userinfo(&raw_url);
        rec.summary.url = if rec.ephemeral_session {
            "ephemeral://redacted".to_string()
        } else {
            new_safe_url.clone()
        };
        rec.summary.link_refresh_armed = false;
        rec.summary.error = None;
        if canary_verified {
            // Clear stale origin ETag/Last-Modified once byte-for-byte canary integrity succeeded
            // so legitimate mirror URLs with different ETag formats can resume cleanly.
            rec.summary.etag = None;
            rec.summary.last_modified = None;
        }
        if rec.ephemeral_session {
            if let Ok(mut guard) = self.inner.ephemeral_secrets.lock() {
                let existing_torrent_selection =
                    guard.get(&id).and_then(|s| s.torrent_selection.clone());
                guard.insert(
                    id,
                    EphemeralSecrets {
                        url: new_safe_url,
                        headers: effective_headers,
                        cookies: effective_cookies,
                        media_selection: rec.media_selection.clone(),
                        torrent_selection: existing_torrent_selection,
                    },
                );
            }
            rec.headers.clear();
            rec.cookies.clear();
        } else {
            rec.headers = effective_headers;
            rec.cookies = effective_cookies;
        }
        let _life_guard = life_lock.lock().await;
        if !self.inner.db.update_download_if_exists_async(rec.clone()).await? {
            return Err(CoreError::NotFound(id));
        }

        if let Ok(mut guard) = self.inner.refresh_watchers.lock() {
            guard.remove(&id);
        }

        if resume {
            self.resume_locked(id, true).await?;
        }

        let mut summary = self
            .inner
            .db
            .load_download_async(id)
            .await?
            .map(|r| r.summary.clone())
            .ok_or(CoreError::NotFound(id))?;
        self.inner.overlay_live_telemetry(&mut summary);
        emit_state_changed(&self.inner.events_tx, id, prev_state, &summary);
        Ok(summary)
    }

    /// Handles browser extension download interception (`ext.intercept_download`):
    /// 1. Evaluates armed `LinkRefreshWatcher`s first (with mandatory 64-byte canary verification).
    /// 2. Respects configured `bypass_domains`.
    /// 3. Captures URL, `source_page_url`, headers (`Referer`, `User-Agent`), cookies, and
    ///    `ephemeral_session` (RAM-only for Incognito/Private tabs).
    pub async fn ext_intercept_download_async(
        &self,
        params: ExtInterceptParams,
    ) -> Result<ExtInterceptResult, CoreError> {
        let effective_url = params
            .final_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(params.url.trim())
            .to_string();

        let parsed = url::Url::parse(&effective_url)
            .map_err(|e| CoreError::InvalidUrl(format!("invalid intercepted URL: {e}")))?;
        if !matches!(
            parsed.scheme(),
            "http" | "https" | "ftp" | "ftps" | "magnet"
        ) {
            return Ok(ExtInterceptResult {
                action: ExtInterceptAction::Ignore,
                download_id: None,
                reason: Some(format!("unsupported_scheme:{}", parsed.scheme())),
            });
        }

        let is_torrent_intercept = parsed.scheme() == "magnet"
            || crate::torrent::is_torrent_file_url(&effective_url)
            || params
                .mime_type
                .as_deref()
                .is_some_and(|m| m.to_ascii_lowercase().contains("bittorrent"));

        let mut merged_headers = params.request_headers.clone();
        if let Some(ref ua) = params.user_agent
            && !ua.trim().is_empty()
            && !merged_headers
                .keys()
                .any(|k| k.eq_ignore_ascii_case("user-agent"))
        {
            merged_headers.insert("User-Agent".to_string(), ua.clone());
        }
        if let Some(ref referer) = params.referrer
            && !referer.trim().is_empty()
            && !merged_headers
                .keys()
                .any(|k| k.eq_ignore_ascii_case("referer"))
        {
            merged_headers.insert("Referer".to_string(), referer.clone());
        }

        // 1. Check armed LinkRefreshWatchers before creating a new download.
        // Never allow an Incognito (`ephemeral_session`) handoff to refresh a non-ephemeral
        // download, which would persist Incognito URLs/cookies/headers into `state.db`.
        let watchers = self.list_refresh_watchers();
        if !watchers.is_empty()
            && !params.ephemeral_session
            && matches!(parsed.scheme(), "http" | "https" | "ftp" | "ftps")
            && crate::link_refresh::might_match_any_refresh_watcher(
                &watchers,
                &effective_url,
                params.tab_url.as_deref(),
                params.suggested_filename.as_deref(),
                params.content_length,
            )
            && let Ok(Ok(probe)) = tokio::time::timeout(
                Duration::from_millis(1500),
                self.probe_download(
                    &effective_url,
                    &merged_headers,
                    &params.cookies,
                    None,
                    FtpMode::Passive,
                ),
            )
            .await
        {
            let candidate = RefreshCandidate {
                url: &effective_url,
                tab_url: params.tab_url.as_deref(),
                suggested_filename: params.suggested_filename.as_deref(),
                probe: &probe,
            };
            let best_match = watchers
                .iter()
                .filter_map(|w| score_refresh_candidate(w, &candidate).map(|score| (w, score)))
                .filter(|(_, score)| *score >= 50)
                .max_by_key(|(_, score)| *score);

            if let Some((watcher, _score)) = best_match {
                let updated = self
                    .refresh_download_address_with_context_async(
                        watcher.download_id,
                        Some(effective_url),
                        Some(merged_headers),
                        Some(params.cookies),
                        true,
                    )
                    .await?;
                return Ok(ExtInterceptResult {
                    action: ExtInterceptAction::MatchedRefresh,
                    download_id: Some(updated.id),
                    reason: None,
                });
            }
        }

        // 2. Check user bypass_domains rules (check both target URL host and originating tab host)
        let settings = self.get_settings_async().await.unwrap_or_default();
        let tab_host = params
            .tab_url
            .as_deref()
            .and_then(|u| url::Url::parse(u).ok())
            .and_then(|u| u.host_str().map(str::to_string));
        let host_is_bypassed = |host: &str| {
            let host_lower = host.to_ascii_lowercase();
            settings.bypass_domains.iter().any(|rule| {
                let r = rule.trim().trim_start_matches("*.").to_ascii_lowercase();
                !r.is_empty() && (host_lower == r || host_lower.ends_with(&format!(".{r}")))
            })
        };
        if parsed.host_str().is_some_and(host_is_bypassed)
            || tab_host.as_deref().is_some_and(host_is_bypassed)
        {
            return Ok(ExtInterceptResult {
                action: ExtInterceptAction::Ignore,
                download_id: None,
                reason: Some("bypass_domain".to_string()),
            });
        }

        // 3. For magnet / .torrent intercepts, always notify UI rather than auto-starting
        if is_torrent_intercept {
            let prompt_input = redact_url_userinfo(&effective_url);
            let _ = self.inner.events_tx.send(ServerEvent::TorrentPromptRequested {
                input: prompt_input,
                source: "extension".to_string(),
                ephemeral_session: params.ephemeral_session,
            });
            let _ = self.inner.events_tx.send(ServerEvent::FocusUi {
                window: "main".to_string(),
            });
            return Ok(ExtInterceptResult {
                action: ExtInterceptAction::TakeOver,
                download_id: None,
                reason: Some("torrent_prompt".to_string()),
            });
        }

        // 4. Create download preserving source_page_url, cookies, headers, and ephemeral_session
        let mut add = AddDownloadParams::new(effective_url);
        add.source_page_url = params.tab_url;
        add.filename_override = params.suggested_filename;
        add.headers = merged_headers;
        add.cookies = params.cookies;
        add.ephemeral_session = params.ephemeral_session;
        add.start_mode = if params.ui_behavior == "paused" {
            StartMode::Paused
        } else {
            StartMode::Now
        };

        let item = self.add_download_async(add).await?;
        Ok(ExtInterceptResult {
            action: ExtInterceptAction::TakeOver,
            download_id: Some(item.id),
            reason: None,
        })
    }

    /// Returns aggregate live active transfer count and global speed (for extension popup).
    pub fn live_transfer_stats(&self) -> (u32, u64) {
        if let Ok(guard) = self.inner.active_telemetry.lock() {
            let count = guard.len() as u32;
            let bps: u64 = guard
                .values()
                .map(|t| t.speed_bps.load(Ordering::Relaxed))
                .sum();
            return (count, bps);
        }
        (0, 0)
    }

    /// Removes a download from SQLite and optionally deletes partial/completed files on disk.
    pub async fn remove(&self, id: Uuid, delete_files: bool) -> Result<(), CoreError> {
        let life_lock = self.inner.lifecycle_lock(id);
        let life_guard = life_lock.lock().await;

        // Cancel and join any active supervisor first while keeping `running` populated until
        // `queue_run_stats` updates, preventing false scheduler drain triggers.
        let _ = self.inner.cancel_and_await_running_task(id).await;

        if let Some(rec) = self.inner.db.load_download_async(id).await? {
            if rec.summary.state == DownloadState::Queued {
                self.inner.decrement_queued();
            }
            if rec.summary.source_kind == SourceKind::Torrent {
                let torrent_meta = self.inner.db.load_torrent_metadata_async(id).await.ok().flatten();
                let rt = self.inner.torrent_runtime.lock().await.as_ref().cloned();
                if let Some(rt) = rt {
                    let _ = rt
                        .stop_seeding(
                            id,
                            &self.inner.db,
                            &self.inner.active_telemetry,
                            &self.inner.events_tx,
                        )
                        .await;
                    let _ = rt
                        .forget_and_purge_torrent(
                            id,
                            torrent_meta.as_ref().map(|m| m.info_hash.as_str()),
                            delete_files,
                        )
                        .await;
                } else {
                    if let Some(data_dir) = self.inner.cfg.db_path.parent() {
                        let torrent_root = data_dir.join("torrent");
                        let meta_path = torrent_root.join("meta").join(format!("{id}.torrent"));
                        let _ = tokio::fs::remove_file(
                            crate::storage::file::to_windows_extended_path(&meta_path),
                        )
                        .await;
                        if let Some(ref meta) = torrent_meta
                            && let Ok(hash) = meta.info_hash.parse::<librqbit::dht::Id20>()
                        {
                            let session_dir = torrent_root.join("session");
                            let _ = tokio::fs::remove_file(
                                crate::storage::file::to_windows_extended_path(
                                    &session_dir.join(format!("{hash:?}.bitv")),
                                ),
                            )
                            .await;
                            let _ = tokio::fs::remove_file(
                                crate::storage::file::to_windows_extended_path(
                                    &session_dir.join(format!("{hash:?}.torrent")),
                                ),
                            )
                            .await;
                        }
                    }
                    if delete_files && !rec.summary.filename.is_empty() {
                        let final_path =
                            PathBuf::from(&rec.summary.save_dir).join(&rec.summary.filename);
                        let ext_final = crate::storage::file::to_windows_extended_path(&final_path);
                        if ext_final.is_dir() {
                            let _ = tokio::fs::remove_dir_all(ext_final).await;
                        } else {
                            let _ = tokio::fs::remove_file(ext_final).await;
                        }
                    }
                }
            }
            if !rec.summary.save_dir.is_empty() {
                let scratch_dir =
                    PathBuf::from(&rec.summary.save_dir).join(format!(".zing_{}", id));
                let _ = tokio::fs::remove_dir_all(
                    crate::storage::file::to_windows_extended_path(&scratch_dir),
                )
                .await;
            }
            if !rec.part_path.is_empty() {
                let _ = tokio::fs::remove_file(crate::storage::file::to_windows_extended_path(
                    Path::new(&rec.part_path),
                ))
                .await;
                if delete_files {
                    let q_path = PathBuf::from(format!("{}.zingquarantine", rec.part_path));
                    let _ = tokio::fs::remove_file(crate::storage::file::to_windows_extended_path(
                        &q_path,
                    ))
                    .await;
                }
            }
            if delete_files
                && rec.summary.source_kind != SourceKind::Torrent
                && !rec.summary.filename.is_empty()
            {
                let final_path = PathBuf::from(&rec.summary.save_dir).join(&rec.summary.filename);
                let _ = tokio::fs::remove_file(crate::storage::file::to_windows_extended_path(
                    &final_path,
                ))
                .await;
            }
            self.inner.db.delete_download_async(id).await?;
            if let Ok(mut guard) = self.inner.ephemeral_secrets.lock() {
                guard.remove(&id);
            }
            if let Ok(mut guard) = self.inner.pending_torrent_selections.lock() {
                guard.remove(&id);
            }
            if let Ok(mut guard) = self.inner.refresh_watchers.lock() {
                guard.remove(&id);
            }
            if let Ok(mut guard) = self.inner.pending_sync_commits.lock() {
                guard.remove(&id);
            }
            self.inner.maybe_teardown_idle_torrent_runtime().await;
            let _ = self
                .inner
                .events_tx
                .send(ServerEvent::ItemRemoved { ids: vec![id] });
            self.inner.scheduler_wake.notify_one();
            drop(life_guard);
            self.inner.prune_lifecycle_lock(id, &life_lock);
            Ok(())
        } else {
            drop(life_guard);
            self.inner.prune_lifecycle_lock(id, &life_lock);
            Err(CoreError::NotFound(id))
        }
    }

    // --- Categories ---

    pub fn list_categories(&self) -> Result<Vec<CategoryRule>, CoreError> {
        self.inner.db.list_categories()
    }

    pub async fn list_categories_async(&self) -> Result<Vec<CategoryRule>, CoreError> {
        self.inner.db.list_categories_async().await
    }

    pub fn upsert_category(&self, rule: CategoryRule) -> Result<(), CoreError> {
        self.inner.db.upsert_category(&rule)
    }

    pub async fn upsert_category_async(&self, rule: CategoryRule) -> Result<(), CoreError> {
        self.inner.db.upsert_category_async(rule).await
    }

    pub fn delete_category(&self, id: &str) -> Result<(), CoreError> {
        self.inner.db.delete_category(id)
    }

    pub async fn delete_category_async(&self, id: &str) -> Result<(), CoreError> {
        self.inner.db.delete_category_async(id.to_string()).await
    }

    pub fn match_category_for(
        &self,
        url: &str,
        filename: &str,
        content_type: Option<&str>,
    ) -> Result<Option<CategoryRule>, CoreError> {
        let rules = self.inner.db.list_categories()?;
        Ok(match_category(&rules, url, filename, content_type))
    }

    // --- Queues & Smart Scheduler ---

    pub fn list_queues(&self) -> Result<Vec<QueueConfig>, CoreError> {
        self.inner.db.list_queues()
    }

    pub async fn list_queues_async(&self) -> Result<Vec<QueueConfig>, CoreError> {
        self.inner.db.list_queues_async().await
    }

    pub fn get_queue(&self, id: &str) -> Result<Option<QueueConfig>, CoreError> {
        self.inner.db.get_queue(id)
    }

    pub async fn get_queue_async(&self, id: &str) -> Result<Option<QueueConfig>, CoreError> {
        self.inner.db.get_queue_async(id).await
    }

    pub fn upsert_queue(&self, cfg: QueueConfig) -> Result<(), CoreError> {
        self.inner.db.upsert_queue(&cfg)?;
        self.inner
            .set_queue_speed_limit(&cfg.id, cfg.speed_limit_bps);
        if let Ok(mut sup) = self.inner.suppressed_schedule_windows.lock() {
            sup.remove(&cfg.id);
        }
        let _ = self
            .inner
            .events_tx
            .send(ServerEvent::QueueUpdated { queue: cfg });
        self.inner.scheduler_wake.notify_one();
        Ok(())
    }

    pub async fn upsert_queue_async(&self, cfg: QueueConfig) -> Result<QueueConfig, CoreError> {
        self.inner.db.upsert_queue_async(cfg.clone()).await?;
        self.inner
            .set_queue_speed_limit(&cfg.id, cfg.speed_limit_bps);
        if let Ok(mut sup) = self.inner.suppressed_schedule_windows.lock() {
            sup.remove(&cfg.id);
        }
        let _ = self
            .inner
            .events_tx
            .send(ServerEvent::QueueUpdated { queue: cfg.clone() });
        self.inner.scheduler_wake.notify_one();
        Ok(cfg)
    }

    fn cleanup_deleted_queue_maps(&self, id: &str) {
        if let Ok(mut guard) = self.inner.queue_limiters.lock()
            && let Some(bucket) = guard.remove(id)
        {
            bucket.set_limit(None);
        }
        if let Ok(mut sup) = self.inner.suppressed_schedule_windows.lock() {
            sup.remove(id);
        }
        if let Ok(mut stats) = self.inner.queue_run_stats.lock() {
            stats.remove(id);
        }
        if let Ok(mut cancels) = self.inner.post_action_cancels.lock()
            && let Some((_, tok)) = cancels.remove(id)
        {
            tok.cancel();
        }
        if let Ok(mut ytdlp_q) = self.inner.active_ytdlp_queues.lock() {
            ytdlp_q.remove(id);
        }
    }

    pub fn delete_queue(&self, id: &str) -> Result<(), CoreError> {
        self.inner.db.delete_queue(id)?;
        self.cleanup_deleted_queue_maps(id);
        self.inner.scheduler_wake.notify_one();
        Ok(())
    }

    pub async fn delete_queue_async(&self, id: &str) -> Result<(), CoreError> {
        self.inner.db.delete_queue_async(id.to_string()).await?;
        self.cleanup_deleted_queue_maps(id);
        let _ = self
            .inner
            .events_tx
            .send(ServerEvent::ScheduledDownloadsUpdated {
                queue_id: id.to_string(),
            });
        self.inner.scheduler_wake.notify_one();
        Ok(())
    }

    /// Validates and persists a future scheduled download link in SQLite, waking the scheduler.
    pub async fn schedule_download_async(
        &self,
        params: CreateScheduledDownloadParams,
    ) -> Result<ScheduledDownload, CoreError> {
        let trimmed_url = params.url.trim().to_string();
        if trimmed_url.is_empty() {
            return Err(CoreError::InvalidUrl(
                "scheduled download URL cannot be empty".to_string(),
            ));
        }
        let parsed = url::Url::parse(&trimmed_url)
            .map_err(|e| CoreError::InvalidUrl(format!("invalid URL: {e}")))?;
        let scheme = parsed.scheme();
        if !matches!(scheme, "http" | "https" | "ftp" | "ftps" | "magnet") {
            return Err(CoreError::InvalidUrl(format!(
                "unsupported scheme '{scheme}'"
            )));
        }
        if scheme != "magnet" && !parsed.has_host() {
            return Err(CoreError::InvalidUrl(
                "URL must include a valid host".to_string(),
            ));
        }

        let now_ms = Utc::now().timestamp_millis();
        if params.scheduled_at_ms <= now_ms {
            return Err(CoreError::InvalidUrl(
                "scheduled date and time must be in the future".to_string(),
            ));
        }

        if self
            .inner
            .db
            .get_queue_async(&params.queue_id)
            .await?
            .is_none()
        {
            return Err(CoreError::ResourceNotFound(format!(
                "queue '{}' not found",
                params.queue_id
            )));
        }

        if (!parsed.username().is_empty() || parsed.password().is_some())
            && let Some(host) = parsed.host_str()
        {
            let user = percent_decode(parsed.username());
            if !user.is_empty() {
                let pass = parsed.password().map(percent_decode).unwrap_or_default();
                let vault = self.inner.db.vault()?;
                vault
                    .save_async(CredentialEntry {
                        scope: CredentialScope::Site,
                        host: host.to_string(),
                        realm: String::new(),
                        scheme: None,
                        domain: None,
                        username: user,
                        password: pass,
                    })
                    .await?;
            }
        }
        let safe_url = redact_url_userinfo(&trimmed_url);

        let item = ScheduledDownload {
            id: Uuid::now_v7().to_string(),
            queue_id: params.queue_id,
            url: safe_url,
            scheduled_at_ms: params.scheduled_at_ms,
            speed_limit_bps: params.speed_limit_bps.filter(|&v| v > 0),
            status: ScheduledDownloadStatus::Pending,
            download_id: None,
            error_message: None,
            created_at_ms: now_ms,
            triggered_at_ms: None,
        };

        self.inner
            .db
            .insert_scheduled_download_async(item.clone())
            .await?;
        let _ = self
            .inner
            .events_tx
            .send(ServerEvent::ScheduledDownloadsUpdated {
                queue_id: item.queue_id.clone(),
            });
        self.inner.scheduler_wake.notify_one();
        Ok(item)
    }

    /// Lists scheduled downloads, optionally filtered to a single `queue_id`.
    pub async fn list_scheduled_downloads_async(
        &self,
        queue_id: Option<String>,
    ) -> Result<Vec<ScheduledDownload>, CoreError> {
        self.inner.db.list_scheduled_downloads_async(queue_id).await
    }

    /// Cancels / deletes a scheduled download entry by ID.
    pub async fn cancel_scheduled_download_async(&self, id: &str) -> Result<(), CoreError> {
        let existing = self
            .inner
            .db
            .get_scheduled_download_async(id.to_string())
            .await?;
        self.inner
            .db
            .delete_scheduled_download_async(id.to_string())
            .await?;
        if let Some(item) = existing {
            let _ = self
                .inner
                .events_tx
                .send(ServerEvent::ScheduledDownloadsUpdated {
                    queue_id: item.queue_id,
                });
        }
        self.inner.scheduler_wake.notify_one();
        Ok(())
    }

    /// Marks `queue_id` as running and promotes queued downloads up to `queue.max_concurrent`.
    /// Remaining queued items are promoted automatically as slots complete.
    pub async fn start_queue(&self, queue_id: &str) -> Result<Vec<Uuid>, CoreError> {
        let (_, started) = self.start_queue_with_state(queue_id).await?;
        Ok(started)
    }

    /// Starts `queue_id` and returns both the updated `QueueConfig` and initially promoted IDs.
    pub async fn start_queue_with_state(
        &self,
        queue_id: &str,
    ) -> Result<(QueueConfig, Vec<Uuid>), CoreError> {
        self.inner.start_queue_with_state(queue_id).await
    }

    /// Stops `queue_id`, suppresses schedule auto-restart for the current active window instance,
    /// cancels any pending post-queue action, and pauses all active downloads in that queue.
    pub async fn stop_queue(&self, queue_id: &str) -> Result<(), CoreError> {
        let _ = self.stop_queue_with_state(queue_id).await?;
        Ok(())
    }

    /// Stops `queue_id` and returns the updated `QueueConfig` if the queue existed.
    pub async fn stop_queue_with_state(
        &self,
        queue_id: &str,
    ) -> Result<Option<QueueConfig>, CoreError> {
        let updated_queue = {
            let _promote_guard = self.inner.promote_lock.lock().await;
            if let Some(mut q) = self.inner.db.get_queue_async(queue_id).await? {
                q.running = false;
                if let Some(win_key) = active_window_key(&q.schedule, Local::now())
                    && let Ok(mut sup) = self.inner.suppressed_schedule_windows.lock()
                {
                    sup.insert(q.id.clone(), win_key);
                }
                if let Ok(mut stats) = self.inner.queue_run_stats.lock() {
                    stats.remove(&q.id);
                }
                self.inner.db.upsert_queue_async(q.clone()).await?;
                let _ = self
                    .inner
                    .events_tx
                    .send(ServerEvent::QueueUpdated { queue: q.clone() });
                Some(q)
            } else {
                None
            }
        };
        self.cancel_post_queue_action(queue_id);
        self.inner.pause_tasks_in_queue(queue_id).await;
        Ok(updated_queue)
    }

    /// Cancels a pending post-queue grace timer (e.g. user clicked "Cancel Shutdown").
    pub fn cancel_post_queue_action(&self, queue_id: &str) -> bool {
        self.inner.cancel_post_queue_action(queue_id)
    }

    /// Awaits until `queue_id` has zero active tasks and zero queued items remaining.
    pub async fn wait_for_queue_idle(
        &self,
        queue_id: &str,
        timeout: Duration,
    ) -> Result<(), CoreError> {
        self.wait_for_queue_idle_opt(queue_id, Some(timeout)).await
    }

    /// Awaits until `queue_id` drains, with an optional timeout (`None` waits indefinitely).
    pub async fn wait_for_queue_idle_opt(
        &self,
        queue_id: &str,
        timeout: Option<Duration>,
    ) -> Result<(), CoreError> {
        let deadline = timeout.map(|d| tokio::time::Instant::now() + d);
        loop {
            let active = self.inner.active_count_in_queue(queue_id);
            let queued = self
                .inner
                .db
                .count_queued_in_queue_async(queue_id)
                .await?;
            if active == 0 && queued == 0 {
                return Ok(());
            }
            if self.inner.shutdown.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            if let Some(dl) = deadline
                && tokio::time::Instant::now() >= dl
            {
                return Err(CoreError::Internal(format!(
                    "timed out waiting for queue '{queue_id}' to drain (active={active}, queued={queued})"
                )));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    // --- Antivirus & Settings ---

    pub fn set_antivirus_config(&self, cfg: AntivirusConfig) {
        if let Ok(mut g) = self.inner.antivirus.lock() {
            *g = cfg;
        }
    }

    pub fn antivirus_config(&self) -> AntivirusConfig {
        self.inner
            .antivirus
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Returns the effective persisted `AppSettings` (seeded from `EngineConfig` if unset).
    pub async fn get_settings_async(&self) -> Result<AppSettings, CoreError> {
        if let Some(saved) = self.inner.db.load_settings_async().await? {
            return Ok(saved);
        }
        Ok(self.inner.current_settings_snapshot())
    }

    /// Merges a partial JSON patch into `AppSettings`, persists to SQLite, and applies live
    /// runtime settings (speed limits, antivirus, default connections, proxy, auto-routing).
    pub async fn update_settings_async(&self, patch: Value) -> Result<AppSettings, CoreError> {
        let current = self.get_settings_async().await?;
        let mut base = serde_json::to_value(&current)
            .map_err(|e| CoreError::Internal(e.to_string()))?;
        let Some(base_obj) = base.as_object_mut() else {
            return Err(CoreError::Internal("settings object invalid".to_string()));
        };
        let Some(patch_obj) = patch.as_object() else {
            return Err(CoreError::InvalidUrl(
                "settings.update params must be a JSON object".to_string(),
            ));
        };
        for (k, v) in patch_obj {
            base_obj.insert(k.clone(), v.clone());
        }
        let mut updated: AppSettings = serde_json::from_value(base)
            .map_err(|e| CoreError::Internal(format!("invalid settings payload: {e}")))?;

        // Preserve DPAPI-stored proxy passwords when callers round-trip redacted `settings.get`
        // payloads (`password: null` without explicitly clearing via `has_password: false` or `""`).
        if let Some(patch_proxy_val) = patch_obj.get("default_proxy")
            && let Some(ref mut new_proxy) = updated.default_proxy
            && let Some(ref old_proxy) = current.default_proxy
        {
            preserve_redacted_proxy_passwords(new_proxy, old_proxy, patch_proxy_val);
        }
        updated.default_connections = updated.default_connections.clamp(1, 32);
        updated.ui_scale_percent = updated.ui_scale_percent.clamp(80, 150);
        updated.torrent.max_peers_per_torrent = updated.torrent.max_peers_per_torrent.clamp(5, 200);
        updated.torrent.default_seeding_policy.ratio_limit_percent = updated
            .torrent
            .default_seeding_policy
            .ratio_limit_percent
            .min(10_000);

        if updated.antivirus.enabled || updated.antivirus.executable_path.is_some() {
            crate::antivirus::validate_args_template(&updated.antivirus.args_template)?;
            if let Some(ref raw_av) = updated.antivirus.executable_path {
                let trimmed = raw_av.trim();
                if !trimmed.is_empty() {
                    crate::antivirus::validate_scanner_executable(Path::new(trimmed))?;
                }
            }
        }

        if let Some(ref raw_ffmpeg) = updated.ffmpeg_path {
            if let Some(candidate) = crate::media::validate_configured_ffmpeg_path(raw_ffmpeg)? {
                if !candidate.is_file() {
                    return Err(CoreError::InvalidUrl(format!(
                        "configured ffmpeg binary does not exist at {}",
                        candidate.display()
                    )));
                }
                crate::media::verify_ffmpeg_binary(&candidate).await?;
            } else {
                updated.ffmpeg_path = None;
            }
        }

        let mut verified_ytdlp: Option<(PathBuf, String)> = None;
        if let Some(ref raw_ytdlp) = updated.ytdlp_path {
            if let Some(candidate) = crate::media::validate_configured_ytdlp_path(raw_ytdlp)? {
                if !candidate.is_file() {
                    return Err(CoreError::InvalidUrl(format!(
                        "configured yt-dlp binary does not exist at {}",
                        candidate.display()
                    )));
                }
                let ver = crate::media::verify_ytdlp_binary(&candidate).await?;
                verified_ytdlp = Some((candidate, ver));
            } else {
                updated.ytdlp_path = None;
            }
        }

        let mut verified_quickjs: Option<(PathBuf, String)> = None;
        if let Some(ref raw_quickjs) = updated.quickjs_path {
            if let Some(candidate) = crate::media::validate_configured_quickjs_path(raw_quickjs)? {
                if !candidate.is_file() {
                    return Err(CoreError::InvalidUrl(format!(
                        "configured quickjs binary does not exist at {}",
                        candidate.display()
                    )));
                }
                let ver = crate::media::verify_quickjs_binary(&candidate).await?;
                verified_quickjs = Some((candidate, ver));
            } else {
                updated.quickjs_path = None;
            }
        }

        self.inner.db.save_settings_async(updated.clone()).await?;

        // Apply live runtime configuration.
        self.inner
            .global_limiter
            .set_limit(updated.global_speed_limit_bps);
        self.set_antivirus_config(updated.antivirus.clone());
        if let Ok(mut rt) = self.inner.runtime_settings.lock() {
            if !updated.default_save_dir.is_empty() {
                rt.default_save_dir = PathBuf::from(&updated.default_save_dir);
            }
            rt.default_connections = updated.default_connections;
            rt.auto_route_categories = updated.auto_route_categories;
            rt.default_proxy = updated.default_proxy.clone();
            rt.ffmpeg_path = updated.ffmpeg_path.clone();
            rt.ytdlp_path = updated.ytdlp_path.clone();
            rt.quickjs_path = updated.quickjs_path.clone();
            rt.ytdlp_enabled = updated.ytdlp_enabled;
            rt.torrent = updated.torrent.clone();
        }
        if let Ok(mut cache) = self.inner.ytdlp_status.lock() {
            *cache = match verified_ytdlp {
                Some((path, ver)) => YtDlpStatusCache {
                    probed_path: Some(path),
                    available: true,
                    version: Some(ver),
                },
                None => YtDlpStatusCache::default(),
            };
        }
        if let Ok(mut cache) = self.inner.quickjs_status.lock() {
            *cache = match verified_quickjs {
                Some((path, ver)) => YtDlpStatusCache {
                    probed_path: Some(path),
                    available: true,
                    version: Some(ver),
                },
                None => YtDlpStatusCache::default(),
            };
        }
        if let Some(rt) = self.inner.torrent_runtime.lock().await.as_ref().cloned() {
            rt.apply_rate_limits(
                updated.global_speed_limit_bps,
                updated.torrent.global_upload_limit_bps,
            );
        }
        crate::net::proxy::clear_http_client_cache();
        crate::grabber::clear_grabber_client_cache();
        Ok(updated)
    }

    /// Emits `evt.focus_ui` so the desktop shell restores/foregrounds `"main"` or `"basket"`.
    pub fn focus_ui(&self, window: &str) -> Result<(), CoreError> {
        if !matches!(window, "main" | "basket") {
            return Err(CoreError::InvalidUrl(format!(
                "invalid window '{window}' (expected 'main' or 'basket')"
            )));
        }
        let _ = self.inner.events_tx.send(ServerEvent::FocusUi {
            window: window.to_string(),
        });
        Ok(())
    }

    /// Opens Zing's "Download File Info" modal pre-filled from a browser extension action
    /// (such as clicking "Trim / Clip" in the floating video pill), keeping captured headers and
    /// cookies strictly in Rust RAM behind a short-lived `session_token`.
    pub fn open_add_dialog_prompt(
        &self,
        params: zing_ipc::ExtOpenAddDialogParams,
    ) -> Result<(), CoreError> {
        let trimmed = params.url.trim();
        let parsed = url::Url::parse(trimmed)
            .map_err(|e| CoreError::InvalidUrl(format!("invalid URL '{trimmed}': {e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(CoreError::InvalidUrl(format!(
                "only http/https URLs are supported for add-download prompt, got '{}'",
                parsed.scheme()
            )));
        }

        let safe_url = redact_url_userinfo(parsed.as_str());
        let safe_source_page_url = if params.ephemeral_session {
            None
        } else {
            params.source_page_url.as_deref().map(redact_url_userinfo)
        };
        let session_token = self.inner.store_prompt_session(
            params.headers,
            params.cookies,
            params.ephemeral_session,
        );

        let _ = self
            .inner
            .events_tx
            .send(ServerEvent::AddDownloadPromptRequested {
                url: safe_url,
                source_page_url: safe_source_page_url,
                manifest: params.manifest,
                focus_trim: params.focus_trim,
                ephemeral_session: params.ephemeral_session,
                session_token,
            });
        Ok(())
    }

    /// Peeks at a short-lived browser prompt session (`headers`, `cookies`, `ephemeral_session`)
    /// for in-process UI re-probing without exposing raw cookies to JavaScript.
    pub fn peek_prompt_session(
        &self,
        token: &str,
    ) -> Option<(HashMap<String, String>, Vec<CookieSpec>, bool)> {
        self.inner.peek_prompt_session(token)
    }

    /// Broadcasts forwarded `.torrent` / `magnet:` inputs from a secondary desktop launch
    /// and focuses the main UI window.
    pub fn open_torrent_inputs(
        &self,
        inputs: &[String],
        source: &str,
        ephemeral_session: bool,
    ) -> Result<usize, CoreError> {
        let mut count = 0usize;
        for raw in inputs {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let _ = self.inner.events_tx.send(ServerEvent::TorrentPromptRequested {
                input: redact_url_userinfo(trimmed),
                source: source.to_string(),
                ephemeral_session,
            });
            count += 1;
        }
        if count == 0 {
            return Err(CoreError::InvalidUrl(
                "no valid torrent inputs provided".to_string(),
            ));
        }
        self.focus_ui("main")?;
        Ok(count)
    }

    // --- Vault, ZIP Preview, Speed Limits & Inspection ---

    pub fn vault(&self) -> Result<CredentialVault, CoreError> {
        self.inner.db.vault()
    }

    pub async fn preview_remote_zip(
        &self,
        url: &str,
        headers: &HashMap<String, String>,
        cookies: &[CookieSpec],
    ) -> Result<ZipArchivePreview, CoreError> {
        let proxy = self.inner.default_proxy();
        let client = self.inner.http_client_for_proxy(proxy.as_ref())?;
        let vault = self.inner.db.vault()?;
        let mut preview =
            zip_preview(&client, url, headers, cookies, proxy.as_ref(), Some(&vault)).await?;
        let token = Uuid::now_v7().to_string();
        if let Ok(mut cache) = self.inner.zip_previews.lock() {
            let now = Instant::now();
            cache.retain(|_, v| now.duration_since(v.created_at) < ZIP_PREVIEW_CACHE_TTL);
            while cache.len() >= MAX_ZIP_PREVIEW_CACHE {
                let Some(oldest) = cache
                    .iter()
                    .min_by_key(|(_, v)| v.created_at)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                cache.remove(&oldest);
            }
            cache.insert(
                token.clone(),
                CachedZipPreview {
                    url: url.to_string(),
                    entries: preview.entries.clone(),
                    created_at: now,
                },
            );
        }
        preview.preview_token = Some(token);
        Ok(preview)
    }

    /// Resolves server-cached `ZipEntryInfo` entries by `preview_token` and `entry_indices`
    /// (preserving exact Rust `u64` offsets without JS IEEE-754 `Number` precision loss)
    /// and extracts them into `root_dir`.
    pub async fn extract_remote_zip_by_token_to_dir(
        &self,
        token: &str,
        entry_indices: &[usize],
        root_dir: &Path,
    ) -> Result<Vec<PathBuf>, CoreError> {
        let (url, selected_entries) = {
            let mut cache = self
                .inner
                .zip_previews
                .lock()
                .map_err(|_| CoreError::Internal("zip preview cache lock poisoned".to_string()))?;
            let now = Instant::now();
            cache.retain(|_, v| now.duration_since(v.created_at) < ZIP_PREVIEW_CACHE_TTL);
            let cached = cache.get(token).ok_or_else(|| {
                CoreError::ZipPreview(
                    "ZIP preview session expired or not found; please refresh preview".to_string(),
                )
            })?;
            let mut seen = std::collections::HashSet::with_capacity(entry_indices.len());
            let mut selected = Vec::with_capacity(entry_indices.len());
            for &idx in entry_indices {
                if !seen.insert(idx) {
                    continue;
                }
                let entry = cached
                    .entries
                    .iter()
                    .find(|e| e.index == idx)
                    .ok_or_else(|| {
                        CoreError::ZipPreview(format!(
                            "ZIP entry index {idx} not found in cached preview"
                        ))
                    })?;
                selected.push(entry.clone());
            }
            crate::zip_preview::validate_zip_extract_batch(&selected)?;
            (cached.url.clone(), selected)
        };

        let mut extracted = Vec::with_capacity(selected_entries.len());
        for entry in &selected_entries {
            let path = self
                .extract_remote_zip_entry_to_dir(&url, &Default::default(), &[], entry, root_dir)
                .await?;
            extracted.push(path);
        }
        Ok(extracted)
    }

    pub async fn extract_remote_zip_entry(
        &self,
        url: &str,
        headers: &HashMap<String, String>,
        cookies: &[CookieSpec],
        entry: &ZipEntryInfo,
        dest_path: &Path,
    ) -> Result<u64, CoreError> {
        let proxy = self.inner.default_proxy();
        let client = self.inner.http_client_for_proxy(proxy.as_ref())?;
        let vault = self.inner.db.vault()?;
        extract_zip_entry(
            &client,
            url,
            headers,
            cookies,
            proxy.as_ref(),
            Some(&vault),
            entry,
            dest_path,
        )
        .await
    }

    pub async fn extract_remote_zip_entry_to_dir(
        &self,
        url: &str,
        headers: &HashMap<String, String>,
        cookies: &[CookieSpec],
        entry: &ZipEntryInfo,
        root_dir: &Path,
    ) -> Result<PathBuf, CoreError> {
        let proxy = self.inner.default_proxy();
        let client = self.inner.http_client_for_proxy(proxy.as_ref())?;
        let vault = self.inner.db.vault()?;
        extract_zip_entry_to_root(
            &client,
            url,
            headers,
            cookies,
            proxy.as_ref(),
            Some(&vault),
            entry,
            root_dir,
        )
        .await
    }

    pub fn set_global_speed_limit(&self, bps: Option<u64>) {
        self.inner.global_limiter.set_limit(bps);
        let ul_bps = self
            .inner
            .runtime_settings
            .lock()
            .ok()
            .and_then(|s| s.torrent.global_upload_limit_bps);
        if let Ok(guard) = self.inner.torrent_runtime.try_lock()
            && let Some(ref rt) = *guard
        {
            rt.apply_rate_limits(bps, ul_bps);
        }
    }

    pub fn global_speed_limit(&self) -> Option<u64> {
        self.inner.global_limiter.limit()
    }

    pub fn set_download_speed_limit(&self, id: Uuid, bps: Option<u64>) -> Result<(), CoreError> {
        self.inner.db.update_speed_limit(id, bps)?;
        if let Ok(guard) = self.inner.running.lock()
            && let Some(task) = guard.get(&id)
        {
            task.item_limiter.set_limit(bps);
        }
        Ok(())
    }

    pub async fn set_download_speed_limit_async(
        &self,
        id: Uuid,
        bps: Option<u64>,
    ) -> Result<(), CoreError> {
        self.inner.db.update_speed_limit_async(id, bps).await?;
        if let Ok(guard) = self.inner.running.lock()
            && let Some(task) = guard.get(&id)
        {
            task.item_limiter.set_limit(bps);
        }
        Ok(())
    }

    /// Live-adjusts `max_connections` (`1..=32`) for a download in SQLite and on any active supervisor.
    pub async fn set_download_connections_async(
        &self,
        id: Uuid,
        max_connections: u32,
    ) -> Result<(), CoreError> {
        let clamped = max_connections.clamp(1, 32);
        self.inner
            .db
            .update_max_connections_async(id, clamped)
            .await?;
        if let Ok(guard) = self.inner.running.lock()
            && let Some(task) = guard.get(&id)
        {
            task.max_connections.store(clamped, Ordering::Relaxed);
            task.max_connections_notify.notify_one();
        }
        Ok(())
    }

    pub fn get_download(&self, id: Uuid) -> Result<DownloadSummary, CoreError> {
        let mut summary = self
            .inner
            .db
            .load_download(id)?
            .map(|r| r.summary.clone())
            .ok_or(CoreError::NotFound(id))?;
        self.inner.overlay_live_telemetry(&mut summary);
        Ok(summary)
    }

    pub async fn get_download_async(&self, id: Uuid) -> Result<DownloadSummary, CoreError> {
        let mut summary = self
            .inner
            .db
            .load_download_async(id)
            .await?
            .map(|r| r.summary.clone())
            .ok_or(CoreError::NotFound(id))?;
        self.inner.overlay_live_telemetry(&mut summary);
        Ok(summary)
    }

    pub fn list_downloads(&self) -> Result<Vec<DownloadSummary>, CoreError> {
        let mut items = self.inner.db.load_all_download_summaries()?;
        self.inner.overlay_live_telemetry_batch(&mut items);
        Ok(items)
    }

    /// Filtered & cursor-paginated download listing (`download.list`) pushed into SQL with live telemetry overlaid.
    pub async fn list_downloads_filtered_async(
        &self,
        query: ListDownloadsQuery,
    ) -> Result<(Vec<DownloadSummary>, Option<String>), CoreError> {
        let (mut items, next_cursor) = self
            .inner
            .db
            .query_download_summaries_async(
                query.filter_state,
                query.category,
                query.queue_id,
                query.search,
                query.cursor,
                query.limit,
            )
            .await?;
        self.inner.overlay_live_telemetry_batch(&mut items);
        Ok((items, next_cursor))
    }

    /// Returns detailed inspector metadata (`download.inspect`) with sensitive headers redacted.
    pub async fn inspect_download_async(
        &self,
        id: Uuid,
    ) -> Result<DownloadInspectorDetail, CoreError> {
        let mut rec = self
            .inner
            .db
            .load_download_async(id)
            .await?
            .ok_or(CoreError::NotFound(id))?;
        self.inner.attach_ephemeral_secrets(&mut rec);
        self.inner.overlay_live_telemetry(&mut rec.summary);
        let is_ephemeral = rec.ephemeral_session;

        let segments = self.get_segments_async(id).await?;
        let request_headers: HashMap<String, String> = rec
            .headers
            .clone()
            .into_iter()
            .map(|(k, v)| {
                let safe_v = if is_ephemeral || is_sensitive_header_name(&k) {
                    "[REDACTED]".to_string()
                } else if k.eq_ignore_ascii_case("referer") {
                    if let Ok(mut parsed) = url::Url::parse(&v) {
                        let _ = parsed.set_username("");
                        let _ = parsed.set_password(None);
                        if parsed.query().is_some() {
                            parsed.set_query(Some("[REDACTED]"));
                        }
                        parsed.to_string()
                    } else {
                        redact_url_userinfo(&v)
                    }
                } else {
                    v
                };
                (k, safe_v)
            })
            .collect();

        let mut retry_log = Vec::new();
        if let Some(ref err) = rec.summary.error {
            let msg = if is_ephemeral {
                scrub_urls_for_ephemeral(&err.message)
            } else {
                err.message.clone()
            };
            retry_log.push(format!("[{:?}] attempt {}: {}", err.code, err.attempts, msg));
        }

        let torrent = if rec.summary.source_kind == SourceKind::Torrent {
            self.inner.build_torrent_inspector_detail(id, &rec).await
        } else {
            None
        };

        if is_ephemeral {
            rec.summary.url = "ephemeral://redacted".to_string();
            rec.summary.source_page_url = None;
            rec.summary.error = rec.summary.error.as_ref().map(redact_error_for_ephemeral);
        }

        Ok(DownloadInspectorDetail {
            item: rec.summary.clone(),
            segments,
            request_headers,
            retry_log,
            mux_log: Vec::new(),
            torrent,
        })
    }

    /// Returns `true` when the lazy BitTorrent `TorrentRuntime` is currently initialized.
    pub fn is_torrent_runtime_active(&self) -> bool {
        self.inner.torrent_runtime_active.load(Ordering::Acquire)
    }

    /// Returns the bound BitTorrent TCP listen port if `TorrentRuntime` is active.
    pub async fn torrent_listen_port_async(&self) -> Option<u16> {
        self.inner
            .torrent_runtime
            .lock()
            .await
            .as_ref()
            .and_then(|rt| rt.listen_port())
    }

    /// Previews a `.torrent` payload, HTTP(S) `.torrent` URL, or `magnet:` URI.
    pub async fn preview_torrent_async(
        &self,
        input: Option<String>,
        torrent_base64: Option<String>,
        headers: HashMap<String, String>,
        cookies: Vec<CookieSpec>,
        proxy: Option<ProxyConfig>,
    ) -> Result<TorrentPreview, CoreError> {
        self.preview_torrent_with_options_async(
            input,
            torrent_base64,
            headers,
            cookies,
            proxy,
            false,
        )
        .await
    }

    pub async fn preview_torrent_with_options_async(
        &self,
        input: Option<String>,
        torrent_base64: Option<String>,
        headers: HashMap<String, String>,
        cookies: Vec<CookieSpec>,
        proxy: Option<ProxyConfig>,
        ephemeral_session: bool,
    ) -> Result<TorrentPreview, CoreError> {
        let is_magnet = input
            .as_deref()
            .is_some_and(crate::torrent::is_magnet_uri)
            && torrent_base64
                .as_deref()
                .is_none_or(|s| s.trim().is_empty());
        struct PreviewTeardownGuard {
            inner: Option<Arc<EngineInner>>,
            grace: Duration,
        }
        impl Drop for PreviewTeardownGuard {
            fn drop(&mut self) {
                if let Some(inner) = self.inner.take() {
                    inner.schedule_idle_torrent_teardown(self.grace);
                }
            }
        }
        let _teardown_guard = PreviewTeardownGuard {
            inner: if is_magnet {
                Some(self.inner.clone())
            } else {
                None
            },
            grace: Duration::from_millis(1200),
        };

        let save_dir = self.inner.default_save_dir();
        let eff_proxy = proxy.or_else(|| self.inner.default_proxy());
        let vault = self.inner.db.vault()?;
        let inner = self.inner.clone();
        crate::torrent::preview::preview_torrent(
            input.as_deref(),
            torrent_base64.as_deref(),
            &headers,
            &cookies,
            eff_proxy.as_ref(),
            &save_dir,
            &self.inner.db,
            &self.inner.torrent_preview_cache,
            &self.inner.client,
            Some(&vault),
            &self.inner.cfg.extra_ca_der,
            ephemeral_session,
            async move { inner.ensure_torrent_runtime().await },
        )
        .await
    }

    /// Updates selected file indices for a persisted BitTorrent download (and live handle if active).
    pub async fn set_torrent_file_selection_async(
        &self,
        id: Uuid,
        selected_indices: Vec<u32>,
    ) -> Result<DownloadSummary, CoreError> {
        if selected_indices.is_empty() {
            return Err(CoreError::InvalidUrl(
                "at least one torrent file must be selected".to_string(),
            ));
        }
        let meta = self
            .inner
            .db
            .load_torrent_metadata_async(id)
            .await?
            .ok_or(CoreError::NotFound(id))?;
        for &idx in &selected_indices {
            if idx as usize >= meta.files.len() {
                return Err(CoreError::TorrentMetadata(format!(
                    "selected file index {idx} out of range"
                )));
            }
        }
        self.inner
            .db
            .update_torrent_file_selection_async(id, &selected_indices)
            .await?;

        let summary = self.get_download_async(id).await?;
        if let Some(rt) = self.inner.torrent_runtime.lock().await.as_ref().cloned()
            && let Some(handle) = rt.get_handle(id)
        {
            let only_set: std::collections::HashSet<usize> =
                selected_indices.iter().map(|&i| i as usize).collect();
            if let Ok(sess) = rt.session_for(summary.ephemeral_session).await {
                let _ = sess.update_only_files(&handle, &only_set).await;
            }
        }

        emit_state_changed(&self.inner.events_tx, id, summary.state, &summary);
        Ok(summary)
    }

    /// Starts or resumes seeding a completed BitTorrent download.
    pub async fn start_seeding_async(
        &self,
        id: Uuid,
        policy_override: Option<SeedingPolicy>,
    ) -> Result<DownloadSummary, CoreError> {
        let rec = self
            .inner
            .db
            .load_download_async(id)
            .await?
            .ok_or(CoreError::NotFound(id))?;
        if rec.summary.source_kind != SourceKind::Torrent {
            return Err(CoreError::InvalidUrl(
                "download is not a BitTorrent item".to_string(),
            ));
        }
        if rec.summary.state != DownloadState::Completed {
            return Err(CoreError::InvalidStateTransition {
                from: rec.summary.state,
                to: DownloadState::Completed,
            });
        }
        let meta = self
            .inner
            .db
            .load_torrent_metadata_async(id)
            .await?
            .ok_or(CoreError::NotFound(id))?;
        let rt = self.inner.ensure_torrent_runtime().await?;
        let default_proxy = self.inner.default_proxy();
        crate::torrent::supervisor::start_seeding_existing_torrent(
            &rec,
            &meta,
            &rt,
            default_proxy.as_ref(),
            &self.inner.db,
            &self.inner.active_telemetry,
            &self.inner.events_tx,
            policy_override,
        )
        .await?;
        self.get_download_async(id).await
    }

    /// Stops active seeding for a BitTorrent download and checkpoints its counters.
    pub async fn set_torrent_seeding_policy_async(
        &self,
        id: Uuid,
        policy: SeedingPolicy,
    ) -> Result<DownloadSummary, CoreError> {
        let rec = self
            .inner
            .db
            .load_download_async(id)
            .await?
            .ok_or(CoreError::NotFound(id))?;
        if rec.summary.source_kind != SourceKind::Torrent {
            return Err(CoreError::InvalidUrl(
                "download is not a BitTorrent item".to_string(),
            ));
        }
        let meta = self
            .inner
            .db
            .load_torrent_metadata_async(id)
            .await?
            .ok_or(CoreError::NotFound(id))?;
        self.inner
            .db
            .update_torrent_seeding_state_async(
                id,
                meta.seeding_active,
                meta.uploaded_bytes,
                meta.seeding_elapsed_ms,
                Some(policy),
            )
            .await?;
        if let Some(rt) = self.inner.torrent_runtime.lock().await.as_ref().cloned() {
            let _ = rt.update_active_seeder_policy(id, policy);
        }
        let updated = self
            .inner
            .db
            .load_download_async(id)
            .await?
            .ok_or(CoreError::NotFound(id))?
            .summary.clone();
        emit_state_changed(&self.inner.events_tx, id, rec.summary.state, &updated);
        Ok(updated)
    }

    pub async fn stop_seeding_async(&self, id: Uuid) -> Result<DownloadSummary, CoreError> {
        let rt = self.inner.torrent_runtime.lock().await.as_ref().cloned();
        let stopped = if let Some(rt) = rt {
            rt.stop_seeding(
                id,
                &self.inner.db,
                &self.inner.active_telemetry,
                &self.inner.events_tx,
            )
            .await?
        } else {
            false
        };
        if !stopped {
            if let Ok(Some(meta)) = self.inner.db.load_torrent_metadata_async(id).await
                && meta.seeding_active
            {
                let _ = self
                    .inner
                    .db
                    .update_torrent_seeding_state_async(
                        id,
                        false,
                        meta.uploaded_bytes,
                        meta.seeding_elapsed_ms,
                        None,
                    )
                    .await;
            }
        } else {
            self.inner.maybe_teardown_idle_torrent_runtime().await;
        }
        self.get_download_async(id).await
    }

    pub fn get_segments(&self, id: Uuid) -> Result<Vec<SegmentSpan>, CoreError> {
        let pool = self
            .inner
            .active_telemetry
            .lock()
            .ok()
            .and_then(|guard| guard.get(&id).cloned())
            .and_then(|t| t.segment_pool.lock().ok().and_then(|g| g.clone()));
        if let Some(pool) = pool {
            return Ok(pool.snapshot_spans());
        }
        self.inner.db.load_segments(id)
    }

    pub async fn get_segments_async(&self, id: Uuid) -> Result<Vec<SegmentSpan>, CoreError> {
        let pool = self
            .inner
            .active_telemetry
            .lock()
            .ok()
            .and_then(|guard| guard.get(&id).cloned())
            .and_then(|t| t.segment_pool.lock().ok().and_then(|g| g.clone()));
        if let Some(pool) = pool {
            return Ok(pool.snapshot_spans());
        }
        self.inner.db.load_segments_async(id).await
    }

    pub fn active_count_in_queue(&self, queue_id: &str) -> usize {
        self.inner.active_count_in_queue(queue_id)
    }

    pub fn queued_count(&self) -> u32 {
        self.inner.queued_count.load(Ordering::Relaxed)
    }

    /// Returns `(active_count, global_speed_bps)` from live in-memory telemetry (zero SQLite I/O).
    pub fn active_transfer_snapshot(&self) -> (u32, u64) {
        let Ok(guard) = self.inner.active_telemetry.lock() else {
            return (0, 0);
        };
        let count = guard.len() as u32;
        let speed: u64 = guard
            .values()
            .map(|t| t.speed_bps.load(Ordering::Relaxed))
            .sum();
        (count, speed)
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<ServerEvent> {
        self.inner.events_tx.subscribe()
    }

    pub fn subscribe_progress(&self) -> watch::Receiver<Option<ProgressTick>> {
        self.inner.telemetry_ctrl.subscribe()
    }

    /// Best-effort idle memory trim (tears down idle torrent runtime, trims SQLite memory,
    /// evicts global HTTP/Grabber/yt-dlp caches, and invokes optional allocator trim hook).
    pub async fn trim_idle_memory_async(&self) {
        self.inner.trim_idle_memory_async().await;
    }

    /// Returns the latest `ProgressTick` snapshot for pull-based UI polling (`poll_telemetry`).
    pub fn poll_telemetry_snapshot(
        &self,
        inspected_id: Option<Uuid>,
        include_items: bool,
    ) -> ProgressTick {
        self.inner
            .telemetry_ctrl
            .latest_snapshot(inspected_id, include_items)
    }

    pub fn set_telemetry_mode(&self, mode: TelemetryMode) {
        self.inner.telemetry_ctrl.set_mode(mode);
    }

    pub fn telemetry_mode(&self) -> TelemetryMode {
        self.inner.telemetry_ctrl.mode()
    }

    pub fn set_inspected_download(&self, id: Option<Uuid>) {
        self.inner.telemetry_ctrl.set_inspected_download(id);
    }

    pub fn has_inspected_download(&self) -> bool {
        self.inner.telemetry_ctrl.has_inspected_download()
    }

    pub async fn wait_for_terminal(
        &self,
        id: Uuid,
        timeout: Duration,
    ) -> Result<DownloadSummary, CoreError> {
        self.wait_for_terminal_opt(id, Some(timeout)).await
    }

    /// Awaits until download `id` reaches a terminal state (`Completed` or `Error`),
    /// with an optional timeout (`None` waits indefinitely).
    pub async fn wait_for_terminal_opt(
        &self,
        id: Uuid,
        timeout: Option<Duration>,
    ) -> Result<DownloadSummary, CoreError> {
        let mut rx = self.inner.events_tx.subscribe();
        let current = self.get_download_async(id).await?;
        if current.state.is_terminal() {
            return Ok(current);
        }

        let deadline = timeout.map(|d| tokio::time::Instant::now() + d);

        loop {
            let sleep_fut = async {
                match deadline {
                    Some(dl) => tokio::time::sleep_until(dl).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                _ = sleep_fut => {
                    return Err(CoreError::Internal(format!("timed out waiting for download {id}")));
                }
                _ = self.inner.shutdown.cancelled() => {
                    return self.get_download_async(id).await;
                }
                msg = rx.recv() => {
                    match msg {
                        Ok(ServerEvent::StateChanged { id: ev_id, item, .. }) if ev_id == id && item.state.is_terminal() => {
                            return Ok(item);
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let latest = self.get_download_async(id).await?;
                            if latest.state.is_terminal() {
                                return Ok(latest);
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            return self.get_download_async(id).await;
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    pub async fn shutdown_graceful(&self) {
        self.inner.shutdown_graceful().await;
    }

    // --- Site Grabber Projects & Periodic Sync ---

    pub async fn list_grabber_projects_async(&self) -> Result<Vec<GrabberProject>, CoreError> {
        self.inner.db.list_grabber_projects_async().await
    }

    pub async fn upsert_grabber_project_async(
        &self,
        project: GrabberProject,
    ) -> Result<GrabberProject, CoreError> {
        let normalized =
            crate::grabber::normalize_grabber_project(project, &self.inner.default_save_dir());
        self.inner
            .db
            .upsert_grabber_project_async(normalized.clone())
            .await?;
        self.inner.scheduler_wake.notify_one();
        let _ = self.inner.events_tx.send(ServerEvent::GrabberUpdated {
            project: normalized.clone(),
        });
        Ok(normalized)
    }

    pub async fn delete_grabber_project_async(&self, id: &str) -> Result<(), CoreError> {
        self.cancel_grabber_project(id);
        let res = self
            .inner
            .db
            .delete_grabber_project_async(id.to_string())
            .await;
        self.inner.scheduler_wake.notify_one();
        res
    }

    pub async fn list_grabber_assets_async(
        &self,
        project_id: &str,
    ) -> Result<Vec<GrabberAsset>, CoreError> {
        self.inner
            .db
            .list_grabber_assets_async(project_id.to_string())
            .await
    }

    pub fn cancel_grabber_project(&self, project_id: &str) -> bool {
        if let Ok(mut guard) = self.inner.running_grabbers.lock()
            && let Some((_, tok)) = guard.remove(project_id)
        {
            tok.cancel();
            return true;
        }
        false
    }

    /// Starts a Site Grabber project asynchronously in the background, emitting live
    /// `ServerEvent::GrabberUpdated` frames as pages and assets are processed.
    pub async fn start_grabber_project_background(
        &self,
        project_id: &str,
    ) -> Result<GrabberProject, CoreError> {
        let mut project = self
            .inner
            .db
            .get_grabber_project_async(project_id.to_string())
            .await?
            .ok_or_else(|| CoreError::ResourceNotFound(format!("grabber project '{project_id}'")))?;

        let Some((run_id, cancel)) = try_register_grabber_run(&self.inner, project_id) else {
            return Ok(project);
        };

        project.state = GrabberRunState::Crawling;
        project.last_error = None;
        if let Err(err) = self
            .inner
            .db
            .upsert_grabber_project_async(project.clone())
            .await
        {
            release_grabber_run(&self.inner, project_id, run_id);
            return Err(err);
        }
        let _ = self.inner.events_tx.send(ServerEvent::GrabberUpdated {
            project: project.clone(),
        });

        let inner = self.inner.clone();
        let pid = project_id.to_string();
        tokio::spawn(async move {
            let _ =
                execute_grabber_project_with_run(inner, &pid, Some((run_id, cancel)), false).await;
        });
        Ok(project)
    }

    /// Executes a Site Grabber project to completion and returns its full `GrabberRunReport`.
    pub async fn run_grabber_project_async(
        &self,
        project_id: &str,
    ) -> Result<GrabberRunReport, CoreError> {
        execute_grabber_project_with_run(self.inner.clone(), project_id, None, true).await
    }

    pub async fn list_sync_items_async(&self) -> Result<Vec<SyncTrackedUrl>, CoreError> {
        self.inner.db.list_sync_items_async().await
    }

    pub async fn upsert_sync_item_async(
        &self,
        item: SyncTrackedUrl,
    ) -> Result<SyncTrackedUrl, CoreError> {
        let trimmed_url = item.url.trim();
        if let Some(dl_id) = item.last_download_id
            && let Some(rec) = self.inner.db.load_download_async(dl_id).await?
            && rec.ephemeral_session
        {
            return Err(CoreError::InvalidUrl(
                "incognito downloads cannot be tracked for periodic sync".to_string(),
            ));
        }
        let (existing, _) = self
            .list_downloads_filtered_async(Default::default())
            .await?;
        let in_ephemeral_secrets = self
            .inner
            .ephemeral_secrets
            .lock()
            .ok()
            .is_some_and(|g| g.values().any(|s| s.url.trim() == trimmed_url));
        if in_ephemeral_secrets
            || existing
                .iter()
                .any(|d| d.ephemeral_session && d.url.trim() == trimmed_url)
        {
            return Err(CoreError::InvalidUrl(
                "incognito downloads cannot be tracked for periodic sync".to_string(),
            ));
        }
        let normalized =
            crate::sync::normalize_sync_item(item, &self.inner.default_save_dir());
        self.inner
            .db
            .upsert_sync_item_async(normalized.clone())
            .await?;
        self.inner.scheduler_wake.notify_one();
        let _ = self.inner.events_tx.send(ServerEvent::SyncUpdated {
            item: normalized.clone(),
        });
        Ok(normalized)
    }

    pub async fn delete_sync_item_async(&self, id: &str) -> Result<(), CoreError> {
        let res = self.inner.db.delete_sync_item_async(id.to_string()).await;
        self.inner.scheduler_wake.notify_one();
        res
    }

    /// Checks a tracked URL with `If-None-Match` / `If-Modified-Since` / `HEAD` and enqueues
    /// a fresh download only when the remote file is new or modified (or missing locally).
    pub async fn run_sync_item_async(&self, id: &str) -> Result<SyncCheckOutcome, CoreError> {
        execute_sync_item(self.inner.clone(), id).await
    }

    /// Evaluates all due periodic sync items and Grabber Projects as of `now_ms`.
    pub async fn evaluate_periodic_sync_once_async(
        &self,
        now_ms: i64,
    ) -> Result<Vec<SyncCheckOutcome>, CoreError> {
        let (outcomes, _) = evaluate_due_periodic_sync(self.inner.clone(), now_ms, true).await?;
        Ok(outcomes)
    }

    pub fn abort_all_for_crash_simulation(&self) {
        if let Ok(mut guard) = self.inner.running.lock() {
            for (_, task) in guard.drain() {
                if let Some(ref handle) = task.handle {
                    handle.abort();
                }
            }
        }
        self.inner.shutdown.cancel();
    }
}

impl EngineInner {
    fn default_save_dir(&self) -> PathBuf {
        self.runtime_settings
            .lock()
            .map(|r| r.default_save_dir.clone())
            .unwrap_or_else(|_| self.cfg.default_save_dir.clone())
    }

    fn default_connections(&self) -> u32 {
        self.runtime_settings
            .lock()
            .map(|r| r.default_connections)
            .unwrap_or(self.cfg.default_connections)
            .clamp(1, 32)
    }

    fn auto_route_categories(&self) -> bool {
        self.runtime_settings
            .lock()
            .map(|r| r.auto_route_categories)
            .unwrap_or(self.cfg.auto_route_categories)
    }

    fn default_proxy(&self) -> Option<ProxyConfig> {
        self.runtime_settings
            .lock()
            .map(|r| r.default_proxy.clone())
            .unwrap_or_else(|_| self.cfg.default_proxy.clone())
    }

    fn http_client_for_proxy(&self, proxy: Option<&ProxyConfig>) -> Result<reqwest::Client, CoreError> {
        match proxy {
            Some(p) => {
                let extra_ca_refs: Vec<&[u8]> =
                    self.cfg.extra_ca_der.iter().map(Vec::as_slice).collect();
                build_http_client_with_proxy_and_roots(Some(p), &extra_ca_refs)
            }
            None => Ok(self.client.clone()),
        }
    }

    fn ffmpeg_path(&self) -> Option<String> {
        self.runtime_settings
            .lock()
            .ok()
            .and_then(|r| r.ffmpeg_path.clone())
    }

    fn ytdlp_path(&self) -> Option<String> {
        self.runtime_settings
            .lock()
            .ok()
            .and_then(|r| r.ytdlp_path.clone())
    }

    fn quickjs_path(&self) -> Option<String> {
        self.runtime_settings
            .lock()
            .ok()
            .and_then(|r| r.quickjs_path.clone())
    }

    fn has_active_media_task(&self) -> bool {
        if self.active_ytdlp_global.load(Ordering::Relaxed) > 0 {
            return true;
        }
        if let Ok(guard) = self.active_telemetry.lock() {
            for telem in guard.values() {
                if telem.state() == DownloadState::Merging {
                    return true;
                }
            }
        }
        false
    }

    fn ytdlp_enabled(&self) -> bool {
        self.runtime_settings
            .lock()
            .map(|r| r.ytdlp_enabled)
            .unwrap_or(true)
    }

    fn current_settings_snapshot(&self) -> AppSettings {
        let rt = self.runtime_settings.lock().ok();
        let default_save_dir = rt
            .as_ref()
            .map(|r| r.default_save_dir.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.cfg.default_save_dir.to_string_lossy().into_owned());
        let default_connections = rt
            .as_ref()
            .map(|r| r.default_connections)
            .unwrap_or(self.cfg.default_connections);
        let auto_route_categories = rt
            .as_ref()
            .map(|r| r.auto_route_categories)
            .unwrap_or(self.cfg.auto_route_categories);
        let default_proxy = rt
            .as_ref()
            .and_then(|r| r.default_proxy.clone())
            .or_else(|| self.cfg.default_proxy.clone());
        let ffmpeg_path = rt.as_ref().and_then(|r| r.ffmpeg_path.clone());
        let ytdlp_path = rt.as_ref().and_then(|r| r.ytdlp_path.clone());
        let quickjs_path = rt.as_ref().and_then(|r| r.quickjs_path.clone());
        let ytdlp_enabled = rt.as_ref().map(|r| r.ytdlp_enabled).unwrap_or(true);
        let torrent_settings = rt
            .as_ref()
            .map(|r| r.torrent.clone())
            .unwrap_or_default();
        drop(rt);
        let antivirus = self
            .antivirus
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();

        AppSettings {
            default_save_dir,
            default_connections,
            global_speed_limit_bps: self.global_limiter.limit(),
            auto_route_categories,
            default_proxy,
            antivirus,
            ffmpeg_path,
            ytdlp_path,
            quickjs_path,
            ytdlp_enabled,
            torrent: torrent_settings,
            ..AppSettings::default()
        }
    }

    async fn ensure_torrent_runtime(
        &self,
    ) -> Result<Arc<crate::torrent::runtime::TorrentRuntime>, CoreError> {
        if self.shutdown.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        self.torrent_preview_gen.fetch_add(1, Ordering::AcqRel);
        let default_proxy = self.default_proxy();
        let desired_proxy_url = crate::torrent::runtime::resolve_torrent_socks5_proxy_url(
            default_proxy.as_ref(),
        )?;
        let mut guard = self.torrent_runtime.lock().await;
        if self.shutdown.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        if let Some(ref existing) = *guard {
            if existing.socks5_proxy_url() == desired_proxy_url.as_deref() {
                return Ok(existing.clone());
            }
            let has_active_torrent_dl = self
                .running
                .lock()
                .map(|g| g.values().any(|t| t.source_kind == SourceKind::Torrent))
                .unwrap_or(false);
            if has_active_torrent_dl
                || existing.active_seeder_count() > 0
                || existing.active_preview_count() > 0
                || existing.active_ephemeral_preview_count() > 0
            {
                return Ok(existing.clone());
            }
            if let Some(old) = guard.take() {
                self.torrent_runtime_active.store(false, Ordering::Release);
                old.shutdown(&self.db, &self.active_telemetry, &self.events_tx)
                    .await;
            }
        }
        let data_dir = self
            .cfg
            .db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let default_save_dir = self.default_save_dir();
        let torrent_settings = self
            .runtime_settings
            .lock()
            .map(|r| r.torrent.clone())
            .unwrap_or_default();
        let global_dl_limit = self.global_limiter.limit();
        let rt = crate::torrent::runtime::TorrentRuntime::new(
            &data_dir,
            default_save_dir,
            &torrent_settings,
            global_dl_limit,
            default_proxy.as_ref(),
            self.shutdown.clone(),
        )
        .await?;
        *guard = Some(rt.clone());
        self.torrent_runtime_active.store(true, Ordering::Release);
        Ok(rt)
    }

    fn schedule_idle_torrent_teardown(self: &Arc<Self>, grace: Duration) {
        let seq = self.torrent_preview_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let inner = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = inner.shutdown.cancelled() => return,
                _ = tokio::time::sleep(grace) => {}
            }
            if inner.torrent_preview_gen.load(Ordering::Acquire) == seq {
                inner.maybe_teardown_idle_torrent_runtime().await;
            }
        });
    }

    async fn maybe_teardown_idle_torrent_runtime(&self) {
        let has_active_torrent_dl = self
            .running
            .lock()
            .map(|g| g.values().any(|t| t.source_kind == SourceKind::Torrent))
            .unwrap_or(false);
        if has_active_torrent_dl {
            return;
        }
        let rt_to_stop = {
            let mut guard = self.torrent_runtime.lock().await;
            let Some(ref rt) = *guard else {
                return;
            };
            if rt.active_seeder_count() > 0
                || rt.active_preview_count() > 0
                || rt.active_ephemeral_preview_count() > 0
            {
                return;
            }
            let still_active_dl = self
                .running
                .lock()
                .map(|g| g.values().any(|t| t.source_kind == SourceKind::Torrent))
                .unwrap_or(false);
            if still_active_dl {
                return;
            }
            self.torrent_runtime_active.store(false, Ordering::Release);
            guard.take()
        };
        if let Some(rt) = rt_to_stop {
            rt.shutdown(&self.db, &self.active_telemetry, &self.events_tx)
                .await;
        }
    }

    async fn build_torrent_inspector_detail(
        &self,
        id: Uuid,
        rec: &PersistedDownload,
    ) -> Option<TorrentInspectorDetail> {
        let meta = self.db.load_torrent_metadata_async(id).await.ok().flatten()?;
        let rt_opt = self.torrent_runtime.lock().await.as_ref().cloned();
        let handle = rt_opt.as_ref().and_then(|rt| rt.get_handle(id));

        let files: Vec<TorrentFileInfo> = if let Some(ref h) = handle {
            let fp = h.stats().file_progress;
            meta.files
                .iter()
                .map(|f| TorrentFileInfo {
                    index: f.file_index,
                    path: f.rel_path.clone(),
                    size_bytes: f.length_bytes,
                    downloaded_bytes: fp.get(f.file_index as usize).copied().unwrap_or(f.downloaded_bytes),
                    selected: f.selected,
                    priority: f.priority,
                })
                .collect()
        } else {
            meta.files
                .iter()
                .map(|f| TorrentFileInfo {
                    index: f.file_index,
                    path: f.rel_path.clone(),
                    size_bytes: f.length_bytes,
                    downloaded_bytes: f.downloaded_bytes,
                    selected: f.selected,
                    priority: f.priority,
                })
                .collect()
        };

        let mut peers_out = Vec::new();
        let mut trackers_out = Vec::new();
        let mut upload_bps = 0u64;
        let mut uploaded_bytes = meta.uploaded_bytes;
        let mut seeding = meta.seeding_active;

        if let Some(ref h) = handle {
            let stats = h.stats();
            uploaded_bytes = uploaded_bytes.max(stats.uploaded_bytes);
            if let Some(ref live) = stats.live {
                upload_bps = live.upload_speed.as_bytes();
            }
            if let Some(live_state) = h.live() {
                let snap = live_state.per_peer_stats_snapshot(Default::default());
                for (addr, ps) in snap.peers {
                    peers_out.push(TorrentPeerInfo {
                        addr,
                        client: ps.client_name,
                        dl_bps: 0,
                        up_bps: 0,
                        progress_percent: 0,
                        flags: ps.state.to_string(),
                    });
                }
            }
            for tr in &h.shared().trackers {
                trackers_out.push(TorrentTrackerInfo {
                    url: tr.to_string(),
                    status: "active".to_string(),
                    peers: None,
                    seeds: None,
                    next_announce_secs: None,
                    last_error: None,
                });
            }
        }

        if let Some(ref rt) = rt_opt
            && let Some(tel) = rt.active_seeder_telemetry(id)
        {
            seeding = tel.seeding.load(Ordering::Relaxed);
            upload_bps = tel.upload_bps.load(Ordering::Relaxed);
            uploaded_bytes = tel.uploaded_bytes.load(Ordering::Relaxed);
        }

        // Uniform/completed piece state renders from completed/progress_ratio without per-piece arrays.
        let piece_states = Vec::new();
        let (dht_enabled, pex_enabled) = self
            .runtime_settings
            .lock()
            .map(|r| (r.torrent.enable_dht, r.torrent.enable_pex))
            .unwrap_or((true, true));

        Some(TorrentInspectorDetail {
            info_hash: if rec.ephemeral_session {
                "ephemeral".to_string()
            } else {
                meta.info_hash
            },
            magnet_uri: if rec.ephemeral_session {
                None
            } else {
                meta.magnet_uri
            },
            piece_count: meta.piece_count,
            piece_length: meta.piece_length,
            piece_states,
            files,
            peers: peers_out,
            trackers: trackers_out,
            dht_enabled: dht_enabled && !meta.private_torrent,
            pex_enabled: pex_enabled && !meta.private_torrent,
            uploaded_bytes,
            upload_bps,
            seeding,
            seeding_policy: meta.seeding_policy,
            sequential: meta.sequential,
            logs: Vec::new(),
        })
    }

    fn overlay_live_telemetry(&self, summary: &mut DownloadSummary) {
        if let Ok(guard) = self.active_telemetry.lock()
            && let Some(t) = guard.get(&summary.id)
        {
            apply_active_telemetry(summary, t);
        }
    }

    fn overlay_live_telemetry_batch(&self, summaries: &mut [DownloadSummary]) {
        let Ok(guard) = self.active_telemetry.lock() else {
            return;
        };
        if guard.is_empty() {
            return;
        }
        for summary in summaries {
            if let Some(t) = guard.get(&summary.id) {
                apply_active_telemetry(summary, t);
            }
        }
    }

    fn store_prompt_session(
        &self,
        headers: HashMap<String, String>,
        cookies: Vec<CookieSpec>,
        ephemeral_session: bool,
    ) -> Option<String> {
        if headers.is_empty() && cookies.is_empty() && !ephemeral_session {
            return None;
        }
        let Ok(mut guard) = self.pending_prompt_sessions.lock() else {
            return None;
        };
        let now = Instant::now();
        guard.retain(|_, s| now.duration_since(s.created_at) < PROMPT_SESSION_TTL);
        while guard.len() >= MAX_PENDING_PROMPT_SESSIONS {
            let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, v)| v.created_at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            guard.remove(&oldest);
        }
        let token = Uuid::now_v7().to_string();
        guard.insert(
            token.clone(),
            PendingPromptSession {
                headers,
                cookies,
                ephemeral_session,
                created_at: now,
            },
        );
        Some(token)
    }

    fn peek_prompt_session(
        &self,
        token: &str,
    ) -> Option<(HashMap<String, String>, Vec<CookieSpec>, bool)> {
        let mut guard = self.pending_prompt_sessions.lock().ok()?;
        let now = Instant::now();
        guard.retain(|_, s| now.duration_since(s.created_at) < PROMPT_SESSION_TTL);
        let s = guard.get(token)?;
        Some((s.headers.clone(), s.cookies.clone(), s.ephemeral_session))
    }

    fn apply_prompt_session_token(&self, params: &mut AddDownloadParams) {
        let Some(token) = params.session_token.take() else {
            return;
        };
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(mut guard) = self.pending_prompt_sessions.lock() else {
            return;
        };
        let now = Instant::now();
        guard.retain(|_, s| now.duration_since(s.created_at) < PROMPT_SESSION_TTL);
        if let Some(session) = guard.remove(trimmed) {
            if params.headers.is_empty() {
                params.headers = session.headers.clone();
            }
            if params.cookies.is_empty() {
                params.cookies = session.cookies.clone();
            }
            if session.ephemeral_session {
                params.ephemeral_session = true;
            }
        }
    }

    async fn add_download_async(
        self: &Arc<Self>,
        mut params: AddDownloadParams,
    ) -> Result<DownloadSummary, CoreError> {
        if let Some(ref sel) = params.media_selection {
            crate::media::validate_clip_range(sel)?;
        }
        self.apply_prompt_session_token(&mut params);
        let categories = self.db.list_categories_async().await.unwrap_or_default();
        let start_mode = params.start_mode;
        let (rec, vault_entry, ephemeral) = self.prepare_download_record(params, &categories);
        let life_lock = self.lifecycle_lock(rec.summary.id);
        let _life_guard = life_lock.lock().await;

        if let Some(entry) = vault_entry {
            let vault = self.db.vault()?;
            vault.save_async(entry).await?;
        }

        self.db.upsert_download_async(rec.clone()).await?;

        if let Some(secrets) = ephemeral
            && let Ok(mut guard) = self.ephemeral_secrets.lock()
        {
            guard.insert(rec.summary.id, secrets);
        }

        let summary = rec.summary.clone();
        emit_item_added(&self.events_tx, &summary);

        if start_mode != StartMode::Paused {
            self.cancel_post_queue_action(&rec.summary.queue_id);
        }
        if start_mode == StartMode::Now {
            self.spawn_supervisor_async(rec, false, None).await?;
        } else if start_mode == StartMode::Queue {
            self.queued_count.fetch_add(1, Ordering::Relaxed);
            self.scheduler_wake.notify_one();
        }

        Ok(summary)
    }

    fn prepare_download_record(
        &self,
        params: AddDownloadParams,
        categories: &[CategoryRule],
    ) -> (
        PersistedDownload,
        Option<CredentialEntry>,
        Option<EphemeralSecrets>,
    ) {
        let id = Uuid::now_v7();
        let explicit_save_dir = params.save_dir_override.is_some();
        let explicit_category = params.category_override.is_some();

        let filename = params
            .filename_override
            .as_deref()
            .map(sanitize_windows_filename)
            .filter(|s| !s.is_empty())
            .unwrap_or_default();

        let category = params.category_override.unwrap_or_else(|| {
            if filename.is_empty() {
                CategoryKind::General
            } else {
                infer_category(&filename, None)
            }
        });

        let save_dir = if let Some(dir) = params.save_dir_override.clone() {
            dir
        } else if explicit_category && self.auto_route_categories() {
            resolve_category_save_dir(categories, category)
                .unwrap_or_else(|| self.default_save_dir().to_string_lossy().into_owned())
        } else {
            self.default_save_dir().to_string_lossy().into_owned()
        };

        let initial_state = match params.start_mode {
            StartMode::Now | StartMode::Queue => DownloadState::Queued,
            StartMode::Paused => DownloadState::Paused,
        };

        let max_connections = params
            .max_connections
            .unwrap_or_else(|| self.default_connections())
            .clamp(1, 32);

        let mut headers = params.headers;
        let cookies = params.cookies;
        let ephemeral_session = params.ephemeral_session;
        let mut vault_entry = None;

        // Strip embedded URL userinfo (`user:pass@`) before storing in SQLite or exposing in
        // `DownloadSummary`, saving extracted credentials in the DPAPI-encrypted `CredentialVault`
        // (or keeping them RAM-only when `ephemeral_session == true`).
        if let Ok(parsed_url) = url::Url::parse(&params.url)
            && (!parsed_url.username().is_empty() || parsed_url.password().is_some())
        {
            let user = percent_decode(parsed_url.username());
            let pass = parsed_url
                .password()
                .map(percent_decode)
                .unwrap_or_default();
            if ephemeral_session {
                let has_auth_hdr = headers
                    .keys()
                    .any(|k| k.eq_ignore_ascii_case("authorization"));
                if !has_auth_hdr
                    && matches!(parsed_url.scheme(), "http" | "https" | "ftp" | "ftps")
                    && !user.is_empty()
                {
                    headers.insert("Authorization".to_string(), build_basic_header(&user, &pass));
                }
            } else if let Some(host) = parsed_url.host_str()
                && !user.is_empty()
            {
                vault_entry = Some(CredentialEntry {
                    scope: CredentialScope::Site,
                    host: host.to_string(),
                    realm: String::new(),
                    scheme: None,
                    domain: None,
                    username: user,
                    password: pass,
                });
            }
        }

        let safe_url = redact_url_userinfo(&params.url);
        let safe_source_page_url = if ephemeral_session {
            None
        } else {
            params.source_page_url.as_deref().map(redact_url_userinfo)
        };

        let url_path_lower = url::Url::parse(&safe_url)
            .map(|u| u.path().to_ascii_lowercase())
            .unwrap_or_else(|_| safe_url.to_ascii_lowercase());
        let is_extractor_url = crate::media::is_ytdlp_extractor_url(&safe_url);
        let ytdlp_ready = self.ytdlp_enabled()
            && crate::media::resolve_ytdlp_binary_in(
                self.ytdlp_path().as_deref(),
                Some(self.tools_manager.managed_dir()),
            )
            .is_some();
        let is_torrent = params.torrent_selection.is_some()
            || crate::torrent::is_torrent_input(&safe_url);
        let source_kind = if is_torrent {
            SourceKind::Torrent
        } else if safe_url.to_ascii_lowercase().starts_with("ftp://")
            || safe_url.to_ascii_lowercase().starts_with("ftps://")
        {
            SourceKind::Ftp
        } else if url_path_lower.ends_with(".m3u8") {
            SourceKind::Hls
        } else if url_path_lower.ends_with(".mpd") {
            SourceKind::Dash
        } else if is_extractor_url && (ytdlp_ready || params.media_selection.is_some()) {
            SourceKind::YtDlp
        } else if params.media_selection.is_some() {
            SourceKind::Hls
        } else {
            SourceKind::Http
        };

        let mut filename = filename;
        let mut category = category;
        if matches!(
            source_kind,
            SourceKind::Hls | SourceKind::Dash | SourceKind::YtDlp
        ) {
            let ext = params
                .media_selection
                .as_ref()
                .map(|m| m.container.as_str())
                .unwrap_or("mp4");
            if filename.is_empty() {
                filename = sanitize_windows_filename(&format!("video.{ext}"));
            } else {
                let lower_fn = filename.to_ascii_lowercase();
                if lower_fn.ends_with(".m3u8") || lower_fn.ends_with(".mpd") {
                    let stem = filename
                        .rsplit_once('.')
                        .map(|(s, _)| s)
                        .unwrap_or(&filename);
                    filename = sanitize_windows_filename(&format!("{stem}.{ext}"));
                } else if source_kind == SourceKind::YtDlp
                    && !lower_fn.ends_with(&format!(".{ext}"))
                    && !matches!(
                        lower_fn.rsplit_once('.').map(|(_, e)| e),
                        Some("mp4" | "mkv" | "webm" | "mp3" | "m4a" | "opus" | "flac")
                    )
                {
                    filename = sanitize_windows_filename(&format!("{filename}.{ext}"));
                }
            }
            if !explicit_category {
                category = if matches!(ext, "mp3" | "m4a") {
                    CategoryKind::Music
                } else {
                    CategoryKind::Video
                };
            }
        }
        let part_path = if source_kind == SourceKind::Torrent || filename.is_empty() {
            String::new()
        } else {
            part_path_for(&PathBuf::from(&save_dir).join(&filename))
                .to_string_lossy()
                .into_owned()
        };

        if let Some(ref ts) = params.torrent_selection
            && let Ok(mut guard) = self.pending_torrent_selections.lock()
        {
            let now = prune_pending_selections_locked(&mut guard);
            guard.insert(id, (ts.clone(), now));
        }

        let summary = DownloadSummary {
            id,
            url: if ephemeral_session {
                "ephemeral://redacted".to_string()
            } else {
                safe_url.clone()
            },
            source_page_url: safe_source_page_url,
            filename,
            save_dir,
            category,
            queue_id: params.queue_id,
            state: initial_state,
            total_bytes: None,
            downloaded_bytes: 0,
            resumable: false,
            max_connections,
            active_connections: 0,
            speed_bps: 0,
            eta_seconds: None,
            speed_limit_bps: params.speed_limit_bps,
            source_kind,
            etag: None,
            last_modified: None,
            expected_checksum: params.expected_checksum,
            error: None,
            link_refresh_armed: false,
            created_at_ms: Utc::now().timestamp_millis(),
            completed_at_ms: None,
            ephemeral_session,
            torrent: None,
        };

        let ephemeral = if ephemeral_session {
            Some(EphemeralSecrets {
                url: safe_url,
                headers: headers.clone(),
                cookies: cookies.clone(),
                media_selection: params.media_selection.clone(),
                torrent_selection: params.torrent_selection.clone(),
            })
        } else {
            None
        };

        let rec = PersistedDownload {
            summary,
            headers,
            cookies,
            part_path,
            proxy: params.proxy,
            ftp_mode: params.ftp_mode,
            conflict_policy: params.conflict_policy,
            explicit_save_dir,
            explicit_category,
            ephemeral_session,
            media_selection: params.media_selection,
        };

        (rec, vault_entry, ephemeral)
    }

    fn attach_ephemeral_secrets(&self, rec: &mut PersistedDownload) {
        if rec.ephemeral_session
            && let Ok(guard) = self.ephemeral_secrets.lock()
            && let Some(secrets) = guard.get(&rec.summary.id)
        {
            if rec.summary.url == "ephemeral://redacted" || rec.summary.url.is_empty() {
                rec.summary.url = secrets.url.clone();
            }
            if rec.headers.is_empty() {
                rec.headers = secrets.headers.clone();
            }
            if rec.cookies.is_empty() {
                rec.cookies = secrets.cookies.clone();
            }
            if rec.media_selection.is_none() {
                rec.media_selection = secrets.media_selection.clone();
            }
            if let Some(ref ts) = secrets.torrent_selection
                && let Ok(mut pts) = self.pending_torrent_selections.lock()
            {
                let now = prune_pending_selections_locked(&mut pts);
                pts.entry(rec.summary.id)
                    .or_insert_with(|| (ts.clone(), now));
            }
        }
    }

    fn decrement_queued(&self) {
        let mut cur = self.queued_count.load(Ordering::Relaxed);
        while cur > 0 {
            match self.queued_count.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(next) => cur = next,
            }
        }
    }

    fn active_count_in_queue(&self, queue_id: &str) -> usize {
        self.running
            .lock()
            .map(|g| {
                g.values()
                    .filter(|t| t.queue_id.lock().is_ok_and(|q| q.as_str() == queue_id))
                    .count()
            })
            .unwrap_or(0)
    }

    async fn cancel_and_await_running_task(&self, id: Uuid) -> bool {
        let wait_target = {
            let Ok(mut guard) = self.running.lock() else {
                return false;
            };
            let Some(task) = guard.get_mut(&id) else {
                return false;
            };
            (
                task.cancel.clone(),
                task.handle.take(),
                task.done_rx.clone(),
            )
        };
        let (cancel, handle, mut done_rx) = wait_target;
        cancel.cancel();
        if let Some(h) = handle {
            let _ = h.await;
        } else {
            let _ = done_rx.wait_for(|&done| done).await;
        }
        true
    }

    async fn pause_tasks_in_queue(&self, queue_id: &str) {
        let tasks: Vec<(
            CancellationToken,
            Option<JoinHandle<()>>,
            tokio::sync::watch::Receiver<bool>,
        )> = {
            let Ok(mut guard) = self.running.lock() else {
                return;
            };
            guard
                .values_mut()
                .filter(|t| t.queue_id.lock().is_ok_and(|q| q.as_str() == queue_id))
                .map(|t| (t.cancel.clone(), t.handle.take(), t.done_rx.clone()))
                .collect()
        };
        for (cancel, _, _) in &tasks {
            cancel.cancel();
        }
        for (_, handle, mut done_rx) in tasks {
            if let Some(h) = handle {
                let _ = h.await;
            } else {
                let _ = done_rx.wait_for(|&done| done).await;
            }
        }
        if let Some(rt) = self.torrent_runtime.lock().await.as_ref().cloned() {
            rt.pause_seeders_in_queue(queue_id, &self.db, &self.active_telemetry, &self.events_tx)
                .await;
        }
        self.maybe_teardown_idle_torrent_runtime().await;
    }

    fn queue_limiter(&self, queue_id: &str, default_bps: Option<u64>) -> Arc<TokenBucket> {
        if let Ok(mut guard) = self.queue_limiters.lock() {
            if let Some(bucket) = guard.get(queue_id) {
                return bucket.clone();
            }
            let bucket = Arc::new(TokenBucket::new(default_bps));
            guard.insert(queue_id.to_string(), bucket.clone());
            bucket
        } else {
            Arc::new(TokenBucket::new(default_bps))
        }
    }

    fn set_queue_speed_limit(&self, queue_id: &str, bps: Option<u64>) {
        if let Ok(mut guard) = self.queue_limiters.lock() {
            if let Some(bucket) = guard.get(queue_id) {
                bucket.set_limit(bps);
            } else {
                guard.insert(queue_id.to_string(), Arc::new(TokenBucket::new(bps)));
            }
        }
    }

    async fn promote_queue_by_id(
        self: &Arc<Self>,
        queue_id: &str,
    ) -> Result<Vec<Uuid>, CoreError> {
        let mut post_action_to_spawn: Option<QueueConfig> = None;
        let started = {
            let _promote_guard = self.promote_lock.lock().await;
            let Some(mut queue) = self.db.get_queue_async(queue_id).await? else {
                return Ok(Vec::new());
            };
            if !queue.running {
                return Ok(Vec::new());
            }
            let started = self.promote_queue_slots_locked(&queue).await?;
            let active = self.active_count_in_queue(&queue.id);
            let queued = self
                .db
                .count_queued_in_queue_async(&queue.id)
                .await
                .unwrap_or(0);
            if active == 0 && queued == 0 {
                let stats = self
                    .queue_run_stats
                    .lock()
                    .ok()
                    .and_then(|mut s| s.remove(&queue.id))
                    .unwrap_or_default();
                queue.running = false;
                let _ = self.db.upsert_queue_async(queue.clone()).await;
                let _ = self
                    .events_tx
                    .send(ServerEvent::QueueUpdated { queue: queue.clone() });
                let should_trigger_power = queue.post_action != PostQueueAction::None
                    && stats.started > 0
                    && stats.paused == 0
                    && (stats.completed > 0
                        || (self.cfg.trigger_post_action_on_all_failed && stats.failed > 0));
                if should_trigger_power {
                    post_action_to_spawn = Some(queue);
                }
            }
            started
        };
        if let Some(q) = post_action_to_spawn {
            spawn_post_queue_action(self.clone(), q);
        }
        Ok(started)
    }

    async fn promote_queue_slots_locked(
        self: &Arc<Self>,
        queue: &QueueConfig,
    ) -> Result<Vec<Uuid>, CoreError> {
        let active = self.active_count_in_queue(&queue.id);
        let max_slots = queue.max_concurrent.max(1) as usize;
        if active >= max_slots {
            return Ok(Vec::new());
        }
        let open_slots = max_slots - active;
        let queued = self
            .db
            .load_queued_in_queue_limited_async(&queue.id, open_slots)
            .await?;
        let mut started = Vec::new();

        for mut rec in queued {
            let id = rec.summary.id;
            let life_lock = self.lifecycle_lock(id);
            let _life_guard = life_lock.lock().await;
            if self
                .running
                .lock()
                .map(|g| g.contains_key(&id))
                .unwrap_or(false)
            {
                continue;
            }
            let Some(fresh_rec) = self.db.load_download_async(id).await? else {
                continue;
            };
            if fresh_rec.summary.state != DownloadState::Queued {
                continue;
            }
            rec = fresh_rec;
            self.attach_ephemeral_secrets(&mut rec);
            self.decrement_queued();
            let part_exists = if rec.part_path.is_empty() {
                false
            } else {
                tokio::fs::try_exists(crate::storage::file::to_windows_extended_path(Path::new(
                    &rec.part_path,
                )))
                .await
                .unwrap_or(false)
            };
            let media_scratch_exists = matches!(
                rec.summary.source_kind,
                SourceKind::YtDlp | SourceKind::Hls | SourceKind::Dash
            ) && !rec.summary.save_dir.is_empty()
                && tokio::fs::try_exists(crate::storage::file::to_windows_extended_path(
                    &PathBuf::from(&rec.summary.save_dir).join(format!(".zing_{}", rec.summary.id)),
                ))
                .await
                .unwrap_or(false);
            let is_resume = compute_is_resume(
                rec.summary.source_kind,
                rec.summary.downloaded_bytes,
                media_scratch_exists,
                part_exists,
            );
            self.spawn_supervisor_async(rec, is_resume, Some(queue))
                .await?;
            started.push(id);
        }

        if !started.is_empty()
            && let Ok(mut stats) = self.queue_run_stats.lock()
        {
            let entry = stats.entry(queue.id.clone()).or_default();
            entry.started = entry.started.saturating_add(started.len() as u32);
        }

        Ok(started)
    }

    fn spawn_supervisor(
        self: &Arc<Self>,
        rec: PersistedDownload,
        is_resume: bool,
        queue_override: Option<&QueueConfig>,
    ) -> Result<(), CoreError> {
        let id = rec.summary.id;
        if self
            .running
            .lock()
            .map(|g| g.contains_key(&id))
            .unwrap_or(false)
        {
            return Ok(());
        }

        // Transition out of `queued` synchronously in SQLite before spawning so the
        // background scheduler can never double-promote the same download row.
        if rec.summary.state == DownloadState::Queued {
            self.db
                .update_download_state(id, DownloadState::Probing, None, None)?;
        }
        let loaded_queue = if queue_override.is_none() {
            self.db.get_queue(&rec.summary.queue_id).ok().flatten()
        } else {
            None
        };
        let eff_queue = queue_override.or(loaded_queue.as_ref());
        self.spawn_supervisor_inner(rec, is_resume, eff_queue)
    }

    async fn spawn_supervisor_async(
        self: &Arc<Self>,
        rec: PersistedDownload,
        is_resume: bool,
        queue_override: Option<&QueueConfig>,
    ) -> Result<(), CoreError> {
        let id = rec.summary.id;
        if self
            .running
            .lock()
            .map(|g| g.contains_key(&id))
            .unwrap_or(false)
        {
            return Ok(());
        }

        if rec.summary.state == DownloadState::Queued {
            let updated = self
                .db
                .update_download_state_if_exists_async(id, DownloadState::Probing, None, None)
                .await?;
            if !updated {
                return Err(CoreError::NotFound(id));
            }
        }
        let loaded_queue = if queue_override.is_none() {
            self.db
                .get_queue_async(&rec.summary.queue_id)
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        let eff_queue = queue_override.or(loaded_queue.as_ref());
        self.spawn_supervisor_inner(rec, is_resume, eff_queue)
    }

    fn spawn_supervisor_inner(
        self: &Arc<Self>,
        mut rec: PersistedDownload,
        is_resume: bool,
        eff_queue: Option<&QueueConfig>,
    ) -> Result<(), CoreError> {
        self.attach_ephemeral_secrets(&mut rec);
        let id = rec.summary.id;
        let queue_id = rec.summary.queue_id.clone();
        let cancel = self.shutdown.child_token();

        let queue_limiter = self.queue_limiter(&queue_id, eff_queue.and_then(|q| q.speed_limit_bps));
        let item_limiter = Arc::new(TokenBucket::new(rec.summary.speed_limit_bps));
        let limiter = HierarchicalLimiter::new(
            self.global_limiter.clone(),
            queue_limiter,
            item_limiter.clone(),
        );
        let max_connections = Arc::new(AtomicU32::new(rec.summary.max_connections.clamp(1, 32)));
        let max_connections_notify = Arc::new(Notify::new());

        let telemetry = Arc::new(ActiveTelemetry::new(
            id,
            rec.summary.total_bytes,
            rec.summary.downloaded_bytes,
            rec.summary.state,
        ));

        let client = self.client.clone();
        let bulk_client = self.bulk_client.clone();
        let default_proxy = self.default_proxy();
        let db = self.db.clone();
        let vault = self.db.vault()?;
        let events_tx = self.events_tx.clone();
        let inner_weak = Arc::downgrade(self);
        let sup_cancel = cancel.clone();
        let antivirus = self
            .antivirus
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let active_ytdlp_queue = {
            let mut map = self
                .active_ytdlp_queues
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            map.entry(queue_id.clone())
                .or_insert_with(|| Arc::new(AtomicU32::new(0)))
                .clone()
        };
        let source_kind = rec.summary.source_kind;
        let pending_torrent_selection = if source_kind == SourceKind::Torrent {
            self.pending_torrent_selections
                .lock()
                .ok()
                .and_then(|mut g| g.remove(&id).map(|(sel, _)| sel))
        } else {
            None
        };
        let (default_seeding_policy, sequential_default) = self
            .runtime_settings
            .lock()
            .map(|r| (r.torrent.default_seeding_policy, r.torrent.sequential_default))
            .unwrap_or_default();

        let mut sup_cfg = SupervisorConfig {
            max_retries: eff_queue
                .map(|q| q.max_retries)
                .unwrap_or(self.cfg.max_retries),
            retry_base_delay_ms: self.cfg.retry_base_delay_ms,
            checkpoint_interval_ms: self.cfg.checkpoint_interval_ms,
            auto_route_categories: self.auto_route_categories(),
            antivirus: antivirus.clone(),
            ffmpeg_path: self.ffmpeg_path(),
            ytdlp_path: self.ytdlp_path(),
            quickjs_path: self.quickjs_path(),
            managed_tools_dir: Some(self.tools_manager.managed_dir().to_path_buf()),
            resource_dir: self.tools_manager.resource_dir().map(Path::to_path_buf),
            active_ytdlp_global: self.active_ytdlp_global.clone(),
            active_ytdlp_queue,
            pending_sync_commits: self.pending_sync_commits.clone(),
            bulk_client: Some(bulk_client),
            extra_ca_der: self.cfg.extra_ca_der.clone(),
            torrent_ctx: None,
            torrent_init_err: None,
        };

        // Hold `self.running` across `tokio::spawn` and `guard.insert(id, ...)` so a fast-failing
        // task can NEVER execute `guard.remove(&id)` before `id` has been inserted.
        let mut guard = self
            .running
            .lock()
            .map_err(|_| CoreError::Internal("running map poisoned".to_string()))?;
        if guard.contains_key(&id) {
            return Ok(());
        }

        if let Ok(mut telem_guard) = self.active_telemetry.lock() {
            telem_guard.insert(id, telemetry.clone());
        }
        self.telemetry_ctrl.notify_activity();

        let run_id = self.next_run_id.fetch_add(1, Ordering::Relaxed);
        let shared_queue_id = Arc::new(Mutex::new(queue_id));
        let hook_queue_id = shared_queue_id.clone();
        let (done_tx, done_rx) = tokio::sync::watch::channel(false);
        let sup_max_conns = max_connections.clone();
        let sup_max_conns_notify = max_connections_notify.clone();
        let telem_for_task = telemetry.clone();
        let handle = tokio::spawn(async move {
            let _exit_guard = RunningTaskExitGuard {
                inner_weak: inner_weak.clone(),
                id,
                run_id,
                done_tx,
            };
            if source_kind == SourceKind::Torrent
                && let Some(inner) = inner_weak.upgrade()
            {
                match inner.ensure_torrent_runtime().await {
                    Ok(rt) => {
                        sup_cfg.torrent_ctx = Some(crate::torrent::supervisor::TorrentSupervisorContext {
                            runtime: rt,
                            preview_cache: inner.torrent_preview_cache.clone(),
                            active_telemetry: inner.active_telemetry.clone(),
                            shared_client: client.clone(),
                            default_proxy: default_proxy.clone(),
                            vault: vault.clone(),
                            extra_ca_der: sup_cfg.extra_ca_der.clone(),
                            antivirus,
                            default_seeding_policy,
                            sequential_default,
                            auto_route_categories: sup_cfg.auto_route_categories,
                            checkpoint_interval_ms: sup_cfg.checkpoint_interval_ms,
                            pending_selection: pending_torrent_selection,
                        });
                    }
                    Err(err) => {
                        sup_cfg.torrent_init_err = Some(err);
                    }
                }
            }

            let final_summary = run_download_supervisor(
                rec,
                is_resume,
                client,
                default_proxy,
                db,
                vault,
                limiter,
                sup_max_conns,
                sup_max_conns_notify,
                telemetry,
                events_tx,
                sup_cancel,
                sup_cfg,
            )
            .await;

            if let Some(inner) = inner_weak.upgrade() {
                let current_queue_id = hook_queue_id
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                if let Ok(mut stats) = inner.queue_run_stats.lock()
                    && let Some(entry) = stats.get_mut(&current_queue_id)
                {
                    match final_summary.state {
                        DownloadState::Completed => {
                            entry.completed = entry.completed.saturating_add(1);
                        }
                        DownloadState::Error => {
                            entry.failed = entry.failed.saturating_add(1);
                        }
                        DownloadState::Paused => {
                            entry.paused = entry.paused.saturating_add(1);
                        }
                        _ => {}
                    }
                }
                let is_seeding = if source_kind == SourceKind::Torrent {
                    inner
                        .torrent_runtime
                        .lock()
                        .await
                        .as_ref()
                        .is_some_and(|rt| rt.is_seeding(id))
                } else {
                    false
                };
                let should_evict_ephemeral = (final_summary.state == DownloadState::Completed
                    && !is_seeding)
                    || (final_summary.state == DownloadState::Error
                        && final_summary.error.as_ref().is_some_and(|e| {
                            matches!(
                                e.code,
                                zing_ipc::ErrorCode::InvalidParams
                                    | zing_ipc::ErrorCode::UnsupportedScheme
                                    | zing_ipc::ErrorCode::ChecksumMismatch
                                    | zing_ipc::ErrorCode::RemoteFileChanged
                                    | zing_ipc::ErrorCode::AntivirusDetected
                                    | zing_ipc::ErrorCode::DrmProtected
                            )
                        }));
                if should_evict_ephemeral
                    && let Ok(mut guard) = inner.ephemeral_secrets.lock()
                {
                    guard.remove(&id);
                    if guard.is_empty() && guard.capacity() > 16 {
                        guard.shrink_to_fit();
                    }
                }
                if let Ok(mut guard) = inner.running.lock()
                    && guard.get(&id).is_some_and(|t| t.run_id == run_id)
                {
                    guard.remove(&id);
                }
                let became_idle = if is_seeding {
                    false
                } else if let Ok(mut guard) = inner.active_telemetry.lock() {
                    if guard.get(&id).is_some_and(|stored| Arc::ptr_eq(stored, &telem_for_task)) {
                        guard.remove(&id);
                    }
                    guard.is_empty()
                } else {
                    false
                };
                inner.telemetry_ctrl.notify_activity();
                if !inner.shutdown.is_cancelled() {
                    let _ = inner.promote_queue_by_id(&current_queue_id).await;
                }
                inner.scheduler_wake.notify_one();
                if became_idle {
                    schedule_debounced_idle_trim(inner.clone(), Duration::from_secs(7));
                }
            }
        });

        guard.insert(
            id,
            RunningTask {
                run_id,
                queue_id: shared_queue_id,
                source_kind,
                cancel,
                handle: Some(handle),
                done_rx,
                item_limiter,
                max_connections,
                max_connections_notify,
            },
        );
        Ok(())
    }

    async fn shutdown_graceful(&self) {
        self.shutdown.cancel();
        if let Ok(mut grabbers) = self.running_grabbers.lock() {
            for (_, (_, tok)) in grabbers.drain() {
                tok.cancel();
            }
        }
        if let Ok(mut cancels) = self.post_action_cancels.lock() {
            for (_, (_, tok)) in cancels.drain() {
                tok.cancel();
            }
        }
        let tasks: Vec<RunningTask> = {
            let Ok(mut guard) = self.running.lock() else {
                return;
            };
            guard.drain().map(|(_, v)| v).collect()
        };
        for t in &tasks {
            t.cancel.cancel();
        }
        for mut t in tasks {
            if let Some(h) = t.handle.take() {
                let _ = h.await;
            } else {
                let _ = t.done_rx.wait_for(|&done| done).await;
            }
        }
        let rt_to_stop = {
            let mut rt_guard = self.torrent_runtime.lock().await;
            self.torrent_runtime_active.store(false, Ordering::Release);
            rt_guard.take()
        };
        if let Some(rt) = rt_to_stop {
            rt.shutdown(&self.db, &self.active_telemetry, &self.events_tx)
                .await;
        }
        if let Ok(mut guard) = self.ephemeral_secrets.lock() {
            guard.clear();
        }
        if let Ok(mut guard) = self.pending_torrent_selections.lock() {
            guard.clear();
        }
        for (eph_id, part_path, save_dir) in self.db.incomplete_ephemeral_cleanup_targets() {
            if !part_path.is_empty() {
                let _ = tokio::fs::remove_file(
                    crate::storage::file::to_windows_extended_path(Path::new(&part_path)),
                )
                .await;
            }
            if !save_dir.is_empty() {
                let scratch = PathBuf::from(&save_dir).join(format!(".zing_{eph_id}"));
                let _ = tokio::fs::remove_dir_all(
                    crate::storage::file::to_windows_extended_path(&scratch),
                )
                .await;
            }
        }
        self.db.clear_ephemeral();
        crate::net::proxy::clear_http_client_cache();
        crate::grabber::clear_grabber_client_cache();
        crate::media::ytdlp::clear_ytdlp_info_cache();
    }

    fn prune_pending_torrent_selections(&self) {
        if let Ok(mut guard) = self.pending_torrent_selections.lock() {
            prune_pending_selections_locked(&mut guard);
        }
    }

    async fn trim_idle_memory_async(&self) {
        self.maybe_teardown_idle_torrent_runtime().await;
        self.prune_pending_torrent_selections();
        self.db.trim_idle_memory_async().await;
        crate::media::ytdlp::clear_ytdlp_info_cache();
        crate::net::proxy::clear_http_client_cache();
        crate::grabber::clear_grabber_client_cache();
        if let Some(ref hook) = self.cfg.on_idle_trim {
            hook();
        }
    }
}

fn apply_active_telemetry(summary: &mut DownloadSummary, t: &ActiveTelemetry) {
    summary.downloaded_bytes = t.downloaded_bytes.load(Ordering::Relaxed);
    summary.active_connections = t.active_connections.load(Ordering::Relaxed);
    summary.speed_bps = t.speed_bps.load(Ordering::Relaxed);
    summary.eta_seconds = t.eta_seconds();
    summary.state = t.state();
    if t.is_torrent.load(Ordering::Relaxed)
        && let Some(ref mut tm) = summary.torrent
    {
        tm.seeding = t.seeding.load(Ordering::Relaxed);
        tm.upload_bps = t.upload_bps.load(Ordering::Relaxed);
        tm.uploaded_bytes = t.uploaded_bytes.load(Ordering::Relaxed);
        tm.peers = t.peers.load(Ordering::Relaxed);
        tm.seeds = t.seeds.load(Ordering::Relaxed);
        if summary.downloaded_bytes > 0 {
            tm.ratio_percent = ((u128::from(tm.uploaded_bytes) * 100)
                / u128::from(summary.downloaded_bytes))
            .min(u128::from(u32::MAX)) as u32;
        }
    }
}

async fn run_scheduler_loop(inner: Arc<EngineInner>) {
    let tick_dur = Duration::from_millis(inner.cfg.scheduler_tick_ms.max(25));
    let mut cached_next_sync_ms: Option<i64> = None;
    let mut sync_check_needed = true;

    loop {
        if inner.shutdown.is_cancelled() {
            break;
        }

        let mut any_running_queue = false;
        let mut earliest_schedule_wake_ms: Option<i64> = None;
        let mut has_recurring_schedule = false;

        // 0. Materialize any due future-scheduled downloads before evaluating queue window promotions.
        let now_sched = Local::now();
        let now_sched_ms = now_sched.timestamp_millis();
        if let Ok(due_items) = inner.db.list_due_scheduled_downloads_async(now_sched_ms).await {
            let mut disabled_queues_to_start: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            for item in due_items {
                let queue_opt = inner
                    .db
                    .get_queue_async(&item.queue_id)
                    .await
                    .ok()
                    .flatten();
                let Some(queue) = queue_opt else {
                    let _ = inner
                        .db
                        .mark_scheduled_download_failed_async(
                            item.id,
                            format!("queue '{}' not found", item.queue_id),
                            now_sched_ms,
                        )
                        .await;
                    let _ = inner.events_tx.send(ServerEvent::ScheduledDownloadsUpdated {
                        queue_id: item.queue_id,
                    });
                    continue;
                };

                let decision = evaluate_schedule_window(&queue.schedule, now_sched);
                if matches!(decision, ScheduleDecision::Active)
                    && let Ok(mut sup) = inner.suppressed_schedule_windows.lock()
                {
                    sup.remove(&item.queue_id);
                }

                let mut add_params = AddDownloadParams::new(item.url.clone());
                add_params.queue_id = item.queue_id.clone();
                add_params.speed_limit_bps = item.speed_limit_bps;
                add_params.start_mode = StartMode::Queue;

                match inner.add_download_async(add_params).await {
                    Ok(summary) => {
                        let _ = inner
                            .db
                            .mark_scheduled_download_triggered_async(
                                item.id,
                                summary.id.to_string(),
                                now_sched_ms,
                            )
                            .await;
                        if matches!(decision, ScheduleDecision::Disabled) {
                            disabled_queues_to_start.insert(item.queue_id.clone());
                        }
                    }
                    Err(err) => {
                        let _ = inner
                            .db
                            .mark_scheduled_download_failed_async(
                                item.id,
                                err.to_string(),
                                now_sched_ms,
                            )
                            .await;
                    }
                }
                let _ = inner.events_tx.send(ServerEvent::ScheduledDownloadsUpdated {
                    queue_id: item.queue_id,
                });
            }
            for qid in disabled_queues_to_start {
                let _ = inner.start_queue_with_state(&qid).await;
            }
        }

        if let Ok(queues) = inner.db.list_queues_async().await {
            let now = Local::now();
            let now_ms = now.timestamp_millis();
            for q_snapshot in queues {
                if !q_snapshot.running && !q_snapshot.schedule.enabled {
                    if let Ok(mut sup) = inner.suppressed_schedule_windows.lock() {
                        sup.remove(&q_snapshot.id);
                    }
                    continue;
                }

                let mut should_pause_queue = false;
                let mut post_action_to_spawn: Option<QueueConfig> = None;

                {
                    let _promote_guard = inner.promote_lock.lock().await;
                    let Ok(Some(mut q)) = inner.db.get_queue_async(&q_snapshot.id).await else {
                        continue;
                    };

                    // 1. Evaluate schedule window transitions in local wall-clock time
                    match evaluate_schedule_window(&q.schedule, now) {
                        ScheduleDecision::Active => {
                            let suppressed = inner
                                .suppressed_schedule_windows
                                .lock()
                                .ok()
                                .and_then(|s| s.get(&q.id).cloned())
                                .is_some_and(|k| {
                                    let win_key = active_window_key(&q.schedule, now);
                                    Some(k) == win_key
                                });

                            if !suppressed {
                                if let Ok(mut sup) = inner.suppressed_schedule_windows.lock() {
                                    sup.remove(&q.id);
                                }
                                let mut changed = false;
                                // Disarm one-shot `start_at_ms` once triggered so later additions
                                // do not auto-start indefinitely.
                                if disarm_one_shot(&mut q.schedule) {
                                    changed = true;
                                }
                                if !q.running {
                                    let has_queued = inner
                                        .db
                                        .count_queued_in_queue_async(&q.id)
                                        .await
                                        .map(|c| c > 0)
                                        .unwrap_or(false);
                                    if has_queued {
                                        q.running = true;
                                        changed = true;
                                    }
                                }
                                if changed {
                                    let _ = inner.db.upsert_queue_async(q.clone()).await;
                                    let _ = inner
                                        .events_tx
                                        .send(ServerEvent::QueueUpdated { queue: q.clone() });
                                }
                            }
                        }
                        ScheduleDecision::Inactive => {
                            if let Ok(mut sup) = inner.suppressed_schedule_windows.lock() {
                                sup.remove(&q.id);
                            }
                            if q.schedule.enabled && q.running {
                                if let Ok(mut stats) = inner.queue_run_stats.lock() {
                                    stats.remove(&q.id);
                                }
                                q.running = false;
                                let _ = inner.db.upsert_queue_async(q.clone()).await;
                                let _ = inner
                                    .events_tx
                                    .send(ServerEvent::QueueUpdated { queue: q.clone() });
                                should_pause_queue = true;
                            }
                        }
                        ScheduleDecision::Disabled => {
                            if let Ok(mut sup) = inner.suppressed_schedule_windows.lock() {
                                sup.remove(&q.id);
                            }
                        }
                    }

                    // 2. Enforce per-queue max_concurrent slots for running queues
                    if !should_pause_queue && q.running {
                        let _ = inner.promote_queue_slots_locked(&q).await;

                        let active = inner.active_count_in_queue(&q.id);
                        let queued = inner
                            .db
                            .count_queued_in_queue_async(&q.id)
                            .await
                            .unwrap_or(0);

                        // 3. Queue drained -> mark stopped & schedule post-queue action with cancellable grace timer
                        if active == 0 && queued == 0 {
                            let stats = inner
                                .queue_run_stats
                                .lock()
                                .ok()
                                .and_then(|mut s| s.remove(&q.id))
                                .unwrap_or_default();

                            q.running = false;
                            let _ = inner.db.upsert_queue_async(q.clone()).await;
                            let _ = inner
                                .events_tx
                                .send(ServerEvent::QueueUpdated { queue: q.clone() });

                            let should_trigger_power = q.post_action != PostQueueAction::None
                                && stats.started > 0
                                && stats.paused == 0
                                && (stats.completed > 0
                                    || (inner.cfg.trigger_post_action_on_all_failed
                                        && stats.failed > 0));
                            if should_trigger_power {
                                post_action_to_spawn = Some(q.clone());
                            }
                        }
                    }

                    if !should_pause_queue && q.running {
                        any_running_queue = true;
                    }
                    if q.schedule.enabled {
                        if let Some(start_at_ms) = q.schedule.start_at_ms
                            && start_at_ms > now_ms
                        {
                            earliest_schedule_wake_ms = Some(match earliest_schedule_wake_ms {
                                Some(cur) => cur.min(start_at_ms),
                                None => start_at_ms,
                            });
                        }
                        if q.schedule.daily_start_hhmm.is_some()
                            || q.schedule.daily_stop_hhmm.is_some()
                            || !q.schedule.recurring_days.is_empty()
                        {
                            has_recurring_schedule = true;
                        }
                    }
                }

                if should_pause_queue {
                    inner.pause_tasks_in_queue(&q_snapshot.id).await;
                    continue;
                }
                if let Some(q) = post_action_to_spawn {
                    spawn_post_queue_action(inner.clone(), q);
                }
            }
        }

        // 4. Evaluate due periodic sync items & scheduled Grabber Projects only on startup,
        // mutation wakeups, or when the cached earliest `next_sync_ms` deadline is reached.
        let now_ms = Utc::now().timestamp_millis();
        if sync_check_needed || cached_next_sync_ms.is_some_and(|t| now_ms >= t) {
            if let Ok((_, next_sync)) =
                evaluate_due_periodic_sync(inner.clone(), now_ms, false).await
            {
                cached_next_sync_ms = next_sync;
            }
            sync_check_needed = false;
        }

        if let Ok(Some(next_sched_dl_ms)) = inner.db.next_pending_scheduled_download_ms_async().await
        {
            earliest_schedule_wake_ms = Some(match earliest_schedule_wake_ms {
                Some(cur) => cur.min(next_sched_dl_ms),
                None => next_sched_dl_ms,
            });
        }

        // Compute dynamic next wake duration (0 Hz idle sleep when nothing is running or scheduled).
        let mut sleep_dur: Option<Duration> = if any_running_queue {
            Some(tick_dur)
        } else {
            None
        };

        if let Some(sched_ms) = earliest_schedule_wake_ms {
            let delta_ms = (sched_ms - now_ms).max(0).saturating_add(5) as u64;
            let cand = Duration::from_millis(delta_ms)
                .max(Duration::from_millis(25))
                .min(Duration::from_secs(30));
            sleep_dur = Some(sleep_dur.map_or(cand, |cur| cur.min(cand)));
        }

        if sleep_dur.is_none() || !any_running_queue {
            if has_recurring_schedule {
                // Recurring wall-clock windows have 1-minute resolution; wake at least every 15s
                // (or sooner if `scheduler_tick_ms` is configured larger/smaller).
                let until_next_min_ms = (60_000 - (now_ms.rem_euclid(60_000))).clamp(250, 15_000);
                let cand = Duration::from_millis(until_next_min_ms as u64).max(tick_dur);
                sleep_dur = Some(sleep_dur.map_or(cand, |cur| cur.min(cand)));
            }
            if let Some(sync_ms) = cached_next_sync_ms {
                let delta_ms = (sync_ms - now_ms).max(0) as u64;
                let cand = Duration::from_millis(delta_ms)
                    .max(tick_dur)
                    .min(Duration::from_secs(60));
                sleep_dur = Some(sleep_dur.map_or(cand, |cur| cur.min(cand)));
            }
        }

        if let Some(dur) = sleep_dur {
            tokio::select! {
                _ = inner.shutdown.cancelled() => break,
                _ = inner.scheduler_wake.notified() => {
                    sync_check_needed = true;
                }
                _ = tokio::time::sleep(dur) => {}
            }
        } else {
            tokio::select! {
                _ = inner.shutdown.cancelled() => break,
                _ = inner.scheduler_wake.notified() => {
                    sync_check_needed = true;
                }
            }
        }
    }
}

fn try_register_grabber_run(
    inner: &Arc<EngineInner>,
    project_id: &str,
) -> Option<(Uuid, CancellationToken)> {
    let mut guard = inner.running_grabbers.lock().ok()?;
    if guard.contains_key(project_id) {
        return None;
    }
    let run_id = Uuid::now_v7();
    let tok = inner.shutdown.child_token();
    guard.insert(project_id.to_string(), (run_id, tok.clone()));
    Some((run_id, tok))
}

fn release_grabber_run(inner: &Arc<EngineInner>, project_id: &str, run_id: Uuid) {
    if let Ok(mut guard) = inner.running_grabbers.lock()
        && guard.get(project_id).is_some_and(|(id, _)| *id == run_id)
    {
        guard.remove(project_id);
    }
}

struct GrabberRunGuard {
    inner: Arc<EngineInner>,
    project_id: String,
    run_id: Uuid,
}

impl Drop for GrabberRunGuard {
    fn drop(&mut self) {
        release_grabber_run(&self.inner, &self.project_id, self.run_id);
    }
}

async fn execute_grabber_project_with_run(
    inner: Arc<EngineInner>,
    project_id: &str,
    pre_registered: Option<(Uuid, CancellationToken)>,
    keep_report_assets: bool,
) -> Result<GrabberRunReport, CoreError> {
    let (run_id, cancel) = match pre_registered {
        Some(pair) => pair,
        None => {
            let run_id = Uuid::now_v7();
            let cancel = inner.shutdown.child_token();
            if let Ok(mut guard) = inner.running_grabbers.lock()
                && let Some((_, prev)) = guard.insert(project_id.to_string(), (run_id, cancel.clone()))
            {
                prev.cancel();
            }
            (run_id, cancel)
        }
    };
    let _run_guard = GrabberRunGuard {
        inner: inner.clone(),
        project_id: project_id.to_string(),
        run_id,
    };

    let mut project = inner
        .db
        .get_grabber_project_async(project_id.to_string())
        .await?
        .ok_or_else(|| CoreError::ResourceNotFound(format!("grabber project '{project_id}'")))?;

    let prior_list = inner
        .db
        .list_grabber_assets_async(project_id.to_string())
        .await
        .unwrap_or_default();
    let prior_map: HashMap<String, GrabberAsset> = prior_list
        .into_iter()
        .map(|a| (a.url.clone(), a))
        .collect();

    // Use a non-redirecting HTTP client with DNS-level SSRF protection for public crawls so
    // every discovered link, robots.txt fetch, and redirect hop is validated before connect.
    let client = crate::grabber::build_grabber_http_client(
        &project.start_url,
        inner.default_proxy().as_ref(),
    )?;

    let events_tx = inner.events_tx.clone();
    let mut progress_proj = project.clone();
    let crawl_res = crate::grabber::run_grabber_crawl(
        &project,
        &client,
        &prior_map,
        cancel.clone(),
        |state, pages, matched, dl, skipped| {
            progress_proj.state = state;
            progress_proj.pages_crawled = pages;
            progress_proj.assets_matched = matched;
            progress_proj.assets_downloaded = dl;
            progress_proj.assets_skipped_unchanged = skipped;
            let _ = events_tx.send(ServerEvent::GrabberUpdated {
                project: progress_proj.clone(),
            });
        },
    )
    .await;

    let now_ms = Utc::now().timestamp_millis();
    match crawl_res {
        Ok(mut report) => {
            project.state = report.state;
            project.pages_crawled = report.pages_crawled;
            project.assets_matched = report.assets_matched;
            project.assets_downloaded = report.assets_downloaded;
            project.assets_skipped_unchanged = report.assets_skipped_unchanged;
            project.last_error = report.error.clone();
            project.last_run_at_ms = Some(now_ms);
            if project.sync.enabled {
                project.sync.last_sync_ms = Some(now_ms);
                project.sync.next_sync_ms =
                    crate::grabber::compute_next_sync_ms(&project.sync, now_ms);
            }
            let _ = inner
                .db
                .upsert_grabber_project_async(project.clone())
                .await;
            if !report.assets.is_empty() {
                let assets_for_db = if keep_report_assets {
                    report.assets.clone()
                } else {
                    std::mem::take(&mut report.assets)
                };
                let _ = inner
                    .db
                    .upsert_grabber_assets_async(project.id.clone(), assets_for_db)
                    .await;
                if keep_report_assets {
                    for asset in &mut report.assets {
                        asset.discovered_links.clear();
                        asset.discovered_links.shrink_to_fit();
                    }
                }
                let trim_db = inner.db.clone();
                tokio::spawn(async move {
                    trim_db.trim_idle_memory_async().await;
                });
            }
            let _ = inner
                .events_tx
                .send(ServerEvent::GrabberUpdated { project });
            Ok(report)
        }
        Err(err) => {
            project.state = GrabberRunState::Error;
            project.last_error = Some(err.to_string());
            project.last_run_at_ms = Some(now_ms);
            if project.sync.enabled {
                project.sync.last_sync_ms = Some(now_ms);
                project.sync.next_sync_ms =
                    crate::grabber::compute_next_sync_ms(&project.sync, now_ms);
            }
            let _ = inner
                .db
                .upsert_grabber_project_async(project.clone())
                .await;
            let _ = inner
                .events_tx
                .send(ServerEvent::GrabberUpdated { project });
            Err(err)
        }
    }
}

async fn execute_sync_item(
    inner: Arc<EngineInner>,
    id: &str,
) -> Result<SyncCheckOutcome, CoreError> {
    struct SyncGuard {
        inner: Arc<EngineInner>,
        id: String,
    }
    impl Drop for SyncGuard {
        fn drop(&mut self) {
            if let Ok(mut g) = self.inner.running_syncs.lock() {
                g.remove(&self.id);
            }
        }
    }

    let acquired = {
        let mut guard = inner
            .running_syncs
            .lock()
            .map_err(|_| CoreError::Internal("running_syncs mutex poisoned".to_string()))?;
        guard.insert(id.to_string())
    };
    if !acquired {
        let existing = inner.db.get_sync_item_async(id.to_string()).await?;
        let url = existing.as_ref().map(|i| i.url.clone()).unwrap_or_default();
        return Ok(SyncCheckOutcome {
            id: id.to_string(),
            url,
            updated: false,
            status: "in_progress".to_string(),
            download_id: existing.and_then(|i| i.last_download_id),
            etag: None,
            last_modified: None,
            message: Some("Sync check already in progress".to_string()),
        });
    }
    let _sync_guard = SyncGuard {
        inner: inner.clone(),
        id: id.to_string(),
    };

    let mut item = inner
        .db
        .get_sync_item_async(id.to_string())
        .await?
        .ok_or_else(|| CoreError::ResourceNotFound(format!("sync item '{id}'")))?;

    // Skip if the previous sync download for this tracked URL is still actively running
    if let Some(prev_dl_id) = item.last_download_id
        && inner
            .running
            .lock()
            .ok()
            .is_some_and(|r| r.contains_key(&prev_dl_id))
    {
        return Ok(SyncCheckOutcome {
            id: item.id,
            url: item.url,
            updated: false,
            status: "in_progress".to_string(),
            download_id: Some(prev_dl_id),
            etag: item.last_etag,
            last_modified: item.last_modified,
            message: Some("Previous sync download still active".to_string()),
        });
    }

    let prev_record = if let Some(prev_id) = item.last_download_id {
        inner.db.load_download_async(prev_id).await.ok().flatten()
    } else {
        None
    };
    let (prev_headers, prev_cookies, prev_proxy) = match prev_record.as_ref() {
        Some(prev) => (prev.headers.clone(), prev.cookies.clone(), prev.proxy.clone()),
        None => (HashMap::new(), Vec::new(), None),
    };
    let eff_proxy = prev_proxy.clone().or_else(|| inner.default_proxy());

    let client = inner.http_client_for_proxy(eff_proxy.as_ref())?;
    let vault = inner.db.vault()?;

    // Determine whether the previously downloaded file still exists locally
    let local_exists = if let Some(ref fname) = item.filename {
        crate::storage::file::to_windows_extended_path(&Path::new(&item.save_dir).join(fname))
            .is_file()
    } else if let Some(ref prev) = prev_record {
        crate::storage::file::to_windows_extended_path(
            &Path::new(&prev.summary.save_dir).join(&prev.summary.filename),
        )
        .is_file()
    } else {
        false
    };

    let now_ms = Utc::now().timestamp_millis();
    let check_res = crate::sync::check_url_freshness_with_context(
        &client,
        &item,
        local_exists,
        eff_proxy.as_ref(),
        Some(&vault),
        &prev_headers,
        &prev_cookies,
    )
    .await;

    match check_res {
        Ok(probe) => {
            item.sync.last_sync_ms = Some(now_ms);
            if item.sync.enabled {
                item.sync.next_sync_ms = crate::grabber::compute_next_sync_ms(&item.sync, now_ms);
            }

            if !probe.updated {
                item.last_status = "unchanged".to_string();
                item.last_error = None;
                let _ = inner.db.upsert_sync_item_async(item.clone()).await;
                let _ = inner
                    .events_tx
                    .send(ServerEvent::SyncUpdated { item: item.clone() });
                return Ok(SyncCheckOutcome {
                    id: item.id,
                    url: item.url,
                    updated: false,
                    status: "unchanged".to_string(),
                    download_id: item.last_download_id,
                    etag: item.last_etag,
                    last_modified: item.last_modified,
                    message: Some(probe.reason),
                });
            }

            // Enqueue download as Paused first so `pending_sync_commits` is registered
            // deterministically BEFORE starting execution, guaranteeing validators are
            // committed only once the transfer actually completes.
            let engine_handle = DownloadEngine {
                inner: inner.clone(),
            };
            let mut params = AddDownloadParams::new(item.url.clone());
            params.filename_override = item.filename.clone();
            params.save_dir_override = Some(item.save_dir.clone());
            params.queue_id = item.queue_id.clone();
            params.headers = prev_headers;
            params.cookies = prev_cookies;
            params.proxy = prev_proxy;
            params.start_mode = StartMode::Paused;
            params.conflict_policy = ConflictPolicy::Overwrite;

            let summary = engine_handle.add_download_async(params).await?;

            if let Ok(mut guard) = inner.pending_sync_commits.lock() {
                guard.insert(
                    summary.id,
                    PendingSyncCommit {
                        sync_item_id: item.id.clone(),
                        etag: probe.etag.clone(),
                        last_modified: probe.last_modified.clone(),
                        content_length: probe.content_length,
                    },
                );
            }

            item.last_download_id = Some(summary.id);
            item.last_status = "downloading".to_string();
            item.last_error = None;
            let _ = inner.db.upsert_sync_item_async(item.clone()).await;
            let _ = inner
                .events_tx
                .send(ServerEvent::SyncUpdated { item: item.clone() });

            if let Err(err) = engine_handle.resume_async(summary.id, true).await {
                if let Ok(mut guard) = inner.pending_sync_commits.lock() {
                    guard.remove(&summary.id);
                }
                return Err(err);
            }

            Ok(SyncCheckOutcome {
                id: item.id,
                url: item.url,
                updated: true,
                status: "updated".to_string(),
                download_id: Some(summary.id),
                etag: probe.etag,
                last_modified: probe.last_modified,
                message: Some(probe.reason),
            })
        }
        Err(err) => {
            item.sync.last_sync_ms = Some(now_ms);
            if item.sync.enabled {
                item.sync.next_sync_ms = crate::grabber::compute_next_sync_ms(&item.sync, now_ms);
            }
            item.last_status = "error".to_string();
            item.last_error = Some(err.to_string());
            let _ = inner.db.upsert_sync_item_async(item.clone()).await;
            let _ = inner
                .events_tx
                .send(ServerEvent::SyncUpdated { item: item.clone() });
            Ok(SyncCheckOutcome {
                id: item.id,
                url: item.url,
                updated: false,
                status: "error".to_string(),
                download_id: item.last_download_id,
                etag: item.last_etag,
                last_modified: item.last_modified,
                message: Some(err.to_string()),
            })
        }
    }
}

async fn evaluate_due_periodic_sync(
    inner: Arc<EngineInner>,
    now_ms: i64,
    await_tasks: bool,
) -> Result<(Vec<SyncCheckOutcome>, Option<i64>), CoreError> {
    let mut outcomes = Vec::new();
    let mut earliest_next_ms: Option<i64> = None;
    let mut record_next = |candidate: Option<i64>| {
        if let Some(t) = candidate {
            earliest_next_ms = Some(match earliest_next_ms {
                Some(cur) => cur.min(t),
                None => t,
            });
        }
    };

    if let Ok(items) = inner.db.list_sync_items_async().await {
        for item in items {
            if !item.sync.enabled || item.sync.frequency == SyncFrequency::Manual {
                continue;
            }
            let due = item.sync.next_sync_ms.is_none_or(|t| now_ms >= t);
            if !due {
                record_next(item.sync.next_sync_ms);
                continue;
            }
            if await_tasks {
                if let Ok(out) = execute_sync_item(inner.clone(), &item.id).await {
                    outcomes.push(out);
                }
                record_next(crate::grabber::compute_next_sync_ms(&item.sync, now_ms));
            } else {
                let already_running = inner
                    .running_syncs
                    .lock()
                    .ok()
                    .is_some_and(|s| s.contains(&item.id));
                if already_running {
                    record_next(Some(now_ms + 5_000));
                    continue;
                }
                // Advance next_sync_ms optimistically before spawning so slow hosts never
                // stall `run_scheduler_loop` or re-trigger on the next tick.
                let mut updated = item.clone();
                updated.sync.next_sync_ms =
                    crate::grabber::compute_next_sync_ms(&updated.sync, now_ms);
                record_next(updated.sync.next_sync_ms);
                let _ = inner.db.upsert_sync_item_async(updated).await;
                let inner_c = inner.clone();
                let sid = item.id.clone();
                tokio::spawn(async move {
                    let _permit = match inner_c.bg_sync_sem.clone().acquire_owned().await {
                        Ok(p) => p,
                        Err(_) => return,
                    };
                    if inner_c.shutdown.is_cancelled() {
                        return;
                    }
                    let _ = execute_sync_item(inner_c, &sid).await;
                });
            }
        }
    }

    if let Ok(projects) = inner.db.list_grabber_projects_async().await {
        for proj in projects {
            if !proj.sync.enabled || proj.sync.frequency == SyncFrequency::Manual {
                continue;
            }
            let due = proj.sync.next_sync_ms.is_none_or(|t| now_ms >= t);
            if !due {
                record_next(proj.sync.next_sync_ms);
                continue;
            }
            let already_running = inner
                .running_grabbers
                .lock()
                .ok()
                .is_some_and(|g| g.contains_key(&proj.id));
            if already_running {
                record_next(Some(now_ms + 5_000));
                continue;
            }
            if await_tasks {
                let _ =
                    execute_grabber_project_with_run(inner.clone(), &proj.id, None, false).await;
                record_next(crate::grabber::compute_next_sync_ms(&proj.sync, now_ms));
            } else {
                let Some((run_id, cancel)) = try_register_grabber_run(&inner, &proj.id) else {
                    record_next(Some(now_ms + 5_000));
                    continue;
                };
                // Advance next_sync_ms optimistically before spawning so the next scheduler tick
                // never double-triggers the same project.
                let mut updated = proj.clone();
                updated.sync.next_sync_ms =
                    crate::grabber::compute_next_sync_ms(&updated.sync, now_ms);
                record_next(updated.sync.next_sync_ms);
                let _ = inner.db.upsert_grabber_project_async(updated).await;
                let inner_c = inner.clone();
                let pid = proj.id.clone();
                tokio::spawn(async move {
                    let _permit = match inner_c.bg_grabber_sem.clone().acquire_owned().await {
                        Ok(p) => p,
                        Err(_) => {
                            release_grabber_run(&inner_c, &pid, run_id);
                            return;
                        }
                    };
                    if cancel.is_cancelled() || inner_c.shutdown.is_cancelled() {
                        release_grabber_run(&inner_c, &pid, run_id);
                        return;
                    }
                    let _ = execute_grabber_project_with_run(
                        inner_c,
                        &pid,
                        Some((run_id, cancel)),
                        false,
                    )
                    .await;
                });
            }
        }
    }

    Ok((outcomes, earliest_next_ms))
}

fn schedule_debounced_idle_trim(inner: Arc<EngineInner>, delay: Duration) {
    let seq = inner.idle_trim_seq.fetch_add(1, Ordering::AcqRel) + 1;
    tokio::spawn(async move {
        tokio::select! {
            _ = inner.shutdown.cancelled() => return,
            _ = tokio::time::sleep(delay) => {}
        }
        if inner.idle_trim_seq.load(Ordering::Acquire) != seq {
            return;
        }
        inner.prune_pending_torrent_selections();
        let still_idle = inner.running.lock().ok().is_some_and(|g| g.is_empty());
        if still_idle {
            inner.trim_idle_memory_async().await;
        }
    });
}

impl EngineInner {
    fn lifecycle_lock(&self, id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
        if let Ok(mut guard) = self.item_lifecycle_locks.lock() {
            return guard
                .entry(id)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone();
        }
        Arc::new(tokio::sync::Mutex::new(()))
    }

    fn prune_lifecycle_lock(&self, id: Uuid, lock: &Arc<tokio::sync::Mutex<()>>) {
        if let Ok(mut guard) = self.item_lifecycle_locks.lock()
            && let Some(existing) = guard.get(&id)
            && Arc::ptr_eq(existing, lock)
            && Arc::strong_count(existing) == 2
        {
            guard.remove(&id);
        }
    }

    async fn start_queue_with_state(
        self: &Arc<Self>,
        queue_id: &str,
    ) -> Result<(QueueConfig, Vec<Uuid>), CoreError> {
        self.cancel_post_queue_action(queue_id);
        let (queue, started) = {
            let _promote_guard = self.promote_lock.lock().await;
            let mut q = self
                .db
                .get_queue_async(queue_id)
                .await?
                .unwrap_or_else(|| QueueConfig {
                    id: queue_id.to_string(),
                    name: queue_id.to_string(),
                    max_concurrent: 4,
                    max_retries: self.cfg.max_retries,
                    speed_limit_bps: None,
                    schedule: Default::default(),
                    post_action: PostQueueAction::None,
                    post_action_grace_secs: 30,
                    running: true,
                });
            q.running = true;
            if let Ok(mut sup) = self.suppressed_schedule_windows.lock() {
                sup.remove(&q.id);
            }
            self.db.upsert_queue_async(q.clone()).await?;
            self.set_queue_speed_limit(&q.id, q.speed_limit_bps);
            let _ = self
                .events_tx
                .send(ServerEvent::QueueUpdated { queue: q.clone() });

            let started = self.promote_queue_slots_locked(&q).await?;
            (q, started)
        };
        self.scheduler_wake.notify_one();
        Ok((queue, started))
    }

    fn cancel_post_queue_action(&self, queue_id: &str) -> bool {
        if let Ok(mut guard) = self.post_action_cancels.lock()
            && let Some((_, tok)) = guard.remove(queue_id)
        {
            tok.cancel();
            return true;
        }
        false
    }
}

fn spawn_post_queue_action(inner: Arc<EngineInner>, queue: QueueConfig) {
    let gen_id = inner.post_action_seq.fetch_add(1, Ordering::Relaxed) + 1;
    let grace_tok = inner.shutdown.child_token();
    if let Ok(mut guard) = inner.post_action_cancels.lock()
        && let Some((_, prev)) = guard.insert(queue.id.clone(), (gen_id, grace_tok.clone()))
    {
        prev.cancel();
    }

    let _ = inner.events_tx.send(ServerEvent::PostQueueActionPending {
        queue_id: queue.id.clone(),
        action: queue.post_action.clone(),
        grace_secs: queue.post_action_grace_secs,
    });

    tokio::spawn(async move {
        let grace = Duration::from_secs(u64::from(queue.post_action_grace_secs));
        let cancelled = tokio::select! {
            biased;
            _ = grace_tok.cancelled() => true,
            _ = tokio::time::sleep(grace) => false,
        };

        if cancelled || grace_tok.is_cancelled() {
            if let Ok(mut guard) = inner.post_action_cancels.lock()
                && guard.get(&queue.id).is_some_and(|(id, _)| *id == gen_id)
            {
                guard.remove(&queue.id);
            }
            return;
        }

        if matches!(
            queue.post_action,
            PostQueueAction::Sleep
                | PostQueueAction::Hibernate
                | PostQueueAction::Shutdown
                | PostQueueAction::ExitApp
        ) {
            let other_active = inner
                .running
                .lock()
                .map(|g| !g.is_empty())
                .unwrap_or(false);
            if other_active {
                tracing::warn!(
                    queue_id = %queue.id,
                    "deferring post-queue power action because other downloads are still active"
                );
                if let Ok(mut guard) = inner.post_action_cancels.lock()
                    && guard.get(&queue.id).is_some_and(|(id, _)| *id == gen_id)
                {
                    guard.remove(&queue.id);
                }
                return;
            }
            if let Some(rt) = inner.torrent_runtime.lock().await.as_ref().cloned() {
                rt.pause_all_seeders(&inner.db, &inner.active_telemetry, &inner.events_tx)
                    .await;
            }
        }

        // Keep the token registered across `pause_all_seeders` so a late cancel/restart/shutdown
        // cancels `grace_tok` before the power action executes.
        if let Ok(mut guard) = inner.post_action_cancels.lock()
            && guard.get(&queue.id).is_some_and(|(id, _)| *id == gen_id)
        {
            guard.remove(&queue.id);
        }
        if grace_tok.is_cancelled() {
            return;
        }
        if matches!(queue.post_action, PostQueueAction::Shutdown) {
            inner.shutdown_graceful().await;
        }

        let executor = inner.cfg.power_executor.clone();
        let action = queue.post_action.clone();
        let queue_id = queue.id.clone();
        match tokio::task::spawn_blocking(move || executor.execute(&action)).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                tracing::error!(queue_id = %queue_id, error = %err, "post-queue power action failed");
            }
            Err(join_err) => {
                tracing::error!(queue_id = %queue_id, error = %join_err, "post-queue power action task panicked");
            }
        }
    });
}

/// Preserves previously stored DPAPI proxy passwords when a `settings.update` patch echoes back
/// a redacted `ProxyConfig` (`password: null` or absent without `has_password: false`).
///
/// Clearing rules:
/// - Switching `kind` to `None`/`System` clears the stored password.
/// - Passing `password: ""` (empty string) or `has_password: false` explicitly clears it.
/// - Passing `password: "new-secret"` replaces it.
fn proxy_identity_matches(a: &zing_ipc::ProxyConfig, b: &zing_ipc::ProxyConfig) -> bool {
    a.kind == b.kind
        && a.host.trim().eq_ignore_ascii_case(b.host.trim())
        && a.port == b.port
        && a.username.as_deref().map(str::trim) == b.username.as_deref().map(str::trim)
}

/// Preserves redacted proxy passwords across settings updates unless explicitly cleared,
/// replaced, or the proxy identity `(kind, host, port, username)` changed.
/// - Passing `password: null` (or omitting `password`) preserves the existing password only
///   when `(kind, host, port, username)` still matches.
/// - Passing `password: ""` (empty string) or `has_password: false` explicitly clears it.
/// - Passing `password: "new-secret"` replaces it.
fn preserve_redacted_proxy_passwords(
    new_proxy: &mut zing_ipc::ProxyConfig,
    old_proxy: &zing_ipc::ProxyConfig,
    patch_val: &Value,
) {
    let explicit_clear = patch_val
        .get("has_password")
        .and_then(Value::as_bool)
        == Some(false);

    if matches!(
        new_proxy.kind,
        zing_ipc::ProxyKind::None | zing_ipc::ProxyKind::System
    ) {
        new_proxy.password = None;
    } else if let Some(ref pw) = new_proxy.password {
        if pw.is_empty() {
            new_proxy.password = None;
        }
    } else if !explicit_clear && proxy_identity_matches(new_proxy, old_proxy) {
        new_proxy.password = old_proxy.password.clone();
    }

    if let Some(patch_fbs) = patch_val.get("fallback_proxies").and_then(Value::as_array) {
        for (idx, new_fb) in new_proxy.fallback_proxies.iter_mut().enumerate() {
            if let Some(patch_fb) = patch_fbs.get(idx)
                && let Some(old_fb) = old_proxy
                    .fallback_proxies
                    .iter()
                    .find(|old_fb| proxy_identity_matches(new_fb, old_fb))
            {
                preserve_redacted_proxy_passwords(new_fb, old_fb, patch_fb);
            } else if new_fb.password.as_deref() == Some("") {
                new_fb.password = None;
            }
        }
    }
}

fn compute_is_resume(
    source_kind: SourceKind,
    downloaded_bytes: u64,
    media_scratch_exists: bool,
    part_exists: bool,
) -> bool {
    ((downloaded_bytes > 0 || media_scratch_exists) && part_exists)
        || (source_kind == SourceKind::Torrent && downloaded_bytes > 0)
}

const ORPHAN_TEMP_DIR_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

fn newest_mtime_in_dir(dir: &Path) -> Option<std::time::SystemTime> {
    let eff_root = crate::storage::file::to_windows_extended_path(dir);
    let mut newest = std::fs::symlink_metadata(&eff_root)
        .ok()
        .and_then(|m| m.modified().ok());
    let mut stack = vec![eff_root];
    while let Some(cur) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if let Ok(mtime) = meta.modified() {
                newest = Some(match newest {
                    Some(prev) => prev.max(mtime),
                    None => mtime,
                });
            }
            if meta.file_type().is_dir() {
                stack.push(entry.path());
            }
        }
    }
    newest
}

fn cleanup_stale_zing_temp_dirs(
    default_save_dir: &Path,
    persisted_save_dir: Option<&Path>,
    db: &StateDb,
) {
    cleanup_stale_zing_temp_dirs_with_max_age(
        default_save_dir,
        persisted_save_dir,
        db,
        ORPHAN_TEMP_DIR_MAX_AGE,
    );
}

fn cleanup_stale_zing_temp_dirs_with_max_age(
    default_save_dir: &Path,
    persisted_save_dir: Option<&Path>,
    db: &StateDb,
    orphan_max_age: Duration,
) {
    let Ok((known_dirs, states)) = db.list_save_dirs_and_states() else {
        return;
    };
    let mut scan_dirs: std::collections::HashSet<PathBuf> = known_dirs.into_iter().collect();
    if !default_save_dir.as_os_str().is_empty() {
        scan_dirs.insert(default_save_dir.to_path_buf());
    }
    if let Some(p) = persisted_save_dir
        && !p.as_os_str().is_empty()
    {
        scan_dirs.insert(p.to_path_buf());
    }

    let now = std::time::SystemTime::now();
    for dir in scan_dirs {
        let eff_dir = crate::storage::file::to_windows_extended_path(&dir);
        let Ok(entries) = std::fs::read_dir(&eff_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let name_os = entry.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            let Some(id_str) = name.strip_prefix(".zing_") else {
                continue;
            };
            let Ok(id) = Uuid::parse_str(id_str) else {
                continue;
            };

            let should_delete = match states.get(&id) {
                Some(DownloadState::Completed | DownloadState::Error) => true,
                Some(_) => false,
                None => newest_mtime_in_dir(&entry.path()).is_some_and(|mtime| {
                    now.duration_since(mtime)
                        .is_ok_and(|age| age > orphan_max_age)
                }),
            };
            if should_delete {
                let _ = std::fs::remove_dir_all(crate::storage::file::to_windows_extended_path(
                    &entry.path(),
                ));
            }
        }
    }
}

#[cfg(test)]
mod hygiene_tests {
    use super::*;
    use crate::storage::db::PersistedDownload;
    use tempfile::TempDir;

    fn dummy_record(id: Uuid, save_dir: &Path, state: DownloadState) -> PersistedDownload {
        PersistedDownload {
            summary: DownloadSummary {
                id,
                url: format!("https://example.com/{id}.bin"),
                source_page_url: None,
                filename: format!("{id}.bin"),
                save_dir: save_dir.to_string_lossy().into_owned(),
                category: CategoryKind::General,
                queue_id: "main".to_string(),
                state,
                total_bytes: None,
                downloaded_bytes: 0,
                resumable: true,
                max_connections: 4,
                active_connections: 0,
                speed_bps: 0,
                speed_limit_bps: None,
                eta_seconds: None,
                source_kind: SourceKind::Http,
                etag: None,
                last_modified: None,
                expected_checksum: None,
                error: None,
                link_refresh_armed: false,
                ephemeral_session: false,
                created_at_ms: 1,
                completed_at_ms: None,
                torrent: None,
            },
            headers: HashMap::new(),
            cookies: Vec::new(),
            part_path: save_dir
                .join(format!("{id}.bin.zingpart"))
                .to_string_lossy()
                .into_owned(),
            proxy: None,
            ftp_mode: FtpMode::Passive,
            conflict_policy: ConflictPolicy::AutoRename,
            explicit_save_dir: false,
            explicit_category: false,
            ephemeral_session: false,
            media_selection: None,
        }
    }

    #[test]
    fn startup_sweep_deletes_terminal_and_aged_orphans_while_preserving_paused_and_fresh() {
        let tmp = TempDir::new().unwrap();
        let save_dir = tmp.path().join("downloads");
        let extra_save_dir = tmp.path().join("extra");
        std::fs::create_dir_all(&save_dir).unwrap();
        std::fs::create_dir_all(&extra_save_dir).unwrap();

        let db = StateDb::open_with_save_dir(&tmp.path().join("state.db"), &save_dir).unwrap();

        let completed_id = Uuid::now_v7();
        let error_id = Uuid::now_v7();
        let paused_id = Uuid::now_v7();
        let queued_id = Uuid::now_v7();
        let orphan_id = Uuid::now_v7();

        db.upsert_download(&dummy_record(completed_id, &save_dir, DownloadState::Completed))
            .unwrap();
        db.upsert_download(&dummy_record(error_id, &extra_save_dir, DownloadState::Error))
            .unwrap();
        db.upsert_download(&dummy_record(paused_id, &save_dir, DownloadState::Paused))
            .unwrap();
        db.upsert_download(&dummy_record(queued_id, &save_dir, DownloadState::Queued))
            .unwrap();

        let completed_dir = save_dir.join(format!(".zing_{completed_id}"));
        let error_dir = extra_save_dir.join(format!(".zing_{error_id}"));
        let paused_dir = save_dir.join(format!(".zing_{paused_id}"));
        let queued_dir = save_dir.join(format!(".zing_{queued_id}"));
        let orphan_dir = save_dir.join(format!(".zing_{orphan_id}"));

        for d in [&completed_dir, &error_dir, &paused_dir, &queued_dir, &orphan_dir] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("seg.bin"), b"data").unwrap();
        }

        // With 24h guard: completed & error removed, paused/queued/fresh orphan preserved.
        cleanup_stale_zing_temp_dirs(&save_dir, None, &db);
        assert!(!completed_dir.exists());
        assert!(!error_dir.exists());
        assert!(paused_dir.exists());
        assert!(queued_dir.exists());
        assert!(orphan_dir.exists());

        // Once orphan ages past max_age, sweep deletes orphan while still preserving paused/queued.
        std::thread::sleep(Duration::from_millis(80));
        cleanup_stale_zing_temp_dirs_with_max_age(
            &save_dir,
            None,
            &db,
            Duration::from_millis(30),
        );
        assert!(!orphan_dir.exists());
        assert!(paused_dir.exists());
        assert!(queued_dir.exists());
    }

    #[test]
    fn preserve_redacted_proxy_passwords_never_grafts_across_identity_changes() {
        let fb1 = zing_ipc::ProxyConfig {
            kind: zing_ipc::ProxyKind::Socks5,
            host: "fb1.example.com".to_string(),
            port: 1080,
            username: Some("u1".to_string()),
            password: Some("fb1-secret".to_string()),
            no_proxy: Vec::new(),
            fallback_proxies: Vec::new(),
            fallback_to_direct: false,
        };
        let fb2 = zing_ipc::ProxyConfig {
            kind: zing_ipc::ProxyKind::Http,
            host: "fb2.example.com".to_string(),
            port: 8080,
            username: Some("u2".to_string()),
            password: Some("fb2-secret".to_string()),
            no_proxy: Vec::new(),
            fallback_proxies: Vec::new(),
            fallback_to_direct: false,
        };
        let old_proxy = zing_ipc::ProxyConfig {
            kind: zing_ipc::ProxyKind::Http,
            host: "corp-proxy.example.com".to_string(),
            port: 8080,
            username: Some("alice".to_string()),
            password: Some("corp-secret".to_string()),
            no_proxy: Vec::new(),
            fallback_proxies: vec![fb1.clone(), fb2.clone()],
            fallback_to_direct: false,
        };

        // 1. Same identity with omitted password preserves password and reordered fallbacks match by identity.
        let mut fb2_no_pw = fb2.clone();
        fb2_no_pw.password = None;
        let mut fb1_no_pw = fb1.clone();
        fb1_no_pw.password = None;
        let mut same_id = zing_ipc::ProxyConfig {
            kind: zing_ipc::ProxyKind::Http,
            host: "CORP-PROXY.example.com".to_string(),
            port: 8080,
            username: Some("alice".to_string()),
            password: None,
            no_proxy: Vec::new(),
            fallback_proxies: vec![
                fb2_no_pw,
                fb1_no_pw,
                zing_ipc::ProxyConfig {
                    kind: zing_ipc::ProxyKind::Http,
                    host: "fb3-new.example.com".to_string(),
                    port: 3128,
                    username: Some("u3".to_string()),
                    password: None,
                    no_proxy: Vec::new(),
                    fallback_proxies: Vec::new(),
                    fallback_to_direct: false,
                },
            ],
            fallback_to_direct: false,
        };
        let patch = serde_json::json!({
            "fallback_proxies": [{}, {}, {}]
        });
        preserve_redacted_proxy_passwords(&mut same_id, &old_proxy, &patch);
        assert_eq!(same_id.password.as_deref(), Some("corp-secret"));
        assert_eq!(same_id.fallback_proxies[0].password.as_deref(), Some("fb2-secret"));
        assert_eq!(same_id.fallback_proxies[1].password.as_deref(), Some("fb1-secret"));
        assert_eq!(same_id.fallback_proxies[2].password, None);

        // 2. Changing host, port, kind, or username clears password instead of grafting.
        let mut m1 = old_proxy.clone();
        m1.host = "evil-proxy.example.com".to_string();
        m1.password = None;
        let mut m2 = old_proxy.clone();
        m2.port = 8888;
        m2.password = None;
        let mut m3 = old_proxy.clone();
        m3.kind = zing_ipc::ProxyKind::Socks5;
        m3.password = None;
        let mut m4 = old_proxy.clone();
        m4.username = Some("bob".to_string());
        m4.password = None;
        for mut mutated in [m1, m2, m3, m4] {
            preserve_redacted_proxy_passwords(&mut mutated, &old_proxy, &serde_json::json!({}));
            assert_eq!(mutated.password, None);
        }
    }

    #[tokio::test]
    async fn torrent_runtime_guards_skip_idle_teardown_during_preview_and_reject_after_shutdown() {
        let tmp = tempfile::TempDir::new().expect("tmp");
        let engine = DownloadEngine::new(EngineConfig::new(
            tmp.path().join("state.db"),
            tmp.path().to_path_buf(),
        ))
        .expect("engine");

        let rt = engine.inner.ensure_torrent_runtime().await.expect("ensure rt");
        {
            let _preview_guard = rt.begin_preview();
            engine.inner.maybe_teardown_idle_torrent_runtime().await;
            assert!(
                engine.inner.torrent_runtime.lock().await.is_some(),
                "idle teardown must not drop TorrentRuntime while a preview guard is active"
            );
        }
        engine.inner.maybe_teardown_idle_torrent_runtime().await;
        assert!(engine.inner.torrent_runtime.lock().await.is_none());

        engine.inner.shutdown.cancel();
        assert!(matches!(
            engine.inner.ensure_torrent_runtime().await,
            Err(CoreError::Cancelled)
        ));
    }

    #[tokio::test]
    async fn scheduled_downloads_in_disabled_schedule_queue_obey_max_concurrent_and_trigger_post_action() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server_task = tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let is_head = req.starts_with("HEAD ");
                    let body = b"hello-scheduled-queue";
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: none\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    if !is_head {
                        let _ = sock.write_all(body).await;
                    }
                });
            }
        });

        let tmp = tempfile::TempDir::new().expect("tmp");
        let shutdown = CancellationToken::new();
        let mut cfg = EngineConfig::new(tmp.path().join("state.db"), tmp.path().to_path_buf());
        cfg.scheduler_tick_ms = 25;
        cfg.power_executor =
            crate::scheduler::WindowsPowerExecutor::with_shutdown(shutdown.clone());
        let engine = DownloadEngine::new(cfg).expect("engine");

        let mut q = engine
            .get_queue("main")
            .expect("get queue")
            .expect("main queue");
        q.max_concurrent = 1;
        q.schedule.enabled = false;
        q.post_action = PostQueueAction::ExitApp;
        q.post_action_grace_secs = 0;
        engine.upsert_queue(q).expect("upsert queue");

        let due_ms = chrono::Utc::now().timestamp_millis() + 150;
        for i in 0..3 {
            engine
                .schedule_download_async(zing_ipc::CreateScheduledDownloadParams {
                    queue_id: "main".to_string(),
                    url: format!("http://{addr}/item_{i}.bin"),
                    scheduled_at_ms: due_ms,
                    speed_limit_bps: None,
                })
                .await
                .expect("schedule");
        }

        tokio::time::timeout(Duration::from_secs(10), shutdown.cancelled())
            .await
            .expect("ExitApp post_action should fire once all scheduled items finish");

        engine.shutdown_graceful().await;
        server_task.abort();
    }

    #[tokio::test]
    async fn upsert_sync_item_rejects_active_ephemeral_download_url() {
        let tmp = TempDir::new().expect("tmp");
        let engine = DownloadEngine::new(EngineConfig::new(
            tmp.path().join("state.db"),
            tmp.path().to_path_buf(),
        ))
        .expect("engine");
        let id = Uuid::now_v7();
        let mut rec = dummy_record(id, tmp.path(), DownloadState::Paused);
        rec.ephemeral_session = true;
        rec.summary.ephemeral_session = true;
        rec.summary.url = "https://private.example.com/secret.bin".to_string();
        engine
            .inner
            .db
            .upsert_download_async(rec)
            .await
            .expect("insert ephemeral");

        let sync_item = zing_ipc::SyncTrackedUrl {
            id: String::new(),
            url: "https://private.example.com/secret.bin".to_string(),
            filename: Some("secret.bin".to_string()),
            save_dir: tmp.path().to_string_lossy().into_owned(),
            queue_id: "sync".to_string(),
            sync: Default::default(),
            last_etag: None,
            last_modified: None,
            last_content_length: None,
            last_status: "never".to_string(),
            last_error: None,
            last_download_id: Some(id),
            created_at_ms: 0,
        };
        let err = engine
            .upsert_sync_item_async(sync_item)
            .await
            .expect_err("ephemeral URL must not be tracked in SQLite periodic sync");
        assert!(matches!(err, CoreError::InvalidUrl(_)));
        engine.shutdown_graceful().await;
    }

    #[test]
    fn compute_is_resume_treats_partially_downloaded_torrents_as_resume_without_zingpart() {
        assert!(compute_is_resume(SourceKind::Torrent, 1024, false, false));
        assert!(!compute_is_resume(SourceKind::Torrent, 0, false, false));
        assert!(!compute_is_resume(SourceKind::Http, 1024, false, false));
        assert!(compute_is_resume(SourceKind::Hls, 0, true, true));
    }

    #[tokio::test]
    async fn extract_remote_zip_by_token_validates_token_and_entry_indices() {
        let tmp = TempDir::new().expect("tempdir");
        let cfg = EngineConfig::new(tmp.path().join("state.db"), tmp.path().to_path_buf());
        let engine = DownloadEngine::new(cfg).expect("engine");

        let unknown = engine
            .extract_remote_zip_by_token_to_dir("missing-token", &[0], tmp.path())
            .await
            .expect_err("unknown preview token must fail");
        assert!(matches!(unknown, CoreError::ZipPreview(_)));

        let token = "tok-valid-1".to_string();
        if let Ok(mut cache) = engine.inner.zip_previews.lock() {
            cache.insert(
                token.clone(),
                CachedZipPreview {
                    url: "https://example.com/archive.zip".to_string(),
                    entries: vec![ZipEntryInfo {
                        index: 0,
                        name: "readme.txt".to_string(),
                        compressed_size: 10,
                        uncompressed_size: 10,
                        compression_method: 0,
                        crc32: 0,
                        local_header_offset: 0,
                        is_dir: false,
                        modified_timestamp_ms: None,
                    }],
                    created_at: Instant::now(),
                },
            );
        }

        let bad_idx = engine
            .extract_remote_zip_by_token_to_dir(&token, &[99], tmp.path())
            .await
            .expect_err("out-of-bounds entry index must fail");
        assert!(matches!(bad_idx, CoreError::ZipPreview(_)));

        engine.shutdown_graceful().await;
    }

    #[tokio::test]
    async fn running_task_exit_guard_does_not_evict_newer_run_id() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = EngineConfig::new(tmp.path().join("state.db"), tmp.path().join("dl"));
        let engine = DownloadEngine::new(cfg).unwrap();

        let id = Uuid::now_v7();
        let (done_tx_old, _done_rx_old) = tokio::sync::watch::channel(false);
        let (done_tx_new, done_rx_new) = tokio::sync::watch::channel(false);
        let old_guard = RunningTaskExitGuard {
            inner_weak: Arc::downgrade(&engine.inner),
            id,
            run_id: 1,
            done_tx: done_tx_old,
        };
        if let Ok(mut guard) = engine.inner.running.lock() {
            guard.insert(
                id,
                RunningTask {
                    run_id: 2,
                    queue_id: Arc::new(Mutex::new("main".to_string())),
                    source_kind: SourceKind::Http,
                    cancel: CancellationToken::new(),
                    handle: None,
                    done_rx: done_rx_new,
                    item_limiter: Arc::new(TokenBucket::new(None)),
                    max_connections: Arc::new(AtomicU32::new(1)),
                    max_connections_notify: Arc::new(Notify::new()),
                },
            );
        }

        drop(old_guard);
        assert!(
            engine.inner.running.lock().unwrap().get(&id).is_some_and(|t| t.run_id == 2),
            "old RunningTaskExitGuard must not remove newer run_id"
        );
        let _ = done_tx_new.send(true);
        engine.inner.running.lock().unwrap().remove(&id);
        engine.shutdown_graceful().await;
    }
}
