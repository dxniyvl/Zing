use std::collections::{HashMap, HashSet};
use std::net::{Ipv6Addr, SocketAddr};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use librqbit::api::TorrentIdOrHash;
use librqbit::dht::{DhtPersistenceConfig, Id20};
use librqbit::limits::LimitsConfig;
use librqbit::{
    DhtSessionConfig, ListenerMode, ListenerOptions, ManagedTorrent, Session, SessionOptions,
    SessionPersistenceConfig, torrent_from_bytes,
};

pub type ManagedTorrentHandle = Arc<ManagedTorrent>;
use tokio::sync::{Notify, broadcast};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zing_ipc::{
    ProxyConfig, ProxyKind, SeedingMode, SeedingPolicy, ServerEvent, TorrentSettings,
};

use crate::engine::telemetry::ActiveTelemetry;
use crate::engine::emit_state_changed;
use crate::error::CoreError;
use crate::net::proxy::{
    detect_windows_system_proxy_rules, percent_encode_userinfo, validate_proxy_host,
};
use crate::storage::db::StateDb;
use crate::storage::file::to_windows_extended_path;

/// Metadata for a completed torrent actively seeding in the background.
#[derive(Clone)]
pub struct ActiveSeederEntry {
    pub download_id: Uuid,
    pub handle: ManagedTorrentHandle,
    pub info_hash: String,
    pub queue_id: String,
    pub selected_bytes: u64,
    pub policy: SeedingPolicy,
    pub started_at: Instant,
    pub base_uploaded_bytes: u64,
    pub base_elapsed_ms: i64,
    pub ephemeral_session: bool,
    pub telemetry: Arc<ActiveTelemetry>,
}

/// Lazily initialized BitTorrent session runtime wrapping `librqbit::Session`.
///
/// Remains `None` inside `DownloadEngine` when no torrents are active or previewed,
/// guaranteeing zero idle DHT sockets, listeners, or background tasks.
pub struct TorrentRuntime {
    session: Arc<Session>,
    ephemeral_session: tokio::sync::Mutex<Option<Arc<Session>>>,
    default_save_dir: PathBuf,
    socks5_proxy_url: Option<String>,
    shutdown: CancellationToken,
    global_download_limit_bps: Mutex<Option<u64>>,
    global_upload_limit_bps: Mutex<Option<u64>>,
    pub torrent_root: PathBuf,
    pub session_dir: PathBuf,
    pub dht_dir: PathBuf,
    pub meta_dir: PathBuf,
    handles: Mutex<HashMap<Uuid, ManagedTorrentHandle>>,
    ephemeral_ids: Mutex<HashSet<Uuid>>,
    active_previews: AtomicUsize,
    active_ephemeral_previews: AtomicUsize,
    active_seeders: Mutex<HashMap<Uuid, ActiveSeederEntry>>,
    seeding_monitor_running: AtomicBool,
    seeding_wake: Arc<Notify>,
    pub dht_enabled: bool,
    pub pex_enabled: bool,
    pub upnp_enabled: bool,
    pub max_peers_per_torrent: u32,
}

impl std::fmt::Debug for TorrentRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TorrentRuntime")
            .field("torrent_root", &self.torrent_root)
            .field("dht_enabled", &self.dht_enabled)
            .field("pex_enabled", &self.pex_enabled)
            .field("upnp_enabled", &self.upnp_enabled)
            .field("max_peers_per_torrent", &self.max_peers_per_torrent)
            .finish()
    }
}

fn to_nonzero_u32(bps: Option<u64>) -> Option<NonZeroU32> {
    bps.and_then(|v| NonZeroU32::new(v.min(u64::from(u32::MAX)) as u32))
}

/// Resolves a SOCKS5 proxy URL for BitTorrent traffic, failing closed when an unsupported
/// proxy scheme (HTTP/HTTPS/SOCKS4) is configured so P2P/tracker/DHT traffic never leaks directly.
pub fn resolve_torrent_socks5_proxy_url(
    proxy: Option<&ProxyConfig>,
) -> Result<Option<String>, CoreError> {
    let Some(cfg) = proxy else {
        return Ok(None);
    };
    let resolved = match cfg.kind {
        ProxyKind::None => return Ok(None),
        ProxyKind::System => {
            let Some(rules) = detect_windows_system_proxy_rules() else {
                return Ok(None);
            };
            if let Some(socks) = rules
                .socks_proxy
                .as_ref()
                .or(rules.all_proxy.as_ref())
                .filter(|p| p.kind == ProxyKind::Socks5)
            {
                socks.clone()
            } else if rules.http_proxy.is_some()
                || rules.https_proxy.is_some()
                || rules.socks_proxy.is_some()
                || rules.all_proxy.is_some()
            {
                return Err(CoreError::Proxy(
                    "system proxy is not SOCKS5; refusing to bypass proxy for BitTorrent (configure SOCKS5 or direct)"
                        .to_string(),
                ));
            } else {
                return Ok(None);
            }
        }
        ProxyKind::Socks5 => cfg.clone(),
        other => {
            return Err(CoreError::Proxy(format!(
                "proxy scheme '{other:?}' is not supported for BitTorrent (refusing to bypass proxy; configure SOCKS5 or direct)"
            )));
        }
    };

    if resolved.port == 0 {
        return Err(CoreError::Proxy(
            "SOCKS5 proxy port must be non-zero for BitTorrent".to_string(),
        ));
    }
    let host = validate_proxy_host(&resolved.host)?;
    if let Some(ref user) = resolved.username
        && !user.is_empty()
    {
        let u = percent_encode_userinfo(user);
        let p = percent_encode_userinfo(resolved.password.as_deref().unwrap_or(""));
        Ok(Some(format!("socks5h://{u}:{p}@{host}:{}", resolved.port)))
    } else {
        Ok(Some(format!("socks5h://{host}:{}", resolved.port)))
    }
}

/// Marks all entries in `session.json` as `is_paused: true` before `librqbit::Session`
/// starts so restoring fastresume metadata never auto-starts paused/completed torrents.
/// When `socks5_proxy_enabled` is true, also strips non-HTTP(S) trackers (e.g. `udp://`)
/// so persisted torrents cannot leak real IPs via direct UDP tracker announces.
fn force_paused_in_session_json(session_dir: &Path, socks5_proxy_enabled: bool) {
    let path = session_dir.join("session.json");
    let Ok(raw) = std::fs::read(&path) else {
        return;
    };
    let Ok(mut val) = serde_json::from_slice::<serde_json::Value>(&raw) else {
        return;
    };
    let mut changed = false;
    if let Some(torrents) = val.get_mut("torrents").and_then(|v| v.as_object_mut()) {
        for entry in torrents.values_mut() {
            if let Some(obj) = entry.as_object_mut() {
                if obj.get("is_paused").and_then(|v| v.as_bool()) != Some(true) {
                    obj.insert("is_paused".to_string(), serde_json::Value::Bool(true));
                    changed = true;
                }
                if socks5_proxy_enabled
                    && let Some(trackers) = obj.get_mut("trackers").and_then(|v| v.as_array_mut())
                {
                    let orig_len = trackers.len();
                    trackers.retain(|t| {
                        t.as_str().is_some_and(|s| {
                            let lower = s.trim().to_ascii_lowercase();
                            lower.starts_with("http://") || lower.starts_with("https://")
                        })
                    });
                    if trackers.len() != orig_len {
                        changed = true;
                    }
                }
            }
        }
    }
    if changed && let Ok(updated) = serde_json::to_vec(&val) {
        let _ = std::fs::write(&path, updated);
    }
}

/// Computes `(effective_dht, effective_listen, disable_lsd)` for a `librqbit::Session`.
///
/// When a SOCKS5 proxy is configured, DHT (UDP), inbound TCP listening/UPnP, and Local Service
/// Discovery (LAN multicast) are all disabled because `librqbit` only routes HTTP(S) trackers and
/// outbound TCP peer streams through `proxy_url`.
pub(crate) fn compute_proxied_session_flags(
    enable_dht: bool,
    _enable_upnp: bool,
    socks5_proxy_url: Option<&str>,
) -> (bool, bool, bool) {
    if socks5_proxy_url.is_some() {
        (false, false, true)
    } else {
        (enable_dht, true, !enable_dht)
    }
}

/// Note: `librqbit` 9.1 does not expose per-session PEX disable or sequential piece-priority
/// toggles in `SessionOptions` / `AddTorrentOptions`, so `enable_pex` and `sequential` are
/// retained on `TorrentSettings` for wire compatibility.
/// Returns `true` when `raw` parses as an `http://` or `https://` tracker URL.
pub(crate) fn is_http_or_https_tracker(raw: &str) -> bool {
    url::Url::parse(raw.trim())
        .ok()
        .is_some_and(|u| matches!(u.scheme(), "http" | "https"))
}

/// Strips non-HTTP(S) trackers (`udp://`, etc.) from a magnet URI when running behind a SOCKS5
/// proxy, failing closed if zero HTTP/HTTPS trackers remain.
pub(crate) fn sanitize_magnet_for_socks5_proxy(
    magnet_uri: &str,
) -> Result<(String, Vec<String>), CoreError> {
    let trimmed = magnet_uri.trim();
    let Some((prefix, query)) = trimmed.split_once('?') else {
        return Err(CoreError::Proxy(
            "BitTorrent SOCKS5 proxy disables DHT and UDP trackers to prevent real-IP leaks; magnet URI has no HTTP/HTTPS trackers".to_string(),
        ));
    };

    let mut kept_segments = Vec::new();
    let mut http_trackers = Vec::new();
    let mut seen_trackers = HashSet::new();

    for seg in query.split('&') {
        if seg.is_empty() {
            continue;
        }
        let key = seg.split_once('=').map_or(seg, |(k, _)| k);
        if key.eq_ignore_ascii_case("tr") {
            let decoded_tr = url::form_urlencoded::parse(seg.as_bytes())
                .next()
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default();
            let tr_trimmed = decoded_tr.trim();
            if is_http_or_https_tracker(tr_trimmed) {
                if seen_trackers.insert(tr_trimmed.to_string()) {
                    http_trackers.push(tr_trimmed.to_string());
                    kept_segments.push(seg.to_string());
                }
            }
        } else {
            kept_segments.push(seg.to_string());
        }
    }

    if http_trackers.is_empty() {
        return Err(CoreError::Proxy(
            "BitTorrent SOCKS5 proxy disables DHT and UDP trackers to prevent real-IP leaks; magnet URI has no HTTP/HTTPS trackers".to_string(),
        ));
    }

    Ok((format!("{prefix}?{}", kept_segments.join("&")), http_trackers))
}

/// Strips non-HTTP(S) trackers (`udp://`, etc.) from `.torrent` bencode and `extra_trackers` when
/// running behind a SOCKS5 proxy, preserving the exact `info` dictionary (`info_hash`) and failing
/// closed if zero HTTP/HTTPS trackers remain.
pub(crate) fn sanitize_torrent_bytes_for_socks5_proxy(
    torrent_bytes: &Bytes,
    extra_trackers: &[String],
) -> Result<(Bytes, Vec<String>), CoreError> {
    let parsed = torrent_from_bytes(torrent_bytes)
        .map_err(|e| CoreError::TorrentMetadata(format!("invalid .torrent metadata: {e:#}")))?;

    let mut http_trackers = Vec::new();
    let mut seen = HashSet::new();
    for raw in parsed.iter_announce() {
        if let Ok(s) = std::str::from_utf8(raw.as_ref()) {
            let trimmed = s.trim();
            if is_http_or_https_tracker(trimmed) && seen.insert(trimmed.to_string()) {
                http_trackers.push(trimmed.to_string());
            }
        }
    }
    for t in extra_trackers {
        let trimmed = t.trim();
        if is_http_or_https_tracker(trimmed) && seen.insert(trimmed.to_string()) {
            http_trackers.push(trimmed.to_string());
        }
    }

    if http_trackers.is_empty() {
        return Err(CoreError::Proxy(
            "BitTorrent SOCKS5 proxy disables DHT and UDP trackers to prevent real-IP leaks; torrent has no HTTP/HTTPS trackers".to_string(),
        ));
    }

    let info_raw = parsed.info.raw_bytes.as_ref();
    let mut sanitized = Vec::with_capacity(8 + info_raw.len());
    sanitized.extend_from_slice(b"d4:info");
    sanitized.extend_from_slice(info_raw);
    sanitized.push(b'e');

    Ok((Bytes::from(sanitized), http_trackers))
}

/// Verifies that `runtime` is configured with the exact SOCKS5 proxy expected for a torrent.
pub(crate) fn verify_runtime_proxy_matches(
    expected_socks5: Option<&str>,
    runtime: &TorrentRuntime,
) -> Result<(), CoreError> {
    if expected_socks5 != runtime.socks5_proxy_url() {
        return Err(CoreError::Proxy(
            "BitTorrent session proxy configuration does not match requested SOCKS5 proxy; refusing to bypass proxy (stop active torrents/seeders before changing proxy)".to_string(),
        ));
    }
    Ok(())
}

impl TorrentRuntime {
    /// Initializes a new `TorrentRuntime` under `<data_dir>/torrent/`.
    pub async fn new(
        data_dir: &Path,
        default_save_dir: PathBuf,
        settings: &TorrentSettings,
        global_download_limit_bps: Option<u64>,
        default_proxy: Option<&ProxyConfig>,
        shutdown: CancellationToken,
    ) -> Result<Arc<Self>, CoreError> {
        let socks5_proxy_url = resolve_torrent_socks5_proxy_url(default_proxy)?;
        let (effective_dht, effective_listen, disable_lsd) = compute_proxied_session_flags(
            settings.enable_dht,
            settings.enable_upnp,
            socks5_proxy_url.as_deref(),
        );
        let effective_upnp = settings.enable_upnp && effective_listen;

        let torrent_root = data_dir.join("torrent");
        let session_dir = torrent_root.join("session");
        let dht_dir = torrent_root.join("dht");
        let meta_dir = torrent_root.join("meta");

        std::fs::create_dir_all(to_windows_extended_path(&session_dir))?;
        std::fs::create_dir_all(to_windows_extended_path(&meta_dir))?;
        if effective_dht {
            std::fs::create_dir_all(to_windows_extended_path(&dht_dir))?;
        }

        force_paused_in_session_json(&session_dir, socks5_proxy_url.is_some());

        let dht = if effective_dht {
            Some(DhtSessionConfig {
                bootstrap_addrs: None,
                port: settings.listen_port,
                persistence: Some(DhtPersistenceConfig {
                    dump_interval: Some(Duration::from_secs(60)),
                    config_filename: Some(dht_dir.join("dht.json")),
                }),
            })
        } else {
            None
        };

        let listen = if effective_listen {
            Some(ListenerOptions {
                mode: ListenerMode::TcpOnly,
                listen_addr: SocketAddr::from((
                    Ipv6Addr::UNSPECIFIED,
                    settings.listen_port.unwrap_or(0),
                )),
                enable_upnp_port_forwarding: effective_upnp,
                ..Default::default()
            })
        } else {
            None
        };

        let connect = socks5_proxy_url.clone().map(|proxy_url| {
            librqbit::ConnectionOptions {
                proxy_url: Some(proxy_url),
                enable_tcp: true,
                peer_opts: None,
            }
        });

        let max_peers = settings.max_peers_per_torrent.clamp(5, 200);
        let opts = SessionOptions {
            dht,
            fastresume: true,
            persistence: Some(SessionPersistenceConfig::Json {
                folder: Some(session_dir.clone()),
            }),
            listen,
            connect,
            cancellation_token: Some(shutdown.child_token()),
            ratelimits: LimitsConfig {
                upload_bps: to_nonzero_u32(settings.global_upload_limit_bps),
                download_bps: to_nonzero_u32(global_download_limit_bps),
            },
            peer_limit: Some(max_peers as usize),
            disable_local_service_discovery: disable_lsd,
            client_name_and_version: Some(format!("Zing/{}", env!("CARGO_PKG_VERSION"))),
            ..Default::default()
        };

        let session = Session::new_with_opts(default_save_dir.clone(), opts)
            .await
            .map_err(|e| CoreError::Internal(format!("failed to initialize BitTorrent session: {e:#}")))?;

        Ok(Arc::new(Self {
            session,
            ephemeral_session: tokio::sync::Mutex::new(None),
            default_save_dir,
            socks5_proxy_url,
            shutdown,
            global_download_limit_bps: Mutex::new(global_download_limit_bps),
            global_upload_limit_bps: Mutex::new(settings.global_upload_limit_bps),
            torrent_root,
            session_dir,
            dht_dir,
            meta_dir,
            handles: Mutex::new(HashMap::new()),
            ephemeral_ids: Mutex::new(HashSet::new()),
            active_previews: AtomicUsize::new(0),
            active_ephemeral_previews: AtomicUsize::new(0),
            active_seeders: Mutex::new(HashMap::new()),
            seeding_monitor_running: AtomicBool::new(false),
            seeding_wake: Arc::new(Notify::new()),
            dht_enabled: effective_dht,
            pex_enabled: settings.enable_pex,
            upnp_enabled: effective_upnp,
            max_peers_per_torrent: max_peers,
        }))
    }

    pub fn socks5_proxy_url(&self) -> Option<&str> {
        self.socks5_proxy_url.as_deref()
    }

    pub fn update_active_seeder_policy(&self, download_id: Uuid, policy: SeedingPolicy) -> bool {
        let updated = if let Ok(mut g) = self.active_seeders.lock()
            && let Some(entry) = g.get_mut(&download_id)
        {
            entry.policy = policy;
            true
        } else {
            false
        };
        if updated {
            self.seeding_wake.notify_one();
        }
        updated
    }

    pub fn session(&self) -> &Arc<Session> {
        &self.session
    }

    /// Returns the dedicated non-persisted `librqbit::Session` (`fastresume: false, persistence: None`)
    /// used for Incognito (`ephemeral_session == true`) torrents and magnet previews so zero
    /// `session.json`, `.bitv`, `.torrent`, or `dht.json` artifacts ever touch disk.
    pub async fn ephemeral_session(&self) -> Result<Arc<Session>, CoreError> {
        let mut guard = self.ephemeral_session.lock().await;
        if let Some(ref sess) = *guard {
            return Ok(sess.clone());
        }
        let (effective_dht, effective_listen, disable_lsd) = compute_proxied_session_flags(
            self.dht_enabled,
            false,
            self.socks5_proxy_url.as_deref(),
        );
        let dht = if effective_dht {
            Some(DhtSessionConfig {
                bootstrap_addrs: None,
                port: None,
                persistence: None,
            })
        } else {
            None
        };
        let listen = if effective_listen {
            Some(ListenerOptions {
                mode: ListenerMode::TcpOnly,
                listen_addr: SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
                enable_upnp_port_forwarding: false,
                ..Default::default()
            })
        } else {
            None
        };
        let connect = self.socks5_proxy_url.clone().map(|proxy_url| {
            librqbit::ConnectionOptions {
                proxy_url: Some(proxy_url),
                enable_tcp: true,
                peer_opts: None,
            }
        });
        let dl_bps = self.global_download_limit_bps.lock().ok().and_then(|g| *g);
        let ul_bps = self.global_upload_limit_bps.lock().ok().and_then(|g| *g);
        let opts = SessionOptions {
            dht,
            fastresume: false,
            persistence: None,
            listen,
            connect,
            cancellation_token: Some(self.shutdown.child_token()),
            ratelimits: LimitsConfig {
                upload_bps: to_nonzero_u32(ul_bps),
                download_bps: to_nonzero_u32(dl_bps),
            },
            peer_limit: Some(self.max_peers_per_torrent as usize),
            disable_local_service_discovery: disable_lsd,
            client_name_and_version: Some(format!("Zing/{}", env!("CARGO_PKG_VERSION"))),
            ..Default::default()
        };
        let sess = Session::new_with_opts(self.default_save_dir.clone(), opts)
            .await
            .map_err(|e| {
                CoreError::Internal(format!(
                    "failed to initialize ephemeral BitTorrent session: {e:#}"
                ))
            })?;
        *guard = Some(sess.clone());
        Ok(sess)
    }

    pub async fn session_for(&self, ephemeral: bool) -> Result<Arc<Session>, CoreError> {
        if ephemeral {
            self.ephemeral_session().await
        } else {
            Ok(self.session.clone())
        }
    }

    pub fn begin_preview(self: &Arc<Self>) -> TorrentPreviewGuard {
        TorrentPreviewGuard::acquire(self.clone())
    }

    pub fn active_preview_count(&self) -> usize {
        self.active_previews.load(Ordering::Acquire)
    }

    pub fn begin_ephemeral_preview(self: &Arc<Self>) -> EphemeralPreviewGuard {
        EphemeralPreviewGuard::acquire(self.clone())
    }

    pub fn active_ephemeral_preview_count(&self) -> usize {
        self.active_ephemeral_previews.load(Ordering::Acquire)
    }

    fn has_active_ephemeral_torrents_or_seeders(&self) -> bool {
        let has_handle = self
            .ephemeral_ids
            .lock()
            .map(|g| !g.is_empty())
            .unwrap_or(false);
        if has_handle {
            return true;
        }
        self.active_seeders
            .lock()
            .map(|g| g.values().any(|e| e.ephemeral_session))
            .unwrap_or(false)
    }

    /// Shuts down and clears the idle ephemeral `librqbit::Session` ONLY when zero ephemeral
    /// magnet previews AND zero active incognito torrents/seeders remain.
    pub async fn maybe_teardown_idle_ephemeral_session(&self) {
        if self.active_ephemeral_previews.load(Ordering::Acquire) != 0
            || self.has_active_ephemeral_torrents_or_seeders()
        {
            return;
        }
        let to_stop = {
            let mut guard = self.ephemeral_session.lock().await;
            if self.active_ephemeral_previews.load(Ordering::Acquire) != 0
                || self.has_active_ephemeral_torrents_or_seeders()
            {
                return;
            }
            guard.take()
        };
        if let Some(eph) = to_stop {
            let _ = tokio::time::timeout(Duration::from_millis(1500), eph.stop()).await;
        }
    }

    /// Returns the actual bound TCP/listen port (useful when `listen_port == None`).
    pub fn listen_port(&self) -> Option<u16> {
        self.session
            .announce_port()
            .or_else(|| self.session.listen_addr().map(|a| a.port()))
    }

    pub fn apply_rate_limits(&self, global_dl_bps: Option<u64>, global_ul_bps: Option<u64>) {
        if let Ok(mut g) = self.global_download_limit_bps.lock() {
            *g = global_dl_bps;
        }
        if let Ok(mut g) = self.global_upload_limit_bps.lock() {
            *g = global_ul_bps;
        }
        self.session
            .ratelimits
            .set_download_bps(to_nonzero_u32(global_dl_bps));
        self.session
            .ratelimits
            .set_upload_bps(to_nonzero_u32(global_ul_bps));
        if let Ok(guard) = self.ephemeral_session.try_lock()
            && let Some(ref eph) = *guard
        {
            eph.ratelimits
                .set_download_bps(to_nonzero_u32(global_dl_bps));
            eph.ratelimits.set_upload_bps(to_nonzero_u32(global_ul_bps));
        }
    }

    pub fn register_handle(
        &self,
        download_id: Uuid,
        handle: ManagedTorrentHandle,
        ephemeral_session: bool,
    ) {
        if let Ok(mut g) = self.handles.lock() {
            g.insert(download_id, handle);
        }
        if ephemeral_session && let Ok(mut eg) = self.ephemeral_ids.lock() {
            eg.insert(download_id);
        }
    }

    pub fn get_handle(&self, download_id: Uuid) -> Option<ManagedTorrentHandle> {
        self.handles
            .lock()
            .ok()
            .and_then(|g| g.get(&download_id).cloned())
    }

    pub fn unregister_handle(&self, download_id: Uuid) -> Option<ManagedTorrentHandle> {
        if let Ok(mut eg) = self.ephemeral_ids.lock() {
            eg.remove(&download_id);
        }
        self.handles.lock().ok().and_then(|mut g| g.remove(&download_id))
    }

    /// Returns another active/seeding `download_id` already managing `handle_id` if present.
    pub fn find_other_download_using_handle(&self, self_id: Uuid, handle_id: usize) -> Option<Uuid> {
        if let Ok(g) = self.handles.lock()
            && let Some((&other_id, _)) = g
                .iter()
                .find(|&(&did, h)| did != self_id && h.id() == handle_id)
        {
            return Some(other_id);
        }
        if let Ok(sg) = self.active_seeders.lock()
            && let Some((&other_id, _)) = sg
                .iter()
                .find(|&(&did, e)| did != self_id && e.handle.id() == handle_id)
        {
            return Some(other_id);
        }
        None
    }

    fn is_info_hash_still_referenced(&self, exclude_id: Uuid, hash: Id20) -> bool {
        if let Ok(g) = self.handles.lock()
            && g.iter().any(|(&did, h)| did != exclude_id && h.info_hash() == hash)
        {
            return true;
        }
        if let Ok(sg) = self.active_seeders.lock()
            && sg
                .iter()
                .any(|(&did, e)| did != exclude_id && e.handle.info_hash() == hash)
        {
            return true;
        }
        false
    }

    pub fn meta_file_path(&self, download_id: Uuid) -> PathBuf {
        self.meta_dir.join(format!("{download_id}.torrent"))
    }

    pub fn save_torrent_meta_file(
        &self,
        download_id: Uuid,
        torrent_bytes: &[u8],
    ) -> Result<PathBuf, CoreError> {
        let path = self.meta_file_path(download_id);
        let ext = to_windows_extended_path(&path);
        if let Some(parent) = ext.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&ext, torrent_bytes)?;
        Ok(path)
    }

    pub fn load_torrent_meta_file(&self, download_id: Uuid) -> Option<Vec<u8>> {
        let path = self.meta_file_path(download_id);
        std::fs::read(to_windows_extended_path(&path)).ok()
    }

    pub fn delete_torrent_meta_file(&self, download_id: Uuid) {
        let path = self.meta_file_path(download_id);
        let _ = std::fs::remove_file(to_windows_extended_path(&path));
    }

    pub fn active_seeder_count(&self) -> usize {
        self.active_seeders.lock().map(|g| g.len()).unwrap_or(0)
    }

    pub fn active_seeder_telemetry(&self, download_id: Uuid) -> Option<Arc<ActiveTelemetry>> {
        self.active_seeders
            .lock()
            .ok()
            .and_then(|g| g.get(&download_id).map(|e| e.telemetry.clone()))
    }

    pub fn is_seeding(&self, download_id: Uuid) -> bool {
        self.active_seeders
            .lock()
            .map(|g| g.contains_key(&download_id))
            .unwrap_or(false)
    }

    /// Registers a completed torrent as actively seeding and spawns the single `SeedingMonitor`
    /// loop if one is not already running.
    pub fn register_seeder(
        self: &Arc<Self>,
        entry: ActiveSeederEntry,
        db: StateDb,
        active_telemetry: Arc<Mutex<HashMap<Uuid, Arc<ActiveTelemetry>>>>,
        events_tx: broadcast::Sender<ServerEvent>,
    ) {
        let id = entry.download_id;
        entry.telemetry.is_torrent.store(true, Ordering::Relaxed);
        entry.telemetry.seeding.store(true, Ordering::Relaxed);
        entry.telemetry.speed_bps.store(0, Ordering::Relaxed);
        if let Ok(mut at) = active_telemetry.lock() {
            at.insert(id, entry.telemetry.clone());
        }
        if let Ok(mut g) = self.active_seeders.lock() {
            g.insert(id, entry);
            self.ensure_seeding_monitor(db, active_telemetry, events_tx);
        }
        self.seeding_wake.notify_one();
    }

    fn ensure_seeding_monitor(
        self: &Arc<Self>,
        db: StateDb,
        active_telemetry: Arc<Mutex<HashMap<Uuid, Arc<ActiveTelemetry>>>>,
        events_tx: broadcast::Sender<ServerEvent>,
    ) {
        if self
            .seeding_monitor_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let runtime = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = runtime.session.cancellation_token().cancelled() => {
                        runtime.seeding_monitor_running.store(false, Ordering::Release);
                        break;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                    _ = runtime.seeding_wake.notified() => {}
                }

                let snapshot: Vec<ActiveSeederEntry> = {
                    let Ok(g) = runtime.active_seeders.lock() else {
                        runtime.seeding_monitor_running.store(false, Ordering::Release);
                        break;
                    };
                    if g.is_empty() {
                        runtime.seeding_monitor_running.store(false, Ordering::Release);
                        break;
                    }
                    g.values().cloned().collect()
                };

                let mut to_stop = Vec::new();
                for entry in snapshot {
                    let stats = entry.handle.stats();
                    let session_uploaded = stats.uploaded_bytes;
                    let total_uploaded = entry.base_uploaded_bytes.saturating_add(session_uploaded);
                    let total_elapsed_ms = entry
                        .base_elapsed_ms
                        .saturating_add(entry.started_at.elapsed().as_millis() as i64);

                    let (up_bps, peers, seeds) = if let Some(ref live) = stats.live {
                        let ps = &live.snapshot.peer_stats;
                        (
                            live.upload_speed.as_bytes(),
                            ps.live,
                            ps.live_seeders,
                        )
                    } else {
                        (0, 0, 0)
                    };

                    entry
                        .telemetry
                        .upload_bps
                        .store(up_bps, Ordering::Relaxed);
                    entry
                        .telemetry
                        .uploaded_bytes
                        .store(total_uploaded, Ordering::Relaxed);
                    entry.telemetry.peers.store(peers, Ordering::Relaxed);
                    entry.telemetry.seeds.store(seeds, Ordering::Relaxed);
                    entry.telemetry.seeding.store(true, Ordering::Relaxed);
                    entry
                        .telemetry
                        .active_connections
                        .store(peers, Ordering::Relaxed);

                    let should_stop = should_stop_seeding(
                        &entry.policy,
                        entry.selected_bytes,
                        total_uploaded,
                        total_elapsed_ms,
                    );

                    if should_stop {
                        to_stop.push((entry, total_uploaded, total_elapsed_ms));
                    }
                }

                for (entry, total_uploaded, total_elapsed_ms) in to_stop {
                    let _ = runtime
                        .finish_seeder_stop(
                            entry,
                            total_uploaded,
                            total_elapsed_ms,
                            &db,
                            &active_telemetry,
                            &events_tx,
                        )
                        .await;
                }

                let should_exit = match runtime.active_seeders.lock() {
                    Ok(g) => {
                        if g.is_empty() {
                            runtime.seeding_monitor_running.store(false, Ordering::Release);
                            true
                        } else {
                            false
                        }
                    }
                    Err(_) => {
                        runtime.seeding_monitor_running.store(false, Ordering::Release);
                        true
                    }
                };
                if should_exit {
                    break;
                }
            }
        });
    }

    async fn finish_seeder_stop(
        &self,
        entry: ActiveSeederEntry,
        total_uploaded: u64,
        total_elapsed_ms: i64,
        db: &StateDb,
        active_telemetry: &Mutex<HashMap<Uuid, Arc<ActiveTelemetry>>>,
        events_tx: &broadcast::Sender<ServerEvent>,
    ) -> Result<(), CoreError> {
        let id = entry.download_id;
        if let Ok(mut g) = self.active_seeders.lock() {
            g.remove(&id);
        }
        if let Ok(mut at) = active_telemetry.lock() {
            at.remove(&id);
        }
        entry.telemetry.seeding.store(false, Ordering::Relaxed);
        entry.telemetry.upload_bps.store(0, Ordering::Relaxed);
        entry.telemetry.peers.store(0, Ordering::Relaxed);
        entry.telemetry.seeds.store(0, Ordering::Relaxed);

        let target_session = if entry.ephemeral_session {
            self.ephemeral_session
                .lock()
                .await
                .clone()
                .unwrap_or_else(|| self.session.clone())
        } else {
            self.session.clone()
        };
        let _ = target_session.pause(&entry.handle).await;
        let _ = db
            .update_torrent_seeding_state_async(
                id,
                false,
                total_uploaded,
                total_elapsed_ms,
                None,
            )
            .await;

        if entry.ephemeral_session {
            let _ = self
                .forget_and_purge_torrent(id, Some(&entry.info_hash), false)
                .await;
        }

        if let Ok(Some(rec)) = db.load_download_async(id).await {
            emit_state_changed(events_tx, id, rec.summary.state, &rec.summary);
        }
        Ok(())
    }

    /// Stops seeding for a single `download_id`, pausing its handle and checkpointing SQLite.
    pub async fn stop_seeding(
        &self,
        download_id: Uuid,
        db: &StateDb,
        active_telemetry: &Mutex<HashMap<Uuid, Arc<ActiveTelemetry>>>,
        events_tx: &broadcast::Sender<ServerEvent>,
    ) -> Result<bool, CoreError> {
        let entry = self
            .active_seeders
            .lock()
            .ok()
            .and_then(|mut g| g.remove(&download_id));
        let Some(entry) = entry else {
            return Ok(false);
        };
        let stats = entry.handle.stats();
        let total_uploaded = entry.base_uploaded_bytes.saturating_add(stats.uploaded_bytes);
        let total_elapsed_ms = entry
            .base_elapsed_ms
            .saturating_add(entry.started_at.elapsed().as_millis() as i64);
        self.finish_seeder_stop(
            entry,
            total_uploaded,
            total_elapsed_ms,
            db,
            active_telemetry,
            events_tx,
        )
        .await?;
        Ok(true)
    }

    /// Pauses all active seeders in a specific queue (used when a schedule window ends).
    pub async fn pause_seeders_in_queue(
        &self,
        queue_id: &str,
        db: &StateDb,
        active_telemetry: &Mutex<HashMap<Uuid, Arc<ActiveTelemetry>>>,
        events_tx: &broadcast::Sender<ServerEvent>,
    ) {
        let ids: Vec<Uuid> = self
            .active_seeders
            .lock()
            .map(|g| {
                g.values()
                    .filter(|e| e.queue_id == queue_id)
                    .map(|e| e.download_id)
                    .collect()
            })
            .unwrap_or_default();
        for id in ids {
            let _ = self
                .stop_seeding(id, db, active_telemetry, events_tx)
                .await;
        }
    }

    /// Pauses all active seeders and checkpoints their uploaded byte counters to SQLite.
    pub async fn pause_all_seeders(
        &self,
        db: &StateDb,
        active_telemetry: &Mutex<HashMap<Uuid, Arc<ActiveTelemetry>>>,
        events_tx: &broadcast::Sender<ServerEvent>,
    ) {
        let entries: Vec<ActiveSeederEntry> = self
            .active_seeders
            .lock()
            .map(|mut g| g.drain().map(|(_, v)| v).collect())
            .unwrap_or_default();
        for entry in entries {
            let stats = entry.handle.stats();
            let total_uploaded = entry.base_uploaded_bytes.saturating_add(stats.uploaded_bytes);
            let total_elapsed_ms = entry
                .base_elapsed_ms
                .saturating_add(entry.started_at.elapsed().as_millis() as i64);
            let _ = self
                .finish_seeder_stop(
                    entry,
                    total_uploaded,
                    total_elapsed_ms,
                    db,
                    active_telemetry,
                    events_tx,
                )
                .await;
        }
    }

    /// Forgets a torrent from `librqbit` (optionally deleting payload files) and purges
    /// its `<download_id>.torrent` and `<info_hash>.bitv`/`.torrent` persistence artifacts.
    pub async fn forget_and_purge_torrent(
        &self,
        download_id: Uuid,
        info_hash_hex: Option<&str>,
        delete_files: bool,
    ) -> Result<(), CoreError> {
        if let Ok(mut g) = self.active_seeders.lock() {
            g.remove(&download_id);
        }
        let is_ephemeral = self
            .ephemeral_ids
            .lock()
            .map(|g| g.contains(&download_id))
            .unwrap_or(false);
        let handle = self.unregister_handle(download_id);
        self.delete_torrent_meta_file(download_id);

        let mut resolved_hash: Option<Id20> = info_hash_hex
            .filter(|h| !h.eq_ignore_ascii_case("ephemeral"))
            .and_then(|h| h.parse::<Id20>().ok());

        let target_session = if is_ephemeral {
            self.ephemeral_session.lock().await.as_ref().cloned()
        } else {
            Some(self.session.clone())
        };

        if let Some(h) = handle {
            let hash = h.info_hash();
            resolved_hash = Some(hash);
            if !self.is_info_hash_still_referenced(download_id, hash)
                && let Some(sess) = target_session
            {
                let _ = sess.delete(TorrentIdOrHash::Id(h.id()), delete_files).await;
            }
        } else if let Some(hash) = resolved_hash
            && !self.is_info_hash_still_referenced(download_id, hash)
            && let Some(sess) = target_session
            && sess.get(TorrentIdOrHash::Hash(hash)).is_some()
        {
            let _ = sess.delete(TorrentIdOrHash::Hash(hash), delete_files).await;
        }

        if !is_ephemeral
            && let Some(hash) = resolved_hash
            && !self.is_info_hash_still_referenced(download_id, hash)
            && self.session.get(TorrentIdOrHash::Hash(hash)).is_none()
        {
            let bitv_file = self.session_dir.join(format!("{hash:?}.bitv"));
            let torrent_file = self.session_dir.join(format!("{hash:?}.torrent"));
            let _ = std::fs::remove_file(to_windows_extended_path(&bitv_file));
            let _ = std::fs::remove_file(to_windows_extended_path(&torrent_file));
        }

        if is_ephemeral {
            self.maybe_teardown_idle_ephemeral_session().await;
        }

        Ok(())
    }

    /// Checkpoints all seeders, purges any ephemeral handles/bitv files, and stops `librqbit::Session`
    /// within a `3000 ms` timeout.
    pub async fn shutdown(
        &self,
        db: &StateDb,
        active_telemetry: &Mutex<HashMap<Uuid, Arc<ActiveTelemetry>>>,
        events_tx: &broadcast::Sender<ServerEvent>,
    ) {
        self.pause_all_seeders(db, active_telemetry, events_tx).await;

        let eph_ids: Vec<Uuid> = self
            .ephemeral_ids
            .lock()
            .map(|g| g.iter().copied().collect())
            .unwrap_or_default();
        for id in eph_ids {
            let _ = self.forget_and_purge_torrent(id, None, false).await;
        }

        if let Some(eph) = self.ephemeral_session.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_millis(1500), eph.stop()).await;
        }
        let _ = tokio::time::timeout(Duration::from_millis(3000), self.session.stop()).await;
    }
}

/// RAII guard for any in-flight magnet preview so idle `TorrentRuntime` teardown never drops
/// `librqbit::Session` underneath an active `resolve_magnet_bytes` call.
pub struct TorrentPreviewGuard {
    runtime: Arc<TorrentRuntime>,
}

impl TorrentPreviewGuard {
    pub fn acquire(runtime: Arc<TorrentRuntime>) -> Self {
        runtime.active_previews.fetch_add(1, Ordering::AcqRel);
        Self { runtime }
    }
}

impl Drop for TorrentPreviewGuard {
    fn drop(&mut self) {
        self.runtime.active_previews.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Race-safe RAII guard for concurrent ephemeral magnet previews.
///
/// Guarantees `active_ephemeral_previews` decrements strictly once:
/// - `async fn finish(mut self)` disarms the Drop fallback, decrements once, and `.await`s
///   `maybe_teardown_idle_ephemeral_session()` when `prev == 1`.
/// - `impl Drop` ONLY runs on cancellation/panic/early return (`!self.disarmed`), decrementing
///   once and spawning async teardown via `Handle::try_current()`.
pub struct EphemeralPreviewGuard {
    runtime: Arc<TorrentRuntime>,
    disarmed: bool,
}

impl EphemeralPreviewGuard {
    pub fn acquire(runtime: Arc<TorrentRuntime>) -> Self {
        runtime
            .active_ephemeral_previews
            .fetch_add(1, Ordering::AcqRel);
        Self {
            runtime,
            disarmed: false,
        }
    }

    pub async fn finish(mut self) {
        self.disarmed = true;
        let prev = self
            .runtime
            .active_ephemeral_previews
            .fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            self.runtime.maybe_teardown_idle_ephemeral_session().await;
        }
    }
}

impl Drop for EphemeralPreviewGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            self.disarmed = true;
            let prev = self
                .runtime
                .active_ephemeral_previews
                .fetch_sub(1, Ordering::AcqRel);
            if prev == 1
                && let Ok(h) = tokio::runtime::Handle::try_current()
            {
                let rt = self.runtime.clone();
                h.spawn(async move {
                    rt.maybe_teardown_idle_ephemeral_session().await;
                });
            }
        }
    }
}

/// Evaluates whether a seeding torrent has reached its configured ratio or duration limit.
pub(crate) fn should_stop_seeding(
    policy: &SeedingPolicy,
    selected_bytes: u64,
    total_uploaded: u64,
    total_elapsed_ms: i64,
) -> bool {
    match policy.mode {
        SeedingMode::StopAt100 => true,
        SeedingMode::SeedUntilRatio => {
            if policy.ratio_limit_percent == 0 {
                true
            } else if selected_bytes > 0 {
                u128::from(total_uploaded) * 100
                    >= u128::from(selected_bytes) * u128::from(policy.ratio_limit_percent)
            } else {
                total_uploaded > 0
            }
        }
        SeedingMode::SeedUntilTime => {
            total_elapsed_ms >= (policy.time_limit_secs as i64).saturating_mul(1000)
        }
        SeedingMode::Unlimited => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p1_5_seed_until_time_runs_for_full_duration_after_download() {
        let policy = SeedingPolicy {
            mode: SeedingMode::SeedUntilTime,
            ratio_limit_percent: 100,
            time_limit_secs: 3600,
        };
        // Even after a 1-hour download, seeding starts with 0 seeding elapsed ms!
        assert!(!should_stop_seeding(&policy, 1_000_000, 0, 0));
        assert!(!should_stop_seeding(&policy, 1_000_000, 0, 3_599_999));
        assert!(should_stop_seeding(&policy, 1_000_000, 0, 3_600_000));
    }

    #[test]
    fn proxied_session_flags_disable_dht_listen_and_lsd() {
        assert_eq!(
            compute_proxied_session_flags(true, true, Some("socks5h://127.0.0.1:1080")),
            (false, false, true)
        );
        assert_eq!(
            compute_proxied_session_flags(true, true, None),
            (true, true, false)
        );
        assert_eq!(
            compute_proxied_session_flags(false, false, None),
            (false, true, true)
        );
    }

    #[test]
    fn sanitize_magnet_strips_udp_trackers_and_fails_closed_without_http() {
        let mixed = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Sample&tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce&tr=https%3A%2F%2Ftracker.example.com%2Fannounce";
        let (clean, trackers) =
            sanitize_magnet_for_socks5_proxy(mixed).expect("https tracker should succeed");
        assert!(clean.contains("xt=urn:btih:0123456789abcdef0123456789abcdef01234567"));
        assert!(!clean.contains("opentrackr"));
        assert_eq!(
            trackers,
            vec!["https://tracker.example.com/announce".to_string()]
        );

        let udp_only = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce";
        let err = sanitize_magnet_for_socks5_proxy(udp_only).expect_err("udp-only must fail");
        assert!(matches!(err, CoreError::Proxy(_)));

        let trackerless = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";
        let err = sanitize_magnet_for_socks5_proxy(trackerless).expect_err("trackerless must fail");
        assert!(matches!(err, CoreError::Proxy(_)));
    }

    #[test]
    fn sanitize_torrent_bytes_strips_udp_and_preserves_info_hash() {
        let bstr = |s: &str| format!("{}:{s}", s.len());
        let udp_tr = "udp://tracker.opentrackr.org:1337/announce";
        let http_tr = "http://tracker.example.org/announce";
        let info_dict = "d6:lengthi100e4:name4:test12:piece lengthi16384e6:pieces20:12345678901234567890e";
        let raw_torrent = format!(
            "d8:announce{}13:announce-listll{}el{}ee4:info{}e",
            bstr(udp_tr),
            bstr(udp_tr),
            bstr(http_tr),
            info_dict
        );
        let orig_bytes = Bytes::from(raw_torrent.into_bytes());
        let orig_parsed = torrent_from_bytes(&orig_bytes).expect("orig parses");

        let (sanitized, trackers) =
            sanitize_torrent_bytes_for_socks5_proxy(&orig_bytes, &[]).expect("http tracker kept");
        let sanitized_parsed = torrent_from_bytes(&sanitized).expect("sanitized parses");
        assert_eq!(sanitized_parsed.info_hash, orig_parsed.info_hash);
        assert_eq!(sanitized_parsed.iter_announce().count(), 0);
        assert_eq!(trackers, vec![http_tr.to_string()]);

        let udp_only = format!("d8:announce{}4:info{}e", bstr(udp_tr), info_dict);
        let err = sanitize_torrent_bytes_for_socks5_proxy(&Bytes::from(udp_only.into_bytes()), &[])
            .expect_err("udp-only torrent must fail");
        assert!(matches!(err, CoreError::Proxy(_)));
    }

    #[tokio::test]
    async fn torrent_runtime_socks5_disables_dht_upnp_and_rejects_mismatched_proxy() {
        let tmp = std::env::temp_dir().join(format!("zing_socks5_rt_{}", Uuid::now_v7()));
        let save_dir = tmp.join("dl");
        std::fs::create_dir_all(&save_dir).expect("create save_dir");
        let settings = TorrentSettings {
            enable_dht: true,
            enable_upnp: true,
            ..TorrentSettings::default()
        };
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
        let shutdown = CancellationToken::new();
        let rt = TorrentRuntime::new(
            &tmp,
            save_dir.clone(),
            &settings,
            None,
            Some(&proxy),
            shutdown.clone(),
        )
        .await
        .expect("init socks5 runtime");

        assert!(!rt.dht_enabled);
        assert!(!rt.upnp_enabled);
        assert_eq!(rt.socks5_proxy_url(), Some("socks5h://127.0.0.1:1080"));
        assert!(!rt.dht_dir.exists(), "dht dir must not be created under socks5");

        let mismatch = verify_runtime_proxy_matches(Some("socks5h://127.0.0.1:9050"), &rt);
        assert!(matches!(mismatch, Err(CoreError::Proxy(_))));
        let direct_mismatch = verify_runtime_proxy_matches(None, &rt);
        assert!(matches!(direct_mismatch, Err(CoreError::Proxy(_))));
        assert!(verify_runtime_proxy_matches(Some("socks5h://127.0.0.1:1080"), &rt).is_ok());

        shutdown.cancel();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn seeding_monitor_clears_running_flag_atomically_with_empty_check() {
        let tmp = std::env::temp_dir().join(format!("zing_seeding_mon_{}", Uuid::now_v7()));
        let save_dir = tmp.join("downloads");
        std::fs::create_dir_all(&save_dir).expect("mkdir");
        let settings = TorrentSettings::default();
        let shutdown = CancellationToken::new();
        let rt = TorrentRuntime::new(
            &tmp,
            save_dir.clone(),
            &settings,
            None,
            None,
            shutdown.clone(),
        )
        .await
        .expect("init runtime");
        let db = StateDb::open_with_save_dir(&tmp.join("state.db"), &save_dir).expect("open db");
        let telemetry = Arc::new(Mutex::new(HashMap::new()));
        let (events_tx, _) = broadcast::channel(16);

        // When active_seeders is empty, ensure_seeding_monitor starts and cleanly clears
        // seeding_monitor_running under the active_seeders lock before exiting.
        for _ in 0..20 {
            {
                let _g = rt.active_seeders.lock().expect("lock");
                rt.ensure_seeding_monitor(db.clone(), telemetry.clone(), events_tx.clone());
            }
            rt.seeding_wake.notify_one();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Wait for final monitor exit.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while rt.seeding_monitor_running.load(Ordering::Acquire)
            && std::time::Instant::now() < deadline
        {
            rt.seeding_wake.notify_one();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!rt.seeding_monitor_running.load(Ordering::Acquire));

        shutdown.cancel();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn preview_guard_tracks_active_previews_until_drop() {
        let tmp = std::env::temp_dir().join(format!("zing_preview_guard_{}", Uuid::now_v7()));
        let save_dir = tmp.join("downloads");
        std::fs::create_dir_all(&save_dir).expect("mkdir");
        let shutdown = CancellationToken::new();
        let rt = TorrentRuntime::new(
            &tmp,
            save_dir,
            &TorrentSettings::default(),
            None,
            None,
            shutdown.clone(),
        )
        .await
        .expect("init runtime");

        assert_eq!(rt.active_preview_count(), 0);
        {
            let _guard = rt.begin_preview();
            assert_eq!(rt.active_preview_count(), 1);
            {
                let _nested = rt.begin_preview();
                assert_eq!(rt.active_preview_count(), 2);
            }
            assert_eq!(rt.active_preview_count(), 1);
        }
        assert_eq!(rt.active_preview_count(), 0);

        shutdown.cancel();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn update_active_seeder_policy_returns_false_when_not_seeding() {
        let tmp = std::env::temp_dir().join(format!("zing_seeder_pol_{}", Uuid::now_v7()));
        let save_dir = tmp.join("downloads");
        std::fs::create_dir_all(&save_dir).expect("mkdir");
        let shutdown = CancellationToken::new();
        let rt = TorrentRuntime::new(
            &tmp,
            save_dir,
            &TorrentSettings::default(),
            None,
            None,
            shutdown.clone(),
        )
        .await
        .expect("init runtime");

        let updated = rt.update_active_seeder_policy(
            Uuid::now_v7(),
            SeedingPolicy {
                mode: zing_ipc::SeedingMode::SeedUntilRatio,
                ratio_limit_percent: 250,
                time_limit_secs: 7200,
            },
        );
        assert!(!updated);

        shutdown.cancel();
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
