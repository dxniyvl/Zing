use std::collections::HashMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use md5::Md5;
use sha2::{Digest, Sha256};
use url::Url;
use zing_ipc::{AuthScheme, ProxyConfig, ProxyKind, redact_url_userinfo};

use crate::error::CoreError;
use crate::net::probe::percent_decode;
use crate::net::proxy::detect_windows_system_proxy_for_scheme;
use crate::storage::vault::{CredentialEntry, CredentialScope, CredentialVault};

/// Hydrates RAM-only `Authorization: Basic ...` credentials (stored for Incognito/ephemeral
/// `ftp://user:pass@...` URLs) onto a parsed FTP/FTPS `Url` right before connecting, without
/// persisting credentials or exposing them in `DownloadSummary.url`.
pub(crate) fn apply_basic_auth_header_to_ftp_url(
    url: &mut Url,
    headers: &HashMap<String, String>,
) {
    if !matches!(url.scheme(), "ftp" | "ftps") || !url.username().is_empty() {
        return;
    }
    let Some(auth_val) = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        .map(|(_, v)| v.trim())
    else {
        return;
    };
    let Some(b64) = auth_val
        .strip_prefix("Basic ")
        .or_else(|| auth_val.strip_prefix("basic "))
    else {
        return;
    };
    let Ok(decoded) = B64.decode(b64.trim()) else {
        return;
    };
    let Ok(pair) = String::from_utf8(decoded) else {
        return;
    };
    if let Some((user, pass)) = pair.split_once(':')
        && !user.is_empty()
    {
        let _ = url.set_username(user);
        let _ = url.set_password(Some(pass));
    }
}

/// Parsed HTTP `WWW-Authenticate` / `Proxy-Authenticate` challenge (Basic or Digest).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthChallenge {
    pub scheme: AuthScheme,
    pub realm: Option<String>,
    pub params: HashMap<String, String>,
}

/// Splits a potentially comma-combined `WWW-Authenticate` / `Proxy-Authenticate` header value
/// (e.g., `Negotiate, NTLM, Basic realm="corp"`) into individual challenge segments without
/// splitting on commas inside quoted strings or between `key=value` parameters of the same scheme.
fn split_auth_challenge_segments(raw: &str) -> Vec<&str> {
    let bytes = raw.as_bytes();
    let mut segments = Vec::new();
    let mut seg_start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if in_quotes {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_quotes = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_quotes = true;
            i += 1;
            continue;
        }
        if b == b',' {
            // Peek ahead after the comma: if the next token is a standalone auth scheme
            // (not followed immediately by `=`), start a new challenge segment here.
            let after = raw[i + 1..].trim_start();
            let next_token_end = after
                .find(|c: char| c.is_whitespace() || c == ',' || c == '=')
                .unwrap_or(after.len());
            let next_token = &after[..next_token_end];
            let followed_by_eq = after[next_token_end..].starts_with('=');
            let is_known_scheme = !followed_by_eq
                && matches!(
                    next_token.to_ascii_lowercase().as_str(),
                    "basic" | "digest" | "ntlm" | "negotiate" | "bearer"
                );
            if is_known_scheme {
                let seg = raw[seg_start..i].trim();
                if !seg.is_empty() {
                    segments.push(seg);
                }
                seg_start = i + 1;
            }
        }
        i += 1;
    }
    let tail = raw[seg_start..].trim();
    if !tail.is_empty() {
        segments.push(tail);
    }
    segments
}

/// Parses one or more `WWW-Authenticate` or `Proxy-Authenticate` header values into
/// supported Basic and Digest challenges.
pub fn parse_auth_challenges(headers: &[&str]) -> Vec<AuthChallenge> {
    let mut out = Vec::new();
    for raw in headers {
        for segment in split_auth_challenge_segments(raw) {
            let trimmed = segment.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (scheme_str, rest) = match trimmed.split_once(char::is_whitespace) {
                Some((s, r)) => (s.trim(), r.trim()),
                None => (trimmed, ""),
            };
            let scheme = match scheme_str.to_ascii_lowercase().as_str() {
                "basic" => AuthScheme::Basic,
                "digest" => AuthScheme::Digest,
                _ => continue,
            };

            let params = parse_kv_params(rest);
            let realm = params.get("realm").cloned();
            out.push(AuthChallenge {
                scheme,
                realm,
                params,
            });
        }
    }
    out
}

/// Detects unsupported Windows/enterprise authentication schemes (`NTLM`, `Negotiate`)
/// advertised in `WWW-Authenticate` or `Proxy-Authenticate` headers.
pub fn find_unsupported_auth_schemes(headers: &[&str]) -> Vec<String> {
    let mut found = Vec::new();
    for raw in headers {
        for segment in raw.split(',') {
            let token = segment.split_whitespace().next().unwrap_or_default();
            let canonical = if token.eq_ignore_ascii_case("ntlm") {
                Some("NTLM")
            } else if token.eq_ignore_ascii_case("negotiate") {
                Some("Negotiate")
            } else {
                None
            };
            if let Some(name) = canonical
                && !found.iter().any(|existing: &String| existing == name)
            {
                found.push(name.to_string());
            }
        }
    }
    found
}

fn parse_kv_params(input: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b',' || bytes[i] == b'\t') {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            break;
        }
        let key = input[key_start..i].trim().to_ascii_lowercase();
        i += 1; // skip '='

        while i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
        let val = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let mut s = String::new();
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    s.push(bytes[i + 1] as char);
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    s.push(bytes[i] as char);
                    i += 1;
                }
            }
            s
        } else {
            let val_start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            input[val_start..i].trim().to_string()
        };

        if !key.is_empty() {
            map.insert(key, val);
        }
    }
    map
}

/// Builds an RFC 7617 `Authorization: Basic ...` / `Proxy-Authorization: Basic ...` header value.
pub fn build_basic_header(username: &str, password: &str) -> String {
    let encoded = B64.encode(format!("{username}:{password}"));
    format!("Basic {encoded}")
}

/// Builds an RFC 2617 / RFC 7616 `Digest ...` header value supporting MD5 and SHA-256.
pub fn build_digest_header(
    challenge: &AuthChallenge,
    method: &str,
    request_uri: &str,
    username: &str,
    password: &str,
    nc: u32,
    cnonce: &str,
) -> Result<String, CoreError> {
    let realm = challenge.params.get("realm").map(String::as_str).unwrap_or("");
    let nonce = challenge
        .params
        .get("nonce")
        .ok_or_else(|| CoreError::Internal("Digest challenge missing nonce".to_string()))?;
    let algo_raw = challenge
        .params
        .get("algorithm")
        .map(String::as_str)
        .unwrap_or("MD5");
    let algo_upper = algo_raw.trim().to_ascii_uppercase();
    let (use_sha256, is_sess, algo_canonical) = match algo_upper.as_str() {
        "MD5" => (false, false, "MD5"),
        "MD5-SESS" => (false, true, "MD5-sess"),
        "SHA-256" => (true, false, "SHA-256"),
        "SHA-256-SESS" => (true, true, "SHA-256-sess"),
        _ => {
            return Err(CoreError::Internal(format!(
                "unsupported Digest algorithm '{algo_raw}'"
            )));
        }
    };

    let hash_hex = |data: &str| -> String {
        if use_sha256 {
            let mut h = Sha256::new();
            h.update(data.as_bytes());
            hex::encode(h.finalize())
        } else {
            let mut h = Md5::new();
            h.update(data.as_bytes());
            hex::encode(h.finalize())
        }
    };

    let mut ha1 = hash_hex(&format!("{username}:{realm}:{password}"));
    if is_sess {
        ha1 = hash_hex(&format!("{ha1}:{nonce}:{cnonce}"));
    }
    let ha2 = hash_hex(&format!("{method}:{request_uri}"));

    let qop_opt = match challenge.params.get("qop") {
        Some(raw_qop) => {
            if raw_qop
                .split(',')
                .map(str::trim)
                .any(|token| token.eq_ignore_ascii_case("auth"))
            {
                Some("auth")
            } else {
                return Err(CoreError::Internal(format!(
                    "unsupported Digest qop '{raw_qop}'"
                )));
            }
        }
        None => None,
    };

    let nc_hex = format!("{nc:08x}");
    let response = if let Some(qop) = qop_opt {
        hash_hex(&format!("{ha1}:{nonce}:{nc_hex}:{cnonce}:{qop}:{ha2}"))
    } else {
        hash_hex(&format!("{ha1}:{nonce}:{ha2}"))
    };

    let mut parts = vec![
        format!("username=\"{}\"", escape_quoted(username)),
        format!("realm=\"{}\"", escape_quoted(realm)),
        format!("nonce=\"{}\"", escape_quoted(nonce)),
        format!("uri=\"{}\"", escape_quoted(request_uri)),
        format!("response=\"{response}\""),
        format!("algorithm={algo_canonical}"),
    ];
    if let Some(qop) = qop_opt {
        parts.push(format!("qop={qop}"));
        parts.push(format!("nc={nc_hex}"));
        parts.push(format!("cnonce=\"{}\"", escape_quoted(cnonce)));
    }
    if let Some(opaque) = challenge.params.get("opaque") {
        parts.push(format!("opaque=\"{}\"", escape_quoted(opaque)));
    }

    Ok(format!("Digest {}", parts.join(", ")))
}

fn escape_quoted(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Resolves origin-server credentials for a URL from embedded userinfo (`http://user:pass@host/...`)
/// or the DPAPI-backed `CredentialVault` (`CredentialScope::Site`).
pub fn lookup_site_credentials(
    url: &Url,
    realm: Option<&str>,
    vault: Option<&CredentialVault>,
) -> Option<(String, String, Option<String>)> {
    if !url.username().is_empty() {
        return Some((
            percent_decode(url.username()),
            url.password().map(percent_decode).unwrap_or_default(),
            None,
        ));
    }

    let host = url.host_str()?;
    let entry: CredentialEntry = vault?.find(CredentialScope::Site, host, realm).ok()??;
    Some((entry.username.clone(), entry.password.clone(), entry.domain.clone()))
}

/// Resolves proxy credentials from an explicit `ProxyConfig` or the DPAPI-backed
/// `CredentialVault` (`CredentialScope::Proxy`) keyed by the effective proxy host and realm.
pub fn lookup_proxy_credentials(
    proxy: Option<&ProxyConfig>,
    target_scheme: &str,
    realm: Option<&str>,
    vault: Option<&CredentialVault>,
) -> Option<(String, String)> {
    let resolved_owned;
    let effective = match proxy {
        Some(cfg) if cfg.kind == ProxyKind::System => {
            resolved_owned = detect_windows_system_proxy_for_scheme(target_scheme)?;
            &resolved_owned
        }
        Some(cfg) if cfg.kind == ProxyKind::None => return None,
        Some(cfg) => cfg,
        None => return None,
    };

    if let Some(user) = &effective.username
        && !user.is_empty()
    {
        return Some((
            user.clone(),
            effective.password.clone().unwrap_or_default(),
        ));
    }

    if effective.host.is_empty() {
        return None;
    }

    let entry: CredentialEntry = vault?
        .find(CredentialScope::Proxy, &effective.host, realm)
        .ok()??;
    Some((entry.username.clone(), entry.password.clone()))
}

fn generate_digest_cnonce() -> String {
    let mut h = Sha256::new();
    h.update(uuid::Uuid::now_v7().as_bytes());
    h.update(uuid::Uuid::now_v7().as_bytes());
    let digest = h.finalize();
    hex::encode(&digest[..16])
}

/// Computes an `Authorization` header in response to HTTP `401 Unauthorized` challenges
/// supporting Basic and Digest (MD5 / SHA-256).
pub fn respond_to_challenges(
    challenges: &[AuthChallenge],
    method: &str,
    url: &Url,
    vault: Option<&CredentialVault>,
) -> Result<Option<String>, CoreError> {
    let request_uri = match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_string(),
    };

    // Priority: Digest -> Basic
    if let Some(ch) = challenges.iter().find(|c| c.scheme == AuthScheme::Digest)
        && let Some((user, pass, _)) = lookup_site_credentials(url, ch.realm.as_deref(), vault)
    {
        let cnonce = generate_digest_cnonce();
        let header = build_digest_header(ch, method, &request_uri, &user, &pass, 1, &cnonce)?;
        return Ok(Some(header));
    }

    if let Some(ch) = challenges.iter().find(|c| c.scheme == AuthScheme::Basic)
        && let Some((user, pass, _)) = lookup_site_credentials(url, ch.realm.as_deref(), vault)
    {
        return Ok(Some(build_basic_header(&user, &pass)));
    }

    Ok(None)
}

/// Computes a `Proxy-Authorization` header in response to HTTP `407 Proxy Authentication Required`
/// challenges supporting Basic and Digest (MD5 / SHA-256), querying `CredentialScope::Proxy`.
pub fn respond_to_proxy_challenges(
    challenges: &[AuthChallenge],
    method: &str,
    url: &Url,
    proxy: Option<&ProxyConfig>,
    vault: Option<&CredentialVault>,
) -> Result<Option<String>, CoreError> {
    // For HTTP proxy requests (RFC 7230 §5.3.2), the request-target is the absolute URI.
    let request_uri = redact_url_userinfo(url.as_str());

    // Priority: Digest -> Basic
    if let Some(ch) = challenges.iter().find(|c| c.scheme == AuthScheme::Digest)
        && let Some((user, pass)) =
            lookup_proxy_credentials(proxy, url.scheme(), ch.realm.as_deref(), vault)
    {
        let cnonce = generate_digest_cnonce();
        let header = build_digest_header(ch, method, &request_uri, &user, &pass, 1, &cnonce)?;
        return Ok(Some(header));
    }

    if let Some(ch) = challenges.iter().find(|c| c.scheme == AuthScheme::Basic)
        && let Some((user, pass)) =
            lookup_proxy_credentials(proxy, url.scheme(), ch.realm.as_deref(), vault)
    {
        return Ok(Some(build_basic_header(&user, &pass)));
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_digest_and_generates_rfc2617_response() {
        let chs = parse_auth_challenges(&[
            r#"Digest realm="testrealm@host.com", qop="auth", nonce="dcd98b7102dd2f0e8b11d0f600bfb0c093", opaque="5ccc069c403ebaf9f0171e9517f40e41""#,
        ]);
        assert_eq!(chs.len(), 1);
        assert_eq!(chs[0].scheme, AuthScheme::Digest);
        let hdr = build_digest_header(
            &chs[0],
            "GET",
            "/dir/index.html",
            "Mufasa",
            "Circle Of Life",
            1,
            "0a4f113b",
        )
        .expect("digest header");
        // Known RFC 2617 Section 3.5 test vector response!
        assert!(hdr.contains("response=\"6629fae49393a05397450978507c4ef1\""));
    }

    #[test]
    fn detects_unsupported_ntlm_and_negotiate_schemes() {
        assert_eq!(
            find_unsupported_auth_schemes(&["NTLM", "Negotiate TlRMTVNTUAABAAA="]),
            vec!["NTLM", "Negotiate"]
        );
        assert_eq!(
            find_unsupported_auth_schemes(&["Negotiate, NTLM"]),
            vec!["Negotiate", "NTLM"]
        );
        assert!(find_unsupported_auth_schemes(&["Basic realm=\"x\""]).is_empty());
    }

    #[test]
    fn digest_hardens_cnonce_entropy_and_rejects_injected_or_unsupported_params() {
        let c1 = generate_digest_cnonce();
        let c2 = generate_digest_cnonce();
        assert_eq!(c1.len(), 32);
        assert_eq!(c2.len(), 32);
        assert_ne!(c1, c2);
        assert_ne!(&c1[..12], &c2[..12]);

        let injected = parse_auth_challenges(&[
            r#"Digest realm="r", nonce="n", qop="auth", algorithm="MD5, foo=bar""#,
        ]);
        assert!(build_digest_header(&injected[0], "GET", "/", "u", "p", 1, &c1).is_err());

        let sha512 = parse_auth_challenges(&[
            r#"Digest realm="r", nonce="n", qop="auth", algorithm="SHA-512-256""#,
        ]);
        assert!(build_digest_header(&sha512[0], "GET", "/", "u", "p", 1, &c1).is_err());

        let auth_int = parse_auth_challenges(&[
            r#"Digest realm="r", nonce="n", qop="auth-int", algorithm="SHA-256""#,
        ]);
        assert!(build_digest_header(&auth_int[0], "GET", "/", "u", "p", 1, &c1).is_err());

        let multi_qop = parse_auth_challenges(&[
            r#"Digest realm="r", nonce="n", qop="auth, auth-int", algorithm="SHA-256""#,
        ]);
        let hdr = build_digest_header(&multi_qop[0], "GET", "/", "u", "p", 1, &c1).expect("auth");
        assert!(hdr.contains("algorithm=SHA-256"));
        assert!(hdr.contains("qop=auth"));
    }
}
