mod common;

use std::collections::HashMap;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use flate2::Compression;
use flate2::write::DeflateEncoder;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use zing_core::net::probe::parse_and_validate_url;
use zing_core::storage::file::compute_sha256_file;
use zing_core::{CredentialEntry, CredentialScope, DownloadEngine, EngineConfig};
use zing_ipc::{
    AddDownloadParams, AuthScheme, DownloadState, ErrorCode, FtpMode, ProxyConfig, ProxyKind,
};

use common::{MockHttpServer, expected_sha256, fill_deterministic};

fn make_engine(tmp: &TempDir) -> DownloadEngine {
    let db_path = tmp.path().join("state.db");
    let save_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&save_dir).expect("create save dir");
    DownloadEngine::new(EngineConfig::new(db_path, save_dir)).expect("create engine")
}

// ============================================================================
// 1. Local Mock HTTP Proxy (with Proxy-Authorization Basic verification)
// ============================================================================

struct MockHttpProxy {
    addr: SocketAddr,
    forwarded_reqs: Arc<AtomicUsize>,
    _shutdown: oneshot::Sender<()>,
}

impl MockHttpProxy {
    async fn start(expected_user: &'static str, expected_pass: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
        let addr = listener.local_addr().expect("addr");
        let forwarded_reqs = Arc::new(AtomicUsize::new(0));
        let (tx, mut rx) = oneshot::channel();
        let expected_auth = format!(
            "Basic {}",
            B64.encode(format!("{expected_user}:{expected_pass}"))
        );

        let counter = forwarded_reqs.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut rx => break,
                    res = listener.accept() => {
                        let Ok((stream, _)) = res else { break; };
                        let counter = counter.clone();
                        let auth = expected_auth.clone();
                        tokio::spawn(async move {
                            handle_http_proxy_conn(stream, counter, auth).await;
                        });
                    }
                }
            }
        });

        Self {
            addr,
            forwarded_reqs,
            _shutdown: tx,
        }
    }
}

async fn handle_http_proxy_conn(
    stream: TcpStream,
    counter: Arc<AtomicUsize>,
    expected_auth: String,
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
    let mut got_auth = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("proxy-authorization") {
                got_auth = Some(v.trim().to_string());
                continue;
            }
            if k.eq_ignore_ascii_case("proxy-connection") {
                continue;
            }
            headers.push(trimmed.to_string());
        }
    }

    if got_auth.as_deref() != Some(expected_auth.as_str()) {
        let _ = w
            .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"ZingProxy\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        return;
    }

    let Ok(url) = url::Url::parse(target) else {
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

// ============================================================================
// 2. Local Mock SOCKS5 Proxy (RFC 1928 + RFC 1929 Username/Password Auth)
// ============================================================================

struct MockSocks5Proxy {
    addr: SocketAddr,
    tunnels_opened: Arc<AtomicUsize>,
    _shutdown: oneshot::Sender<()>,
}

impl MockSocks5Proxy {
    async fn start(expected_user: &'static str, expected_pass: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind socks5");
        let addr = listener.local_addr().expect("addr");
        let tunnels_opened = Arc::new(AtomicUsize::new(0));
        let (tx, mut rx) = oneshot::channel();
        let counter = tunnels_opened.clone();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut rx => break,
                    res = listener.accept() => {
                        let Ok((stream, _)) = res else { break; };
                        let counter = counter.clone();
                        tokio::spawn(async move {
                            let _ = handle_socks5(stream, counter, expected_user, expected_pass).await;
                        });
                    }
                }
            }
        });

        Self {
            addr,
            tunnels_opened,
            _shutdown: tx,
        }
    }
}

async fn handle_socks5(
    mut client: TcpStream,
    counter: Arc<AtomicUsize>,
    expected_user: &str,
    expected_pass: &str,
) -> std::io::Result<()> {
    let mut head = [0u8; 2];
    client.read_exact(&mut head).await?;
    if head[0] != 0x05 {
        return Ok(());
    }
    let mut methods = vec![0u8; head[1] as usize];
    client.read_exact(&mut methods).await?;

    // Require RFC 1929 username/password auth (method 0x02)
    if !methods.contains(&0x02) {
        client.write_all(&[0x05, 0xFF]).await?;
        return Ok(());
    }
    client.write_all(&[0x05, 0x02]).await?;

    // Read RFC 1929 auth frame: VER=1, ULEN, UNAME, PLEN, PASSWD
    let mut auth_ver = [0u8; 2];
    client.read_exact(&mut auth_ver).await?;
    let mut u_buf = vec![0u8; auth_ver[1] as usize];
    client.read_exact(&mut u_buf).await?;
    let mut plen = [0u8; 1];
    client.read_exact(&mut plen).await?;
    let mut p_buf = vec![0u8; plen[0] as usize];
    client.read_exact(&mut p_buf).await?;

    if u_buf != expected_user.as_bytes() || p_buf != expected_pass.as_bytes() {
        client.write_all(&[0x01, 0x01]).await?;
        return Ok(());
    }
    client.write_all(&[0x01, 0x00]).await?;

    // Read CONNECT request: VER, CMD, RSV, ATYP
    let mut req = [0u8; 4];
    client.read_exact(&mut req).await?;
    if req[0] != 0x05 || req[1] != 0x01 {
        client.write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await?;
        return Ok(());
    }

    let target_host = match req[3] {
        0x01 => {
            let mut ip = [0u8; 4];
            client.read_exact(&mut ip).await?;
            Ipv4Addr::from(ip).to_string()
        }
        0x03 => {
            let mut len = [0u8; 1];
            client.read_exact(&mut len).await?;
            let mut host = vec![0u8; len[0] as usize];
            client.read_exact(&mut host).await?;
            String::from_utf8_lossy(&host).into_owned()
        }
        _ => return Ok(()),
    };
    let mut port_bytes = [0u8; 2];
    client.read_exact(&mut port_bytes).await?;
    let port = u16::from_be_bytes(port_bytes);

    let mut upstream = TcpStream::connect((target_host.as_str(), port)).await?;
    counter.fetch_add(1, Ordering::Relaxed);

    client
        .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
        .await?;
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}

// ============================================================================
// 3. Local Mock Auth Origin Server (Basic + RFC 7616 SHA-256 Digest)
// ============================================================================

struct MockAuthServer {
    addr: SocketAddr,
    _shutdown: oneshot::Sender<()>,
}

impl MockAuthServer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind auth");
        let addr = listener.local_addr().expect("addr");
        let (tx, mut rx) = oneshot::channel();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut rx => break,
                    res = listener.accept() => {
                        let Ok((stream, _)) = res else { break; };
                        tokio::spawn(async move {
                            handle_auth_conn(stream).await;
                        });
                    }
                }
            }
        });

        Self {
            addr,
            _shutdown: tx,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }
}

async fn handle_auth_conn(stream: TcpStream) {
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);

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
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                hdrs.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }

        let size: u64 = 1_024 * 1024;
        let seed: u64 = 0xAA11_BB22_CC33_DD44;
        let auth = hdrs.get("authorization").map(String::as_str).unwrap_or("");

        if path == "/basic/secret.bin" {
            let expected = format!("Basic {}", B64.encode("vaultuser:vaultpass!"));
            if auth != expected {
                let _ = w
                    .write_all(b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"ZingBasic\"\r\nContent-Length: 0\r\n\r\n")
                    .await;
                continue;
            }
        } else if path == "/digest/secret.bin" {
            let nonce = "zingnonce987654";
            let realm = "ZingDigest";
            if !verify_sha256_digest(auth, method, path, "digestuser", "digestpass!", realm, nonce) {
                let chal = format!(
                    "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"{realm}\", qop=\"auth\", algorithm=SHA-256, nonce=\"{nonce}\", opaque=\"opaque42\"\r\nContent-Length: 0\r\n\r\n"
                );
                let _ = w.write_all(chal.as_bytes()).await;
                continue;
            }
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
            "{status_line}\r\nAccept-Ranges: bytes\r\nContent-Length: {len}\r\n{cr_hdr}ETag: \"auth-v1\"\r\n\r\n"
        );
        if w.write_all(resp_hdr.as_bytes()).await.is_err() {
            break;
        }
        if method != "HEAD" {
            let mut buf = vec![0u8; 64 * 1024];
            let mut sent = 0u64;
            while sent < len {
                let n = ((len - sent) as usize).min(buf.len());
                fill_deterministic(seed, start + sent, &mut buf[..n]);
                if w.write_all(&buf[..n]).await.is_err() {
                    return;
                }
                sent += n as u64;
            }
        }
    }
}

fn verify_sha256_digest(
    header: &str,
    method: &str,
    uri: &str,
    user: &str,
    pass: &str,
    realm: &str,
    nonce: &str,
) -> bool {
    let Some(rest) = header.strip_prefix("Digest ") else {
        return false;
    };
    let mut map = HashMap::new();
    for part in rest.split(',') {
        if let Some((k, v)) = part.split_once('=') {
            map.insert(k.trim().to_ascii_lowercase(), v.trim().trim_matches('"').to_string());
        }
    }
    let Some(resp) = map.get("response") else { return false };
    let Some(nc) = map.get("nc") else { return false };
    let Some(cnonce) = map.get("cnonce") else { return false };
    let hash = |s: &str| {
        let mut h = Sha256::new();
        h.update(s.as_bytes());
        hex::encode(h.finalize())
    };
    let ha1 = hash(&format!("{user}:{realm}:{pass}"));
    let ha2 = hash(&format!("{method}:{uri}"));
    let expected = hash(&format!("{ha1}:{nonce}:{nc}:{cnonce}:auth:{ha2}"));
    resp.eq_ignore_ascii_case(&expected)
}

// ============================================================================
// 4. Local Mock FTP Server (Passive EPSV/PASV + Active PORT + SIZE/MLSD + REST)
// ============================================================================

struct MockFtpServer {
    addr: SocketAddr,
    rest_nonzero_used: Arc<AtomicBool>,
    mlsd_used: Arc<AtomicBool>,
    active_port_used: Arc<AtomicBool>,
    _shutdown: oneshot::Sender<()>,
}

impl MockFtpServer {
    async fn start(payload_size: u64, seed: u64, disable_size_cmd: bool, throttle_bps: Option<u64>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ftp");
        let addr = listener.local_addr().expect("addr");
        let rest_nonzero_used = Arc::new(AtomicBool::new(false));
        let mlsd_used = Arc::new(AtomicBool::new(false));
        let active_port_used = Arc::new(AtomicBool::new(false));
        let (tx, mut rx) = oneshot::channel();

        let r_flag = rest_nonzero_used.clone();
        let m_flag = mlsd_used.clone();
        let a_flag = active_port_used.clone();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut rx => break,
                    res = listener.accept() => {
                        let Ok((stream, _)) = res else { break; };
                        let r_flag = r_flag.clone();
                        let m_flag = m_flag.clone();
                        let a_flag = a_flag.clone();
                        tokio::spawn(async move {
                            handle_ftp_session(
                                stream,
                                payload_size,
                                seed,
                                disable_size_cmd,
                                throttle_bps,
                                r_flag,
                                m_flag,
                                a_flag,
                            )
                            .await;
                        });
                    }
                }
            }
        });

        Self {
            addr,
            rest_nonzero_used,
            mlsd_used,
            active_port_used,
            _shutdown: tx,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_ftp_session(
    stream: TcpStream,
    size: u64,
    seed: u64,
    disable_size_cmd: bool,
    throttle_bps: Option<u64>,
    rest_nonzero_used: Arc<AtomicBool>,
    mlsd_used: Arc<AtomicBool>,
    active_port_used: Arc<AtomicBool>,
) {
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);

    let _ = w.write_all(b"220 Zing Mock FTP Ready\r\n").await;

    let mut pasv_listener: Option<TcpListener> = None;
    let mut active_target: Option<SocketAddr> = None;
    let mut rest_offset: u64 = 0;

    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let (cmd, arg) = match trimmed.split_once(' ') {
            Some((c, a)) => (c.to_ascii_uppercase(), a.trim()),
            None => (trimmed.to_ascii_uppercase(), ""),
        };

        match cmd.as_str() {
            "USER" => {
                let _ = w.write_all(b"331 Password required\r\n").await;
            }
            "PASS" => {
                let _ = w.write_all(b"230 Login successful\r\n").await;
            }
            "TYPE" => {
                let _ = w.write_all(b"200 Type set to I\r\n").await;
            }
            "SIZE" => {
                if disable_size_cmd {
                    let _ = w.write_all(b"550 SIZE not supported here\r\n").await;
                } else {
                    let _ = w.write_all(format!("213 {size}\r\n").as_bytes()).await;
                }
            }
            "MDTM" => {
                let _ = w.write_all(b"213 20251021072800\r\n").await;
            }
            "REST" => {
                rest_offset = arg.parse::<u64>().unwrap_or(0);
                if rest_offset > 0 {
                    rest_nonzero_used.store(true, Ordering::Relaxed);
                }
                let _ = w
                    .write_all(format!("350 Restarting at {rest_offset}\r\n").as_bytes())
                    .await;
            }
            "EPSV" => {
                let dl = TcpListener::bind("127.0.0.1:0").await.expect("bind epsv");
                let port = dl.local_addr().expect("addr").port();
                pasv_listener = Some(dl);
                active_target = None;
                let _ = w
                    .write_all(format!("229 Entering Extended Passive Mode (|||{port}|)\r\n").as_bytes())
                    .await;
            }
            "PORT" => {
                let nums: Vec<u8> = arg.split(',').filter_map(|s| s.parse().ok()).collect();
                if nums.len() == 6 {
                    let ip = IpAddr::V4(Ipv4Addr::new(nums[0], nums[1], nums[2], nums[3]));
                    let port = ((nums[4] as u16) << 8) | (nums[5] as u16);
                    active_target = Some(SocketAddr::new(ip, port));
                    pasv_listener = None;
                    active_port_used.store(true, Ordering::Relaxed);
                    let _ = w.write_all(b"200 PORT command successful\r\n").await;
                } else {
                    let _ = w.write_all(b"501 Syntax error\r\n").await;
                }
            }
            "MLSD" => {
                mlsd_used.store(true, Ordering::Relaxed);
                let _ = w.write_all(b"150 Opening MLSD listing\r\n").await;
                let mut data = if let Some(dl) = pasv_listener.take() {
                    dl.accept().await.expect("accept").0
                } else if let Some(addr) = active_target.take() {
                    TcpStream::connect(addr).await.expect("connect active")
                } else {
                    continue;
                };
                let listing = format!("type=file;size={size};modify=20251021072800; archive.bin\r\n");
                let _ = data.write_all(listing.as_bytes()).await;
                drop(data);
                let _ = w.write_all(b"226 Transfer complete\r\n").await;
            }
            "RETR" => {
                let _ = w.write_all(b"150 Opening binary data connection\r\n").await;
                let mut data = if let Some(dl) = pasv_listener.take() {
                    dl.accept().await.expect("accept").0
                } else if let Some(addr) = active_target.take() {
                    TcpStream::connect(addr).await.expect("connect active")
                } else {
                    continue;
                };
                let mut offset = rest_offset;
                rest_offset = 0;
                let mut buf = vec![0u8; 32 * 1024];
                while offset < size {
                    let n = ((size - offset) as usize).min(buf.len());
                    fill_deterministic(seed, offset, &mut buf[..n]);
                    if data.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                    offset += n as u64;
                    if let Some(bps) = throttle_bps {
                        tokio::time::sleep(Duration::from_secs_f64(n as f64 / bps as f64)).await;
                    }
                }
                drop(data);
                let _ = w.write_all(b"226 Transfer complete\r\n").await;
            }
            "QUIT" => {
                let _ = w.write_all(b"221 Bye\r\n").await;
                break;
            }
            _ => {
                let _ = w.write_all(b"502 Command not implemented\r\n").await;
            }
        }
    }
}

// ============================================================================
// 5. Synthetic ZIP / ZIP64 Builder + Byte-Counting Range HTTP Server
// ============================================================================

fn build_synthetic_zip(use_zip64: bool) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let readme_plain = b"Zing Remote ZIP Preview Verification Document!\nLine 2: selective extraction works.\n".repeat(40);
    let config_plain = br#"{"app":"Zing","zip64_supported":true,"crc_verified":true}"#.to_vec();

    // Large 4.5 MiB filler blob inside the archive so total archive is > 4.5 MiB.
    let mut big_blob = vec![0u8; 4_500_000];
    fill_deterministic(0x5A19_6400_1234_5678, 0, &mut big_blob);

    // Compress readme with raw Deflate (method 8); keep config & big_blob Stored (method 0).
    let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&readme_plain).expect("deflate write");
    let readme_deflated = enc.finish().expect("deflate finish");

    struct Item<'a> {
        name: &'a str,
        method: u16,
        plain: &'a [u8],
        comp: &'a [u8],
        crc: u32,
        lfh_offset: u64,
    }

    let mut items = vec![
        Item {
            name: "blobs/huge_dataset.bin",
            method: 0,
            plain: &big_blob,
            comp: &big_blob,
            crc: crc32fast::hash(&big_blob),
            lfh_offset: 0,
        },
        Item {
            name: "docs/readme.txt",
            method: 8,
            plain: &readme_plain,
            comp: &readme_deflated,
            crc: crc32fast::hash(&readme_plain),
            lfh_offset: 0,
        },
        Item {
            name: "config/app.json",
            method: 0,
            plain: &config_plain,
            comp: &config_plain,
            crc: crc32fast::hash(&config_plain),
            lfh_offset: 0,
        },
    ];

    let mut zip = Vec::with_capacity(4_600_000);
    // DOS date: 2025-10-21 -> ((2025-1980)<<9) | (10<<5) | 21 = 23381
    let dos_date: u16 = ((2025 - 1980) << 9) | (10 << 5) | 21;
    let dos_time: u16 = (12 << 11) | (30 << 5);

    for item in &mut items {
        item.lfh_offset = zip.len() as u64;
        zip.extend_from_slice(&0x0403_4B50u32.to_le_bytes()); // LFH signature
        zip.extend_from_slice(&20u16.to_le_bytes()); // version needed
        zip.extend_from_slice(&(1u16 << 11).to_le_bytes()); // UTF-8 flag
        zip.extend_from_slice(&item.method.to_le_bytes());
        zip.extend_from_slice(&dos_time.to_le_bytes());
        zip.extend_from_slice(&dos_date.to_le_bytes());
        zip.extend_from_slice(&item.crc.to_le_bytes());
        zip.extend_from_slice(&(item.comp.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(item.plain.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(item.name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes()); // extra len
        zip.extend_from_slice(item.name.as_bytes());
        zip.extend_from_slice(item.comp);
    }

    let cd_offset = zip.len() as u64;
    for item in &items {
        zip.extend_from_slice(&0x0201_4B50u32.to_le_bytes()); // CD signature
        zip.extend_from_slice(&45u16.to_le_bytes()); // version made by
        zip.extend_from_slice(&45u16.to_le_bytes()); // version needed
        zip.extend_from_slice(&(1u16 << 11).to_le_bytes()); // UTF-8 flag
        zip.extend_from_slice(&item.method.to_le_bytes());
        zip.extend_from_slice(&dos_time.to_le_bytes());
        zip.extend_from_slice(&dos_date.to_le_bytes());
        zip.extend_from_slice(&item.crc.to_le_bytes());

        let mut extra = Vec::new();
        let (comp_32, uncomp_32, off_32) = if use_zip64 {
            // Write ZIP64 sentinels + Extra Field 0x0001 (uncomp, comp, lfh_offset)
            extra.extend_from_slice(&0x0001u16.to_le_bytes());
            extra.extend_from_slice(&24u16.to_le_bytes());
            extra.extend_from_slice(&(item.plain.len() as u64).to_le_bytes());
            extra.extend_from_slice(&(item.comp.len() as u64).to_le_bytes());
            extra.extend_from_slice(&item.lfh_offset.to_le_bytes());
            (u32::MAX, u32::MAX, u32::MAX)
        } else {
            (
                item.comp.len() as u32,
                item.plain.len() as u32,
                item.lfh_offset as u32,
            )
        };

        zip.extend_from_slice(&comp_32.to_le_bytes());
        zip.extend_from_slice(&uncomp_32.to_le_bytes());
        zip.extend_from_slice(&(item.name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes()); // comment len
        zip.extend_from_slice(&0u16.to_le_bytes()); // disk start
        zip.extend_from_slice(&0u16.to_le_bytes()); // internal attr
        zip.extend_from_slice(&0u32.to_le_bytes()); // external attr
        zip.extend_from_slice(&off_32.to_le_bytes());
        zip.extend_from_slice(item.name.as_bytes());
        zip.extend_from_slice(&extra);
    }
    let cd_size = zip.len() as u64 - cd_offset;

    if use_zip64 {
        let z64_eocd_offset = zip.len() as u64;
        // ZIP64 EOCD record (56 bytes)
        zip.extend_from_slice(&0x0606_4B50u32.to_le_bytes());
        zip.extend_from_slice(&44u64.to_le_bytes()); // remaining size
        zip.extend_from_slice(&45u16.to_le_bytes()); // version made by
        zip.extend_from_slice(&45u16.to_le_bytes()); // version needed
        zip.extend_from_slice(&0u32.to_le_bytes()); // disk number
        zip.extend_from_slice(&0u32.to_le_bytes()); // start disk
        zip.extend_from_slice(&(items.len() as u64).to_le_bytes());
        zip.extend_from_slice(&(items.len() as u64).to_le_bytes());
        zip.extend_from_slice(&cd_size.to_le_bytes());
        zip.extend_from_slice(&cd_offset.to_le_bytes());

        // ZIP64 EOCD locator (20 bytes)
        zip.extend_from_slice(&0x0706_4B50u32.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&z64_eocd_offset.to_le_bytes());
        zip.extend_from_slice(&1u32.to_le_bytes());
    }

    // Standard EOCD (22 bytes + comment)
    let comment = b"zing-test-archive";
    zip.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    let entries_16 = if use_zip64 { u16::MAX } else { items.len() as u16 };
    let cd_size_32 = if use_zip64 { u32::MAX } else { cd_size as u32 };
    let cd_off_32 = if use_zip64 { u32::MAX } else { cd_offset as u32 };
    zip.extend_from_slice(&entries_16.to_le_bytes());
    zip.extend_from_slice(&entries_16.to_le_bytes());
    zip.extend_from_slice(&cd_size_32.to_le_bytes());
    zip.extend_from_slice(&cd_off_32.to_le_bytes());
    zip.extend_from_slice(&(comment.len() as u16).to_le_bytes());
    zip.extend_from_slice(comment);

    (zip, readme_plain, config_plain)
}

struct MockBytesServer {
    addr: SocketAddr,
    bytes_served: Arc<AtomicU64>,
    _shutdown: oneshot::Sender<()>,
}

impl MockBytesServer {
    async fn start(payload: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind bytes");
        let addr = listener.local_addr().expect("addr");
        let payload = Arc::new(payload);
        let bytes_served = Arc::new(AtomicU64::new(0));
        let (tx, mut rx) = oneshot::channel();

        let p = payload.clone();
        let b = bytes_served.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut rx => break,
                    res = listener.accept() => {
                        let Ok((stream, _)) = res else { break; };
                        let p = p.clone();
                        let b = b.clone();
                        tokio::spawn(async move {
                            serve_static_bytes(stream, p, b).await;
                        });
                    }
                }
            }
        });

        Self {
            addr,
            bytes_served,
            _shutdown: tx,
        }
    }

    fn url(&self) -> String {
        format!("http://{}/archive.zip", self.addr)
    }
}

async fn serve_static_bytes(stream: TcpStream, payload: Arc<Vec<u8>>, served: Arc<AtomicU64>) {
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);

    loop {
        let mut req_line = String::new();
        if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
            break;
        }
        let mut parts = req_line.trim_end_matches(['\r', '\n']).split_whitespace();
        let Some(method) = parts.next() else { break };

        let mut range_hdr = None;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':')
                && k.trim().eq_ignore_ascii_case("range")
            {
                range_hdr = Some(v.trim().to_string());
            }
        }

        let total = payload.len();
        if let Some(raw) = range_hdr
            && let Some(spec) = raw.strip_prefix("bytes=")
            && let Some((s, e)) = spec.split_once('-')
            && let (Ok(start), Ok(end)) = (s.parse::<usize>(), e.parse::<usize>())
        {
            let end = end.min(total - 1);
            let slice = &payload[start..=end];
            let hdr = format!(
                "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{total}\r\n\r\n",
                slice.len()
            );
            if w.write_all(hdr.as_bytes()).await.is_err() {
                break;
            }
            if method != "HEAD" {
                served.fetch_add(slice.len() as u64, Ordering::Relaxed);
                if w.write_all(slice).await.is_err() {
                    break;
                }
            }
        } else {
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {total}\r\n\r\n"
            );
            if w.write_all(hdr.as_bytes()).await.is_err() {
                break;
            }
            if method != "HEAD" {
                served.fetch_add(total as u64, Ordering::Relaxed);
                if w.write_all(&payload).await.is_err() {
                    break;
                }
            }
        }
    }
}

// ============================================================================
// INTEGRATION TESTS
// ============================================================================

#[tokio::test]
async fn http_proxy_and_socks5_proxy_forwarding_verified() {
    let origin = MockHttpServer::start().await;
    let http_proxy = MockHttpProxy::start("proxyu", "proxyp!").await;
    let socks5_proxy = MockSocks5Proxy::start("socksu", "socksp!").await;

    let tmp = TempDir::new().expect("tmp");
    let engine = make_engine(&tmp);

    let size: u64 = 4 * 1024 * 1024;
    let expected_hash = expected_sha256(0xDEAD_BEEF_1337_C0DE, size);

    // 1. Download via authenticated HTTP proxy
    let mut p_http = AddDownloadParams::new(origin.url(&format!("/range/{size}")));
    p_http.filename_override = Some("via_http_proxy.bin".to_string());
    p_http.max_connections = Some(4);
    p_http.proxy = Some(ProxyConfig {
        kind: ProxyKind::Http,
        host: http_proxy.addr.ip().to_string(),
        port: http_proxy.addr.port(),
        username: Some("proxyu".to_string()),
        password: Some("proxyp!".to_string()),
        no_proxy: Vec::new(),
        fallback_proxies: Vec::new(),
        fallback_to_direct: false,
    });

    let d1 = engine.add_download(p_http).expect("add http proxy dl");
    let done1 = engine
        .wait_for_terminal(d1.id, Duration::from_secs(20))
        .await
        .expect("wait http proxy");
    assert_eq!(done1.state, DownloadState::Completed);
    assert!(http_proxy.forwarded_reqs.load(Ordering::Relaxed) >= 4);
    assert_eq!(
        compute_sha256_file(&Path::new(&done1.save_dir).join(&done1.filename)).expect("sha"),
        expected_hash
    );

    // 2. Download via authenticated SOCKS5 proxy
    let mut p_socks = AddDownloadParams::new(origin.url(&format!("/range/{size}")));
    p_socks.filename_override = Some("via_socks5_proxy.bin".to_string());
    p_socks.max_connections = Some(4);
    p_socks.proxy = Some(ProxyConfig {
        kind: ProxyKind::Socks5,
        host: socks5_proxy.addr.ip().to_string(),
        port: socks5_proxy.addr.port(),
        username: Some("socksu".to_string()),
        password: Some("socksp!".to_string()),
        no_proxy: Vec::new(),
        fallback_proxies: Vec::new(),
        fallback_to_direct: false,
    });

    let d2 = engine.add_download(p_socks).expect("add socks5 dl");
    let done2 = engine
        .wait_for_terminal(d2.id, Duration::from_secs(20))
        .await
        .expect("wait socks5");
    assert_eq!(done2.state, DownloadState::Completed);
    assert!(socks5_proxy.tunnels_opened.load(Ordering::Relaxed) >= 1);
    assert_eq!(
        compute_sha256_file(&Path::new(&done2.save_dir).join(&done2.filename)).expect("sha"),
        expected_hash
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn basic_and_digest_auth_with_dpapi_credential_vault() {
    let auth_server = MockAuthServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let engine = make_engine(&tmp);
    let vault = engine.vault().expect("vault");

    let expected_hash = expected_sha256(0xAA11_BB22_CC33_DD44, 1_024 * 1024);

    // Store Basic & Digest credentials encrypted in DPAPI vault keyed by host + realm.
    vault
        .save(&CredentialEntry {
            scope: CredentialScope::Site,
            host: "127.0.0.1".to_string(),
            realm: "ZingBasic".to_string(),
            scheme: Some(AuthScheme::Basic),
            domain: None,
            username: "vaultuser".to_string(),
            password: "vaultpass!".to_string(),
        })
        .expect("save basic");

    vault
        .save(&CredentialEntry {
            scope: CredentialScope::Site,
            host: "127.0.0.1".to_string(),
            realm: "ZingDigest".to_string(),
            scheme: Some(AuthScheme::Digest),
            domain: None,
            username: "digestuser".to_string(),
            password: "digestpass!".to_string(),
        })
        .expect("save digest");

    // Download Basic-protected file
    let mut p_basic = AddDownloadParams::new(auth_server.url("/basic/secret.bin"));
    p_basic.filename_override = Some("basic_ok.bin".to_string());
    p_basic.max_connections = Some(4);
    let db = engine.add_download(p_basic).expect("add basic");
    let done_b = engine
        .wait_for_terminal(db.id, Duration::from_secs(15))
        .await
        .expect("wait basic");
    assert_eq!(done_b.state, DownloadState::Completed);
    assert_eq!(
        compute_sha256_file(&Path::new(&done_b.save_dir).join(&done_b.filename)).expect("sha"),
        expected_hash
    );

    // Download SHA-256 Digest-protected file
    let mut p_digest = AddDownloadParams::new(auth_server.url("/digest/secret.bin"));
    p_digest.filename_override = Some("digest_ok.bin".to_string());
    p_digest.max_connections = Some(4);
    let dd = engine.add_download(p_digest).expect("add digest");
    let done_d = engine
        .wait_for_terminal(dd.id, Duration::from_secs(15))
        .await
        .expect("wait digest");
    assert_eq!(done_d.state, DownloadState::Completed);
    assert_eq!(
        compute_sha256_file(&Path::new(&done_d.save_dir).join(&done_d.filename)).expect("sha"),
        expected_hash
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn ftp_passive_rest_resume_and_active_mlsd_fallback() {
    let tmp = TempDir::new().expect("tmp");
    let engine = make_engine(&tmp);

    let size: u64 = 1_500_000;
    let seed: u64 = 0xF790_1234_5678_9ABC;
    let expected_hash = expected_sha256(seed, size);

    // 1. Passive FTP with throttled transfer -> pause mid-flight -> REST resume
    let ftp_passive = MockFtpServer::start(size, seed, false, Some(700 * 1024)).await;
    let url1 = format!("ftp://ftpuser:ftppass@{}/pub/archive.bin", ftp_passive.addr);
    let mut p1 = AddDownloadParams::new(url1);
    p1.filename_override = Some("ftp_passive.bin".to_string());
    p1.ftp_mode = FtpMode::Passive;

    let d1 = engine.add_download(p1).expect("add ftp passive");
    for _ in 0..80 {
        tokio::time::sleep(Duration::from_millis(30)).await;
        if engine.get_download(d1.id).expect("get").downloaded_bytes >= 200 * 1024 {
            break;
        }
    }
    engine.pause(d1.id).await.expect("pause ftp");
    let paused = engine.get_download(d1.id).expect("paused");
    assert_eq!(paused.state, DownloadState::Paused);
    assert!(paused.downloaded_bytes > 0 && paused.downloaded_bytes < size);

    engine.resume(d1.id).expect("resume ftp");
    let done1 = engine
        .wait_for_terminal(d1.id, Duration::from_secs(15))
        .await
        .expect("wait ftp1");
    assert_eq!(done1.state, DownloadState::Completed);
    assert!(ftp_passive.rest_nonzero_used.load(Ordering::Relaxed), "expected REST <offset> on resume");
    assert_eq!(
        compute_sha256_file(&Path::new(&done1.save_dir).join(&done1.filename)).expect("sha"),
        expected_hash
    );

    // 2. Active FTP (PORT) with SIZE disabled -> forces MLSD size fallback!
    let ftp_active = MockFtpServer::start(size, seed, true, None).await;
    let url2 = format!("ftp://{}/pub/archive.bin", ftp_active.addr);
    let mut p2 = AddDownloadParams::new(url2);
    p2.filename_override = Some("ftp_active_mlsd.bin".to_string());
    p2.ftp_mode = FtpMode::Active;

    let d2 = engine.add_download(p2).expect("add ftp active");
    let done2 = engine
        .wait_for_terminal(d2.id, Duration::from_secs(15))
        .await
        .expect("wait ftp2");
    assert_eq!(done2.state, DownloadState::Completed);
    assert_eq!(done2.total_bytes, Some(size));
    assert!(ftp_active.mlsd_used.load(Ordering::Relaxed), "expected MLSD fallback when SIZE returns 550");
    assert!(ftp_active.active_port_used.load(Ordering::Relaxed), "expected PORT active mode");
    assert_eq!(
        compute_sha256_file(&Path::new(&done2.save_dir).join(&done2.filename)).expect("sha"),
        expected_hash
    );

    // 3. Parallel 4-connection REST segmented FTP on >= 2 MiB file triggers parallel REST > 0 and exact SHA-256!
    let par_size: u64 = 3 * 1024 * 1024;
    let par_seed: u64 = 0xF790_9999_8888_7777;
    let par_hash = expected_sha256(par_seed, par_size);
    let ftp_par = MockFtpServer::start(par_size, par_seed, false, None).await;
    let mut p3 = AddDownloadParams::new(format!("ftp://{}/pub/parallel.bin", ftp_par.addr));
    p3.filename_override = Some("ftp_parallel.bin".to_string());
    p3.ftp_mode = FtpMode::Passive;
    p3.max_connections = Some(4);

    let d3 = engine.add_download(p3).expect("add ftp parallel");
    let done3 = engine
        .wait_for_terminal(d3.id, Duration::from_secs(15))
        .await
        .expect("wait ftp3");
    assert_eq!(done3.state, DownloadState::Completed);
    assert_eq!(done3.total_bytes, Some(par_size));
    assert!(
        ftp_par.rest_nonzero_used.load(Ordering::Relaxed),
        "expected parallel FTP workers to issue nonzero REST offsets"
    );
    assert_eq!(
        compute_sha256_file(&Path::new(&done3.save_dir).join(&done3.filename)).expect("sha"),
        par_hash
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn unsupported_mms_protocol_reports_clean_error_and_ffmpeg_hook() {
    let tmp = TempDir::new().expect("tmp");
    let engine = make_engine(&tmp);

    let added = engine
        .add_download(AddDownloadParams::new(
            "mms://legacy.example.com/broadcast/live.asf",
        ))
        .expect("add mms");
    let failed = engine
        .wait_for_terminal(added.id, Duration::from_secs(5))
        .await
        .expect("wait mms");

    assert_eq!(failed.state, DownloadState::Error);
    let err = failed.error.expect("error info");
    assert_eq!(err.code, ErrorCode::UnsupportedScheme);
    assert!(err.message.to_ascii_lowercase().contains("ffmpeg"));

    // Verify structured FFmpeg delegation hook is populated on validation
    let raw_err = parse_and_validate_url("mms://legacy.example.com/broadcast/live.asf")
        .expect_err("mms rejected");
    assert!(matches!(
        raw_err,
        zing_core::CoreError::UnsupportedProtocol {
            ffmpeg_hook: Some(_),
            ..
        }
    ));

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn remote_zip_and_zip64_preview_fetches_under_5_percent_and_selectively_extracts() {
    let tmp = TempDir::new().expect("tmp");
    let engine = make_engine(&tmp);

    for use_zip64 in [false, true] {
        let (zip_bytes, expected_readme, expected_config) = build_synthetic_zip(use_zip64);
        let total_len = zip_bytes.len() as u64;
        assert!(total_len > 4_500_000);

        let srv = MockBytesServer::start(zip_bytes).await;
        let preview = engine
            .preview_remote_zip(&srv.url(), &HashMap::new(), &[])
            .await
            .expect("zip preview");

        assert_eq!(preview.is_zip64, use_zip64);
        assert_eq!(preview.total_archive_bytes, total_len);
        assert_eq!(preview.comment, "zing-test-archive");
        assert_eq!(preview.entries.len(), 3);

        // Verify strictly < 5% of total archive bytes were fetched by the HTTP server!
        let served = srv.bytes_served.load(Ordering::Relaxed);
        let pct = (served as f64 / total_len as f64) * 100.0;
        assert!(
            pct < 5.0,
            "ZIP preview (zip64={use_zip64}) fetched {served}/{total_len} bytes ({pct:.2}%), expected <5%"
        );

        let readme_entry = preview
            .entries
            .iter()
            .find(|e| e.name == "docs/readme.txt")
            .expect("readme entry");
        assert_eq!(readme_entry.uncompressed_size, expected_readme.len() as u64);
        assert!(readme_entry.modified_timestamp_ms.is_some());

        let config_entry = preview
            .entries
            .iter()
            .find(|e| e.name == "config/app.json")
            .expect("config entry");

        // Selective single-file extraction (Deflate + Stored) without fetching the 4.5 MB filler blob!
        let out_readme = tmp.path().join(format!("readme_{use_zip64}.txt"));
        let out_config = tmp.path().join(format!("config_{use_zip64}.json"));

        engine
            .extract_remote_zip_entry(&srv.url(), &HashMap::new(), &[], readme_entry, &out_readme)
            .await
            .expect("extract deflate readme");
        engine
            .extract_remote_zip_entry(&srv.url(), &HashMap::new(), &[], config_entry, &out_config)
            .await
            .expect("extract stored config");

        assert_eq!(std::fs::read(&out_readme).expect("read readme"), expected_readme);
        assert_eq!(std::fs::read(&out_config).expect("read config"), expected_config);

        // Even AFTER extracting both small entries, total bytes served remain < 5% of the archive!
        let served_after = srv.bytes_served.load(Ordering::Relaxed);
        assert!(
            (served_after as f64 / total_len as f64) * 100.0 < 5.0,
            "Selective extraction still fetched too many bytes: {served_after}/{total_len}"
        );
    }

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn p0_4_torrent_rejects_non_socks5_proxy_instead_of_bypassing_direct() {
    let tmp = TempDir::new().expect("tmp");
    let engine = make_engine(&tmp);

    for (kind, label) in [
        (ProxyKind::Http, "http"),
        (ProxyKind::Https, "https"),
        (ProxyKind::Socks4, "socks4"),
    ] {
        let proxy = ProxyConfig {
            kind,
            host: "127.0.0.1".to_string(),
            port: 1080,
            username: None,
            password: None,
            no_proxy: vec![],
            fallback_proxies: vec![],
            fallback_to_direct: false,
        };
        let err = zing_core::torrent::runtime::resolve_torrent_socks5_proxy_url(Some(&proxy))
            .expect_err(&format!("{label} proxy must fail closed for BitTorrent"));
        assert!(
            matches!(err, zing_core::CoreError::Proxy(_)),
            "expected Proxy error for {label}, got {err:?}"
        );

        let err_preview = engine
            .preview_torrent_async(
                Some("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".to_string()),
                None,
                HashMap::new(),
                Vec::new(),
                Some(proxy),
            )
            .await
            .expect_err("magnet preview under non-SOCKS5 proxy must fail closed");
        assert!(
            matches!(err_preview, zing_core::CoreError::Proxy(_)),
            "expected Proxy error on magnet preview for {label}, got {err_preview:?}"
        );
    }

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn zip_preview_and_extract_succeed_on_open_ended_206_server() {
    let (zip_bytes, readme_plain, config_plain) = build_synthetic_zip(false);
    let total = zip_bytes.len();
    let payload_arc = Arc::new(zip_bytes);

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let payload = payload_arc.clone();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                    return;
                }
                let method = req_line.split_whitespace().next().unwrap_or("");
                let mut range_start = None;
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
                        && let Ok(start) = s.trim().parse::<usize>()
                    {
                        range_start = Some(start.min(total - 1));
                    }
                }
                if method == "HEAD" {
                    let _ = w
                        .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                }
                let start = range_start.unwrap_or(0);
                let slice = &payload[start..];
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{}/{total}\r\nConnection: close\r\n\r\n",
                    slice.len(),
                    total - 1
                );
                if w.write_all(hdr.as_bytes()).await.is_ok() {
                    let _ = w.write_all(slice).await;
                }
            });
        }
    });

    let client = reqwest::Client::new();
    let url = format!("http://{addr}/open_ended.zip");
    let preview = zing_core::zip_preview::zip_preview(
        &client,
        &url,
        &HashMap::new(),
        &[],
        None,
        None,
    )
    .await
    .expect("zip_preview on open-ended 206");

    assert_eq!(preview.entries.len(), 3);

    let tmp = TempDir::new().expect("tmp");
    let readme_entry = preview
        .entries
        .iter()
        .find(|e| e.name.ends_with("readme.txt"))
        .expect("readme entry");
    let config_entry = preview
        .entries
        .iter()
        .find(|e| e.name.ends_with("app.json"))
        .expect("config entry");

    let dest_readme = tmp.path().join("readme.txt");
    let dest_config = tmp.path().join("config.json");
    zing_core::zip_preview::extract_zip_entry(
        &client,
        &url,
        &HashMap::new(),
        &[],
        None,
        None,
        readme_entry,
        &dest_readme,
    )
    .await
    .expect("extract readme on open-ended 206");
    zing_core::zip_preview::extract_zip_entry(
        &client,
        &url,
        &HashMap::new(),
        &[],
        None,
        None,
        config_entry,
        &dest_config,
    )
    .await
    .expect("extract config on open-ended 206");

    assert_eq!(std::fs::read(&dest_readme).unwrap(), readme_plain);
    assert_eq!(std::fs::read(&dest_config).unwrap(), config_plain);

    srv.abort();
}
