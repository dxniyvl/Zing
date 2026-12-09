use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use rustls::pki_types::{CertificateDer, ServerName};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use url::Url;
use uuid::Uuid;
use zing_ipc::{FtpMode, ProbeResult, ProxyConfig, ProxyKind, redact_url_userinfo, sanitize_error_text};

use crate::engine::segment::{ActiveSegment, SegmentPool};
use crate::engine::telemetry::ActiveTelemetry;
use crate::error::CoreError;
use crate::limiter::HierarchicalLimiter;
use crate::net::auth::{lookup_proxy_credentials, lookup_site_credentials};
use crate::net::probe::{infer_category, percent_decode, resolve_filename};
use crate::net::proxy::{
    detect_windows_system_proxy_rules, should_bypass_proxy_host, validate_proxy_host,
};
use crate::storage::db::StateDb;
use crate::storage::file::write_all_at;
use crate::storage::vault::CredentialVault;

const FTP_BUF_BYTES: usize = 64 * 1024;
const DEFAULT_FTP_IO_TIMEOUT: Duration = Duration::from_secs(30);
const QUIT_TIMEOUT: Duration = Duration::from_secs(2);

fn configure_ftp_tcp_socket(tcp: &TcpStream) {
    let _ = tcp.set_nodelay(true);
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(30))
        .with_interval(Duration::from_secs(10));
    let _ = socket2::SockRef::from(tcp).set_tcp_keepalive(&keepalive);
}

/// Controls whether `ftps://` uses Implicit TLS (TLS immediately on connect) or Explicit TLS
/// (`AUTH TLS` upgrade after 220 greeting).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FtpTlsMode {
    /// Implicit FTPS on port 990, Explicit FTPS (`AUTH TLS`) on all other ports.
    #[default]
    Auto,
    Explicit,
    Implicit,
}

/// Optional configuration for FTP/FTPS sessions (timeouts, TLS mode, proxy, extra CA roots).
#[derive(Debug, Clone)]
pub struct FtpOptions {
    pub tls_mode: FtpTlsMode,
    pub io_timeout: Duration,
    pub proxy: Option<ProxyConfig>,
    pub extra_ca_der: Vec<Vec<u8>>,
}

impl Default for FtpOptions {
    fn default() -> Self {
        Self {
            tls_mode: FtpTlsMode::Auto,
            io_timeout: DEFAULT_FTP_IO_TIMEOUT,
            proxy: None,
            extra_ca_der: Vec::new(),
        }
    }
}

/// Rejects CR, LF, or NUL bytes to prevent FTP command / CRLF injection.
pub fn validate_ftp_arg(arg: &str, context: &str) -> Result<(), CoreError> {
    if arg.contains('\r') || arg.contains('\n') || arg.contains('\0') {
        return Err(CoreError::Ftp(format!(
            "invalid FTP {context}: contains forbidden CR/LF/NUL control characters"
        )));
    }
    Ok(())
}

/// Decodes and validates an FTP remote path from a `Url`, preventing CRLF injection.
pub fn decode_and_validate_ftp_path(url: &Url) -> Result<String, CoreError> {
    let decoded = percent_decode(url.path());
    validate_ftp_arg(&decoded, "path")?;
    Ok(decoded)
}

async fn run_cancellable_io<T, F>(
    cancel: &CancellationToken,
    timeout: Duration,
    label: &str,
    fut: F,
) -> Result<T, CoreError>
where
    F: std::future::Future<Output = std::io::Result<T>>,
{
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(CoreError::Cancelled),
        res = tokio::time::timeout(timeout, fut) => match res {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(e)) => Err(CoreError::Network(sanitize_error_text(&format!("{label}: {e}")))),
            Err(_) => Err(CoreError::Network(format!(
                "{label}: timed out after {}ms",
                timeout.as_millis()
            ))),
        }
    }
}

/// Abstraction over plaintext TCP or TLS-wrapped FTP control/data streams.
enum MaybeTlsStream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for MaybeTlsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for MaybeTlsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

/// Resolves whether FTP should use a proxy or connect directly.
/// Never silently bypasses a configured unsupported proxy scheme.
fn resolve_ftp_proxy(
    proxy: Option<&ProxyConfig>,
    target_host: &str,
    scheme: &str,
) -> Result<Option<ProxyConfig>, CoreError> {
    let resolved = match proxy {
        None => return Ok(None),
        Some(cfg) if cfg.kind == ProxyKind::None => return Ok(None),
        Some(cfg) if cfg.kind == ProxyKind::System => {
            let Some(rules) = detect_windows_system_proxy_rules() else {
                return Ok(None);
            };
            if should_bypass_proxy_host(Some(target_host), rules.bypass_local, &rules.no_proxy) {
                return Ok(None);
            }
            match rules.proxy_for_scheme(scheme) {
                Some(p) => p.clone(),
                None => return Ok(None),
            }
        }
        Some(cfg) => {
            if should_bypass_proxy_host(Some(target_host), false, &cfg.no_proxy) {
                return Ok(None);
            }
            cfg.clone()
        }
    };

    match resolved.kind {
        ProxyKind::None | ProxyKind::System => Ok(None),
        ProxyKind::Socks5 => {
            if resolved.port == 0 {
                return Err(CoreError::Proxy("SOCKS5 proxy port must be non-zero".to_string()));
            }
            let _ = validate_proxy_host(&resolved.host)?;
            Ok(Some(resolved))
        }
        other => Err(CoreError::Proxy(format!(
            "proxy scheme '{other:?}' is not supported for FTP/FTPS transfers (refusing to bypass proxy; configure SOCKS5 or direct/no_proxy)"
        ))),
    }
}

fn strip_ipv6_brackets(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
}

/// Opens a TCP connection either directly or via a SOCKS5 tunnel (RFC 1928 + RFC 1929 auth),
/// enforcing both `cancel` and `timeout`.
async fn connect_tcp_maybe_via_socks5(
    target_host: &str,
    target_port: u16,
    socks5_proxy: Option<&ProxyConfig>,
    vault: Option<&CredentialVault>,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<TcpStream, CoreError> {
    let target_host = strip_ipv6_brackets(target_host);
    let Some(proxy_cfg) = socks5_proxy else {
        let tcp = run_cancellable_io(
            cancel,
            timeout,
            "FTP TCP connect failed",
            TcpStream::connect((target_host, target_port)),
        )
        .await?;
        configure_ftp_tcp_socket(&tcp);
        return Ok(tcp);
    };

    let proxy_host = strip_ipv6_brackets(proxy_cfg.host.as_str());
    let mut stream = run_cancellable_io(
        cancel,
        timeout,
        "FTP SOCKS5 proxy connect failed",
        TcpStream::connect((proxy_host, proxy_cfg.port)),
    )
    .await?;
    configure_ftp_tcp_socket(&stream);

    let creds = lookup_proxy_credentials(Some(proxy_cfg), "ftp", None, vault);
    let greeting: &[u8] = if creds.is_some() {
        &[0x05, 0x02, 0x00, 0x02]
    } else {
        &[0x05, 0x01, 0x00]
    };
    run_cancellable_io(
        cancel,
        timeout,
        "SOCKS5 greeting write failed",
        stream.write_all(greeting),
    )
    .await?;

    let mut method_resp = [0u8; 2];
    run_cancellable_io(
        cancel,
        timeout,
        "SOCKS5 greeting read failed",
        stream.read_exact(&mut method_resp),
    )
    .await?;
    if method_resp[0] != 0x05 {
        return Err(CoreError::Proxy("SOCKS5 proxy returned invalid version".to_string()));
    }

    match method_resp[1] {
        0x00 => {}
        0x02 => {
            let Some((user, pass)) = creds else {
                return Err(CoreError::Proxy(
                    "SOCKS5 proxy requires authentication but no credentials were provided"
                        .to_string(),
                ));
            };
            let u_bytes = user.as_bytes();
            let p_bytes = pass.as_bytes();
            if u_bytes.len() > 255 || p_bytes.len() > 255 {
                return Err(CoreError::Proxy(
                    "SOCKS5 credentials exceed 255-byte RFC 1929 limit".to_string(),
                ));
            }
            let mut auth_buf = Vec::with_capacity(3 + u_bytes.len() + p_bytes.len());
            auth_buf.push(0x01);
            auth_buf.push(u_bytes.len() as u8);
            auth_buf.extend_from_slice(u_bytes);
            auth_buf.push(p_bytes.len() as u8);
            auth_buf.extend_from_slice(p_bytes);
            run_cancellable_io(
                cancel,
                timeout,
                "SOCKS5 auth write failed",
                stream.write_all(&auth_buf),
            )
            .await?;

            let mut auth_resp = [0u8; 2];
            run_cancellable_io(
                cancel,
                timeout,
                "SOCKS5 auth read failed",
                stream.read_exact(&mut auth_resp),
            )
            .await?;
            if auth_resp[1] != 0x00 {
                return Err(CoreError::HttpStatus {
                    status: 407,
                    message: "SOCKS5 proxy authentication rejected".to_string(),
                });
            }
        }
        other => {
            return Err(CoreError::Proxy(format!(
                "SOCKS5 proxy rejected authentication methods (code 0x{other:02X})"
            )));
        }
    }

    // Build SOCKS5 CONNECT request
    let mut req = Vec::with_capacity(6 + target_host.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00]);
    if let Ok(v4) = target_host.parse::<Ipv4Addr>() {
        req.push(0x01);
        req.extend_from_slice(&v4.octets());
    } else if let Ok(v6) = target_host.trim_matches(['[', ']']).parse::<Ipv6Addr>() {
        req.push(0x04);
        req.extend_from_slice(&v6.octets());
    } else {
        let host_bytes = target_host.as_bytes();
        if host_bytes.len() > 255 {
            return Err(CoreError::Proxy("FTP target hostname too long for SOCKS5".to_string()));
        }
        req.push(0x03);
        req.push(host_bytes.len() as u8);
        req.extend_from_slice(host_bytes);
    }
    req.extend_from_slice(&target_port.to_be_bytes());

    run_cancellable_io(
        cancel,
        timeout,
        "SOCKS5 CONNECT write failed",
        stream.write_all(&req),
    )
    .await?;

    let mut hdr = [0u8; 4];
    run_cancellable_io(
        cancel,
        timeout,
        "SOCKS5 CONNECT response read failed",
        stream.read_exact(&mut hdr),
    )
    .await?;
    if hdr[0] != 0x05 || hdr[1] != 0x00 {
        return Err(CoreError::Proxy(format!(
            "SOCKS5 CONNECT to {target_host}:{target_port} failed (reply 0x{:02X})",
            hdr[1]
        )));
    }

    let addr_tail_len = match hdr[3] {
        0x01 => 4 + 2,
        0x04 => 16 + 2,
        0x03 => {
            let mut l = [0u8; 1];
            run_cancellable_io(
                cancel,
                timeout,
                "SOCKS5 CONNECT domain length read failed",
                stream.read_exact(&mut l),
            )
            .await?;
            l[0] as usize + 2
        }
        _ => {
            return Err(CoreError::Proxy(
                "SOCKS5 CONNECT returned invalid address type".to_string(),
            ));
        }
    };
    let mut discard = vec![0u8; addr_tail_len];
    run_cancellable_io(
        cancel,
        timeout,
        "SOCKS5 CONNECT bind address read failed",
        stream.read_exact(&mut discard),
    )
    .await?;

    Ok(stream)
}

pub struct FtpSession {
    reader: BufReader<MaybeTlsStream>,
    peer_ip: IpAddr,
    local_ip: IpAddr,
    host: String,
    use_tls_data: bool,
    tls_connector: Option<TlsConnector>,
    io_timeout: Duration,
    socks5_proxy: Option<ProxyConfig>,
}

impl FtpSession {
    async fn connect(
        url: &Url,
        vault: Option<&CredentialVault>,
        opts: &FtpOptions,
        cancel: &CancellationToken,
    ) -> Result<Self, CoreError> {
        let is_ftps = url.scheme().eq_ignore_ascii_case("ftps");
        let host = url
            .host_str()
            .map(strip_ipv6_brackets)
            .ok_or_else(|| CoreError::InvalidUrl("FTP URL missing host".to_string()))?
            .to_string();
        let default_port = if is_ftps { 990 } else { 21 };
        let port = url.port().unwrap_or(default_port);

        let socks5_proxy = resolve_ftp_proxy(opts.proxy.as_ref(), &host, url.scheme())?;

        let tcp = connect_tcp_maybe_via_socks5(
            &host,
            port,
            socks5_proxy.as_ref(),
            vault,
            opts.io_timeout,
            cancel,
        )
        .await?;
        let peer_ip = tcp.peer_addr()?.ip();
        let local_ip = tcp.local_addr()?.ip();

        let tls_connector = if is_ftps {
            Some(build_tls_connector_with_roots(&opts.extra_ca_der)?)
        } else {
            None
        };

        let implicit_tls = is_ftps
            && match opts.tls_mode {
                FtpTlsMode::Auto => port == 990,
                FtpTlsMode::Implicit => true,
                FtpTlsMode::Explicit => false,
            };

        let stream = if implicit_tls {
            let connector = tls_connector
                .as_ref()
                .ok_or_else(|| CoreError::Ftp("missing TLS connector".to_string()))?;
            let server_name = ServerName::try_from(host.clone())
                .map_err(|e| CoreError::Ftp(format!("invalid TLS server name: {e}")))?;
            let tls = run_cancellable_io(
                cancel,
                opts.io_timeout,
                "FTPS implicit TLS handshake failed",
                connector.connect(server_name, tcp),
            )
            .await?;
            MaybeTlsStream::Tls(Box::new(tls))
        } else {
            MaybeTlsStream::Plain(tcp)
        };

        let mut session = Self {
            reader: BufReader::new(stream),
            peer_ip,
            local_ip,
            host: host.clone(),
            use_tls_data: false,
            tls_connector,
            io_timeout: opts.io_timeout,
            socks5_proxy,
        };

        // Read 220 server greeting
        let (code, msg) = session.read_reply(cancel).await?;
        if code != 220 {
            return Err(CoreError::Ftp(format!(
                "unexpected FTP greeting {code}: {msg}"
            )));
        }

        // Explicit FTPS: upgrade control channel via AUTH TLS
        if is_ftps && !implicit_tls {
            let (auth_code, auth_msg) = session.cmd("AUTH TLS", cancel).await?;
            if auth_code != 234 {
                return Err(CoreError::Ftp(format!(
                    "FTPS AUTH TLS rejected ({auth_code}): {auth_msg}"
                )));
            }
            let plain_tcp = match session.reader.into_inner() {
                MaybeTlsStream::Plain(s) => s,
                MaybeTlsStream::Tls(_) => {
                    return Err(CoreError::Ftp("already in TLS state".to_string()));
                }
            };
            let connector = session
                .tls_connector
                .as_ref()
                .ok_or_else(|| CoreError::Ftp("missing TLS connector".to_string()))?;
            let server_name = ServerName::try_from(host.clone())
                .map_err(|e| CoreError::Ftp(format!("invalid TLS server name: {e}")))?;
            let tls = run_cancellable_io(
                cancel,
                session.io_timeout,
                "FTPS explicit TLS handshake failed",
                connector.connect(server_name, plain_tcp),
            )
            .await?;
            session.reader = BufReader::new(MaybeTlsStream::Tls(Box::new(tls)));
        }

        // Send `PBSZ 0` and `PROT P` for BOTH explicit AND implicit FTPS (RFC 4217).
        if is_ftps {
            let (pbsz_code, pbsz_msg) = session.cmd("PBSZ 0", cancel).await?;
            if pbsz_code != 200 {
                return Err(CoreError::Ftp(format!(
                    "FTPS PBSZ 0 failed ({pbsz_code}): {pbsz_msg}"
                )));
            }
            let (prot_code, prot_msg) = session.cmd("PROT P", cancel).await?;
            if prot_code != 200 {
                return Err(CoreError::Ftp(format!(
                    "FTPS PROT P failed ({prot_code}): {prot_msg}"
                )));
            }
            session.use_tls_data = true;
        }

        // Login via URL userinfo -> CredentialVault -> anonymous
        let (user, pass) = match lookup_site_credentials(url, None, vault) {
            Some((u, p, _)) => (u, p),
            None => ("anonymous".to_string(), "zing@localhost".to_string()),
        };
        validate_ftp_arg(&user, "username")?;
        validate_ftp_arg(&pass, "password")?;

        let (u_code, u_msg) = session.cmd(&format!("USER {user}"), cancel).await?;
        if u_code == 331 {
            let (p_code, p_msg) = session.cmd(&format!("PASS {pass}"), cancel).await?;
            if p_code != 230 {
                return Err(CoreError::HttpStatus {
                    status: 401,
                    message: format!("FTP login failed ({p_code}): {p_msg}"),
                });
            }
        } else if u_code != 230 {
            return Err(CoreError::HttpStatus {
                status: 401,
                message: format!("FTP USER rejected ({u_code}): {u_msg}"),
            });
        }

        // Switch to binary mode (`TYPE I`)
        let (t_code, t_msg) = session.cmd("TYPE I", cancel).await?;
        if t_code != 200 {
            return Err(CoreError::Ftp(format!(
                "FTP TYPE I failed ({t_code}): {t_msg}"
            )));
        }

        Ok(session)
    }

    async fn send_raw(&mut self, line: &str, cancel: &CancellationToken) -> Result<(), CoreError> {
        validate_ftp_arg(line, "command")?;
        let cmd_bytes = format!("{line}\r\n");
        let timeout = self.io_timeout;
        run_cancellable_io(
            cancel,
            timeout,
            "FTP control write failed",
            self.reader.get_mut().write_all(cmd_bytes.as_bytes()),
        )
        .await?;
        run_cancellable_io(
            cancel,
            timeout,
            "FTP control flush failed",
            self.reader.get_mut().flush(),
        )
        .await?;
        Ok(())
    }

    async fn read_bounded_line(
        &mut self,
        max_bytes: usize,
        cancel: &CancellationToken,
        context: &str,
    ) -> Result<Option<String>, CoreError> {
        let mut buf = Vec::new();
        let timeout = self.io_timeout;
        let read_fut = async {
            let mut limited = (&mut self.reader).take((max_bytes + 1) as u64);
            limited.read_until(b'\n', &mut buf).await
        };
        let n = run_cancellable_io(cancel, timeout, context, read_fut).await?;
        if n == 0 {
            return Ok(None);
        }
        if buf.len() > max_bytes {
            return Err(CoreError::Ftp(
                "FTP control reply exceeded 64 KiB safety limit".to_string(),
            ));
        }
        let line = String::from_utf8(buf).map_err(|_| {
            CoreError::Ftp("FTP control reply contained invalid UTF-8".to_string())
        })?;
        Ok(Some(line))
    }

    async fn read_reply(&mut self, cancel: &CancellationToken) -> Result<(u16, String), CoreError> {
        const MAX_FTP_REPLY_BYTES: usize = 64 * 1024;
        const MAX_FTP_REPLY_LINES: usize = 512;

        let Some(first_line) = self
            .read_bounded_line(MAX_FTP_REPLY_BYTES, cancel, "FTP control read failed")
            .await?
        else {
            return Err(CoreError::Network("FTP control channel closed".to_string()));
        };
        let trimmed = first_line.trim_end_matches(['\r', '\n']);
        let Some(code_str) = trimmed.get(..3) else {
            return Err(CoreError::Ftp(format!("malformed FTP reply: {trimmed}")));
        };
        let code = code_str
            .parse::<u16>()
            .map_err(|_| CoreError::Ftp(format!("invalid FTP status code: {trimmed}")))?;

        let rest = trimmed.get(3..).unwrap_or("");
        let mut body = rest.trim_start_matches([' ', '-']).to_string();
        // Multi-line FTP reply continues until `<code> <text>`
        if trimmed.as_bytes().get(3) == Some(&b'-') {
            let end_prefix = format!("{code} ");
            let mut line_count = 1usize;
            loop {
                line_count += 1;
                if line_count > MAX_FTP_REPLY_LINES {
                    return Err(CoreError::Ftp(
                        "FTP multi-line reply exceeded 512-line safety limit".to_string(),
                    ));
                }
                let remaining = MAX_FTP_REPLY_BYTES.saturating_sub(body.len());
                if remaining == 0 {
                    return Err(CoreError::Ftp(
                        "FTP multi-line reply exceeded 64 KiB safety limit".to_string(),
                    ));
                }
                let Some(line) = self
                    .read_bounded_line(remaining, cancel, "FTP multi-line reply read failed")
                    .await?
                else {
                    break;
                };
                if body.len().saturating_add(line.len()) > MAX_FTP_REPLY_BYTES {
                    return Err(CoreError::Ftp(
                        "FTP multi-line reply exceeded 64 KiB safety limit".to_string(),
                    ));
                }
                let t = line.trim_end_matches(['\r', '\n']);
                body.push('\n');
                body.push_str(t);
                if t.starts_with(&end_prefix) {
                    break;
                }
            }
        }
        Ok((code, body))
    }

    async fn cmd(
        &mut self,
        command: &str,
        cancel: &CancellationToken,
    ) -> Result<(u16, String), CoreError> {
        self.send_raw(command, cancel).await?;
        self.read_reply(cancel).await
    }

    async fn open_data_channel(
        &mut self,
        mode: FtpMode,
        vault: Option<&CredentialVault>,
        cancel: &CancellationToken,
    ) -> Result<DataChannelOpener, CoreError> {
        match mode {
            FtpMode::Passive => {
                // Prefer EPSV (RFC 2428), fallback to PASV (RFC 959)
                let (code, msg) = self.cmd("EPSV", cancel).await?;
                let (data_host, data_port) = if code == 229 {
                    let port = parse_epsv_port(&msg).ok_or_else(|| {
                        CoreError::Ftp(format!("failed to parse EPSV port from: {msg}"))
                    })?;
                    let target_host = if self.socks5_proxy.is_some() {
                        self.host.clone()
                    } else {
                        self.peer_ip.to_string()
                    };
                    (target_host, port)
                } else {
                    let (p_code, p_msg) = self.cmd("PASV", cancel).await?;
                    if p_code != 227 {
                        return Err(CoreError::Ftp(format!(
                            "PASV failed ({p_code}): {p_msg}"
                        )));
                    }
                    let addr = parse_pasv_addr(&p_msg).ok_or_else(|| {
                        CoreError::Ftp(format!("failed to parse PASV address from: {p_msg}"))
                    })?;
                    // Ignore the server-supplied PASV IP to prevent SSRF to loopback/LAN/metadata
                    // hosts and to work cleanly with NATted FTP servers.
                    let target_host = if self.socks5_proxy.is_some() {
                        self.host.clone()
                    } else {
                        self.peer_ip.to_string()
                    };
                    (target_host, addr.port())
                };
                // Open the passive TCP connection before sending RETR/MLSD so servers that block
                // in `accept()` prior to emitting `150`/`125` never deadlock.
                let tcp = connect_tcp_maybe_via_socks5(
                    &data_host,
                    data_port,
                    self.socks5_proxy.as_ref(),
                    vault,
                    self.io_timeout,
                    cancel,
                )
                .await?;
                Ok(DataChannelOpener::Passive(tcp))
            }
            FtpMode::Active => {
                if self.socks5_proxy.is_some() {
                    return Err(CoreError::Proxy(
                        "FTP Active mode is not supported through a SOCKS5 proxy; use Passive mode"
                            .to_string(),
                    ));
                }
                let listener = run_cancellable_io(
                    cancel,
                    self.io_timeout,
                    "FTP active bind failed",
                    TcpListener::bind(SocketAddr::new(self.local_ip, 0)),
                )
                .await?;
                let bound = listener.local_addr()?;
                let cmd_str = match bound.ip() {
                    IpAddr::V4(v4) => {
                        let [a, b, c, d] = v4.octets();
                        let p1 = bound.port() >> 8;
                        let p2 = bound.port() & 0xFF;
                        format!("PORT {a},{b},{c},{d},{p1},{p2}")
                    }
                    IpAddr::V6(v6) => format!("EPRT |2|{v6}|{}|", bound.port()),
                };
                let (code, msg) = self.cmd(&cmd_str, cancel).await?;
                if code != 200 {
                    return Err(CoreError::Ftp(format!(
                        "FTP active {cmd_str} rejected ({code}): {msg}"
                    )));
                }
                Ok(DataChannelOpener::Active(listener))
            }
        }
    }

    async fn finalize_data_stream(
        &self,
        opener: DataChannelOpener,
        _vault: Option<&CredentialVault>,
        cancel: &CancellationToken,
    ) -> Result<MaybeTlsStream, CoreError> {
        let tcp = match opener {
            DataChannelOpener::Passive(stream) => stream,
            DataChannelOpener::Active(listener) => {
                let deadline = tokio::time::Instant::now() + self.io_timeout;
                loop {
                    let remaining = deadline
                        .checked_duration_since(tokio::time::Instant::now())
                        .ok_or_else(|| {
                            CoreError::Network(
                                "FTP active data accept timed out waiting for control peer"
                                    .to_string(),
                            )
                        })?;
                    let (stream, peer_addr) = run_cancellable_io(
                        cancel,
                        remaining,
                        "FTP active data accept failed",
                        listener.accept(),
                    )
                    .await?;
                    if peer_addr.ip() != self.peer_ip {
                        tracing::warn!(
                            expected = %self.peer_ip,
                            actual = %peer_addr.ip(),
                            "dropping unexpected FTP active data peer"
                        );
                        drop(stream);
                        continue;
                    }
                    configure_ftp_tcp_socket(&stream);
                    break stream;
                }
            }
        };

        if self.use_tls_data {
            let connector = self.tls_connector.as_ref().ok_or_else(|| {
                CoreError::Ftp("missing TLS connector for data channel".to_string())
            })?;
            let server_name = ServerName::try_from(self.host.clone())
                .map_err(|e| CoreError::Ftp(format!("invalid TLS server name: {e}")))?;
            let tls = run_cancellable_io(
                cancel,
                self.io_timeout,
                "FTPS data TLS handshake failed",
                connector.connect(server_name, tcp),
            )
            .await?;
            Ok(MaybeTlsStream::Tls(Box::new(tls)))
        } else {
            Ok(MaybeTlsStream::Plain(tcp))
        }
    }

    async fn probe_size_via_mlsd(
        &mut self,
        remote_path: &str,
        mode: FtpMode,
        vault: Option<&CredentialVault>,
        cancel: &CancellationToken,
    ) -> Result<Option<u64>, CoreError> {
        let (dir, target_name) = match remote_path.rsplit_once('/') {
            Some(("", name)) => ("/", name),
            Some((d, name)) => (d, name),
            None => (".", remote_path),
        };
        validate_ftp_arg(dir, "MLSD directory")?;
        let opener = self.open_data_channel(mode, vault, cancel).await?;
        let (code, _) = self.cmd(&format!("MLSD {dir}"), cancel).await?;
        if code != 150 && code != 125 {
            return Ok(None);
        }

        let mut data = self.finalize_data_stream(opener, vault, cancel).await?;
        let mut listing = String::new();
        const MAX_MLSD_BYTES: u64 = 4 * 1024 * 1024;
        run_cancellable_io(
            cancel,
            self.io_timeout,
            "FTP MLSD listing read failed",
            (&mut data).take(MAX_MLSD_BYTES).read_to_string(&mut listing),
        )
        .await?;
        drop(data);
        let _ = self.read_reply(cancel).await;

        Ok(parse_mlsd_file_size(&listing, target_name))
    }

    pub async fn quit(mut self) {
        let quit_cancel = CancellationToken::new();
        self.io_timeout = QUIT_TIMEOUT;
        let _ = self.cmd("QUIT", &quit_cancel).await;
    }
}

enum DataChannelOpener {
    Passive(TcpStream),
    Active(TcpListener),
}

/// Builds (or returns a cached) `rustls` TLS connector loading Windows/OS native root certificates
/// (`rustls-native-certs`), bundled `webpki-roots`, and any optional extra DER roots.
pub fn build_tls_connector_with_roots(extra_ca_der: &[Vec<u8>]) -> Result<TlsConnector, CoreError> {
    if extra_ca_der.is_empty() {
        static DEFAULT_TLS: std::sync::OnceLock<TlsConnector> = std::sync::OnceLock::new();
        let connector = DEFAULT_TLS.get_or_init(|| {
            let mut root_store = rustls::RootCertStore::empty();
            let native = rustls_native_certs::load_native_certs();
            for cert in native.certs {
                let _ = root_store.add(cert);
            }
            root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .expect("valid default rustls TLS protocol versions")
            .with_root_certificates(root_store)
            .with_no_client_auth();
            TlsConnector::from(Arc::new(cfg))
        });
        return Ok(connector.clone());
    }

    let mut root_store = rustls::RootCertStore::empty();

    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        let _ = root_store.add(cert);
    }

    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    for der in extra_ca_der {
        root_store
            .add(CertificateDer::from(der.clone()))
            .map_err(|e| CoreError::Ftp(format!("invalid extra CA certificate: {e}")))?;
    }

    let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| CoreError::Ftp(format!("invalid TLS protocol configuration: {e}")))?
    .with_root_certificates(root_store)
    .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(cfg)))
}

/// Probes an `ftp://` or `ftps://` URL using `SIZE` (with `MLSD` fallback) and `MDTM`.
pub async fn probe_ftp(
    url: &Url,
    mode: FtpMode,
    proxy: Option<&ProxyConfig>,
    vault: Option<&CredentialVault>,
) -> Result<ProbeResult, CoreError> {
    let opts = FtpOptions {
        proxy: proxy.cloned(),
        ..Default::default()
    };
    let cancel = CancellationToken::new();
    probe_ftp_with_options(url, mode, vault, &opts, &cancel).await
}

/// Probes an `ftp://` or `ftps://` URL and returns both `ProbeResult` and the authenticated,
/// keepalive-configured control session so the transfer can reuse it immediately.
pub async fn probe_ftp_with_session(
    url: &Url,
    mode: FtpMode,
    proxy: Option<&ProxyConfig>,
    vault: Option<&CredentialVault>,
    cancel: &CancellationToken,
) -> Result<(ProbeResult, Option<FtpSession>), CoreError> {
    let opts = FtpOptions {
        proxy: proxy.cloned(),
        ..Default::default()
    };
    probe_ftp_with_session_options(url, mode, vault, &opts, cancel).await
}

/// Full-options FTP/FTPS probe supporting custom timeouts, explicit/implicit FTPS mode,
/// proxy validation/tunneling, extra CA roots, and cancellation.
pub async fn probe_ftp_with_options(
    url: &Url,
    mode: FtpMode,
    vault: Option<&CredentialVault>,
    opts: &FtpOptions,
    cancel: &CancellationToken,
) -> Result<ProbeResult, CoreError> {
    let (probe, session) =
        probe_ftp_with_session_options(url, mode, vault, opts, cancel).await?;
    if let Some(sess) = session {
        sess.quit().await;
    }
    Ok(probe)
}

async fn probe_ftp_with_session_options(
    url: &Url,
    mode: FtpMode,
    vault: Option<&CredentialVault>,
    opts: &FtpOptions,
    cancel: &CancellationToken,
) -> Result<(ProbeResult, Option<FtpSession>), CoreError> {
    let remote_path = decode_and_validate_ftp_path(url)?;
    let mut session = FtpSession::connect(url, vault, opts, cancel).await?;

    let mut total_bytes = match session.cmd(&format!("SIZE {remote_path}"), cancel).await? {
        (213, msg) => msg.trim().parse::<u64>().ok(),
        (550, _) => None,
        _ => None,
    };

    if total_bytes.is_none() {
        total_bytes = session
            .probe_size_via_mlsd(&remote_path, mode, vault, cancel)
            .await?;
    }

    let last_modified = match session.cmd(&format!("MDTM {remote_path}"), cancel).await {
        Ok((213, msg)) => Some(msg.trim().to_string()),
        _ => None,
    };

    // Probe REST capability cleanly via `REST 0`.
    let resumable = matches!(session.cmd("REST 0", cancel).await, Ok((350, _)));

    let filename = resolve_filename(None, url);
    let category = infer_category(&filename, None);

    Ok((
        ProbeResult {
            final_url: redact_url_userinfo(url.as_str()),
            filename,
            total_bytes,
            resumable,
            etag: None,
            last_modified,
            content_type: None,
            category,
            disk_free_bytes: None,
            duplicate_of_id: None,
        },
        Some(session),
    ))
}

/// Optional periodic SQLite checkpoint hook for FTP/FTPS transfers.
pub struct FtpCheckpoint<'a> {
    pub db: &'a StateDb,
    pub download_id: Uuid,
    pub interval: Duration,
}

/// Downloads an `ftp://` or `ftps://` file starting at `resume_offset`,
/// sending `REST <offset>` immediately before `RETR` (after `EPSV`/`PASV`/`PORT`) per RFC 3659 §5.4,
/// writing positionally to `file`, applying `HierarchicalLimiter`, checkpointing periodically,
/// and guaranteeing `active_connections` resets to `0` on early cancellation or error.
#[allow(clippy::too_many_arguments)]
pub async fn download_ftp(
    url: &Url,
    mode: FtpMode,
    resume_offset: u64,
    proxy: Option<&ProxyConfig>,
    vault: Option<&CredentialVault>,
    file: Arc<std::fs::File>,
    limiter: &HierarchicalLimiter,
    telemetry: &Arc<ActiveTelemetry>,
    cancel: &CancellationToken,
    checkpoint: Option<FtpCheckpoint<'_>>,
) -> Result<u64, CoreError> {
    download_ftp_with_session(
        url,
        mode,
        resume_offset,
        proxy,
        vault,
        file,
        limiter,
        telemetry,
        cancel,
        checkpoint,
        None,
    )
    .await
}

/// Single-stream FTP/FTPS download optionally reusing an already-authenticated `FtpSession`
/// from the probe phase, with out-of-band background SQLite checkpointing.
#[allow(clippy::too_many_arguments)]
pub async fn download_ftp_with_session(
    url: &Url,
    mode: FtpMode,
    resume_offset: u64,
    proxy: Option<&ProxyConfig>,
    vault: Option<&CredentialVault>,
    file: Arc<std::fs::File>,
    limiter: &HierarchicalLimiter,
    telemetry: &Arc<ActiveTelemetry>,
    cancel: &CancellationToken,
    checkpoint: Option<FtpCheckpoint<'_>>,
    initial_session: Option<FtpSession>,
) -> Result<u64, CoreError> {
    let opts = FtpOptions {
        proxy: proxy.cloned(),
        ..Default::default()
    };
    download_ftp_with_options_and_session(
        url,
        mode,
        resume_offset,
        vault,
        file,
        limiter,
        telemetry,
        cancel,
        &opts,
        checkpoint,
        initial_session,
    )
    .await
}

/// Full-options FTP/FTPS download supporting custom timeouts, explicit/implicit FTPS mode,
/// proxy validation/tunneling, extra CA roots, and periodic SQLite checkpointing.
#[allow(clippy::too_many_arguments)]
pub async fn download_ftp_with_options(
    url: &Url,
    mode: FtpMode,
    resume_offset: u64,
    vault: Option<&CredentialVault>,
    file: Arc<std::fs::File>,
    limiter: &HierarchicalLimiter,
    telemetry: &Arc<ActiveTelemetry>,
    cancel: &CancellationToken,
    opts: &FtpOptions,
    checkpoint: Option<FtpCheckpoint<'_>>,
) -> Result<u64, CoreError> {
    download_ftp_with_options_and_session(
        url,
        mode,
        resume_offset,
        vault,
        file,
        limiter,
        telemetry,
        cancel,
        opts,
        checkpoint,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn download_ftp_with_options_and_session(
    url: &Url,
    mode: FtpMode,
    resume_offset: u64,
    vault: Option<&CredentialVault>,
    file: Arc<std::fs::File>,
    limiter: &HierarchicalLimiter,
    telemetry: &Arc<ActiveTelemetry>,
    cancel: &CancellationToken,
    opts: &FtpOptions,
    checkpoint: Option<FtpCheckpoint<'_>>,
    initial_session: Option<FtpSession>,
) -> Result<u64, CoreError> {
    struct ActiveConnGuard<'a>(&'a ActiveTelemetry);
    impl Drop for ActiveConnGuard<'_> {
        fn drop(&mut self) {
            self.0.active_connections.store(0, Ordering::Relaxed);
        }
    }

    let remote_path = decode_and_validate_ftp_path(url)?;
    let mut session = match initial_session {
        Some(s) => s,
        None => FtpSession::connect(url, vault, opts, cancel).await?,
    };

    let mut offset = resume_offset;

    // Open data channel FIRST (`EPSV`/`PASV`/`PORT`), then send `REST` immediately before `RETR`
    // per RFC 3659 §5.4.
    let opener = session.open_data_channel(mode, vault, cancel).await?;
    if offset > 0 {
        let (r_code, r_msg) = session.cmd(&format!("REST {offset}"), cancel).await?;
        if r_code != 350 {
            return Err(CoreError::Ftp(format!(
                "FTP server rejected REST {offset} ({r_code}): {r_msg}"
            )));
        }
    }

    let (retr_code, retr_msg) = session.cmd(&format!("RETR {remote_path}"), cancel).await?;
    if retr_code != 150 && retr_code != 125 {
        if retr_code == 550 {
            return Err(CoreError::HttpStatus {
                status: 404,
                message: format!("FTP file not found ({retr_code}): {retr_msg}"),
            });
        }
        return Err(CoreError::Ftp(format!(
            "FTP RETR failed ({retr_code}): {retr_msg}"
        )));
    }

    let mut data_stream = session.finalize_data_stream(opener, vault, cancel).await?;
    telemetry.active_connections.store(1, Ordering::Relaxed);
    let _conn_guard = ActiveConnGuard(telemetry);
    telemetry.downloaded_bytes.store(offset, Ordering::Relaxed);

    const FTP_WRITE_SLAB_BYTES: usize = 256 * 1024;
    let mut read_buf = vec![0u8; FTP_BUF_BYTES];
    let mut write_slab = Vec::with_capacity(FTP_WRITE_SLAB_BYTES);
    let persisted_offset = Arc::new(std::sync::atomic::AtomicU64::new(offset));

    // Run periodic SQLite checkpointing in the background so DB roundtrips never stall socket reads.
    let ckpt_cancel = CancellationToken::new();
    let ckpt_handle = checkpoint.as_ref().map(|cp| {
        let db = cp.db.clone();
        let download_id = cp.download_id;
        let interval_dur = cp.interval.max(Duration::from_millis(200));
        let persisted_c = persisted_offset.clone();
        let tok = ckpt_cancel.clone();
        tokio::spawn(async move {
            let mut last_saved = u64::MAX;
            let mut ticker = tokio::time::interval(interval_dur);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await;
            loop {
                tokio::select! {
                    biased;
                    _ = tok.cancelled() => break,
                    _ = ticker.tick() => {
                        let cur = persisted_c.load(Ordering::Acquire);
                        if cur != last_saved {
                            let _ = db.update_downloaded_bytes_async(download_id, cur).await;
                            last_saved = cur;
                        }
                    }
                }
            }
        })
    });

    let flush_ftp_slab = async |slab: &mut Vec<u8>, off: &mut u64| -> Result<(), CoreError> {
        if slab.is_empty() {
            return Ok(());
        }
        let len = slab.len();
        let f_write = file.clone();
        let write_buf = std::mem::take(slab);
        let write_off = *off;
        let (write_res, mut returned_buf) = tokio::task::spawn_blocking(move || {
            let r = write_all_at(&f_write, write_off, &write_buf);
            (r, write_buf)
        })
        .await
        .map_err(|e| CoreError::Internal(e.to_string()))?;
        returned_buf.clear();
        *slab = returned_buf;
        write_res.map_err(CoreError::Io)?;
        *off += len as u64;
        persisted_offset.store(*off, Ordering::Release);
        telemetry.downloaded_bytes.store(*off, Ordering::Relaxed);
        Ok(())
    };

    let transfer_res: Result<(), CoreError> = loop {
        let read_res = run_cancellable_io(
            cancel,
            opts.io_timeout,
            "FTP data stream read failed",
            data_stream.read(&mut read_buf),
        )
        .await;

        match read_res {
            Ok(0) => {
                if let Err(err) = flush_ftp_slab(&mut write_slab, &mut offset).await {
                    break Err(err);
                }
                break Ok(());
            }
            Ok(n) => {
                if let Err(err) = limiter.acquire(n, cancel).await {
                    break Err(err);
                }
                let mut slice = &read_buf[..n];
                let mut flush_err = None;
                while !slice.is_empty() {
                    let room = FTP_WRITE_SLAB_BYTES.saturating_sub(write_slab.len());
                    let take = slice.len().min(room);
                    write_slab.extend_from_slice(&slice[..take]);
                    slice = &slice[take..];
                    if write_slab.len() >= FTP_WRITE_SLAB_BYTES
                        && let Err(err) = flush_ftp_slab(&mut write_slab, &mut offset).await
                    {
                        flush_err = Some(err);
                        break;
                    }
                }
                if let Some(err) = flush_err {
                    break Err(err);
                }
                telemetry
                    .downloaded_bytes
                    .store(offset + write_slab.len() as u64, Ordering::Relaxed);
            }
            Err(err) => {
                let _ = flush_ftp_slab(&mut write_slab, &mut offset).await;
                break Err(err);
            }
        }
    };

    ckpt_cancel.cancel();
    if let Some(h) = ckpt_handle {
        let _ = h.await;
    }

    drop(data_stream);
    drop(_conn_guard);

    if let Some(ref cp) = checkpoint
        && offset > resume_offset
    {
        let f_clone = file.clone();
        if tokio::task::spawn_blocking(move || f_clone.sync_data())
            .await
            .ok()
            .and_then(Result::ok)
            .is_some()
        {
            let _ = cp.db.update_downloaded_bytes_async(cp.download_id, offset).await;
        }
    }

    if transfer_res.is_ok() {
        let (done_code, done_msg) = session.read_reply(cancel).await?;
        if done_code != 226 && done_code != 250 {
            return Err(CoreError::Ftp(format!(
                "FTP transfer completion error ({done_code}): {done_msg}"
            )));
        }
    }
    session.quit().await;

    transfer_res?;
    Ok(offset)
}

fn is_ftp_conn_limit_err(err: &CoreError) -> bool {
    match err {
        CoreError::Ftp(msg) => {
            let lower = msg.to_ascii_lowercase();
            msg.contains("(421)")
                || msg.contains("(530)")
                || msg.contains("greeting 421")
                || lower.contains("too many")
                || lower.contains("max connections")
                || lower.contains("connection limit")
        }
        _ => false,
    }
}

/// Parallel multi-connection FTP/FTPS transfer using `REST` + `RETR` across up to 4 workers
/// backed by `SegmentPool`, reusing `initial_session` for worker 0 and gracefully stepping down
/// secondary workers if the server rejects extra concurrent logins (`421`/`530`).
#[allow(clippy::too_many_arguments)]
pub async fn download_ftp_segmented(
    url: &Url,
    mode: FtpMode,
    proxy: Option<&ProxyConfig>,
    vault: Option<&CredentialVault>,
    file: Arc<std::fs::File>,
    pool: Arc<SegmentPool>,
    limiter: &HierarchicalLimiter,
    telemetry: &Arc<ActiveTelemetry>,
    cancel: &CancellationToken,
    checkpoint: Option<FtpCheckpoint<'_>>,
    max_conns: u32,
    initial_session: Option<FtpSession>,
) -> Result<(), CoreError> {
    if pool.all_complete() {
        if let Some(sess) = initial_session {
            sess.quit().await;
        }
        return Ok(());
    }

    let remote_path = decode_and_validate_ftp_path(url)?;
    let opts = FtpOptions {
        proxy: proxy.cloned(),
        ..Default::default()
    };

    let worker_cap = max_conns.clamp(1, 4) as usize;
    let internal_cancel = cancel.child_token();
    let tracker = TaskTracker::new();
    let (err_tx, mut err_rx) = tokio::sync::mpsc::channel::<CoreError>(8);
    let active_net_conns = Arc::new(AtomicU32::new(0));
    let live_workers = Arc::new(AtomicU32::new(0));

    let ckpt_cancel = internal_cancel.child_token();
    let ckpt_handle = checkpoint.as_ref().map(|cp| {
        let db = cp.db.clone();
        let download_id = cp.download_id;
        let interval_dur = cp.interval.max(Duration::from_millis(200));
        let pool_c = pool.clone();
        let tok = ckpt_cancel.clone();
        tokio::spawn(async move {
            let mut last_bytes = pool_c.total_downloaded_bytes();
            let mut ticker = tokio::time::interval(interval_dur);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await;
            loop {
                tokio::select! {
                    biased;
                    _ = tok.cancelled() => break,
                    _ = ticker.tick() => {
                        let dl = pool_c.total_downloaded_bytes();
                        if dl != last_bytes {
                            let spans = pool_c.snapshot_spans();
                            let snap: u64 = spans.iter().map(|s| s.downloaded_bytes).sum();
                            let _ = db.checkpoint_segments_async(download_id, snap, spans).await;
                            last_bytes = snap;
                        }
                    }
                }
            }
        })
    });

    let mut worker_session_slots: Vec<Option<FtpSession>> = Vec::with_capacity(worker_cap);
    worker_session_slots.push(initial_session);
    for _ in 1..worker_cap {
        worker_session_slots.push(None);
    }

    for (worker_idx, mut sess_slot) in worker_session_slots.into_iter().enumerate() {
        let Some(first_seg) = pool.pop_unclaimed_segment() else {
            if let Some(s) = sess_slot.take() {
                s.quit().await;
            }
            continue;
        };

        live_workers.fetch_add(1, Ordering::AcqRel);
        let url_c = url.clone();
        let remote_path_c = remote_path.clone();
        let vault_c = vault.cloned();
        let opts_c = opts.clone();
        let file_c = file.clone();
        let pool_c = pool.clone();
        let limiter_c = limiter.clone();
        let telemetry_c = telemetry.clone();
        let active_cnt = active_net_conns.clone();
        let live_cnt = live_workers.clone();
        let w_cancel = internal_cancel.clone();
        let err_tx_w = err_tx.clone();

        tracker.spawn(async move {
            struct LiveWorkerGuard {
                live_cnt: Arc<AtomicU32>,
                decremented: bool,
            }
            impl Drop for LiveWorkerGuard {
                fn drop(&mut self) {
                    if !self.decremented {
                        self.live_cnt.fetch_sub(1, Ordering::AcqRel);
                    }
                }
            }

            let mut lw_guard = LiveWorkerGuard {
                live_cnt: live_cnt.clone(),
                decremented: false,
            };
            let mut current_seg = Some(first_seg);
            let mut slab = Vec::with_capacity(256 * 1024);

            loop {
                let seg = match current_seg.take() {
                    Some(s) => s,
                    None => match pool_c.acquire_next_segment() {
                        Some(s) => s,
                        None => break,
                    },
                };

                let res = run_ftp_segment_worker(
                    worker_idx,
                    &mut sess_slot,
                    &url_c,
                    &remote_path_c,
                    mode,
                    vault_c.as_ref(),
                    &opts_c,
                    &file_c,
                    &pool_c,
                    &seg,
                    &mut slab,
                    &limiter_c,
                    &telemetry_c,
                    &active_cnt,
                    &live_cnt,
                    &w_cancel,
                )
                .await;

                match res {
                    Ok(FtpWorkerStep::Continue) => {
                        if w_cancel.is_cancelled() {
                            break;
                        }
                    }
                    Ok(FtpWorkerStep::SteppedDown) => {
                        lw_guard.decremented = true;
                        break;
                    }
                    Err(err) => {
                        let _ = err_tx_w.send(err).await;
                        w_cancel.cancel();
                        break;
                    }
                }
            }

            if let Some(s) = sess_slot.take() {
                s.quit().await;
            }
        });
    }

    drop(err_tx);
    tracker.close();
    tracker.wait().await;

    ckpt_cancel.cancel();
    if let Some(h) = ckpt_handle {
        let _ = h.await;
    }
    telemetry.active_connections.store(0, Ordering::Relaxed);

    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }
    if let Ok(err) = err_rx.try_recv() {
        return Err(err);
    }
    if !pool.all_complete() {
        return Err(CoreError::Network(
            "FTP workers exited before all byte ranges completed".to_string(),
        ));
    }
    Ok(())
}

enum FtpWorkerStep {
    Continue,
    SteppedDown,
}

#[allow(clippy::too_many_arguments)]
async fn run_ftp_segment_worker(
    worker_idx: usize,
    sess_slot: &mut Option<FtpSession>,
    url: &Url,
    remote_path: &str,
    mode: FtpMode,
    vault: Option<&CredentialVault>,
    opts: &FtpOptions,
    file: &Arc<std::fs::File>,
    pool: &SegmentPool,
    seg: &Arc<ActiveSegment>,
    slab: &mut Vec<u8>,
    limiter: &HierarchicalLimiter,
    telemetry: &Arc<ActiveTelemetry>,
    active_cnt: &Arc<AtomicU32>,
    live_cnt: &Arc<AtomicU32>,
    cancel: &CancellationToken,
) -> Result<FtpWorkerStep, CoreError> {
    struct SegGuard<'a> {
        seg: &'a ActiveSegment,
        telemetry: &'a ActiveTelemetry,
        active_cnt: &'a AtomicU32,
        counted: bool,
    }
    impl Drop for SegGuard<'_> {
        fn drop(&mut self) {
            self.seg.set_active(false);
            if self.counted {
                let prev = self.active_cnt.fetch_sub(1, Ordering::AcqRel);
                self.telemetry
                    .active_connections
                    .store(prev.saturating_sub(1), Ordering::Relaxed);
            }
        }
    }

    let claim_step_down = |live_cnt: &AtomicU32| -> bool {
        live_cnt
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                if cur > 1 { Some(cur - 1) } else { None }
            })
            .is_ok()
    };

    const FTP_WRITE_SLAB_BYTES: usize = 256 * 1024;
    seg.set_active(true);
    let mut guard = SegGuard {
        seg,
        telemetry,
        active_cnt,
        counted: false,
    };

    let Some((req_start, req_end)) = seg.next_request_range() else {
        return Ok(FtpWorkerStep::Continue);
    };

    let mut session = match sess_slot.take() {
        Some(s) => s,
        None => match FtpSession::connect(url, vault, opts, cancel).await {
            Ok(s) => s,
            Err(err)
                if worker_idx > 0
                    && is_ftp_conn_limit_err(&err)
                    && claim_step_down(live_cnt) =>
            {
                pool.requeue_segment(seg.clone());
                return Ok(FtpWorkerStep::SteppedDown);
            }
            Err(err) => return Err(err),
        },
    };

    let opener = match session.open_data_channel(mode, vault, cancel).await {
        Ok(o) => o,
        Err(err)
            if worker_idx > 0
                && is_ftp_conn_limit_err(&err)
                && claim_step_down(live_cnt) =>
        {
            pool.requeue_segment(seg.clone());
            return Ok(FtpWorkerStep::SteppedDown);
        }
        Err(err) => return Err(err),
    };

    if req_start > 0 {
        let (r_code, r_msg) = session.cmd(&format!("REST {req_start}"), cancel).await?;
        if r_code != 350 {
            if worker_idx > 0
                && (r_code == 421 || r_code == 530)
                && claim_step_down(live_cnt)
            {
                pool.requeue_segment(seg.clone());
                return Ok(FtpWorkerStep::SteppedDown);
            }
            return Err(CoreError::Ftp(format!(
                "FTP server rejected REST {req_start} ({r_code}): {r_msg}"
            )));
        }
    }

    let (retr_code, retr_msg) = session.cmd(&format!("RETR {remote_path}"), cancel).await?;
    if retr_code != 150 && retr_code != 125 {
        if worker_idx > 0
            && (retr_code == 421 || retr_code == 530)
            && claim_step_down(live_cnt)
        {
            pool.requeue_segment(seg.clone());
            return Ok(FtpWorkerStep::SteppedDown);
        }
        if retr_code == 550 {
            return Err(CoreError::HttpStatus {
                status: 404,
                message: format!("FTP file not found ({retr_code}): {retr_msg}"),
            });
        }
        return Err(CoreError::Ftp(format!(
            "FTP RETR failed ({retr_code}): {retr_msg}"
        )));
    }

    let mut data_stream = match session.finalize_data_stream(opener, vault, cancel).await {
        Ok(ds) => ds,
        Err(err)
            if worker_idx > 0
                && is_ftp_conn_limit_err(&err)
                && claim_step_down(live_cnt) =>
        {
            pool.requeue_segment(seg.clone());
            return Ok(FtpWorkerStep::SteppedDown);
        }
        Err(err) => return Err(err),
    };
    let cur_active = active_cnt.fetch_add(1, Ordering::AcqRel) + 1;
    telemetry.active_connections.store(cur_active, Ordering::Relaxed);
    guard.counted = true;

    let mut read_buf = vec![0u8; FTP_BUF_BYTES];
    slab.clear();
    let mut reached_eof = false;
    let mut last_tick = Instant::now();
    let mut bytes_since = 0u64;

    let flush_slab = async |slab: &mut Vec<u8>| -> Result<(), CoreError> {
        if slab.is_empty() {
            return Ok(());
        }
        let Some((offset, allowed)) = seg.reserve_write(slab.len()) else {
            slab.clear();
            return Ok(());
        };
        let buf = std::mem::take(slab);
        let f_clone = file.clone();
        let (write_res, mut returned) = tokio::task::spawn_blocking(move || {
            let r = write_all_at(&f_clone, offset, &buf[..allowed]);
            (r, buf)
        })
        .await
        .map_err(|e| {
            seg.rollback_reserved();
            CoreError::Internal(e.to_string())
        })?;
        returned.clear();
        *slab = returned;
        if let Err(e) = write_res {
            seg.rollback_reserved();
            return Err(CoreError::Io(e));
        }
        seg.commit_write(allowed);
        telemetry
            .downloaded_bytes
            .store(pool.total_downloaded_bytes(), Ordering::Relaxed);
        Ok(())
    };

    let transfer_res: Result<(), CoreError> = loop {
        let remaining_allowed = seg
            .current_end()
            .saturating_sub(seg.current_committed() + slab.len() as u64);
        if remaining_allowed == 0 {
            break Ok(());
        }
        let max_read = (remaining_allowed as usize).min(read_buf.len());
        let read_res = run_cancellable_io(
            cancel,
            opts.io_timeout,
            "FTP data stream read failed",
            data_stream.read(&mut read_buf[..max_read]),
        )
        .await;

        match read_res {
            Ok(0) => {
                reached_eof = true;
                break flush_slab(slab).await;
            }
            Ok(n) => {
                if let Err(err) = limiter.acquire(n, cancel).await {
                    break Err(err);
                }
                bytes_since += n as u64;
                let elapsed = last_tick.elapsed().as_secs_f64();
                if elapsed >= 0.05 {
                    seg.update_speed_sample((bytes_since as f64 / elapsed) as u64);
                    bytes_since = 0;
                    last_tick = Instant::now();
                }

                let mut slice = &read_buf[..n];
                let mut flush_err = None;
                while !slice.is_empty() {
                    let room = FTP_WRITE_SLAB_BYTES.saturating_sub(slab.len());
                    let take = slice.len().min(room);
                    slab.extend_from_slice(&slice[..take]);
                    slice = &slice[take..];
                    if slab.len() >= FTP_WRITE_SLAB_BYTES
                        && let Err(err) = flush_slab(slab).await
                    {
                        flush_err = Some(err);
                        break;
                    }
                }
                if let Some(err) = flush_err {
                    break Err(err);
                }
                let post_remaining = seg
                    .current_end()
                    .saturating_sub(seg.current_committed() + slab.len() as u64);
                if post_remaining == 0 {
                    break flush_slab(slab).await;
                }
                if seg.current_end() < req_end && seg.is_complete() {
                    break Ok(());
                }
            }
            Err(err) => {
                let _ = flush_slab(slab).await;
                break Err(err);
            }
        }
    };

    drop(data_stream);
    if transfer_res.is_ok() && reached_eof {
        // Only await 226/250 control completion when natural EOF occurred; early-stopped subranges
        // drop control+data cleanly without stalling 30s waiting for server EOF.
        let (done_code, done_msg) = session.read_reply(cancel).await?;
        if done_code != 226 && done_code != 250 {
            return Err(CoreError::Ftp(format!(
                "FTP transfer completion error ({done_code}): {done_msg}"
            )));
        }
        *sess_slot = Some(session);
    }

    transfer_res?;
    Ok(FtpWorkerStep::Continue)
}

fn parse_epsv_port(reply: &str) -> Option<u16> {
    let start = reply.find("|||")? + 3;
    let rest = &reply[start..];
    let end = rest.find('|')?;
    rest[..end].parse::<u16>().ok().filter(|&p| p != 0)
}

fn parse_pasv_addr(reply: &str) -> Option<SocketAddr> {
    let start = reply.find('(')? + 1;
    let end = reply[start..].find(')')? + start;
    let nums: Vec<u8> = reply[start..end]
        .split(',')
        .filter_map(|s| s.trim().parse::<u8>().ok())
        .collect();
    if nums.len() != 6 {
        return None;
    }
    let ip = IpAddr::V4(Ipv4Addr::new(nums[0], nums[1], nums[2], nums[3]));
    let port = ((nums[4] as u16) << 8) | (nums[5] as u16);
    if port == 0 {
        return None;
    }
    Some(SocketAddr::new(ip, port))
}

/// Parses RFC 3659 `MLSD` directory listing lines to extract `size=<N>` for `target_name`.
pub fn parse_mlsd_file_size(listing: &str, target_name: &str) -> Option<u64> {
    for line in listing.lines() {
        let trimmed = line.trim_end_matches('\r');
        let Some((facts, name)) = trimmed.split_once(' ') else {
            continue;
        };
        if name.trim() != target_name {
            continue;
        }
        for fact in facts.split(';') {
            if let Some((k, v)) = fact.split_once('=')
                && k.eq_ignore_ascii_case("size")
            {
                return v.trim().parse::<u64>().ok();
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_epsv_pasv_and_mlsd() {
        assert_eq!(
            parse_epsv_port("Entering Extended Passive Mode (|||54321|)"),
            Some(54321)
        );
        assert_eq!(
            parse_pasv_addr("Entering Passive Mode (127,0,0,1,195,149)"),
            Some("127.0.0.1:50069".parse().expect("addr"))
        );
        let mlsd = "type=file;size=2097152;modify=20251021072800; release.tar.gz\r\n";
        assert_eq!(parse_mlsd_file_size(mlsd, "release.tar.gz"), Some(2_097_152));
    }

    #[test]
    fn decodes_ftp_paths_and_rejects_crlf_injection() {
        let good = Url::parse("ftp://127.0.0.1/my%20dir/hello%20world.bin").expect("url");
        assert_eq!(
            decode_and_validate_ftp_path(&good).expect("decoded"),
            "/my dir/hello world.bin"
        );

        let evil = Url::parse("ftp://127.0.0.1/file%0D%0ADELE%20secret.txt").expect("url");
        assert!(decode_and_validate_ftp_path(&evil).is_err());

        assert!(validate_ftp_arg("alice\r\nPASS injected", "username").is_err());
        assert!(validate_ftp_arg("file\nRETR other", "path").is_err());
    }

    #[tokio::test]
    async fn read_reply_rejects_multibyte_utf8_banner_without_panicking() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let _ = sock.write_all("\u{1F600}\r\n".as_bytes()).await;
            let _ = sock.shutdown().await;
        });

        let url = Url::parse(&format!("ftp://{addr}/file.bin")).expect("url");
        let err = probe_ftp(&url, FtpMode::Passive, None, None)
            .await
            .expect_err("multibyte banner must fail cleanly");
        assert!(matches!(err, CoreError::Ftp(_)), "unexpected error: {err:?}");
        let _ = server.await;
    }

    #[tokio::test]
    async fn read_reply_rejects_oversized_128kib_banner_without_unbounded_allocation() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut banner = Vec::with_capacity(128 * 1024 + 8);
            banner.extend_from_slice(b"220 ");
            banner.resize(128 * 1024 + 4, b'A');
            banner.extend_from_slice(b"\r\n");
            let _ = sock.write_all(&banner).await;
            let _ = sock.shutdown().await;
        });

        let url = Url::parse(&format!("ftp://{addr}/file.bin")).expect("url");
        let err = probe_ftp(&url, FtpMode::Passive, None, None)
            .await
            .expect_err("128 KiB banner must be rejected");
        assert!(
            matches!(err, CoreError::Ftp(ref msg) if msg.contains("64 KiB")),
            "unexpected error: {err:?}"
        );
        let _ = server.await;
    }

    #[test]
    fn ipv6_brackets_stripped_and_port_zero_rejected_in_epsv_pasv() {
        assert_eq!(strip_ipv6_brackets("[::1]"), "::1");
        assert_eq!(strip_ipv6_brackets("example.com"), "example.com");
        assert!(ServerName::try_from(strip_ipv6_brackets("[::1]").to_string()).is_ok());
        assert_eq!(parse_epsv_port("229 Entering Extended Passive Mode (|||0|)"), None);
        assert_eq!(
            parse_epsv_port("229 Entering Extended Passive Mode (|||2121|)"),
            Some(2121)
        );
        assert_eq!(parse_pasv_addr("227 Entering Passive Mode (127,0,0,1,0,0)"), None);
    }
}
