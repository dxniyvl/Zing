use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use bytes::Bytes;
use http::{HeaderMap, Method};
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, CloneToOwned, Magnet, torrent_from_bytes,
};
use reqwest::Client;
use uuid::Uuid;
use zing_ipc::{CookieSpec, ProxyConfig, TorrentFileInfo, TorrentPreview};

use crate::error::CoreError;
use crate::net::probe::{apply_request_headers, send_http_with_auth};
use crate::net::proxy::build_http_client_with_proxy_and_roots;
use crate::storage::db::StateDb;
use crate::storage::file::{free_disk_space_bytes, to_windows_extended_path};
use crate::storage::vault::CredentialVault;
use crate::torrent::is_magnet_uri;
use crate::torrent::runtime::TorrentRuntime;
use crate::torrent::sanitize::validate_torrent_manifest_paths;

pub const MAX_TORRENT_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_PREVIEW_TOTAL_BYTES: usize = 64 * 1024 * 1024;
const PREVIEW_TTL: Duration = Duration::from_secs(5 * 60);
const MAX_PREVIEW_ENTRIES: usize = 64;
const MAGNET_METADATA_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Clone)]
pub struct PreviewCacheEntry {
    pub info_hash: String,
    pub torrent_bytes: Bytes,
    pub magnet_uri: Option<String>,
    pub trackers: Vec<String>,
    pub created_at: Instant,
}

#[derive(Default)]
struct PreviewCacheState {
    entries: HashMap<String, PreviewCacheEntry>,
    total_bytes: usize,
}

impl PreviewCacheState {
    fn purge_expired(&mut self, now: Instant) {
        self.entries.retain(|_, v| {
            let keep = now.duration_since(v.created_at) < PREVIEW_TTL;
            if !keep {
                self.total_bytes = self.total_bytes.saturating_sub(v.torrent_bytes.len());
            }
            keep
        });
    }
}

/// Bounded TTL cache holding recently previewed `.torrent` metadata bytes so `download.add`
/// does not re-fetch HTTP `.torrent` files or re-resolve BEP-9 magnet metadata.
#[derive(Default)]
pub struct PreviewCache {
    state: Mutex<PreviewCacheState>,
}

impl std::fmt::Debug for PreviewCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreviewCache").finish()
    }
}

impl PreviewCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn total_bytes(&self) -> usize {
        self.state.lock().map(|g| g.total_bytes).unwrap_or(0)
    }

    pub fn len(&self) -> usize {
        self.state.lock().map(|g| g.entries.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn insert(&self, token: String, entry: PreviewCacheEntry) {
        let entry_len = entry.torrent_bytes.len();
        if entry_len > MAX_PREVIEW_TOTAL_BYTES {
            return;
        }
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let now = Instant::now();
        state.purge_expired(now);
        if let Some(prev) = state.entries.remove(&token) {
            state.total_bytes = state.total_bytes.saturating_sub(prev.torrent_bytes.len());
        }
        while state.entries.len() >= MAX_PREVIEW_ENTRIES
            || state.total_bytes.saturating_add(entry_len) > MAX_PREVIEW_TOTAL_BYTES
        {
            let Some(oldest) = state
                .entries
                .iter()
                .min_by_key(|(_, v)| v.created_at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = state.entries.remove(&oldest) {
                state.total_bytes = state
                    .total_bytes
                    .saturating_sub(removed.torrent_bytes.len());
            }
        }
        state.total_bytes = state.total_bytes.saturating_add(entry_len);
        state.entries.insert(token, entry);
    }

    pub fn get(&self, token: &str) -> Option<PreviewCacheEntry> {
        let mut state = self.state.lock().ok()?;
        let now = Instant::now();
        state.purge_expired(now);
        state.entries.get(token).cloned()
    }
}

/// Downloads `.torrent` bytes from an `http://` or `https://` URL up to `MAX_TORRENT_BYTES`.
pub async fn fetch_torrent_bytes_from_url(
    url_str: &str,
    headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    proxy: Option<&ProxyConfig>,
    shared_client: &Client,
    vault: Option<&CredentialVault>,
    extra_ca_der: &[Vec<u8>],
) -> Result<Bytes, CoreError> {
    let parsed_url = url::Url::parse(url_str)
        .map_err(|e| CoreError::TorrentMetadata(format!("invalid .torrent URL: {e}")))?;
    if !matches!(parsed_url.scheme(), "http" | "https") {
        return Err(CoreError::TorrentMetadata(format!(
            "unsupported .torrent URL scheme '{}'",
            parsed_url.scheme()
        )));
    }

    let client = match proxy {
        Some(p) => {
            let ca_refs: Vec<&[u8]> = extra_ca_der.iter().map(Vec::as_slice).collect();
            build_http_client_with_proxy_and_roots(Some(p), &ca_refs)?
        }
        None => shared_client.clone(),
    };

    let req_headers = apply_request_headers(HeaderMap::new(), headers, cookies, &parsed_url);
    let resp = send_http_with_auth(&client, Method::GET, &parsed_url, req_headers, proxy, vault)
        .await
        .map_err(|e| CoreError::TorrentMetadata(format!("failed to fetch .torrent: {e}")))?;

    if !resp.status().is_success() {
        return Err(CoreError::TorrentMetadata(format!(
            "HTTP {} fetching .torrent metadata",
            resp.status().as_u16()
        )));
    }

    if let Some(len) = resp.content_length()
        && len > MAX_TORRENT_BYTES as u64
    {
        return Err(CoreError::TorrentMetadata(format!(
            ".torrent file exceeds maximum allowed size ({MAX_TORRENT_BYTES} bytes)"
        )));
    }

    use futures_util::StreamExt as _;
    let mut buf = Vec::with_capacity(
        resp.content_length()
            .map(|n| (n as usize).min(MAX_TORRENT_BYTES))
            .unwrap_or(64 * 1024),
    );
    let mut stream = resp.bytes_stream();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|e| {
            CoreError::TorrentMetadata(format!("failed reading .torrent body: {e}"))
        })?;
        if buf.len().saturating_add(chunk.len()) > MAX_TORRENT_BYTES {
            return Err(CoreError::TorrentMetadata(format!(
                ".torrent file exceeds maximum allowed size ({MAX_TORRENT_BYTES} bytes)"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(buf))
}

/// Resolves BEP-9 magnet metadata via `TorrentRuntime` using `list_only: true` and a 45s timeout.
///
/// Non-ephemeral previews reuse the primary `runtime.session()` (verified disk-free when
/// `list_only: true` because `librqbit` returns `ListOnly` before `storage_factory` / `persistence`),
/// whereas ephemeral previews use the isolated `ephemeral_session()` with a race-safe guard.
pub async fn resolve_magnet_bytes(
    runtime: &Arc<TorrentRuntime>,
    magnet_uri: &str,
    ephemeral: bool,
) -> Result<(Bytes, Vec<String>), CoreError> {
    let parsed_magnet = Magnet::parse(magnet_uri)
        .map_err(|e| CoreError::TorrentMetadata(format!("invalid magnet URI: {e:#}")))?;
    if parsed_magnet.as_id20().is_none() {
        return Err(CoreError::TorrentMetadata(
            "magnet URI missing BitTorrent v1 infohash (urn:btih)".to_string(),
        ));
    }

    let (effective_magnet, extra_trackers) = if runtime.socks5_proxy_url().is_some() {
        crate::torrent::runtime::sanitize_magnet_for_socks5_proxy(magnet_uri)?
    } else {
        (magnet_uri.to_string(), parsed_magnet.trackers.clone())
    };
    let opts = AddTorrentOptions {
        list_only: true,
        paused: false,
        ..Default::default()
    };

    let _preview_guard = runtime.begin_preview();
    let (session, eph_guard) = if ephemeral {
        let guard = runtime.begin_ephemeral_preview();
        let sess = runtime.ephemeral_session().await?;
        (sess, Some(guard))
    } else {
        (runtime.session().clone(), None)
    };

    let add_fut = session.add_torrent(AddTorrent::from_url(&effective_magnet), Some(opts));
    let timeout_res = tokio::time::timeout(MAGNET_METADATA_TIMEOUT, add_fut).await;
    if let Some(guard) = eph_guard {
        guard.finish().await;
    }

    let res = timeout_res
        .map_err(|_| {
            CoreError::TorrentMetadata(
                "magnet metadata resolution timed out after 45s".to_string(),
            )
        })?
        .map_err(|e| {
            CoreError::TorrentMetadata(format!("failed to resolve magnet metadata: {e:#}"))
        })?;

    match res {
        AddTorrentResponse::ListOnly(list) => Ok((list.torrent_bytes, extra_trackers)),
        _ => Err(CoreError::TorrentMetadata(
            "unexpected non-list response while resolving magnet".to_string(),
        )),
    }
}

/// Parses `.torrent` bytes into a validated `TorrentPreview`, caching the bytes under `preview_token`.
pub async fn build_preview_from_bytes(
    torrent_bytes: Bytes,
    save_dir: &Path,
    db: &StateDb,
    cache: &PreviewCache,
    magnet_uri: Option<String>,
    extra_trackers: Vec<String>,
) -> Result<TorrentPreview, CoreError> {
    if torrent_bytes.len() > MAX_TORRENT_BYTES {
        return Err(CoreError::TorrentMetadata(format!(
            ".torrent file exceeds maximum allowed size ({MAX_TORRENT_BYTES} bytes)"
        )));
    }

    let parsed = torrent_from_bytes(&torrent_bytes)
        .map_err(|e| CoreError::TorrentMetadata(format!("invalid .torrent bencode: {e:#}")))?;
    let info_hash = parsed.info_hash.as_string();

    let mut trackers = Vec::new();
    let mut seen_trackers = HashSet::new();
    for raw in parsed.iter_announce() {
        if let Ok(s) = std::str::from_utf8(raw.as_ref()) {
            let trimmed = s.trim();
            if !trimmed.is_empty() && seen_trackers.insert(trimmed.to_string()) {
                trackers.push(trimmed.to_string());
            }
        }
    }
    for t in extra_trackers {
        let trimmed = t.trim();
        if !trimmed.is_empty() && seen_trackers.insert(trimmed.to_string()) {
            trackers.push(trimmed.to_string());
        }
    }

    let owned_info = parsed.info.data.clone_to_owned(Some(&torrent_bytes));
    let validated = owned_info
        .validate()
        .map_err(|e| CoreError::TorrentMetadata(format!("invalid torrent metadata: {e:#}")))?;

    let lengths = validated.lengths();
    let total_bytes = lengths.total_length();
    let piece_length = u64::from(lengths.default_piece_length());
    let piece_count = lengths.total_pieces();
    let private_torrent = validated.info().private;

    let mut files = Vec::new();
    let mut rel_paths = Vec::new();
    for (idx, fd) in validated.iter_file_details().enumerate() {
        let rel = fd
            .filename
            .to_vec()
            .join("/");
        rel_paths.push(rel.clone());
        files.push(TorrentFileInfo {
            index: idx as u32,
            path: rel,
            size_bytes: fd.len,
            downloaded_bytes: 0,
            selected: true,
            priority: 1,
        });
    }

    let name = validated
        .name()
        .map(|n| n.into_owned())
        .filter(|n| !n.trim().is_empty())
        .or_else(|| files.first().map(|f| f.path.clone()))
        .unwrap_or_else(|| info_hash.clone());

    validate_torrent_manifest_paths(Some(&name), &rel_paths)?;

    let preview_token = Uuid::now_v7().to_string();
    cache.insert(
        preview_token.clone(),
        PreviewCacheEntry {
            info_hash: info_hash.clone(),
            torrent_bytes,
            magnet_uri,
            trackers: trackers.clone(),
            created_at: Instant::now(),
        },
    );

    let disk_free_bytes = free_disk_space_bytes(&to_windows_extended_path(save_dir));
    let duplicate_of_id = db.find_duplicate_torrent_by_info_hash_async(&info_hash).await?;

    Ok(TorrentPreview {
        info_hash,
        name,
        total_bytes,
        selected_bytes: total_bytes,
        piece_length,
        piece_count,
        private_torrent,
        trackers,
        files,
        disk_free_bytes,
        duplicate_of_id,
        preview_token,
    })
}

/// Decodes a base64 `.torrent` payload enforcing the `32 MiB` decoded limit.
pub fn decode_torrent_base64(raw_b64: &str) -> Result<Bytes, CoreError> {
    let trimmed = raw_b64.trim();
    if trimmed.is_empty() {
        return Err(CoreError::TorrentMetadata(
            "torrent_base64 payload is empty".to_string(),
        ));
    }
    // Base64 expands 3 bytes into 4 chars.
    if trimmed.len() > (MAX_TORRENT_BYTES * 4) / 3 + 16 {
        return Err(CoreError::TorrentMetadata(format!(
            ".torrent payload exceeds maximum allowed size ({MAX_TORRENT_BYTES} bytes)"
        )));
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .map_err(|e| CoreError::TorrentMetadata(format!("invalid torrent_base64: {e}")))?;
    if decoded.len() > MAX_TORRENT_BYTES {
        return Err(CoreError::TorrentMetadata(format!(
            ".torrent payload exceeds maximum allowed size ({MAX_TORRENT_BYTES} bytes)"
        )));
    }
    Ok(Bytes::from(decoded))
}

/// High-level entry point for `torrent.preview`.
#[allow(clippy::too_many_arguments)]
pub async fn preview_torrent(
    input: Option<&str>,
    torrent_base64: Option<&str>,
    headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    proxy: Option<&ProxyConfig>,
    save_dir: &Path,
    db: &StateDb,
    cache: &PreviewCache,
    shared_client: &Client,
    vault: Option<&CredentialVault>,
    extra_ca_der: &[Vec<u8>],
    ephemeral: bool,
    ensure_runtime: impl std::future::Future<Output = Result<Arc<TorrentRuntime>, CoreError>>,
) -> Result<TorrentPreview, CoreError> {
    if let Some(b64) = torrent_base64.filter(|s| !s.trim().is_empty()) {
        let bytes = decode_torrent_base64(b64)?;
        return build_preview_from_bytes(bytes, save_dir, db, cache, None, Vec::new()).await;
    }

    let raw_input = input
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            CoreError::TorrentMetadata(
                "torrent.preview requires 'input' or 'torrent_base64'".to_string(),
            )
        })?;

    if is_magnet_uri(raw_input) {
        let eff_proxy_url =
            crate::torrent::runtime::resolve_torrent_socks5_proxy_url(proxy)?;
        let runtime = ensure_runtime.await?;
        crate::torrent::runtime::verify_runtime_proxy_matches(
            eff_proxy_url.as_deref(),
            &runtime,
        )?;
        let (bytes, extra_trackers) =
            resolve_magnet_bytes(&runtime, raw_input, ephemeral).await?;
        return build_preview_from_bytes(
            bytes,
            save_dir,
            db,
            cache,
            Some(raw_input.to_string()),
            extra_trackers,
        )
        .await;
    }

    let bytes = fetch_torrent_bytes_from_url(
        raw_input,
        headers,
        cookies,
        proxy,
        shared_client,
        vault,
        extra_ca_der,
    )
    .await?;
    build_preview_from_bytes(bytes, save_dir, db, cache, None, Vec::new()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_entry(size: usize, age_ms: u64) -> PreviewCacheEntry {
        PreviewCacheEntry {
            info_hash: "0123456789abcdef0123456789abcdef01234567".to_string(),
            torrent_bytes: Bytes::from(vec![0x55u8; size]),
            magnet_uri: None,
            trackers: Vec::new(),
            created_at: Instant::now() - Duration::from_millis(age_ms),
        }
    }

    #[test]
    fn preview_cache_enforces_64mib_total_byte_cap_and_skips_oversized_entries() {
        let cache = PreviewCache::new();

        // Single entry exceeding 64 MiB is skipped cleanly.
        cache.insert(
            "too_big".to_string(),
            make_entry(MAX_PREVIEW_TOTAL_BYTES + 1, 0),
        );
        assert!(cache.get("too_big").is_none());
        assert_eq!(cache.total_bytes(), 0);

        // Insert three 24 MiB entries: 24 + 24 = 48 MiB fits; inserting third evicts oldest!
        cache.insert("k1".to_string(), make_entry(24 * 1024 * 1024, 3000));
        cache.insert("k2".to_string(), make_entry(24 * 1024 * 1024, 2000));
        assert_eq!(cache.total_bytes(), 48 * 1024 * 1024);

        cache.insert("k3".to_string(), make_entry(24 * 1024 * 1024, 1000));
        assert!(cache.get("k1").is_none(), "oldest entry k1 must be evicted");
        assert!(cache.get("k2").is_some());
        assert!(cache.get("k3").is_some());
        assert_eq!(cache.total_bytes(), 48 * 1024 * 1024);
        assert!(cache.total_bytes() <= MAX_PREVIEW_TOTAL_BYTES);
    }
}
