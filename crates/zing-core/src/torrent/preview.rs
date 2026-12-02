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

/// Bounded TTL cache holding recently previewed `.torrent` metadata bytes so `download.add`
/// does not re-fetch HTTP `.torrent` files or re-resolve BEP-9 magnet metadata.
#[derive(Default)]
pub struct PreviewCache {
    entries: Mutex<HashMap<String, PreviewCacheEntry>>,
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

    pub fn insert(&self, token: String, entry: PreviewCacheEntry) {
        let Ok(mut guard) = self.entries.lock() else {
            return;
        };
        let now = Instant::now();
        guard.retain(|_, v| now.duration_since(v.created_at) < PREVIEW_TTL);
        if guard.len() >= MAX_PREVIEW_ENTRIES
            && let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, v)| v.created_at)
                .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest);
        }
        guard.insert(token, entry);
    }

    pub fn get(&self, token: &str) -> Option<PreviewCacheEntry> {
        let mut guard = self.entries.lock().ok()?;
        let now = Instant::now();
        guard.retain(|_, v| now.duration_since(v.created_at) < PREVIEW_TTL);
        guard.get(token).cloned()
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

    let bytes = resp
        .bytes()
        .await
        .map_err(|e| CoreError::TorrentMetadata(format!("failed reading .torrent body: {e}")))?;
    if bytes.len() > MAX_TORRENT_BYTES {
        return Err(CoreError::TorrentMetadata(format!(
            ".torrent file exceeds maximum allowed size ({MAX_TORRENT_BYTES} bytes)"
        )));
    }
    Ok(bytes)
}

/// Resolves BEP-9 magnet metadata via `TorrentRuntime` using `list_only: true` and a 45s timeout.
pub async fn resolve_magnet_bytes(
    runtime: &TorrentRuntime,
    magnet_uri: &str,
) -> Result<(Bytes, Vec<String>), CoreError> {
    let parsed_magnet = Magnet::parse(magnet_uri)
        .map_err(|e| CoreError::TorrentMetadata(format!("invalid magnet URI: {e:#}")))?;
    if parsed_magnet.as_id20().is_none() {
        return Err(CoreError::TorrentMetadata(
            "magnet URI missing BitTorrent v1 infohash (urn:btih)".to_string(),
        ));
    }

    let extra_trackers = parsed_magnet.trackers.clone();
    let opts = AddTorrentOptions {
        list_only: true,
        paused: false,
        ..Default::default()
    };

    // Always resolve magnet previews via the non-persisted ephemeral `librqbit::Session`
    // (`fastresume: false, persistence: None`) so previews never write session.json / .bitv / .torrent to disk.
    let eph_session = runtime.ephemeral_session().await?;
    let add_fut = eph_session.add_torrent(AddTorrent::from_url(magnet_uri), Some(opts));
    let res = tokio::time::timeout(MAGNET_METADATA_TIMEOUT, add_fut)
        .await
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
        crate::torrent::runtime::resolve_torrent_socks5_proxy_url(proxy)?;
        let runtime = ensure_runtime.await?;
        let (bytes, extra_trackers) = resolve_magnet_bytes(&runtime, raw_input).await?;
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
