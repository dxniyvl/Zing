mod common;

use std::collections::HashMap;
use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use flate2::Compression;
use flate2::write::DeflateEncoder;
use md5::Md5;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;
use zing_core::antivirus::scan_file;
use zing_core::engine::telemetry::ActiveTelemetry;
use zing_core::limiter::{HierarchicalLimiter, TokenBucket};
use zing_core::net::ftp::{
    FtpOptions, FtpTlsMode, download_ftp_with_options, probe_ftp_with_options,
};
use zing_core::net::probe::{resolve_filename, sanitize_windows_filename};
use zing_core::net::proxy::{
    build_http_client_with_proxy, build_http_client_with_proxy_and_roots,
    build_http_client_with_windows_proxy_rules, parse_windows_proxy_rules,
    should_bypass_proxy_host,
};
use zing_core::storage::db::StateDb;
use zing_core::storage::file::compute_sha256_file;
use zing_core::zip_preview::{extract_zip_entry, extract_zip_entry_to_root, zip_preview};
use zing_core::{CoreError, CredentialEntry, CredentialScope, DownloadEngine, EngineConfig};
use zing_ipc::{
    AddDownloadParams, AntivirusConfig, AntivirusScanOutcome, AuthScheme, CookieSpec,
    DownloadState, ErrorCode, FtpMode, ProxyConfig, ProxyKind, StartMode, ZipEntryInfo,
};

use common::{
    MockHttpServer, compile_mock_av_exe, expected_sha256, fill_deterministic,
    test_tls_server_config_and_ca_der,
};

fn make_engine(tmp: &TempDir) -> DownloadEngine {
    let db_path = tmp.path().join("state.db");
    let save_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&save_dir).expect("mkdir downloads");
    DownloadEngine::new(EngineConfig::new(db_path, save_dir)).expect("create engine")
}

// ============================================================================
// 1. Auth: Basic & Digest 401 Origin, Basic & Digest 407 Proxy (Vault Proxy
//    Scope), and Clean Unsupported-Auth Error on NTLM-Only 401
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn verify_digest_header(
    header: &str,
    method: &str,
    expected_uri: &str,
    user: &str,
    pass: &str,
    realm: &str,
    nonce: &str,
    use_sha256: bool,
) -> bool {
    let Some(rest) = header.strip_prefix("Digest ") else {
        return false;
    };
    let mut map = HashMap::new();
    for part in rest.split(',') {
        if let Some((k, v)) = part.split_once('=') {
            map.insert(
                k.trim().to_ascii_lowercase(),
                v.trim().trim_matches('"').to_string(),
            );
        }
    }
    let Some(resp) = map.get("response") else {
        return false;
    };
    let Some(nc) = map.get("nc") else {
        return false;
    };
    let Some(cnonce) = map.get("cnonce") else {
        return false;
    };
    let Some(uri) = map.get("uri") else {
        return false;
    };
    if uri != expected_uri {
        return false;
    }
    let hash = |s: &str| {
        if use_sha256 {
            let mut h = Sha256::new();
            h.update(s.as_bytes());
            hex::encode(h.finalize())
        } else {
            let mut h = Md5::new();
            h.update(s.as_bytes());
            hex::encode(h.finalize())
        }
    };
    let ha1 = hash(&format!("{user}:{realm}:{pass}"));
    let ha2 = hash(&format!("{method}:{uri}"));
    let expected = hash(&format!("{ha1}:{nonce}:{nc}:{cnonce}:auth:{ha2}"));
    resp.eq_ignore_ascii_case(&expected)
}

#[derive(Clone, Copy)]
enum ProxyAuthMode {
    Basic,
    DigestSha256,
}

async fn start_407_proxy(mode: ProxyAuthMode) -> (SocketAddr, Arc<AtomicUsize>, oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind 407 proxy");
    let addr = listener.local_addr().expect("addr");
    let authed_forwards = Arc::new(AtomicUsize::new(0));
    let (tx, mut rx) = oneshot::channel();
    let counter = authed_forwards.clone();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                res = listener.accept() => {
                    let Ok((stream, _)) = res else { break; };
                    let counter = counter.clone();
                    tokio::spawn(async move {
                        handle_407_proxy_conn(stream, mode, counter).await;
                    });
                }
            }
        }
    });

    (addr, authed_forwards, tx)
}

async fn handle_407_proxy_conn(
    stream: TcpStream,
    mode: ProxyAuthMode,
    counter: Arc<AtomicUsize>,
) {
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);

    let mut req_line = String::new();
    if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
        return;
    }
    let mut parts = req_line.trim_end_matches(['\r', '\n']).split_whitespace();
    let Some(method) = parts.next() else { return };
    let Some(target) = parts.next() else { return };

    let mut headers = Vec::new();
    let mut proxy_auth = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("proxy-authorization") {
                proxy_auth = Some(v.trim().to_string());
                continue;
            }
            if k.eq_ignore_ascii_case("proxy-connection") {
                continue;
            }
            headers.push(trimmed.to_string());
        }
    }

    let authorized = match mode {
        ProxyAuthMode::Basic => {
            let expected = format!("Basic {}", B64.encode("pbasic:pbasic-secret"));
            proxy_auth.as_deref() == Some(expected.as_str())
        }
        ProxyAuthMode::DigestSha256 => proxy_auth.as_deref().is_some_and(|hdr| {
            verify_digest_header(
                hdr,
                method,
                target,
                "pdigest",
                "pdigest-secret",
                "ProxyDigestRealm",
                "proxynonce407",
                true,
            )
        }),
    };

    if !authorized {
        let resp = match mode {
            ProxyAuthMode::Basic => "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"ProxyBasicRealm\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ProxyAuthMode::DigestSha256 => "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Digest realm=\"ProxyDigestRealm\", qop=\"auth\", algorithm=SHA-256, nonce=\"proxynonce407\", opaque=\"popq\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        };
        let _ = w.write_all(resp.as_bytes()).await;
        return;
    }

    let Ok(url) = Url::parse(target) else {
        return;
    };
    let host = url.host_str().unwrap_or("127.0.0.1");
    let port = url.port_or_known_default().unwrap_or(80);
    let path = match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_string(),
    };
    let Ok(mut upstream) = TcpStream::connect((host, port)).await else {
        return;
    };
    counter.fetch_add(1, Ordering::Relaxed);

    let mut forward = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    for h in headers {
        if !h.to_ascii_lowercase().starts_with("connection:") {
            forward.push_str(&h);
            forward.push_str("\r\n");
        }
    }
    forward.push_str("\r\n");
    if upstream.write_all(forward.as_bytes()).await.is_err() {
        return;
    }
    let _ = tokio::io::copy(&mut upstream, &mut w).await;
}

async fn start_origin_auth_server() -> (SocketAddr, oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind origin");
    let addr = listener.local_addr().expect("addr");
    let (tx, mut rx) = oneshot::channel();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                res = listener.accept() => {
                    let Ok((stream, _)) = res else { break; };
                    tokio::spawn(async move {
                        handle_origin_auth_conn(stream).await;
                    });
                }
            }
        }
    });

    (addr, tx)
}

async fn handle_origin_auth_conn(stream: TcpStream) {
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);
    let size: u64 = 128 * 1024;
    let seed: u64 = 0x4010_4070_ABCD_EF01;

    loop {
        let mut req_line = String::new();
        if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
            break;
        }
        let mut parts = req_line.trim_end_matches(['\r', '\n']).split_whitespace();
        let Some(method) = parts.next() else { break };
        let Some(path) = parts.next() else { break };

        let mut hdrs = HashMap::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" || line == "\n"
            {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                hdrs.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }

        let close_after = hdrs
            .get("connection")
            .is_some_and(|v| v.eq_ignore_ascii_case("close"));
        let auth = hdrs.get("authorization").map(String::as_str).unwrap_or("");
        match path {
            "/basic" => {
                let exp = format!("Basic {}", B64.encode("obasic:obasic-pass"));
                if auth != exp {
                    let _ = w
                        .write_all(b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"OriginBasic\"\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    if close_after {
                        break;
                    }
                    continue;
                }
            }
            "/digest-md5" => {
                if !verify_digest_header(
                    auth,
                    method,
                    path,
                    "omd5",
                    "omd5-pass",
                    "OriginMd5",
                    "md5nonce123",
                    false,
                ) {
                    let _ = w
                        .write_all(b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"OriginMd5\", qop=\"auth\", algorithm=MD5, nonce=\"md5nonce123\"\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    if close_after {
                        break;
                    }
                    continue;
                }
            }
            "/digest-sha256" => {
                if !verify_digest_header(
                    auth,
                    method,
                    path,
                    "osha",
                    "osha-pass",
                    "OriginSha",
                    "shanon456",
                    true,
                ) {
                    let _ = w
                        .write_all(b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"OriginSha\", qop=\"auth\", algorithm=SHA-256, nonce=\"shanon456\"\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    if close_after {
                        break;
                    }
                    continue;
                }
            }
            "/ntlm-only" => {
                let _ = w
                    .write_all(b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: NTLM\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                break;
            }
            _ => {}
        }

        let range = hdrs.get("range").and_then(|r| {
            let b = r.strip_prefix("bytes=")?;
            let (s, e) = b.split_once('-')?;
            Some((s.parse::<u64>().ok()?, e.parse::<u64>().ok()?))
        });

        let (start, end, status_line, cr_hdr) = match range {
            Some((s, e)) => {
                let e = e.min(size - 1);
                (
                    s,
                    e,
                    "HTTP/1.1 206 Partial Content",
                    format!("Content-Range: bytes {s}-{e}/{size}\r\n"),
                )
            }
            None => (0, size - 1, "HTTP/1.1 200 OK", String::new()),
        };
        let len = end - start + 1;
        let resp_hdr = format!(
            "{status_line}\r\nAccept-Ranges: bytes\r\nContent-Length: {len}\r\n{cr_hdr}ETag: \"o-v1\"\r\n\r\n"
        );
        if w.write_all(resp_hdr.as_bytes()).await.is_err() {
            break;
        }
        if method != "HEAD" {
            let mut buf = vec![0u8; len as usize];
            fill_deterministic(seed, start, &mut buf);
            if w.write_all(&buf).await.is_err() {
                break;
            }
        }
        if hdrs
            .get("connection")
            .is_some_and(|v| v.eq_ignore_ascii_case("close"))
        {
            break;
        }
    }
}

#[tokio::test]
async fn auth_401_origin_basic_digest_407_proxy_vault_and_ntlm_unsupported() {
    let (origin_addr, _origin_stop) = start_origin_auth_server().await;
    let (basic_proxy_addr, basic_proxy_hits, _bp_stop) = start_407_proxy(ProxyAuthMode::Basic).await;
    let (digest_proxy_addr, digest_proxy_hits, _dp_stop) =
        start_407_proxy(ProxyAuthMode::DigestSha256).await;

    let tmp = TempDir::new().expect("tmp");
    let engine = make_engine(&tmp);
    let vault = engine.vault().expect("vault");

    let expected_hash = expected_sha256(0x4010_4070_ABCD_EF01, 128 * 1024);

    // Save origin Site credentials
    for (realm, scheme, user, pass) in [
        ("OriginBasic", AuthScheme::Basic, "obasic", "obasic-pass"),
        ("OriginMd5", AuthScheme::Digest, "omd5", "omd5-pass"),
        ("OriginSha", AuthScheme::Digest, "osha", "osha-pass"),
    ] {
        vault
            .save(&CredentialEntry {
                scope: CredentialScope::Site,
                host: "127.0.0.1".to_string(),
                realm: realm.to_string(),
                scheme: Some(scheme),
                domain: None,
                username: user.to_string(),
                password: pass.to_string(),
            })
            .expect("save site cred");
    }

    // Save proxy credentials strictly under `CredentialScope::Proxy` (NO username/password on ProxyConfig!).
    vault
        .save(&CredentialEntry {
            scope: CredentialScope::Proxy,
            host: "127.0.0.1".to_string(),
            realm: "ProxyBasicRealm".to_string(),
            scheme: Some(AuthScheme::Basic),
            domain: None,
            username: "pbasic".to_string(),
            password: "pbasic-secret".to_string(),
        })
        .expect("save proxy basic cred");
    vault
        .save(&CredentialEntry {
            scope: CredentialScope::Proxy,
            host: "127.0.0.1".to_string(),
            realm: "ProxyDigestRealm".to_string(),
            scheme: Some(AuthScheme::Digest),
            domain: None,
            username: "pdigest".to_string(),
            password: "pdigest-secret".to_string(),
        })
        .expect("save proxy digest cred");

    // 1. Origin 401 Basic, Digest MD5, Digest SHA-256
    for (path, fname) in [
        ("/basic", "origin_basic.bin"),
        ("/digest-md5", "origin_md5.bin"),
        ("/digest-sha256", "origin_sha256.bin"),
    ] {
        let mut p = AddDownloadParams::new(format!("http://{origin_addr}{path}"));
        p.filename_override = Some(fname.to_string());
        p.max_connections = Some(2);
        let d = engine.add_download(p).expect("add origin auth");
        let done = engine
            .wait_for_terminal(d.id, Duration::from_secs(15))
            .await
            .expect("wait");
        assert_eq!(done.state, DownloadState::Completed, "failed for {path}: {:?}", done.error);
        assert_eq!(
            compute_sha256_file(&Path::new(&done.save_dir).join(&done.filename)).expect("sha"),
            expected_hash
        );
    }

    // 2. Proxy 407 Basic (querying CredentialScope::Proxy) -> unauthenticated origin path
    let mut p_pbasic = AddDownloadParams::new(format!("http://{origin_addr}/public"));
    p_pbasic.filename_override = Some("proxy_407_basic.bin".to_string());
    p_pbasic.max_connections = Some(2);
    p_pbasic.proxy = Some(ProxyConfig {
        kind: ProxyKind::Http,
        host: basic_proxy_addr.ip().to_string(),
        port: basic_proxy_addr.port(),
        username: None,
        password: None,
        no_proxy: Vec::new(),
        fallback_proxies: Vec::new(),
        fallback_to_direct: false,
    });
    let d_pb = engine.add_download(p_pbasic).expect("add proxy basic");
    let done_pb = engine
        .wait_for_terminal(d_pb.id, Duration::from_secs(15))
        .await
        .expect("wait proxy basic");
    assert_eq!(done_pb.state, DownloadState::Completed, "{:?}", done_pb.error);
    assert!(basic_proxy_hits.load(Ordering::Relaxed) >= 1);
    assert_eq!(
        compute_sha256_file(&Path::new(&done_pb.save_dir).join(&done_pb.filename)).expect("sha"),
        expected_hash
    );

    // 3. Proxy 407 Digest SHA-256 (querying CredentialScope::Proxy) + Origin 401 Basic chained!
    let mut p_pdigest = AddDownloadParams::new(format!("http://{origin_addr}/basic"));
    p_pdigest.filename_override = Some("proxy_407_digest.bin".to_string());
    p_pdigest.max_connections = Some(2);
    p_pdigest.proxy = Some(ProxyConfig {
        kind: ProxyKind::Http,
        host: digest_proxy_addr.ip().to_string(),
        port: digest_proxy_addr.port(),
        username: None,
        password: None,
        no_proxy: Vec::new(),
        fallback_proxies: Vec::new(),
        fallback_to_direct: false,
    });
    let d_pd = engine.add_download(p_pdigest).expect("add proxy digest");
    let done_pd = engine
        .wait_for_terminal(d_pd.id, Duration::from_secs(15))
        .await
        .expect("wait proxy digest");
    assert_eq!(done_pd.state, DownloadState::Completed, "{:?}", done_pd.error);
    assert!(digest_proxy_hits.load(Ordering::Relaxed) >= 1);
    assert_eq!(
        compute_sha256_file(&Path::new(&done_pd.save_dir).join(&done_pd.filename)).expect("sha"),
        expected_hash
    );

    // 4. NTLM-only 401 challenge returns a clean unsupported-auth error
    let mut p_ntlm = AddDownloadParams::new(format!("http://{origin_addr}/ntlm-only"));
    p_ntlm.filename_override = Some("ntlm_rejected.bin".to_string());
    let d_ntlm = engine.add_download(p_ntlm).expect("add ntlm");
    let done_ntlm = engine
        .wait_for_terminal(d_ntlm.id, Duration::from_secs(10))
        .await
        .expect("wait ntlm");
    assert_eq!(done_ntlm.state, DownloadState::Error);
    let err = done_ntlm.error.expect("ntlm error info");
    assert_eq!(err.code, ErrorCode::AuthRequired);
    assert_eq!(err.http_status, Some(401));
    assert!(
        err.message.contains("Unsupported") && err.message.contains("NTLM"),
        "expected clear unsupported NTLM error, got: {}",
        err.message
    );

    engine.shutdown_graceful().await;
}

// ============================================================================
// 2. DPAPI Encryption, Ephemeral Mode, Secret Redaction & URL Userinfo Stripping
// ============================================================================

#[tokio::test]
async fn dpapi_encrypts_sqlite_secrets_ephemeral_mode_redacts_debug_and_strips_url_userinfo() {
    let tmp = TempDir::new().expect("tmp");
    let db_path = tmp.path().join("secrets.db");
    let save_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&save_dir).expect("mkdir");

    // Start a tiny HTTP server that records received Authorization & Cookie headers.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let seen_headers: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = seen_headers.clone();
    let (stop_tx, mut stop_rx) = oneshot::channel();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                res = listener.accept() => {
                    let Ok((stream, _)) = res else { break; };
                    let seen = seen_clone.clone();
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        let mut req_line = String::new();
                        if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let method = req_line.split_whitespace().next().unwrap_or("GET").to_string();
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':') {
                                seen.lock().expect("lock").push((
                                    k.trim().to_ascii_lowercase(),
                                    v.trim().to_string(),
                                ));
                            }
                        }
                        let body = b"ephemeral-ok-payload";
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = w.write_all(hdr.as_bytes()).await;
                        if method != "HEAD" {
                            let _ = w.write_all(body).await;
                        }
                    });
                }
            }
        }
    });

    let engine = DownloadEngine::new(EngineConfig::new(db_path.clone(), save_dir.clone()))
        .expect("engine");

    let cookie = CookieSpec {
        name: "session_id".to_string(),
        value: "TopSecretCookieVal789".to_string(),
        domain: "127.0.0.1".to_string(),
        path: "/".to_string(),
        secure: false,
        http_only: true,
        host_only: false,
        expires_at_ms: None,
    };
    let mut headers = HashMap::new();
    headers.insert(
        "Authorization".to_string(),
        "Bearer TopSecretJwt123".to_string(),
    );
    headers.insert("X-Safe-Header".to_string(), "visible-value".to_string());

    let mut params = AddDownloadParams::new(format!(
        "http://alice:SuperSecretUrlPass99@{addr}/file.bin"
    ));
    params.source_page_url = Some("https://bob:PagePass88@example.com/private".to_string());
    params.headers = headers.clone();
    params.cookies = vec![cookie.clone()];
    params.start_mode = StartMode::Paused;
    params.filename_override = Some("secret_check.bin".to_string());

    // 1. Custom redacted `Debug` on CookieSpec and AddDownloadParams
    let cookie_dbg = format!("{cookie:?}");
    assert!(cookie_dbg.contains("[REDACTED]"));
    assert!(!cookie_dbg.contains("TopSecretCookieVal789"));

    let params_dbg = format!("{params:?}");
    assert!(!params_dbg.contains("TopSecretCookieVal789"));
    assert!(!params_dbg.contains("TopSecretJwt123"));
    assert!(!params_dbg.contains("SuperSecretUrlPass99"));
    assert!(!params_dbg.contains("PagePass88"));
    assert!(params_dbg.contains("visible-value"));

    // 2. Non-ephemeral add_download: strips URL userinfo, stores creds in DPAPI vault, DPAPI-encrypts headers/cookies
    let summary = engine.add_download(params).expect("add paused");
    assert!(!summary.url.contains("SuperSecretUrlPass99"));
    assert!(!summary.url.contains("alice:"));
    assert!(
        !summary
            .source_page_url
            .as_deref()
            .unwrap_or("")
            .contains("PagePass88")
    );

    // Inspect persisted record + redacted Debug on PersistedDownload
    let db = StateDb::open_with_save_dir(&db_path, &save_dir).expect("open db");
    let loaded = db
        .load_download(summary.id)
        .expect("load")
        .expect("exists");
    assert_eq!(
        loaded.headers.get("Authorization").map(String::as_str),
        Some("Bearer TopSecretJwt123")
    );
    assert_eq!(loaded.cookies.len(), 1);
    assert_eq!(loaded.cookies[0].value, "TopSecretCookieVal789");

    let persisted_dbg = format!("{loaded:?}");
    assert!(!persisted_dbg.contains("TopSecretCookieVal789"));
    assert!(!persisted_dbg.contains("TopSecretJwt123"));
    assert!(!persisted_dbg.contains("SuperSecretUrlPass99"));

    // Extracted URL userinfo must be retrievable from DPAPI CredentialVault
    let vault_cred = engine
        .vault()
        .expect("vault")
        .find(CredentialScope::Site, "127.0.0.1", None)
        .expect("find")
        .expect("vault cred stored");
    assert_eq!(vault_cred.username, "alice");
    assert_eq!(vault_cred.password, "SuperSecretUrlPass99");

    // Verify raw SQLite row contains ZERO plaintext secrets!
    type RawSecretRow = (
        String,
        Option<String>,
        String,
        String,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
    );
    let raw_conn = rusqlite::Connection::open(&db_path).expect("raw sqlite");
    let (url_col, src_col, hdr_json, ck_json, hdr_blob, ck_blob): RawSecretRow = raw_conn
        .query_row(
            "SELECT url, source_page_url, headers_json, cookies_json, headers_blob, cookies_blob FROM downloads WHERE id = ?1",
            rusqlite::params![summary.id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .expect("query raw row");
    assert!(!url_col.contains("SuperSecretUrlPass99"));
    assert!(!src_col.unwrap_or_default().contains("PagePass88"));
    assert_eq!(hdr_json, "{}");
    assert_eq!(ck_json, "[]");
    let hb = hdr_blob.expect("DPAPI headers_blob present");
    let cb = ck_blob.expect("DPAPI cookies_blob present");
    assert!(!hb.windows(b"TopSecretJwt123".len()).any(|w| w == b"TopSecretJwt123"));
    assert!(!cb.windows(b"TopSecretCookieVal789".len()).any(|w| w == b"TopSecretCookieVal789"));

    // 3. Ephemeral session mode: headers/cookies work in RAM, NEVER persisted to SQLite (not even encrypted!)
    let mut eph = AddDownloadParams::new(format!("http://{addr}/ephemeral.bin"));
    eph.ephemeral_session = true;
    eph.source_page_url = Some("https://private.example.com/incognito".to_string());
    eph.headers.insert(
        "Authorization".to_string(),
        "Bearer EphemeralOnlySecret".to_string(),
    );
    eph.cookies.push(CookieSpec {
        name: "incog".to_string(),
        value: "EphemeralCookieVal".to_string(),
        domain: "127.0.0.1".to_string(),
        path: "/".to_string(),
        secure: false,
        http_only: true,
        host_only: false,
        expires_at_ms: None,
    });
    eph.filename_override = Some("ephemeral.bin".to_string());
    let eph_added = engine.add_download(eph).expect("add ephemeral");
    let eph_done = engine
        .wait_for_terminal(eph_added.id, Duration::from_secs(10))
        .await
        .expect("wait ephemeral");
    assert_eq!(eph_done.state, DownloadState::Completed);

    use rusqlite::OptionalExtension;
    let eph_row: Option<String> = raw_conn
        .query_row(
            "SELECT url FROM downloads WHERE id = ?1",
            rusqlite::params![eph_added.id.to_string()],
            |r| r.get(0),
        )
        .optional()
        .expect("query ephemeral row");
    assert!(
        eph_row.is_none(),
        "ephemeral download must never be persisted to SQLite downloads table, got {eph_row:?}"
    );

    // Verify server actually received the RAM-only headers & cookies!
    {
        let seen = seen_headers.lock().expect("lock");
        assert!(
            seen.iter()
                .any(|(k, v)| k == "authorization" && v == "Bearer EphemeralOnlySecret")
        );
        assert!(
            seen.iter()
                .any(|(k, v)| k == "cookie" && v.contains("incog=EphemeralCookieVal"))
        );
    }

    let _ = stop_tx.send(());
    engine.shutdown_graceful().await;
}

// ============================================================================
// 3. Remote ZIP Security: Zip-Slip, Deflate Bomb, 200 OK Guard, Large-Comment
//    ZIP64 & Missing 0x0001 Extra-Field Errors
// ============================================================================

struct RawZipSpec<'a> {
    name: &'a str,
    method: u16,
    compressed: &'a [u8],
    declared_uncomp: u64,
    crc32: u32,
    use_zip64: bool,
    omit_zip64_extra: bool,
    comment: &'a [u8],
}

fn build_custom_zip(spec: &RawZipSpec<'_>) -> Vec<u8> {
    let mut zip = Vec::new();
    let lfh_offset = 0u64;
    zip.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
    zip.extend_from_slice(&20u16.to_le_bytes());
    zip.extend_from_slice(&(1u16 << 11).to_le_bytes());
    zip.extend_from_slice(&spec.method.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&spec.crc32.to_le_bytes());
    zip.extend_from_slice(&(spec.compressed.len() as u32).to_le_bytes());
    zip.extend_from_slice(&(spec.declared_uncomp.min(u32::MAX as u64) as u32).to_le_bytes());
    zip.extend_from_slice(&(spec.name.len() as u16).to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(spec.name.as_bytes());
    zip.extend_from_slice(spec.compressed);

    let cd_offset = zip.len() as u64;
    zip.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
    zip.extend_from_slice(&45u16.to_le_bytes());
    zip.extend_from_slice(&45u16.to_le_bytes());
    zip.extend_from_slice(&(1u16 << 11).to_le_bytes());
    zip.extend_from_slice(&spec.method.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&spec.crc32.to_le_bytes());

    let mut extra = Vec::new();
    let (comp_32, uncomp_32, off_32) = if spec.use_zip64 {
        if !spec.omit_zip64_extra {
            extra.extend_from_slice(&0x0001u16.to_le_bytes());
            extra.extend_from_slice(&24u16.to_le_bytes());
            extra.extend_from_slice(&spec.declared_uncomp.to_le_bytes());
            extra.extend_from_slice(&(spec.compressed.len() as u64).to_le_bytes());
            extra.extend_from_slice(&lfh_offset.to_le_bytes());
        }
        (u32::MAX, u32::MAX, u32::MAX)
    } else {
        (
            spec.compressed.len() as u32,
            spec.declared_uncomp as u32,
            lfh_offset as u32,
        )
    };

    zip.extend_from_slice(&comp_32.to_le_bytes());
    zip.extend_from_slice(&uncomp_32.to_le_bytes());
    zip.extend_from_slice(&(spec.name.len() as u16).to_le_bytes());
    zip.extend_from_slice(&(extra.len() as u16).to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u32.to_le_bytes());
    zip.extend_from_slice(&off_32.to_le_bytes());
    zip.extend_from_slice(spec.name.as_bytes());
    zip.extend_from_slice(&extra);
    let cd_size = zip.len() as u64 - cd_offset;

    if spec.use_zip64 {
        let z64_eocd_offset = zip.len() as u64;
        zip.extend_from_slice(&0x0606_4B50u32.to_le_bytes());
        zip.extend_from_slice(&44u64.to_le_bytes());
        zip.extend_from_slice(&45u16.to_le_bytes());
        zip.extend_from_slice(&45u16.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&1u64.to_le_bytes());
        zip.extend_from_slice(&1u64.to_le_bytes());
        zip.extend_from_slice(&cd_size.to_le_bytes());
        zip.extend_from_slice(&cd_offset.to_le_bytes());

        zip.extend_from_slice(&0x0706_4B50u32.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&z64_eocd_offset.to_le_bytes());
        zip.extend_from_slice(&1u32.to_le_bytes());
    }

    zip.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    let e16 = if spec.use_zip64 { u16::MAX } else { 1u16 };
    let cs32 = if spec.use_zip64 { u32::MAX } else { cd_size as u32 };
    let co32 = if spec.use_zip64 { u32::MAX } else { cd_offset as u32 };
    zip.extend_from_slice(&e16.to_le_bytes());
    zip.extend_from_slice(&e16.to_le_bytes());
    zip.extend_from_slice(&cs32.to_le_bytes());
    zip.extend_from_slice(&co32.to_le_bytes());
    zip.extend_from_slice(&(spec.comment.len() as u16).to_le_bytes());
    zip.extend_from_slice(spec.comment);
    zip
}

async fn start_static_zip_server(
    payload: Vec<u8>,
    force_200_on_range_get: bool,
) -> (String, Arc<AtomicU64>, oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind zip srv");
    let addr = listener.local_addr().expect("addr");
    let payload = Arc::new(payload);
    let served = Arc::new(AtomicU64::new(0));
    let (tx, mut rx) = oneshot::channel();
    let p_clone = payload.clone();
    let s_clone = served.clone();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                res = listener.accept() => {
                    let Ok((stream, _)) = res else { break; };
                    let p = p_clone.clone();
                    let s = s_clone.clone();
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        loop {
                            let mut req_line = String::new();
                            if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                                break;
                            }
                            let method = req_line.split_whitespace().next().unwrap_or("GET").to_string();
                            let mut range_hdr = None;
                            loop {
                                let mut line = String::new();
                                if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                                    break;
                                }
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("range")
                                {
                                    range_hdr = Some(v.trim().to_string());
                                }
                            }
                            let total = p.len();
                            if method == "HEAD" {
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {total}\r\n\r\n"
                                );
                                if w.write_all(hdr.as_bytes()).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                            if force_200_on_range_get {
                                // Misbehaving server ignores Range and returns 200 OK with full body!
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                                );
                                if w.write_all(hdr.as_bytes()).await.is_err() {
                                    break;
                                }
                                for chunk in p.chunks(32 * 1024) {
                                    if w.write_all(chunk).await.is_err() {
                                        break;
                                    }
                                    s.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                                }
                                break;
                            }
                            if let Some(raw) = range_hdr
                                && let Some(spec) = raw.strip_prefix("bytes=")
                                && let Some((st, en)) = spec.split_once('-')
                                && let (Ok(start), Ok(end)) = (st.parse::<usize>(), en.parse::<usize>())
                            {
                                let end = end.min(total - 1);
                                let slice = &p[start..=end];
                                let hdr = format!(
                                    "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{total}\r\n\r\n",
                                    slice.len()
                                );
                                if w.write_all(hdr.as_bytes()).await.is_err() {
                                    break;
                                }
                                s.fetch_add(slice.len() as u64, Ordering::Relaxed);
                                if w.write_all(slice).await.is_err() {
                                    break;
                                }
                            }
                        }
                    });
                }
            }
        }
    });

    (format!("http://{addr}/test.zip"), served, tx)
}

#[tokio::test]
async fn remote_zip_security_zip_slip_bomb_200_ok_and_zip64_edge_cases() {
    let client = build_http_client_with_proxy(None).expect("client");
    let tmp = TempDir::new().expect("tmp");

    // 1. Zip-Slip rejection during preview parsing AND during extraction
    let payload = b"evil-content";
    let zip_slip_bytes = build_custom_zip(&RawZipSpec {
        name: "../../outside_evil.txt",
        method: 0,
        compressed: payload,
        declared_uncomp: payload.len() as u64,
        crc32: crc32fast::hash(payload),
        use_zip64: false,
        omit_zip64_extra: false,
        comment: b"",
    });
    let (slip_url, _, _s1) = start_static_zip_server(zip_slip_bytes, false).await;
    let err = zip_preview(&client, &slip_url, &HashMap::new(), &[], None, None)
        .await
        .expect_err("Zip-Slip must be rejected during preview");
    assert!(matches!(err, CoreError::ZipPreview(_)));

    // Direct extraction of crafted Zip-Slip ZipEntryInfo must also fail!
    let bad_entry = ZipEntryInfo {
        index: 0,
        name: "../escape.txt".to_string(),
        is_dir: false,
        compression_method: 0,
        compressed_size: payload.len() as u64,
        uncompressed_size: payload.len() as u64,
        crc32: crc32fast::hash(payload),
        modified_timestamp_ms: None,
        local_header_offset: 0,
    };
    let root_dir = tmp.path().join("confined_root");
    assert!(
        extract_zip_entry_to_root(
            &client,
            &slip_url,
            &HashMap::new(),
            &[],
            None,
            None,
            &bad_entry,
            &root_dir,
        )
        .await
        .is_err()
    );
    assert!(!tmp.path().join("escape.txt").exists());

    // 2. Deflate ZIP-bomb size cap: 8 MiB of zeros compressed to ~8 KiB, declared as 1024 bytes!
    let bomb_plain = vec![0u8; 8 * 1024 * 1024];
    let mut enc = DeflateEncoder::new(Vec::new(), Compression::best());
    enc.write_all(&bomb_plain).expect("deflate bomb");
    let bomb_deflated = enc.finish().expect("finish bomb");
    assert!(bomb_deflated.len() < 32 * 1024);

    let bomb_zip = build_custom_zip(&RawZipSpec {
        name: "bomb.bin",
        method: 8,
        compressed: &bomb_deflated,
        declared_uncomp: 1024, // Lie: claim only 1 KiB uncompressed!
        crc32: crc32fast::hash(&bomb_plain),
        use_zip64: false,
        omit_zip64_extra: false,
        comment: b"",
    });
    let (bomb_url, _, _s2) = start_static_zip_server(bomb_zip, false).await;
    let bomb_preview = zip_preview(&client, &bomb_url, &HashMap::new(), &[], None, None)
        .await
        .expect("preview bomb");
    let bomb_out = tmp.path().join("bomb_out.bin");
    let bomb_err = extract_zip_entry(
        &client,
        &bomb_url,
        &HashMap::new(),
        &[],
        None,
        None,
        &bomb_preview.entries[0],
        &bomb_out,
    )
    .await
    .expect_err("ZIP bomb must fail size cap");
    assert!(
        matches!(bomb_err, CoreError::ZipPreview(ref m) if m.contains("ZIP bomb") || m.contains("exceeded")),
        "unexpected bomb error: {bomb_err:?}"
    );
    assert!(!bomb_out.exists());
    assert!(!tmp.path().join("bomb_out.bin.zingpart").exists());

    // 3. `200 OK` rejection in `fetch_range`: server advertises Accept-Ranges on HEAD, returns 200 OK on Range GET
    let huge_200 = vec![0xABu8; 4 * 1024 * 1024];
    let (ok200_url, _, _s3) = start_static_zip_server(huge_200, true).await;
    let err_200 = zip_preview(&client, &ok200_url, &HashMap::new(), &[], None, None)
        .await
        .expect_err("200 OK in fetch_range must be rejected");
    assert!(
        matches!(err_200, CoreError::ZipPreview(ref m) if m.contains("200 OK")),
        "expected 200 OK rejection, got: {err_200:?}"
    );

    // 4. Max-length 65,535-byte comment ZIP64 archive (tests MAX_EOCD_TAIL includes ZIP64_LOCATOR_LEN)
    let large_comment = vec![b'Z'; 65_535];
    let hello = b"zip64-with-65535-byte-comment-works!";
    let mut enc2 = DeflateEncoder::new(Vec::new(), Compression::default());
    enc2.write_all(hello).expect("deflate");
    let hello_comp = enc2.finish().expect("finish");
    let z64_big_comment = build_custom_zip(&RawZipSpec {
        name: "docs/max_comment.txt",
        method: 8,
        compressed: &hello_comp,
        declared_uncomp: hello.len() as u64,
        crc32: crc32fast::hash(hello),
        use_zip64: true,
        omit_zip64_extra: false,
        comment: &large_comment,
    });
    let (z64_url, _, _s4) = start_static_zip_server(z64_big_comment, false).await;
    let z64_preview = zip_preview(&client, &z64_url, &HashMap::new(), &[], None, None)
        .await
        .expect("ZIP64 with 65535-byte comment must parse");
    assert!(z64_preview.is_zip64);
    assert_eq!(z64_preview.comment.len(), 65_535);
    assert_eq!(z64_preview.entries.len(), 1);
    let extracted_path = extract_zip_entry_to_root(
        &client,
        &z64_url,
        &HashMap::new(),
        &[],
        None,
        None,
        &z64_preview.entries[0],
        &root_dir,
    )
    .await
    .expect("extract zip64 max comment entry");
    assert_eq!(std::fs::read(&extracted_path).expect("read"), hello);

    // 5. Missing `0x0001` ZIP64 extra field when u32::MAX sentinel is set -> Err(CoreError::ZipPreview)
    let missing_extra_zip = build_custom_zip(&RawZipSpec {
        name: "missing_extra.bin",
        method: 0,
        compressed: hello,
        declared_uncomp: hello.len() as u64,
        crc32: crc32fast::hash(hello),
        use_zip64: true,
        omit_zip64_extra: true,
        comment: b"",
    });
    let (miss_url, _, _s5) = start_static_zip_server(missing_extra_zip, false).await;
    let miss_err = zip_preview(&client, &miss_url, &HashMap::new(), &[], None, None)
        .await
        .expect_err("missing 0x0001 extra field must error");
    assert!(
        matches!(miss_err, CoreError::ZipPreview(ref m) if m.contains("0x0001")),
        "expected missing 0x0001 error, got: {miss_err:?}"
    );
}

// ============================================================================
// 4. Antivirus: Real Non-Shell Executable, Special Characters (`&`), Wrapper
//    Rejection (`.bat`/`.cmd`/`cmd.exe`), and Exit Codes 0, 1, 2
// ============================================================================

#[tokio::test]
async fn antivirus_real_exe_special_chars_exit_codes_and_shell_wrapper_rejection() {
    let tmp = TempDir::new().expect("tmp");
    let mock_av = compile_mock_av_exe();
    let mock_av_str = mock_av.to_string_lossy().into_owned();

    // File with `&` in its name to prove no shell command splitting occurs
    let special_file = tmp.path().join("report & calc.bin");
    std::fs::write(&special_file, b"clean-binary-data").expect("write special");
    let record_file = tmp.path().join("recorded_arg.txt");

    // 1. Exit code 0 -> Clean & `{file}` passed verbatim with `&`
    let res0 = scan_file(
        &AntivirusConfig {
            enabled: true,
            executable_path: Some(mock_av_str.clone()),
            args_template: vec![
                "--exit-code".into(),
                "0".into(),
                "--record".into(),
                record_file.to_string_lossy().into_owned(),
                "--file".into(),
                "{file}".into(),
            ],
            quarantine_on_detect: true,
            timeout_secs: 15,
        },
        &special_file,
    )
    .await
    .expect("scan exit 0");
    assert_eq!(res0, AntivirusScanOutcome::Clean);
    let recorded = std::fs::read_to_string(&record_file).expect("read recorded arg");
    assert!(
        recorded.ends_with("report & calc.bin"),
        "expected verbatim canonical path with '&', got: {recorded}"
    );

    // 2. Exit code 1 -> ScanError, NOT quarantined!
    let res1 = scan_file(
        &AntivirusConfig {
            enabled: true,
            executable_path: Some(mock_av_str.clone()),
            args_template: vec![
                "--exit-code".into(),
                "1".into(),
                "--echo".into(),
                "EngineBusyOrLocked".into(),
                "--file".into(),
                "{file}".into(),
            ],
            quarantine_on_detect: true,
            timeout_secs: 15,
        },
        &special_file,
    )
    .await
    .expect("scan exit 1");
    assert!(
        matches!(res1, AntivirusScanOutcome::ScanError { exit_code: 1, ref details } if details.contains("EngineBusyOrLocked")),
        "expected ScanError on exit code 1, got: {res1:?}"
    );
    assert!(special_file.exists(), "exit code 1 must NOT quarantine clean file");
    assert!(!tmp.path().join("report & calc.bin.zingquarantine").exists());

    // 3. Exit code 2 -> ThreatDetected & quarantined!
    let res2 = scan_file(
        &AntivirusConfig {
            enabled: true,
            executable_path: Some(mock_av_str.clone()),
            args_template: vec![
                "--exit-code".into(),
                "2".into(),
                "--echo".into(),
                "Trojan:Win32/Test".into(),
                "--file".into(),
                "{file}".into(),
            ],
            quarantine_on_detect: true,
            timeout_secs: 15,
        },
        &special_file,
    )
    .await
    .expect("scan exit 2");
    assert!(
        matches!(res2, AntivirusScanOutcome::ThreatDetected { exit_code: 2, quarantined_path: Some(_), .. }),
        "expected ThreatDetected on exit code 2, got: {res2:?}"
    );
    assert!(!special_file.exists());
    assert!(tmp.path().join("report & calc.bin.zingquarantine").exists());

    // 4. Reject `.bat`, `.cmd`, and `cmd.exe` shell wrappers
    let dummy_target = tmp.path().join("dummy.bin");
    std::fs::write(&dummy_target, b"ok").expect("write dummy");
    let bat_path = tmp.path().join("wrapper.bat");
    let cmd_path = tmp.path().join("wrapper.cmd");
    std::fs::write(&bat_path, b"@exit /b 0\r\n").expect("write bat");
    std::fs::write(&cmd_path, b"@exit /b 0\r\n").expect("write cmd");

    for bad_exe in [
        bat_path.to_string_lossy().into_owned(),
        cmd_path.to_string_lossy().into_owned(),
        "cmd.exe".to_string(),
    ] {
        let err = scan_file(
            &AntivirusConfig {
                enabled: true,
                executable_path: Some(bad_exe.clone()),
                args_template: vec!["--file".into(), "{file}".into()],
                quarantine_on_detect: true,
                timeout_secs: 15,
            },
            &dummy_target,
        )
        .await
        .expect_err("shell wrapper must be rejected");
        assert!(
            err.to_string().to_ascii_lowercase().contains("shell"),
            "expected shell rejection error for {bad_exe}, got: {err}"
        );
    }

    // 5. End-to-end engine check: exit code 1 fails with InternalError (NOT AntivirusDetected) and does NOT quarantine
    let server = MockHttpServer::start().await;
    let engine = make_engine(&tmp);
    engine.set_antivirus_config(AntivirusConfig {
        enabled: true,
        executable_path: Some(mock_av_str),
        args_template: vec![
            "--exit-code".into(),
            "1".into(),
            "--echo".into(),
            "ServiceUnavailable".into(),
            "--file".into(),
            "{file}".into(),
        ],
        quarantine_on_detect: true,
        timeout_secs: 15,
    });
    let mut p = AddDownloadParams::new(server.url("/range/32768"));
    p.filename_override = Some("exit1_not_quarantined.bin".to_string());
    let d = engine.add_download(p).expect("add");
    let done = engine
        .wait_for_terminal(d.id, Duration::from_secs(15))
        .await
        .expect("wait");
    assert_eq!(done.state, DownloadState::Error);
    let err = done.error.expect("err");
    assert_ne!(err.code, ErrorCode::AntivirusDetected);
    assert!(!Path::new(&done.save_dir).join("exit1_not_quarantined.bin.zingpart.zingquarantine").exists());
    engine.shutdown_graceful().await;
}

// ============================================================================
// 5. FTP / FTPS: Explicit & Implicit FTPS, REST Ordering After EPSV,
//    Percent-Decoded Paths, CRLF Rejection, Stalled I/O Cancel, Proxy Guard
// ============================================================================

#[derive(Clone, Copy)]
enum MockFtpTlsKind {
    Plain,
    Explicit,
    Implicit,
}

struct RecordedFtpState {
    commands: Mutex<Vec<String>>,
    pbsz_seen: AtomicBool,
    prot_p_seen: AtomicBool,
    dele_seen: AtomicBool,
}

impl Default for RecordedFtpState {
    fn default() -> Self {
        Self {
            commands: Mutex::new(Vec::new()),
            pbsz_seen: AtomicBool::new(false),
            prot_p_seen: AtomicBool::new(false),
            dele_seen: AtomicBool::new(false),
        }
    }
}

async fn start_mock_ftps_server(
    tls_kind: MockFtpTlsKind,
    tls_cfg: Option<Arc<rustls::ServerConfig>>,
    payload_size: u64,
    seed: u64,
    expected_path: &'static str,
    stall_after_bytes: Option<u64>,
) -> (SocketAddr, Arc<RecordedFtpState>, oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ftps");
    let addr = listener.local_addr().expect("addr");
    let state = Arc::new(RecordedFtpState::default());
    let (tx, mut rx) = oneshot::channel();
    let st_clone = state.clone();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                res = listener.accept() => {
                    let Ok((stream, _)) = res else { break; };
                    let st = st_clone.clone();
                    let cfg = tls_cfg.clone();
                    tokio::spawn(async move {
                        handle_mock_ftps_conn(
                            stream,
                            tls_kind,
                            cfg,
                            payload_size,
                            seed,
                            expected_path,
                            stall_after_bytes,
                            st,
                        )
                        .await;
                    });
                }
            }
        }
    });

    (addr, state, tx)
}

enum ServerStream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::server::TlsStream<TcpStream>>),
}

impl tokio::io::AsyncRead for ServerStream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => std::pin::Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl tokio::io::AsyncWrite for ServerStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => std::pin::Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => std::pin::Pin::new(s).poll_flush(cx),
            Self::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_flush(cx),
        }
    }
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => std::pin::Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_mock_ftps_conn(
    tcp: TcpStream,
    tls_kind: MockFtpTlsKind,
    tls_cfg: Option<Arc<rustls::ServerConfig>>,
    size: u64,
    seed: u64,
    expected_path: &str,
    stall_after_bytes: Option<u64>,
    state: Arc<RecordedFtpState>,
) {
    let acceptor = tls_cfg.map(TlsAcceptor::from);
    let stream = match tls_kind {
        MockFtpTlsKind::Implicit => {
            let Some(acc) = acceptor.as_ref() else { return };
            let Ok(tls) = acc.accept(tcp).await else { return };
            ServerStream::Tls(Box::new(tls))
        }
        MockFtpTlsKind::Plain | MockFtpTlsKind::Explicit => ServerStream::Plain(tcp),
    };

    let mut reader = BufReader::new(stream);
    if reader.get_mut().write_all(b"220 Zing Mock FTPS Ready\r\n").await.is_err() {
        return;
    }

    let mut pasv_listener: Option<TcpListener> = None;
    let mut rest_offset: u64 = 0;
    let mut data_tls = false;

    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
        state.commands.lock().expect("lock").push(trimmed.clone());

        let (cmd, arg) = match trimmed.split_once(' ') {
            Some((c, a)) => (c.to_ascii_uppercase(), a.trim()),
            None => (trimmed.to_ascii_uppercase(), ""),
        };

        match cmd.as_str() {
            "AUTH" if arg.eq_ignore_ascii_case("TLS") => {
                if reader.get_mut().write_all(b"234 Proceed with TLS\r\n").await.is_err() {
                    break;
                }
                let ServerStream::Plain(plain_tcp) = reader.into_inner() else {
                    break;
                };
                let Some(acc) = acceptor.as_ref() else { break };
                let Ok(tls) = acc.accept(plain_tcp).await else {
                    break;
                };
                reader = BufReader::new(ServerStream::Tls(Box::new(tls)));
            }
            "PBSZ" => {
                if arg == "0" {
                    state.pbsz_seen.store(true, Ordering::Relaxed);
                }
                let _ = reader.get_mut().write_all(b"200 PBSZ=0\r\n").await;
            }
            "PROT" => {
                if arg.eq_ignore_ascii_case("P") {
                    state.prot_p_seen.store(true, Ordering::Relaxed);
                    data_tls = true;
                }
                let _ = reader.get_mut().write_all(b"200 PROT P enabled\r\n").await;
            }
            "USER" => {
                let _ = reader.get_mut().write_all(b"331 Password required\r\n").await;
            }
            "PASS" => {
                let _ = reader.get_mut().write_all(b"230 Logged in\r\n").await;
            }
            "TYPE" => {
                let _ = reader.get_mut().write_all(b"200 Binary mode\r\n").await;
            }
            "SIZE" => {
                if arg == expected_path {
                    let _ = reader
                        .get_mut()
                        .write_all(format!("213 {size}\r\n").as_bytes())
                        .await;
                } else {
                    let _ = reader.get_mut().write_all(b"550 Not found\r\n").await;
                }
            }
            "MDTM" => {
                let _ = reader.get_mut().write_all(b"213 20251021072800\r\n").await;
            }
            "EPSV" => {
                let dl = TcpListener::bind("127.0.0.1:0").await.expect("bind data");
                let port = dl.local_addr().expect("addr").port();
                pasv_listener = Some(dl);
                let _ = reader
                    .get_mut()
                    .write_all(format!("229 Entering Extended Passive Mode (|||{port}|)\r\n").as_bytes())
                    .await;
            }
            "REST" => {
                rest_offset = arg.parse::<u64>().unwrap_or(0);
                let _ = reader
                    .get_mut()
                    .write_all(format!("350 Restarting at {rest_offset}\r\n").as_bytes())
                    .await;
            }
            "RETR" => {
                if arg != expected_path {
                    let _ = reader.get_mut().write_all(b"550 File not found\r\n").await;
                    continue;
                }
                let _ = reader
                    .get_mut()
                    .write_all(b"150 Opening data connection\r\n")
                    .await;
                let Some(dl) = pasv_listener.take() else { continue };
                let Ok((data_tcp, _)) = dl.accept().await else { continue };
                let mut data_stream = if data_tls {
                    let Some(acc) = acceptor.as_ref() else { continue };
                    let Ok(tls) = acc.accept(data_tcp).await else { continue };
                    ServerStream::Tls(Box::new(tls))
                } else {
                    ServerStream::Plain(data_tcp)
                };

                let mut off = rest_offset;
                rest_offset = 0;
                let mut sent_this_retr = 0u64;
                let mut buf = vec![0u8; 16 * 1024];
                while off < size {
                    let n = ((size - off) as usize).min(buf.len());
                    fill_deterministic(seed, off, &mut buf[..n]);
                    if data_stream.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                    off += n as u64;
                    sent_this_retr += n as u64;
                    if let Some(stall_at) = stall_after_bytes
                        && sent_this_retr >= stall_at
                    {
                        let _ = data_stream.flush().await;
                        // Stall indefinitely until client cancels!
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        break;
                    }
                }
                let _ = data_stream.shutdown().await;
                drop(data_stream);
                let _ = reader.get_mut().write_all(b"226 Transfer complete\r\n").await;
            }
            "DELE" => {
                state.dele_seen.store(true, Ordering::Relaxed);
                let _ = reader.get_mut().write_all(b"250 Deleted\r\n").await;
            }
            "QUIT" => {
                let _ = reader.get_mut().write_all(b"221 Bye\r\n").await;
                break;
            }
            _ => {
                let _ = reader.get_mut().write_all(b"502 Not implemented\r\n").await;
            }
        }
    }
}

#[tokio::test]
async fn ftp_ftps_explicit_implicit_rest_order_percent_decode_crlf_cancel_and_proxy() {
    let (server_tls_cfg, ca_der) = test_tls_server_config_and_ca_der();
    let tmp = TempDir::new().expect("tmp");
    let size: u64 = 128 * 1024;
    let seed: u64 = 0xF795_AA55_1234_5678;
    let expected_hash = expected_sha256(seed, size);
    let expected_path = "/my folder/hello world.bin";

    let unlimited = HierarchicalLimiter::new(
        Arc::new(TokenBucket::new(None)),
        Arc::new(TokenBucket::new(None)),
        Arc::new(TokenBucket::new(None)),
    );

    // 1. Explicit FTPS (`AUTH TLS` + `PBSZ 0` + `PROT P`) + percent-decoded path!
    let (exp_addr, exp_state, _e_stop) = start_mock_ftps_server(
        MockFtpTlsKind::Explicit,
        Some(server_tls_cfg.clone()),
        size,
        seed,
        expected_path,
        None,
    )
    .await;
    let exp_url = Url::parse(&format!(
        "ftps://{exp_addr}/my%20folder/hello%20world.bin"
    ))
    .expect("url");
    let exp_opts = FtpOptions {
        tls_mode: FtpTlsMode::Explicit,
        io_timeout: Duration::from_secs(10),
        proxy: None,
        extra_ca_der: vec![ca_der.clone()],
    };
    let cancel = CancellationToken::new();
    let exp_probe = probe_ftp_with_options(&exp_url, FtpMode::Passive, None, &exp_opts, &cancel)
        .await
        .expect("explicit ftps probe");
    assert_eq!(exp_probe.total_bytes, Some(size));
    assert_eq!(exp_probe.filename, "hello world.bin");

    let exp_file_path = tmp.path().join("explicit_ftps.bin");
    let exp_file = Arc::new(
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&exp_file_path)
            .expect("open"),
    );
    let exp_telem = Arc::new(ActiveTelemetry::new(
        Uuid::now_v7(),
        Some(size),
        0,
        DownloadState::Downloading,
    ));
    let written = download_ftp_with_options(
        &exp_url,
        FtpMode::Passive,
        0,
        None,
        exp_file.clone(),
        &unlimited,
        &exp_telem,
        &cancel,
        &exp_opts,
        None,
    )
    .await
    .expect("explicit ftps download");
    drop(exp_file);
    assert_eq!(written, size);
    assert!(exp_state.pbsz_seen.load(Ordering::Relaxed));
    assert!(exp_state.prot_p_seen.load(Ordering::Relaxed));
    assert_eq!(exp_telem.active_connections.load(Ordering::Relaxed), 0);
    assert_eq!(compute_sha256_file(&exp_file_path).expect("sha"), expected_hash);

    // 2. Implicit FTPS (immediate TLS + MUST send `PBSZ 0` and `PROT P`!)
    let (imp_addr, imp_state, _i_stop) = start_mock_ftps_server(
        MockFtpTlsKind::Implicit,
        Some(server_tls_cfg.clone()),
        size,
        seed,
        expected_path,
        None,
    )
    .await;
    let imp_url = Url::parse(&format!(
        "ftps://{imp_addr}/my%20folder/hello%20world.bin"
    ))
    .expect("url");
    let imp_opts = FtpOptions {
        tls_mode: FtpTlsMode::Implicit,
        io_timeout: Duration::from_secs(10),
        proxy: None,
        extra_ca_der: vec![ca_der.clone()],
    };
    let imp_file_path = tmp.path().join("implicit_ftps.bin");
    let imp_file = Arc::new(
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&imp_file_path)
            .expect("open"),
    );
    let imp_telem = Arc::new(ActiveTelemetry::new(
        Uuid::now_v7(),
        Some(size),
        0,
        DownloadState::Downloading,
    ));
    let imp_written = download_ftp_with_options(
        &imp_url,
        FtpMode::Passive,
        0,
        None,
        imp_file.clone(),
        &unlimited,
        &imp_telem,
        &cancel,
        &imp_opts,
        None,
    )
    .await
    .expect("implicit ftps download");
    drop(imp_file);
    assert_eq!(imp_written, size);
    assert!(
        imp_state.pbsz_seen.load(Ordering::Relaxed),
        "implicit FTPS MUST send PBSZ 0"
    );
    assert!(
        imp_state.prot_p_seen.load(Ordering::Relaxed),
        "implicit FTPS MUST send PROT P"
    );
    assert_eq!(compute_sha256_file(&imp_file_path).expect("sha"), expected_hash);

    // 3. `REST` ordering: MUST occur AFTER `EPSV`/`PASV` and immediately before `RETR` (RFC 3659 §5.4)
    let (ord_addr, ord_state, _o_stop) = start_mock_ftps_server(
        MockFtpTlsKind::Plain,
        None,
        size,
        seed,
        expected_path,
        None,
    )
    .await;
    let ord_url = Url::parse(&format!(
        "ftp://{ord_addr}/my%20folder/hello%20world.bin"
    ))
    .expect("url");
    let ord_file_path = tmp.path().join("rest_order.bin");
    let resume_off = 32 * 1024u64;
    let mut prefix = vec![0u8; resume_off as usize];
    fill_deterministic(seed, 0, &mut prefix);
    std::fs::write(&ord_file_path, &prefix).expect("write prefix");
    let ord_file = Arc::new(
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&ord_file_path)
            .expect("open"),
    );
    let ord_telem = Arc::new(ActiveTelemetry::new(
        Uuid::now_v7(),
        Some(size),
        resume_off,
        DownloadState::Downloading,
    ));
    let ord_opts = FtpOptions::default();
    download_ftp_with_options(
        &ord_url,
        FtpMode::Passive,
        resume_off,
        None,
        ord_file.clone(),
        &unlimited,
        &ord_telem,
        &cancel,
        &ord_opts,
        None,
    )
    .await
    .expect("ftp rest download");
    drop(ord_file);
    assert_eq!(compute_sha256_file(&ord_file_path).expect("sha"), expected_hash);

    let cmds = ord_state.commands.lock().expect("cmds").clone();
    let epsv_idx = cmds
        .iter()
        .position(|c| c == "EPSV" || c == "PASV")
        .expect("EPSV/PASV sent");
    let rest_idx = cmds
        .iter()
        .position(|c| c == &format!("REST {resume_off}"))
        .expect("REST sent");
    let retr_idx = cmds
        .iter()
        .position(|c| c.starts_with("RETR "))
        .expect("RETR sent");
    assert!(
        epsv_idx < rest_idx && rest_idx + 1 == retr_idx,
        "RFC 3659 §5.4 violated: expected EPSV/PASV < REST immediately before RETR, got: {cmds:?}"
    );

    // 4. CRLF injection rejection (server must NEVER see `DELE`)
    let evil_url = Url::parse(&format!(
        "ftp://{ord_addr}/my%20folder/file%0D%0ADELE%20victim.txt"
    ))
    .expect("evil url");
    let crlf_err = probe_ftp_with_options(&evil_url, FtpMode::Passive, None, &ord_opts, &cancel)
        .await
        .expect_err("CRLF injection must be rejected");
    assert!(matches!(crlf_err, CoreError::Ftp(_)));
    assert!(!ord_state.dele_seen.load(Ordering::Relaxed));

    // 5. Cancellation during stalled FTP I/O returns Cancelled promptly and resets active_connections to 0
    let (stall_addr, _, _st_stop) = start_mock_ftps_server(
        MockFtpTlsKind::Plain,
        None,
        size,
        seed,
        expected_path,
        Some(16 * 1024),
    )
    .await;
    let stall_url = Url::parse(&format!(
        "ftp://{stall_addr}/my%20folder/hello%20world.bin"
    ))
    .expect("stall url");
    let stall_file_path = tmp.path().join("stalled.bin");
    let stall_file = Arc::new(
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&stall_file_path)
            .expect("open"),
    );
    let stall_telem = Arc::new(ActiveTelemetry::new(
        Uuid::now_v7(),
        Some(size),
        0,
        DownloadState::Downloading,
    ));
    let stall_cancel = CancellationToken::new();
    let cancel_trigger = stall_cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(180)).await;
        cancel_trigger.cancel();
    });

    let started_at = Instant::now();
    let stall_res = download_ftp_with_options(
        &stall_url,
        FtpMode::Passive,
        0,
        None,
        stall_file,
        &unlimited,
        &stall_telem,
        &stall_cancel,
        &FtpOptions {
            io_timeout: Duration::from_secs(15),
            ..Default::default()
        },
        None,
    )
    .await;
    assert!(matches!(stall_res, Err(CoreError::Cancelled)));
    assert!(
        started_at.elapsed() < Duration::from_secs(3),
        "cancellation took too long: {:?}",
        started_at.elapsed()
    );
    assert_eq!(
        stall_telem.active_connections.load(Ordering::Relaxed),
        0,
        "active_connections must reset to 0 on early cancellation"
    );

    // 6. Unsupported HTTP proxy for FTP must fail explicitly (NEVER silently bypass!)
    let bad_proxy_opts = FtpOptions {
        proxy: Some(ProxyConfig {
            kind: ProxyKind::Http,
            host: "127.0.0.1".to_string(),
            port: 8888,
            username: None,
            password: None,
            no_proxy: Vec::new(),
            fallback_proxies: Vec::new(),
            fallback_to_direct: false,
        }),
        ..Default::default()
    };
    let proxy_err = probe_ftp_with_options(&ord_url, FtpMode::Passive, None, &bad_proxy_opts, &cancel)
        .await
        .expect_err("HTTP proxy on FTP must fail explicitly, never silently bypass");
    assert!(matches!(proxy_err, CoreError::Proxy(_)));
}

// ============================================================================
// 6. Proxies: Real SOCKS4, Real HTTPS (TLS) Proxy, and Windows Multi-Scheme
//    (`http=...;https=...` + `<local>`) Routing
// ============================================================================

async fn start_mock_socks4_proxy() -> (SocketAddr, Arc<Mutex<Vec<String>>>, oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind socks4");
    let addr = listener.local_addr().expect("addr");
    let seen_users = Arc::new(Mutex::new(Vec::new()));
    let (tx, mut rx) = oneshot::channel();
    let users_clone = seen_users.clone();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                res = listener.accept() => {
                    let Ok((mut client, _)) = res else { break; };
                    let users = users_clone.clone();
                    tokio::spawn(async move {
                        let mut hdr = [0u8; 8];
                        if client.read_exact(&mut hdr).await.is_err() {
                            return;
                        }
                        if hdr[0] != 0x04 || hdr[1] != 0x01 {
                            let _ = client.write_all(&[0x00, 0x5B, 0, 0, 0, 0, 0, 0]).await;
                            return;
                        }
                        let port = u16::from_be_bytes([hdr[2], hdr[3]]);
                        let ip = Ipv4Addr::new(hdr[4], hdr[5], hdr[6], hdr[7]);
                        let mut userid = Vec::new();
                        loop {
                            let mut b = [0u8; 1];
                            if client.read_exact(&mut b).await.is_err() {
                                return;
                            }
                            if b[0] == 0 {
                                break;
                            }
                            userid.push(b[0]);
                        }
                        users
                            .lock()
                            .expect("lock")
                            .push(String::from_utf8_lossy(&userid).into_owned());

                        let Ok(mut upstream) = TcpStream::connect((ip, port)).await else {
                            let _ = client.write_all(&[0x00, 0x5B, 0, 0, 0, 0, 0, 0]).await;
                            return;
                        };
                        if client.write_all(&[0x00, 0x5A, 0, 0, 0, 0, 0, 0]).await.is_err() {
                            return;
                        }
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                    });
                }
            }
        }
    });

    (addr, seen_users, tx)
}

async fn start_mock_https_proxy(
    tls_cfg: Arc<rustls::ServerConfig>,
) -> (SocketAddr, Arc<AtomicUsize>, oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind https proxy");
    let addr = listener.local_addr().expect("addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let (tx, mut rx) = oneshot::channel();
    let acceptor = TlsAcceptor::from(tls_cfg);
    let hits_clone = hits.clone();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                res = listener.accept() => {
                    let Ok((tcp, _)) = res else { break; };
                    let acc = acceptor.clone();
                    let hits = hits_clone.clone();
                    tokio::spawn(async move {
                        let Ok(tls) = acc.accept(tcp).await else { return };
                        let mut reader = BufReader::new(tls);
                        let mut req_line = String::new();
                        if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let mut parts = req_line.trim_end_matches(['\r', '\n']).split_whitespace();
                        let Some(method) = parts.next() else { return };
                        let Some(target) = parts.next() else { return };

                        let mut headers = Vec::new();
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                                break;
                            }
                            let t = line.trim_end_matches(['\r', '\n']);
                            if !t.to_ascii_lowercase().starts_with("proxy-") {
                                headers.push(t.to_string());
                            }
                        }

                        hits.fetch_add(1, Ordering::Relaxed);
                        if method.eq_ignore_ascii_case("CONNECT") {
                            let Ok(mut upstream) = TcpStream::connect(target).await else { return };
                            if reader
                                .get_mut()
                                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                                .await
                                .is_err()
                            {
                                return;
                            }
                            let mut inner = reader.into_inner();
                            let _ = tokio::io::copy_bidirectional(&mut inner, &mut upstream).await;
                        } else if let Ok(url) = Url::parse(target) {
                            let host = url.host_str().unwrap_or("127.0.0.1");
                            let port = url.port_or_known_default().unwrap_or(80);
                            let Ok(mut upstream) = TcpStream::connect((host, port)).await else { return };
                            let mut fwd = format!("{method} {} HTTP/1.1\r\nConnection: close\r\n", url.path());
                            for h in headers {
                                if !h.to_ascii_lowercase().starts_with("connection:") {
                                    fwd.push_str(&h);
                                    fwd.push_str("\r\n");
                                }
                            }
                            fwd.push_str("\r\n");
                            if upstream.write_all(fwd.as_bytes()).await.is_err() {
                                return;
                            }
                            let mut inner = reader.into_inner();
                            let _ = tokio::io::copy(&mut upstream, &mut inner).await;
                            let _ = inner.shutdown().await;
                        }
                    });
                }
            }
        }
    });

    (addr, hits, tx)
}

async fn start_simple_http_connect_proxy() -> (SocketAddr, Arc<AtomicUsize>, oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
    let addr = listener.local_addr().expect("addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let (tx, mut rx) = oneshot::channel();
    let hits_clone = hits.clone();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                res = listener.accept() => {
                    let Ok((stream, _)) = res else { break; };
                    let hits = hits_clone.clone();
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        let mut req_line = String::new();
                        if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let mut parts = req_line.trim_end_matches(['\r', '\n']).split_whitespace();
                        let Some(method) = parts.next() else { return };
                        let Some(target) = parts.next() else { return };
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                                break;
                            }
                        }
                        hits.fetch_add(1, Ordering::Relaxed);
                        if method.eq_ignore_ascii_case("CONNECT") {
                            if let Ok(mut upstream) = TcpStream::connect(target).await {
                                let _ = w.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await;
                                let mut client = reader.into_inner().reunite(w).expect("reunite");
                                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                            }
                        } else if let Ok(url) = Url::parse(target) {
                            let host = url.host_str().unwrap_or("127.0.0.1");
                            let port = url.port_or_known_default().unwrap_or(80);
                            if let Ok(mut upstream) = TcpStream::connect((host, port)).await {
                                let fwd = format!(
                                    "{method} {} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n",
                                    url.path()
                                );
                                let _ = upstream.write_all(fwd.as_bytes()).await;
                                let _ = tokio::io::copy(&mut upstream, &mut w).await;
                            }
                        }
                    });
                }
            }
        }
    });

    (addr, hits, tx)
}

#[tokio::test]
async fn proxies_socks4_https_and_windows_multi_scheme_routing() {
    let origin = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let engine = make_engine(&tmp);

    let size: u64 = 128 * 1024;
    let expected_hash = expected_sha256(0xDEAD_BEEF_1337_C0DE, size);

    // 1. Real SOCKS4 proxy with special-char userinfo (`alice@corp:1` percent-encoded safely!)
    let (socks4_addr, socks4_users, _s4_stop) = start_mock_socks4_proxy().await;
    let mut p_s4 = AddDownloadParams::new(origin.url(&format!("/range/{size}")));
    p_s4.filename_override = Some("via_socks4.bin".to_string());
    p_s4.max_connections = Some(2);
    p_s4.proxy = Some(ProxyConfig {
        kind: ProxyKind::Socks4,
        host: socks4_addr.ip().to_string(),
        port: socks4_addr.port(),
        username: Some("alice@corp:1".to_string()),
        password: None,
        no_proxy: Vec::new(),
        fallback_proxies: Vec::new(),
        fallback_to_direct: false,
    });
    let d_s4 = engine.add_download(p_s4).expect("add socks4");
    let done_s4 = engine
        .wait_for_terminal(d_s4.id, Duration::from_secs(15))
        .await
        .expect("wait socks4");
    assert_eq!(done_s4.state, DownloadState::Completed, "{:?}", done_s4.error);
    assert!(!socks4_users.lock().expect("lock").is_empty());
    assert_eq!(
        compute_sha256_file(&Path::new(&done_s4.save_dir).join(&done_s4.filename)).expect("sha"),
        expected_hash
    );

    // 2. Real HTTPS (TLS) proxy with verified self-signed CA cert
    let (tls_cfg, ca_der) = test_tls_server_config_and_ca_der();
    let (https_proxy_addr, https_proxy_hits, _hp_stop) =
        start_mock_https_proxy(tls_cfg.clone()).await;
    let https_proxy_cfg = ProxyConfig {
        kind: ProxyKind::Https,
        host: https_proxy_addr.ip().to_string(),
        port: https_proxy_addr.port(),
        username: None,
        password: None,
        no_proxy: Vec::new(),
        fallback_proxies: Vec::new(),
        fallback_to_direct: false,
    };
    let tls_client = build_http_client_with_proxy_and_roots(Some(&https_proxy_cfg), &[&ca_der])
        .expect("build https proxy client");
    let resp = tls_client
        .get(origin.url("/range/4096"))
        .send()
        .await
        .expect("GET over HTTPS proxy");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body = resp.bytes().await.expect("body");
    assert_eq!(body.len(), 4096);
    assert!(https_proxy_hits.load(Ordering::Relaxed) >= 1);

    // 3. Windows multi-scheme proxy parsing (`http=...;https=...` + `<local>` bypass)
    //    and live distinct `Proxy::http` vs `Proxy::https` routing!
    let (p_http_addr, p_http_hits, _ph_stop) = start_simple_http_connect_proxy().await;
    let (p_https_addr, p_https_hits, _phs_stop) = start_simple_http_connect_proxy().await;

    // Spin up a tiny local HTTPS origin server so the `https=` proxy can CONNECT to it.
    let https_origin_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind https origin");
    let https_origin_addr = https_origin_listener.local_addr().expect("addr");
    let origin_acceptor = TlsAcceptor::from(tls_cfg);
    let (ho_stop_tx, mut ho_stop_rx) = oneshot::channel();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut ho_stop_rx => break,
                res = https_origin_listener.accept() => {
                    let Ok((tcp, _)) = res else { break; };
                    let acc = origin_acceptor.clone();
                    tokio::spawn(async move {
                        let Ok(mut tls) = acc.accept(tcp).await else { return };
                        let mut buf = [0u8; 1024];
                        let _ = tls.read(&mut buf).await;
                        let _ = tls
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nhttps-ok")
                            .await;
                        let _ = tls.shutdown().await;
                    });
                }
            }
        }
    });

    let proxy_str = format!("http={p_http_addr};https={p_https_addr}");
    // Verify `<local>` parsing & non-dotted host bypass semantics
    let rules_with_local =
        parse_windows_proxy_rules(&proxy_str, Some("*.corp.local;<local>")).expect("parse rules");
    assert!(rules_with_local.bypass_local);
    assert_eq!(
        rules_with_local.http_proxy.as_ref().expect("http").port,
        p_http_addr.port()
    );
    assert_eq!(
        rules_with_local.https_proxy.as_ref().expect("https").port,
        p_https_addr.port()
    );
    assert!(should_bypass_proxy_host(
        Some("intranet"),
        rules_with_local.bypass_local,
        &rules_with_local.no_proxy
    ));
    assert!(!should_bypass_proxy_host(
        Some("downloads.example.org"),
        rules_with_local.bypass_local,
        &rules_with_local.no_proxy
    ));

    // Verify live distinct Proxy::http -> p_http_addr and Proxy::https -> p_https_addr routing!
    let live_rules = parse_windows_proxy_rules(&proxy_str, None).expect("parse live rules");
    let multi_client =
        build_http_client_with_windows_proxy_rules(&live_rules, &[&ca_der]).expect("multi client");

    let r_http = multi_client
        .get(origin.url("/range/1024"))
        .send()
        .await
        .expect("http via http proxy");
    assert_eq!(r_http.status(), reqwest::StatusCode::OK);
    assert_eq!(p_http_hits.load(Ordering::Relaxed), 1);
    assert_eq!(p_https_hits.load(Ordering::Relaxed), 0);

    let r_https = multi_client
        .get(format!("https://{https_origin_addr}/ping"))
        .send()
        .await
        .expect("https via https proxy");
    assert_eq!(r_https.status(), reqwest::StatusCode::OK);
    assert_eq!(r_https.text().await.expect("text"), "https-ok");
    assert_eq!(p_http_hits.load(Ordering::Relaxed), 1);
    assert_eq!(p_https_hits.load(Ordering::Relaxed), 1);

    let _ = ho_stop_tx.send(());
    engine.shutdown_graceful().await;
}

// ============================================================================
// 7. Filenames: `"CON .txt"`, >255-char Basename Truncation, and Quoted
//    Semicolons in `Content-Disposition` (`filename="part1;part2.zip"`)
// ============================================================================

#[tokio::test]
async fn filenames_reserved_spaces_overlong_and_quoted_semicolons() {
    // Unit-level invariants
    assert_eq!(sanitize_windows_filename("CON .txt"), "_CON .txt");
    assert_eq!(sanitize_windows_filename("AUX   .bin"), "_AUX   .bin");

    let overlong = format!("{}.tar.gz", "a".repeat(280));
    let truncated = sanitize_windows_filename(&overlong);
    assert!(truncated.chars().count() <= 200);
    assert!(truncated.ends_with(".gz"));

    let u = Url::parse("https://example.com/fallback.bin").expect("url");
    assert_eq!(
        resolve_filename(
            Some(r#"attachment; filename="part1;part2.zip"; creation-date="Wed, 21 Oct 2025""#),
            &u
        ),
        "part1;part2.zip"
    );

    // Live mock HTTP server returning `Content-Disposition` with:
    //  a) quoted semicolon: `filename="part1;part2.zip"`
    //  b) >255-char filename (280 chars)
    //  c) `"CON .txt"`
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (stop_tx, mut stop_rx) = oneshot::channel();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                res = listener.accept() => {
                    let Ok((stream, _)) = res else { break; };
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        let mut req_line = String::new();
                        if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let mut parts = req_line.split_whitespace();
                        let Some(method) = parts.next() else { return };
                        let Some(path) = parts.next() else { return };
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                                break;
                            }
                        }
                        let cd = match path {
                            "/semicolon" => {
                                r#"attachment; filename="part1;part2.zip"; size=16"#.to_string()
                            }
                            "/overlong" => {
                                format!("attachment; filename=\"{}.zip\"", "q".repeat(275))
                            }
                            "/reserved" => r#"attachment; filename="CON .txt""#.to_string(),
                            _ => r#"attachment; filename="other.bin""#.to_string(),
                        };
                        let body = b"filename-test-ok";
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Disposition: {cd}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = w.write_all(hdr.as_bytes()).await;
                        if method != "HEAD" {
                            let _ = w.write_all(body).await;
                        }
                    });
                }
            }
        }
    });

    let tmp = TempDir::new().expect("tmp");
    let engine = make_engine(&tmp);
    let save_dir = tmp.path().join("downloads");

    for (route, check) in [
        ("/semicolon", "semicolon"),
        ("/overlong", "overlong"),
        ("/reserved", "reserved"),
    ] {
        let mut p = AddDownloadParams::new(format!("http://{addr}{route}"));
        p.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
        let d = engine.add_download(p).expect("add");
        let done = engine
            .wait_for_terminal(d.id, Duration::from_secs(10))
            .await
            .expect("wait");
        assert_eq!(done.state, DownloadState::Completed, "failed for {route}: {:?}", done.error);
        match check {
            "semicolon" => assert_eq!(done.filename, "part1;part2.zip"),
            "overlong" => {
                assert!(done.filename.chars().count() <= 200);
                assert!(done.filename.ends_with(".zip"));
            }
            "reserved" => assert_eq!(done.filename, "_CON .txt"),
            _ => unreachable!(),
        }
        let disk_path = Path::new(&done.save_dir).join(&done.filename);
        assert_eq!(std::fs::read(&disk_path).expect("read"), b"filename-test-ok");
    }

    let _ = stop_tx.send(());
    engine.shutdown_graceful().await;
}

// ============================================================================
// 8. P0.1: Ephemeral / Incognito Zero Leaks Across HTTP, HLS, Magnet/Torrent,
//    Media Probe Cache, Scheduled Downloads, Disk Artifacts, and EventBus
// ============================================================================

#[tokio::test]
async fn p0_1_incognito_ephemeral_zero_leaks_across_http_hls_torrent_schedule_and_restart() {
    use librqbit::spawn_utils::BlockingSpawner;
    use librqbit::{CreateTorrentOptions, create_torrent};
    use rusqlite::OptionalExtension;
    use serde_json::json;
    use std::sync::atomic::AtomicU16;
    use zing_core::ipc_server::dispatch_rpc;
    use zing_ipc::{
        CreateScheduledDownloadParams, MediaSelection, MediaStreamKind, SeedingMode, SeedingPolicy,
        TorrentSelection,
    };

    let tmp = TempDir::new().expect("tmp");
    let db_path = tmp.path().join("state.db");
    let save_dir = tmp.path().join("downloads");
    let seeder_root = tmp.path().join("seeder");
    std::fs::create_dir_all(&save_dir).expect("mkdir");
    std::fs::create_dir_all(&seeder_root).expect("mkdir seeder");

    // 1. Local HTTP + HLS server
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind http");
    let http_addr = listener.local_addr().expect("addr");
    let http_body = vec![0x42u8; 32 * 1024];
    let http_body_srv = http_body.clone();
    let (http_stop_tx, mut http_stop_rx) = oneshot::channel();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut http_stop_rx => break,
                res = listener.accept() => {
                    let Ok((stream, _)) = res else { break; };
                    let body_clone = http_body_srv.clone();
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        let mut req_line = String::new();
                        if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let mut parts = req_line.split_whitespace();
                        let method = parts.next().unwrap_or("");
                        let path = parts.next().unwrap_or("/");
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                                break;
                            }
                        }
                        let (ct, payload): (&str, Vec<u8>) = if path == "/secret_hls/master.m3u8" {
                            (
                                "application/vnd.apple.mpegurl",
                                b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=500000\n/secret_hls/media.m3u8\n".to_vec(),
                            )
                        } else if path == "/secret_hls/media.m3u8" {
                            (
                                "application/vnd.apple.mpegurl",
                                b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\n/secret_hls/seg.ts\n#EXT-X-ENDLIST\n".to_vec(),
                            )
                        } else if path == "/secret_hls/seg.ts" {
                            ("video/mp2t", vec![0x47u8; 188 * 4])
                        } else {
                            ("application/octet-stream", body_clone)
                        };
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = w.write_all(hdr.as_bytes()).await;
                        if method != "HEAD" {
                            let _ = w.write_all(&payload).await;
                        }
                    });
                }
            }
        }
    });

    // 2. Local BitTorrent tracker + seeder engine for multi-file torrent & magnet preview
    let tracker_stop = Arc::new(AtomicBool::new(false));
    let tracker_port_ref = Arc::new(AtomicU16::new(0));
    let tracker_stop_srv = Arc::clone(&tracker_stop);
    let tracker_port_srv = Arc::clone(&tracker_port_ref);
    let tracker_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind tracker");
    let tracker_addr = tracker_listener.local_addr().expect("tracker addr");
    let tracker_handle = tokio::spawn(async move {
        while !tracker_stop_srv.load(Ordering::Acquire) {
            let Ok(Ok((mut stream, _))) =
                tokio::time::timeout(Duration::from_millis(100), tracker_listener.accept()).await
            else {
                continue;
            };
            let peer_port_ref = Arc::clone(&tracker_port_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let mut filled = 0;
                while filled < buf.len() {
                    let Ok(n) = stream.read(&mut buf[filled..]).await else {
                        return;
                    };
                    if n == 0 || buf[..filled + n].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                    filled += n;
                }
                let port = peer_port_ref.load(Ordering::Acquire);
                let mut body = Vec::new();
                if port > 0 {
                    body.extend_from_slice(b"d8:intervali2e5:peers6:");
                    body.extend_from_slice(&[127, 0, 0, 1, (port >> 8) as u8, (port & 0xff) as u8]);
                    body.push(b'e');
                } else {
                    body.extend_from_slice(b"d8:intervali1e5:peers0:e");
                }
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            });
        }
    });
    let tracker_url = format!("http://{tracker_addr}/announce");

    let torrent_files_dir = seeder_root.join("src_bundle");
    std::fs::create_dir_all(torrent_files_dir.join("sub")).unwrap();
    std::fs::write(torrent_files_dir.join("eph_torrent_f1.bin"), vec![0xAAu8; 64 * 1024]).unwrap();
    std::fs::write(
        torrent_files_dir.join("sub/eph_torrent_f2.bin"),
        vec![0xBBu8; 32 * 1024],
    )
    .unwrap();
    let spawner = BlockingSpawner::new(1);
    let created = create_torrent(
        &torrent_files_dir,
        CreateTorrentOptions {
            name: Some("ephemeral_secret_bundle"),
            trackers: vec![tracker_url.clone()],
            piece_length: Some(16 * 1024),
        },
        &spawner,
    )
    .await
    .expect("create multi-file torrent");
    let info_hash = created.info_hash().as_string();
    let torrent_bytes = created.as_bytes().expect("torrent bytes");
    let torrent_file_on_srv = seeder_root.join("seed.torrent");
    std::fs::write(&torrent_file_on_srv, &torrent_bytes).unwrap();

    let seeder_save = seeder_root.join("downloads");
    let seeder_bundle_dir = seeder_save.join("ephemeral_secret_bundle");
    std::fs::create_dir_all(seeder_bundle_dir.join("sub")).unwrap();
    std::fs::write(seeder_bundle_dir.join("eph_torrent_f1.bin"), vec![0xAAu8; 64 * 1024]).unwrap();
    std::fs::write(
        seeder_bundle_dir.join("sub/eph_torrent_f2.bin"),
        vec![0xBBu8; 32 * 1024],
    )
    .unwrap();

    let seeder =
        DownloadEngine::new(EngineConfig::new(seeder_root.join("seed.db"), seeder_save.clone()))
            .expect("seeder");
    seeder
        .update_settings_async(json!({
            "auto_route_categories": false,
            "torrent": {
                "default_seeding_policy": SeedingPolicy { mode: SeedingMode::Unlimited, ratio_limit_percent: 100, time_limit_secs: 600 },
                "enable_dht": false,
                "enable_pex": false,
                "enable_upnp": false,
                "max_peers_per_torrent": 20,
                "sequential_default": false
            }
        }))
        .await
        .expect("seeder settings");
    let seed_b64 = B64.encode(&torrent_bytes);
    let mut seed_p = AddDownloadParams::new(format!("magnet:?xt=urn:btih:{info_hash}"));
    seed_p.save_dir_override = Some(seeder_save.to_string_lossy().into_owned());
    seed_p.conflict_policy = zing_ipc::ConflictPolicy::Overwrite;
    seed_p.start_mode = StartMode::Now;
    seed_p.torrent_selection = Some(TorrentSelection {
        info_hash: Some(info_hash.clone()),
        torrent_base64: Some(seed_b64.clone()),
        selected_file_indices: None,
        sequential: false,
        seeding_policy: Some(SeedingPolicy {
            mode: SeedingMode::Unlimited,
            ratio_limit_percent: 100,
            time_limit_secs: 600,
        }),
        preview_token: None,
    });
    let seed_added = seeder.add_download_async(seed_p).await.expect("add seeder");
    // Wait until seeder is seeding and publish its listen port to tracker.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(det) = seeder.inspect_download_async(seed_added.id).await
            && det.item.state == DownloadState::Completed
            && det.item.torrent.as_ref().is_some_and(|t| t.seeding)
            && let Some(listen_port) = seeder.torrent_listen_port_async().await
            && listen_port > 0
        {
            tracker_port_ref.store(listen_port, Ordering::Release);
            break;
        }
        assert!(Instant::now() < deadline, "seeder failed to bind/seed");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 3. Target engine under test
    let engine =
        DownloadEngine::new(EngineConfig::new(db_path.clone(), save_dir.clone())).expect("engine");
    engine
        .update_settings_async(json!({
            "auto_route_categories": false,
            "torrent": {
                "default_seeding_policy": SeedingPolicy { mode: SeedingMode::StopAt100, ratio_limit_percent: 0, time_limit_secs: 0 },
                "enable_dht": false,
                "enable_pex": false,
                "enable_upnp": false,
                "max_peers_per_torrent": 20,
                "sequential_default": false
            }
        }))
        .await
        .expect("target settings");

    let mut events_rx = engine.subscribe_events();
    let collected_events = Arc::new(Mutex::new(Vec::<String>::new()));
    let collected_ref = Arc::clone(&collected_events);
    let evt_task = tokio::spawn(async move {
        while let Ok(ev) = events_rx.recv().await {
            if let Ok(js) = serde_json::to_string(&ev) {
                collected_ref.lock().unwrap().push(js);
            }
        }
    });

    // A) Ephemeral HTTP transfer
    let mut http_p = AddDownloadParams::new(format!("http://{http_addr}/secret_token_url.bin"));
    http_p.filename_override = Some("ephemeral_secret_http.bin".to_string());
    http_p.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    http_p.source_page_url = Some("https://private.example.invalid/secret-page".to_string());
    http_p.ephemeral_session = true;
    let http_added = engine.add_download_async(http_p).await.expect("add eph http");
    assert_eq!(http_added.url, "ephemeral://redacted");
    assert!(http_added.source_page_url.is_none());
    let http_done = engine
        .wait_for_terminal(http_added.id, Duration::from_secs(10))
        .await
        .expect("wait eph http");
    assert_eq!(http_done.state, DownloadState::Completed);

    // B) Ephemeral HLS probe & transfer
    let hls_url = format!("http://{http_addr}/secret_hls/master.m3u8");
    let _hls_probe = engine
        .probe_media_manifest_with_privacy_async(
            &hls_url,
            Some(MediaStreamKind::Hls),
            Some("ephemeral_hls_title"),
            &HashMap::new(),
            &[],
            None,
            true,
        )
        .await
        .expect("probe eph hls");
    let mut hls_p = AddDownloadParams::new(&hls_url);
    hls_p.filename_override = Some("ephemeral_hls_title.mp4".to_string());
    hls_p.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    hls_p.ephemeral_session = true;
    hls_p.media_selection = Some(MediaSelection {
        stream_key: "hls_eph".to_string(),
        video_variant_id: None,
        audio_track_id: None,
        subtitle_track_ids: vec![],
        container: "mp4".to_string(),
        ..Default::default()
    });
    let hls_added = engine.add_download_async(hls_p).await.expect("add eph hls");
    let _hls_done = engine
        .wait_for_terminal(hls_added.id, Duration::from_secs(10))
        .await
        .expect("wait eph hls");

    // Verify media.probe_playlist RPC with ephemeral_session: true does not crash or poison cache.
    let eph_playlist_url = "https://private.example.invalid/ephemeral_playlist?list=PLsecret";
    let shutdown_tok = CancellationToken::new();
    let _ = dispatch_rpc(
        &engine,
        "media.probe_playlist",
        json!({
            "url": eph_playlist_url,
            "ephemeral_session": true
        }),
        Instant::now(),
        &shutdown_tok,
    )
    .await;
    assert!(
        !zing_core::media::ytdlp::ytdlp_info_cache_contains_url_for_test(eph_playlist_url),
        "ephemeral media.probe_playlist must never populate YTDLP_INFO_CACHE"
    );

    // C) Ephemeral magnet preview + multi-file torrent transfer
    let magnet_uri = format!(
        "magnet:?xt=urn:btih:{info_hash}&dn=ephemeral_secret_bundle&tr={}",
        urlencoding_pct(&tracker_url)
    );
    let preview = engine
        .preview_torrent_async(
            Some(magnet_uri.clone()),
            None,
            HashMap::new(),
            Vec::new(),
            None,
        )
        .await
        .expect("magnet preview");
    assert_eq!(preview.info_hash, info_hash);
    assert_eq!(preview.files.len(), 2);

    let mut tor_p = AddDownloadParams::new(magnet_uri);
    tor_p.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    tor_p.ephemeral_session = true;
    tor_p.torrent_selection = Some(TorrentSelection {
        info_hash: Some(info_hash.clone()),
        torrent_base64: Some(seed_b64),
        selected_file_indices: Some(vec![0, 1]),
        sequential: false,
        seeding_policy: None,
        preview_token: None,
    });
    let tor_added = engine.add_download_async(tor_p).await.expect("add eph torrent");
    assert_eq!(tor_added.url, "ephemeral://redacted");
    let tor_done = engine
        .wait_for_terminal(tor_added.id, Duration::from_secs(20))
        .await
        .expect("wait eph torrent");
    assert_eq!(tor_done.state, DownloadState::Completed, "err={:?}", tor_done.error);

    // D) Schedule download userinfo scrubbing
    let scheduled = engine
        .schedule_download_async(CreateScheduledDownloadParams {
            queue_id: "main".to_string(),
            url: format!("http://sched_user:sched_super_secret@{http_addr}/scheduled.bin"),
            scheduled_at_ms: 9_999_999_999_999,
            speed_limit_bps: None,
        })
        .await
        .expect("schedule download");
    assert!(!scheduled.url.contains("sched_user"));
    assert!(!scheduled.url.contains("sched_super_secret"));

    tokio::time::sleep(Duration::from_millis(50)).await;
    engine.shutdown_graceful().await;
    evt_task.abort();

    // Simulate an interrupted ephemeral row left behind on crash and restart engine to verify purge.
    {
        let raw_conn = rusqlite::Connection::open(&db_path).expect("open raw sqlite");
        let crash_id = Uuid::now_v7().to_string();
        raw_conn
            .execute(
                "INSERT INTO downloads (id, url, source_page_url, filename, save_dir, part_path, category, queue_id, state, total_bytes, downloaded_bytes, resumable, max_connections, speed_limit_bps, source_kind, etag, last_modified, expected_checksum_json, error_json, headers_json, cookies_json, link_refresh_armed, created_at_ms, completed_at_ms, proxy_blob, ftp_mode, conflict_policy, explicit_save_dir, headers_blob, cookies_blob, ephemeral_session, explicit_category, media_selection_json) \
                 VALUES (?1, 'ephemeral://redacted', NULL, 'crashed_ephemeral.bin', ?2, '', 'other', 'main', 'downloading', 100, 10, 1, 4, NULL, 'http', NULL, NULL, NULL, NULL, '{}', '[]', 0, 1, NULL, NULL, 'passive', 'rename', 0, NULL, NULL, 1, 0, NULL)",
                rusqlite::params![crash_id, save_dir.to_string_lossy().into_owned()],
            )
            .expect("insert crashed ephemeral row");
    }
    let restarted = DownloadEngine::new(EngineConfig::new(db_path.clone(), save_dir.clone()))
        .expect("restart engine");
    restarted.shutdown_graceful().await;

    // Verify SQLite has ZERO ephemeral rows, URLs, filenames, infohashes, torrent_files, or userinfo.
    let raw_conn = rusqlite::Connection::open(&db_path).expect("open sqlite verify");
    let dl_count: i64 = raw_conn
        .query_row("SELECT COUNT(*) FROM downloads", [], |r| r.get(0))
        .unwrap();
    assert_eq!(dl_count, 0, "no ephemeral or crashed rows may survive in downloads");
    let tor_count: i64 = raw_conn
        .query_row("SELECT COUNT(*) FROM torrents", [], |r| r.get(0))
        .unwrap();
    assert_eq!(tor_count, 0, "no rows may exist in torrents");
    let tf_count: i64 = raw_conn
        .query_row("SELECT COUNT(*) FROM torrent_files", [], |r| r.get(0))
        .unwrap();
    assert_eq!(tf_count, 0, "no rows may exist in torrent_files");

    let sched_url: Option<String> = raw_conn
        .query_row("SELECT url FROM scheduled_downloads LIMIT 1", [], |r| r.get(0))
        .optional()
        .unwrap();
    let sched_url = sched_url.expect("scheduled row exists");
    assert!(!sched_url.contains("sched_user") && !sched_url.contains("sched_super_secret"));

    // Verify <data_dir>/torrent/ contains ZERO session.json, .bitv, .torrent, or infohash artifacts.
    let torrent_data_dir = tmp.path().join("torrent");
    if torrent_data_dir.exists() {
        let mut stack = vec![torrent_data_dir];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let p = entry.path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    let s = p.to_string_lossy().to_ascii_lowercase();
                    assert!(
                        !s.ends_with(".bitv")
                            && !s.ends_with(".torrent")
                            && !s.ends_with("session.json")
                            && !s.contains(&info_hash.to_ascii_lowercase()),
                        "forbidden ephemeral torrent artifact found on disk: {}",
                        p.display()
                    );
                }
            }
        }
    }

    // Verify global EventBus logs leaked zero ephemeral filenames, secret URLs, or infohashes.
    let all_events = collected_events.lock().unwrap().join("\n");
    for secret in [
        "ephemeral_secret_http.bin",
        "secret_token_url",
        "secret_hls",
        "ephemeral_hls_title",
        "eph_torrent_f1.bin",
        "eph_torrent_f2.bin",
        "ephemeral_secret_bundle",
        &info_hash,
    ] {
        assert!(
            !all_events.contains(secret),
            "EventBus leaked secret '{secret}' in logs: {all_events}"
        );
    }

    tracker_stop.store(true, Ordering::Release);
    tracker_handle.abort();
    let _ = http_stop_tx.send(());
    seeder.shutdown_graceful().await;
}

fn urlencoding_pct(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ============================================================================
// 9. P0.2: Named Pipe ClientKind Verification, Tightened NMH Validation, and
//    Zero-Byte Cross-Origin Refresh Guard
// ============================================================================

#[tokio::test]
async fn p0_2_named_pipe_client_verification_nmh_restrictions_and_zero_byte_refresh() {
    use serde_json::json;
    use zing_core::ipc_server::{dispatch_pipe_rpc, serve_named_pipe};
    use zing_ipc::{ClientKind, PipeClient};

    let tmp = TempDir::new().expect("tmp");
    let db_path = tmp.path().join("state.db");
    let save_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&save_dir).expect("mkdir");
    let engine = Arc::new(
        DownloadEngine::new(EngineConfig::new(db_path, save_dir.clone())).expect("engine"),
    );

    let pipe_name = format!(r"\\.\pipe\zing-p02-audit-{}", Uuid::now_v7());
    let shutdown = CancellationToken::new();
    let srv_pipe = pipe_name.clone();
    let srv_engine = Arc::clone(&engine);
    let srv_shutdown = shutdown.clone();
    let srv_handle = tokio::spawn(async move {
        let _ = serve_named_pipe(srv_pipe, srv_engine, srv_shutdown).await;
    });
    tokio::time::sleep(Duration::from_millis(40)).await;

    // 1. Over production `serve_named_pipe`, the Cargo test runner executable is NOT `zing.exe`,
    //    `zing-cli.exe`, `idmctl.exe`, or `zing-desktop.exe`, so claiming `Cli` or `UiMain` MUST
    //    be denied by OS `GetNamedPipeClientProcessId` image verification.
    let pipe_client = PipeClient::new_for_test(pipe_name);
    for (method, params) in [
        ("system.shutdown", json!({})),
        ("download.list", json!({})),
        (
            "download.remove",
            json!({ "id": Uuid::now_v7().to_string(), "delete_files": true }),
        ),
    ] {
        let err = pipe_client
            .call(ClientKind::Cli, method, params)
            .await
            .expect_err(&format!("spoofed Cli {method} must be rejected"));
        let err_s = err.to_string().to_ascii_lowercase();
        assert!(
            err_s.contains("permission") || err_s.contains("not permitted"),
            "unexpected error for spoofed Cli {method}: {err}"
        );
    }

    let ui_err = pipe_client
        .call(ClientKind::UiMain, "system.focus_ui", json!({}))
        .await
        .expect_err("spoofed UiMain over pipe must be rejected");
    let ui_err_s = ui_err.to_string().to_ascii_lowercase();
    assert!(
        ui_err_s.contains("permission") || ui_err_s.contains("not permitted"),
        "unexpected error for spoofed UiMain: {ui_err}"
    );

    for nmh_client in [ClientKind::NmhChrome, ClientKind::NmhFirefox] {
        let nmh_err = pipe_client
            .call(nmh_client, "system.ping", json!({}))
            .await
            .expect_err("spoofed NMH over pipe must be rejected");
        let nmh_err_s = nmh_err.to_string().to_ascii_lowercase();
        assert!(
            nmh_err_s.contains("permission") || nmh_err_s.contains("not permitted"),
            "unexpected error for spoofed {nmh_client:?}: {nmh_err}"
        );
    }

    // 2. Even authenticated `NmhChrome` must fail `InvalidParams` on tightened external rules.
    let proxy_val = json!({
        "kind": "http",
        "host": "127.0.0.1",
        "port": 8888
    });
    let invalid_nmh_calls = [
        (
            "download.add",
            json!({
                "url": "https://example.com/file.bin",
                "conflict_policy": "resume_existing"
            }),
        ),
        (
            "download.add",
            json!({
                "url": "https://example.com/file.bin",
                "proxy": proxy_val
            }),
        ),
        (
            "download.add",
            json!({
                "url": "https://example.com/file.bin",
                "torrent_selection": { "selected_file_indices": [0] }
            }),
        ),
        (
            "download.add",
            json!({ "url": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567" }),
        ),
        (
            "download.add",
            json!({ "url": "torrent://local/test.torrent" }),
        ),
        (
            "download.add",
            json!({ "url": "https://example.com/archive.torrent" }),
        ),
        (
            "download.refresh_address",
            json!({ "id": Uuid::now_v7().to_string() }),
        ),
        (
            "download.probe",
            json!({ "url": "https://example.com/file.bin", "proxy": proxy_val }),
        ),
        (
            "media.probe_manifest",
            json!({ "url": "https://example.com/master.m3u8", "proxy": proxy_val }),
        ),
        (
            "media.probe_playlist",
            json!({ "url": "https://example.com/playlist", "proxy": proxy_val }),
        ),
    ];
    for (method, params) in invalid_nmh_calls {
        let rpc_err = dispatch_pipe_rpc(
            &engine,
            ClientKind::NmhChrome,
            method,
            params,
            Instant::now(),
            &shutdown,
        )
        .await
        .expect_err(&format!("NmhChrome {method} must reject unsafe param"));
        assert_eq!(rpc_err.code, ErrorCode::InvalidParams, "for {method}");
    }

    // Batch > 200 items from NmhChrome must reject with InvalidParams.
    let oversized_items: Vec<_> = (0..201)
        .map(|i| json!({ "url": format!("https://example.com/f_{i}.bin") }))
        .collect();
    let batch_err = dispatch_pipe_rpc(
        &engine,
        ClientKind::NmhChrome,
        "download.add_batch",
        json!({ "items": oversized_items }),
        Instant::now(),
        &shutdown,
    )
    .await
    .expect_err("NmhChrome >200 batch items must reject");
    assert_eq!(batch_err.code, ErrorCode::InvalidParams);

    // Cli must also be blocked from supplying internal `session_token` over external pipe IPC.
    for (method, params) in [
        (
            "download.add",
            json!({
                "url": "https://example.com/file.bin",
                "session_token": "internal-tok"
            }),
        ),
        (
            "media.probe_manifest",
            json!({
                "url": "https://example.com/master.m3u8",
                "session_token": "internal-tok"
            }),
        ),
    ] {
        let cli_tok_err = dispatch_pipe_rpc(
            &engine,
            ClientKind::Cli,
            method,
            params,
            Instant::now(),
            &shutdown,
        )
        .await
        .expect_err(&format!("Cli {method} must reject session_token"));
        assert_eq!(cli_tok_err.code, ErrorCode::InvalidParams);
    }

    // 3. `download.refresh_address` from NMH must reject unarmed downloads, and once armed,
    //    a 0-byte download must still reject cross-origin URL swaps.
    let mut p0 = AddDownloadParams::new("http://127.0.0.1:41001/original.bin");
    p0.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    p0.start_mode = StartMode::Paused;
    let zero_added = engine.add_download_async(p0).await.expect("add 0-byte");
    let unarmed_err = dispatch_pipe_rpc(
        &engine,
        ClientKind::NmhChrome,
        "download.refresh_address",
        json!({
            "id": zero_added.id.to_string(),
            "new_url": "http://127.0.0.1:41002/swapped.bin",
            "headers": {},
            "cookies": []
        }),
        Instant::now(),
        &shutdown,
    )
    .await
    .expect_err("unarmed NMH refresh must fail");
    assert_eq!(unarmed_err.code, ErrorCode::InvalidStateTransition);

    engine
        .arm_link_refresh_async(zero_added.id)
        .await
        .expect("arm 0-byte");
    let refresh_err = dispatch_pipe_rpc(
        &engine,
        ClientKind::NmhChrome,
        "download.refresh_address",
        json!({
            "id": zero_added.id.to_string(),
            "new_url": "http://127.0.0.1:41002/swapped.bin",
            "headers": {},
            "cookies": []
        }),
        Instant::now(),
        &shutdown,
    )
    .await
    .expect_err("0-byte cross-origin refresh must fail");
    assert_eq!(refresh_err.code, ErrorCode::InvalidParams);

    // 4. `download.refresh_address` on a >0-byte HTTP download must reject cross-origin FTP swaps.
    let partial_part = save_dir.join("partial_http.bin.zingpart");
    std::fs::write(&partial_part, b"0123456789abcdef").expect("write partial");
    let mut p_part = AddDownloadParams::new("http://127.0.0.1:41001/partial_http.bin");
    p_part.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    p_part.filename_override = Some("partial_http.bin".to_string());
    p_part.start_mode = StartMode::Paused;
    let partial_id = engine.add_download_async(p_part).await.expect("add partial").id;
    let partial_db = StateDb::open(&tmp.path().join("state.db")).expect("open db");
    let mut rec_partial = partial_db
        .load_download_async(partial_id)
        .await
        .expect("load")
        .expect("exists");
    rec_partial.summary.state = DownloadState::Error;
    rec_partial.summary.downloaded_bytes = 16;
    rec_partial.summary.total_bytes = Some(1024);
    rec_partial.part_path = partial_part.to_string_lossy().into_owned();
    partial_db
        .upsert_download_async(rec_partial)
        .await
        .expect("update partial");
    engine
        .arm_link_refresh_async(partial_id)
        .await
        .expect("arm partial");
    let ftp_swap_err = dispatch_pipe_rpc(
        &engine,
        ClientKind::NmhChrome,
        "download.refresh_address",
        json!({
            "id": partial_id.to_string(),
            "new_url": "ftp://127.0.0.1:41002/evil.bin",
            "resume": false
        }),
        Instant::now(),
        &shutdown,
    )
    .await
    .expect_err("partial HTTP download must reject cross-origin FTP refresh");
    assert_eq!(ftp_swap_err.code, ErrorCode::InvalidParams);

    // 5. `download.refresh_address` with `ephemeral_session: true` targeting a persistent download must fail.
    let incog_refresh_err = dispatch_pipe_rpc(
        &engine,
        ClientKind::NmhChrome,
        "download.refresh_address",
        json!({
            "id": partial_id.to_string(),
            "new_url": "http://127.0.0.1:41001/partial_http.bin?sig=incog",
            "resume": true,
            "ephemeral_session": true
        }),
        Instant::now(),
        &shutdown,
    )
    .await
    .expect_err("incognito refresh targeting persistent download must be rejected");
    assert_eq!(incog_refresh_err.code, ErrorCode::InvalidParams);
    let unchanged = partial_db
        .load_download_async(partial_id)
        .await
        .expect("reload")
        .expect("exists");
    assert_eq!(unchanged.summary.url, "http://127.0.0.1:41001/partial_http.bin");

    shutdown.cancel();
    let _ = srv_handle.await;
    engine.shutdown_graceful().await;
}

// ============================================================================
// 10. P0.5: Cancellable AV Scanning & File Hashing, and Windows >260 Paths
// ============================================================================

#[tokio::test]
async fn p0_5_cancellable_av_hash_and_long_windows_paths() {
    use zing_core::antivirus::scan_file_cancellable;
    use zing_core::storage::file::compute_sha256_file_cancellable;

    let tmp = TempDir::new().expect("tmp");

    // 1. Slow AV binary compiled in TempDir (sleeps 10s) must cancel promptly on `cancel.cancel()`.
    let src = tmp.path().join("slow_av.rs");
    let exe = tmp.path().join(if cfg!(windows) {
        "slow_av.exe"
    } else {
        "slow_av"
    });
    std::fs::write(
        &src,
        r#"fn main() { std::thread::sleep(std::time::Duration::from_secs(10)); }"#,
    )
    .unwrap();
    let rustc_out = std::process::Command::new("rustc")
        .arg("-O")
        .arg(&src)
        .arg("-o")
        .arg(&exe)
        .output()
        .expect("compile mock slow av");
    assert!(
        rustc_out.status.success(),
        "rustc failed: {}",
        String::from_utf8_lossy(&rustc_out.stderr)
    );

    let scan_target = tmp.path().join("payload.bin");
    std::fs::write(&scan_target, b"clean-bytes").unwrap();
    let av_cfg = AntivirusConfig {
        enabled: true,
        executable_path: Some(exe.to_string_lossy().into_owned()),
        args_template: vec!["{file}".to_string()],
        quarantine_on_detect: false,
        timeout_secs: 30,
    };
    let cancel_av = CancellationToken::new();
    let cancel_av_trigger = cancel_av.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel_av_trigger.cancel();
    });
    let started = Instant::now();
    let av_res = scan_file_cancellable(&av_cfg, &scan_target, &cancel_av).await;
    let elapsed = started.elapsed();
    assert!(
        matches!(av_res, Err(CoreError::Cancelled)),
        "expected Cancelled, got {av_res:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "slow AV scan did not abort promptly on cancel ({elapsed:?})"
    );

    // 2. Cancellable SHA-256 hashing over a large file aborts immediately when cancelled.
    let big_file = tmp.path().join("big_zero.bin");
    {
        let f = std::fs::File::create(&big_file).unwrap();
        f.set_len(64 * 1024 * 1024).unwrap();
    }
    let pre_cancelled = CancellationToken::new();
    pre_cancelled.cancel();
    let hash_res = compute_sha256_file_cancellable(&big_file, &pre_cancelled);
    assert!(
        matches!(hash_res, Err(CoreError::Cancelled)),
        "expected Cancelled for cancelled SHA-256 task, got {hash_res:?}"
    );

    // 3. >260-char Windows extended path quarantine in `scan_file` and ZIP extraction in `extract_zip_entry_to_root`.
    let infected_src = tmp.path().join("infected_av.rs");
    let infected_exe = tmp.path().join(if cfg!(windows) {
        "infected_av.exe"
    } else {
        "infected_av"
    });
    std::fs::write(&infected_src, r#"fn main() { std::process::exit(2); }"#).unwrap();
    let rc2 = std::process::Command::new("rustc")
        .arg(&infected_src)
        .arg("-o")
        .arg(&infected_exe)
        .output()
        .unwrap();
    assert!(rc2.status.success());

    let deep_dir = tmp
        .path()
        .join("a".repeat(80))
        .join("b".repeat(80))
        .join("c".repeat(80))
        .join("deep_quarantine");
    assert!(
        deep_dir.to_string_lossy().len() > 260,
        "test long path must exceed 260 chars: {}",
        deep_dir.display()
    );
    std::fs::create_dir_all(zing_core::storage::file::to_windows_extended_path(&deep_dir)).unwrap();
    let infected_file = deep_dir.join("eicar_long_path.bin");
    std::fs::write(
        zing_core::storage::file::to_windows_extended_path(&infected_file),
        b"bad-bytes",
    )
    .unwrap();
    let q_cfg = AntivirusConfig {
        enabled: true,
        executable_path: Some(infected_exe.to_string_lossy().into_owned()),
        args_template: vec!["{file}".to_string()],
        quarantine_on_detect: true,
        timeout_secs: 15,
    };
    let outcome = scan_file(&q_cfg, &infected_file)
        .await
        .expect("scan_file under >260-char path");
    assert!(
        matches!(outcome, AntivirusScanOutcome::ThreatDetected { .. }),
        "expected ThreatDetected outcome, got {outcome:?}"
    );

    let zip_payload = b"hello-long-win-path";
    let long_zip = build_custom_zip(&RawZipSpec {
        name: "nested/long_entry.txt",
        method: 0,
        compressed: zip_payload,
        declared_uncomp: zip_payload.len() as u64,
        crc32: crc32fast::hash(zip_payload),
        use_zip64: false,
        omit_zip64_extra: false,
        comment: b"",
    });
    let (zip_url, _, _zip_srv) = start_static_zip_server(long_zip, false).await;
    let client = reqwest::Client::new();
    let preview = zip_preview(&client, &zip_url, &HashMap::new(), &[], None, None)
        .await
        .expect("zip preview");
    let extract_root = tmp
        .path()
        .join("x".repeat(80))
        .join("y".repeat(80))
        .join("z".repeat(80))
        .join("extract_root");
    assert!(extract_root.to_string_lossy().len() > 260);
    let extracted = extract_zip_entry_to_root(
        &client,
        &zip_url,
        &HashMap::new(),
        &[],
        None,
        None,
        &preview.entries[0],
        &extract_root,
    )
    .await
    .expect("extract zip entry under >260-char root");
    assert_eq!(
        std::fs::read(zing_core::storage::file::to_windows_extended_path(&extracted)).unwrap(),
        zip_payload
    );
}
