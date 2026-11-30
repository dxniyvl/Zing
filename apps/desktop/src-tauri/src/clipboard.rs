use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tauri::{AppHandle, Emitter};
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
}

/// Extracts clean, valid downloadable URLs (`http`, `https`, `ftp`, `ftps`) from arbitrary
/// clipboard or dropped text (plain URLs, newline lists, or HTML anchor text).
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

/// Spawns a lightweight background clipboard URL watcher that emits `"zing://clipboard-urls"`
/// to the `main` window when enabled and new downloadable URLs are copied.
/// Parks at 0 Hz on `wake` whenever disabled.
pub fn spawn_clipboard_watcher(
    app: AppHandle,
    enabled: Arc<AtomicBool>,
    wake: Arc<Notify>,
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
                    let fresh = dedup.filter_new(urls);
                    if !fresh.is_empty() {
                        let _ = app.emit_to("main", "zing://clipboard-urls", fresh);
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
}
