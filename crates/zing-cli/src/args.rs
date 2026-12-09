use std::net::Ipv6Addr;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use zing_ipc::{CategoryKind, FtpMode, ProxyConfig, ProxyKind, SeedingMode, SeedingPolicy, sanitize_error_text};

/// Normalized CLI representation supporting both IDM-style slash flags (`/d`, `/p`, `/f`, `/n`, `/q`, `/s`, `/a`)
/// and modern long options (`--limit`, `--segments`, `--category`, `--proxy`) and subcommands.
#[derive(Debug, Parser)]
#[command(
    about = "Zing Download Manager CLI (IDM-compatible /d /p /f /n /q /s + modern subcommands)",
    version,
    subcommand_precedence_over_arg = true
)]
pub struct CliArgs {
    /// Download URL, magnet URI, or `.torrent` file path (also accepted via IDM `/d <URL>`)
    #[arg(long = "url", allow_hyphen_values = true)]
    pub url: Option<String>,

    /// Optional positional download URL, magnet URI, or local `.torrent` file path
    #[arg(conflicts_with = "url")]
    pub input: Option<String>,

    /// Destination directory (also accepted via IDM `/p <local_path>`)
    #[arg(long = "path", allow_hyphen_values = true)]
    pub local_path: Option<PathBuf>,

    /// Destination filename (also accepted via IDM `/f <local_filename>`)
    #[arg(long = "filename", allow_hyphen_values = true)]
    pub local_filename: Option<String>,

    /// Silent mode (IDM `/n`)
    #[arg(long = "silent")]
    pub silent: bool,

    /// Quit after finishing download(s) (IDM `/q`)
    #[arg(long = "quit")]
    pub quit_after_done: bool,

    /// Start main queue (IDM `/s`)
    #[arg(long = "start-queue")]
    pub start_main_queue: bool,

    /// Add to queue without starting immediately (IDM `/a`)
    #[arg(long = "add-only")]
    pub add_only: bool,

    /// Speed limit in bytes/sec or human suffix (e.g. `512K`, `2M`, `off`)
    #[arg(long = "limit")]
    pub limit: Option<String>,

    /// Number of parallel segments (1–32)
    #[arg(long = "segments", short = 'c')]
    pub segments: Option<u32>,

    /// Category override (`compressed`, `documents`, `music`, `programs`, `video`, `general`)
    #[arg(long = "category")]
    pub category: Option<String>,

    /// Proxy URL (`http://`, `https://`, `socks4://`, `socks5://`, `system`, `none`)
    #[arg(long = "proxy")]
    pub proxy: Option<String>,

    /// FTP data mode (`passive` or `active`)
    #[arg(long = "ftp-mode", default_value = "passive")]
    pub ftp_mode: String,

    /// Override Windows Named Pipe path (for isolated daemon instances/tests)
    #[arg(long = "pipe")]
    pub pipe_name: Option<String>,

    /// Override SQLite state database path when running headlessly
    #[arg(long = "db")]
    pub db_path: Option<PathBuf>,

    /// Wait for transfer completion before exiting
    #[arg(long = "wait")]
    pub wait: bool,

    /// Optional timeout in seconds when waiting for transfers to finish (unlimited when omitted)
    #[arg(long = "timeout")]
    pub timeout_secs: Option<u64>,

    /// BitTorrent: seed after completion until reaching this upload/download ratio (e.g. `1.5`)
    #[arg(long = "seed-ratio", conflicts_with = "no_seed")]
    pub seed_ratio: Option<f64>,

    /// BitTorrent: seed after completion for up to this many seconds
    #[arg(long = "seed-time", conflicts_with_all = ["no_seed", "seed_ratio"])]
    pub seed_time: Option<u64>,

    /// BitTorrent: stop immediately upon completing 100% of selected files (`StopAt100`)
    #[arg(long = "no-seed")]
    pub no_seed: bool,

    /// BitTorrent: prioritize pieces sequentially from start to end
    #[arg(long = "sequential")]
    pub sequential: bool,

    /// BitTorrent: comma-separated zero-based file indices to download (e.g. `0,2,5`)
    #[arg(long = "files", value_delimiter = ',')]
    pub files: Vec<u32>,

    /// Run a headless Zing engine + Named Pipe IPC daemon (alias for `daemon` subcommand)
    #[arg(long = "daemon")]
    pub daemon: bool,

    #[command(subcommand)]
    pub command: Option<CliSubcommand>,
}

impl CliArgs {
    /// Returns the explicit `--url`/`/d` argument or positional `<input>` fallback.
    pub fn target_url(&self) -> Option<&str> {
        self.url.as_deref().or(self.input.as_deref())
    }

    /// Returns `true` when any BitTorrent-specific transfer option was passed.
    pub fn has_torrent_flags(&self) -> bool {
        self.no_seed
            || self.seed_ratio.is_some()
            || self.seed_time.is_some()
            || self.sequential
            || !self.files.is_empty()
    }

    /// Resolves an explicit CLI `--seed-ratio` / `--seed-time` / `--no-seed` policy override.
    pub fn resolve_seeding_policy(&self) -> Result<Option<SeedingPolicy>> {
        if self.no_seed {
            return Ok(Some(SeedingPolicy {
                mode: SeedingMode::StopAt100,
                ratio_limit_percent: 100,
                time_limit_secs: 0,
            }));
        }
        if let Some(ratio) = self.seed_ratio {
            if !ratio.is_finite() || ratio < 0.0 {
                bail!("--seed-ratio must be a finite non-negative number (got {ratio})");
            }
            let pct = (ratio * 100.0).round() as u32;
            if pct == 0 {
                return Ok(Some(SeedingPolicy {
                    mode: SeedingMode::StopAt100,
                    ratio_limit_percent: 100,
                    time_limit_secs: 0,
                }));
            }
            return Ok(Some(SeedingPolicy {
                mode: SeedingMode::SeedUntilRatio,
                ratio_limit_percent: pct.clamp(1, 10_000),
                time_limit_secs: 3600,
            }));
        }
        if let Some(secs) = self.seed_time {
            return Ok(Some(SeedingPolicy {
                mode: SeedingMode::SeedUntilTime,
                ratio_limit_percent: 100,
                time_limit_secs: secs,
            }));
        }
        Ok(None)
    }
}

#[derive(Debug, Subcommand)]
pub enum CliSubcommand {
    /// List persisted downloads
    List,
    /// Pause a download by UUID
    Pause { id: String },
    /// Resume a download by UUID
    Resume { id: String },
    /// Remove a download by UUID
    Remove {
        id: String,
        #[arg(long)]
        delete_file: bool,
    },
    /// Inspect entries inside a remote `.zip` / ZIP64 archive using Range requests
    ZipPreview { url: String },
    /// Inspect metadata and file list of a `.torrent` file, URL, or `magnet:` URI
    TorrentPreview { input: String },
    /// Run a headless Zing engine + Named Pipe IPC daemon
    Daemon,
}

/// Translates classic Windows IDM slash switches (`/d`, `/p`, `/f`, `/n`, `/q`, `/s`, `/a`, case-insensitive)
/// into normalized long flags before parsing with `clap`.
///
/// Tokens immediately following value-taking flags (`/d`, `/p`, `/f`, `--url`, `--path`, `--filename`,
/// `--db`, `--pipe`, `--limit`, `--segments`, `-c`, `--category`, `--proxy`, `--ftp-mode`, `--timeout`)
/// or after `--` are passed through verbatim so values like `/n` or `/s` are never rewritten as flags.
pub fn normalize_idm_args<I, S>(raw_args: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut out = Vec::new();
    let mut iter = raw_args.into_iter().map(Into::into);
    if let Some(bin) = iter.next() {
        out.push(bin);
    }

    let mut expect_value = false;
    let mut after_double_dash = false;

    for token in iter {
        if after_double_dash || expect_value {
            out.push(token);
            expect_value = false;
            continue;
        }

        if token == "--" {
            out.push(token);
            after_double_dash = true;
            continue;
        }

        let lower = token.to_ascii_lowercase();
        match lower.as_str() {
            "/d" => {
                out.push("--url".to_string());
                expect_value = true;
            }
            "/p" => {
                out.push("--path".to_string());
                expect_value = true;
            }
            "/f" => {
                out.push("--filename".to_string());
                expect_value = true;
            }
            "/n" => out.push("--silent".to_string()),
            "/q" => out.push("--quit".to_string()),
            "/s" => out.push("--start-queue".to_string()),
            "/a" => out.push("--add-only".to_string()),
            "--url" | "--path" | "--filename" | "--db" | "--pipe" | "--limit" | "--segments"
            | "-c" | "--category" | "--proxy" | "--ftp-mode" | "--timeout" | "--seed-ratio"
            | "--seed-time" | "--files" => {
                out.push(token);
                expect_value = true;
            }
            _ => out.push(token),
        }
    }
    out
}

/// Parses raw argv (including IDM slash flags) into `CliArgs`.
pub fn parse_cli_args<I, S>(raw_args: I) -> Result<CliArgs>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let normalized = normalize_idm_args(raw_args);
    CliArgs::try_parse_from(normalized).map_err(anyhow::Error::from)
}

/// Parses a human-friendly bandwidth string (`512K`, `2M`, `1.5MB`, `1048576`, `off`, `0`)
/// into `Option<u64>` bytes/sec (`None` = unlimited).
pub fn parse_rate_limit(raw: &str) -> Result<Option<u64>> {
    let s = raw.trim().to_ascii_uppercase();
    if s.is_empty() || s == "OFF" || s == "NONE" || s == "0" || s == "UNLIMITED" {
        return Ok(None);
    }

    let (num_part, mult): (&str, f64) = if let Some(n) = s.strip_suffix("GB/S").or_else(|| s.strip_suffix("GB")).or_else(|| s.strip_suffix('G')) {
        (n, 1024.0 * 1024.0 * 1024.0)
    } else if let Some(n) = s.strip_suffix("MB/S").or_else(|| s.strip_suffix("MB")).or_else(|| s.strip_suffix('M')) {
        (n, 1024.0 * 1024.0)
    } else if let Some(n) = s.strip_suffix("KB/S").or_else(|| s.strip_suffix("KB")).or_else(|| s.strip_suffix('K')) {
        (n, 1024.0)
    } else if let Some(n) = s.strip_suffix("B/S").or_else(|| s.strip_suffix('B')) {
        (n, 1.0)
    } else {
        (s.as_str(), 1.0)
    };

    let val: f64 = num_part
        .trim()
        .parse()
        .with_context(|| format!("invalid speed limit value '{raw}'"))?;
    if !val.is_finite() || val < 0.0 {
        bail!("speed limit must be non-negative: '{raw}'");
    }
    let scaled = val * mult;
    if !scaled.is_finite() || scaled > u64::MAX as f64 {
        bail!("speed limit overflows u64 bytes/sec: '{raw}'");
    }
    let bps = scaled.round() as u64;
    if bps == 0 {
        Ok(None)
    } else {
        Ok(Some(bps))
    }
}

/// Parses a category string into `CategoryKind`.
pub fn parse_category(raw: &str) -> Result<CategoryKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "compressed" | "archive" | "archives" => Ok(CategoryKind::Compressed),
        "documents" | "document" | "docs" => Ok(CategoryKind::Documents),
        "music" | "audio" => Ok(CategoryKind::Music),
        "programs" | "program" | "apps" => Ok(CategoryKind::Programs),
        "video" | "videos" => Ok(CategoryKind::Video),
        "general" | "other" => Ok(CategoryKind::General),
        other => bail!("unknown category '{other}'"),
    }
}

/// Parses `--ftp-mode` (`passive` | `active`).
pub fn parse_ftp_mode(raw: &str) -> Result<FtpMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "passive" | "pasv" | "epsv" => Ok(FtpMode::Passive),
        "active" | "port" => Ok(FtpMode::Active),
        other => bail!("invalid ftp-mode '{other}' (expected 'passive' or 'active')"),
    }
}

fn percent_decode_str(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push(((hi << 4) | lo) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses a proxy URI (`http://`, `https://`, `socks4://`, `socks4a://`, `socks5://`, `socks5h://`, `system`, `none`)
/// into a `ProxyConfig` without pulling `zing-core` into `zing-cli`.
pub fn parse_proxy_url(raw: &str) -> Result<ProxyConfig> {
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

    let url = url::Url::parse(trimmed)
        .map_err(|e| anyhow::anyhow!("invalid proxy URL: {}", sanitize_error_text(&e.to_string())))?;
    let kind = match url.scheme().to_ascii_lowercase().as_str() {
        "http" => ProxyKind::Http,
        "https" => ProxyKind::Https,
        "socks4" | "socks4a" => ProxyKind::Socks4,
        "socks5" | "socks5h" => ProxyKind::Socks5,
        other => bail!("unsupported proxy scheme '{other}'"),
    };

    let host = url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("proxy URL missing host"))?
        .trim_matches(['[', ']'])
        .to_string();
    if host.is_empty()
        || host
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '@' | '/' | '\\' | '?' | '#'))
    {
        bail!("proxy host contains forbidden URI characters: '{host}'");
    }
    if host.parse::<Ipv6Addr>().is_err() && host.contains(':') {
        bail!("proxy host contains invalid colon: '{host}'");
    }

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
        Some(percent_decode_str(url.username()))
    };
    let password = url.password().map(percent_decode_str);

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_idm_slash_arguments_and_modern_flags() {
        let args = parse_cli_args([
            "idmctl",
            "/d",
            "https://example.com/archive.zip",
            "/p",
            r"C:\Downloads",
            "/f",
            "custom.zip",
            "/n",
            "/q",
            "/s",
            "--limit",
            "2.5M",
            "--segments",
            "16",
            "--category",
            "compressed",
        ])
        .expect("parse IDM args");

        assert_eq!(args.url.as_deref(), Some("https://example.com/archive.zip"));
        assert_eq!(args.local_path, Some(PathBuf::from(r"C:\Downloads")));
        assert_eq!(args.local_filename.as_deref(), Some("custom.zip"));
        assert!(args.silent);
        assert!(args.quit_after_done);
        assert!(args.start_main_queue);
        assert_eq!(args.segments, Some(16));
        assert_eq!(
            parse_rate_limit(args.limit.as_deref().expect("limit")).expect("rate"),
            Some(2_621_440)
        );
        assert_eq!(
            parse_category(args.category.as_deref().expect("cat")).expect("cat"),
            CategoryKind::Compressed
        );
    }

    #[test]
    fn normalize_idm_args_preserves_values_following_value_taking_flags() {
        // `/f /n` must set filename = "/n" and NOT flip silent=true!
        let args1 = parse_cli_args([
            "idmctl",
            "/d",
            "https://example.com/file.bin",
            "/f",
            "/n",
            "/p",
            "/s",
            "--db",
            "/q",
            "--pipe",
            "/a",
            "--timeout",
            "45",
        ])
        .expect("parse values matching flag tokens");

        assert_eq!(args1.url.as_deref(), Some("https://example.com/file.bin"));
        assert_eq!(args1.local_filename.as_deref(), Some("/n"));
        assert_eq!(args1.local_path, Some(PathBuf::from("/s")));
        assert_eq!(args1.db_path, Some(PathBuf::from("/q")));
        assert_eq!(args1.pipe_name.as_deref(), Some("/a"));
        assert_eq!(args1.timeout_secs, Some(45));
        assert!(!args1.silent, "/n after /f must not set silent");
        assert!(!args1.start_main_queue, "/s after /p must not set start_main_queue");
        assert!(!args1.quit_after_done, "/q after --db must not set quit_after_done");
        assert!(!args1.add_only, "/a after --pipe must not set add_only");

        // Long flag variants `--url`, `--path`, `--filename` also protect following tokens.
        let args2 = parse_cli_args([
            "idmctl",
            "--url",
            "https://example.com/a",
            "--filename",
            "/s",
            "--path",
            "/n",
            "/a",
            "/s",
            "/q",
        ])
        .expect("parse long flags");
        assert_eq!(args2.local_filename.as_deref(), Some("/s"));
        assert_eq!(args2.local_path, Some(PathBuf::from("/n")));
        assert!(!args2.silent);
        assert!(args2.add_only);
        assert!(args2.start_main_queue);
        assert!(args2.quit_after_done);
    }

    #[test]
    fn parses_torrent_flags_and_positional_input() {
        let a1 = parse_cli_args([
            "zing",
            "/d",
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
            "--no-seed",
            "--sequential",
        ])
        .expect("parse magnet + --no-seed");
        assert_eq!(
            a1.target_url(),
            Some("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567")
        );
        assert!(a1.no_seed);
        assert!(a1.sequential);
        assert_eq!(
            a1.resolve_seeding_policy().unwrap(),
            Some(SeedingPolicy {
                mode: SeedingMode::StopAt100,
                ratio_limit_percent: 100,
                time_limit_secs: 0,
            })
        );

        let a2 = parse_cli_args([
            "zing",
            r"C:\Downloads\ubuntu.torrent",
            "--seed-ratio",
            "1.5",
            "--files",
            "0,1,4",
        ])
        .expect("parse positional torrent + --seed-ratio + --files");
        assert_eq!(a2.target_url(), Some(r"C:\Downloads\ubuntu.torrent"));
        assert_eq!(a2.files, vec![0, 1, 4]);
        assert_eq!(
            a2.resolve_seeding_policy().unwrap(),
            Some(SeedingPolicy {
                mode: SeedingMode::SeedUntilRatio,
                ratio_limit_percent: 150,
                time_limit_secs: 3600,
            })
        );

        let conflict = parse_cli_args([
            "zing",
            "/d",
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
            "--no-seed",
            "--seed-ratio",
            "1.5",
        ]);
        assert!(conflict.is_err(), "--no-seed must conflict with --seed-ratio");

        let sub = parse_cli_args(["zing", "torrent-preview", r"C:\tmp\test.torrent"])
            .expect("parse torrent-preview subcommand");
        assert!(matches!(
            sub.command,
            Some(CliSubcommand::TorrentPreview { ref input }) if input == r"C:\tmp\test.torrent"
        ));
    }

    #[test]
    fn rejects_overflowing_rate_limit_and_allows_hyphen_filename() {
        assert!(parse_rate_limit("1e308G").is_err());
        let parsed = parse_cli_args([
            "zing",
            "/d",
            "https://example.com/file.pdf",
            "/f",
            "-report.pdf",
        ])
        .expect("hyphenated filename must parse");
        assert_eq!(parsed.local_filename.as_deref(), Some("-report.pdf"));
    }
}
