use std::collections::HashMap;

use http::{HeaderMap, HeaderName, HeaderValue};
use reqwest::header::{
    ACCEPT_ENCODING, ACCEPT_RANGES, AUTHORIZATION, CONTENT_DISPOSITION, CONTENT_LENGTH,
    CONTENT_RANGE, CONTENT_TYPE, COOKIE, ETAG, LAST_MODIFIED, LOCATION, PROXY_AUTHENTICATE,
    PROXY_AUTHORIZATION, RANGE, WWW_AUTHENTICATE,
};
use reqwest::{Client, Method, Response, StatusCode};
use url::Url;
use zing_ipc::{
    CategoryKind, CookieSpec, FfmpegDelegationHint, FtpMode, ProbeResult, ProxyConfig,
    redact_url_userinfo, sanitize_error_text,
};

use crate::error::CoreError;
use crate::net::auth::{
    build_basic_header, find_unsupported_auth_schemes, lookup_proxy_credentials,
    lookup_site_credentials, parse_auth_challenges, respond_to_challenges,
    respond_to_proxy_challenges,
};
use crate::net::ftp::probe_ftp;
use crate::storage::vault::CredentialVault;

const MAX_FILENAME_CHARS: usize = 180;

/// Validates a download URL scheme, emitting structured `UnsupportedProtocol` diagnostics
/// (including an FFmpeg delegation hook) for legacy streaming protocols like `mms://` or `rtsp://`.
pub fn parse_and_validate_url(raw_url: &str) -> Result<Url, CoreError> {
    let parsed = Url::parse(raw_url)
        .map_err(|e| CoreError::InvalidUrl(sanitize_error_text(&e.to_string())))?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    match scheme.as_str() {
        "http" | "https" | "ftp" | "ftps" => Ok(parsed),
        "mms" | "mmsh" | "mmst" | "rtsp" | "rtmp" | "rtmps" => {
            let safe_url = redact_url_userinfo(raw_url);
            let ffmpeg_url = if scheme == "mms" {
                safe_url.replacen("mms://", "mmsh://", 1)
            } else {
                safe_url
            };
            Err(CoreError::UnsupportedProtocol {
                scheme: scheme.clone(),
                message: format!(
                    "Legacy streaming protocol '{scheme}://' is not natively downloaded over HTTP/FTP; delegate to FFmpeg subprocess."
                ),
                ffmpeg_hook: Some(FfmpegDelegationHint {
                    scheme,
                    input_url: ffmpeg_url.clone(),
                    suggested_args: vec![
                        "-hide_banner".to_string(),
                        "-nostdin".to_string(),
                        "-i".to_string(),
                        ffmpeg_url,
                        "-c".to_string(),
                        "copy".to_string(),
                    ],
                }),
            })
        }
        other => Err(CoreError::UnsupportedProtocol {
            scheme: other.to_string(),
            message: format!(
                "Unsupported URL scheme '{other}://' (supported: http, https, ftp, ftps)."
            ),
            ffmpeg_hook: None,
        }),
    }
}

/// Applies custom headers and cookies onto a `HeaderMap`,
/// ensuring `Accept-Encoding: identity` is preserved for exact byte-range alignment.
pub fn apply_request_headers(
    headers_out: HeaderMap,
    custom_headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    target_url: &Url,
) -> HeaderMap {
    apply_request_headers_for_origin(headers_out, custom_headers, cookies, None, target_url)
}

/// Applies custom headers and cookies onto a `HeaderMap`, binding host-only cookies
/// (`domain == ""`) strictly to `initial_origin` (or `target_url` if `initial_origin` is `None`).
pub fn apply_request_headers_for_origin(
    mut headers_out: HeaderMap,
    custom_headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    initial_origin: Option<&Url>,
    target_url: &Url,
) -> HeaderMap {
    for (k, v) in custom_headers {
        let lower = k.to_ascii_lowercase();
        if lower == "range" || lower == "accept-encoding" || lower == "host" {
            continue;
        }
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            headers_out.insert(name, val);
        }
    }

    if !cookies.is_empty() && !headers_out.contains_key(COOKIE) {
        let host = target_url
            .host_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let path = target_url.path();
        let is_https = target_url.scheme().eq_ignore_ascii_case("https");
        let same_as_initial = initial_origin.is_none_or(|orig| orig.origin() == target_url.origin());
        let pairs: Vec<String> = cookies
            .iter()
            .filter(|c| {
                let dom = c.domain.trim_start_matches('.').to_ascii_lowercase();
                let domain_match = if dom.is_empty() {
                    same_as_initial
                } else {
                    host == dom || host.ends_with(&format!(".{dom}"))
                };
                let path_match = c.path.is_empty() || path.starts_with(&c.path);
                let secure_match = !c.secure || is_https;
                domain_match && path_match && secure_match
            })
            .map(|c| format!("{}={}", c.name, c.value))
            .collect();
        if !pairs.is_empty()
            && let Ok(val) = HeaderValue::from_str(&pairs.join("; "))
        {
            headers_out.insert(COOKIE, val);
        }
    }

    // If URL carries embedded userinfo (`http://user:pass@host/...`) and no explicit Authorization
    // header was supplied, attach Basic auth proactively.
    if !target_url.username().is_empty() && !headers_out.contains_key(AUTHORIZATION) {
        let user = percent_decode(target_url.username());
        let pass = target_url.password().map(percent_decode).unwrap_or_default();
        let basic = build_basic_header(&user, &pass);
        if let Ok(hv) = HeaderValue::from_str(&basic) {
            headers_out.insert(AUTHORIZATION, hv);
        }
    }

    headers_out.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    headers_out
}

fn strip_cross_origin_sensitive_headers(headers: &mut HeaderMap, preserve_proxy_auth: bool) {
    let to_remove: Vec<HeaderName> = headers
        .keys()
        .filter(|name| {
            let s = name.as_str();
            if preserve_proxy_auth && name == &PROXY_AUTHORIZATION {
                return false;
            }
            zing_ipc::is_sensitive_header_name(s)
        })
        .cloned()
        .collect();
    for name in to_remove {
        headers.remove(&name);
    }
}

/// Executes an HTTP request with automatic `401 Unauthorized` (origin) and
/// `407 Proxy Authentication Required` (proxy) challenge-response handling for Basic and
/// Digest (MD5/SHA-256), using URL userinfo, explicit proxy config, or `CredentialVault`,
/// while stripping sensitive headers and host-only cookies on cross-origin redirects.
///
/// Returns an explicit unsupported-auth error if a server or proxy strictly demands
/// unsupported schemes such as NTLM or Negotiate.
pub async fn send_http_with_auth(
    client: &Client,
    method: Method,
    url: &Url,
    mut headers: HeaderMap,
    proxy: Option<&ProxyConfig>,
    vault: Option<&CredentialVault>,
) -> Result<Response, CoreError> {
    let mut tried_proxy_auth = false;
    let mut tried_origin_auth = false;
    let mut redirect_hops = 0usize;

    let mut current_url = url.clone();
    let mut current_method = method.clone();
    loop {
        let resp = client
            .request(current_method.clone(), current_url.clone())
            .headers(headers.clone())
            .send()
            .await
            .map_err(|e| CoreError::Network(sanitize_error_text(&e.to_string())))?;

        if resp.status().is_redirection()
            && let Some(loc_raw) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok())
            && let Ok(next_url) = current_url.join(loc_raw.trim())
        {
            if !matches!(next_url.scheme(), "http" | "https") {
                return Err(CoreError::InvalidUrl(format!(
                    "refused redirect to unsupported scheme '{}'",
                    next_url.scheme()
                )));
            }
            redirect_hops += 1;
            if redirect_hops > 10 {
                return Err(CoreError::Network("too many HTTP redirects".to_string()));
            }
            if next_url.origin() != current_url.origin() {
                strip_cross_origin_sensitive_headers(&mut headers, proxy.is_some());
                tried_origin_auth = false;
            }
            if resp.status() == StatusCode::SEE_OTHER
                && current_method != Method::GET
                && current_method != Method::HEAD
            {
                current_method = Method::GET;
            }
            current_url = next_url;
            drop(resp);
            continue;
        }

        match resp.status() {
            StatusCode::PROXY_AUTHENTICATION_REQUIRED => {
                let raw_challenges: Vec<&str> = resp
                    .headers()
                    .get_all(PROXY_AUTHENTICATE)
                    .iter()
                    .filter_map(|v| v.to_str().ok())
                    .collect();
                let challenges = parse_auth_challenges(&raw_challenges);

                if challenges.is_empty() {
                    let unsupported = find_unsupported_auth_schemes(&raw_challenges);
                    if !unsupported.is_empty() {
                        return Err(CoreError::HttpStatus {
                            status: StatusCode::PROXY_AUTHENTICATION_REQUIRED.as_u16(),
                            message: format!(
                                "Unsupported proxy authentication scheme(s): {} (only Basic and Digest are supported)",
                                unsupported.join(", ")
                            ),
                        });
                    }
                }

                if tried_proxy_auth {
                    return Ok(resp);
                }
                tried_proxy_auth = true;

                let proxy_auth = if !challenges.is_empty() {
                    respond_to_proxy_challenges(
                        &challenges,
                        current_method.as_str(),
                        &current_url,
                        proxy,
                        vault,
                    )?
                } else if let Some((u, p)) =
                    lookup_proxy_credentials(proxy, current_url.scheme(), None, vault)
                {
                    Some(build_basic_header(&u, &p))
                } else {
                    None
                };

                let Some(auth_val) = proxy_auth else {
                    return Ok(resp);
                };

                drop(resp);
                if let Ok(hv) = HeaderValue::from_str(&auth_val) {
                    headers.insert(PROXY_AUTHORIZATION, hv);
                }
            }
            StatusCode::UNAUTHORIZED => {
                let raw_challenges: Vec<&str> = resp
                    .headers()
                    .get_all(WWW_AUTHENTICATE)
                    .iter()
                    .filter_map(|v| v.to_str().ok())
                    .collect();
                let challenges = parse_auth_challenges(&raw_challenges);

                if challenges.is_empty() {
                    let unsupported = find_unsupported_auth_schemes(&raw_challenges);
                    if !unsupported.is_empty() {
                        return Err(CoreError::HttpStatus {
                            status: StatusCode::UNAUTHORIZED.as_u16(),
                            message: format!(
                                "Unsupported authentication scheme(s): {} (only Basic and Digest are supported)",
                                unsupported.join(", ")
                            ),
                        });
                    }
                }

                if tried_origin_auth {
                    return Ok(resp);
                }
                tried_origin_auth = true;

                let target_url = resp.url().clone();
                let auth_header = if !challenges.is_empty() {
                    respond_to_challenges(
                        &challenges,
                        current_method.as_str(),
                        &target_url,
                        vault,
                    )?
                } else if let Some((u, p, _)) = lookup_site_credentials(&target_url, None, vault) {
                    Some(build_basic_header(&u, &p))
                } else {
                    None
                };

                let Some(auth_val) = auth_header else {
                    return Ok(resp);
                };

                drop(resp);
                // Retry directly against the 401-issuing `target_url` so credentials for a redirect
                // target are never sent back to an intermediate redirector.
                if target_url.origin() != current_url.origin() {
                    strip_cross_origin_sensitive_headers(&mut headers, proxy.is_some());
                }
                current_url = target_url;
                if let Ok(hv) = HeaderValue::from_str(&auth_val) {
                    headers.insert(AUTHORIZATION, hv);
                }
            }
            _ => return Ok(resp),
        }
    }
}

/// Probes a URL (HTTP/HTTPS via `HEAD` + `GET Range: bytes=0-0` fallback, or FTP/FTPS via `SIZE`/`MLSD`).
pub async fn probe_url(
    client: &Client,
    raw_url: &str,
    custom_headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
) -> Result<ProbeResult, CoreError> {
    probe_url_with_context(
        client,
        raw_url,
        custom_headers,
        cookies,
        FtpMode::Passive,
        None,
        None,
    )
    .await
}

/// Full-context URL probe supporting FTP/FTPS, proxy authentication, and `CredentialVault` challenge resolution.
#[allow(clippy::too_many_arguments)]
pub async fn probe_url_with_context(
    client: &Client,
    raw_url: &str,
    custom_headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    ftp_mode: FtpMode,
    proxy: Option<&ProxyConfig>,
    vault: Option<&CredentialVault>,
) -> Result<ProbeResult, CoreError> {
    let (meta, _) = probe_url_with_context_and_stream(
        client,
        raw_url,
        custom_headers,
        cookies,
        ftp_mode,
        proxy,
        vault,
    )
    .await?;
    Ok(meta)
}

/// Full-context URL probe that also retains an open `200 OK` HTTP body stream when the server
/// ignores `Range` during GET fallback, letting single-stream downloads start without re-handshaking.
#[allow(clippy::too_many_arguments)]
pub async fn probe_url_with_context_and_stream(
    client: &Client,
    raw_url: &str,
    custom_headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    ftp_mode: FtpMode,
    proxy: Option<&ProxyConfig>,
    vault: Option<&CredentialVault>,
) -> Result<(ProbeResult, Option<Response>), CoreError> {
    let mut parsed = parse_and_validate_url(raw_url)?;
    if matches!(parsed.scheme(), "ftp" | "ftps") {
        crate::net::auth::apply_basic_auth_header_to_ftp_url(&mut parsed, custom_headers);
        return probe_ftp(&parsed, ftp_mode, proxy, vault)
            .await
            .map(|meta| (meta, None));
    }

    let req_headers = apply_request_headers(HeaderMap::new(), custom_headers, cookies, &parsed);
    let head_resp =
        send_http_with_auth(client, Method::HEAD, &parsed, req_headers.clone(), proxy, vault).await;

    let mut fallback_needed = true;
    let mut head_meta: Option<ProbeResult> = None;

    match head_resp {
        Ok(resp) => {
            let status = resp.status();
            if status == StatusCode::UNAUTHORIZED
                || status == StatusCode::PROXY_AUTHENTICATION_REQUIRED
                || status == StatusCode::NOT_FOUND
                || status == StatusCode::GONE
            {
                return Err(CoreError::HttpStatus {
                    status: status.as_u16(),
                    message: status
                        .canonical_reason()
                        .unwrap_or("HTTP error")
                        .to_string(),
                });
            }
            if status.is_success() {
                let meta = extract_probe_from_response(&resp, false);
                if meta.total_bytes == Some(0) || (meta.total_bytes.is_some() && meta.resumable) {
                    fallback_needed = false;
                }
                head_meta = Some(meta);
            }
        }
        Err(err @ CoreError::HttpStatus { status: 401 | 407, .. }) => {
            return Err(err);
        }
        Err(_) => {}
    }

    if !fallback_needed
        && let Some(meta) = head_meta
    {
        return Ok((meta, None));
    }

    // Fallback: GET with Range: bytes=0-0
    let mut get_headers = req_headers;
    get_headers.insert(RANGE, HeaderValue::from_static("bytes=0-0"));

    let get_resp =
        send_http_with_auth(client, Method::GET, &parsed, get_headers, proxy, vault).await?;

    let status = get_resp.status();
    if status == StatusCode::RANGE_NOT_SATISFIABLE {
        let zero_len = get_resp
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range_total)
            == Some(0);
        if zero_len {
            let mut meta = extract_probe_from_response(&get_resp, false);
            meta.total_bytes = Some(0);
            meta.resumable = false;
            return Ok((meta, None));
        }
        return Err(CoreError::HttpStatus {
            status: status.as_u16(),
            message: "range not satisfiable during probe".to_string(),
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

    let is_partial = status == StatusCode::PARTIAL_CONTENT;
    let mut meta = extract_probe_from_response(&get_resp, is_partial);
    // We explicitly sent `Range: bytes=0-0`; if the server returned 200 OK instead of 206,
    // it ignored Range requests even if it advertised `Accept-Ranges: bytes`.
    // Also require a valid `Content-Range` starting at 0 on `206` responses.
    let parsed_cr = if is_partial {
        get_resp
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range)
    } else {
        None
    };
    meta.resumable = is_partial && parsed_cr.is_some_and(|cr| cr.start == 0);
    // Drain the 1-byte `206` probe body so hyper returns the warm keep-alive socket to the pool
    // (only when the server honored `0-0` rather than streaming an open-ended body to EOF),
    // or retain the already-open `200 OK` body stream for single-stream downloads to avoid a
    // second GET + TLS roundtrip.
    let retained_stream = if is_partial {
        if parsed_cr.is_some_and(|cr| cr.start == 0 && cr.end_inclusive == 0)
            && get_resp.content_length().is_some_and(|len| len <= 64)
        {
            let _ = get_resp.bytes().await;
        } else {
            drop(get_resp);
        }
        None
    } else if status == StatusCode::OK && (!meta.resumable || meta.total_bytes.is_none()) {
        Some(get_resp)
    } else {
        drop(get_resp);
        None
    };

    if let Some(head) = head_meta {
        if meta.total_bytes.is_none() {
            meta.total_bytes = head.total_bytes;
        }
        if meta.etag.is_none() {
            meta.etag = head.etag;
        }
        if meta.last_modified.is_none() {
            meta.last_modified = head.last_modified;
        }
        if meta.content_type.is_none() {
            meta.content_type = head.content_type;
        }
    }

    Ok((meta, retained_stream))
}

fn extract_probe_from_response(resp: &Response, is_partial_206: bool) -> ProbeResult {
    let headers = resp.headers();
    let final_url = redact_url_userinfo(resp.url().as_str());

    let accept_ranges_bytes = headers
        .get(ACCEPT_RANGES)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("bytes"));

    let content_range_total = headers
        .get(CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_range_total);

    let content_length = headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());

    let total_bytes = if is_partial_206 {
        content_range_total
    } else {
        content_length
    };

    let resumable = is_partial_206 || accept_ranges_bytes;

    let etag = headers
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string());

    let last_modified = headers
        .get(LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string());

    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string());

    let cd_raw = headers
        .get(CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok());

    let filename = resolve_filename(cd_raw, resp.url());
    let category = infer_category(&filename, content_type.as_deref());

    ProbeResult {
        final_url,
        filename,
        total_bytes,
        resumable,
        etag,
        last_modified,
        content_type,
        category,
        disk_free_bytes: None,
        duplicate_of_id: None,
    }
}

/// Parsed `Content-Range: bytes <start>-<end>/<total|*>` header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedContentRange {
    pub start: u64,
    pub end_inclusive: u64,
    pub total: Option<u64>,
}

/// Parses `Content-Range: bytes <start>-<end>/<total|*>`.
pub fn parse_content_range(header: &str) -> Option<ParsedContentRange> {
    let trimmed = header.trim();
    let (unit, rest) = trimmed.split_once(char::is_whitespace)?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range_part, total_part) = rest.trim_start().split_once('/')?;
    let (start_str, end_str) = range_part.trim().split_once('-')?;
    let start = start_str.trim().parse::<u64>().ok()?;
    let end_inclusive = end_str.trim().parse::<u64>().ok()?;
    if start > end_inclusive {
        return None;
    }
    let total_part = total_part.trim();
    let total = if total_part == "*" {
        None
    } else {
        let t = total_part.parse::<u64>().ok()?;
        if end_inclusive >= t {
            return None;
        }
        Some(t)
    };
    Some(ParsedContentRange {
        start,
        end_inclusive,
        total,
    })
}

/// Parses the total entity size from `Content-Range: bytes <start>-<end>/<total>` or `bytes */<total>`.
pub fn parse_content_range_total(header: &str) -> Option<u64> {
    let (_, total_part) = header.trim().split_once('/')?;
    let total_part = total_part.trim();
    if total_part == "*" {
        return None;
    }
    total_part.parse::<u64>().ok()
}

/// Resolves a Windows-safe filename from `Content-Disposition` or the URL path.
pub fn resolve_filename(content_disposition: Option<&str>, url: &Url) -> String {
    if let Some(cd) = content_disposition
        && let Some(name) = parse_content_disposition_filename(cd)
    {
        let sanitized = sanitize_windows_filename(&name);
        if !sanitized.is_empty() {
            return sanitized;
        }
    }

    if let Some(mut segments) = url.path_segments()
        && let Some(last) = segments.next_back()
        && !last.is_empty()
    {
        let decoded = percent_decode(last);
        let sanitized = sanitize_windows_filename(&decoded);
        if !sanitized.is_empty() {
            return sanitized;
        }
    }

    "download.bin".to_string()
}

/// Splits `Content-Disposition` parameters on `;` while respecting double-quoted strings
/// and backslash-escaped quotes inside them (RFC 6266 / RFC 9110).
fn split_cd_params(cd: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let bytes = cd.as_bytes();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;

    for (i, &b) in bytes.iter().enumerate() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_quotes = false;
            }
        } else if b == b'"' {
            in_quotes = true;
        } else if b == b';' {
            parts.push(&cd[start..i]);
            start = i + 1;
        }
    }
    parts.push(&cd[start..]);
    parts
}

fn unquote_cd_value(val: &str) -> String {
    let trimmed = val.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        trimmed.to_string()
    }
}

fn parse_content_disposition_filename(cd: &str) -> Option<String> {
    let mut fallback_filename: Option<String> = None;

    for param in split_cd_params(cd) {
        let param = param.trim();
        if let Some((key, val)) = param.split_once('=') {
            let key_lower = key.trim().to_ascii_lowercase();
            let val = val.trim();
            if key_lower == "filename*" {
                let unquoted = unquote_cd_value(val);
                if let Some((_, encoded)) = unquoted.rsplit_once('\'') {
                    let decoded = percent_decode(encoded);
                    if !decoded.is_empty() {
                        return Some(decoded);
                    }
                }
            } else if key_lower == "filename" {
                let unquoted = unquote_cd_value(val);
                let unquoted = unquoted.trim();
                if !unquoted.is_empty() {
                    fallback_filename = Some(percent_decode(unquoted));
                }
            }
        }
    }

    fallback_filename
}

pub(crate) fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((h << 4) | l);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn truncate_preserving_ext(name: &str, max_units: usize) -> String {
    if name.chars().count() <= max_units && name.encode_utf16().count() <= max_units {
        return name.to_string();
    }

    if let Some((stem, ext)) = name.rsplit_once('.') {
        let ext_chars = ext.chars().count();
        let ext_utf16 = ext.encode_utf16().count();
        if !stem.is_empty() && !ext.is_empty() && ext_chars <= 32 && ext_utf16 + 1 < max_units {
            let budget = max_units - (ext_utf16 + 1);
            let truncated_stem = take_within_budget(stem, budget)
                .trim_end_matches(['.', ' '])
                .to_string();
            if !truncated_stem.is_empty() {
                return format!("{truncated_stem}.{ext}");
            }
        }
    }

    take_within_budget(name, max_units)
        .trim_end_matches(['.', ' '])
        .to_string()
}

fn take_within_budget(s: &str, max_units: usize) -> String {
    let mut out = String::new();
    let mut utf16 = 0usize;
    for (chars, c) in s.chars().enumerate() {
        let c_utf16 = c.len_utf16();
        if chars >= max_units || utf16 + c_utf16 > max_units {
            break;
        }
        out.push(c);
        utf16 += c_utf16;
    }
    out
}

/// Strips Windows-forbidden path characters, path traversal segments, reserved DOS names
/// (including trailing-space stems like `"CON .txt"`), and truncates basenames to <= 200 chars
/// (preserving extensions) so `.zingpart` and collision suffixes never exceed Windows path limits.
pub fn sanitize_windows_filename(raw: &str) -> String {
    let basename = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let mut cleaned: String = basename
        .chars()
        .filter(|&c| {
            // Strip Unicode BiDi override/isolate controls that can spoof file extensions (RLO attacks).
            !matches!(
                c,
                '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
            )
        })
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();

    cleaned = cleaned.trim().trim_end_matches(['.', ' ']).to_string();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return String::new();
    }

    cleaned = truncate_preserving_ext(&cleaned, MAX_FILENAME_CHARS);
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return String::new();
    }

    let stem = cleaned
        .split('.')
        .next()
        .unwrap_or(&cleaned)
        .trim_end()
        .to_ascii_uppercase();
    let is_reserved = matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if is_reserved {
        truncate_preserving_ext(&format!("_{cleaned}"), MAX_FILENAME_CHARS)
    } else {
        cleaned
    }
}

/// Infers `CategoryKind` from filename extension and MIME type.
pub fn infer_category(filename: &str, content_type: Option<&str>) -> CategoryKind {
    let ext = filename
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();

    match ext.as_str() {
        "zip" | "rar" | "7z" | "tar" | "gz" | "xz" | "bz2" | "zst" | "iso" => {
            CategoryKind::Compressed
        }
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md" | "csv"
        | "epub" => CategoryKind::Documents,
        "mp3" | "flac" | "wav" | "aac" | "ogg" | "opus" | "m4a" => CategoryKind::Music,
        "exe" | "msi" | "msix" | "appx" | "bat" | "ps1" | "deb" | "rpm" | "dmg" => {
            CategoryKind::Programs
        }
        "mp4" | "mkv" | "webm" | "avi" | "mov" | "ts" | "m4v" => CategoryKind::Video,
        _ => {
            if let Some(ct) = content_type {
                let ct = ct.to_ascii_lowercase();
                if ct.starts_with("video/") {
                    return CategoryKind::Video;
                }
                if ct.starts_with("audio/") {
                    return CategoryKind::Music;
                }
                if ct.contains("zip") || ct.contains("compressed") {
                    return CategoryKind::Compressed;
                }
                if ct.contains("pdf") || ct.starts_with("text/") {
                    return CategoryKind::Documents;
                }
            }
            CategoryKind::General
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rfc5987_and_sanitizes_windows_names() {
        let u = Url::parse("https://example.com/files/ignored.bin").expect("valid url");
        let name = resolve_filename(
            Some("attachment; filename=\"fallback.bin\"; filename*=UTF-8''my%20report%3Av1.pdf"),
            &u,
        );
        assert_eq!(name, "my report_v1.pdf");
        assert_eq!(sanitize_windows_filename("CON.txt"), "_CON.txt");
        assert_eq!(sanitize_windows_filename("CON .txt"), "_CON .txt");
        assert_eq!(sanitize_windows_filename("NUL   .tar.gz"), "_NUL   .tar.gz");
    }

    #[test]
    fn truncates_overlong_filenames_preserving_extension() {
        let long_name = format!("{}.zip", "a".repeat(280));
        let sanitized = sanitize_windows_filename(&long_name);
        assert!(sanitized.chars().count() <= 200);
        assert!(sanitized.ends_with(".zip"));
        assert!(sanitized.len() > 10);
    }

    #[test]
    fn parses_content_disposition_quoted_semicolons() {
        let u = Url::parse("https://example.com/download").expect("valid url");
        let name = resolve_filename(
            Some(r#"attachment; filename="part1;part2.zip"; size=1234"#),
            &u,
        );
        assert_eq!(name, "part1;part2.zip");
    }

    #[test]
    fn rejects_mms_with_ffmpeg_delegation_hook() {
        let err = parse_and_validate_url("mms://media.example.com/live/stream.wmv")
            .expect_err("mms should return UnsupportedProtocol");
        match err {
            CoreError::UnsupportedProtocol {
                scheme,
                ffmpeg_hook,
                ..
            } => {
                assert_eq!(scheme, "mms");
                let hook = ffmpeg_hook.expect("ffmpeg hook present");
                assert!(hook.input_url.starts_with("mmsh://"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn parses_content_range_headers_strictly() {
        let valid = parse_content_range("bytes 1024-2047/4096").expect("valid");
        assert_eq!(
            valid,
            ParsedContentRange {
                start: 1024,
                end_inclusive: 2047,
                total: Some(4096),
            }
        );

        let unknown_total = parse_content_range("bytes 0-511/*").expect("unknown total");
        assert_eq!(unknown_total.total, None);

        assert!(parse_content_range("bytes */4096").is_none());
        assert!(parse_content_range("bytes 500-100/4096").is_none());
        assert!(parse_content_range("bytes 0-4096/4096").is_none());
        assert!(parse_content_range("items 0-10/20").is_none());
    }
}
