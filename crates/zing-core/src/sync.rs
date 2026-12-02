use std::collections::HashMap;
use std::path::Path;

use chrono::Utc;
use http::header::{
    CONTENT_LENGTH, CONTENT_RANGE, ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED, RANGE,
    USER_AGENT,
};
use reqwest::{Client, Method, StatusCode};
use url::Url;
use zing_ipc::{CookieSpec, ProxyConfig, SyncTrackedUrl, sanitize_error_text};

use crate::error::CoreError;
use crate::grabber::compute_next_sync_ms;
use crate::net::probe::{apply_request_headers, parse_content_range_total, send_http_with_auth};
use crate::storage::vault::CredentialVault;

/// Conditional freshness check result for a tracked URL (`If-None-Match` / `If-Modified-Since` / `HEAD`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConditionalProbeOutcome {
    pub updated: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_length: Option<u64>,
    pub reason: String,
}

/// Checks whether `item.url` has changed since its last recorded `ETag`, `Last-Modified`, or
/// `Content-Length` using conditional `HEAD` (with `GET Range: bytes=0-0` fallback for servers
/// rejecting `HEAD`).
///
/// Guarantees zero redundant re-downloads when the server returns `304 Not Modified` or identical
/// strong validators (`ETag` / `Last-Modified`) and the local file is already present.
pub async fn check_url_freshness(
    client: &Client,
    item: &SyncTrackedUrl,
    local_file_exists: bool,
    proxy: Option<&ProxyConfig>,
    vault: Option<&CredentialVault>,
) -> Result<ConditionalProbeOutcome, CoreError> {
    let empty_headers = HashMap::new();
    check_url_freshness_with_context(
        client,
        item,
        local_file_exists,
        proxy,
        vault,
        &empty_headers,
        &[],
    )
    .await
}

/// Checks whether `item.url` has changed, forwarding custom request headers, scoped cookies,
/// proxy configuration, and vault credentials through [`send_http_with_auth`].
pub async fn check_url_freshness_with_context(
    client: &Client,
    item: &SyncTrackedUrl,
    local_file_exists: bool,
    proxy: Option<&ProxyConfig>,
    vault: Option<&CredentialVault>,
    custom_headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
) -> Result<ConditionalProbeOutcome, CoreError> {
    let parsed = Url::parse(item.url.trim())
        .map_err(|e| CoreError::InvalidUrl(sanitize_error_text(&e.to_string())))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(CoreError::InvalidUrl(
            "Periodic sync supports http:// and https:// URLs".to_string(),
        ));
    }

    let send_conditional = |method: Method, add_range: bool| {
        let mut hdrs = apply_request_headers(http::HeaderMap::new(), custom_headers, cookies, &parsed);
        if !hdrs.contains_key(USER_AGENT) {
            hdrs.insert(
                USER_AGENT,
                http::HeaderValue::from_static(concat!("Zing/", env!("CARGO_PKG_VERSION"))),
            );
        }
        if local_file_exists {
            if let Some(ref etag) = item.last_etag
                && let Ok(hv) = http::HeaderValue::from_str(etag)
            {
                hdrs.insert(IF_NONE_MATCH, hv);
            }
            if let Some(ref lm) = item.last_modified
                && let Ok(hv) = http::HeaderValue::from_str(lm)
            {
                hdrs.insert(IF_MODIFIED_SINCE, hv);
            }
        }
        if add_range {
            hdrs.insert(RANGE, http::HeaderValue::from_static("bytes=0-0"));
        }
        send_http_with_auth(client, method, &parsed, hdrs, proxy, vault)
    };

    let mut resp = send_conditional(Method::HEAD, false).await?;

    if matches!(
        resp.status(),
        StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED
    ) {
        resp = send_conditional(Method::GET, true).await?;
    }

    let status = resp.status();
    if status == StatusCode::NOT_MODIFIED && local_file_exists {
        return Ok(ConditionalProbeOutcome {
            updated: false,
            etag: item.last_etag.clone(),
            last_modified: item.last_modified.clone(),
            content_length: item.last_content_length,
            reason: "304 Not Modified".to_string(),
        });
    }

    if !status.is_success() {
        return Err(CoreError::HttpStatus {
            status: status.as_u16(),
            message: status
                .canonical_reason()
                .unwrap_or("HTTP error")
                .to_string(),
        });
    }

    let new_etag = resp
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let new_lm = resp
        .headers()
        .get(LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let new_len = if status == StatusCode::PARTIAL_CONTENT {
        resp.headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range_total)
    } else {
        resp.headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
    };

    if !local_file_exists || item.last_status == "never" {
        return Ok(ConditionalProbeOutcome {
            updated: true,
            etag: new_etag,
            last_modified: new_lm,
            content_length: new_len,
            reason: "Initial sync or local file missing".to_string(),
        });
    }

    // Compare ETag first (strongest validator)
    if let (Some(prev_e), Some(cur_e)) = (&item.last_etag, &new_etag) {
        let unchanged = prev_e == cur_e;
        return Ok(ConditionalProbeOutcome {
            updated: !unchanged,
            etag: new_etag,
            last_modified: new_lm.or_else(|| item.last_modified.clone()),
            content_length: new_len.or(item.last_content_length),
            reason: if unchanged {
                "ETag unchanged".to_string()
            } else {
                "ETag changed".to_string()
            },
        });
    }

    // Fall back to Last-Modified (+ Content-Length when available)
    if let (Some(prev_lm), Some(cur_lm)) = (&item.last_modified, &new_lm) {
        let len_same = match (item.last_content_length, new_len) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        let unchanged = prev_lm == cur_lm && len_same;
        return Ok(ConditionalProbeOutcome {
            updated: !unchanged,
            etag: new_etag.or_else(|| item.last_etag.clone()),
            last_modified: new_lm,
            content_length: new_len.or(item.last_content_length),
            reason: if unchanged {
                "Last-Modified unchanged".to_string()
            } else {
                "Last-Modified or size changed".to_string()
            },
        });
    }

    // If neither ETag nor Last-Modified is provided, compare Content-Length if both known.
    if let (Some(a), Some(b)) = (item.last_content_length, new_len)
        && a == b
    {
        return Ok(ConditionalProbeOutcome {
            updated: false,
            etag: new_etag,
            last_modified: new_lm,
            content_length: new_len,
            reason: "Content-Length unchanged".to_string(),
        });
    }

    Ok(ConditionalProbeOutcome {
        updated: true,
        etag: new_etag,
        last_modified: new_lm,
        content_length: new_len,
        reason: "Remote metadata changed or validators unavailable".to_string(),
    })
}

/// Normalizes a `SyncTrackedUrl` before persisting (assigning ID, default save_dir, and `next_sync_ms`).
pub fn normalize_sync_item(mut item: SyncTrackedUrl, default_save_dir: &Path) -> SyncTrackedUrl {
    let now_ms = Utc::now().timestamp_millis();
    if item.id.trim().is_empty() {
        item.id = uuid::Uuid::now_v7().to_string();
    }
    if item.save_dir.trim().is_empty() {
        item.save_dir = default_save_dir.to_string_lossy().into_owned();
    }
    if item.queue_id.trim().is_empty() {
        item.queue_id = "sync".to_string();
    }
    if item.last_status.trim().is_empty() {
        item.last_status = "never".to_string();
    }
    if item.created_at_ms == 0 {
        item.created_at_ms = now_ms;
    }
    if item.sync.enabled && item.sync.next_sync_ms.is_none() {
        item.sync.next_sync_ms = compute_next_sync_ms(&item.sync, now_ms);
    } else if !item.sync.enabled {
        item.sync.next_sync_ms = None;
    }
    item
}
