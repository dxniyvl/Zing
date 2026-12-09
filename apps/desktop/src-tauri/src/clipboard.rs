use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tauri::{AppHandle, Manager};
use tauri_plugin_clipboard_manager::ClipboardExt;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const MAX_CLIPBOARD_SCAN_BYTES: usize = 512 * 1024;

/// Deduplicated bounded ring buffer for previously observed clipboard URLs so the same
/// clipboard content never triggers duplicate capture prompts.
#[derive(Debug, Default)]
pub struct ClipboardDeduplicator {
    seen: HashSet<String>,
    order: VecDeque<String>,
    max_entries: usize,
}

impl ClipboardDeduplicator {
    pub fn new(max_entries: usize) -> Self {
        Self {
            seen: HashSet::new(),
            order: VecDeque::new(),
            max_entries: max_entries.max(8),
        }
    }

    /// Returns only URLs that have not been seen recently, recording them in the ring.
    pub fn filter_new(&mut self, urls: Vec<String>) -> Vec<String> {
        let mut fresh = Vec::new();
        for u in urls {
            if self.seen.insert(u.clone()) {
                self.order.push_back(u.clone());
                fresh.push(u);
                while self.order.len() > self.max_entries {
                    if let Some(evicted) = self.order.pop_front() {
                        self.seen.remove(&evicted);
                    }
                }
            }
        }
        fresh
    }
}

fn has_supported_scheme_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    (bytes.len() > 7 && bytes[..7].eq_ignore_ascii_case(b"http://"))
        || (bytes.len() > 8 && bytes[..8].eq_ignore_ascii_case(b"https://"))
        || (bytes.len() > 6 && bytes[..6].eq_ignore_ascii_case(b"ftp://"))
        || (bytes.len() > 7 && bytes[..7].eq_ignore_ascii_case(b"ftps://"))
        || (bytes.len() > 8 && bytes[..8].eq_ignore_ascii_case(b"magnet:?"))
}

/// Returns `true` when `raw` is a valid `magnet:?xt=urn:bt...` URI with a non-empty infohash.
pub fn is_valid_magnet_uri(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.len() <= 8 || !trimmed.as_bytes()[..8].eq_ignore_ascii_case(b"magnet:?") {
        return false;
    }
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return false;
    };
    if parsed.scheme() != "magnet" {
        return false;
    }
    parsed.query_pairs().any(|(k, v)| {
        k.eq_ignore_ascii_case("xt") && {
            let lower = v.to_ascii_lowercase();
            (lower.starts_with("urn:btih:") && lower.len() > "urn:btih:".len())
                || (lower.starts_with("urn:btmh:") && lower.len() > "urn:btmh:".len())
        }
    })
}

/// Extracts clean, valid `magnet:?xt=...` URIs from arbitrary clipboard or dropped text.
pub fn extract_magnet_uris(text: &str) -> Vec<String> {
    extract_download_urls(text)
        .into_iter()
        .filter(|u| zing_core::torrent::is_magnet_uri(u))
        .collect()
}

/// Extracts clean, valid downloadable URLs (`http`, `https`, `ftp`, `ftps`, `magnet`) from
/// arbitrary clipboard or dropped text (plain URLs, newline lists, or HTML anchor text).
pub fn extract_download_urls(text: &str) -> Vec<String> {
    if text.len() > MAX_CLIPBOARD_SCAN_BYTES {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut local_seen = HashSet::new();

    for raw_token in text.split(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'')) {
        let candidate = raw_token
            .trim_start_matches(['(', '[', '{', ',', ';'])
            .trim_end_matches([')', ']', '}', ',', ';', '!', '.', ':']);
        if candidate.is_empty() || !has_supported_scheme_prefix(candidate) {
            continue;
        }
        if candidate
            .as_bytes()
            .get(..8)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"magnet:?"))
        {
            if is_valid_magnet_uri(candidate) {
                let normalized = candidate.to_string();
                if local_seen.insert(normalized.clone()) {
                    out.push(normalized);
                }
            }
            continue;
        }
        if let Ok(parsed) = url::Url::parse(candidate)
            && parsed.host_str().is_some()
        {
            let normalized = parsed.to_string();
            if local_seen.insert(normalized.clone()) {
                out.push(normalized);
            }
        }
    }

    out
}

/// Queries the Win32 clipboard sequence counter (`GetClipboardSequenceNumber`), a single cheap
/// syscall that changes only when clipboard contents actually mutate.
pub fn clipboard_sequence_number() -> u32 {
    #[cfg(windows)]
    {
        // SAFETY: `GetClipboardSequenceNumber` takes no pointers and is thread-safe.
        unsafe { windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber() }
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// Returns `true` when `raw_url` looks like a downloadable file, FTP link, magnet URI, HLS/DASH
/// manifest, or supported video extractor URL — and honors `bypass_domains` & `clipboard_capture_magnets`.
pub(crate) fn is_clipboard_url_eligible(raw_url: &str, settings: &zing_ipc::AppSettings) -> bool {
    let Ok(parsed) = url::Url::parse(raw_url) else {
        return false;
    };
    if parsed.scheme() == "magnet" {
        return settings.torrent.clipboard_capture_magnets && is_valid_magnet_uri(raw_url);
    }
    if let Some(host) = parsed.host_str() {
        let host_lower = host.to_ascii_lowercase();
        let bypassed = settings.bypass_domains.iter().any(|rule| {
            let r = rule.trim().trim_start_matches("*.").to_ascii_lowercase();
            !r.is_empty() && (host_lower == r || host_lower.ends_with(&format!(".{r}")))
        });
        if bypassed {
            return false;
        }
    }

    if matches!(parsed.scheme(), "ftp" | "ftps") {
        return true;
    }
    if zing_core::media::is_ytdlp_extractor_url(raw_url) {
        return true;
    }

    let path_lower = parsed.path().to_ascii_lowercase();
    if path_lower.ends_with(".m3u8") || path_lower.ends_with(".mpd") {
        return true;
    }
    if let Some(seg) = parsed.path_segments().and_then(|mut s| s.next_back())
        && let Some((_, ext)) = seg.rsplit_once('.')
    {
        let ext_lower = ext.to_ascii_lowercase();
        if settings
            .capture_extensions
            .iter()
            .any(|e| e.trim().trim_start_matches('.').eq_ignore_ascii_case(&ext_lower))
        {
            return true;
        }
    }
    false
}

const SELF_COPIED_TTL: Duration = Duration::from_secs(5);

pub(crate) fn should_suppress_self_copied(
    slot: &mut Option<(String, std::time::Instant)>,
    urls: &[String],
    now: std::time::Instant,
) -> Option<String> {
    let (sup, recorded_at) = slot.as_ref()?;
    if now.duration_since(*recorded_at) > SELF_COPIED_TTL {
        *slot = None;
        return None;
    }
    let matched = urls.iter().any(|u| {
        u == sup
            || url::Url::parse(sup)
                .ok()
                .is_some_and(|p| p.as_str() == u)
    });
    if matched {
        slot.take().map(|(s, _)| s)
    } else {
        None
    }
}

/// Spawns a lightweight background clipboard URL watcher that emits `"zing://clipboard-urls"`
/// to the `main` window when enabled and new downloadable URLs are copied.
/// Parks at 0 Hz on `wake` whenever disabled.
pub fn spawn_clipboard_watcher(
    app: AppHandle,
    engine: Arc<zing_core::DownloadEngine>,
    enabled: Arc<AtomicBool>,
    wake: Arc<Notify>,
    self_copied: Arc<std::sync::Mutex<Option<(String, std::time::Instant)>>>,
    shutdown: CancellationToken,
) {
    tauri::async_runtime::spawn(async move {
        let mut last_seq = clipboard_sequence_number();
        let mut dedup = ClipboardDeduplicator::new(256);

        loop {
            if !enabled.load(Ordering::Relaxed) {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = wake.notified() => {
                        // Snapshot current sequence when re-enabled so stale pre-enable clipboard
                        // contents are not retroactively captured.
                        last_seq = clipboard_sequence_number();
                        continue;
                    }
                }
            }

            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = wake.notified() => continue,
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }

            if !enabled.load(Ordering::Relaxed) {
                continue;
            }

            let seq = clipboard_sequence_number();
            if seq == last_seq {
                continue;
            }
            last_seq = seq;

            let app_clone = app.clone();
            let text_res =
                tokio::task::spawn_blocking(move || app_clone.clipboard().read_text()).await;
            if let Ok(Ok(text)) = text_res {
                let urls = extract_download_urls(&text);
                if !urls.is_empty() {
                    let suppressed = self_copied
                        .lock()
                        .ok()
                        .and_then(|mut g| should_suppress_self_copied(&mut g, &urls, std::time::Instant::now()));
                    let settings = engine.get_settings_async().await.unwrap_or_default();
                    let eligible: Vec<String> = urls
                        .into_iter()
                        .filter(|u| {
                            if let Some(ref sup) = suppressed {
                                if u == sup
                                    || url::Url::parse(sup)
                                        .ok()
                                        .is_some_and(|p| p.as_str() == u)
                                {
                                    return false;
                                }
                            }
                            is_clipboard_url_eligible(u, &settings)
                        })
                        .collect();
                    let fresh = dedup.filter_new(eligible);
                    if !fresh.is_empty() {
                        // Buffer event if `main` is destroyed/booting, then wake & restore `main`.
                        if let Some(st) = app.try_state::<Arc<crate::AppState>>() {
                            crate::emit_or_queue_main_event(
                                &app,
                                &st,
                                crate::PendingMainEvent::ClipboardUrls(fresh),
                            );
                        }
                        crate::tray::restore_main_window(&app);
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_valid_http_https_ftp_urls_and_ignores_noise() {
        let sample = r#"
            Check out https://cdn.example.com/releases/app-v2.zip,
            and ftp://files.example.org/pub/readme.txt!
            Ignore javascript:alert(1) and file:///C:/secret.txt and not-a-url.
            Duplicate: "https://cdn.example.com/releases/app-v2.zip"
        "#;
        let urls = extract_download_urls(sample);
        assert_eq!(
            urls,
            vec![
                "https://cdn.example.com/releases/app-v2.zip".to_string(),
                "ftp://files.example.org/pub/readme.txt".to_string(),
            ]
        );
    }

    #[test]
    fn deduplicator_filters_repeats_and_evicts_oldest() {
        let mut dedup = ClipboardDeduplicator::new(8);
        let first = dedup.filter_new(vec!["https://a.test/1.zip".to_string()]);
        assert_eq!(first.len(), 1);
        let repeat = dedup.filter_new(vec!["https://a.test/1.zip".to_string()]);
        assert!(repeat.is_empty());

        // Fill ring past capacity (8) so the first entry is evicted
        for i in 2..=10 {
            let added = dedup.filter_new(vec![format!("https://a.test/{i}.zip")]);
            assert_eq!(added.len(), 1);
        }
        let re_seen = dedup.filter_new(vec!["https://a.test/1.zip".to_string()]);
        assert_eq!(re_seen.len(), 1);
    }

    #[test]
    fn extracts_deduplicates_magnets_and_honors_clipboard_capture_setting() {
        let mag1 = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Ubuntu";
        let mag2 = "magnet:?xt=urn:btih:ABCDEF0123456789ABCDEF0123456789ABCDEF01";
        let sample = format!(
            "Check {mag1}, ignore magnet:? and magnet:?xt=urn:btih: and duplicate \"{mag1}\" plus {mag2} and https://cdn.example.com/ubuntu.torrent!"
        );

        let extracted = extract_download_urls(&sample);
        assert_eq!(
            extracted,
            vec![
                mag1.to_string(),
                mag2.to_string(),
                "https://cdn.example.com/ubuntu.torrent".to_string(),
            ]
        );

        let magnets = extract_magnet_uris(&sample);
        assert_eq!(magnets, vec![mag1.to_string(), mag2.to_string()]);

        let mut settings = zing_ipc::AppSettings::default();
        assert!(settings.torrent.clipboard_capture_magnets);
        assert!(is_clipboard_url_eligible(mag1, &settings));

        settings.torrent.clipboard_capture_magnets = false;
        assert!(!is_clipboard_url_eligible(mag1, &settings));
    }

    #[test]
    fn extract_download_urls_handles_short_ftp_and_scheme_prefixes_without_panicking() {
        assert_eq!(extract_download_urls("ftp://a"), vec!["ftp://a/".to_string()]);
        assert_eq!(extract_download_urls("ftp://x,"), vec!["ftp://x/".to_string()]);
        assert_eq!(extract_download_urls("http://a"), vec!["http://a/".to_string()]);
        assert_eq!(extract_download_urls("ftps://a"), vec!["ftps://a".to_string()]);
        assert_eq!(extract_download_urls("https://a"), vec!["https://a/".to_string()]);
        assert!(extract_download_urls("magnet:?").is_empty());

        let samples = [
            "http://a.test",
            "https://a.test",
            "ftp://a.test",
            "ftps://a.test",
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
        ];
        for s in samples {
            for len in 0..=s.len().min(16) {
                let prefix = &s[..len];
                let _ = extract_download_urls(prefix);
                let wrapped = format!("\"{prefix},)\"");
                let _ = extract_download_urls(&wrapped);
            }
        }
    }

    #[test]
    fn self_copied_suppression_preserves_slot_on_non_matching_urls() {
        let now = std::time::Instant::now();
        let mut slot = Some(("https://example.com/file.zip".to_string(), now));

        // Unrelated URL must NOT consume the self-copied slot.
        assert_eq!(
            should_suppress_self_copied(&mut slot, &["https://other.test/a.iso".to_string()], now),
            None
        );
        assert!(slot.is_some());

        // Matching URL consumes and returns the suppressed URL.
        assert_eq!(
            should_suppress_self_copied(
                &mut slot,
                &["https://example.com/file.zip".to_string()],
                now
            ),
            Some("https://example.com/file.zip".to_string())
        );
        assert!(slot.is_none());
    }
}
