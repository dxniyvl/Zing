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

/// Cheap local pre-filter evaluated before issuing an HTTP/FTP `probe_download` for armed
/// `LinkRefreshWatcher`s so unrelated browser downloads never incur a remote probe stall.
pub fn might_match_any_refresh_watcher(
    watchers: &[LinkRefreshWatcherInfo],
    url: &str,
    tab_url: Option<&str>,
    suggested_filename: Option<&str>,
    content_length: Option<u64>,
) -> bool {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let cand_tab = tab_url.and_then(normalized_origin_and_path);
    let cand_suggested = suggested_filename
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let cand_url_base = url_basename(url).to_ascii_lowercase();
    let cand_has_filename_hint = !cand_suggested.is_empty() || !cand_url_base.is_empty();

    for w in watchers {
        if w.expires_at_ms > 0 && w.expires_at_ms <= now_ms {
            continue;
        }
        if let (Some(expected_len), Some(actual_len)) = (w.total_bytes, content_length)
            && actual_len > 0
            && expected_len != actual_len
        {
            continue;
        }

        let tab_matches = match (w.source_page_url.as_deref(), cand_tab.as_ref()) {
            (Some(src), Some(cand)) => normalized_origin_and_path(src).as_ref() == Some(cand),
            _ => false,
        };
        if tab_matches {
            return true;
        }

        let w_name = w.filename.trim().to_ascii_lowercase();
        let name_or_ext_matches = !w_name.is_empty()
            && (cand_suggested == w_name
                || cand_url_base == w_name
                || same_extension(&w_name, &cand_suggested)
                || same_extension(&w_name, &cand_url_base));
        if name_or_ext_matches {
            return true;
        }

        if !cand_has_filename_hint && w.etag.as_deref().is_some_and(|e| !e.trim().is_empty()) {
            return true;
        }
    }
    false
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
/// Selects `(offset, len)` canary ranges guaranteed to have been written to `.zingpart`
/// (strictly inside committed segment ranges), covering short `< 64`-byte files and cases where
/// segment 0 has 0 committed bytes while later segments already wrote data.
pub fn select_canary_ranges(segments: &[SegmentSpan], total_downloaded: u64) -> Vec<(u64, usize)> {
    let mut ranges: Vec<(u64, usize)> = Vec::new();
    if total_downloaded == 0 {
        return ranges;
    }

    if segments.is_empty() {
        let len = total_downloaded.min(CANARY_LEN as u64) as usize;
        if len > 0 {
            ranges.push((0, len));
        }
        return ranges;
    }

    // 1. Prefer segment 0 if committed, else the lowest-offset segment with any committed bytes.
    let first_seg = segments
        .iter()
        .find(|s| s.start_byte == 0 && s.downloaded_bytes > 0)
        .or_else(|| {
            segments
                .iter()
                .filter(|s| s.downloaded_bytes > 0)
                .min_by_key(|s| s.start_byte)
        });
    if let Some(seg) = first_seg {
        let len = seg.downloaded_bytes.min(CANARY_LEN as u64) as usize;
        if len > 0 {
            ranges.push((seg.start_byte, len));
        }
    }

    // 2. When >= 128 bytes are committed, also sample up to 64 bytes at the tail of the highest
    //    committed segment range so files with all-zero/identical headers are still verified.
    if total_downloaded >= 128
        && let Some(best) = segments
            .iter()
            .filter(|s| s.downloaded_bytes > 0)
            .max_by_key(|s| s.start_byte + s.downloaded_bytes)
    {
        let tail_len = best.downloaded_bytes.min(CANARY_LEN as u64) as usize;
        let tail_offset = best.start_byte + best.downloaded_bytes - tail_len as u64;
        if !ranges.iter().any(|(o, _)| *o == tail_offset) {
            ranges.push((tail_offset, tail_len));
        }
    }

    ranges
}

/// Selects start, middle, and tail canary ranges across `[0, prefix_len)` when adopting an orphan
/// `.zingpart` prefix under `ResumeExisting`, catching non-sparse/exFAT files that have valid
/// header bytes (or start+tail) but zero-filled or corrupted middle/tails.
pub fn select_orphan_prefix_canary_ranges(prefix_len: u64) -> Vec<(u64, usize)> {
    let mut ranges = Vec::new();
    if prefix_len == 0 {
        return ranges;
    }
    let sample = CANARY_LEN as u64;
    ranges.push((0, prefix_len.min(sample) as usize));
    if prefix_len >= sample * 3 {
        let mid_off = prefix_len / 2 - sample / 2;
        if !ranges.iter().any(|(o, _)| *o == mid_off) {
            ranges.push((mid_off, CANARY_LEN));
        }
    }
    if prefix_len >= sample * 2 {
        let tail_off = prefix_len - sample;
        if !ranges.iter().any(|(o, _)| *o == tail_off) {
            ranges.push((tail_off, CANARY_LEN));
        }
    }
    ranges
}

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
/// `Range: bytes=<offset>-<offset+len-1>` from `candidate_url`, validates `206 Partial Content`
/// and `Content-Range`, and verifies byte-for-byte equality against `.zingpart` on disk.
pub(crate) fn validate_identity_content_encoding(headers: &HeaderMap) -> Result<(), CoreError> {
    if let Some(val) = headers.get(reqwest::header::CONTENT_ENCODING) {
        let s = val.to_str().unwrap_or("<non-ascii>").trim().to_ascii_lowercase();
        if !s.is_empty() && s != "identity" {
            return Err(CoreError::RemoteFileChanged {
                expected: "identity Content-Encoding for byte-range response".to_string(),
                actual: format!("Content-Encoding: {s}"),
            });
        }
    }
    Ok(())
}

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
    expected_total: Option<u64>,
) -> Result<(), CoreError> {
    let ranges = select_canary_ranges(segments, total_downloaded);
    verify_canary_ranges(
        client,
        candidate_url,
        headers,
        cookies,
        proxy,
        vault,
        part_path,
        &ranges,
        expected_total,
    )
    .await
}

/// Verifies every `(offset, len)` byte range in `ranges` against `part_path` on disk via HTTP
/// `206 Partial Content` requests.
#[allow(clippy::too_many_arguments)]
pub async fn verify_canary_ranges(
    client: &Client,
    candidate_url: &str,
    headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    proxy: Option<&ProxyConfig>,
    vault: Option<&CredentialVault>,
    part_path: &Path,
    ranges: &[(u64, usize)],
    expected_total: Option<u64>,
) -> Result<(), CoreError> {
    if ranges.is_empty() {
        return Ok(());
    }

    let eff_part_path = crate::storage::file::to_windows_extended_path(part_path);
    let file_len = tokio::fs::metadata(&eff_part_path)
        .await
        .map_err(|e| {
            CoreError::RemoteFileChanged {
                expected: "existing .zingpart for canary verification".to_string(),
                actual: format!("unable to stat .zingpart: {e}"),
            }
        })?
        .len();

    for &(offset, len) in ranges {
        if offset.saturating_add(len as u64) > file_len {
            return Err(CoreError::RemoteFileChanged {
                expected: format!("at least {} bytes in .zingpart", offset + len as u64),
                actual: format!("truncated .zingpart ({file_len} bytes)"),
            });
        }
        let path_clone = eff_part_path.clone();
        let disk_bytes = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
            let mut f = std::fs::File::open(&path_clone)?;
            f.seek(SeekFrom::Start(offset))?;
            let mut buf = vec![0u8; len];
            f.read_exact(&mut buf)?;
            Ok(buf)
        })
        .await
        .map_err(|e| CoreError::Internal(format!("canary disk read join error: {e}")))??;

        let parsed = Url::parse(candidate_url)
            .map_err(|e| CoreError::InvalidUrl(format!("invalid canary URL: {e}")))?;
        let mut req_headers = apply_request_headers(HeaderMap::new(), headers, cookies, &parsed);
        let range_val = format!("bytes={}-{}", offset, offset + len as u64 - 1);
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

        validate_identity_content_encoding(resp.headers())?;

        // Require and validate `Content-Range` on every 206 canary response.
        let cr_raw = resp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| CoreError::RemoteFileChanged {
                expected: format!("Content-Range starting at {offset}"),
                actual: "<missing Content-Range>".to_string(),
            })?;
        match crate::net::probe::parse_content_range(cr_raw) {
            Some(cr) => {
                if cr.start != offset {
                    return Err(CoreError::RemoteFileChanged {
                        expected: format!("Content-Range starting at {offset}"),
                        actual: format!("Content-Range starting at {}", cr.start),
                    });
                }
                if let (Some(exp_total), Some(act_total)) = (expected_total, cr.total)
                    && exp_total != act_total
                {
                    return Err(CoreError::RemoteFileChanged {
                        expected: format!("Content-Range total={exp_total}"),
                        actual: format!("Content-Range total={act_total}"),
                    });
                }
            }
            None => {
                return Err(CoreError::RemoteFileChanged {
                    expected: format!("valid Content-Range starting at {offset}"),
                    actual: format!("malformed Content-Range '{cr_hdr}'", cr_hdr = cr_raw),
                });
            }
        }

        // Stream strictly up to `len` bytes so a misbehaving server ignoring the Range end
        // can never cause unbounded RAM allocation.
        let mut remote_bytes = Vec::with_capacity(len);
        while remote_bytes.len() < len {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    let take = (len - remote_bytes.len()).min(chunk.len());
                    remote_bytes.extend_from_slice(&chunk[..take]);
                }
                Ok(None) => break,
                Err(e) => {
                    return Err(CoreError::Network(sanitize_error_text(&e.to_string())));
                }
            }
        }

        if remote_bytes.len() < len || remote_bytes[..len] != disk_bytes[..] {
            return Err(CoreError::ChecksumMismatch {
                expected: hex::encode(&disk_bytes),
                actual: hex::encode(&remote_bytes[..remote_bytes.len().min(len)]),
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

    #[test]
    fn prefilter_skips_unrelated_and_expired_watchers() {
        let now = chrono::Utc::now().timestamp_millis();
        let active = LinkRefreshWatcherInfo {
            download_id: Uuid::now_v7(),
            source_page_url: Some("https://example.com/releases".to_string()),
            filename: "archive.zip".to_string(),
            total_bytes: Some(1000),
            etag: Some("\"etag-1\"".to_string()),
            armed_at_ms: now - 1000,
            expires_at_ms: now + 60_000,
        };
        let expired = LinkRefreshWatcherInfo {
            expires_at_ms: now - 10,
            ..active.clone()
        };

        // Expired watcher never triggers probe
        assert!(!might_match_any_refresh_watcher(
            &[expired],
            "https://cdn.other.net/archive.zip",
            Some("https://example.com/releases"),
            Some("archive.zip"),
            Some(1000),
        ));

        // Unrelated file & tab & size skipped locally
        assert!(!might_match_any_refresh_watcher(
            &[active.clone()],
            "https://cdn.other.net/wallpaper.png",
            Some("https://photos.other.net/gallery"),
            Some("wallpaper.png"),
            Some(5000),
        ));

        // Matching tab hint or filename hint triggers probe
        assert!(might_match_any_refresh_watcher(
            &[active.clone()],
            "https://cdn.other.net/download?id=9",
            Some("https://example.com/releases"),
            None,
            None,
        ));
        assert!(might_match_any_refresh_watcher(
            &[active],
            "https://cdn.other.net/archive.zip?sig=2",
            None,
            None,
            None,
        ));
    }

    #[test]
    fn select_orphan_prefix_canary_ranges_covers_start_middle_and_tail() {
        assert!(select_orphan_prefix_canary_ranges(0).is_empty());
        assert_eq!(select_orphan_prefix_canary_ranges(32), vec![(0, 32)]);
        assert_eq!(
            select_orphan_prefix_canary_ranges(128),
            vec![(0, 64), (64, 64)]
        );
        assert_eq!(
            select_orphan_prefix_canary_ranges(192),
            vec![(0, 64), (64, 64), (128, 64)]
        );
        assert_eq!(
            select_orphan_prefix_canary_ranges(65_536),
            vec![(0, 64), (32_768 - 32, 64), (65_536 - 64, 64)]
        );
    }

    #[test]
    fn validate_identity_content_encoding_rejects_compressed_responses() {
        let mut hdrs = HeaderMap::new();
        assert!(validate_identity_content_encoding(&hdrs).is_ok());

        hdrs.insert(
            reqwest::header::CONTENT_ENCODING,
            reqwest::header::HeaderValue::from_static("identity"),
        );
        assert!(validate_identity_content_encoding(&hdrs).is_ok());

        hdrs.insert(
            reqwest::header::CONTENT_ENCODING,
            reqwest::header::HeaderValue::from_static("gzip"),
        );
        assert!(matches!(
            validate_identity_content_encoding(&hdrs),
            Err(CoreError::RemoteFileChanged { .. })
        ));
    }

    #[tokio::test]
    async fn canary_rejects_missing_content_range_mismatched_total_and_gzip_encoding() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let tmp = tempfile::TempDir::new().expect("tmp");
        let part = tmp.path().join("sample.zingpart");
        std::fs::write(&part, b"0123456789abcdef").expect("write part");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");

        let server = tokio::spawn(async move {
            let responses = [
                // 1. 206 without Content-Range
                "HTTP/1.1 206 Partial Content\r\nContent-Length: 16\r\n\r\n0123456789abcdef",
                // 2. 206 with mismatched total
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-15/999\r\nContent-Length: 16\r\n\r\n0123456789abcdef",
                // 3. 206 with Content-Encoding: gzip
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-15/16\r\nContent-Encoding: gzip\r\nContent-Length: 16\r\n\r\n0123456789abcdef",
            ];
            for raw in responses {
                let (mut sock, _) = listener.accept().await.expect("accept");
                let mut req_buf = [0u8; 2048];
                let _ = sock.read(&mut req_buf).await;
                sock.write_all(raw.as_bytes()).await.expect("write");
            }
        });

        let client = Client::builder().no_proxy().build().expect("client");
        let url = format!("http://{addr}/file.bin");
        let headers = HashMap::new();

        for expected_total in [Some(16), Some(16), Some(16)] {
            let err = verify_canary_ranges(
                &client,
                &url,
                &headers,
                &[],
                None,
                None,
                &part,
                &[(0, 16)],
                expected_total,
            )
            .await
            .expect_err("invalid 206 canary response must be rejected");
            assert!(matches!(err, CoreError::RemoteFileChanged { .. }));
        }

        server.await.expect("server");
    }
}
