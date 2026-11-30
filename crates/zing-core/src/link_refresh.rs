use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use http::{HeaderMap, HeaderValue};
use reqwest::header::RANGE;
use reqwest::{Client, Method, StatusCode};
use url::Url;
use zing_ipc::{
    CookieSpec, LinkRefreshWatcherInfo, ProbeResult, ProxyConfig, SegmentSpan, sanitize_error_text,
};

use crate::error::CoreError;
use crate::net::probe::{apply_request_headers, send_http_with_auth};
use crate::storage::vault::CredentialVault;

/// Default time-to-live (10 minutes) for an armed `LinkRefreshWatcher`.
pub const DEFAULT_REFRESH_TTL_MS: i64 = 10 * 60 * 1000;

/// Minimum committed byte length at offset 0 required to run the 64-byte canary check.
pub const CANARY_LEN: usize = 64;

/// Candidate metadata scored against an armed `LinkRefreshWatcher`.
#[derive(Debug, Clone)]
pub struct RefreshCandidate<'a> {
    pub url: &'a str,
    pub tab_url: Option<&'a str>,
    pub suggested_filename: Option<&'a str>,
    pub probe: &'a ProbeResult,
}

/// Evaluates whether an incoming intercepted download matches an armed `LinkRefreshWatcher`
/// per `docs/PROTOCOL.md` §4.2, returning a confidence score `0..=100` (or `None` if hard
/// safety constraints fail).
pub fn score_refresh_candidate(
    watcher: &LinkRefreshWatcherInfo,
    candidate: &RefreshCandidate<'_>,
) -> Option<u32> {
    // Hard requirement 1: Server must advertise byte-range resume (`206 Partial Content`).
    if !candidate.probe.resumable {
        return None;
    }

    // Hard requirement 2: When both sizes are known, `Content-Length` must match exactly.
    if let (Some(expected_len), Some(actual_len)) = (watcher.total_bytes, candidate.probe.total_bytes)
        && expected_len != actual_len
    {
        return None;
    }

    let mut score: u32 = 0;

    // +50: Strong ETag match (ignoring weak `W/` ETags)
    if let (Some(w_etag), Some(c_etag)) = (watcher.etag.as_deref(), candidate.probe.etag.as_deref())
    {
        let w = w_etag.trim();
        let c = c_etag.trim();
        if !w.is_empty() && !w.starts_with("W/") && !c.starts_with("W/") && w == c {
            score += 50;
        }
    }

    // +30: Normalized `source_page_url` origin + path matches `tab_url`
    if let (Some(src), Some(tab)) = (watcher.source_page_url.as_deref(), candidate.tab_url)
        && normalized_origin_and_path(src) == normalized_origin_and_path(tab)
    {
        score += 30;
    }

    // +25: Normalized filename or URL basename matches `watcher.filename`
    let watcher_name = watcher.filename.trim().to_ascii_lowercase();
    let cand_probe_name = candidate.probe.filename.trim().to_ascii_lowercase();
    let cand_suggested = candidate
        .suggested_filename
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let cand_url_base = url_basename(candidate.url).to_ascii_lowercase();

    if !watcher_name.is_empty()
        && (cand_probe_name == watcher_name
            || cand_suggested == watcher_name
            || cand_url_base == watcher_name)
    {
        score += 25;
    } else if same_extension(&watcher_name, &cand_probe_name)
        || same_extension(&watcher_name, &cand_suggested)
    {
        // +15: Same file extension when filename carries a rotating server token/prefix
        score += 15;
    }

    Some(score.min(100))
}

fn normalized_origin_and_path(raw: &str) -> Option<(String, String)> {
    let parsed = Url::parse(raw).ok()?;
    let origin = parsed.origin().ascii_serialization();
    let path = parsed.path().trim_end_matches('/').to_string();
    Some((origin, path))
}

fn url_basename(raw: &str) -> String {
    Url::parse(raw)
        .ok()
        .and_then(|u| {
            u.path_segments()
                .and_then(|mut s| s.next_back())
                .map(ToString::to_string)
        })
        .unwrap_or_default()
}

fn same_extension(a: &str, b: &str) -> bool {
    let ext_a = Path::new(a).extension().and_then(|e| e.to_str());
    let ext_b = Path::new(b).extension().and_then(|e| e.to_str());
    matches!((ext_a, ext_b), (Some(ea), Some(eb)) if !ea.is_empty() && ea.eq_ignore_ascii_case(eb))
}

/// Computes the byte offsets to verify with 64-byte canary probes given persisted segment spans.
/// Only offsets guaranteed to have been written to `.zingpart` (within committed ranges of
/// segments) are sampled, avoiding sparse zero holes from unstarted segments.
pub fn select_canary_offsets(segments: &[SegmentSpan], total_downloaded: u64) -> Vec<u64> {
    let mut offsets = Vec::new();
    let seg0_committed = segments
        .iter()
        .find(|s| s.start_byte == 0)
        .map(|s| s.downloaded_bytes)
        .unwrap_or(total_downloaded);

    if seg0_committed >= CANARY_LEN as u64 {
        offsets.push(0);
    }

    // If > 1 MiB committed across segments, also sample 64 bytes near the end of the highest
    // committed segment range (strictly inside its written bytes).
    if total_downloaded > 1024 * 1024
        && let Some(best) = segments
            .iter()
            .filter(|s| s.downloaded_bytes >= CANARY_LEN as u64)
            .max_by_key(|s| s.start_byte + s.downloaded_bytes)
    {
        let tail_offset = best.start_byte + best.downloaded_bytes - CANARY_LEN as u64;
        if tail_offset > 0 && !offsets.contains(&tail_offset) {
            offsets.push(tail_offset);
        }
    }

    offsets
}

/// Mandatory 64-byte canary integrity check (`docs/PROTOCOL.md` §4.2):
/// Before swapping a download's URL and writing new bytes into `.zingpart`, fetches
/// `Range: bytes=<offset>-<offset+63>` from `candidate_url` and verifies byte-for-byte
/// equality against the existing `.zingpart` bytes on disk.
#[allow(clippy::too_many_arguments)]
pub async fn verify_canary_integrity(
    client: &Client,
    candidate_url: &str,
    headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    proxy: Option<&ProxyConfig>,
    vault: Option<&CredentialVault>,
    part_path: &Path,
    segments: &[SegmentSpan],
    total_downloaded: u64,
) -> Result<(), CoreError> {
    let offsets = select_canary_offsets(segments, total_downloaded);
    if offsets.is_empty() {
        return Ok(());
    }

    let file_len = match tokio::fs::metadata(part_path).await {
        Ok(m) => m.len(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(CoreError::Io(e)),
    };
    for offset in offsets {
        if offset + CANARY_LEN as u64 > file_len {
            continue;
        }
        let path_clone = part_path.to_path_buf();
        let disk_bytes = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
            let mut f = std::fs::File::open(&path_clone)?;
            f.seek(SeekFrom::Start(offset))?;
            let mut buf = vec![0u8; CANARY_LEN];
            f.read_exact(&mut buf)?;
            Ok(buf)
        })
        .await
        .map_err(|e| CoreError::Internal(format!("canary disk read join error: {e}")))??;

        let parsed = Url::parse(candidate_url)
            .map_err(|e| CoreError::InvalidUrl(format!("invalid canary URL: {e}")))?;
        let mut req_headers = apply_request_headers(HeaderMap::new(), headers, cookies, &parsed);
        let range_val = format!("bytes={}-{}", offset, offset + CANARY_LEN as u64 - 1);
        req_headers.insert(
            RANGE,
            HeaderValue::from_str(&range_val)
                .map_err(|e| CoreError::Internal(format!("invalid canary Range header: {e}")))?,
        );

        let mut resp = send_http_with_auth(
            client,
            Method::GET,
            &parsed,
            req_headers,
            proxy,
            vault,
        )
        .await?;

        if resp.status() != StatusCode::PARTIAL_CONTENT {
            return Err(CoreError::HttpStatus {
                status: resp.status().as_u16(),
                message: sanitize_error_text(&format!(
                    "canary range check expected HTTP 206 Partial Content, got {}",
                    resp.status()
                )),
            });
        }

        // Stream strictly up to `CANARY_LEN` bytes so a misbehaving server ignoring the Range end
        // can never cause unbounded RAM allocation.
        let mut remote_bytes = Vec::with_capacity(CANARY_LEN);
        while remote_bytes.len() < CANARY_LEN {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    let take = (CANARY_LEN - remote_bytes.len()).min(chunk.len());
                    remote_bytes.extend_from_slice(&chunk[..take]);
                }
                Ok(None) => break,
                Err(e) => {
                    return Err(CoreError::Network(sanitize_error_text(&e.to_string())));
                }
            }
        }

        if remote_bytes.len() < CANARY_LEN || remote_bytes[..CANARY_LEN] != disk_bytes[..] {
            return Err(CoreError::ChecksumMismatch {
                expected: hex::encode(&disk_bytes),
                actual: hex::encode(&remote_bytes[..remote_bytes.len().min(CANARY_LEN)]),
            });
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;
    use zing_ipc::CategoryKind;

    fn sample_probe(total: Option<u64>, resumable: bool, etag: Option<&str>, name: &str) -> ProbeResult {
        ProbeResult {
            final_url: format!("https://cdn.example.com/fresh/{name}?sig=new"),
            filename: name.to_string(),
            total_bytes: total,
            resumable,
            etag: etag.map(ToString::to_string),
            last_modified: None,
            content_type: Some("application/zip".to_string()),
            category: CategoryKind::Compressed,
            disk_free_bytes: None,
            duplicate_of_id: None,
        }
    }

    #[test]
    fn scores_matching_candidates_and_rejects_size_or_non_resumable_mismatch() {
        let watcher = LinkRefreshWatcherInfo {
            download_id: Uuid::now_v7(),
            source_page_url: Some("https://example.com/downloads/release".to_string()),
            filename: "studio-v2.zip".to_string(),
            total_bytes: Some(10_485_760),
            etag: Some("\"abc-123\"".to_string()),
            armed_at_ms: 1000,
            expires_at_ms: 601_000,
        };

        // Full match: ETag (+50) + tab_url (+30) + filename (+25) -> clamped to 100
        let probe_ok = sample_probe(Some(10_485_760), true, Some("\"abc-123\""), "studio-v2.zip");
        let score = score_refresh_candidate(
            &watcher,
            &RefreshCandidate {
                url: &probe_ok.final_url,
                tab_url: Some("https://example.com/downloads/release?ref=1"),
                suggested_filename: Some("studio-v2.zip"),
                probe: &probe_ok,
            },
        );
        assert_eq!(score, Some(100));

        // Tab + filename match without ETag -> 55 (>= 50 auto-match)
        let probe_no_etag = sample_probe(Some(10_485_760), true, None, "studio-v2.zip");
        let score2 = score_refresh_candidate(
            &watcher,
            &RefreshCandidate {
                url: &probe_no_etag.final_url,
                tab_url: Some("https://example.com/downloads/release/"),
                suggested_filename: Some("studio-v2.zip"),
                probe: &probe_no_etag,
            },
        );
        assert_eq!(score2, Some(55));

        // Different Content-Length -> rejected (None)
        let probe_wrong_size = sample_probe(Some(999), true, Some("\"abc-123\""), "studio-v2.zip");
        assert_eq!(
            score_refresh_candidate(
                &watcher,
                &RefreshCandidate {
                    url: &probe_wrong_size.final_url,
                    tab_url: Some("https://example.com/downloads/release"),
                    suggested_filename: Some("studio-v2.zip"),
                    probe: &probe_wrong_size,
                }
            ),
            None
        );

        // Non-resumable -> rejected (None)
        let probe_no_range = sample_probe(Some(10_485_760), false, Some("\"abc-123\""), "studio-v2.zip");
        assert_eq!(
            score_refresh_candidate(
                &watcher,
                &RefreshCandidate {
                    url: &probe_no_range.final_url,
                    tab_url: Some("https://example.com/downloads/release"),
                    suggested_filename: Some("studio-v2.zip"),
                    probe: &probe_no_range,
                }
            ),
            None
        );
    }

    #[test]
    fn canary_offsets_sample_only_committed_ranges() {
        let segs = vec![
            SegmentSpan {
                index: 0,
                start_byte: 0,
                end_byte: 1_048_576,
                downloaded_bytes: 512_000,
                active: false,
            },
            SegmentSpan {
                index: 1,
                start_byte: 1_048_576,
                end_byte: 2_097_152,
                downloaded_bytes: 700_000,
                active: false,
            },
        ];
        let offsets = select_canary_offsets(&segs, 1_212_000);
        assert_eq!(offsets, vec![0, 1_048_576 + 700_000 - 64]);
    }
}
