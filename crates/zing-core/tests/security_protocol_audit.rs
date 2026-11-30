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
        ..Default::default()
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
        ..Default::default()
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
        expires_at_ms: None,
    });
    eph.filename_override = Some("ephemeral.bin".to_string());
    let eph_added = engine.add_download(eph).expect("add ephemeral");
    let eph_done = engine
        .wait_for_terminal(eph_added.id, Duration::from_secs(10))
        .await
        .expect("wait ephemeral");
    assert_eq!(eph_done.state, DownloadState::Completed);

    let (eph_src, eph_hb, eph_cb): (Option<String>, Option<Vec<u8>>, Option<Vec<u8>>) = raw_conn
        .query_row(
            "SELECT source_page_url, headers_blob, cookies_blob FROM downloads WHERE id = ?1",
            rusqlite::params![eph_added.id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .expect("query ephemeral row");
    assert!(eph_src.is_none(), "ephemeral source_page_url must not be persisted");
    assert!(eph_hb.is_none(), "ephemeral headers_blob must be NULL in SQLite");
    assert!(eph_cb.is_none(), "ephemeral cookies_blob must be NULL in SQLite");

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
            ..Default::default()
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
        ..Default::default()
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
        ..Default::default()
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
