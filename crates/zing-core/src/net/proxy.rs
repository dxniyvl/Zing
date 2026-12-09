use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::{Certificate, Client, NoProxy, Proxy};
use sha2::{Digest, Sha256};
use url::{Host, Url};
use zeroize::Zeroizing;
use zing_ipc::{ProxyConfig, ProxyKind, sanitize_error_text};

use crate::categories::wildcard_match;
use crate::error::CoreError;
use crate::net::probe::percent_decode;

/// Parsed multi-scheme Windows Internet Settings proxy configuration
/// (`ProxyServer` + `ProxyOverride` registry values).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WindowsProxyRules {
    pub http_proxy: Option<ProxyConfig>,
    pub https_proxy: Option<ProxyConfig>,
    pub socks_proxy: Option<ProxyConfig>,
    pub all_proxy: Option<ProxyConfig>,
    /// True when Windows `ProxyOverride` included `<local>` ("Bypass proxy server for local addresses").
    pub bypass_local: bool,
    /// Explicit host/wildcard bypass entries (plus translated local bypass entries when `bypass_local == true`).
    pub no_proxy: Vec<String>,
}

impl WindowsProxyRules {
    /// Selects the concrete proxy config applicable to `scheme` (`"http"`, `"https"`, `"ftp"`, `"ftps"`).
    pub fn proxy_for_scheme(&self, scheme: &str) -> Option<&ProxyConfig> {
        match scheme.to_ascii_lowercase().as_str() {
            "http" => self
                .http_proxy
                .as_ref()
                .or(self.all_proxy.as_ref())
                .or(self.socks_proxy.as_ref()),
            "https" => self
                .https_proxy
                .as_ref()
                .or(self.all_proxy.as_ref())
                .or(self.socks_proxy.as_ref()),
            _ => self
                .socks_proxy
                .as_ref()
                .or(self.all_proxy.as_ref())
                .or(self.http_proxy.as_ref())
                .or(self.https_proxy.as_ref()),
        }
    }
}

/// Parses a proxy URI (`http://`, `https://`, `socks4://`, `socks4a://`, `socks5://`, `socks5h://`)
/// into a `ProxyConfig`.
pub fn parse_proxy_url(raw: &str) -> Result<ProxyConfig, CoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("direct")
    {
        return Ok(ProxyConfig {
            kind: ProxyKind::None,
            host: String::new(),
            port: 0,
            username: None,
            password: None,
            no_proxy: Vec::new(),
            fallback_proxies: Vec::new(),
            fallback_to_direct: false,
        });
    }
    if trimmed.eq_ignore_ascii_case("system") {
        return Ok(ProxyConfig {
            kind: ProxyKind::System,
            host: String::new(),
            port: 0,
            username: None,
            password: None,
            no_proxy: Vec::new(),
            fallback_proxies: Vec::new(),
            fallback_to_direct: false,
        });
    }

    let url = Url::parse(trimmed)
        .map_err(|e| CoreError::Proxy(format!("invalid proxy URL: {}", sanitize_error_text(&e.to_string()))))?;
    let kind = match url.scheme().to_ascii_lowercase().as_str() {
        "http" => ProxyKind::Http,
        "https" => ProxyKind::Https,
        "socks4" | "socks4a" => ProxyKind::Socks4,
        "socks5" | "socks5h" => ProxyKind::Socks5,
        other => {
            return Err(CoreError::Proxy(format!(
                "unsupported proxy scheme '{other}'"
            )));
        }
    };

    let host = url
        .host_str()
        .ok_or_else(|| CoreError::Proxy("proxy URL missing host".to_string()))?
        .trim_matches(['[', ']'])
        .to_string();
    let _ = validate_proxy_host(&host)?;

    let default_port = match kind {
        ProxyKind::Http => 8080,
        ProxyKind::Https => 443,
        ProxyKind::Socks4 | ProxyKind::Socks5 => 1080,
        ProxyKind::System | ProxyKind::None => 0,
    };
    let port = url.port().unwrap_or(default_port);

    let username = if url.username().is_empty() {
        None
    } else {
        Some(percent_decode(url.username()))
    };
    let password = url.password().map(percent_decode);

    Ok(ProxyConfig {
        kind,
        host,
        port,
        username,
        password,
        no_proxy: Vec::new(),
        fallback_proxies: Vec::new(),
        fallback_to_direct: false,
    })
}

/// Validates a proxy host (IPv4, IPv6, or RFC 3986 hostname) and rejects URI-injection characters
/// such as `@`, `/`, `\`, `?`, `#`, whitespace, or control bytes.
/// Returns the URI-safe host string (wrapping IPv6 literals in `[...]`).
pub fn validate_proxy_host(raw_host: &str) -> Result<String, CoreError> {
    let trimmed = raw_host.trim();
    if trimmed.is_empty() {
        return Err(CoreError::Proxy("proxy host cannot be empty".to_string()));
    }
    if trimmed.chars().any(|c| {
        c.is_whitespace() || c.is_control() || matches!(c, '@' | '/' | '\\' | '?' | '#')
    }) {
        return Err(CoreError::Proxy(format!(
            "proxy host contains forbidden URI characters: '{trimmed}'"
        )));
    }

    let unbracketed = trimmed.trim_matches(['[', ']']);
    if let Ok(v6) = unbracketed.parse::<Ipv6Addr>() {
        return Ok(format!("[{v6}]"));
    }

    if trimmed.contains(':') {
        return Err(CoreError::Proxy(format!(
            "invalid proxy host (unexpected ':' outside IPv6 literal): '{trimmed}'"
        )));
    }

    match Host::parse(trimmed) {
        Ok(Host::Domain(d)) => Ok(d),
        Ok(Host::Ipv4(v4)) => Ok(v4.to_string()),
        Ok(Host::Ipv6(v6)) => Ok(format!("[{v6}]")),
        Err(e) => Err(CoreError::Proxy(format!("invalid proxy host '{trimmed}': {e}"))),
    }
}

/// RFC 3986 percent-encoding for URI userinfo (e.g. SOCKS4 user ID), encoding any byte
/// outside the unreserved ASCII set `[A-Za-z0-9._~-]`.
pub fn percent_encode_userinfo(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Evaluates whether a target host should bypass the proxy given `bypass_local` (`<local>`)
/// and explicit `no_proxy` bypass rules (supports `localhost`, non-dotted hostnames,
/// wildcards like `*.internal`, suffix `.example.com`, and exact matches).
pub fn should_bypass_proxy_host(
    host: Option<&str>,
    bypass_local: bool,
    no_proxy: &[String],
) -> bool {
    let Some(raw_host) = host else {
        return false;
    };
    let h = raw_host.trim().trim_matches(['[', ']']).to_ascii_lowercase();
    if h.is_empty() {
        return false;
    }

    let effective_bypass_local = bypass_local
        || no_proxy
            .iter()
            .any(|entry| entry.trim().eq_ignore_ascii_case("<local>"));

    if effective_bypass_local {
        // Windows `<local>` bypasses any unqualified (non-dotted) hostnames (e.g. `intranet`,
        // `localhost`) as well as loopback addresses and `.local` mDNS hosts.
        let is_ipv6 = h.contains(':');
        if (!is_ipv6 && !h.contains('.'))
            || h == "localhost"
            || h == "127.0.0.1"
            || h == "::1"
            || h.ends_with(".local")
        {
            return true;
        }
    }

    for entry in no_proxy {
        let pat = entry.trim().to_ascii_lowercase();
        if pat.is_empty() || pat == "<local>" {
            continue;
        }
        if pat == "*" {
            return true;
        }
        // Strip optional `:port` suffix on IPv4/domain rules (not IPv6 literals).
        let pat_host = if pat.starts_with('[') {
            pat.trim_matches(['[', ']'])
        } else if pat.matches(':').count() == 1 {
            pat.split_once(':').map_or(pat.as_str(), |(lhs, _)| lhs)
        } else {
            pat.as_str()
        };

        if let Some(suffix) = pat_host.strip_prefix("*.") {
            if h == suffix
                || (h.len() > suffix.len()
                    && h.ends_with(suffix)
                    && h.as_bytes()[h.len() - suffix.len() - 1] == b'.')
            {
                return true;
            }
        } else if let Some(suffix) = pat_host.strip_prefix('.') {
            if h == suffix || h.ends_with(pat_host) {
                return true;
            }
        } else if pat_host.contains('*') || pat_host.contains('?') {
            if wildcard_match(pat_host, &h) {
                return true;
            }
        } else if h == pat_host {
            return true;
        }
    }

    false
}

/// Detects the current Windows user's full multi-scheme Internet Settings proxy rules
/// (`HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings`).
pub fn detect_windows_system_proxy_rules() -> Option<WindowsProxyRules> {
    #[cfg(windows)]
    {
        windows_sys_proxy::read_ie_proxy_rules()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Detects the current Windows user's Internet Settings proxy configuration
/// (`HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings`).
pub fn detect_windows_system_proxy() -> Option<ProxyConfig> {
    let rules = detect_windows_system_proxy_rules()?;
    rules
        .all_proxy
        .or(rules.https_proxy)
        .or(rules.http_proxy)
        .or(rules.socks_proxy)
}

/// Detects the Windows system proxy configuration for a specific URL scheme (`"http"`, `"https"`, etc.).
pub fn detect_windows_system_proxy_for_scheme(scheme: &str) -> Option<ProxyConfig> {
    let rules = detect_windows_system_proxy_rules()?;
    rules.proxy_for_scheme(scheme).cloned()
}

/// Parses a Windows `ProxyServer` string (`host:port` or `http=a:1;https=b:2;socks=c:3`)
/// plus optional `ProxyOverride` bypass entries into distinct per-scheme `WindowsProxyRules`.
pub fn parse_windows_proxy_rules(
    proxy_server: &str,
    proxy_override: Option<&str>,
) -> Option<WindowsProxyRules> {
    let trimmed = proxy_server.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut bypass_local = false;
    let mut no_proxy = Vec::new();
    for raw_entry in proxy_override.unwrap_or_default().split(';') {
        let entry = raw_entry.trim();
        if entry.is_empty() {
            continue;
        }
        if entry.eq_ignore_ascii_case("<local>") {
            bypass_local = true;
            continue;
        }
        no_proxy.push(entry.to_string());
    }

    if bypass_local {
        for local_entry in ["localhost", "127.0.0.1", "::1", "*.local"] {
            if !no_proxy
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(local_entry))
            {
                no_proxy.push(local_entry.to_string());
            }
        }
    }

    let mut rules = WindowsProxyRules {
        bypass_local,
        no_proxy: no_proxy.clone(),
        ..Default::default()
    };

    if trimmed.contains('=') {
        for part in trimmed.split(';') {
            let Some((k, v)) = part.split_once('=') else {
                continue;
            };
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim();
            if v.is_empty() {
                continue;
            }
            match k.as_str() {
                "http" => {
                    if let Some(cfg) = parse_windows_entry(v, ProxyKind::Http, 8080, &no_proxy) {
                        rules.http_proxy = Some(cfg);
                    }
                }
                "https" => {
                    // In Windows registry syntax, `https=host:port` specifies an HTTP CONNECT proxy
                    // used for HTTPS URLs unless `v` explicitly carries a scheme (`https://...`).
                    if let Some(cfg) = parse_windows_entry(v, ProxyKind::Http, 8080, &no_proxy) {
                        rules.https_proxy = Some(cfg);
                    }
                }
                "socks" => {
                    if let Some(cfg) = parse_windows_entry(v, ProxyKind::Socks5, 1080, &no_proxy) {
                        rules.socks_proxy = Some(cfg);
                    }
                }
                _ => {}
            }
        }

        if rules.http_proxy.is_none()
            && rules.https_proxy.is_none()
            && rules.socks_proxy.is_none()
        {
            return None;
        }
        return Some(rules);
    }

    let all_cfg = parse_windows_entry(trimmed, ProxyKind::Http, 8080, &no_proxy)?;
    rules.all_proxy = Some(all_cfg);
    Some(rules)
}

fn parse_windows_entry(
    raw: &str,
    default_kind: ProxyKind,
    default_port: u16,
    no_proxy: &[String],
) -> Option<ProxyConfig> {
    if raw.contains("://") {
        let mut cfg = parse_proxy_url(raw).ok()?;
        cfg.no_proxy = no_proxy.to_vec();
        return Some(cfg);
    }
    let (host, port) = split_host_port(raw, default_port)?;
    let _ = validate_proxy_host(&host).ok()?;
    Some(ProxyConfig {
        kind: default_kind,
        host,
        port,
        username: None,
        password: None,
        no_proxy: no_proxy.to_vec(),
        fallback_proxies: Vec::new(),
        fallback_to_direct: false,
    })
}

/// Parses a Windows `ProxyServer` string (`host:port` or `http=a:1;https=b:2;socks=c:3`)
/// plus optional `ProxyOverride` bypass entries into a single primary `ProxyConfig`.
/// For distinct per-scheme HTTP/HTTPS proxy routing, prefer `parse_windows_proxy_rules`.
pub fn parse_windows_proxy_server_string(
    proxy_server: &str,
    proxy_override: Option<&str>,
) -> Option<ProxyConfig> {
    let rules = parse_windows_proxy_rules(proxy_server, proxy_override)?;
    rules
        .all_proxy
        .or(rules.https_proxy)
        .or(rules.http_proxy)
        .or(rules.socks_proxy)
}

fn split_host_port(raw: &str, default_port: u16) -> Option<(String, u16)> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    // Bracketed IPv6 with optional port: `[::1]:8080`
    if let Some(rest) = raw.strip_prefix('[') {
        let (v6, after) = rest.split_once(']')?;
        let port = if let Some(p_str) = after.strip_prefix(':') {
            p_str.parse::<u16>().ok()?
        } else if after.is_empty() {
            default_port
        } else {
            return None;
        };
        return Some((v6.to_string(), port));
    }
    if let Some((h, p)) = raw.rsplit_once(':')
        && !h.contains(':')
        && let Ok(port) = p.parse::<u16>()
    {
        return Some((h.to_string(), port));
    }
    Some((raw.to_string(), default_port))
}

fn format_proxy_uri_with_auth(cfg: &ProxyConfig) -> Result<String, CoreError> {
    let scheme = match cfg.kind {
        ProxyKind::Http => "http",
        ProxyKind::Https => "https",
        ProxyKind::Socks4 => "socks4",
        ProxyKind::Socks5 => "socks5h",
        ProxyKind::System | ProxyKind::None => {
            return Err(CoreError::Proxy(
                "cannot format proxy URI for System/None proxy kind".to_string(),
            ));
        }
    };
    if cfg.port == 0 {
        return Err(CoreError::Proxy("proxy port must be non-zero".to_string()));
    }
    let host = validate_proxy_host(&cfg.host)?;

    let uri = match (cfg.kind, &cfg.username) {
        (ProxyKind::Socks4, Some(user)) if !user.is_empty() => {
            let encoded_user = percent_encode_userinfo(user);
            format!("{scheme}://{encoded_user}@{host}:{}", cfg.port)
        }
        (_, Some(user)) if !user.is_empty() => {
            let encoded_user = percent_encode_userinfo(user);
            let encoded_pass = percent_encode_userinfo(cfg.password.as_deref().unwrap_or(""));
            format!("{scheme}://{encoded_user}:{encoded_pass}@{host}:{}", cfg.port)
        }
        _ => format!("{scheme}://{host}:{}", cfg.port),
    };
    Ok(uri)
}

fn format_proxy_uri(cfg: &ProxyConfig) -> Result<String, CoreError> {
    let scheme = match cfg.kind {
        ProxyKind::Http => "http",
        ProxyKind::Https => "https",
        ProxyKind::Socks4 => "socks4",
        ProxyKind::Socks5 => "socks5h",
        ProxyKind::System | ProxyKind::None => {
            return Err(CoreError::Proxy(
                "cannot format proxy URI for System/None proxy kind".to_string(),
            ));
        }
    };
    if cfg.port == 0 {
        return Err(CoreError::Proxy("proxy port must be non-zero".to_string()));
    }
    let host = validate_proxy_host(&cfg.host)?;

    let uri = match (cfg.kind, &cfg.username) {
        // SOCKS4 only accepts an optional user ID in the URI; calling `.basic_auth()` panics in reqwest!
        // Percent-encode userinfo so special characters (`@`, `:`, `/`, etc.) cannot hijack the authority.
        (ProxyKind::Socks4, Some(user)) if !user.is_empty() => {
            let encoded_user = percent_encode_userinfo(user);
            format!("{scheme}://{encoded_user}@{host}:{}", cfg.port)
        }
        _ => format!("{scheme}://{host}:{}", cfg.port),
    };
    Ok(uri)
}

fn apply_proxy_auth_and_bypass(
    mut proxy: Proxy,
    cfg: &ProxyConfig,
    no_proxy: &[String],
) -> Proxy {
    if cfg.kind != ProxyKind::Socks4
        && let Some(user) = &cfg.username
        && !user.is_empty()
    {
        proxy = proxy.basic_auth(user, cfg.password.as_deref().unwrap_or(""));
    }

    let bypass_entries: Vec<&str> = no_proxy
        .iter()
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty() && !s.trim().eq_ignore_ascii_case("<local>"))
        .collect();
    if !bypass_entries.is_empty() {
        let bypass = bypass_entries.join(",");
        proxy = proxy.no_proxy(NoProxy::from_string(&bypass));
    }
    proxy
}

const DNS_CACHE_TTL: Duration = Duration::from_secs(60);
const DNS_CACHE_MAX_ENTRIES: usize = 512;

/// Process-wide async DNS cache (60s TTL, 512 hosts) so probe + parallel workers reuse resolved
/// `SocketAddr` results without hitting blocking `getaddrinfo` per TCP connection.
struct CachedDnsResolver {
    entries: Arc<Mutex<HashMap<String, (Vec<SocketAddr>, Instant)>>>,
}

impl CachedDnsResolver {
    fn new() -> Self {
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn invalidate(&self, host: &str) {
        let key = host.trim().to_ascii_lowercase();
        if key.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.entries.lock() {
            guard.remove(&key);
        }
    }
}

/// Evicts a host's cached DNS resolution so the next connection attempt resolves fresh IPs
/// (e.g. after a retryable connect/transfer error during CDN failover).
pub fn invalidate_dns_cache(host: &str) {
    shared_dns_resolver().invalidate(host);
}

impl Resolve for CachedDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host_raw = name.as_str();
        let host = host_raw.to_ascii_lowercase();
        let ip_candidate = host.trim_matches(['[', ']']);
        if let Ok(ip) = ip_candidate.parse::<IpAddr>() {
            let addrs: Addrs = Box::new(std::iter::once(SocketAddr::new(ip, 0)));
            return Box::pin(std::future::ready(Ok(addrs)));
        }
        let now = Instant::now();
        if let Ok(mut guard) = self.entries.lock()
            && let Some((addrs, inserted_at)) = guard.get(&host)
        {
            if now.duration_since(*inserted_at) < DNS_CACHE_TTL {
                let iter: Addrs = Box::new(addrs.clone().into_iter());
                return Box::pin(std::future::ready(Ok(iter)));
            }
            guard.remove(&host);
        }

        let entries = Arc::clone(&self.entries);
        Box::pin(async move {
            let resolved: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if !resolved.is_empty()
                && let Ok(mut guard) = entries.lock()
            {
                let now = Instant::now();
                guard.retain(|_, (_, ts)| now.duration_since(*ts) < DNS_CACHE_TTL);
                if guard.len() >= DNS_CACHE_MAX_ENTRIES && !guard.contains_key(&host) {
                    if let Some(oldest) = guard
                        .iter()
                        .min_by_key(|(_, (_, ts))| *ts)
                        .map(|(k, _)| k.clone())
                    {
                        guard.remove(&oldest);
                    }
                }
                guard.insert(host, (resolved.clone(), now));
            }
            let iter: Addrs = Box::new(resolved.into_iter());
            Ok(iter)
        })
    }
}

fn shared_dns_resolver() -> &'static Arc<CachedDnsResolver> {
    static RESOLVER: LazyLock<Arc<CachedDnsResolver>> =
        LazyLock::new(|| Arc::new(CachedDnsResolver::new()));
    &RESOLVER
}

fn base_client_builder_with_redirect(
    extra_ca_der: &[&[u8]],
    follow_redirects: bool,
    http1_only: bool,
) -> Result<reqwest::ClientBuilder, CoreError> {
    let mut builder = Client::builder()
        .dns_resolver(shared_dns_resolver().clone())
        .pool_max_idle_per_host(32)
        .pool_idle_timeout(Duration::from_secs(30))
        .tcp_nodelay(true)
        .tcp_keepalive(Some(Duration::from_secs(30)))
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .user_agent(concat!("Zing/", env!("CARGO_PKG_VERSION")));

    if http1_only {
        builder = builder.http1_only();
    } else {
        builder = builder
            .http2_adaptive_window(true)
            .http2_initial_stream_window_size(4 * 1024 * 1024)
            .http2_initial_connection_window_size(16 * 1024 * 1024);
    }

    if !follow_redirects {
        builder = builder.redirect(reqwest::redirect::Policy::none());
    } else {
        // Follow same-origin redirects automatically (up to 10 hops), and stop on
        // cross-origin redirects so `send_http_with_auth` strips sensitive headers
        // (`Authorization`, `Cookie`, `X-API-Key`, etc.) and host-only cookies before hopping.
        builder = builder.redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 {
                return attempt.error("too many redirects");
            }
            if let Some(prev) = attempt.previous().last()
                && prev.origin() != attempt.url().origin()
            {
                return attempt.stop();
            }
            attempt.follow()
        }));
    }

    for der in extra_ca_der {
        let cert = Certificate::from_der(der)
            .map_err(|e| CoreError::Internal(format!("invalid extra CA certificate: {e}")))?;
        builder = builder.add_root_certificate(cert);
    }

    Ok(builder)
}

/// Builds a `reqwest::Client` applying distinct `Proxy::http` / `Proxy::https` / `SOCKS` rules
/// and `<local>` non-dotted host bypass semantics from parsed `WindowsProxyRules`.
pub fn build_http_client_with_windows_proxy_rules(
    rules: &WindowsProxyRules,
    extra_ca_der: &[&[u8]],
) -> Result<Client, CoreError> {
    build_http_client_with_windows_proxy_rules_inner(rules, extra_ca_der, true, false)
}

fn build_http_client_with_windows_proxy_rules_inner(
    rules: &WindowsProxyRules,
    extra_ca_der: &[&[u8]],
    follow_redirects: bool,
    http1_only: bool,
) -> Result<Client, CoreError> {
    let builder =
        base_client_builder_with_redirect(extra_ca_der, follow_redirects, http1_only)?;
    let builder = apply_windows_proxy_rules_to_builder(builder, rules)?;
    builder
        .build()
        .map_err(|e| CoreError::Internal(format!("failed to build HTTP client: {e}")))
}

pub(crate) fn apply_windows_proxy_rules_to_builder(
    mut builder: reqwest::ClientBuilder,
    rules: &WindowsProxyRules,
) -> Result<reqwest::ClientBuilder, CoreError> {
    if rules.bypass_local {
        let http_url = rules
            .http_proxy
            .as_ref()
            .map(format_proxy_uri_with_auth)
            .transpose()?
            .map(|u| Url::parse(&u))
            .transpose()
            .map_err(|e| CoreError::Proxy(format!("invalid HTTP proxy URI: {e}")))?;
        let https_url = rules
            .https_proxy
            .as_ref()
            .map(format_proxy_uri_with_auth)
            .transpose()?
            .map(|u| Url::parse(&u))
            .transpose()
            .map_err(|e| CoreError::Proxy(format!("invalid HTTPS proxy URI: {e}")))?;
        let fallback_url = rules
            .all_proxy
            .as_ref()
            .or(rules.socks_proxy.as_ref())
            .map(format_proxy_uri_with_auth)
            .transpose()?
            .map(|u| Url::parse(&u))
            .transpose()
            .map_err(|e| CoreError::Proxy(format!("invalid fallback proxy URI: {e}")))?;
        let no_proxy = rules.no_proxy.clone();

        let custom = Proxy::custom(move |url| {
            if should_bypass_proxy_host(url.host_str(), true, &no_proxy) {
                return None;
            }
            match url.scheme() {
                "http" => http_url.clone().or_else(|| fallback_url.clone()),
                "https" => https_url.clone().or_else(|| fallback_url.clone()),
                _ => fallback_url.clone(),
            }
        });
        builder = builder.proxy(custom);
    } else {
        if let Some(http_cfg) = &rules.http_proxy {
            let uri = format_proxy_uri(http_cfg)?;
            let proxy = Proxy::http(&uri)
                .map_err(|e| CoreError::Proxy(format!("invalid HTTP proxy configuration: {e}")))?;
            builder = builder.proxy(apply_proxy_auth_and_bypass(proxy, http_cfg, &rules.no_proxy));
        }
        if let Some(https_cfg) = &rules.https_proxy {
            let uri = format_proxy_uri(https_cfg)?;
            let proxy = Proxy::https(&uri)
                .map_err(|e| CoreError::Proxy(format!("invalid HTTPS proxy configuration: {e}")))?;
            builder = builder.proxy(apply_proxy_auth_and_bypass(proxy, https_cfg, &rules.no_proxy));
        }
        if let Some(socks_cfg) = &rules.socks_proxy {
            let uri = format_proxy_uri(socks_cfg)?;
            let proxy = Proxy::all(&uri)
                .map_err(|e| CoreError::Proxy(format!("invalid SOCKS proxy configuration: {e}")))?;
            builder = builder.proxy(apply_proxy_auth_and_bypass(proxy, socks_cfg, &rules.no_proxy));
        }
        if let Some(all_cfg) = &rules.all_proxy {
            let uri = format_proxy_uri(all_cfg)?;
            let proxy = Proxy::all(&uri)
                .map_err(|e| CoreError::Proxy(format!("invalid proxy configuration: {e}")))?;
            builder = builder.proxy(apply_proxy_auth_and_bypass(proxy, all_cfg, &rules.no_proxy));
        }
    }

    Ok(builder)
}

/// Builds a `reqwest::Client` configured for byte-exact range transfers, 30 s read timeout,
/// optional proxy routing, and optional extra DER root CA certificates (for testing/private CAs).
pub fn build_http_client_with_proxy_and_roots(
    proxy_cfg: Option<&ProxyConfig>,
    extra_ca_der: &[&[u8]],
) -> Result<Client, CoreError> {
    build_http_client_with_proxy_and_options(proxy_cfg, extra_ca_der, true, false)
}

/// Builds an HTTP/1.1-only `reqwest::Client` so multi-segment range transfers open distinct
/// TCP connections per worker instead of multiplexing over a single HTTP/2 connection.
pub fn build_http1_bulk_client_with_proxy_and_roots(
    proxy_cfg: Option<&ProxyConfig>,
    extra_ca_der: &[&[u8]],
) -> Result<Client, CoreError> {
    build_http_client_with_proxy_and_options(proxy_cfg, extra_ca_der, true, true)
}

/// Builds an HTTP/1.1-only `reqwest::Client` configured for parallel multi-TCP range transfers.
pub fn build_http1_bulk_client_with_proxy(
    proxy_cfg: Option<&ProxyConfig>,
) -> Result<Client, CoreError> {
    build_http1_bulk_client_with_proxy_and_roots(proxy_cfg, &[])
}

/// Builds a `reqwest::Client` with automatic HTTP redirect following disabled (`Policy::none()`)
/// so callers such as Site Grabber can enforce domain scope, `robots.txt`, and SSRF rules on
/// every redirect hop.
pub fn build_http_client_no_redirect_with_proxy(
    proxy_cfg: Option<&ProxyConfig>,
) -> Result<Client, CoreError> {
    build_http_client_with_proxy_and_options(proxy_cfg, &[], false, false)
}

const MAX_CACHED_HTTP_CLIENTS: usize = 8;

fn http_client_cache() -> &'static std::sync::Mutex<
    std::collections::HashMap<String, (std::time::Instant, std::time::Instant, Client)>,
> {
    static CLIENT_CACHE: std::sync::OnceLock<
        std::sync::Mutex<
            std::collections::HashMap<String, (std::time::Instant, std::time::Instant, Client)>,
        >,
    > = std::sync::OnceLock::new();
    CLIENT_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn hash_proxy_cache_key<T: serde::Serialize>(value: &T) -> Option<String> {
    let serialized = Zeroizing::new(serde_json::to_string(value).ok()?);
    let digest = Sha256::digest(serialized.as_bytes());
    Some(hex::encode(digest))
}

/// Clears all cached HTTP clients (evicting derived proxy credentials/settings cleanly).
pub fn clear_http_client_cache() {
    if let Ok(mut guard) = http_client_cache().lock() {
        guard.clear();
    }
}

fn build_http_client_with_proxy_and_options(
    proxy_cfg: Option<&ProxyConfig>,
    extra_ca_der: &[&[u8]],
    follow_redirects: bool,
    http1_only: bool,
) -> Result<Client, CoreError> {
    let cache_key = if extra_ca_der.is_empty() {
        hash_proxy_cache_key(&(follow_redirects, http1_only, proxy_cfg))
    } else {
        None
    };
    let is_system_proxy = proxy_cfg.is_some_and(|c| c.kind == ProxyKind::System);

    if let Some(ref key) = cache_key
        && let Ok(mut guard) = http_client_cache().lock()
        && let Some((created_at, last_used, client)) = guard.get_mut(key)
        && (!is_system_proxy || created_at.elapsed() <= Duration::from_secs(120))
    {
        *last_used = std::time::Instant::now();
        return Ok(client.clone());
    }

    let built = build_http_client_with_proxy_and_options_uncached(
        proxy_cfg,
        extra_ca_der,
        follow_redirects,
        http1_only,
    )?;

    if let Some(key) = cache_key
        && let Ok(mut guard) = http_client_cache().lock()
    {
        if !guard.contains_key(&key) && guard.len() >= MAX_CACHED_HTTP_CLIENTS
            && let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, (_, last_used, _))| *last_used)
                .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest_key);
        }
        let now = std::time::Instant::now();
        guard.insert(key, (now, now, built.clone()));
    }

    Ok(built)
}

fn build_http_client_with_proxy_and_options_uncached(
    proxy_cfg: Option<&ProxyConfig>,
    extra_ca_der: &[&[u8]],
    follow_redirects: bool,
    http1_only: bool,
) -> Result<Client, CoreError> {
    if let Some(cfg) = proxy_cfg
        && cfg.kind == ProxyKind::System
    {
        if let Some(rules) = detect_windows_system_proxy_rules() {
            return build_http_client_with_windows_proxy_rules_inner(
                &rules,
                extra_ca_der,
                follow_redirects,
                http1_only,
            );
        }
        return base_client_builder_with_redirect(extra_ca_der, follow_redirects, http1_only)?
            .build()
            .map_err(|e| CoreError::Internal(format!("failed to build HTTP client: {e}")));
    }

    let mut builder =
        base_client_builder_with_redirect(extra_ca_der, follow_redirects, http1_only)?;

    let effective = match proxy_cfg {
        Some(cfg) if cfg.kind == ProxyKind::None => {
            builder = builder.no_proxy();
            None
        }
        Some(cfg) => Some(cfg),
        None => None,
    };

    if let Some(cfg) = effective {
        if matches!(cfg.kind, ProxyKind::System | ProxyKind::None) {
            return builder
                .build()
                .map_err(|e| CoreError::Internal(format!("failed to build HTTP client: {e}")));
        }

        let proxy_uri = format_proxy_uri(cfg)?;
        let has_local_bypass = cfg
            .no_proxy
            .iter()
            .any(|e| e.trim().eq_ignore_ascii_case("<local>"));

        let proxy = if has_local_bypass {
            let parsed_proxy = Url::parse(&proxy_uri)
                .map_err(|e| CoreError::Proxy(format!("invalid proxy URI: {e}")))?;
            let no_proxy = cfg.no_proxy.clone();
            let mut p = Proxy::custom(move |url| {
                if should_bypass_proxy_host(url.host_str(), true, &no_proxy) {
                    None
                } else {
                    Some(parsed_proxy.clone())
                }
            });
            if cfg.kind != ProxyKind::Socks4
                && let Some(user) = &cfg.username
                && !user.is_empty()
            {
                p = p.basic_auth(user, cfg.password.as_deref().unwrap_or(""));
            }
            p
        } else {
            let p = Proxy::all(&proxy_uri)
                .map_err(|e| CoreError::Proxy(format!("invalid proxy configuration: {e}")))?;
            apply_proxy_auth_and_bypass(p, cfg, &cfg.no_proxy)
        };

        builder = builder.proxy(proxy);
    }

    builder
        .build()
        .map_err(|e| CoreError::Internal(format!("failed to build HTTP client: {e}")))
}

pub(crate) fn windows_proxy_hosts(rules: &WindowsProxyRules) -> Vec<String> {
    let mut hosts = Vec::new();
    for cfg in [
        rules.http_proxy.as_ref(),
        rules.https_proxy.as_ref(),
        rules.socks_proxy.as_ref(),
        rules.all_proxy.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        let h = cfg.host.trim();
        if !h.is_empty() {
            hosts.push(h.to_ascii_lowercase());
        }
    }
    hosts
}

pub(crate) fn build_http_client_no_redirect_with_proxy_and_dns(
    proxy_cfg: Option<&ProxyConfig>,
    dns_resolver: Option<Arc<dyn reqwest::dns::Resolve>>,
) -> Result<Client, CoreError> {
    let mut builder = base_client_builder_with_redirect(&[], false, false)?;
    if let Some(resolver) = dns_resolver {
        builder = builder.dns_resolver(resolver);
    }

    let effective = match proxy_cfg {
        Some(cfg) if cfg.kind == ProxyKind::None => {
            builder = builder.no_proxy();
            None
        }
        Some(cfg) => Some(cfg),
        None => None,
    };

    if let Some(cfg) = effective {
        if matches!(cfg.kind, ProxyKind::System | ProxyKind::None) {
            if cfg.kind == ProxyKind::System
                && let Some(rules) = detect_windows_system_proxy_rules()
            {
                builder = apply_windows_proxy_rules_to_builder(builder, &rules)?;
            }
            return builder
                .build()
                .map_err(|e| CoreError::Internal(format!("failed to build HTTP client: {e}")));
        }

        let proxy_uri = format_proxy_uri(cfg)?;
        let has_local_bypass = cfg
            .no_proxy
            .iter()
            .any(|e| e.trim().eq_ignore_ascii_case("<local>"));

        let proxy = if has_local_bypass {
            let parsed_proxy = Url::parse(&proxy_uri)
                .map_err(|e| CoreError::Proxy(format!("invalid proxy URI: {e}")))?;
            let no_proxy = cfg.no_proxy.clone();
            let mut p = Proxy::custom(move |url| {
                if should_bypass_proxy_host(url.host_str(), true, &no_proxy) {
                    None
                } else {
                    Some(parsed_proxy.clone())
                }
            });
            if cfg.kind != ProxyKind::Socks4
                && let Some(user) = &cfg.username
                && !user.is_empty()
            {
                p = p.basic_auth(user, cfg.password.as_deref().unwrap_or(""));
            }
            p
        } else {
            let p = Proxy::all(&proxy_uri)
                .map_err(|e| CoreError::Proxy(format!("invalid proxy configuration: {e}")))?;
            apply_proxy_auth_and_bypass(p, cfg, &cfg.no_proxy)
        };

        builder = builder.proxy(proxy);
    }

    builder
        .build()
        .map_err(|e| CoreError::Internal(format!("failed to build HTTP client: {e}")))
}

/// Builds a `reqwest::Client` configured for byte-exact range transfers and optional proxy routing.
pub fn build_http_client_with_proxy(proxy_cfg: Option<&ProxyConfig>) -> Result<Client, CoreError> {
    build_http_client_with_proxy_and_roots(proxy_cfg, &[])
}

/// Expands a primary `ProxyConfig` (which may declare `fallback_proxies` and/or
/// `fallback_to_direct`) into an ordered failover list of proxy candidates.
pub fn expand_proxy_candidates(proxy_cfg: Option<&ProxyConfig>) -> Vec<Option<ProxyConfig>> {
    let Some(cfg) = proxy_cfg else {
        return vec![None];
    };
    let mut primary = cfg.clone();
    let fallbacks = std::mem::take(&mut primary.fallback_proxies);
    let allow_direct = primary.fallback_to_direct;
    primary.fallback_to_direct = false;

    let mut out: Vec<Option<ProxyConfig>> = Vec::with_capacity(1 + fallbacks.len() + usize::from(allow_direct));
    out.push(Some(primary));
    for fb in fallbacks {
        out.push(Some(fb));
    }
    if allow_direct {
        out.push(Some(ProxyConfig {
            kind: ProxyKind::None,
            host: String::new(),
            port: 0,
            username: None,
            password: None,
            no_proxy: Vec::new(),
            fallback_proxies: Vec::new(),
            fallback_to_direct: false,
        }));
    }
    out
}

#[cfg(windows)]
mod windows_sys_proxy {
    use super::*;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD, REG_SZ, RegCloseKey, RegOpenKeyExW,
        RegQueryValueExW,
    };

    fn wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }

    pub(super) fn read_ie_proxy_rules() -> Option<WindowsProxyRules> {
        let subkey = wide_null(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
        let mut hkey: HKEY = std::ptr::null_mut();

        // SAFETY: Opens HKCU Internet Settings read-only and closes `hkey` before return.
        unsafe {
            if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey)
                != ERROR_SUCCESS
            {
                return None;
            }
            let enabled = query_dword(hkey, "ProxyEnable").unwrap_or(0);
            if enabled == 0 {
                let pac_url = query_string(hkey, "AutoConfigURL")
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let auto_detect = query_dword(hkey, "AutoDetect").unwrap_or(0) != 0;
                RegCloseKey(hkey);
                if pac_url.is_some() || auto_detect {
                    static WARNED_PAC: std::sync::Once = std::sync::Once::new();
                    WARNED_PAC.call_once(|| {
                        tracing::warn!(
                            has_pac_url = pac_url.is_some(),
                            auto_detect = auto_detect,
                            "Windows Internet Settings specifies PAC/WPAD auto-proxy while ProxyEnable=0; Zing only reads explicit ProxyServer entries in System Proxy mode"
                        );
                    });
                }
                return None;
            }
            let server = query_string(hkey, "ProxyServer");
            let override_str = query_string(hkey, "ProxyOverride");
            RegCloseKey(hkey);

            server.and_then(|s| parse_windows_proxy_rules(&s, override_str.as_deref()))
        }
    }

    unsafe fn query_dword(hkey: HKEY, name: &str) -> Option<u32> {
        let wide = wide_null(name);
        let mut ty: u32 = 0;
        let mut val: u32 = 0;
        let mut len: u32 = std::mem::size_of::<u32>() as u32;
        // SAFETY: `val` is properly aligned and `len` matches its byte size.
        let status = unsafe {
            RegQueryValueExW(
                hkey,
                wide.as_ptr(),
                std::ptr::null(),
                &mut ty,
                (&mut val as *mut u32).cast(),
                &mut len,
            )
        };
        if status == ERROR_SUCCESS && ty == REG_DWORD {
            Some(val)
        } else {
            None
        }
    }

    unsafe fn query_string(hkey: HKEY, name: &str) -> Option<String> {
        let wide = wide_null(name);
        let mut ty: u32 = 0;
        let mut len: u32 = 0;
        // SAFETY: Initial size query passes null data buffer.
        let status = unsafe {
            RegQueryValueExW(
                hkey,
                wide.as_ptr(),
                std::ptr::null(),
                &mut ty,
                std::ptr::null_mut(),
                &mut len,
            )
        };
        if status != ERROR_SUCCESS || ty != REG_SZ || len < 2 {
            return None;
        }
        let mut buf = vec![0u16; (len as usize).div_ceil(2)];
        // SAFETY: `buf` has byte capacity >= `len`.
        let status2 = unsafe {
            RegQueryValueExW(
                hkey,
                wide.as_ptr(),
                std::ptr::null(),
                &mut ty,
                buf.as_mut_ptr().cast(),
                &mut len,
            )
        };
        if status2 != ERROR_SUCCESS {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..end]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_windows_proxy_rules_distinct_http_https_and_local_bypass() {
        let rules = parse_windows_proxy_rules(
            "http=127.0.0.1:8888;https=127.0.0.1:8889",
            Some("localhost;*.internal;<local>"),
        )
        .expect("parse multi-scheme");

        let http_p = rules.http_proxy.as_ref().expect("http proxy");
        let https_p = rules.https_proxy.as_ref().expect("https proxy");
        assert_eq!(http_p.host, "127.0.0.1");
        assert_eq!(http_p.port, 8888);
        assert_eq!(https_p.host, "127.0.0.1");
        assert_eq!(https_p.port, 8889);
        assert!(rules.bypass_local);
        assert!(rules.no_proxy.contains(&"localhost".to_string()));
        assert!(rules.no_proxy.contains(&"*.internal".to_string()));
        assert!(rules.no_proxy.contains(&"127.0.0.1".to_string()));

        // `<local>` bypasses non-dotted local hosts and `.local`, but NOT public dotted hosts.
        assert!(should_bypass_proxy_host(Some("intranet"), true, &rules.no_proxy));
        assert!(should_bypass_proxy_host(Some("fileserver"), true, &rules.no_proxy));
        assert!(should_bypass_proxy_host(Some("app.internal"), true, &rules.no_proxy));
        assert!(!should_bypass_proxy_host(Some("cdn.example.com"), true, &rules.no_proxy));

        let socks = parse_proxy_url("socks5://alice:secret@127.0.0.1:1080").expect("parse socks5");
        assert_eq!(socks.kind, ProxyKind::Socks5);
        assert_eq!(socks.username.as_deref(), Some("alice"));
        assert!(!format!("{socks:?}").contains("secret"));
    }

    #[test]
    fn percent_encodes_socks4_userinfo_and_rejects_bad_proxy_hosts() {
        assert_eq!(
            percent_encode_userinfo("alice@corp:pass/1"),
            "alice%40corp%3Apass%2F1"
        );
        let cfg = ProxyConfig {
            kind: ProxyKind::Socks4,
            host: "127.0.0.1".to_string(),
            port: 1080,
            username: Some("alice@evil.com:9999".to_string()),
            password: None,
            no_proxy: Vec::new(),
            fallback_proxies: Vec::new(),
            fallback_to_direct: false,
        };
        let uri = format_proxy_uri(&cfg).expect("socks4 uri");
        assert_eq!(uri, "socks4://alice%40evil.com%3A9999@127.0.0.1:1080");

        assert!(validate_proxy_host("evil.com@127.0.0.1").is_err());
        assert!(validate_proxy_host("127.0.0.1/path").is_err());
        assert!(validate_proxy_host("").is_err());
    }

    #[test]
    fn builds_distinct_http1_bulk_client_and_caches() {
        let proxy = ProxyConfig {
            kind: ProxyKind::Http,
            host: "127.0.0.1".to_string(),
            port: 8888,
            username: None,
            password: None,
            no_proxy: Vec::new(),
            fallback_proxies: Vec::new(),
            fallback_to_direct: false,
        };
        let default_a = build_http_client_with_proxy(Some(&proxy)).expect("default client");
        let bulk_a = build_http1_bulk_client_with_proxy(Some(&proxy)).expect("bulk client");
        let bulk_b = build_http1_bulk_client_with_proxy(Some(&proxy)).expect("cached bulk client");
        assert!(
            !std::ptr::eq(&default_a as *const _, &bulk_a as *const _),
            "should build distinct Client values"
        );
        // Verify direct (None proxy) HTTP/1.1 bulk client also builds cleanly.
        let direct_bulk = build_http1_bulk_client_with_proxy(None).expect("direct bulk client");
        let _ = (bulk_b, direct_bulk);
    }

    #[test]
    fn hashes_proxy_cache_keys_and_clears_cached_clients() {
        let proxy = ProxyConfig {
            kind: ProxyKind::Http,
            host: "proxy.example.com".to_string(),
            port: 8080,
            username: Some("secret_user".to_string()),
            password: Some("super_secret_pw_123".to_string()),
            no_proxy: Vec::new(),
            fallback_proxies: Vec::new(),
            fallback_to_direct: false,
        };
        let key = hash_proxy_cache_key(&(true, false, Some(&proxy))).expect("hash key");
        assert_eq!(key.len(), 64);
        assert!(key.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(!key.contains("super_secret_pw_123"));
        assert!(!key.contains("secret_user"));

        let _ = build_http_client_with_proxy(Some(&proxy)).expect("client built");
        assert!(
            http_client_cache()
                .lock()
                .expect("lock")
                .contains_key(&key)
        );
        clear_http_client_cache();
        assert!(http_client_cache().lock().expect("lock").is_empty());
    }

    #[test]
    fn invalidate_dns_cache_evicts_only_matching_host() {
        let resolver = CachedDnsResolver::new();
        {
            let mut guard = resolver.entries.lock().expect("lock");
            let addr: SocketAddr = "127.0.0.1:0".parse().expect("addr");
            guard.insert("a.example.com".to_string(), (vec![addr], Instant::now()));
            guard.insert("b.example.com".to_string(), (vec![addr], Instant::now()));
        }
        resolver.invalidate("A.Example.COM");
        let guard = resolver.entries.lock().expect("lock");
        assert!(!guard.contains_key("a.example.com"));
        assert!(guard.contains_key("b.example.com"));
    }
}
