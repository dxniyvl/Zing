use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

/// Deterministic seeded byte generator so multi-MB payloads need zero heap allocation.
pub fn fill_deterministic(seed: u64, offset: u64, out: &mut [u8]) {
    for (i, byte) in out.iter_mut().enumerate() {
        let pos = offset + i as u64;
        let block = pos / 8;
        let lane = (pos % 8) as u32;
        let mut z = seed ^ block.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        *byte = ((z >> (lane * 8)) & 0xFF) as u8;
    }
}

/// Computes the exact SHA-256 hex digest of a deterministic payload of `len` bytes.
#[allow(dead_code)]
pub fn expected_sha256(seed: u64, len: u64) -> String {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut offset = 0u64;
    while offset < len {
        let chunk = ((len - offset) as usize).min(buf.len());
        fill_deterministic(seed, offset, &mut buf[..chunk]);
        hasher.update(&buf[..chunk]);
        offset += chunk as u64;
    }
    hex::encode(hasher.finalize())
}

#[derive(Debug, Clone)]
pub struct MutableResource {
    pub seed: u64,
    pub etag: String,
    pub last_modified: String,
}

#[derive(Debug)]
pub struct ServerStats {
    pub unique_tcp_connections: AtomicUsize,
    pub total_range_requests: AtomicUsize,
    pub head_requests: AtomicUsize,
    pub flaky_drops_issued: AtomicUsize,
    pub recorded_range_starts: Mutex<Vec<u64>>,
}

impl Default for ServerStats {
    fn default() -> Self {
        Self {
            unique_tcp_connections: AtomicUsize::new(0),
            total_range_requests: AtomicUsize::new(0),
            head_requests: AtomicUsize::new(0),
            flaky_drops_issued: AtomicUsize::new(0),
            recorded_range_starts: Mutex::new(Vec::new()),
        }
    }
}

#[allow(dead_code)]
pub struct MockHttpServer {
    pub addr: SocketAddr,
    pub stats: Arc<ServerStats>,
    pub mutable: Arc<Mutex<MutableResource>>,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl MockHttpServer {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("local addr");
        let stats = Arc::new(ServerStats::default());
        let mutable = Arc::new(Mutex::new(MutableResource {
            seed: 0x1234_5678_9ABC_DEF0,
            etag: "\"mutable-v1\"".to_string(),
            last_modified: "Wed, 21 Oct 2025 07:28:00 GMT".to_string(),
        }));

        let (shutdown_tx, mut shutdown_rx) = oneshot::channel();
        let stats_clone = stats.clone();
        let mutable_clone = mutable.clone();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accept_res = listener.accept() => {
                        let Ok((stream, _)) = accept_res else { break; };
                        let _ = stream.set_nodelay(true);
                        let stats = stats_clone.clone();
                        let mutable = mutable_clone.clone();
                        stats.unique_tcp_connections.fetch_add(1, Ordering::Relaxed);
                        tokio::spawn(async move {
                            handle_connection(stream, stats, mutable).await;
                        });
                    }
                }
            }
        });

        Self {
            addr,
            stats,
            mutable,
            shutdown_tx: Some(shutdown_tx),
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

struct ParsedRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
}

async fn read_request(reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>) -> Option<ParsedRequest> {
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line).await.ok()?;
    if n == 0 {
        return None;
    }
    let mut parts = request_line.trim_end_matches(['\r', '\n']).split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();

    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).await.ok()?;
        if read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    Some(ParsedRequest {
        method,
        path,
        headers,
    })
}

async fn handle_connection(
    stream: TcpStream,
    stats: Arc<ServerStats>,
    mutable: Arc<Mutex<MutableResource>>,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    while let Some(req) = read_request(&mut reader).await {
        let close_after = req
            .headers
            .get("connection")
            .is_some_and(|v| v.eq_ignore_ascii_case("close"));

        if req.method == "HEAD" {
            stats.head_requests.fetch_add(1, Ordering::Relaxed);
        }

        // Route: /status/<code>
        if let Some(code_str) = req.path.strip_prefix("/status/") {
            let code = code_str.parse::<u16>().unwrap_or(500);
            let reason = match code {
                401 => "Unauthorized",
                403 => "Forbidden",
                404 => "Not Found",
                503 => "Service Unavailable",
                _ => "Error",
            };
            let resp = format!(
                "HTTP/1.1 {code} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = write_half.write_all(resp.as_bytes()).await;
            break;
        }

        // Route: /no-range/<size>
        if let Some(size_str) = req.path.strip_prefix("/no-range/") {
            let size = size_str.parse::<u64>().unwrap_or(1024 * 1024);
            let seed = 0x55AA_55AA_55AA_55AA;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {size}\r\nETag: \"no-range-{size}\"\r\nContent-Disposition: attachment; filename=\"stream_{size}.bin\"\r\n\r\n"
            );
            if write_half.write_all(header.as_bytes()).await.is_err() {
                break;
            }
            if req.method != "HEAD" && stream_payload(&mut write_half, seed, 0, size, None).await.is_err() {
                break;
            }
            if close_after {
                break;
            }
            continue;
        }

        // Route: /no-head/<size>
        if let Some(size_str) = req.path.strip_prefix("/no-head/") {
            if req.method == "HEAD" {
                let resp = "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n";
                if write_half.write_all(resp.as_bytes()).await.is_err() {
                    break;
                }
                continue;
            }
            let size = size_str.parse::<u64>().unwrap_or(1024 * 1024);
            let seed = 0xCAFE_BABE_DEAD_BEEF;
            if !serve_ranged(
                &req,
                &mut write_half,
                &stats,
                size,
                seed,
                &format!("\"no-head-{size}\""),
                "Thu, 22 Oct 2025 08:00:00 GMT",
                Some(format!("attachment; filename*=UTF-8''custom_name_{size}.bin")),
                None,
                None,
            )
            .await
            {
                break;
            }
            if close_after {
                break;
            }
            continue;
        }

        // Route: /throttled/<size> (range starting at byte 0 with len > 1 is throttled to 256 KiB/s)
        if let Some(size_str) = req.path.strip_prefix("/throttled/") {
            let size = size_str.parse::<u64>().unwrap_or(8 * 1024 * 1024);
            let seed = 0x7777_8888_9999_AAAA;
            let throttle_first = parse_range(&req, size)
                .is_some_and(|(s, e)| s == 0 && (e - s + 1) > 1);
            let bps = if throttle_first { Some(256 * 1024) } else { None };
            if !serve_ranged(
                &req,
                &mut write_half,
                &stats,
                size,
                seed,
                &format!("\"throttled-{size}\""),
                "Thu, 22 Oct 2025 08:00:00 GMT",
                None,
                bps,
                None,
            )
            .await
            {
                break;
            }
            if close_after {
                break;
            }
            continue;
        }

        // Route: /flaky/<size> (drops first 3 range transfers after 64 KiB)
        if let Some(size_str) = req.path.strip_prefix("/flaky/") {
            let size = size_str.parse::<u64>().unwrap_or(2 * 1024 * 1024);
            let seed = 0x1111_2222_3333_4444;
            let is_probe = parse_range(&req, size).is_some_and(|(s, e)| s == 0 && e == 0);
            let drop_after = if req.method == "GET" && !is_probe {
                let prev = stats.flaky_drops_issued.fetch_add(1, Ordering::Relaxed);
                if prev < 3 {
                    Some(64 * 1024)
                } else {
                    None
                }
            } else {
                None
            };
            if !serve_ranged(
                &req,
                &mut write_half,
                &stats,
                size,
                seed,
                &format!("\"flaky-{size}\""),
                "Thu, 22 Oct 2025 08:00:00 GMT",
                None,
                None,
                drop_after,
            )
            .await
            {
                break;
            }
            if close_after {
                break;
            }
            continue;
        }

        // Route: /mutable/<size>
        if let Some(size_str) = req.path.strip_prefix("/mutable/") {
            let size = size_str.parse::<u64>().unwrap_or(2 * 1024 * 1024);
            let m = mutable.lock().expect("mutable lock").clone();
            if !serve_ranged(
                &req,
                &mut write_half,
                &stats,
                size,
                m.seed,
                &m.etag,
                &m.last_modified,
                None,
                None,
                None,
            )
            .await
            {
                break;
            }
            if close_after {
                break;
            }
            continue;
        }

        // Route: /lying-range/<size> (HEAD advertises Accept-Ranges: bytes, GET always returns 200 OK)
        if let Some(size_str) = req.path.strip_prefix("/lying-range/") {
            let size = size_str.parse::<u64>().unwrap_or(1024 * 1024);
            let seed = 0x2468_ACE0_1357_9BDF;
            let header = format!(
                "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {size}\r\nETag: \"lying-{size}\"\r\nContent-Disposition: attachment; filename=\"lying_{size}.bin\"\r\n\r\n"
            );
            if write_half.write_all(header.as_bytes()).await.is_err() {
                break;
            }
            if req.method != "HEAD"
                && stream_payload(&mut write_half, seed, 0, size, None)
                    .await
                    .is_err()
            {
                break;
            }
            if close_after {
                break;
            }
            continue;
        }

        // Route: /bad-content-range/<size> (returns 206 with mismatched Content-Range start)
        if let Some(size_str) = req.path.strip_prefix("/bad-content-range/") {
            let size = size_str.parse::<u64>().unwrap_or(1024 * 1024);
            let seed = 0xABCD_1234_EF56_7890;
            if req.method == "HEAD" {
                let header = format!(
                    "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {size}\r\nETag: \"bad-cr-{size}\"\r\n\r\n"
                );
                if write_half.write_all(header.as_bytes()).await.is_err() {
                    break;
                }
                continue;
            }
            let (start, end) = parse_range(&req, size).unwrap_or((0, size.saturating_sub(1)));
            let len = end - start + 1;
            // Deliberately lie about the start byte (shift by 4096 when possible)
            let wrong_start = if start == 0 { 4096.min(end) } else { 0 };
            let wrong_end = wrong_start.saturating_add(len.saturating_sub(1)).min(size - 1);
            let header = format!(
                "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Length: {len}\r\nContent-Range: bytes {wrong_start}-{wrong_end}/{size}\r\nETag: \"bad-cr-{size}\"\r\n\r\n"
            );
            if write_half.write_all(header.as_bytes()).await.is_err() {
                break;
            }
            let _ = stream_payload(&mut write_half, seed, wrong_start, len, None).await;
            break;
        }

        // Route: /unknown-size/<size> (omits Content-Length; responds 206 bytes 0-0/* to Range: bytes=0-0 probe
        // so `probe.resumable == true` while `probe.total_bytes == None`, and streams full body on normal GET)
        if let Some(size_str) = req.path.strip_prefix("/unknown-size/") {
            let size = size_str.parse::<u64>().unwrap_or(512 * 1024);
            let seed = 0xFACE_B00C_1234_5678;
            if req.method == "GET"
                && req
                    .headers
                    .get("range")
                    .is_some_and(|r| r.trim() == "bytes=0-0")
            {
                let mut one_byte = [0u8; 1];
                fill_deterministic(seed, 0, &mut one_byte);
                let header = "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes 0-0/*\r\nContent-Length: 1\r\nConnection: close\r\n\r\n";
                if write_half.write_all(header.as_bytes()).await.is_ok() {
                    let _ = write_half.write_all(&one_byte).await;
                }
                break;
            }
            let header = "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n";
            if write_half.write_all(header.as_bytes()).await.is_err() {
                break;
            }
            if req.method != "HEAD" {
                let _ = stream_payload(&mut write_half, seed, 0, size, None).await;
            }
            break;
        }

        // Default Route: /range/<size>
        if let Some(size_str) = req.path.strip_prefix("/range/") {
            let size = size_str.parse::<u64>().unwrap_or(4 * 1024 * 1024);
            let seed = 0xDEAD_BEEF_1337_C0DE;
            if !serve_ranged(
                &req,
                &mut write_half,
                &stats,
                size,
                seed,
                &format!("\"range-{size}\""),
                "Wed, 21 Oct 2025 07:28:00 GMT",
                Some(format!("attachment; filename=\"payload_{size}.bin\"")),
                None,
                None,
            )
            .await
            {
                break;
            }
            if close_after {
                break;
            }
            continue;
        }

        let _ = write_half
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
            .await;
        if close_after {
            break;
        }
    }
}

fn parse_range(req: &ParsedRequest, total_size: u64) -> Option<(u64, u64)> {
    let raw = req.headers.get("range")?;
    let bytes_spec = raw.strip_prefix("bytes=")?;
    let (s_str, e_str) = bytes_spec.split_once('-')?;
    let start = s_str.parse::<u64>().ok()?;
    let end = if e_str.is_empty() {
        total_size.checked_sub(1)?
    } else {
        e_str.parse::<u64>().ok()?.min(total_size.saturating_sub(1))
    };
    if start > end || start >= total_size {
        return None;
    }
    Some((start, end))
}

#[allow(clippy::too_many_arguments)]
async fn serve_ranged(
    req: &ParsedRequest,
    write_half: &mut tokio::net::tcp::OwnedWriteHalf,
    stats: &ServerStats,
    size: u64,
    seed: u64,
    etag: &str,
    last_modified: &str,
    content_disposition: Option<String>,
    throttle_bps: Option<u64>,
    drop_after_bytes: Option<u64>,
) -> bool {
    let cd_header = content_disposition
        .map(|cd| format!("Content-Disposition: {cd}\r\n"))
        .unwrap_or_default();

    let if_range_mismatch = req
        .headers
        .get("if-range")
        .is_some_and(|ir| ir != etag && ir != last_modified);

    if let (Some((start, end)), false) = (parse_range(req, size), if_range_mismatch) {
        let len = end - start + 1;
        if req.method == "GET" && !(start == 0 && end == 0) {
            stats.total_range_requests.fetch_add(1, Ordering::Relaxed);
            if let Ok(mut starts) = stats.recorded_range_starts.lock() {
                starts.push(start);
            }
        }
        let header = format!(
            "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Length: {len}\r\nContent-Range: bytes {start}-{end}/{size}\r\nETag: {etag}\r\nLast-Modified: {last_modified}\r\n{cd_header}\r\n"
        );
        if write_half.write_all(header.as_bytes()).await.is_err() {
            return false;
        }
        if req.method == "HEAD" {
            return true;
        }
        let stream_len = drop_after_bytes.map(|d| d.min(len)).unwrap_or(len);
        if stream_payload(write_half, seed, start, stream_len, throttle_bps)
            .await
            .is_err()
        {
            return false;
        }
        if drop_after_bytes.is_some() {
            // Force immediate TCP drop mid-transfer.
            return false;
        }
        true
    } else {
        let header = format!(
            "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {size}\r\nETag: {etag}\r\nLast-Modified: {last_modified}\r\n{cd_header}\r\n"
        );
        if write_half.write_all(header.as_bytes()).await.is_err() {
            return false;
        }
        if req.method == "HEAD" {
            return true;
        }
        stream_payload(write_half, seed, 0, size, throttle_bps)
            .await
            .is_ok()
    }
}

async fn stream_payload(
    write_half: &mut tokio::net::tcp::OwnedWriteHalf,
    seed: u64,
    start: u64,
    len: u64,
    throttle_bps: Option<u64>,
) -> std::io::Result<()> {
    let chunk_cap = if throttle_bps.is_some() { 16 * 1024 } else { 64 * 1024 };
    let mut buf = vec![0u8; chunk_cap];
    let mut written = 0u64;

    while written < len {
        let n = ((len - written) as usize).min(buf.len());
        fill_deterministic(seed, start + written, &mut buf[..n]);
        write_half.write_all(&buf[..n]).await?;
        written += n as u64;

        if let Some(bps) = throttle_bps {
            let sleep_secs = n as f64 / bps as f64;
            tokio::time::sleep(Duration::from_secs_f64(sleep_secs)).await;
        }
    }
    Ok(())
}

/// Real X.509 v3 P-256 Root CA (`CA=TRUE`) + End-Entity Leaf server certificate
/// (`CA=FALSE`, valid 2020-2049, SAN=`DNS:localhost, IP:127.0.0.1`, EKU=`serverAuth`)
/// and matching RFC 5915 SEC1 private key for mock FTPS and HTTPS proxy servers.
#[allow(dead_code)]
pub fn test_tls_server_config_and_ca_der() -> (Arc<rustls::ServerConfig>, Vec<u8>) {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as B64;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivateSec1KeyDer};

    const CA_B64: &str = "MIIBUDCB96ADAgECAghDPQfv4xp6XzAKBggqhkjOPQQDAjAcMRowGAYDVQQDExFaaW5nIFRlc3QgUm9vdCBDQTAeFw0yMDAxMDEwMDAwMDBaFw00OTEyMzEyMzU5NTlaMBwxGjAYBgNVBAMTEVppbmcgVGVzdCBSb290IENBMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEG72GIlVm/09O5VWF5/Vst1LlFK8BgNgeuFU4LryRj5/4W5mb/8uq/qnfbd4l49O1mJbzCh8M7XIv++zP9ASYQqMjMCEwDwYDVR0TAQH/BAUwAwEB/zAOBgNVHQ8BAf8EBAMCAQYwCgYIKoZIzj0EAwIDSAAwRQIgd+BCFydGSZM7/TgmNqtZPQ8qVf9isSVhopwf5/ORSfkCIQCuAFwDbdo2rf5xfkxOonbXzMPU9BQbuqrIXll+0QfI0w==";
    const LEAF_B64: &str = "MIIBdzCCAR2gAwIBAgIIAQIDBAUGBwgwCgYIKoZIzj0EAwIwHDEaMBgGA1UEAxMRWmluZyBUZXN0IFJvb3QgQ0EwHhcNMjAwMTAxMDAwMDAwWhcNNDkxMjMxMjM1OTU5WjAUMRIwEAYDVQQDEwlsb2NhbGhvc3QwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAASj83oHZopmr+qHlVdllFsy1QmDZt3jiQ6RH3acbCQW9woEJiX9ejG+VulRPlhb0MKP1vra6iRfX5GSlgMCp3aro1EwTzAMBgNVHRMBAf8EAjAAMA4GA1UdDwEB/wQEAwIHgDATBgNVHSUEDDAKBggrBgEFBQcDATAaBgNVHREEEzARgglsb2NhbGhvc3SHBH8AAAEwCgYIKoZIzj0EAwIDSAAwRQIgCla6heRe6bpf8KbFuKBm7OdE4rPU6P+VuBZODvaNekQCIQD8OLczc/XrvacgfF39o7sztzBbw5gNqMaDdW7Ji0Zozg==";
    const LEAF_KEY_B64: &str = "MHcCAQEEIM2N1RyBTxiRJLwP4uiPtgBcZXuNRI3TfdoTIZko9pKooAoGCCqGSM49AwEHoUQDQgAEo/N6B2aKZq/qh5VXZZRbMtUJg2bd44kOkR92nGwkFvcKBCYl/XoxvlbpUT5YW9DCj9b62uokX1+RkpYDAqd2qw==";

    let ca_der = B64.decode(CA_B64).expect("decode test CA cert");
    let leaf_der = B64.decode(LEAF_B64).expect("decode test leaf cert");
    let key_der = B64.decode(LEAF_KEY_B64).expect("decode test leaf key");

    let cfg = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![
                CertificateDer::from(leaf_der),
                CertificateDer::from(ca_der.clone()),
            ],
            PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(key_der)),
        )
        .expect("build rustls ServerConfig");

    (Arc::new(cfg), ca_der)
}

/// Compiles a tiny real native non-shell Windows `.exe` mock antivirus scanner once per test
/// binary (no `.bat`/`.cmd`/`cmd.exe` shell wrapper).
///
/// Supported flags:
/// - `--exit-code <i32>` : exit with this status code (0 = clean, 1 = scan error, 2 = threat)
/// - `--echo <text>`     : print `<text>` to stdout
/// - `--record <path>`   : write the received `--file` path verbatim to `<path>`
/// - `--file <path>`     : verify `<path>` exists on disk (fails with exit code 99 if missing)
#[allow(dead_code)]
pub fn compile_mock_av_exe() -> std::path::PathBuf {
    use std::path::PathBuf;
    use std::sync::OnceLock;

    static MOCK_AV_BIN: OnceLock<PathBuf> = OnceLock::new();
    MOCK_AV_BIN
        .get_or_init(|| {
            let pid = std::process::id();
            let src_path = std::env::temp_dir().join(format!("zing_mock_av_{pid}.rs"));
            let exe_path = std::env::temp_dir().join(format!("zing_mock_av_{pid}.exe"));

            let src = r#"
use std::path::Path;

fn main() {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let mut exit_code: i32 = 0;
    let mut echo_msg: Option<String> = None;
    let mut record_path: Option<std::ffi::OsString> = None;
    let mut target_file: Option<std::ffi::OsString> = None;

    let mut i = 0;
    while i < args.len() {
        let s = args[i].to_string_lossy();
        match s.as_ref() {
            "--exit-code" if i + 1 < args.len() => {
                exit_code = args[i + 1].to_string_lossy().parse::<i32>().unwrap_or(1);
                i += 2;
            }
            "--echo" if i + 1 < args.len() => {
                echo_msg = Some(args[i + 1].to_string_lossy().into_owned());
                i += 2;
            }
            "--record" if i + 1 < args.len() => {
                record_path = Some(args[i + 1].clone());
                i += 2;
            }
            "--file" if i + 1 < args.len() => {
                target_file = Some(args[i + 1].clone());
                i += 2;
            }
            _ => {
                i += 1;
            }
        }
    }

    let Some(file_arg) = target_file else {
        eprintln!("missing --file argument");
        std::process::exit(98);
    };

    if !Path::new(&file_arg).is_file() {
        eprintln!("target file does not exist: {}", file_arg.to_string_lossy());
        std::process::exit(99);
    }

    if let Some(rec) = record_path {
        let _ = std::fs::write(Path::new(&rec), file_arg.to_string_lossy().as_bytes());
    }
    if let Some(msg) = echo_msg {
        println!("{msg}");
    }
    std::process::exit(exit_code);
}
"#;
            std::fs::write(&src_path, src).expect("write mock av source");
            let status = std::process::Command::new("rustc")
                .arg("--edition=2021")
                .arg("-o")
                .arg(&exe_path)
                .arg(&src_path)
                .status()
                .expect("invoke rustc for mock av");
            assert!(status.success(), "rustc failed compiling mock AV binary");
            let _ = std::fs::remove_file(&src_path);
            exe_path
        })
        .clone()
}
