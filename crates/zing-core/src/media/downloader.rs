use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use reqwest::Client;
use reqwest::header::{CONTENT_RANGE, RANGE};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, Notify, broadcast};
use tokio_util::sync::CancellationToken;
use url::Url;
use zing_ipc::{
    CookieSpec, DownloadState, DownloadSummary, MediaManifestSummary, MediaSelection,
    MediaStreamKind, MediaVideoVariant, ProxyConfig, ServerEvent, redact_url_userinfo,
};

use crate::engine::telemetry::ActiveTelemetry;
use crate::error::CoreError;
use crate::limiter::HierarchicalLimiter;
use crate::media::aes128::{Aes128CbcDecryptWriter, decrypt_aes_128_cbc_pkcs7};
use crate::media::dash::{parse_mpd_for_representations, parse_mpd_metadata_only};
use crate::media::ffmpeg::{
    MuxRequest, mux_media_streams, resolve_ffmpeg_binary_with_resources, run_ffmpeg_concat,
};
use crate::media::hls::{
    HlsKeyInfo, HlsSegment, effective_segment_iv, is_master_playlist, parse_master_playlist,
    parse_media_playlist,
};
use crate::net::probe::{
    apply_request_headers, parse_content_range, send_http_with_auth, send_http_with_auth_ssrf,
};
use crate::storage::db::StateDb;
use crate::storage::file::{to_windows_extended_path, write_bytes_to_path};
use crate::storage::vault::CredentialVault;

/// Hard upper bound for fetched text manifests (`.m3u8` / `.mpd`) to prevent OOM.
pub const MAX_MANIFEST_BYTES: usize = 16 * 1024 * 1024;
/// Hard upper bound for AES-128 encrypted or init segments buffered in memory.
pub const MAX_BUFFERED_SEGMENT_BYTES: usize = 48 * 1024 * 1024;
/// Tighter upper bound for `#EXT-X-MAP` / DASH init segments buffered in memory (16 MiB).
pub const MAX_MEDIA_INIT_MAP_BYTES: usize = 16 * 1024 * 1024;
/// Hard upper bound for AES-128 key responses (must be 16 bytes).
pub const MAX_KEY_BYTES: usize = 64;
/// Hard upper bound for a single unencrypted segment streamed to disk.
pub const MAX_DISK_SEGMENT_BYTES: u64 = 2 * 1024 * 1024 * 1024;

pub fn compute_stream_key(url: &str) -> String {
    let mut h = Sha256::new();
    h.update(url.as_bytes());
    let digest = h.finalize();
    hex::encode(&digest[..16])
}

/// Parses a URL and enforces strictly `http` or `https` scheme.
pub fn parse_http_url(raw: &str) -> Result<Url, CoreError> {
    let parsed = Url::parse(raw)
        .map_err(|e| CoreError::InvalidUrl(format!("invalid URL '{}': {e}", redact_url_userinfo(raw))))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(CoreError::InvalidUrl(format!(
            "unsupported scheme '{}' in media URL (only http/https allowed)",
            parsed.scheme()
        )));
    }
    Ok(parsed)
}

/// Returns `true` iff two URLs share the exact same `(scheme, host, port)` origin.
pub fn is_same_origin(a: &Url, b: &Url) -> bool {
    a.scheme().eq_ignore_ascii_case(b.scheme())
        && a.host_str()
            .zip(b.host_str())
            .is_some_and(|(ha, hb)| ha.eq_ignore_ascii_case(hb))
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Strips all sensitive auth/cookie/API-key headers whenever `target_url` has a different origin
/// from `origin_url`.
pub fn scoped_headers_for_url(
    origin_url: &Url,
    target_url: &Url,
    headers: &HashMap<String, String>,
) -> HashMap<String, String> {
    if is_same_origin(origin_url, target_url) {
        return headers.clone();
    }
    headers
        .iter()
        .filter(|(k, _)| !zing_ipc::is_sensitive_header_name(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Blocks SSRF from public HLS/DASH manifests into loopback, private, link-local, metadata, or
/// CGNAT endpoints (including DNS-resolved targets), while still allowing local loopback manifests.
async fn validate_media_target_ssrf(
    manifest_origin: &Url,
    target_url: &Url,
    proxy: Option<&ProxyConfig>,
) -> Result<(), CoreError> {
    let origin_is_local = manifest_origin
        .host_str()
        .is_some_and(crate::grabber::is_private_or_loopback_host);
    if origin_is_local {
        return Ok(());
    }
    crate::net::probe::validate_ssrf_url_host_with_proxy(target_url, proxy).await
}

async fn send_media_http_request(
    client: &Client,
    manifest_origin: &Url,
    target_url: &Url,
    headers: reqwest::header::HeaderMap,
    proxy: Option<&ProxyConfig>,
    vault: Option<&CredentialVault>,
) -> Result<reqwest::Response, CoreError> {
    let origin_is_local = manifest_origin
        .host_str()
        .is_some_and(crate::grabber::is_private_or_loopback_host);
    if origin_is_local {
        send_http_with_auth(
            client,
            reqwest::Method::GET,
            target_url,
            headers,
            proxy,
            vault,
        )
        .await
    } else {
        let guarded_client =
            crate::grabber::build_grabber_http_client(manifest_origin.as_str(), proxy)?;
        send_http_with_auth_ssrf(
            &guarded_client,
            reqwest::Method::GET,
            target_url,
            headers,
            proxy,
            vault,
        )
        .await
    }
}

/// Drops host-only (empty-domain) cookies when crossing origins so they cannot leak to third-party hosts.
fn scoped_cookies_for_url(
    origin_url: &Url,
    target_url: &Url,
    cookies: &[CookieSpec],
) -> Vec<CookieSpec> {
    if is_same_origin(origin_url, target_url) {
        return cookies.to_vec();
    }
    cookies
        .iter()
        .filter(|c| !c.domain.trim().is_empty())
        .cloned()
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn fetch_text(
    client: &Client,
    url: &str,
    manifest_origin: &Url,
    proxy: Option<&ProxyConfig>,
    headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    vault: &CredentialVault,
    cancel: Option<&CancellationToken>,
) -> Result<(String, String), CoreError> {
    fetch_text_with_limit_cancellable(
        client,
        url,
        manifest_origin,
        proxy,
        headers,
        cookies,
        vault,
        MAX_MANIFEST_BYTES,
        cancel,
    )
    .await
}

/// Fetches a text manifest enforcing `http`/`https`, cross-origin header scoping, proxy auth, and `max_bytes`.
#[allow(clippy::too_many_arguments)]
pub async fn fetch_text_with_limit(
    client: &Client,
    url: &str,
    manifest_origin: &Url,
    proxy: Option<&ProxyConfig>,
    headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    vault: &CredentialVault,
    max_bytes: usize,
) -> Result<(String, String), CoreError> {
    fetch_text_with_limit_cancellable(
        client,
        url,
        manifest_origin,
        proxy,
        headers,
        cookies,
        vault,
        max_bytes,
        None,
    )
    .await
}

/// Cancellable variant of `fetch_text_with_limit`.
#[allow(clippy::too_many_arguments)]
pub async fn fetch_text_with_limit_cancellable(
    client: &Client,
    url: &str,
    manifest_origin: &Url,
    proxy: Option<&ProxyConfig>,
    headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    vault: &CredentialVault,
    max_bytes: usize,
    cancel: Option<&CancellationToken>,
) -> Result<(String, String), CoreError> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(CoreError::Cancelled);
    }
    let parsed_url = parse_http_url(url)?;
    validate_media_target_ssrf(manifest_origin, &parsed_url, proxy).await?;
    let scoped_hdrs = scoped_headers_for_url(manifest_origin, &parsed_url, headers);
    let scoped_ck = scoped_cookies_for_url(manifest_origin, &parsed_url, cookies);
    let scoped_vault = if is_same_origin(manifest_origin, &parsed_url) {
        Some(vault)
    } else {
        None
    };
    let req_headers = apply_request_headers(
        reqwest::header::HeaderMap::new(),
        &scoped_hdrs,
        &scoped_ck,
        &parsed_url,
    );
    let resp = match cancel {
        Some(tok) => {
            tokio::select! {
                biased;
                _ = tok.cancelled() => return Err(CoreError::Cancelled),
                r = send_media_http_request(
                    client,
                    manifest_origin,
                    &parsed_url,
                    req_headers,
                    proxy,
                    scoped_vault,
                ) => r?,
            }
        }
        None => {
            send_media_http_request(
                client,
                manifest_origin,
                &parsed_url,
                req_headers,
                proxy,
                scoped_vault,
            )
            .await?
        }
    };
    let final_url = resp.url().to_string();
    let status = resp.status();
    if !status.is_success() {
        return Err(CoreError::HttpStatus {
            status: status.as_u16(),
            message: format!("failed to fetch manifest: HTTP {status}"),
        });
    }
    if let Some(cl) = resp.content_length()
        && cl > max_bytes as u64
    {
        return Err(CoreError::Media(format!(
            "manifest size {cl} bytes exceeds maximum allowed {max_bytes} bytes"
        )));
    }
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::new();
    loop {
        let next_chunk = match cancel {
            Some(tok) => {
                tokio::select! {
                    biased;
                    _ = tok.cancelled() => return Err(CoreError::Cancelled),
                    c = stream.next() => c,
                }
            }
            None => stream.next().await,
        };
        let Some(chunk_res) = next_chunk else {
            break;
        };
        let chunk = chunk_res
            .map_err(|e| CoreError::Network(format!("manifest read error: {e}")))?;
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(CoreError::Media(format!(
                "manifest body exceeded maximum allowed {max_bytes} bytes"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    let text = String::from_utf8(buf)
        .map_err(|e| CoreError::Media(format!("manifest is not valid UTF-8: {e}")))?;
    Ok((final_url, text))
}

const TELEMETRY_BATCH_BYTES: u64 = 64 * 1024;
const HLS_WRITE_BUF_BYTES: usize = 256 * 1024;

/// Computes exponential backoff with +/-20% jitter so concurrent segment retries do not stampede.
fn jittered_retry_delay_ms(retry_base_ms: u64, attempt: u32) -> u64 {
    let base = retry_base_ms.saturating_mul(1u64 << attempt.min(5));
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let mix = nanos ^ (u64::from(attempt).wrapping_mul(0x9E37_79B9));
    let factor = 800 + (mix % 401);
    (base.saturating_mul(factor) / 1000).max(1)
}

/// Validates a `206 Partial Content` response for an HLS BYTERANGE request.
/// Returns `Ok(true)` when the server ignored the requested range end (open-ended 206)
/// and the caller should clamp reads to `expected_len` bytes before closing the stream.
fn validate_byterange_206(
    resp: &reqwest::Response,
    offset: u64,
    expected_len: u64,
) -> Result<bool, CoreError> {
    let status = resp.status();
    if status != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(CoreError::Media(format!(
            "server returned HTTP {status} instead of 206 Partial Content for HLS BYTERANGE segment (expected {expected_len} bytes)"
        )));
    }
    let cr_raw = resp
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            CoreError::Media(
                "206 Partial Content response missing Content-Range for HLS BYTERANGE segment"
                    .to_string(),
            )
        })?;
    let cr = parse_content_range(cr_raw).ok_or_else(|| {
        CoreError::Media(format!(
            "malformed Content-Range header '{cr_raw}' for HLS BYTERANGE segment"
        ))
    })?;
    if cr.start != offset {
        return Err(CoreError::Media(format!(
            "unexpected Content-Range start {} (expected {offset}) for HLS BYTERANGE segment",
            cr.start
        )));
    }
    let req_end_incl = offset.saturating_add(expected_len - 1);
    if cr.end_inclusive < req_end_incl {
        return Err(CoreError::Media(format!(
            "truncated Content-Range end {} (expected >= {req_end_incl}) for HLS BYTERANGE segment",
            cr.end_inclusive
        )));
    }
    Ok(cr.end_inclusive > req_end_incl)
}

#[allow(clippy::too_many_arguments)]
async fn fetch_bytes_with_retry(
    client: &Client,
    url: &str,
    manifest_origin: &Url,
    proxy: Option<&ProxyConfig>,
    byte_range: Option<(u64, u64)>,
    max_bytes: usize,
    headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    vault: &CredentialVault,
    limiter: &HierarchicalLimiter,
    cancel: &CancellationToken,
    max_retries: u32,
    retry_base_ms: u64,
    on_bytes: impl Fn(u64),
) -> Result<Vec<u8>, CoreError> {
    let mut attempt = 0u32;
    loop {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let parsed_url = parse_http_url(url)?;
        validate_media_target_ssrf(manifest_origin, &parsed_url, proxy).await?;
        let scoped_hdrs = scoped_headers_for_url(manifest_origin, &parsed_url, headers);
        let scoped_ck = scoped_cookies_for_url(manifest_origin, &parsed_url, cookies);
        let scoped_vault = if is_same_origin(manifest_origin, &parsed_url) {
            Some(vault)
        } else {
            None
        };
        let mut req_headers = apply_request_headers(
            reqwest::header::HeaderMap::new(),
            &scoped_hdrs,
            &scoped_ck,
            &parsed_url,
        );
        if let Some((offset, len)) = byte_range
            && len > 0
        {
            let end_incl = offset
                .checked_add(len - 1)
                .ok_or_else(|| CoreError::Media("HLS BYTERANGE offset overflow".to_string()))?;
            if let Ok(val) =
                reqwest::header::HeaderValue::from_str(&format!("bytes={offset}-{end_incl}"))
            {
                req_headers.insert(RANGE, val);
            }
        }

        let res = async {
            let resp = send_media_http_request(
                client,
                manifest_origin,
                &parsed_url,
                req_headers,
                proxy,
                scoped_vault,
            )
            .await?;
            let status = resp.status();
            let mut allow_overrun = false;
            let mut expected_range_len: Option<u64> = None;
            if let Some((offset, expected_len)) = byte_range.filter(|(_, l)| *l > 0) {
                if expected_len > max_bytes as u64 {
                    return Err(CoreError::Media(format!(
                        "segment size {expected_len} bytes exceeds maximum allowed {max_bytes} bytes"
                    )));
                }
                allow_overrun = validate_byterange_206(&resp, offset, expected_len)?;
                expected_range_len = Some(expected_len);
            } else if !status.is_success() && status != reqwest::StatusCode::PARTIAL_CONTENT {
                return Err(CoreError::HttpStatus {
                    status: status.as_u16(),
                    message: format!("segment HTTP {status}"),
                });
            }
            let effective_cap = expected_range_len
                .map(|l| (l as usize).min(max_bytes))
                .unwrap_or(max_bytes);
            if !allow_overrun
                && let Some(cl) = resp.content_length()
                && cl > effective_cap as u64
            {
                return Err(CoreError::Media(format!(
                    "segment size {cl} bytes exceeds maximum allowed {effective_cap} bytes"
                )));
            }
            let mut stream = resp.bytes_stream();
            let mut buf = Vec::new();
            while let Some(chunk_res) = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(CoreError::Cancelled),
                c = stream.next() => c,
            } {
                let chunk = chunk_res
                    .map_err(|e| CoreError::Network(format!("segment stream error: {e}")))?;
                if allow_overrun {
                    let remaining = effective_cap.saturating_sub(buf.len());
                    let take = chunk.len().min(remaining);
                    if take > 0 {
                        limiter.acquire(take, cancel).await?;
                        on_bytes(take as u64);
                        buf.extend_from_slice(&chunk[..take]);
                    }
                    if buf.len() >= effective_cap {
                        break;
                    }
                } else {
                    if buf.len().saturating_add(chunk.len()) > effective_cap {
                        return Err(CoreError::Media(format!(
                            "segment body exceeded maximum allowed {effective_cap} bytes"
                        )));
                    }
                    limiter.acquire(chunk.len(), cancel).await?;
                    on_bytes(chunk.len() as u64);
                    buf.extend_from_slice(&chunk);
                }
            }
            if let Some(expected_len) = expected_range_len
                && (buf.len() as u64) < expected_len
            {
                return Err(CoreError::Network(format!(
                    "truncated HLS BYTERANGE segment: expected {expected_len} bytes, got {}",
                    buf.len()
                )));
            }
            Ok(buf)
        }
        .await;

        match res {
            Ok(data) => return Ok(data),
            Err(err) if err.is_retryable() && attempt < max_retries && !cancel.is_cancelled() => {
                attempt += 1;
                let delay = jittered_retry_delay_ms(retry_base_ms, attempt);
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(CoreError::Cancelled),
                    _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
                }
            }
            Err(err) => return Err(err),
        }
    }
}

/// Streams an unencrypted segment directly to disk without buffering the full segment in RAM.
#[allow(clippy::too_many_arguments)]
async fn fetch_to_file_with_retry(
    client: &Client,
    url: &str,
    manifest_origin: &Url,
    proxy: Option<&ProxyConfig>,
    byte_range: Option<(u64, u64)>,
    max_bytes: u64,
    dest_path: &Path,
    headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    vault: &CredentialVault,
    limiter: &HierarchicalLimiter,
    cancel: &CancellationToken,
    max_retries: u32,
    retry_base_ms: u64,
    on_bytes: impl Fn(u64),
) -> Result<(), CoreError> {
    let mut attempt = 0u32;
    loop {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let parsed_url = parse_http_url(url)?;
        validate_media_target_ssrf(manifest_origin, &parsed_url, proxy).await?;
        let scoped_hdrs = scoped_headers_for_url(manifest_origin, &parsed_url, headers);
        let scoped_ck = scoped_cookies_for_url(manifest_origin, &parsed_url, cookies);
        let scoped_vault = if is_same_origin(manifest_origin, &parsed_url) {
            Some(vault)
        } else {
            None
        };
        let mut req_headers = apply_request_headers(
            reqwest::header::HeaderMap::new(),
            &scoped_hdrs,
            &scoped_ck,
            &parsed_url,
        );
        if let Some((offset, len)) = byte_range
            && len > 0
        {
            let end_incl = offset
                .checked_add(len - 1)
                .ok_or_else(|| CoreError::Media("HLS BYTERANGE offset overflow".to_string()))?;
            if let Ok(val) =
                reqwest::header::HeaderValue::from_str(&format!("bytes={offset}-{end_incl}"))
            {
                req_headers.insert(RANGE, val);
            }
        }

        let res = async {
            let resp = send_media_http_request(
                client,
                manifest_origin,
                &parsed_url,
                req_headers,
                proxy,
                scoped_vault,
            )
            .await?;
            let status = resp.status();
            let mut allow_overrun = false;
            let mut expected_range_len: Option<u64> = None;
            if let Some((offset, expected_len)) = byte_range.filter(|(_, l)| *l > 0) {
                if expected_len > max_bytes {
                    return Err(CoreError::Media(format!(
                        "segment size {expected_len} bytes exceeds maximum allowed {max_bytes} bytes"
                    )));
                }
                allow_overrun = validate_byterange_206(&resp, offset, expected_len)?;
                expected_range_len = Some(expected_len);
            } else if !status.is_success() && status != reqwest::StatusCode::PARTIAL_CONTENT {
                return Err(CoreError::HttpStatus {
                    status: status.as_u16(),
                    message: format!("segment HTTP {status}"),
                });
            }
            let effective_cap = expected_range_len
                .map(|l| l.min(max_bytes))
                .unwrap_or(max_bytes);
            if !allow_overrun
                && let Some(cl) = resp.content_length()
                && cl > effective_cap
            {
                return Err(CoreError::Media(format!(
                    "segment size {cl} bytes exceeds maximum allowed {effective_cap} bytes"
                )));
            }
            let file = tokio::fs::File::create(to_windows_extended_path(dest_path)).await?;
            let mut writer = tokio::io::BufWriter::with_capacity(HLS_WRITE_BUF_BYTES, file);
            let mut written = 0u64;
            let mut pending_telemetry = 0u64;
            let mut stream = resp.bytes_stream();
            while let Some(chunk_res) = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(CoreError::Cancelled),
                c = stream.next() => c,
            } {
                let chunk = chunk_res
                    .map_err(|e| CoreError::Network(format!("segment stream error: {e}")))?;
                if allow_overrun {
                    let remaining = (effective_cap - written) as usize;
                    let take = chunk.len().min(remaining);
                    if take > 0 {
                        written = written.saturating_add(take as u64);
                        limiter.acquire(take, cancel).await?;
                        pending_telemetry = pending_telemetry.saturating_add(take as u64);
                        if pending_telemetry >= TELEMETRY_BATCH_BYTES {
                            on_bytes(pending_telemetry);
                            pending_telemetry = 0;
                        }
                        writer.write_all(&chunk[..take]).await?;
                    }
                    if written >= effective_cap {
                        break;
                    }
                } else {
                    written = written.saturating_add(chunk.len() as u64);
                    if written > effective_cap {
                        return Err(CoreError::Media(format!(
                            "segment body exceeded maximum allowed {effective_cap} bytes"
                        )));
                    }
                    limiter.acquire(chunk.len(), cancel).await?;
                    pending_telemetry = pending_telemetry.saturating_add(chunk.len() as u64);
                    if pending_telemetry >= TELEMETRY_BATCH_BYTES {
                        on_bytes(pending_telemetry);
                        pending_telemetry = 0;
                    }
                    writer.write_all(&chunk).await?;
                }
            }
            if pending_telemetry > 0 {
                on_bytes(pending_telemetry);
            }
            writer.flush().await?;
            if let Some(expected_len) = expected_range_len
                && written < expected_len
            {
                return Err(CoreError::Network(format!(
                    "truncated HLS BYTERANGE segment: expected {expected_len} bytes, got {written}"
                )));
            }
            Ok(())
        }
        .await;

        match res {
            Ok(()) => return Ok(()),
            Err(err) if err.is_retryable() && attempt < max_retries && !cancel.is_cancelled() => {
                let _ = tokio::fs::remove_file(to_windows_extended_path(dest_path)).await;
                attempt += 1;
                let delay = jittered_retry_delay_ms(retry_base_ms, attempt);
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(CoreError::Cancelled),
                    _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
                }
            }
            Err(err) => {
                let _ = tokio::fs::remove_file(to_windows_extended_path(dest_path)).await;
                return Err(err);
            }
        }
    }
}

const AES128_WRITE_SLAB_BYTES: usize = 256 * 1024;

#[derive(Clone)]
struct AesPlainSlabWriter(Arc<std::sync::Mutex<Vec<u8>>>);

impl AesPlainSlabWriter {
    fn new() -> Self {
        Self(Arc::new(std::sync::Mutex::new(Vec::with_capacity(
            AES128_WRITE_SLAB_BYTES,
        ))))
    }

    fn buffered_len(&self) -> usize {
        self.0.lock().map(|g| g.len()).unwrap_or(0)
    }

    fn take_slab(&self) -> Vec<u8> {
        let mut guard = self.0.lock().expect("AES slab mutex poisoned");
        std::mem::replace(&mut *guard, Vec::with_capacity(AES128_WRITE_SLAB_BYTES))
    }
}

impl std::io::Write for AesPlainSlabWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut guard = self
            .0
            .lock()
            .map_err(|_| std::io::Error::other("AES slab mutex poisoned"))?;
        guard.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn flush_aes_slab_to_file(
    out_file: &mut Option<std::fs::File>,
    out_eff: &Path,
    slab: Vec<u8>,
) -> Result<(), CoreError> {
    if slab.is_empty() && out_file.is_some() {
        return Ok(());
    }
    let existing = out_file.take();
    let create_path = out_eff.to_path_buf();
    let returned = tokio::task::spawn_blocking(move || -> std::io::Result<std::fs::File> {
        use std::io::Write;
        let mut file = match existing {
            Some(f) => f,
            None => std::fs::File::create(&create_path)?,
        };
        if !slab.is_empty() {
            file.write_all(&slab)?;
        }
        Ok(file)
    })
    .await
    .map_err(|e| CoreError::Internal(format!("AES-128 segment write task panicked: {e}")))??;
    *out_file = Some(returned);
    Ok(())
}

/// Streams an AES-128-CBC encrypted HLS segment inline through `Aes128CbcDecryptWriter` into a
/// 256 KiB plaintext slab and dispatches only the bounded slab write to `spawn_blocking`, avoiding
/// pinning blocking threads during network I/O.
#[allow(clippy::too_many_arguments)]
async fn fetch_and_decrypt_aes128_to_file_with_retry<F>(
    client: &Client,
    url: &str,
    manifest_origin: &Url,
    proxy: Option<&ProxyConfig>,
    byte_range: Option<(u64, u64)>,
    max_bytes: u64,
    key: [u8; 16],
    iv: [u8; 16],
    dest_path: &Path,
    headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    vault: &CredentialVault,
    limiter: &HierarchicalLimiter,
    cancel: &CancellationToken,
    max_retries: u32,
    retry_base_ms: u64,
    on_bytes: F,
) -> Result<(), CoreError>
where
    F: Fn(u64),
{
    let parsed_url = parse_http_url(url)?;
    let mut attempt = 0u32;
    loop {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }

        validate_media_target_ssrf(manifest_origin, &parsed_url, proxy).await?;
        let scoped_hdrs = scoped_headers_for_url(manifest_origin, &parsed_url, headers);
        let scoped_ck = scoped_cookies_for_url(manifest_origin, &parsed_url, cookies);
        let scoped_vault = if is_same_origin(manifest_origin, &parsed_url) {
            Some(vault)
        } else {
            None
        };
        let mut req_headers = apply_request_headers(
            reqwest::header::HeaderMap::new(),
            &scoped_hdrs,
            &scoped_ck,
            &parsed_url,
        );
        if let Some((offset, len)) = byte_range
            && len > 0
        {
            let end_incl = offset
                .checked_add(len - 1)
                .ok_or_else(|| CoreError::Media("HLS BYTERANGE offset overflow".to_string()))?;
            if let Ok(val) =
                reqwest::header::HeaderValue::from_str(&format!("bytes={offset}-{end_incl}"))
            {
                req_headers.insert(RANGE, val);
            }
        }

        let res = async {
            let resp = send_media_http_request(
                client,
                manifest_origin,
                &parsed_url,
                req_headers,
                proxy,
                scoped_vault,
            )
            .await?;
            let status = resp.status();
            let mut allow_overrun = false;
            let mut expected_range_len: Option<u64> = None;
            if let Some((offset, expected_len)) = byte_range.filter(|(_, l)| *l > 0) {
                if expected_len > max_bytes {
                    return Err(CoreError::Media(format!(
                        "segment size {expected_len} bytes exceeds maximum allowed {max_bytes} bytes"
                    )));
                }
                allow_overrun = validate_byterange_206(&resp, offset, expected_len)?;
                expected_range_len = Some(expected_len);
            } else if !status.is_success() && status != reqwest::StatusCode::PARTIAL_CONTENT {
                return Err(CoreError::HttpStatus {
                    status: status.as_u16(),
                    message: format!("segment HTTP {status}"),
                });
            }
            let effective_cap = expected_range_len
                .map(|l| l.min(max_bytes))
                .unwrap_or(max_bytes);
            if !allow_overrun
                && let Some(cl) = resp.content_length()
                && cl > effective_cap
            {
                return Err(CoreError::Media(format!(
                    "segment size {cl} bytes exceeds maximum allowed {effective_cap} bytes"
                )));
            }

            let out_eff = to_windows_extended_path(dest_path);
            let slab_buf = AesPlainSlabWriter::new();
            let mut dec = Aes128CbcDecryptWriter::new(slab_buf.clone(), &key, &iv);
            let mut out_file: Option<std::fs::File> = None;

            let mut written = 0u64;
            let mut pending_telemetry = 0u64;
            let mut stream = resp.bytes_stream();
            let mut stream_err: Option<CoreError> = None;

            loop {
                let next_chunk = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        stream_err = Some(CoreError::Cancelled);
                        break;
                    }
                    c = stream.next() => c,
                };
                let Some(chunk_res) = next_chunk else {
                    break;
                };
                let chunk = match chunk_res {
                    Ok(c) => c,
                    Err(e) => {
                        stream_err = Some(CoreError::Network(format!("segment stream error: {e}")));
                        break;
                    }
                };
                let slice: &[u8] = if allow_overrun {
                    let remaining = (effective_cap - written) as usize;
                    let take = chunk.len().min(remaining);
                    &chunk[..take]
                } else {
                    &chunk[..]
                };
                written = written.saturating_add(slice.len() as u64);
                if !allow_overrun && written > effective_cap {
                    stream_err = Some(CoreError::Media(format!(
                        "segment body exceeded maximum allowed {effective_cap} bytes"
                    )));
                    break;
                }
                if !slice.is_empty() {
                    if let Err(e) = limiter.acquire(slice.len(), cancel).await {
                        stream_err = Some(e);
                        break;
                    }
                    pending_telemetry = pending_telemetry.saturating_add(slice.len() as u64);
                    if pending_telemetry >= TELEMETRY_BATCH_BYTES {
                        on_bytes(pending_telemetry);
                        pending_telemetry = 0;
                    }
                    if let Err(e) = dec.write_ciphertext(slice) {
                        stream_err = Some(e);
                        break;
                    }
                    if slab_buf.buffered_len() >= AES128_WRITE_SLAB_BYTES {
                        let slab = slab_buf.take_slab();
                        flush_aes_slab_to_file(&mut out_file, &out_eff, slab).await?;
                    }
                }
                if allow_overrun && written >= effective_cap {
                    break;
                }
            }
            if pending_telemetry > 0 {
                on_bytes(pending_telemetry);
            }

            if let Some(err) = stream_err {
                return Err(err);
            }
            if let Some(expected_len) = expected_range_len
                && written < expected_len
            {
                return Err(CoreError::Network(format!(
                    "truncated HLS BYTERANGE segment: expected {expected_len} bytes, got {written}"
                )));
            }

            let final_slab = dec.finish()?;
            let tail = final_slab.take_slab();
            flush_aes_slab_to_file(&mut out_file, &out_eff, tail).await?;
            Ok(())
        }
        .await;

        match res {
            Ok(()) => return Ok(()),
            Err(err) if err.is_retryable() && attempt < max_retries && !cancel.is_cancelled() => {
                let _ = tokio::fs::remove_file(to_windows_extended_path(dest_path)).await;
                attempt += 1;
                let delay = jittered_retry_delay_ms(retry_base_ms, attempt);
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(CoreError::Cancelled),
                    _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
                }
            }
            Err(err) => {
                let _ = tokio::fs::remove_file(to_windows_extended_path(dest_path)).await;
                return Err(err);
            }
        }
    }
}

/// Probes and parses an HLS (`.m3u8`) or MPEG-DASH (`.mpd`) manifest into `MediaManifestSummary`.
#[allow(clippy::too_many_arguments)]
pub async fn probe_media_manifest(
    client: &Client,
    manifest_url: &str,
    stream_hint: Option<MediaStreamKind>,
    title_hint: Option<&str>,
    proxy: Option<&ProxyConfig>,
    headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    vault: &CredentialVault,
) -> Result<MediaManifestSummary, CoreError> {
    let manifest_origin = parse_http_url(manifest_url)?;
    let (final_url, body) = fetch_text(
        client,
        manifest_url,
        &manifest_origin,
        proxy,
        headers,
        cookies,
        vault,
        None,
    )
    .await?;
    let safe_manifest_url = redact_url_userinfo(&final_url);
    let trimmed = body.trim_start();
    // Sniff manifest body first so extensionless or mis-hinted URLs route to the right parser.
    let kind = if trimmed.starts_with("#EXTM3U") {
        MediaStreamKind::Hls
    } else if trimmed.starts_with('<') && trimmed.contains("<MPD") {
        MediaStreamKind::Dash
    } else {
        match stream_hint {
            Some(k) if k != MediaStreamKind::Progressive => k,
            _ => {
                let lower = final_url.to_ascii_lowercase();
                if lower.contains(".m3u8") {
                    MediaStreamKind::Hls
                } else if lower.contains(".mpd") {
                    MediaStreamKind::Dash
                } else {
                    MediaStreamKind::Progressive
                }
            }
        }
    };

    let title = title_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            url::Url::parse(&final_url)
                .ok()
                .and_then(|u| {
                    u.path_segments()
                        .and_then(|mut s| s.next_back().map(ToString::to_string))
                })
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "stream".to_string())
        });

    let stream_key = compute_stream_key(&safe_manifest_url);

    match kind {
        MediaStreamKind::Hls => {
            if is_master_playlist(&body) {
                let master = parse_master_playlist(&final_url, &body)?;
                let mut drm_protected = master.drm_protected;
                let mut drm_system = master.drm_system.clone();
                let mut aes_128_encrypted = false;
                let mut duration_seconds = None;
                let mut is_live = false;

                if let Some(first_var) = master.variants.first()
                    && let Ok((var_url, var_body)) = fetch_text(
                        client,
                        &first_var.playlist_url,
                        &manifest_origin,
                        proxy,
                        headers,
                        cookies,
                        vault,
                        None,
                    )
                    .await
                    && let Ok(media_pl) = parse_media_playlist(&var_url, &var_body)
                {
                    duration_seconds = if media_pl.total_duration_secs > 0.0 {
                        Some(media_pl.total_duration_secs)
                    } else {
                        None
                    };
                    is_live = media_pl.is_live;
                    aes_128_encrypted = media_pl.aes_128_encrypted;
                    if media_pl.drm_protected {
                        drm_protected = true;
                        if drm_system.is_none() {
                            drm_system = media_pl.drm_system;
                        }
                    }
                }

                let video_variants = master
                    .variants
                    .into_iter()
                    .map(|mut v| {
                        if let Some(dur) = duration_seconds
                            && v.summary.bandwidth_bps > 0
                        {
                            v.summary.estimated_bytes =
                                Some(((dur * v.summary.bandwidth_bps as f64) / 8.0) as u64);
                        }
                        v.summary
                    })
                    .collect();

                Ok(MediaManifestSummary {
                    stream_key,
                    stream_type: MediaStreamKind::Hls,
                    manifest_url: safe_manifest_url,
                    title,
                    thumbnail: None,
                    duration_seconds,
                    is_live,
                    drm_protected,
                    drm_system,
                    aes_128_encrypted,
                    video_variants,
                    audio_tracks: master
                        .audio_renditions
                        .into_iter()
                        .map(|a| a.summary)
                        .collect(),
                    subtitle_tracks: master
                        .subtitle_renditions
                        .into_iter()
                        .map(|s| s.summary)
                        .collect(),
                })
            } else {
                let media_pl = parse_media_playlist(&final_url, &body)?;
                let duration_seconds = if media_pl.total_duration_secs > 0.0 {
                    Some(media_pl.total_duration_secs)
                } else {
                    None
                };
                Ok(MediaManifestSummary {
                    stream_key,
                    stream_type: MediaStreamKind::Hls,
                    manifest_url: safe_manifest_url,
                    title,
                    thumbnail: None,
                    duration_seconds,
                    is_live: media_pl.is_live,
                    drm_protected: media_pl.drm_protected,
                    drm_system: media_pl.drm_system,
                    aes_128_encrypted: media_pl.aes_128_encrypted,
                    video_variants: vec![MediaVideoVariant {
                        variant_id: "v_1".to_string(),
                        width: 0,
                        height: 0,
                        fps: None,
                        vcodec: "avc1".to_string(),
                        acodec: None,
                        bandwidth_bps: 0,
                        estimated_bytes: None,
                    }],
                    audio_tracks: Vec::new(),
                    subtitle_tracks: Vec::new(),
                })
            }
        }
        MediaStreamKind::Dash => {
            let mpd = parse_mpd_metadata_only(&final_url, &body)?;
            Ok(MediaManifestSummary {
                stream_key,
                stream_type: MediaStreamKind::Dash,
                manifest_url: safe_manifest_url,
                title,
                thumbnail: None,
                duration_seconds: mpd.duration_seconds,
                is_live: mpd.is_live,
                drm_protected: mpd.drm_protected,
                drm_system: mpd.drm_system,
                aes_128_encrypted: false,
                video_variants: mpd.video_variants.into_iter().map(|(v, _)| v).collect(),
                audio_tracks: mpd.audio_tracks.into_iter().map(|(a, _)| a).collect(),
                subtitle_tracks: mpd.subtitle_tracks.into_iter().map(|(s, _)| s).collect(),
            })
        }
        MediaStreamKind::Progressive | MediaStreamKind::Extractor => Ok(MediaManifestSummary {
            stream_key,
            stream_type: MediaStreamKind::Progressive,
            manifest_url: safe_manifest_url,
            title,
            thumbnail: None,
            duration_seconds: None,
            is_live: false,
            drm_protected: false,
            drm_system: None,
            aes_128_encrypted: false,
            video_variants: Vec::new(),
            audio_tracks: Vec::new(),
            subtitle_tracks: Vec::new(),
        }),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TrackMergeMode {
    Media,
    SubtitleVtt,
    SubtitleTtml,
}

#[derive(Clone)]
struct SegmentFetchTask {
    url: String,
    byte_range: Option<(u64, u64)>,
    key: Option<HlsKeyInfo>,
    sequence: u64,
    init_map: Option<(String, Option<(u64, u64)>)>,
    init_map_key: Option<HlsKeyInfo>,
    discontinuity_before: bool,
    out_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SegmentResumeEntry {
    url: String,
    sequence: u64,
    byte_range: Option<(u64, u64)>,
    key_method: Option<String>,
    key_uri: Option<String>,
    init_url: Option<String>,
}

impl SegmentFetchTask {
    fn resume_signature(&self) -> SegmentResumeEntry {
        SegmentResumeEntry {
            url: self.url.clone(),
            sequence: self.sequence,
            byte_range: self.byte_range,
            key_method: self.key.as_ref().map(|k| k.method.clone()),
            key_uri: self.key.as_ref().and_then(|k| k.uri.clone()),
            init_url: self.init_map.as_ref().map(|(u, _)| u.clone()),
        }
    }
}

/// Shared concurrency gate across concurrent HLS/DASH tracks so video + audio + subtitle
/// downloads share a single active connection ceiling without cross-track starvation.
#[derive(Clone)]
struct MediaConcurrencyGate {
    in_flight: Arc<AtomicU32>,
    slot_released: Arc<Notify>,
}

impl MediaConcurrencyGate {
    fn new() -> Self {
        Self {
            in_flight: Arc::new(AtomicU32::new(0)),
            slot_released: Arc::new(Notify::new()),
        }
    }
}

/// RAII guard tracking live active segment fetch connections in telemetry and dynamic worker slots.
struct ActiveWorkerGuard {
    in_flight: Arc<AtomicU32>,
    telemetry: Arc<ActiveTelemetry>,
    slot_released: Arc<Notify>,
    counted_network: bool,
}

impl ActiveWorkerGuard {
    fn new(
        in_flight: Arc<AtomicU32>,
        telemetry: Arc<ActiveTelemetry>,
        slot_released: Arc<Notify>,
    ) -> Self {
        Self {
            in_flight,
            telemetry,
            slot_released,
            counted_network: false,
        }
    }

    fn mark_network_active(&mut self) {
        if !self.counted_network {
            self.counted_network = true;
            self.telemetry
                .active_connections
                .fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Drop for ActiveWorkerGuard {
    fn drop(&mut self) {
        if self.counted_network {
            self.telemetry
                .active_connections
                .fetch_sub(1, Ordering::Relaxed);
        }
        self.in_flight.fetch_sub(1, Ordering::AcqRel);
        self.slot_released.notify_waiters();
    }
}

struct PrefixMergerQueue {
    ready: std::sync::Mutex<BTreeSet<usize>>,
    notify: Notify,
    finished: AtomicBool,
}

impl PrefixMergerQueue {
    fn new() -> Self {
        Self {
            ready: std::sync::Mutex::new(BTreeSet::new()),
            notify: Notify::new(),
            finished: AtomicBool::new(false),
        }
    }

    fn push_ready(&self, idx: usize) {
        if let Ok(mut guard) = self.ready.lock() {
            guard.insert(idx);
        }
        // `notify_one()` stores a permit so check-under-lock -> `notified().await` is race-free
        // for a single merger consumer even when segment 0 stalls across 128+ later segments.
        self.notify.notify_one();
    }

    fn mark_finished(&self) {
        self.finished.store(true, Ordering::Release);
        self.notify.notify_one();
    }
}

async fn run_streaming_prefix_merger(
    combined_eff: PathBuf,
    merged_idx_eff: PathBuf,
    seg_paths: Vec<PathBuf>,
    init_prefix: Option<Vec<u8>>,
    resume_append: bool,
    mut next_idx: usize,
    queue: Arc<PrefixMergerQueue>,
) -> Result<usize, CoreError> {
    let _total_segs = seg_paths.len();
    let writer = tokio::task::spawn_blocking(move || -> std::io::Result<std::io::BufWriter<std::fs::File>> {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        if resume_append {
            opts.write(true).append(true);
        } else {
            opts.write(true).create(true).truncate(true);
        }
        let raw = opts.open(&combined_eff)?;
        let mut w = std::io::BufWriter::with_capacity(HLS_WRITE_BUF_BYTES, raw);
        if let Some(prefix) = init_prefix
            && !prefix.is_empty()
        {
            w.write_all(&prefix)?;
            w.flush()?;
        }
        Ok(w)
    })
    .await
    .map_err(|e| CoreError::Internal(format!("prefix merge init panicked: {e}")))??;

    let mut state = Some((writer, vec![0u8; 512 * 1024]));

    loop {
        let (batch, is_finished) = {
            let mut guard = queue.ready.lock().unwrap_or_else(|e| e.into_inner());
            let mut batch = Vec::new();
            while guard.remove(&next_idx) {
                batch.push(seg_paths[next_idx].clone());
                next_idx += 1;
            }
            let done = queue.finished.load(Ordering::Acquire);
            (batch, done)
        };

        if !batch.is_empty() {
            let Some((mut w, mut copy_buf)) = state.take() else {
                break;
            };
            let idx_file = merged_idx_eff.clone();
            let next_str = next_idx.to_string();
            let updated = tokio::task::spawn_blocking(
                move || -> std::io::Result<(std::io::BufWriter<std::fs::File>, Vec<u8>)> {
                    use std::io::{Read, Write};
                    for seg_path in batch {
                        let eff_seg = to_windows_extended_path(&seg_path);
                        let mut seg_file = std::fs::File::open(&eff_seg)?;
                        loop {
                            let n = seg_file.read(&mut copy_buf)?;
                            if n == 0 {
                                break;
                            }
                            w.write_all(&copy_buf[..n])?;
                        }
                        drop(seg_file);
                        let _ = std::fs::remove_file(&eff_seg);
                    }
                    w.flush()?;
                    std::fs::write(&idx_file, next_str.as_bytes())?;
                    Ok((w, copy_buf))
                },
            )
            .await
            .map_err(|e| CoreError::Internal(format!("prefix merge task panicked: {e}")))??;
            state = Some(updated);
            continue;
        }

        if is_finished {
            break;
        }

        queue.notify.notified().await;
    }

    if let Some((mut w, _)) = state.take() {
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            use std::io::Write;
            w.flush()
        })
        .await
        .map_err(|e| CoreError::Internal(format!("prefix merge flush panicked: {e}")))??;
    }

    // Keep `.merged_idx` on disk (already updated to `total_segs` after flushing the final batch)
    // until `run_hls_dash_download` deletes the entire scratch directory after `mux_media_streams`
    // succeeds, so a failure/pause on a concurrent audio/subtitle track or during muxing never
    // discards an already-finished track on resume.
    Ok(next_idx)
}

#[allow(clippy::too_many_arguments)]
async fn download_segment_list(
    tasks: Vec<SegmentFetchTask>,
    merge_mode: TrackMergeMode,
    ffmpeg_bin: Option<&Path>,
    manifest_origin: &Url,
    proxy: Option<&ProxyConfig>,
    combined_out: &Path,
    download_id: uuid::Uuid,
    db: &StateDb,
    checkpoint_interval_ms: u64,
    client: &Client,
    headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    vault: &CredentialVault,
    limiter: &HierarchicalLimiter,
    max_connections_live: &Arc<AtomicU32>,
    max_connections_notify: &Arc<Notify>,
    gate: &MediaConcurrencyGate,
    telemetry: &Arc<ActiveTelemetry>,
    downloaded_acc: &Arc<AtomicU64>,
    cancel: &CancellationToken,
    max_retries: u32,
    retry_base_ms: u64,
) -> Result<(), CoreError> {
    if tasks.is_empty() {
        return Err(CoreError::Media(
            "media playlist contains zero segments".to_string(),
        ));
    }

    // Validate persisted segment resume manifest against expected (url, sequence, byte_range, key, init).
    // Any changed or missing-manifest segments on disk are purged so resume never stitches stale tracks.
    let manifest_file = PathBuf::from(format!("{}.segments.json", combined_out.display()));
    let manifest_eff = to_windows_extended_path(&manifest_file);
    let prior_entries: Vec<SegmentResumeEntry> = tokio::fs::read(&manifest_eff)
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let new_entries: Vec<SegmentResumeEntry> = tasks.iter().map(|t| t.resume_signature()).collect();

    for (idx, task) in tasks.iter().enumerate() {
        let matches_prior = prior_entries
            .get(idx)
            .is_some_and(|prev| prev == &new_entries[idx]);
        if !matches_prior {
            let _ = tokio::fs::remove_file(to_windows_extended_path(&task.out_path)).await;
        }
    }
    let manifest_bytes = serde_json::to_vec(&new_entries)
        .map_err(|e| CoreError::Internal(format!("serialize segment manifest: {e}")))?;
    let manifest_write_path = manifest_file.clone();
    tokio::task::spawn_blocking(move || write_bytes_to_path(&manifest_write_path, &manifest_bytes))
        .await
        .map_err(|e| CoreError::Internal(e.to_string()))??;

    let expected_specs: Vec<(
        PathBuf,
        Option<(String, Option<(u64, u64)>)>,
        bool,
    )> = tasks
        .iter()
        .map(|t| {
            (
                t.out_path.clone(),
                t.init_map.clone(),
                t.discontinuity_before,
            )
        })
        .collect();

    let distinct_inits: HashSet<&(String, Option<(u64, u64)>)> = expected_specs
        .iter()
        .filter_map(|(_, init_opt, _)| init_opt.as_ref())
        .collect();
    let has_discontinuity = expected_specs.iter().skip(1).any(|(_, _, d)| *d)
        || distinct_inits.len() > 1;
    let stream_prefix_merge = matches!(merge_mode, TrackMergeMode::Media) && !has_discontinuity;

    let merged_idx_path = PathBuf::from(format!("{}.merged_idx", combined_out.display()));
    let merged_idx_eff = to_windows_extended_path(&merged_idx_path);
    let combined_eff = to_windows_extended_path(combined_out);
    let all_entries_match = prior_entries.len() == new_entries.len() && prior_entries == new_entries;
    let resume_merged_idx: usize = if stream_prefix_merge && all_entries_match {
        tokio::fs::read_to_string(&merged_idx_eff)
            .await
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|&k| k <= tasks.len() && combined_eff.exists())
            .unwrap_or(0)
    } else {
        let _ = tokio::fs::remove_file(&merged_idx_eff).await;
        if stream_prefix_merge {
            let _ = tokio::fs::remove_file(&combined_eff).await;
        }
        0
    };
    if resume_merged_idx > 0
        && let Ok(meta) = tokio::fs::metadata(&combined_eff).await
        && meta.len() > 0
    {
        telemetry.add_cached_bytes(meta.len());
        let total = downloaded_acc.fetch_add(meta.len(), Ordering::Relaxed) + meta.len();
        telemetry.set_downloaded_bytes(total);
    }
    if stream_prefix_merge && resume_merged_idx == tasks.len() && combined_eff.exists() {
        return Ok(());
    }

    let key_cache: Arc<Mutex<HashMap<String, Arc<tokio::sync::OnceCell<[u8; 16]>>>>> =
        Arc::new(Mutex::new(HashMap::new()));

    // Fetch all distinct init maps (supports `#EXT-X-MAP`, AES-128 encrypted maps, DASH init, and mid-stream changes).
    const MAX_INIT_CACHE_TOTAL_BYTES: usize = 64 * 1024 * 1024;
    let mut init_cache: HashMap<(String, Option<(u64, u64)>), Vec<u8>> = HashMap::new();
    let mut init_cache_total_bytes: usize = 0;
    for task in &tasks {
        if let Some(ref init_key) = task.init_map
            && !init_cache.contains_key(init_key)
        {
            telemetry.active_connections.fetch_add(1, Ordering::Relaxed);
            let bytes_res = fetch_bytes_with_retry(
                client,
                &init_key.0,
                manifest_origin,
                proxy,
                init_key.1,
                MAX_MEDIA_INIT_MAP_BYTES,
                headers,
                cookies,
                vault,
                limiter,
                cancel,
                max_retries,
                retry_base_ms,
                |n| {
                    let total = downloaded_acc.fetch_add(n, Ordering::Relaxed) + n;
                    telemetry.set_downloaded_bytes(total);
                },
            )
            .await;
            telemetry.active_connections.fetch_sub(1, Ordering::Relaxed);
            let mut map_bytes = bytes_res?;
            if let Some(ref mk) = task.init_map_key {
                if mk.method == "AES-128" {
                    let is_plain_mp4 = map_bytes.get(4..8).is_some_and(|b| b == b"ftyp");
                    if !is_plain_mp4 {
                        let key_uri = mk.uri.as_deref().ok_or_else(|| {
                            CoreError::DrmProtected(
                                "AES-128 encrypted #EXT-X-MAP missing key URI".to_string(),
                            )
                        })?;
                        let key = fetch_or_cached_aes_key(
                            &key_cache,
                            client,
                            key_uri,
                            manifest_origin,
                            proxy,
                            headers,
                            cookies,
                            vault,
                            limiter,
                            cancel,
                            max_retries,
                            retry_base_ms,
                        )
                        .await?;
                        let iv = effective_segment_iv(mk, 0);
                        map_bytes = decrypt_aes_128_cbc_pkcs7(&map_bytes, &key, &iv)?;
                    }
                } else if mk.method != "NONE" {
                    return Err(CoreError::DrmProtected(format!(
                        "unsupported #EXT-X-MAP encryption method '{}'",
                        mk.method
                    )));
                }
            }
            init_cache_total_bytes = init_cache_total_bytes.saturating_add(map_bytes.len());
            if init_cache_total_bytes > MAX_INIT_CACHE_TOTAL_BYTES {
                return Err(CoreError::Media(format!(
                    "media init map cache exceeds {} MiB safety limit",
                    MAX_INIT_CACHE_TOTAL_BYTES / (1024 * 1024)
                )));
            }
            init_cache.insert(init_key.clone(), map_bytes);
        }
    }

    let batch_cancel = cancel.child_token();
    let in_flight = gate.in_flight.clone();
    let slot_released = gate.slot_released.clone();
    let total_tasks = tasks.len();

    let (prefix_queue, merger_handle) = if stream_prefix_merge && resume_merged_idx < total_tasks {
        let q = Arc::new(PrefixMergerQueue::new());
        let init_prefix = if resume_merged_idx == 0 {
            expected_specs
                .first()
                .and_then(|(_, init_opt, _)| init_opt.as_ref())
                .and_then(|k| init_cache.get(k).cloned())
        } else {
            None
        };
        let seg_paths: Vec<PathBuf> = expected_specs.iter().map(|(p, _, _)| p.clone()).collect();
        let handle = tokio::spawn(run_streaming_prefix_merger(
            combined_eff.clone(),
            merged_idx_eff.clone(),
            seg_paths,
            init_prefix,
            resume_merged_idx > 0,
            resume_merged_idx,
            q.clone(),
        ));
        (Some(q), Some(handle))
    } else {
        (None, None)
    };

    // Periodic SQLite checkpoint task so pausing/crashing mid-download preserves `downloaded_bytes`.
    let ckpt_cancel = batch_cancel.child_token();
    let ckpt_cancel_task = ckpt_cancel.clone();
    let ckpt_db = db.clone();
    let ckpt_acc = downloaded_acc.clone();
    let ckpt_ms = checkpoint_interval_ms.max(250);
    let ckpt_handle = tokio::spawn(async move {
        let mut last_saved = u64::MAX;
        let mut interval = tokio::time::interval(Duration::from_millis(ckpt_ms));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = ckpt_cancel_task.cancelled() => break,
                _ = interval.tick() => {
                    let cur = ckpt_acc.load(Ordering::Relaxed);
                    if cur != last_saved {
                        let _ = ckpt_db.checkpoint_segments_async(download_id, cur, Vec::new()).await;
                        last_saved = cur;
                    }
                }
            }
        }
    });

    // Bounded worker JoinSet (<= 32 live tasks) pulling segments lazily from `task_iter`.
    let mut workers: tokio::task::JoinSet<Result<(), CoreError>> = tokio::task::JoinSet::new();
    let mut task_iter = tasks.into_iter().enumerate().skip(resume_merged_idx).peekable();
    let mut first_err: Option<CoreError> = None;

    while task_iter.peek().is_some() {
        if batch_cancel.is_cancelled() {
            if first_err.is_none() {
                first_err = Some(CoreError::Cancelled);
            }
            break;
        }
        let cap = max_connections_live.load(Ordering::Relaxed).clamp(1, 32);
        let cur = in_flight.load(Ordering::Acquire);
        if (workers.len() as u32) < cap
            && cur < cap
            && in_flight
                .compare_exchange(cur, cur + 1, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            let Some((idx, task)) = task_iter.next() else {
                in_flight.fetch_sub(1, Ordering::AcqRel);
                slot_released.notify_waiters();
                break;
            };
            let worker_guard = ActiveWorkerGuard::new(
                in_flight.clone(),
                telemetry.clone(),
                slot_released.clone(),
            );
            let client = client.clone();
            let manifest_origin = manifest_origin.clone();
            let proxy_owned = proxy.cloned();
            let headers = headers.clone();
            let cookies = cookies.to_vec();
            let vault = vault.clone();
            let limiter = limiter.clone();
            let telemetry = telemetry.clone();
            let downloaded_acc = downloaded_acc.clone();
            let worker_cancel = batch_cancel.clone();
            let key_cache = key_cache.clone();
            let prefix_q_w = prefix_queue.clone();

            workers.spawn(async move {
                let mut guard = worker_guard;
                // Segment-level resume: reuse already downloaded non-empty segment file
                // without triggering a fake EWMA network speed spike.
                if let Ok(meta) = tokio::fs::metadata(to_windows_extended_path(&task.out_path)).await
                    && meta.len() > 0
                {
                    telemetry.add_cached_bytes(meta.len());
                    let total = downloaded_acc.fetch_add(meta.len(), Ordering::Relaxed) + meta.len();
                    telemetry.set_downloaded_bytes(total);
                    if let Some(ref q) = prefix_q_w {
                        q.push_ready(idx);
                    }
                    return Ok::<_, CoreError>(());
                }

                guard.mark_network_active();
                let tmp_path = task.out_path.with_extension("tmp");
                let res: Result<(), CoreError> = async {
                    match task.key.as_ref() {
                        Some(key_info) if key_info.method == "AES-128" => {
                            let key_uri = key_info.uri.as_deref().ok_or_else(|| {
                                CoreError::DrmProtected(
                                    "AES-128 HLS segment missing key URI".to_string(),
                                )
                            })?;
                            let key = fetch_or_cached_aes_key(
                                &key_cache,
                                &client,
                                key_uri,
                                &manifest_origin,
                                proxy_owned.as_ref(),
                                &headers,
                                &cookies,
                                &vault,
                                &limiter,
                                &worker_cancel,
                                max_retries,
                                retry_base_ms,
                            )
                            .await?;
                            let iv = effective_segment_iv(key_info, task.sequence);
                            fetch_and_decrypt_aes128_to_file_with_retry(
                                &client,
                                &task.url,
                                &manifest_origin,
                                proxy_owned.as_ref(),
                                task.byte_range,
                                MAX_DISK_SEGMENT_BYTES,
                                key,
                                iv,
                                &tmp_path,
                                &headers,
                                &cookies,
                                &vault,
                                &limiter,
                                &worker_cancel,
                                max_retries,
                                retry_base_ms,
                                |n| {
                                    let total = downloaded_acc.fetch_add(n, Ordering::Relaxed) + n;
                                    telemetry.set_downloaded_bytes(total);
                                },
                            )
                            .await?;
                            tokio::fs::rename(
                                to_windows_extended_path(&tmp_path),
                                to_windows_extended_path(&task.out_path),
                            )
                            .await?;
                        }
                        Some(key_info) if key_info.method != "NONE" => {
                            return Err(CoreError::DrmProtected(format!(
                                "unsupported HLS segment encryption method '{}'",
                                key_info.method
                            )));
                        }
                        _ => {
                            // Stream unencrypted segment directly to disk without full-segment RAM buffering.
                            fetch_to_file_with_retry(
                                &client,
                                &task.url,
                                &manifest_origin,
                                proxy_owned.as_ref(),
                                task.byte_range,
                                MAX_DISK_SEGMENT_BYTES,
                                &tmp_path,
                                &headers,
                                &cookies,
                                &vault,
                                &limiter,
                                &worker_cancel,
                                max_retries,
                                retry_base_ms,
                                |n| {
                                    let total = downloaded_acc.fetch_add(n, Ordering::Relaxed) + n;
                                    telemetry.set_downloaded_bytes(total);
                                },
                            )
                            .await?;
                            tokio::fs::rename(
                                to_windows_extended_path(&tmp_path),
                                to_windows_extended_path(&task.out_path),
                            )
                            .await?;
                        }
                    }
                    Ok(())
                }
                .await;

                if res.is_ok()
                    && let Some(ref q) = prefix_q_w
                {
                    q.push_ready(idx);
                }
                if res.is_err() {
                    worker_cancel.cancel();
                }
                res
            });
            continue;
        }

        tokio::select! {
            biased;
            _ = batch_cancel.cancelled() => {
                if first_err.is_none() {
                    first_err = Some(CoreError::Cancelled);
                }
                break;
            }
            Some(done) = workers.join_next(), if !workers.is_empty() => {
                match done {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        batch_cancel.cancel();
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                    Err(e) => {
                        batch_cancel.cancel();
                        if first_err.is_none() {
                            first_err = Some(CoreError::Internal(format!("segment task panicked: {e}")));
                        }
                    }
                }
            }
            _ = slot_released.notified() => {}
            _ = max_connections_notify.notified() => {}
        }
    }

    if first_err.is_some() {
        batch_cancel.cancel();
    }
    while let Some(done) = workers.join_next().await {
        match done {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                batch_cancel.cancel();
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
            Err(e) => {
                batch_cancel.cancel();
                if first_err.is_none() {
                    first_err = Some(CoreError::Internal(format!("segment task panicked: {e}")));
                }
            }
        }
    }

    if let Some(ref q) = prefix_queue {
        q.mark_finished();
    }
    if let Some(mh) = merger_handle {
        match mh.await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(CoreError::Internal(format!("prefix merge task panicked: {e}")));
                }
            }
        }
    } else if stream_prefix_merge && resume_merged_idx >= total_tasks {
        let _ = tokio::fs::remove_file(&merged_idx_eff).await;
    }

    ckpt_cancel.cancel();
    let _ = ckpt_handle.await;
    // Persist exact `downloaded_bytes` checkpoint to SQLite before returning (even on pause/error).
    let _ = db
        .checkpoint_segments_async(
            download_id,
            downloaded_acc.load(Ordering::Relaxed),
            Vec::new(),
        )
        .await;

    if let Some(err) = first_err {
        return Err(err);
    }

    match merge_mode {
        TrackMergeMode::SubtitleVtt => {
            let paths: Vec<PathBuf> = expected_specs.iter().map(|(p, _, _)| p.clone()).collect();
            let out_c = combined_out.to_path_buf();
            tokio::task::spawn_blocking(move || merge_vtt_segments(&paths, &out_c))
                .await
                .map_err(|e| CoreError::Internal(e.to_string()))??;
        }
        TrackMergeMode::SubtitleTtml => {
            let paths: Vec<PathBuf> = expected_specs.iter().map(|(p, _, _)| p.clone()).collect();
            let out_c = combined_out.to_path_buf();
            tokio::task::spawn_blocking(move || merge_ttml_segments(&paths, &out_c))
                .await
                .map_err(|e| CoreError::Internal(e.to_string()))??;
        }
        TrackMergeMode::Media if stream_prefix_merge => {
            // Contiguous prefix merger already assembled `combined_out` in-order during download.
        }
        TrackMergeMode::Media => {
            if has_discontinuity && let Some(ffmpeg) = ffmpeg_bin {
                // Split into contiguous codec/init runs and assemble cleanly with FFmpeg concat demuxer
                // using a single reusable 512 KiB copy buffer inside `spawn_blocking`.
                let prefix = combined_out
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("track")
                    .to_string();
                let parent = combined_out
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .to_path_buf();
                let specs_owned = expected_specs.clone();
                let init_owned = init_cache;
                let (part_files, concat_list_path) =
                    tokio::task::spawn_blocking(move || -> Result<(Vec<PathBuf>, PathBuf), CoreError> {
                        use std::io::{Read, Write};
                        let mut copy_buf = vec![0u8; 512 * 1024];
                        let mut part_files: Vec<PathBuf> = Vec::new();
                        let mut concat_lines = String::new();
                        let mut current_init: Option<&(String, Option<(u64, u64)>)> = None;
                        let mut part_idx = 0usize;
                        let mut cur_file: Option<std::io::BufWriter<std::fs::File>> = None;

                        for (idx, (seg_path, init_opt, discont)) in specs_owned.iter().enumerate() {
                            let need_new_part = idx == 0
                                || *discont
                                || (init_opt.is_some() && init_opt.as_ref() != current_init);
                            if need_new_part {
                                if let Some(mut f) = cur_file.take() {
                                    f.flush()?;
                                }
                                let part_name = format!("{prefix}_part_{part_idx:04}.bin");
                                let part_path = parent.join(&part_name);
                                let raw_f =
                                    std::fs::File::create(to_windows_extended_path(&part_path))?;
                                let mut f = std::io::BufWriter::with_capacity(256 * 1024, raw_f);
                                if let Some(init_key) = init_opt.as_ref()
                                    && let Some(init_bytes) = init_owned.get(init_key)
                                {
                                    f.write_all(init_bytes)?;
                                }
                                concat_lines.push_str(&format!("file '{part_name}'\n"));
                                part_files.push(part_path);
                                cur_file = Some(f);
                                current_init = init_opt.as_ref();
                                part_idx += 1;
                            }
                            if let Some(ref mut f) = cur_file {
                                let mut seg_file =
                                    std::fs::File::open(to_windows_extended_path(seg_path))?;
                                loop {
                                    let n = seg_file.read(&mut copy_buf)?;
                                    if n == 0 {
                                        break;
                                    }
                                    f.write_all(&copy_buf[..n])?;
                                }
                            }
                        }
                        if let Some(mut f) = cur_file.take() {
                            f.flush()?;
                        }

                        let concat_list_path = parent.join(format!("{prefix}_concat.txt"));
                        write_bytes_to_path(&concat_list_path, concat_lines.as_bytes())?;
                        Ok((part_files, concat_list_path))
                    })
                    .await
                    .map_err(|e| CoreError::Internal(e.to_string()))??;

                let concat_res =
                    run_ffmpeg_concat(ffmpeg, &concat_list_path, combined_out, cancel).await;
                let _ = tokio::fs::remove_file(to_windows_extended_path(&concat_list_path)).await;
                for pf in part_files {
                    let _ = tokio::fs::remove_file(to_windows_extended_path(&pf)).await;
                }
                concat_res?;
            } else {
                // Fast contiguous path: stream-copy ONLY expected segments (`0..expected_specs.len()`)
                // using a reusable 512 KiB buffer in `spawn_blocking`.
                let out_path = combined_out.to_path_buf();
                let specs_owned = expected_specs.clone();
                let init_owned = init_cache;
                tokio::task::spawn_blocking(move || -> Result<(), CoreError> {
                    use std::io::{Read, Write};
                    let raw_out = std::fs::File::create(to_windows_extended_path(&out_path))?;
                    let mut out_file = std::io::BufWriter::with_capacity(256 * 1024, raw_out);
                    let mut copy_buf = vec![0u8; 512 * 1024];
                    let mut last_init_key: Option<&(String, Option<(u64, u64)>)> = None;
                    for (seg_path, init_opt, _) in &specs_owned {
                        if let Some(init_key) = init_opt
                            && last_init_key != Some(init_key)
                        {
                            if let Some(init_bytes) = init_owned.get(init_key) {
                                out_file.write_all(init_bytes)?;
                            }
                            last_init_key = Some(init_key);
                        }
                        let mut seg_file =
                            std::fs::File::open(to_windows_extended_path(seg_path))?;
                        loop {
                            let n = seg_file.read(&mut copy_buf)?;
                            if n == 0 {
                                break;
                            }
                            out_file.write_all(&copy_buf[..n])?;
                        }
                    }
                    out_file.flush()?;
                    Ok(())
                })
                .await
                .map_err(|e| CoreError::Internal(e.to_string()))??;
            }
        }
    }

    // Best-effort purge of any stale segment files beyond `expected_specs.len()`.
    let prefix = combined_out
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("track");
    let parent = combined_out.parent().unwrap_or_else(|| Path::new("."));
    let mut extra_idx = expected_specs.len();
    loop {
        let stale = parent.join(format!("{prefix}_seg_{extra_idx:06}.bin"));
        if !to_windows_extended_path(&stale).exists() {
            break;
        }
        let _ = tokio::fs::remove_file(to_windows_extended_path(&stale)).await;
        extra_idx += 1;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn fetch_or_cached_aes_key(
    key_cache: &Arc<Mutex<HashMap<String, Arc<tokio::sync::OnceCell<[u8; 16]>>>>>,
    client: &Client,
    key_uri: &str,
    manifest_origin: &Url,
    proxy: Option<&ProxyConfig>,
    headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    vault: &CredentialVault,
    limiter: &HierarchicalLimiter,
    cancel: &CancellationToken,
    max_retries: u32,
    retry_base_ms: u64,
) -> Result<[u8; 16], CoreError> {
    let cell = {
        let mut guard = key_cache.lock().await;
        guard
            .entry(key_uri.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new()))
            .clone()
    };
    let key = cell
        .get_or_try_init(|| async {
            let fetched = fetch_bytes_with_retry(
                client,
                key_uri,
                manifest_origin,
                proxy,
                None,
                MAX_KEY_BYTES,
                headers,
                cookies,
                vault,
                limiter,
                cancel,
                max_retries,
                retry_base_ms,
                |_| {},
            )
            .await?;
            if fetched.len() != 16 {
                return Err(CoreError::Media(format!(
                    "invalid AES-128 key length {} from {}",
                    fetched.len(),
                    redact_url_userinfo(key_uri),
                )));
            }
            let mut key = [0u8; 16];
            key.copy_from_slice(&fetched);
            Ok(key)
        })
        .await?;
    Ok(*key)
}

/// Merges segmented HLS WebVTT playlists without duplicating `WEBVTT` / `X-TIMESTAMP-MAP` headers.
pub fn merge_vtt_segments(paths: &[PathBuf], out_path: &Path) -> Result<(), CoreError> {
    let mut merged = String::new();
    for (idx, seg_path) in paths.iter().enumerate() {
        let raw = std::fs::read(to_windows_extended_path(seg_path))?;
        let text_cow = String::from_utf8_lossy(&raw);
        let text = text_cow.strip_prefix('\u{FEFF}').unwrap_or(&text_cow);
        if idx == 0 {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                if !trimmed.starts_with("WEBVTT") {
                    merged.push_str("WEBVTT\n\n");
                }
                merged.push_str(trimmed);
                merged.push_str("\n\n");
            }
        } else {
            let cues_part = strip_webvtt_segment_header(text);
            if !cues_part.is_empty() {
                if merged.is_empty() {
                    merged.push_str("WEBVTT\n\n");
                }
                merged.push_str(cues_part);
                merged.push_str("\n\n");
            }
        }
    }
    write_bytes_to_path(out_path, merged.as_bytes())
}

fn strip_webvtt_segment_header(raw: &str) -> &str {
    let norm = raw.trim_start_matches(['\r', '\n']);
    if !norm.starts_with("WEBVTT") {
        return norm.trim();
    }
    // Skip through the first blank line terminating the segment header / X-TIMESTAMP-MAP block.
    if let Some(pos) = norm.find("\r\n\r\n") {
        return norm[pos + 4..].trim();
    }
    if let Some(pos) = norm.find("\n\n") {
        return norm[pos + 2..].trim();
    }
    ""
}

/// Merges segmented DASH TTML XML documents into a single valid `<tt>...<body>...</body></tt>` file.
pub fn merge_ttml_segments(paths: &[PathBuf], out_path: &Path) -> Result<(), CoreError> {
    let mut prefix: Option<String> = None;
    let mut suffix: String = "</body></tt>".to_string();
    let mut body_chunks = String::new();
    let mut raw_fallback = Vec::new();

    for seg_path in paths {
        let raw = std::fs::read(to_windows_extended_path(seg_path))?;
        let text = String::from_utf8_lossy(&raw);
        let lower = text.to_ascii_lowercase();
        if let Some(body_start) = lower.find("<body")
            && let Some(rel_gt) = text[body_start..].find('>')
        {
            let tag_str = &text[body_start..=body_start + rel_gt];
            let content_start = body_start + rel_gt + 1;
            if tag_str.ends_with("/>") {
                if prefix.is_none() {
                    let mut open_tag = tag_str.trim_end_matches("/>").trim_end().to_string();
                    open_tag.push('>');
                    prefix = Some(format!("{}{}", &text[..body_start], open_tag));
                }
                continue;
            }
            if let Some(body_end) = lower[content_start..].find("</body>") {
                let inner = &text[content_start..content_start + body_end];
                if prefix.is_none() {
                    prefix = Some(text[..content_start].to_string());
                    suffix = text[content_start + body_end..].to_string();
                }
                body_chunks.push_str(inner);
                body_chunks.push('\n');
                continue;
            }
        }
        raw_fallback.extend_from_slice(&raw);
    }

    if let Some(pre) = prefix {
        let mut combined = String::with_capacity(pre.len() + body_chunks.len() + suffix.len());
        combined.push_str(&pre);
        combined.push_str(&body_chunks);
        combined.push_str(&suffix);
        write_bytes_to_path(out_path, combined.as_bytes())
    } else {
        write_bytes_to_path(out_path, &raw_fallback)
    }
}

/// Executes a full HLS or DASH download (segment fetch + AES-128 decrypt + subtitles + `ffmpeg` muxing into `.zingpart`).
#[allow(clippy::too_many_arguments)]
pub async fn run_hls_dash_download(
    summary: &mut DownloadSummary,
    part_path: &Path,
    media_selection: Option<&MediaSelection>,
    ffmpeg_configured_path: Option<&str>,
    managed_tools_dir: Option<&Path>,
    resource_dir: Option<&Path>,
    client: &Client,
    proxy: Option<&ProxyConfig>,
    headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    db: &StateDb,
    vault: &CredentialVault,
    limiter: &HierarchicalLimiter,
    max_connections_live: &Arc<AtomicU32>,
    max_connections_notify: &Arc<Notify>,
    checkpoint_interval_ms: u64,
    telemetry: &Arc<ActiveTelemetry>,
    events_tx: &broadcast::Sender<ServerEvent>,
    cancel: &CancellationToken,
    max_retries: u32,
    retry_base_ms: u64,
) -> Result<(), CoreError> {
    let ffmpeg_bin =
        resolve_ffmpeg_binary_with_resources(ffmpeg_configured_path, managed_tools_dir, resource_dir)
            .map(|(p, _)| p)
            .ok_or_else(|| {
                CoreError::FfmpegMissing(
                    "ffmpeg.exe not found on PATH, in bundled tools, or in Settings; required to mux HLS/DASH streams"
                        .to_string(),
                )
            })?;

    let manifest_origin = parse_http_url(&summary.url)?;
    let (final_url, manifest_body) = fetch_text(
        client,
        &summary.url,
        &manifest_origin,
        proxy,
        headers,
        cookies,
        vault,
        Some(cancel),
    )
    .await?;
    let trimmed_manifest = manifest_body.trim_start();
    // Sniff manifest body FIRST so extensionless DASH manifests with `media_selection` are never misrouted to HLS.
    let is_hls = if trimmed_manifest.starts_with("#EXTM3U") {
        true
    } else if trimmed_manifest.starts_with('<') && trimmed_manifest.contains("<MPD") {
        false
    } else if final_url.to_ascii_lowercase().contains(".mpd") {
        false
    } else if final_url.to_ascii_lowercase().contains(".m3u8") {
        true
    } else {
        summary.source_kind != zing_ipc::SourceKind::Dash
    };

    let scratch_dir = PathBuf::from(&summary.save_dir).join(format!(".zing_{}", summary.id));
    tokio::fs::create_dir_all(to_windows_extended_path(&scratch_dir)).await?;

    let container = media_selection
        .map(|m| m.container.trim().to_ascii_lowercase())
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| "mp4".to_string());
    let audio_only = matches!(container.as_str(), "mp3" | "m4a")
        && media_selection
            .and_then(|m| m.video_variant_id.as_deref())
            .filter(|s| !s.trim().is_empty())
            .is_none();

    let downloaded_acc = Arc::new(AtomicU64::new(0));
    let shared_gate = MediaConcurrencyGate::new();
    let expected_duration_secs: Option<f64>;
    let video_track_file: Option<PathBuf>;
    let audio_track_file: Option<PathBuf>;
    let mut subtitle_files: Vec<PathBuf> = Vec::new();
    let requested_sub_ids: Vec<String> = media_selection
        .map(|m| m.subtitle_track_ids.clone())
        .unwrap_or_default();

    if is_hls {
        summary.source_kind = zing_ipc::SourceKind::Hls;
        let (video_pl_url, audio_pl_url, subtitle_pl_urls) = if is_master_playlist(&manifest_body) {
            let master = parse_master_playlist(&final_url, &manifest_body)?;
            if master.drm_protected {
                return Err(CoreError::DrmProtected(format!(
                    "{} DRM stream cannot be downloaded",
                    master.drm_system.as_deref().unwrap_or("Encrypted")
                )));
            }
            let selected_var = media_selection
                .and_then(|sel| sel.video_variant_id.as_deref())
                .and_then(|vid| master.variants.iter().find(|v| v.summary.variant_id == vid))
                .or_else(|| master.variants.first());

            let a_url = media_selection
                .and_then(|sel| sel.audio_track_id.as_deref())
                .and_then(|aid| {
                    master
                        .audio_renditions
                        .iter()
                        .find(|a| a.summary.track_id == aid)
                        .and_then(|a| a.playlist_url.clone())
                })
                .or_else(|| {
                    selected_var
                        .and_then(|v| v.audio_group.as_deref())
                        .and_then(|grp| {
                            master
                                .audio_renditions
                                .iter()
                                .find(|a| a.group_id == grp && a.is_default)
                                .or_else(|| {
                                    master.audio_renditions.iter().find(|a| a.group_id == grp)
                                })
                                .and_then(|a| a.playlist_url.clone())
                        })
                })
                .or_else(|| {
                    if audio_only {
                        master
                            .audio_renditions
                            .first()
                            .and_then(|a| a.playlist_url.clone())
                    } else {
                        None
                    }
                });

            // When `audio_only` is requested on a muxed master playlist with no separate
            // `#EXT-X-MEDIA:TYPE=AUDIO` track, fall back to the lowest-bandwidth muxed variant
            // so `ffmpeg -vn` extracts the embedded audio track cleanly.
            let v_url = if audio_only {
                if a_url.is_none() {
                    master.variants.last().map(|v| v.playlist_url.clone())
                } else {
                    None
                }
            } else {
                selected_var.map(|v| v.playlist_url.clone())
            };

            let sub_urls: Vec<(String, String)> = master
                .subtitle_renditions
                .iter()
                .filter(|s| requested_sub_ids.iter().any(|id| id == &s.summary.track_id))
                .filter_map(|s| {
                    s.playlist_url
                        .clone()
                        .map(|u| (u, s.summary.format.clone()))
                })
                .collect();

            (v_url, a_url, sub_urls)
        } else {
            (Some(final_url.clone()), None, Vec::new())
        };

        // Transition to Downloading (guard avoids duplicate StateChanged on proxy failover)
        if summary.state != DownloadState::Downloading {
            let prev = summary.state;
            summary.state = DownloadState::Downloading;
            summary.resumable = true;
            telemetry.set_state(DownloadState::Downloading);
            let _ = db
                .update_download_state_async(summary.id, DownloadState::Downloading, None, None)
                .await;
            crate::engine::emit_state_changed(events_tx, summary.id, prev, summary);
        }

        let shared_gate = &shared_gate;
        let ffmpeg_ref = &ffmpeg_bin;
        let manifest_origin_ref = &manifest_origin;
        let downloaded_acc_ref = &downloaded_acc;
        let scratch_ref = &scratch_dir;
        let summary_id = summary.id;

        let video_fut = async move {
            let Some(v_url) = video_pl_url else {
                return Ok::<(Option<PathBuf>, Option<f64>), CoreError>((None, None));
            };
            let (resolved_v_url, v_body) = fetch_text(
                client,
                &v_url,
                manifest_origin_ref,
                proxy,
                headers,
                cookies,
                vault,
                Some(cancel),
            )
            .await?;
            let v_pl = parse_media_playlist(&resolved_v_url, &v_body)?;
            if v_pl.drm_protected {
                return Err(CoreError::DrmProtected(format!(
                    "{} DRM stream cannot be downloaded",
                    v_pl.drm_system.as_deref().unwrap_or("Encrypted")
                )));
            }
            if v_pl.is_live {
                return Err(CoreError::Media(
                    "Live HLS streams without #EXT-X-ENDLIST cannot be downloaded as a finite file"
                        .to_string(),
                ));
            }
            let dur = (v_pl.total_duration_secs > 0.0).then_some(v_pl.total_duration_secs);
            let tasks = hls_segments_to_tasks(&v_pl.segments, scratch_ref, "video");
            let out_track = scratch_ref.join("video.bin");
            download_segment_list(
                tasks,
                TrackMergeMode::Media,
                Some(ffmpeg_ref),
                manifest_origin_ref,
                proxy,
                &out_track,
                summary_id,
                db,
                checkpoint_interval_ms,
                client,
                headers,
                cookies,
                vault,
                limiter,
                max_connections_live,
                max_connections_notify,
                shared_gate,
                telemetry,
                downloaded_acc_ref,
                cancel,
                max_retries,
                retry_base_ms,
            )
            .await?;
            Ok((Some(out_track), dur))
        };

        let audio_fut = async move {
            let Some(a_url) = audio_pl_url else {
                return Ok::<(Option<PathBuf>, Option<f64>), CoreError>((None, None));
            };
            let (resolved_a_url, a_body) = fetch_text(
                client,
                &a_url,
                manifest_origin_ref,
                proxy,
                headers,
                cookies,
                vault,
                Some(cancel),
            )
            .await?;
            let a_pl = parse_media_playlist(&resolved_a_url, &a_body)?;
            if a_pl.drm_protected {
                return Err(CoreError::DrmProtected(format!(
                    "{} DRM stream cannot be downloaded",
                    a_pl.drm_system.as_deref().unwrap_or("Encrypted")
                )));
            }
            if a_pl.is_live {
                return Err(CoreError::Media(
                    "Live HLS audio streams without #EXT-X-ENDLIST cannot be downloaded as a finite file"
                        .to_string(),
                ));
            }
            let dur = (a_pl.total_duration_secs > 0.0).then_some(a_pl.total_duration_secs);
            let tasks = hls_segments_to_tasks(&a_pl.segments, scratch_ref, "audio");
            let out_track = scratch_ref.join("audio.bin");
            download_segment_list(
                tasks,
                TrackMergeMode::Media,
                Some(ffmpeg_ref),
                manifest_origin_ref,
                proxy,
                &out_track,
                summary_id,
                db,
                checkpoint_interval_ms,
                client,
                headers,
                cookies,
                vault,
                limiter,
                max_connections_live,
                max_connections_notify,
                shared_gate,
                telemetry,
                downloaded_acc_ref,
                cancel,
                max_retries,
                retry_base_ms,
            )
            .await?;
            Ok((Some(out_track), dur))
        };

        let subs_fut = futures_util::future::try_join_all(
            subtitle_pl_urls.into_iter().enumerate().map(|(sub_idx, (sub_url, sub_fmt))| async move {
                let (resolved_sub_url, sub_body) = fetch_text(
                    client,
                    &sub_url,
                    manifest_origin_ref,
                    proxy,
                    headers,
                    cookies,
                    vault,
                    Some(cancel),
                )
                .await?;
                let (ext, sub_merge_mode) = if sub_fmt.eq_ignore_ascii_case("ttml") {
                    ("ttml", TrackMergeMode::SubtitleTtml)
                } else {
                    ("vtt", TrackMergeMode::SubtitleVtt)
                };
                let out_sub = scratch_ref.join(format!("sub_{sub_idx}.{ext}"));
                if sub_body.trim_start().starts_with("#EXTM3U") {
                    let s_pl = parse_media_playlist(&resolved_sub_url, &sub_body)?;
                    if !s_pl.segments.is_empty() {
                        let tasks = hls_segments_to_tasks(
                            &s_pl.segments,
                            scratch_ref,
                            &format!("sub{sub_idx}"),
                        );
                        download_segment_list(
                            tasks,
                            sub_merge_mode,
                            None,
                            manifest_origin_ref,
                            proxy,
                            &out_sub,
                            summary_id,
                            db,
                            checkpoint_interval_ms,
                            client,
                            headers,
                            cookies,
                            vault,
                            limiter,
                            max_connections_live,
                            max_connections_notify,
                            shared_gate,
                            telemetry,
                            downloaded_acc_ref,
                            cancel,
                            max_retries,
                            retry_base_ms,
                        )
                        .await?;
                        return Ok::<Option<PathBuf>, CoreError>(Some(out_sub));
                    }
                } else if !sub_body.trim().is_empty() {
                    let out_sub_c = out_sub.clone();
                    let bytes = sub_body.into_bytes();
                    tokio::task::spawn_blocking(move || write_bytes_to_path(&out_sub_c, &bytes))
                        .await
                        .map_err(|e| CoreError::Internal(e.to_string()))??;
                    return Ok(Some(out_sub));
                }
                Ok(None)
            }),
        );

        let ((v_file, v_dur), (a_file, a_dur), subs_res) =
            tokio::try_join!(video_fut, audio_fut, subs_fut)?;
        expected_duration_secs = v_dur.or(a_dur);
        video_track_file = v_file;
        audio_track_file = a_file;
        subtitle_files.extend(subs_res.into_iter().flatten());
    } else {
        summary.source_kind = zing_ipc::SourceKind::Dash;
        let mpd_meta = parse_mpd_metadata_only(&final_url, &manifest_body)?;
        if mpd_meta.drm_protected {
            return Err(CoreError::DrmProtected(format!(
                "{} DRM stream cannot be downloaded",
                mpd_meta.drm_system.as_deref().unwrap_or("Encrypted")
            )));
        }
        if mpd_meta.is_live {
            return Err(CoreError::Media(
                "Live DASH (type=\"dynamic\") streams cannot be downloaded as a finite file"
                    .to_string(),
            ));
        }

        let selected_audio_id = media_selection
            .and_then(|sel| sel.audio_track_id.as_deref())
            .and_then(|aid| {
                mpd_meta
                    .audio_tracks
                    .iter()
                    .find(|(a, _)| a.track_id == aid)
            })
            .or_else(|| mpd_meta.audio_tracks.first())
            .map(|(a, _)| a.track_id.clone());

        let selected_video_id = if audio_only {
            if selected_audio_id.is_none() {
                mpd_meta
                    .video_variants
                    .last()
                    .map(|(v, _)| v.variant_id.clone())
            } else {
                None
            }
        } else {
            media_selection
                .and_then(|sel| sel.video_variant_id.as_deref())
                .and_then(|vid| {
                    mpd_meta
                        .video_variants
                        .iter()
                        .find(|(v, _)| v.variant_id == vid)
                })
                .or_else(|| mpd_meta.video_variants.first())
                .map(|(v, _)| v.variant_id.clone())
        };

        let selected_sub_ids: Vec<String> = mpd_meta
            .subtitle_tracks
            .iter()
            .filter(|(s, _)| requested_sub_ids.iter().any(|id| id == &s.track_id))
            .map(|(s, _)| s.track_id.clone())
            .collect();

        let mut selected_ids = HashSet::new();
        if let Some(ref vid) = selected_video_id {
            selected_ids.insert(vid.clone());
        }
        if let Some(ref aid) = selected_audio_id {
            selected_ids.insert(aid.clone());
        }
        for sid in &selected_sub_ids {
            selected_ids.insert(sid.clone());
        }

        let mpd = parse_mpd_for_representations(&final_url, &manifest_body, &selected_ids)?;
        expected_duration_secs = mpd.duration_seconds;

        let selected_audio = selected_audio_id.as_deref().and_then(|aid| {
            mpd.audio_tracks
                .iter()
                .find(|(a, _)| a.track_id == aid)
                .map(|(_, rep)| rep.clone())
        });

        let selected_video = selected_video_id.as_deref().and_then(|vid| {
            mpd.video_variants
                .iter()
                .find(|(v, _)| v.variant_id == vid)
                .map(|(_, rep)| rep.clone())
        });

        let selected_subs: Vec<(String, crate::media::dash::DashRepresentation)> = mpd
            .subtitle_tracks
            .iter()
            .filter(|(s, _)| selected_sub_ids.iter().any(|id| id == &s.track_id))
            .map(|(s, rep)| (s.format.clone(), rep.clone()))
            .collect();

        if summary.state != DownloadState::Downloading {
            let prev = summary.state;
            summary.state = DownloadState::Downloading;
            summary.resumable = true;
            telemetry.set_state(DownloadState::Downloading);
            let _ = db
                .update_download_state_async(summary.id, DownloadState::Downloading, None, None)
                .await;
            crate::engine::emit_state_changed(events_tx, summary.id, prev, summary);
        }

        let shared_gate = &shared_gate;
        let ffmpeg_ref = &ffmpeg_bin;
        let manifest_origin_ref = &manifest_origin;
        let downloaded_acc_ref = &downloaded_acc;
        let scratch_ref = &scratch_dir;
        let summary_id = summary.id;

        let video_fut = async move {
            let Some(v_rep) = selected_video else {
                return Ok::<Option<PathBuf>, CoreError>(None);
            };
            let init_map = v_rep.init_url.map(|u| (u, None));
            let tasks: Vec<SegmentFetchTask> = v_rep
                .segments
                .iter()
                .enumerate()
                .map(|(idx, seg)| SegmentFetchTask {
                    url: seg.url.clone(),
                    byte_range: None,
                    key: None,
                    sequence: idx as u64,
                    init_map: init_map.clone(),
                    init_map_key: None,
                    discontinuity_before: false,
                    out_path: scratch_ref.join(format!("video_seg_{idx:06}.bin")),
                })
                .collect();
            let out_track = scratch_ref.join("video.bin");
            download_segment_list(
                tasks,
                TrackMergeMode::Media,
                Some(ffmpeg_ref),
                manifest_origin_ref,
                proxy,
                &out_track,
                summary_id,
                db,
                checkpoint_interval_ms,
                client,
                headers,
                cookies,
                vault,
                limiter,
                max_connections_live,
                max_connections_notify,
                shared_gate,
                telemetry,
                downloaded_acc_ref,
                cancel,
                max_retries,
                retry_base_ms,
            )
            .await?;
            Ok(Some(out_track))
        };

        let audio_fut = async move {
            let Some(a_rep) = selected_audio else {
                return Ok::<Option<PathBuf>, CoreError>(None);
            };
            let init_map = a_rep.init_url.map(|u| (u, None));
            let tasks: Vec<SegmentFetchTask> = a_rep
                .segments
                .iter()
                .enumerate()
                .map(|(idx, seg)| SegmentFetchTask {
                    url: seg.url.clone(),
                    byte_range: None,
                    key: None,
                    sequence: idx as u64,
                    init_map: init_map.clone(),
                    init_map_key: None,
                    discontinuity_before: false,
                    out_path: scratch_ref.join(format!("audio_seg_{idx:06}.bin")),
                })
                .collect();
            let out_track = scratch_ref.join("audio.bin");
            download_segment_list(
                tasks,
                TrackMergeMode::Media,
                Some(ffmpeg_ref),
                manifest_origin_ref,
                proxy,
                &out_track,
                summary_id,
                db,
                checkpoint_interval_ms,
                client,
                headers,
                cookies,
                vault,
                limiter,
                max_connections_live,
                max_connections_notify,
                shared_gate,
                telemetry,
                downloaded_acc_ref,
                cancel,
                max_retries,
                retry_base_ms,
            )
            .await?;
            Ok(Some(out_track))
        };

        let subs_fut = futures_util::future::try_join_all(
            selected_subs
                .into_iter()
                .enumerate()
                .filter(|(_, (_, sub_rep))| !sub_rep.segments.is_empty())
                .map(|(sub_idx, (sub_fmt, sub_rep))| async move {
                    let (ext, sub_merge_mode) = if sub_fmt.eq_ignore_ascii_case("ttml") {
                        ("ttml", TrackMergeMode::SubtitleTtml)
                    } else {
                        ("vtt", TrackMergeMode::SubtitleVtt)
                    };
                    let init_map = sub_rep.init_url.map(|u| (u, None));
                    let tasks: Vec<SegmentFetchTask> = sub_rep
                        .segments
                        .iter()
                        .enumerate()
                        .map(|(idx, seg)| SegmentFetchTask {
                            url: seg.url.clone(),
                            byte_range: None,
                            key: None,
                            sequence: idx as u64,
                            init_map: init_map.clone(),
                            init_map_key: None,
                            discontinuity_before: false,
                            out_path: scratch_ref.join(format!("sub{sub_idx}_seg_{idx:06}.bin")),
                        })
                        .collect();
                    let out_sub = scratch_ref.join(format!("sub_{sub_idx}.{ext}"));
                    download_segment_list(
                        tasks,
                        sub_merge_mode,
                        None,
                        manifest_origin_ref,
                        proxy,
                        &out_sub,
                        summary_id,
                        db,
                        checkpoint_interval_ms,
                        client,
                        headers,
                        cookies,
                        vault,
                        limiter,
                        max_connections_live,
                        max_connections_notify,
                        shared_gate,
                        telemetry,
                        downloaded_acc_ref,
                        cancel,
                        max_retries,
                        retry_base_ms,
                    )
                    .await?;
                    Ok::<PathBuf, CoreError>(out_sub)
                }),
        );

        let (v_file, a_file, subs_res) = tokio::try_join!(video_fut, audio_fut, subs_fut)?;
        video_track_file = v_file;
        audio_track_file = a_file;
        subtitle_files.extend(subs_res);
    }

    // Transition -> Merging
    let prev = summary.state;
    summary.state = DownloadState::Merging;
    summary.downloaded_bytes = downloaded_acc.load(Ordering::Relaxed);
    telemetry.set_state(DownloadState::Merging);
    telemetry.set_stage_pct(Some(0.0));
    let _ = db
        .update_download_state_async(summary.id, DownloadState::Merging, None, None)
        .await;
    crate::engine::emit_state_changed(events_tx, summary.id, prev, summary);

    let telemetry_mux = telemetry.clone();
    mux_media_streams(
        MuxRequest {
            ffmpeg_bin: &ffmpeg_bin,
            video_input: video_track_file.as_deref(),
            audio_input: audio_track_file.as_deref(),
            subtitle_inputs: &subtitle_files,
            output_path: part_path,
            container: &container,
            expected_duration_secs,
        },
        cancel.clone(),
        move |pct| {
            telemetry_mux.set_stage_pct(Some(pct));
        },
    )
    .await?;

    if let Ok(meta) = tokio::fs::metadata(to_windows_extended_path(part_path)).await {
        summary.total_bytes = Some(meta.len());
        summary.downloaded_bytes = meta.len();
        telemetry.set_total_bytes(Some(meta.len()));
        telemetry.set_downloaded_bytes(meta.len());
    }
    telemetry.set_stage_pct(None);

    let _ = tokio::fs::remove_dir_all(to_windows_extended_path(&scratch_dir)).await;
    Ok(())
}

fn hls_segments_to_tasks(
    segments: &[HlsSegment],
    scratch_dir: &Path,
    prefix: &str,
) -> Vec<SegmentFetchTask> {
    segments
        .iter()
        .enumerate()
        .map(|(idx, seg)| SegmentFetchTask {
            url: seg.url.clone(),
            byte_range: seg.byte_range,
            key: seg.key.clone(),
            sequence: seg.sequence,
            init_map: seg
                .init_map_url
                .clone()
                .map(|u| (u, seg.init_map_byte_range)),
            init_map_key: seg.init_map_key.clone(),
            discontinuity_before: seg.discontinuity,
            out_path: scratch_dir.join(format!("{prefix}_seg_{idx:06}.bin")),
        })
        .collect()
}

#[cfg(test)]
mod p0_4_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn p0_4_aes128_blocks_ssrf_and_scopes_vault_and_empty_domain_cookies() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = crate::storage::db::StateDb::open_with_save_dir(
            &tmp.path().join("db.sqlite"),
            tmp.path(),
        )
        .unwrap();
        let client = crate::net::build_http_client().unwrap();
        let vault = db.vault().unwrap();
        let limiter = HierarchicalLimiter::new(
            Arc::new(crate::limiter::TokenBucket::new(None)),
            Arc::new(crate::limiter::TokenBucket::new(None)),
            Arc::new(crate::limiter::TokenBucket::new(None)),
        );
        let cancel = CancellationToken::new();

        // 1. Public manifest trying to fetch AES-128 segment from loopback must fail SSRF guard.
        let public_origin = Url::parse("https://cdn.example.invalid/master.m3u8").unwrap();
        let ssrf_err = fetch_and_decrypt_aes128_to_file_with_retry(
            &client,
            "http://127.0.0.1:9/secret.ts",
            &public_origin,
            None,
            None,
            1024 * 1024,
            [0x11; 16],
            [0x22; 16],
            &tmp.path().join("ssrf.bin"),
            &HashMap::new(),
            &[],
            &vault,
            &limiter,
            &cancel,
            0,
            10,
            |_| {},
        )
        .await
        .expect_err("AES-128 fetch from public manifest to loopback must fail SSRF");
        assert!(
            matches!(ssrf_err, CoreError::InvalidUrl(_)),
            "expected InvalidUrl SSRF block, got {ssrf_err:?}"
        );

        // 2. Cross-origin AES-128 segment must NOT receive Authorization, X-API-Key,
        //    empty-domain host-only cookies, or CredentialVault basic auth!
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_foreign = listener.local_addr().unwrap();
        let foreign_origin = format!("http://{addr_foreign}/seg.ts");
        let saw_secret = Arc::new(std::sync::Mutex::new(None::<String>));
        let saw_secret_srv = Arc::clone(&saw_secret);

        let srv = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            *saw_secret_srv.lock().unwrap() = Some(req);
            // Return 401 so if vault WERE passed it would retry with Basic auth!
            let _ = stream
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"foreign\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
        });

        let origin_a = Url::parse("http://127.0.0.1:1/manifest.m3u8").unwrap();
        let mut hdrs = HashMap::new();
        hdrs.insert("Authorization".to_string(), "Bearer top-secret".to_string());
        hdrs.insert("X-API-Key".to_string(), "api-secret".to_string());
        let cookies = vec![CookieSpec {
            name: "host_only".to_string(),
            value: "cookie-secret".to_string(),
            domain: String::new(),
            path: "/".to_string(),
            secure: false,
            http_only: true,
            host_only: false,
            expires_at_ms: None,
        }];
        vault
            .save(&crate::storage::vault::CredentialEntry {
                scope: crate::storage::vault::CredentialScope::Site,
                host: addr_foreign.ip().to_string(),
                realm: "foreign".to_string(),
                scheme: Some(zing_ipc::AuthScheme::Basic),
                domain: Some(format!("http://{addr_foreign}")),
                username: "vault_user".to_string(),
                password: "vault_password".to_string(),
            })
            .unwrap();

        let err = fetch_and_decrypt_aes128_to_file_with_retry(
            &client,
            &foreign_origin,
            &origin_a,
            None,
            None,
            1024 * 1024,
            [0x11; 16],
            [0x22; 16],
            &tmp.path().join("foreign.bin"),
            &hdrs,
            &cookies,
            &vault,
            &limiter,
            &cancel,
            0,
            10,
            |_| {},
        )
        .await
        .expect_err("expected 401 since cross-origin vault must be withheld");
        assert!(
            matches!(err, CoreError::HttpStatus { status: 401, .. }),
            "expected HttpStatus 401 without vault auto-auth, got {err:?}"
        );
        let _ = srv.await;
        let raw_req = saw_secret.lock().unwrap().clone().unwrap().to_ascii_lowercase();
        assert!(!raw_req.contains("top-secret"), "Authorization leaked: {raw_req}");
        assert!(!raw_req.contains("api-secret"), "X-API-Key leaked: {raw_req}");
        assert!(!raw_req.contains("cookie-secret"), "empty-domain cookie leaked: {raw_req}");
    }

    #[tokio::test]
    async fn p1_1_prefix_merge_retains_merged_idx_and_skips_completed_track_on_resume() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = crate::storage::db::StateDb::open_with_save_dir(
            &tmp.path().join("db.sqlite"),
            tmp.path(),
        )
        .unwrap();
        let client = crate::net::build_http_client().unwrap();
        let vault = db.vault().unwrap();
        let limiter = HierarchicalLimiter::new(
            Arc::new(crate::limiter::TokenBucket::new(None)),
            Arc::new(crate::limiter::TokenBucket::new(None)),
            Arc::new(crate::limiter::TokenBucket::new(None)),
        );
        let cancel = CancellationToken::new();

        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let h = Arc::clone(&hits_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    h.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let body = b"segment-payload-bytes";
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                });
            }
        });

        let scratch = tmp.path().join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let combined = scratch.join("video.bin");
        let tasks = vec![
            SegmentFetchTask {
                url: format!("http://{addr}/v0.ts"),
                byte_range: None,
                key: None,
                sequence: 0,
                init_map: None,
                init_map_key: None,
                discontinuity_before: false,
                out_path: scratch.join("v_seg_000000.bin"),
            },
            SegmentFetchTask {
                url: format!("http://{addr}/v1.ts"),
                byte_range: None,
                key: None,
                sequence: 1,
                init_map: None,
                init_map_key: None,
                discontinuity_before: false,
                out_path: scratch.join("v_seg_000001.bin"),
            },
        ];
        let manifest_origin = Url::parse(&format!("http://{addr}/master.m3u8")).unwrap();
        let max_conns = Arc::new(std::sync::atomic::AtomicU32::new(2));
        let notify = Arc::new(tokio::sync::Notify::new());
        let gate = MediaConcurrencyGate::new();
        let dl_id = uuid::Uuid::now_v7();
        let telemetry = Arc::new(ActiveTelemetry::new(
            dl_id,
            None,
            0,
            zing_ipc::DownloadState::Downloading,
        ));
        let dl_acc = Arc::new(std::sync::atomic::AtomicU64::new(0));

        // Attempt 1: downloads both segments and merges into `video.bin`.
        download_segment_list(
            tasks.clone(),
            TrackMergeMode::Media,
            None,
            &manifest_origin,
            None,
            &combined,
            dl_id,
            &db,
            1000,
            &client,
            &HashMap::new(),
            &[],
            &vault,
            &limiter,
            &max_conns,
            &notify,
            &gate,
            &telemetry,
            &dl_acc,
            &cancel,
            0,
            10,
        )
        .await
        .expect("attempt 1 completes");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
        let merged_idx_file = PathBuf::from(format!("{}.merged_idx", combined.display()));
        assert!(merged_idx_file.exists(), ".merged_idx must remain in scratch until mux succeeds");
        assert_eq!(std::fs::read_to_string(&merged_idx_file).unwrap().trim(), "2");

        // Attempt 2 (resume after sibling audio track failure): 0 HTTP requests for video!
        hits.store(0, std::sync::atomic::Ordering::SeqCst);
        download_segment_list(
            tasks,
            TrackMergeMode::Media,
            None,
            &manifest_origin,
            None,
            &combined,
            dl_id,
            &db,
            1000,
            &client,
            &HashMap::new(),
            &[],
            &vault,
            &limiter,
            &max_conns,
            &notify,
            &gate,
            &telemetry,
            &dl_acc,
            &cancel,
            0,
            10,
        )
        .await
        .expect("attempt 2 fast-paths completed video track");
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "completed video track must issue 0 HTTP requests on resume"
        );
        assert_eq!(
            std::fs::read(&combined).unwrap(),
            b"segment-payload-bytessegment-payload-bytes"
        );

        srv.abort();
    }

    #[tokio::test]
    async fn streaming_prefix_merger_survives_segment_0_stall_over_150_segments() {
        let tmp = tempfile::TempDir::new().unwrap();
        let scratch = tmp.path().join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();

        let total = 151usize;
        let mut seg_paths = Vec::with_capacity(total);
        let mut expected = Vec::new();
        for i in 0..total {
            let p = scratch.join(format!("seg_{i:04}.bin"));
            let data = format!("S{i:04}|");
            std::fs::write(&p, data.as_bytes()).unwrap();
            expected.extend_from_slice(data.as_bytes());
            seg_paths.push(p);
        }

        let combined = scratch.join("out.bin");
        let merged_idx = scratch.join("out.bin.merged_idx");
        let q = Arc::new(PrefixMergerQueue::new());
        let merger = tokio::spawn(run_streaming_prefix_merger(
            combined.clone(),
            merged_idx.clone(),
            seg_paths,
            None,
            false,
            0,
            q.clone(),
        ));

        // Segments 1..=150 complete while segment 0 is still stalled/retrying.
        for i in 1..total {
            q.push_ready(i);
            if i % 32 == 0 {
                tokio::task::yield_now().await;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Now segment 0 completes and merger finishes cleanly with zero lost wakeups.
        q.push_ready(0);
        q.mark_finished();

        let merged_count = tokio::time::timeout(Duration::from_secs(5), merger)
            .await
            .expect("merger did not deadlock")
            .expect("join")
            .expect("merge ok");
        assert_eq!(merged_count, total);
        assert_eq!(std::fs::read(&combined).unwrap(), expected);
        assert_eq!(std::fs::read_to_string(&merged_idx).unwrap(), total.to_string());
    }

    #[tokio::test]
    async fn hls_byterange_handles_open_ended_206_and_rejects_wrong_start() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let seg0 = b"0123456789ABCDEF";
        let key = [0x42u8; 16];
        let enc_ct = vec![0x33u8; 16];
        let (iv, seg1) = (0u8..=255)
            .find_map(|b| {
                let mut iv_try = [0x11u8; 16];
                iv_try[15] = b;
                decrypt_aes_128_cbc_pkcs7(&enc_ct, &key, &iv_try)
                    .ok()
                    .filter(|pt| !pt.is_empty())
                    .map(|pt| (iv_try, pt))
            })
            .expect("valid PKCS#7 IV");

        let mut full_blob = Vec::new();
        full_blob.extend_from_slice(seg0);
        full_blob.extend_from_slice(&enc_ct);
        full_blob.extend_from_slice(b"TRAILING_BYTES_PAST_RANGE_END");
        let blob_arc = Arc::new(full_blob);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let blob = blob_arc.clone();
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                    let mut start = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0
                            || line == "\r\n"
                            || line == "\n"
                        {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("range")
                            && let Some(spec) = v.trim().strip_prefix("bytes=")
                            && let Some((s, _)) = spec.split_once('-')
                            && let Ok(parsed) = s.trim().parse::<usize>()
                        {
                            start = parsed;
                        }
                    }
                    let total = blob.len();
                    if path == "/wrong-start" {
                        // Lie about start offset (always 0)
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{total}\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n",
                            total - 1
                        );
                        let _ = w.write_all(hdr.as_bytes()).await;
                        let _ = w.write_all(&blob).await;
                        return;
                    }
                    // Open-ended 206: honors `start`, ignores `end`, streams to EOF
                    let slice = &blob[start..];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        total - 1,
                        slice.len()
                    );
                    if w.write_all(hdr.as_bytes()).await.is_ok() {
                        let _ = w.write_all(slice).await;
                    }
                });
            }
        });

        let tmp = tempfile::TempDir::new().unwrap();
        let db = crate::storage::db::StateDb::open_with_save_dir(
            &tmp.path().join("db.sqlite"),
            tmp.path(),
        )
        .unwrap();
        let client = Client::new();
        let origin = Url::parse(&format!("http://{addr}/")).unwrap();
        let vault = db.vault().unwrap();
        let limiter = HierarchicalLimiter::new(
            Arc::new(crate::limiter::TokenBucket::new(None)),
            Arc::new(crate::limiter::TokenBucket::new(None)),
            Arc::new(crate::limiter::TokenBucket::new(None)),
        );
        let cancel = CancellationToken::new();

        // 1. fetch_bytes_with_retry on open-ended 206
        let got_bytes = fetch_bytes_with_retry(
            &client,
            &format!("http://{addr}/open"),
            &origin,
            None,
            Some((0, seg0.len() as u64)),
            1024 * 1024,
            &HashMap::new(),
            &[],
            &vault,
            &limiter,
            &cancel,
            0,
            10,
            |_| {},
        )
        .await
        .expect("fetch_bytes open-ended 206");
        assert_eq!(got_bytes, seg0);

        // 2. fetch_to_file_with_retry on open-ended 206
        let plain_path = tmp.path().join("plain.bin");
        fetch_to_file_with_retry(
            &client,
            &format!("http://{addr}/open"),
            &origin,
            None,
            Some((0, seg0.len() as u64)),
            1024 * 1024,
            &plain_path,
            &HashMap::new(),
            &[],
            &vault,
            &limiter,
            &cancel,
            0,
            10,
            |_| {},
        )
        .await
        .expect("fetch_to_file open-ended 206");
        assert_eq!(std::fs::read(&plain_path).unwrap(), seg0);

        // 3. fetch_and_decrypt_aes128_to_file_with_retry on open-ended 206
        let dec_path = tmp.path().join("dec.bin");
        fetch_and_decrypt_aes128_to_file_with_retry(
            &client,
            &format!("http://{addr}/open"),
            &origin,
            None,
            Some((seg0.len() as u64, enc_ct.len() as u64)),
            1024 * 1024,
            key,
            iv,
            &dec_path,
            &HashMap::new(),
            &[],
            &vault,
            &limiter,
            &cancel,
            0,
            10,
            |_| {},
        )
        .await
        .expect("fetch_aes128 open-ended 206");
        assert_eq!(std::fs::read(&dec_path).unwrap(), seg1);

        // 4. Rejects 206 with mismatched Content-Range start offset
        let err = fetch_bytes_with_retry(
            &client,
            &format!("http://{addr}/wrong-start"),
            &origin,
            None,
            Some((seg0.len() as u64, enc_ct.len() as u64)),
            1024 * 1024,
            &HashMap::new(),
            &[],
            &vault,
            &limiter,
            &cancel,
            0,
            10,
            |_| {},
        )
        .await
        .expect_err("wrong start must fail");
        assert!(
            matches!(err, CoreError::Media(ref m) if m.contains("Content-Range start")),
            "unexpected error: {err:?}"
        );

        srv.abort();
    }

    #[tokio::test]
    async fn validate_media_target_ssrf_enforces_public_origin_and_fails_closed() {
        let public_origin = Url::parse("https://cdn.example.com/master.m3u8").expect("origin");
        let local_origin = Url::parse("http://127.0.0.1:8080/master.m3u8").expect("local origin");

        for blocked in [
            "http://169.254.169.254/latest/meta-data/",
            "http://127.0.0.1/seg.ts",
        ] {
            let target = Url::parse(blocked).expect("target");
            let err = validate_media_target_ssrf(&public_origin, &target, None)
                .await
                .expect_err("public origin must block private/loopback target");
            assert!(matches!(err, CoreError::InvalidUrl(_)), "unexpected error: {err:?}");
        }

        let unresolvable = Url::parse("https://nonexistent.invalid/seg.ts").expect("target");
        let err = validate_media_target_ssrf(&public_origin, &unresolvable, None)
            .await
            .expect_err("public origin must fail closed on unresolvable host");
        assert!(matches!(err, CoreError::Network(_)), "unexpected error: {err:?}");

        let loopback_target = Url::parse("http://127.0.0.1/seg.ts").expect("target");
        validate_media_target_ssrf(&local_origin, &loopback_target, None)
            .await
            .expect("loopback manifest origin must still allow loopback targets");
    }
}
