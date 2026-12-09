use std::collections::{HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use futures_util::StreamExt;
use http::header::{
    CONTENT_LENGTH, CONTENT_TYPE, ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED, LOCATION,
};
use reqwest::{Client, StatusCode};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use url::Url;
use zeroize::Zeroizing;
use zing_ipc::{
    DomainScope, GrabberAsset, GrabberDiscoveredLink, GrabberProject, GrabberRunReport,
    GrabberRunState, GrabberTemplate, sanitize_error_text,
};

use crate::categories::wildcard_match;
use crate::error::CoreError;
use crate::net::probe::sanitize_windows_filename;
use crate::storage::file::{to_windows_extended_path, write_bytes_to_path};

/// Maximum HTML/CSS document size parsed for link discovery (2 MiB).
const MAX_PARSE_BYTES: usize = 2 * 1024 * 1024;
/// Maximum `robots.txt` document size buffered in memory (512 KiB per RFC 9309 §2.5).
const MAX_ROBOTS_BYTES: usize = 512 * 1024;
/// Upper bound on per-host crawl delay (both user-configured and `robots.txt` `Crawl-delay`)
/// so a malicious `Crawl-delay: 1e15` can never overflow `Instant::add` or stall forever.
const MAX_CRAWL_DELAY_MS: u64 = 60_000;
/// Maximum HTTP redirect hops followed per crawled URL.
const MAX_REDIRECT_HOPS: usize = 10;

/// Applies canonical template filter defaults onto a `GrabberProject`.
pub fn apply_template_defaults(project: &mut GrabberProject) {
    match project.template {
        GrabberTemplate::AllImages => {
            project.include_extensions = vec![
                "jpg", "jpeg", "png", "gif", "webp", "svg", "avif", "bmp", "ico", "tiff",
            ]
            .into_iter()
            .map(String::from)
            .collect();
            project.include_mime_patterns = vec!["image/*".to_string()];
            project.rewrite_links_offline = false;
        }
        GrabberTemplate::AllMedia => {
            project.include_extensions = vec![
                "mp4", "mkv", "webm", "mov", "avi", "m4v", "mp3", "flac", "wav", "aac", "ogg",
                "opus", "m4a",
            ]
            .into_iter()
            .map(String::from)
            .collect();
            project.include_mime_patterns = vec!["video/*".to_string(), "audio/*".to_string()];
            project.rewrite_links_offline = false;
        }
        GrabberTemplate::AllDocuments => {
            project.include_extensions = vec![
                "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "md", "csv", "epub",
                "rtf", "odt",
            ]
            .into_iter()
            .map(String::from)
            .collect();
            project.include_mime_patterns = vec![
                "application/pdf".to_string(),
                "text/plain".to_string(),
                "application/msword".to_string(),
                "application/vnd.*".to_string(),
            ];
            project.rewrite_links_offline = false;
        }
        GrabberTemplate::OfflineMirror => {
            project.include_extensions.clear();
            project.include_mime_patterns.clear();
            project.rewrite_links_offline = true;
        }
        GrabberTemplate::Custom => {}
    }
}

/// Parsed `robots.txt` rules for a single origin (RFC 9309 longest-match precedence).
#[derive(Debug, Clone, Default)]
pub struct RobotsRules {
    pub allow: Vec<String>,
    pub disallow: Vec<String>,
    pub crawl_delay_ms: Option<u64>,
}

impl RobotsRules {
    /// Fail-closed rule set disallowing all paths (used on HTTP 5xx per RFC 9309 §2.3.1.4).
    pub fn disallow_all() -> Self {
        Self {
            allow: Vec::new(),
            disallow: vec!["/".to_string()],
            crawl_delay_ms: None,
        }
    }

    /// Parses a `robots.txt` body, selecting rules matching `Zing` (if present) or `*`.
    pub fn parse(body: &str) -> Self {
        let body = body.strip_prefix('\u{FEFF}').unwrap_or(body);
        let mut zing_rules = RobotsRules::default();
        let mut wildcard_rules = RobotsRules::default();
        let mut has_zing_group = false;

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum ActiveGroup {
            None,
            Zing,
            Wildcard,
            Other,
        }

        let mut active = ActiveGroup::None;
        let mut saw_directive = false;

        for raw_line in body.lines() {
            let line = raw_line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let Some((raw_key, raw_val)) = line.split_once(':') else {
                continue;
            };
            let key = raw_key.trim().to_ascii_lowercase();
            let val = raw_val.trim();

            if key == "user-agent" {
                if saw_directive {
                    active = ActiveGroup::None;
                    saw_directive = false;
                }
                let ua = val.to_ascii_lowercase();
                if ua == "zing" || ua == "zingbot" {
                    has_zing_group = true;
                    active = ActiveGroup::Zing;
                } else if ua == "*" && active != ActiveGroup::Zing {
                    active = ActiveGroup::Wildcard;
                } else if active == ActiveGroup::None {
                    active = ActiveGroup::Other;
                }
                continue;
            }

            saw_directive = true;
            let target = match active {
                ActiveGroup::Zing => &mut zing_rules,
                ActiveGroup::Wildcard => &mut wildcard_rules,
                _ => continue,
            };

            match key.as_str() {
                "disallow" => {
                    if !val.is_empty() {
                        target.disallow.push(val.to_string());
                    }
                }
                "allow" => {
                    if !val.is_empty() {
                        target.allow.push(val.to_string());
                    }
                }
                "crawl-delay" => {
                    if let Ok(secs) = val.parse::<f64>()
                        && secs.is_finite()
                        && secs >= 0.0
                    {
                        let clamped_secs = secs.min((MAX_CRAWL_DELAY_MS as f64) / 1000.0);
                        let ms = ((clamped_secs * 1000.0).round() as u64).min(MAX_CRAWL_DELAY_MS);
                        target.crawl_delay_ms = Some(ms);
                    }
                }
                _ => {}
            }
        }

        if has_zing_group {
            zing_rules
        } else {
            wildcard_rules
        }
    }

    /// Evaluates whether a URL path (+ optional query) is permitted by these `robots.txt` rules.
    pub fn is_allowed(&self, path_and_query: &str) -> bool {
        let mut best_allow: Option<usize> = None;
        let mut best_disallow: Option<usize> = None;

        for rule in &self.allow {
            if robots_pattern_matches(rule, path_and_query) {
                let len = rule.len();
                best_allow = Some(best_allow.map_or(len, |cur| cur.max(len)));
            }
        }
        for rule in &self.disallow {
            if robots_pattern_matches(rule, path_and_query) {
                let len = rule.len();
                best_disallow = Some(best_disallow.map_or(len, |cur| cur.max(len)));
            }
        }

        match (best_allow, best_disallow) {
            (None, None) => true,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (Some(a), Some(d)) => a >= d,
        }
    }
}

fn robots_pattern_matches(pattern: &str, path: &str) -> bool {
    if pattern.is_empty() {
        return false;
    }
    let anchored_end = pattern.ends_with('$');
    let pat = pattern.strip_suffix('$').unwrap_or(pattern);
    if !pat.contains('*') {
        if anchored_end {
            path == pat
        } else {
            path.starts_with(pat)
        }
    } else {
        robots_wildcard_match(pat, path, anchored_end)
    }
}

/// RFC 9309 `robots.txt` pattern matcher: ONLY `*` is a wildcard; `?` is a literal character.
/// Uses a zero-allocation byte fast path for ASCII inputs (99.9%+ of URLs).
fn robots_wildcard_match(pattern: &str, text: &str, anchored_end: bool) -> bool {
    if pattern.is_ascii() && text.is_ascii() {
        let p = pattern.as_bytes();
        let t = text.as_bytes();
        let (mut pi, mut ti) = (0usize, 0usize);
        let mut star_idx: Option<usize> = None;
        let mut match_idx = 0usize;

        while ti < t.len() {
            if pi < p.len() && p[pi] == t[ti] {
                pi += 1;
                ti += 1;
            } else if pi < p.len() && p[pi] == b'*' {
                star_idx = Some(pi);
                match_idx = ti;
                pi += 1;
            } else if !anchored_end && pi == p.len() {
                return true;
            } else if let Some(s) = star_idx {
                pi = s + 1;
                match_idx += 1;
                ti = match_idx;
            } else {
                return false;
            }
        }

        while pi < p.len() && p[pi] == b'*' {
            pi += 1;
        }
        return pi == p.len();
    }

    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while ti < t.len() {
        if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if !anchored_end && pi == p.len() {
            return true;
        } else if let Some(s) = star_idx {
            pi = s + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Checks whether `candidate` falls inside `project.domain_scope` relative to `start_url`,
/// returning `Some(new_external_hops)` if permitted, or `None` if out of scope.
pub fn check_domain_scope(
    start_url: &Url,
    candidate: &Url,
    scope: DomainScope,
    external_max_depth: u32,
    parent_external_hops: u32,
) -> Option<u32> {
    if !matches!(candidate.scheme(), "http" | "https") {
        return None;
    }
    let start_host = start_url.host_str()?.to_ascii_lowercase();
    let cand_host = candidate.host_str()?.to_ascii_lowercase();

    if cand_host == start_host {
        return Some(0);
    }

    let base_domain = start_host.strip_prefix("www.").unwrap_or(&start_host);
    let is_subdomain = cand_host == base_domain || cand_host.ends_with(&format!(".{base_domain}"));

    match scope {
        DomainScope::SameDomain => None,
        DomainScope::AllowSubdomains => {
            if is_subdomain {
                Some(0)
            } else {
                None
            }
        }
        DomainScope::ExternalLimited => {
            if is_subdomain {
                Some(0)
            } else {
                let next_hops = parent_external_hops.saturating_add(1);
                if next_hops <= external_max_depth {
                    Some(next_hops)
                } else {
                    None
                }
            }
        }
    }
}

/// Evaluates extension, MIME, and file-size filter rules for a candidate asset.
pub fn matches_asset_filters(
    project: &GrabberProject,
    url: &Url,
    content_type: Option<&str>,
    size_bytes: Option<u64>,
) -> bool {
    // Offline mirror accepts HTML/CSS/JS/images/fonts unless explicitly excluded.
    let ext = extract_url_extension(url);
    let mime = content_type
        .map(|ct| ct.split(';').next().unwrap_or(ct).trim().to_ascii_lowercase())
        .unwrap_or_default();

    // 1. Explicit exclusions always win.
    if let Some(ref e) = ext
        && project
            .exclude_extensions
            .iter()
            .any(|ex| normalize_ext(ex) == *e)
    {
        return false;
    }
    if !mime.is_empty()
        && project
            .exclude_mime_patterns
            .iter()
            .any(|pat| wildcard_match(&pat.trim().to_ascii_lowercase(), &mime))
    {
        return false;
    }

    // 2. Size bounds check (when known).
    if let Some(sz) = size_bytes {
        if let Some(min_sz) = project.min_file_bytes
            && sz < min_sz
        {
            return false;
        }
        if let Some(max_sz) = project.max_file_bytes
            && sz > max_sz
        {
            return false;
        }
    }

    // 3. Inclusion filters (if both lists empty, allow everything not excluded).
    let has_ext_inc = !project.include_extensions.is_empty();
    let has_mime_inc = !project.include_mime_patterns.is_empty();
    if !has_ext_inc && !has_mime_inc {
        return true;
    }

    let ext_ok = ext.as_ref().is_some_and(|e| {
        project
            .include_extensions
            .iter()
            .any(|inc| normalize_ext(inc) == *e)
    });
    let mime_ok = !mime.is_empty()
        && project
            .include_mime_patterns
            .iter()
            .any(|pat| wildcard_match(&pat.trim().to_ascii_lowercase(), &mime));

    ext_ok || mime_ok
}

fn normalize_ext(raw: &str) -> String {
    raw.trim().trim_start_matches('.').to_ascii_lowercase()
}

fn extract_url_extension(url: &Url) -> Option<String> {
    let seg = url.path_segments()?.next_back()?;
    let (_, ext) = seg.rsplit_once('.')?;
    let clean = ext.trim().to_ascii_lowercase();
    if clean.is_empty() || clean.len() > 16 {
        None
    } else {
        Some(clean)
    }
}

/// Discovered link from an HTML or CSS document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredLink {
    pub url: Url,
    /// `true` for embedded resources (`img`, `script`, `link`, `source`, CSS `url()`),
    /// `false` for navigation hyperlinks (`<a href>`).
    pub is_embedded_asset: bool,
}

/// Decodes raw HTML/CSS bytes cleanly even when encoded in non-UTF-8 charsets (Windows-1252,
/// ISO-8859-1, Shift-JIS, GBK, etc.), stashing any non-UTF-8 bytes losslessly in `U+F780..=U+F7FF`
/// so `encode_bytes_restoring_pua` restores the original bytes untouched after link rewriting.
fn decode_bytes_preserving_pua(raw: &[u8]) -> (String, bool) {
    if let Ok(s) = std::str::from_utf8(raw) {
        return (s.to_string(), false);
    }
    let mut out = String::with_capacity(raw.len());
    let mut idx = 0usize;
    while idx < raw.len() {
        match std::str::from_utf8(&raw[idx..]) {
            Ok(valid) => {
                out.push_str(valid);
                break;
            }
            Err(err) => {
                let valid_len = err.valid_up_to();
                if valid_len > 0 {
                    // SAFETY: `valid_len` is guaranteed valid UTF-8 by `Utf8Error::valid_up_to`.
                    if let Ok(valid_prefix) = std::str::from_utf8(&raw[idx..idx + valid_len]) {
                        out.push_str(valid_prefix);
                    }
                    idx += valid_len;
                }
                let err_len = err.error_len().unwrap_or(1);
                for &b in &raw[idx..(idx + err_len).min(raw.len())] {
                    out.push(char::from_u32(0xF700 + u32::from(b)).unwrap_or('\u{FFFD}'));
                }
                idx += err_len;
            }
        }
    }
    (out, true)
}

fn encode_bytes_restoring_pua(s: &str, had_non_utf8: bool) -> Vec<u8> {
    if !had_non_utf8 {
        return s.as_bytes().to_vec();
    }
    let mut out = Vec::with_capacity(s.len());
    let mut tmp = [0u8; 4];
    for ch in s.chars() {
        let code = ch as u32;
        if (0xF780..=0xF7FF).contains(&code) {
            out.push((code - 0xF700) as u8);
        } else {
            out.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
        }
    }
    out
}

fn find_closing_tag_ci(rest: &str, tag_name: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    let needle = tag_name.as_bytes();
    let mut i = 0usize;
    while i + 2 + needle.len() <= bytes.len() {
        if bytes[i] == b'<' && bytes[i + 1] == b'/' {
            let after_slash = i + 2;
            let end_name = after_slash + needle.len();
            if bytes[after_slash..end_name].eq_ignore_ascii_case(needle)
                && bytes
                    .get(end_name)
                    .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>')
            {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Extracts and resolves links from an HTML document, respecting `<base href>` while skipping
/// comments and `<script>` / `<style>` code bodies cleanly.
pub fn extract_html_links(html: &str, page_url: &Url) -> Vec<DiscoveredLink> {
    let base_url = find_html_base_url(html, page_url).unwrap_or_else(|| page_url.clone());
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    let bytes = html.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        // Skip HTML comments `<!-- ... -->`
        if html[i..].starts_with("<!--") {
            if let Some(end) = html[i + 4..].find("-->") {
                i = i + 4 + end + 3;
            } else {
                break;
            }
            continue;
        }
        // Only parse `<` when followed by an actual tag starter character (`A-Z`, `a-z`, `/`, `!`, `?`).
        let Some(&next_b) = bytes.get(i + 1) else {
            break;
        };
        if !(next_b.is_ascii_alphabetic() || next_b == b'/' || next_b == b'!' || next_b == b'?') {
            i += 1;
            continue;
        }

        // Find end of tag `>` respecting quotes
        let tag_start = i + 1;
        let Some(tag_end) = find_tag_end(html, tag_start) else {
            break;
        };
        let tag_content = &html[tag_start..tag_end];
        i = tag_end + 1;

        let trimmed = tag_content.trim_start();
        if trimmed.is_empty()
            || trimmed.starts_with('/')
            || trimmed.starts_with('!')
            || trimmed.starts_with('?')
        {
            continue;
        }

        let name_end = trimmed
            .find(|c: char| c.is_ascii_whitespace() || c == '/')
            .unwrap_or(trimmed.len());
        let tag_name = trimmed[..name_end].to_ascii_lowercase();
        let attrs_str = &trimmed[name_end..];
        let self_closing = trimmed.trim_end().ends_with('/');

        let attrs = parse_html_attributes(attrs_str);
        // Only treat true static subresource `<link>` elements (stylesheets, icons, preloads)
        // as depth-preserving embedded assets — never pagination/navigation `<link rel="next">`,
        // `rel="prev"`, `rel="canonical"`, `<a>`, or `<area>`.
        let link_rel_is_subresource = tag_name == "link"
            && attrs.iter().any(|(k, v)| {
                k == "rel"
                    && v.split_ascii_whitespace().any(|tok| {
                        matches!(
                            tok.to_ascii_lowercase().as_str(),
                            "stylesheet"
                                | "icon"
                                | "shortcut"
                                | "apple-touch-icon"
                                | "manifest"
                                | "preload"
                                | "prefetch"
                                | "modulepreload"
                        )
                    })
            });

        for (attr_name, attr_val) in &attrs {
            let unescaped = attr_val.replace("&amp;", "&");
            match attr_name.as_str() {
                "href" => {
                    let is_embedded = link_rel_is_subresource;
                    if tag_name != "base"
                        && let Some(resolved) = resolve_crawl_url(&base_url, &unescaped)
                        && seen.insert(resolved.as_str().to_string())
                    {
                        out.push(DiscoveredLink {
                            url: resolved,
                            is_embedded_asset: is_embedded,
                        });
                    }
                }
                "src" | "poster" | "data-src" => {
                    // `<iframe>` and `<frame>` load full navigable documents and MUST increment
                    // crawl depth so nested/paginated iframes cannot loop infinitely at depth 0.
                    let is_embedded = tag_name != "iframe" && tag_name != "frame";
                    if let Some(resolved) = resolve_crawl_url(&base_url, &unescaped)
                        && seen.insert(resolved.as_str().to_string())
                    {
                        out.push(DiscoveredLink {
                            url: resolved,
                            is_embedded_asset: is_embedded,
                        });
                    }
                }
                "srcset" => {
                    for part in unescaped.split(',') {
                        if let Some(u) = part.split_whitespace().next()
                            && let Some(resolved) = resolve_crawl_url(&base_url, u)
                            && seen.insert(resolved.as_str().to_string())
                        {
                            out.push(DiscoveredLink {
                                url: resolved,
                                is_embedded_asset: true,
                            });
                        }
                    }
                }
                "style" => {
                    for link in extract_css_links(&unescaped, &base_url) {
                        if seen.insert(link.url.as_str().to_string()) {
                            out.push(link);
                        }
                    }
                }
                _ => {}
            }
        }

        // Skip raw body of `<style>` (extracting CSS links) and `<script>` (never scanning JS as HTML).
        if !self_closing && tag_name == "style" {
            if let Some(close_idx) = find_closing_tag_ci(&html[i..], "style") {
                let css_body = &html[i..i + close_idx];
                for link in extract_css_links(css_body, &base_url) {
                    if seen.insert(link.url.as_str().to_string()) {
                        out.push(link);
                    }
                }
                i += close_idx;
            }
        } else if !self_closing && tag_name == "script" {
            if let Some(close_idx) = find_closing_tag_ci(&html[i..], "script") {
                i += close_idx;
            }
        }
    }

    out
}

/// Extracts `url(...)` and `@import` asset references from CSS text.
pub fn extract_css_links(css: &str, css_url: &Url) -> Vec<DiscoveredLink> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let lower = css.to_ascii_lowercase();

    // 1. Scan `url(...)`
    let mut pos = 0usize;
    while let Some(rel_idx) = lower[pos..].find("url(") {
        let start = pos + rel_idx + 4;
        if let Some(close_rel) = css[start..].find(')') {
            let inner = css[start..start + close_rel]
                .trim()
                .trim_matches(['"', '\''])
                .trim();
            if let Some(resolved) = resolve_crawl_url(css_url, inner)
                && seen.insert(resolved.as_str().to_string())
            {
                out.push(DiscoveredLink {
                    url: resolved,
                    is_embedded_asset: true,
                });
            }
            pos = start + close_rel + 1;
        } else {
            break;
        }
    }

    // 2. Scan `@import "..."` or `@import '...'`
    pos = 0;
    while let Some(rel_idx) = lower[pos..].find("@import") {
        let after = css[pos + rel_idx + 7..].trim_start();
        if let Some(quote) = after.chars().next().filter(|&c| c == '"' || c == '\'') {
            let rest = &after[1..];
            if let Some(end_q) = rest.find(quote) {
                let raw = rest[..end_q].trim();
                if let Some(resolved) = resolve_crawl_url(css_url, raw)
                    && seen.insert(resolved.as_str().to_string())
                {
                    out.push(DiscoveredLink {
                        url: resolved,
                        is_embedded_asset: true,
                    });
                }
            }
        }
        pos = pos + rel_idx + 7;
    }

    out
}

fn find_html_base_url(html: &str, page_url: &Url) -> Option<Url> {
    let bytes = html.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if html[i..].starts_with("<!--") {
            if let Some(end) = html[i + 4..].find("-->") {
                i = i + 4 + end + 3;
                continue;
            }
            break;
        }
        let Some(&next_b) = bytes.get(i + 1) else {
            break;
        };
        if !(next_b.is_ascii_alphabetic() || next_b == b'/' || next_b == b'!' || next_b == b'?') {
            i += 1;
            continue;
        }
        let tag_start = i + 1;
        let tag_end = find_tag_end(html, tag_start)?;
        let tag_content = &html[tag_start..tag_end];
        i = tag_end + 1;

        let trimmed = tag_content.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('!') || trimmed.starts_with('?') {
            continue;
        }
        if let Some(close_rest) = trimmed.strip_prefix('/') {
            let close_name_end = close_rest
                .find(|c: char| c.is_ascii_whitespace() || c == '/')
                .unwrap_or(close_rest.len());
            if close_rest[..close_name_end].eq_ignore_ascii_case("head") {
                return None;
            }
            continue;
        }
        let name_end = trimmed
            .find(|c: char| c.is_ascii_whitespace() || c == '/')
            .unwrap_or(trimmed.len());
        let tag_name = trimmed[..name_end].to_ascii_lowercase();
        let self_closing = trimmed.trim_end().ends_with('/');
        if tag_name == "body" {
            return None;
        }
        if tag_name == "base" {
            for (k, v) in parse_html_attributes(&trimmed[name_end..]) {
                if k == "href" {
                    let clean = v.replace("&amp;", "&");
                    return page_url.join(clean.trim()).ok();
                }
            }
        } else if !self_closing && (tag_name == "script" || tag_name == "style") {
            if let Some(close_idx) = find_closing_tag_ci(&html[i..], &tag_name) {
                i += close_idx;
            }
        }
    }
    None
}

fn find_tag_end(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn parse_html_attributes(raw: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    let bytes = raw.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let name = raw[name_start..i].to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1; // skip '='
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let val = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            i += 1;
            let val_start = i;
            while i < bytes.len() && bytes[i] != q {
                i += 1;
            }
            let v = raw[val_start..i].to_string();
            if i < bytes.len() {
                i += 1;
            }
            v
        } else {
            let val_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                i += 1;
            }
            raw[val_start..i].to_string()
        };
        if !name.is_empty() {
            attrs.push((name, val));
        }
    }
    attrs
}

fn resolve_crawl_url(base: &Url, raw: &str) -> Option<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("javascript:")
        || lower.starts_with("mailto:")
        || lower.starts_with("tel:")
        || lower.starts_with("data:")
        || lower.starts_with("blob:")
    {
        return None;
    }
    let mut joined = base.join(trimmed).ok()?;
    if !matches!(joined.scheme(), "http" | "https") {
        return None;
    }
    joined.set_fragment(None);
    Some(joined)
}

/// Maps a remote URL to a Windows-safe relative local path inside a project directory.
pub fn map_url_to_local_rel_path(
    start_url: &Url,
    target_url: &Url,
    content_type: Option<&str>,
) -> String {
    let mut segments: Vec<String> = Vec::new();
    let start_host = start_url.host_str().unwrap_or_default().to_ascii_lowercase();
    let target_host = target_url
        .host_str()
        .unwrap_or_default()
        .to_ascii_lowercase();

    let is_external_host = target_host != start_host && !target_host.is_empty();
    if is_external_host {
        segments.push("_external".to_string());
        let host_dir = sanitize_windows_filename(&target_host);
        if !host_dir.is_empty() {
            segments.push(host_dir);
        }
    }

    let raw_path = target_url.path();
    let ends_with_slash = raw_path.ends_with('/') || raw_path.is_empty();
    let path_parts: Vec<&str> = raw_path.split('/').filter(|s| !s.is_empty()).collect();

    for (idx, part) in path_parts.iter().enumerate() {
        let decoded = crate::net::probe::percent_decode(part);
        let safe = sanitize_windows_filename(&decoded);
        if safe.is_empty() {
            continue;
        }
        // Keep intermediate path components reasonably short for MAX_PATH safety, and trim trailing
        // dots/spaces that truncation may expose (illegal directory names on Windows).
        let is_last = idx + 1 == path_parts.len() && !ends_with_slash;
        if is_last {
            segments.push(safe);
        } else {
            let short_raw: String = safe.chars().take(64).collect();
            let short = short_raw.trim_end_matches(['.', ' ']).to_string();
            segments.push(if short.is_empty() { "_".to_string() } else { short });
        }
    }

    let is_html = content_type
        .map(|ct| ct.to_ascii_lowercase().contains("text/html"))
        .unwrap_or(false);

    if ends_with_slash || segments.is_empty() || (is_external_host && segments.len() == 2)
    {
        segments.push("index.html".to_string());
    } else if let Some(last) = segments.last_mut()
        && is_html
        && !last.contains('.')
    {
        last.push_str(".html");
    }

    // Disambiguate query strings deterministically with a short CRC-32 hash suffix.
    if let Some(q) = target_url.query()
        && !q.is_empty()
        && let Some(last) = segments.last_mut()
    {
        let hash = crc32fast::hash(q.as_bytes());
        if let Some((stem, ext)) = last.rsplit_once('.') {
            *last = format!("{stem}_{hash:08x}.{ext}");
        } else {
            *last = format!("{last}_{hash:08x}");
        }
    }

    segments.join("/")
}

/// Computes a relative POSIX URL path from `from_rel_file` (e.g. `"docs/guide/index.html"`)
/// to `to_rel_file` (e.g. `"assets/style.css"` -> `"../../assets/style.css"`).
pub fn relative_posix_path(from_rel_file: &str, to_rel_file: &str) -> String {
    let from_parts: Vec<&str> = from_rel_file
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let from_dir = if from_parts.len() > 1 {
        &from_parts[..from_parts.len() - 1]
    } else {
        &[]
    };
    let to_parts: Vec<&str> = to_rel_file.split('/').filter(|s| !s.is_empty()).collect();

    let mut common = 0usize;
    while common < from_dir.len() && common < to_parts.len() && from_dir[common] == to_parts[common]
    {
        common += 1;
    }

    let mut rel: Vec<&str> = Vec::new();
    for _ in common..from_dir.len() {
        rel.push("..");
    }
    rel.extend_from_slice(&to_parts[common..]);
    if rel.is_empty() {
        ".".to_string()
    } else {
        rel.join("/")
    }
}

/// Rewrites HTML `href`, `src`, `poster`, `data-src`, `srcset`, inline `style="..."`, and
/// `<style>...</style>` references pointing to downloaded URLs into relative local paths while
/// preserving `<script>`, comments, and text content (`<pre>`, `<code>`) verbatim, and strips
/// `<base href="...">` so local relative links resolve cleanly offline.
/// Returns `(rewritten_html, rewrite_count)`.
pub fn rewrite_html_links_offline(
    html: &str,
    page_url: &Url,
    page_local_rel: &str,
    url_to_local: &HashMap<String, String>,
) -> (String, u32) {
    let base_url = find_html_base_url(html, page_url).unwrap_or_else(|| page_url.clone());
    let mut out = String::with_capacity(html.len());
    let mut count = 0u32;
    let bytes = html.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] != b'<' {
            let next_lt = bytes[i..].iter().position(|&b| b == b'<');
            let end = next_lt.map_or(bytes.len(), |rel| i + rel);
            out.push_str(&html[i..end]);
            i = end;
            continue;
        }

        // Preserve HTML comments `<!-- ... -->` verbatim.
        if html[i..].starts_with("<!--") {
            if let Some(end_rel) = html[i + 4..].find("-->") {
                let end = i + 4 + end_rel + 3;
                out.push_str(&html[i..end]);
                i = end;
            } else {
                out.push_str(&html[i..]);
                break;
            }
            continue;
        }

        let Some(&next_b) = bytes.get(i + 1) else {
            out.push('<');
            break;
        };
        if !(next_b.is_ascii_alphabetic() || next_b == b'/' || next_b == b'!' || next_b == b'?') {
            out.push('<');
            i += 1;
            continue;
        }

        let Some(tag_end) = find_tag_end(html, i + 1) else {
            out.push_str(&html[i..]);
            break;
        };
        let raw_tag_inner = &html[i + 1..tag_end];
        let after_tag = tag_end + 1;

        let trimmed = raw_tag_inner.trim_start();
        if trimmed.is_empty()
            || trimmed.starts_with('/')
            || trimmed.starts_with('!')
            || trimmed.starts_with('?')
        {
            out.push_str(&html[i..after_tag]);
            i = after_tag;
            continue;
        }

        let ws_prefix_len = raw_tag_inner.len() - trimmed.len();
        let name_end = trimmed
            .find(|c: char| c.is_ascii_whitespace() || c == '/')
            .unwrap_or(trimmed.len());
        let orig_tag_name = &trimmed[..name_end];
        let tag_name = orig_tag_name.to_ascii_lowercase();
        let attrs_slice = &trimmed[name_end..];
        let self_closing = trimmed.trim_end().ends_with('/');

        // Strip `<base href="...">` in offline mirrors so browsers resolve rewritten relative
        // paths against the local file directory rather than the remote base URL.
        if tag_name == "base"
            && parse_html_attributes(attrs_slice)
                .iter()
                .any(|(k, _)| k == "href")
        {
            count += 1;
            out.push_str("<!-- Zing stripped remote <base> for offline mirror -->");
            i = after_tag;
            continue;
        }

        let (rewritten_attrs, attr_n) =
            rewrite_tag_attributes(attrs_slice, &base_url, page_local_rel, url_to_local);
        count += attr_n;
        out.push('<');
        out.push_str(&raw_tag_inner[..ws_prefix_len]);
        out.push_str(orig_tag_name);
        out.push_str(&rewritten_attrs);
        out.push('>');
        i = after_tag;

        if !self_closing && tag_name == "script" {
            if let Some(close_idx) = find_closing_tag_ci(&html[i..], "script") {
                out.push_str(&html[i..i + close_idx]);
                i += close_idx;
            }
        } else if !self_closing && tag_name == "style" {
            if let Some(close_idx) = find_closing_tag_ci(&html[i..], "style") {
                let css_body = &html[i..i + close_idx];
                let (rewritten_css, css_n) =
                    rewrite_css_links_offline(css_body, &base_url, page_local_rel, url_to_local);
                count += css_n;
                out.push_str(&rewritten_css);
                i += close_idx;
            }
        }
    }

    (out, count)
}

fn rewrite_tag_attributes(
    attrs: &str,
    base_url: &Url,
    page_local_rel: &str,
    url_to_local: &HashMap<String, String>,
) -> (String, u32) {
    let bytes = attrs.as_bytes();
    let mut out = String::with_capacity(attrs.len());
    let mut count = 0u32;
    let mut i = 0usize;

    while i < bytes.len() {
        let ws_start = i;
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        out.push_str(&attrs[ws_start..i]);
        if i >= bytes.len() {
            break;
        }

        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let orig_name = &attrs[name_start..i];
        let name_lower = orig_name.to_ascii_lowercase();
        out.push_str(orig_name);

        let eq_ws_start = i;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            out.push_str(&attrs[eq_ws_start..i]);
            continue;
        }
        i += 1; // include '='
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        out.push_str(&attrs[eq_ws_start..i]);
        if i >= bytes.len() {
            break;
        }

        let (quote, val_start, val_end, after_val) = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            let vs = i + 1;
            let mut j = vs;
            while j < bytes.len() && bytes[j] != q {
                j += 1;
            }
            let after = if j < bytes.len() { j + 1 } else { j };
            (Some(q as char), vs, j, after)
        } else {
            let vs = i;
            let mut j = vs;
            while j < bytes.len() && !bytes[j].is_ascii_whitespace() && bytes[j] != b'>' {
                j += 1;
            }
            (None, vs, j, j)
        };

        let raw_val = &attrs[val_start..val_end];
        let rewritten_opt: Option<(String, u32)> = match name_lower.as_str() {
            "href" | "src" | "poster" | "data-src" => {
                resolve_rewritten_href(raw_val, base_url, page_local_rel, url_to_local)
                    .map(|rel| (rel, 1))
            }
            "srcset" => {
                let (rw, n) = rewrite_srcset_value(raw_val, base_url, page_local_rel, url_to_local);
                if n > 0 { Some((rw, n)) } else { None }
            }
            "style" => {
                let (rw, n) = rewrite_css_links_offline(raw_val, base_url, page_local_rel, url_to_local);
                if n > 0 { Some((rw, n)) } else { None }
            }
            _ => None,
        };

        if let Some((new_val, n)) = rewritten_opt {
            count += n;
            if let Some(q) = quote {
                out.push(q);
                out.push_str(&new_val);
                out.push(q);
            } else if new_val.contains(char::is_whitespace) || new_val.contains('"') || new_val.contains('\'') {
                out.push('"');
                out.push_str(&new_val);
                out.push('"');
            } else {
                out.push_str(&new_val);
            }
        } else {
            out.push_str(&attrs[i..after_val]);
        }

        i = after_val;
    }

    (out, count)
}

fn rewrite_srcset_value(
    raw: &str,
    base_url: &Url,
    page_local_rel: &str,
    url_to_local: &HashMap<String, String>,
) -> (String, u32) {
    let mut parts = Vec::new();
    let mut count = 0u32;
    for entry in raw.split(',') {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut tokens = trimmed.split_whitespace();
        if let Some(first) = tokens.next() {
            let rest: Vec<&str> = tokens.collect();
            if let Some(rewritten) =
                resolve_rewritten_href(first, base_url, page_local_rel, url_to_local)
            {
                count += 1;
                if rest.is_empty() {
                    parts.push(rewritten);
                } else {
                    parts.push(format!("{rewritten} {}", rest.join(" ")));
                }
                continue;
            }
        }
        parts.push(trimmed.to_string());
    }
    (parts.join(", "), count)
}

fn encode_relative_uri_path(rel_path: &str) -> String {
    let mut out = String::with_capacity(rel_path.len() + 8);
    for ch in rel_path.chars() {
        match ch {
            '%' => out.push_str("%25"),
            ' ' => out.push_str("%20"),
            '#' => out.push_str("%23"),
            '?' => out.push_str("%3F"),
            ',' => out.push_str("%2C"),
            '"' => out.push_str("%22"),
            '\'' => out.push_str("%27"),
            '(' => out.push_str("%28"),
            ')' => out.push_str("%29"),
            _ => out.push(ch),
        }
    }
    out
}

fn resolve_rewritten_href(
    raw_val: &str,
    base_url: &Url,
    from_local_rel: &str,
    url_to_local: &HashMap<String, String>,
) -> Option<String> {
    let unescaped = raw_val.trim().replace("&amp;", "&");
    let trimmed = unescaped.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let (without_frag, frag) = match trimmed.split_once('#') {
        Some((u, f)) => (u, Some(f)),
        None => (trimmed, None),
    };
    let resolved = resolve_crawl_url(base_url, without_frag)?;
    let target_rel = url_to_local.get(resolved.as_str())?;
    let mut rel = encode_relative_uri_path(&relative_posix_path(from_local_rel, target_rel));
    if let Some(f) = frag {
        rel.push('#');
        rel.push_str(f);
    }
    Some(rel)
}

/// Rewrites CSS `url(...)` and `@import "..."` references pointing to downloaded assets
/// into relative local paths. Returns `(rewritten_css, rewrite_count)`.
pub fn rewrite_css_links_offline(
    css: &str,
    css_url: &Url,
    css_local_rel: &str,
    url_to_local: &HashMap<String, String>,
) -> (String, u32) {
    let mut out = String::with_capacity(css.len());
    let mut count = 0u32;
    let lower = css.to_ascii_lowercase();
    let mut pos = 0usize;

    while let Some(rel_idx) = lower[pos..].find("url(") {
        let abs_idx = pos + rel_idx;
        out.push_str(&css[pos..abs_idx + 4]);
        let arg_start = abs_idx + 4;
        if let Some(close_rel) = css[arg_start..].find(')') {
            let arg_raw = &css[arg_start..arg_start + close_rel];
            let trimmed = arg_raw.trim();
            let quote = trimmed
                .chars()
                .next()
                .filter(|&c| (c == '"' || c == '\'') && trimmed.ends_with(c));
            let inner = trimmed.trim_matches(['"', '\'']).trim();

            if let Some(rewritten) =
                resolve_rewritten_href(inner, css_url, css_local_rel, url_to_local)
            {
                count += 1;
                if let Some(q) = quote {
                    out.push(q);
                    out.push_str(&rewritten);
                    out.push(q);
                } else {
                    out.push_str(&rewritten);
                }
            } else {
                out.push_str(arg_raw);
            }
            out.push(')');
            pos = arg_start + close_rel + 1;
        } else {
            pos = arg_start;
            break;
        }
    }
    out.push_str(&css[pos..]);

    // Second pass for `@import "..."` / `@import '...'`
    let pass1 = out;
    let mut out2 = String::with_capacity(pass1.len());
    let lower2 = pass1.to_ascii_lowercase();
    pos = 0;
    while let Some(rel_idx) = lower2[pos..].find("@import") {
        let abs_idx = pos + rel_idx;
        out2.push_str(&pass1[pos..abs_idx + 7]);
        let after_start = abs_idx + 7;
        let ws_len = pass1[after_start..]
            .bytes()
            .take_while(|b| b.is_ascii_whitespace())
            .count();
        out2.push_str(&pass1[after_start..after_start + ws_len]);
        let q_pos = after_start + ws_len;
        if let Some(q_byte) = pass1.as_bytes().get(q_pos).copied().filter(|&b| b == b'"' || b == b'\'')
        {
            let q = q_byte as char;
            let inner_start = q_pos + 1;
            if let Some(end_rel) = pass1[inner_start..].find(q) {
                let raw = &pass1[inner_start..inner_start + end_rel];
                out2.push(q);
                if let Some(rewritten) =
                    resolve_rewritten_href(raw, css_url, css_local_rel, url_to_local)
                {
                    count += 1;
                    out2.push_str(&rewritten);
                } else {
                    out2.push_str(raw);
                }
                out2.push(q);
                pos = inner_start + end_rel + 1;
                continue;
            }
        }
        pos = q_pos;
    }
    out2.push_str(&pass1[pos..]);

    (out2, count)
}

/// Ensures a relative path stays strictly inside `root_dir` (no path traversal).
fn join_confined_rel_path(root_dir: &Path, rel_posix: &str) -> Result<PathBuf, CoreError> {
    let mut out = root_dir.to_path_buf();
    for seg in rel_posix.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            continue;
        }
        let p = Path::new(seg);
        if p.components().any(|c| !matches!(c, Component::Normal(_))) {
            continue;
        }
        out.push(seg);
    }
    Ok(out)
}

#[derive(Debug, Clone)]
struct CrawlTask {
    url: Url,
    depth: u32,
    external_hops: u32,
}

/// Executes a polite, concurrent website crawl & mirror/asset grab for `project`.
///
/// Honors `robots.txt` (when `project.respect_robots_txt == true`), per-host `request_delay_ms`
/// and `Crawl-delay`, `domain_scope` + `external_max_depth`, MIME/extension/size filters,
/// conditional `If-None-Match`/`If-Modified-Since` incremental sync against `prior_assets`,
/// and offline HTML/CSS link rewriting when `project.rewrite_links_offline == true`.
#[allow(clippy::too_many_arguments)]
pub async fn run_grabber_crawl<F>(
    project: &GrabberProject,
    client: &Client,
    prior_assets: &HashMap<String, GrabberAsset>,
    cancel: CancellationToken,
    mut on_progress: F,
) -> Result<GrabberRunReport, CoreError>
where
    F: FnMut(GrabberRunState, u32, u32, u32, u32),
{
    let start_url = Url::parse(project.start_url.trim())
        .map_err(|e| CoreError::InvalidUrl(sanitize_error_text(&e.to_string())))?;
    if !matches!(start_url.scheme(), "http" | "https") {
        return Err(CoreError::InvalidUrl(
            "Grabber start_url must use http:// or https://".to_string(),
        ));
    }

    let save_root = PathBuf::from(&project.save_dir);
    tokio::fs::create_dir_all(to_windows_extended_path(&save_root)).await?;

    let concurrency = project.concurrency.clamp(1, 16) as usize;
    let max_files = project.max_files.clamp(1, 10_000) as usize;
    let max_pages = (max_files.saturating_mul(4)).clamp(100, 10_000) as u32;
    let max_visited = max_files.saturating_mul(10).clamp(500, 50_000);
    let base_delay = Duration::from_millis(project.request_delay_ms.min(MAX_CRAWL_DELAY_MS));

    let robots_cache: Arc<Mutex<HashMap<String, Arc<tokio::sync::OnceCell<RobotsRules>>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let host_last_req: Arc<Mutex<HashMap<String, Instant>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let prior_assets_arc = Arc::new(prior_assets.clone());
    let sem = Arc::new(Semaphore::new(concurrency));

    let mut queue: VecDeque<CrawlTask> = VecDeque::new();
    let mut visited: HashSet<String> = HashSet::new();

    let mut clean_start = start_url.clone();
    clean_start.set_fragment(None);
    visited.insert(clean_start.as_str().to_string());
    queue.push_back(CrawlTask {
        url: clean_start.clone(),
        depth: 0,
        external_hops: 0,
    });

    let mut pages_crawled: u32 = 0;
    let mut assets_matched: u32 = 0;
    let mut assets_downloaded: u32 = 0;
    let mut assets_skipped_unchanged: u32 = 0;
    let mut collected_assets: Vec<GrabberAsset> = Vec::new();
    let mut url_to_local: HashMap<String, String> = HashMap::new();
    let mut rewritable_docs: Vec<(Url, String, PathBuf, bool)> = Vec::new(); // (url, local_rel, disk_path, is_css)

    on_progress(GrabberRunState::Crawling, 0, 0, 0, 0);

    let mut join_set: JoinSet<Option<NodeOutcome>> = JoinSet::new();
    let project_arc = Arc::new(project.clone());

    loop {
        if cancel.is_cancelled() {
            join_set.abort_all();
            return Ok(GrabberRunReport {
                project_id: project.id.clone(),
                state: GrabberRunState::Cancelled,
                pages_crawled,
                assets_matched,
                assets_downloaded,
                assets_skipped_unchanged,
                links_rewritten: 0,
                assets: collected_assets,
                error: Some("Crawl cancelled by user".to_string()),
            });
        }

        // Keep up to `concurrency` tasks continuously in-flight without wave-barrier stalls.
        while join_set.len() < concurrency
            && collected_assets.len() < max_files
            && pages_crawled < max_pages
        {
            let Some(task) = queue.pop_front() else {
                break;
            };
            let client_c = client.clone();
            let sem_c = sem.clone();
            let robots_c = robots_cache.clone();
            let host_delay_c = host_last_req.clone();
            let cancel_c = cancel.clone();
            let respect_robots = project.respect_robots_txt;
            let prior_c = prior_assets_arc.clone();
            let save_root_c = save_root.clone();
            let start_url_c = clean_start.clone();
            let project_c = project_arc.clone();

            join_set.spawn(async move {
                let _permit = sem_c.acquire().await.ok();
                if cancel_c.is_cancelled() {
                    return None;
                }

                // Defense-in-depth SSRF guard before `robots.txt` or page/asset fetch.
                if is_redirect_ssrf_blocked(&start_url_c, &task.url) {
                    return None;
                }

                let origin_key = origin_key_for(&task.url);

                // Fetch & check `robots.txt` per origin when enabled.
                let mut effective_delay = base_delay;
                if respect_robots {
                    let rules = get_or_fetch_robots(&client_c, &origin_key, &robots_c).await;
                    let path_q = path_and_query_for(&task.url);
                    if !rules.is_allowed(&path_q) {
                        return None;
                    }
                    if let Some(crawl_ms) = rules.crawl_delay_ms {
                        let clamped = crawl_ms.min(MAX_CRAWL_DELAY_MS);
                        effective_delay = effective_delay.max(Duration::from_millis(clamped));
                    }
                }

                // Polite per-host request pacing (checked arithmetic prevents Instant overflow).
                if !effective_delay.is_zero() {
                    let host_key = task
                        .url
                        .host_str()
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    let wait_for = {
                        let mut guard = host_delay_c.lock().await;
                        let now = Instant::now();
                        let next_allowed = guard
                            .get(&host_key)
                            .and_then(|last| last.checked_add(effective_delay))
                            .unwrap_or(now);
                        let sleep_dur = next_allowed.saturating_duration_since(now);
                        let next_stamp = now.checked_add(sleep_dur).unwrap_or(now);
                        guard.insert(host_key, next_stamp);
                        sleep_dur
                    };
                    if !wait_for.is_zero() {
                        tokio::select! {
                            _ = cancel_c.cancelled() => return None,
                            _ = tokio::time::sleep(wait_for) => {}
                        }
                    }
                }

                Some(
                    fetch_and_process_node(
                        &client_c,
                        &project_c,
                        &start_url_c,
                        &save_root_c,
                        task,
                        &prior_c,
                        &robots_c,
                    )
                    .await,
                )
            });
        }

        if join_set.is_empty() {
            break;
        }

        let next_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                join_set.abort_all();
                return Ok(GrabberRunReport {
                    project_id: project.id.clone(),
                    state: GrabberRunState::Cancelled,
                    pages_crawled,
                    assets_matched,
                    assets_downloaded,
                    assets_skipped_unchanged,
                    links_rewritten: 0,
                    assets: collected_assets,
                    error: Some("Crawl cancelled by user".to_string()),
                });
            }
            res = join_set.join_next() => res,
        };

        let Some(Ok(Some(node))) = next_res else {
            continue;
        };

        visited.insert(node.final_url.as_str().to_string());
        if node.is_page {
            pages_crawled += 1;
        }

        if let Some(asset) = node.asset {
            url_to_local.insert(
                node.requested_url.as_str().to_string(),
                asset.local_rel_path.clone(),
            );
            url_to_local.insert(asset.url.clone(), asset.local_rel_path.clone());
            if asset.status == "downloaded" {
                assets_matched += 1;
                assets_downloaded += 1;
            } else if asset.status == "skipped_unchanged" {
                assets_matched += 1;
                assets_skipped_unchanged += 1;
            }
            if let Some((disk_path, is_css)) = node.rewritable_disk_path {
                rewritable_docs.push((
                    node.final_url.clone(),
                    asset.local_rel_path.clone(),
                    disk_path,
                    is_css,
                ));
            }
            collected_assets.push(asset);
        }

        // Enqueue newly discovered links within depth, domain scope, and memory caps.
        if collected_assets.len() < max_files && pages_crawled < max_pages {
            for link in node.discovered_links {
                if visited.len() >= max_visited {
                    break;
                }
                let next_depth = if link.is_embedded_asset {
                    node.depth
                } else {
                    node.depth.saturating_add(1)
                };
                if next_depth > project.max_depth {
                    continue;
                }
                let Some(next_ext_hops) = check_domain_scope(
                    &clean_start,
                    &link.url,
                    project.domain_scope,
                    project.external_max_depth,
                    node.external_hops,
                ) else {
                    continue;
                };
                if is_redirect_ssrf_blocked(&clean_start, &link.url) {
                    continue;
                }
                let key = link.url.as_str().to_string();
                if visited.insert(key) {
                    queue.push_back(CrawlTask {
                        url: link.url,
                        depth: next_depth,
                        external_hops: next_ext_hops,
                    });
                }
            }
        } else {
            drop(node.discovered_links);
        }

        on_progress(
            GrabberRunState::Downloading,
            pages_crawled,
            assets_matched,
            assets_downloaded,
            assets_skipped_unchanged,
        );
    }

    // Offline website mirroring link rewrite pass
    let mut links_rewritten: u32 = 0;
    if project.rewrite_links_offline || project.template == GrabberTemplate::OfflineMirror {
        on_progress(
            GrabberRunState::Rewriting,
            pages_crawled,
            assets_matched,
            assets_downloaded,
            assets_skipped_unchanged,
        );

        for (doc_url, local_rel, disk_path, is_css) in rewritable_docs {
            if let Ok(raw_bytes) = tokio::fs::read(to_windows_extended_path(&disk_path)).await {
                let (text, had_non_utf8) = decode_bytes_preserving_pua(&raw_bytes);
                let (rewritten, n) = if is_css {
                    rewrite_css_links_offline(&text, &doc_url, &local_rel, &url_to_local)
                } else {
                    rewrite_html_links_offline(&text, &doc_url, &local_rel, &url_to_local)
                };
                if n > 0 {
                    let path_c = disk_path.clone();
                    let data = encode_bytes_restoring_pua(&rewritten, had_non_utf8);
                    if tokio::task::spawn_blocking(move || write_bytes_to_path(&path_c, &data))
                        .await
                        .is_ok_and(|r| r.is_ok())
                    {
                        links_rewritten += n;
                    }
                }
            }
        }
    }

    on_progress(
        GrabberRunState::Completed,
        pages_crawled,
        assets_matched,
        assets_downloaded,
        assets_skipped_unchanged,
    );

    Ok(GrabberRunReport {
        project_id: project.id.clone(),
        state: GrabberRunState::Completed,
        pages_crawled,
        assets_matched,
        assets_downloaded,
        assets_skipped_unchanged,
        links_rewritten,
        assets: collected_assets,
        error: None,
    })
}

async fn get_or_fetch_robots(
    client: &Client,
    origin_key: &str,
    cache: &Arc<Mutex<HashMap<String, Arc<tokio::sync::OnceCell<RobotsRules>>>>>,
) -> RobotsRules {
    let cell = {
        let mut guard = cache.lock().await;
        guard
            .entry(origin_key.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new()))
            .clone()
    };

    cell.get_or_init(|| async move {
        let Ok(mut current_url) = Url::parse(&format!("{origin_key}/robots.txt")) else {
            return RobotsRules::default();
        };
        let origin_is_local = current_url
            .host_str()
            .is_some_and(is_private_or_loopback_host);

        for _hop in 0..=5 {
            let Ok(mut resp) = client.get(current_url.clone()).send().await else {
                return RobotsRules::default();
            };
            if resp.status().is_redirection() {
                let Some(loc) = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                else {
                    return RobotsRules::default();
                };
                let Ok(next_url) = current_url.join(loc.trim()) else {
                    return RobotsRules::default();
                };
                if !matches!(next_url.scheme(), "http" | "https")
                    || (!origin_is_local && is_redirect_ssrf_blocked(&current_url, &next_url))
                {
                    return RobotsRules::disallow_all();
                }
                current_url = next_url;
                continue;
            }
            if resp.status().is_server_error() {
                return RobotsRules::disallow_all();
            }
            if !resp.status().is_success() {
                return RobotsRules::default();
            }
            let mut buf = Vec::with_capacity(
                resp.content_length()
                    .map(|n| (n as usize).min(MAX_ROBOTS_BYTES))
                    .unwrap_or(4096),
            );
            while let Ok(Some(chunk)) = resp.chunk().await {
                let remaining = MAX_ROBOTS_BYTES.saturating_sub(buf.len());
                if remaining == 0 {
                    break;
                }
                let take = chunk.len().min(remaining);
                buf.extend_from_slice(&chunk[..take]);
                if take < chunk.len() {
                    break;
                }
            }
            let body = String::from_utf8_lossy(&buf);
            return RobotsRules::parse(&body);
        }
        RobotsRules::default()
    })
    .await
    .clone()
}

fn origin_key_for(url: &Url) -> String {
    format!(
        "{}://{}{}",
        url.scheme(),
        url.host_str().unwrap_or_default().to_ascii_lowercase(),
        url.port().map(|p| format!(":{p}")).unwrap_or_default()
    )
}

fn path_and_query_for(url: &Url) -> String {
    match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_string(),
    }
}

/// Returns `true` if `ip` is loopback, private (RFC 1918 / ULA), link-local (including cloud
/// metadata `169.254.169.254` and `fe80::/10`), CGNAT (`100.64.0.0/10`), unspecified, broadcast,
/// or multicast.
pub fn is_disallowed_ssrf_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let oct = v4.octets();
            let is_cgnat = oct[0] == 100 && (oct[1] & 0xC0) == 0x40;
            let is_this_network = oct[0] == 0; // 0.0.0.0/8
            let is_ietf_protocol = oct[0] == 192 && oct[1] == 0 && oct[2] == 0; // 192.0.0.0/24
            let is_benchmark = oct[0] == 198 && (oct[1] & 0xFE) == 18; // 198.18.0.0/15
            let is_reserved_future = oct[0] >= 240; // 240.0.0.0/4
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || is_cgnat
                || is_this_network
                || is_ietf_protocol
                || is_benchmark
                || is_reserved_future
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_disallowed_ssrf_ip(IpAddr::V4(mapped));
            }
            let segs = v6.segments();
            // IPv4-compatible ::/96 (deprecated, e.g. ::127.0.0.1)
            if segs[..6] == [0; 6] {
                return true;
            }
            // NAT64 well-known prefix 64:ff9b::/96 -> inspect embedded IPv4
            if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2..6] == [0; 4] {
                let embedded = std::net::Ipv4Addr::new(
                    (segs[6] >> 8) as u8,
                    segs[6] as u8,
                    (segs[7] >> 8) as u8,
                    segs[7] as u8,
                );
                return is_disallowed_ssrf_ip(IpAddr::V4(embedded));
            }
            // NAT64 local-use 64:ff9b:1::/48
            if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2] == 0x0001 {
                return true;
            }
            // 6to4 2002::/16 -> inspect embedded IPv4 in segs[1..3]
            if segs[0] == 0x2002 {
                let embedded = std::net::Ipv4Addr::new(
                    (segs[1] >> 8) as u8,
                    segs[1] as u8,
                    (segs[2] >> 8) as u8,
                    segs[2] as u8,
                );
                return is_disallowed_ssrf_ip(IpAddr::V4(embedded));
            }
            // Teredo 2001::/32
            if segs[0] == 0x2001 && segs[1] == 0x0000 {
                return true;
            }
            let seg0 = segs[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg0 & 0xfe00) == 0xfc00 // Unique local fc00::/7
                || (seg0 & 0xffc0) == 0xfe80 // Link-local fe80::/10
                || (seg0 & 0xffc0) == 0xfec0 // Deprecated site-local fec0::/10
        }
    }
}

pub fn is_private_or_loopback_host(host: &str) -> bool {
    let clean = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if clean == "localhost" || clean.ends_with(".localhost") {
        return true;
    }
    if let Ok(ip) = clean.parse::<IpAddr>() {
        return is_disallowed_ssrf_ip(ip);
    }
    false
}

/// DNS resolver wrapper for public Site Grabber crawls that blocks hostnames resolving to
/// loopback, private, link-local, metadata, or CGNAT IP addresses (preventing DNS-rebinding SSRF).
pub struct SsrfGuardedDnsResolver;

impl reqwest::dns::Resolve for SsrfGuardedDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        ProxyAwareSsrfDnsResolver::new(Vec::new()).resolve(name)
    }
}

struct ProxyAwareSsrfDnsResolver {
    allowed_proxy_hosts: Vec<String>,
}

impl ProxyAwareSsrfDnsResolver {
    fn new(allowed_proxy_hosts: Vec<String>) -> Self {
        Self {
            allowed_proxy_hosts: allowed_proxy_hosts
                .into_iter()
                .map(|h| {
                    h.trim()
                        .trim_start_matches('[')
                        .trim_end_matches(']')
                        .to_ascii_lowercase()
                })
                .filter(|h| !h.is_empty())
                .collect(),
        }
    }
}

impl reqwest::dns::Resolve for ProxyAwareSsrfDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        let is_allowed_proxy = self
            .allowed_proxy_hosts
            .iter()
            .any(|p| p.eq_ignore_ascii_case(host.trim_end_matches('.')));
        Box::pin(async move {
            let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .collect();
            if addrs.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    format!("DNS resolution returned no addresses for '{host}'"),
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            if !is_allowed_proxy && addrs.iter().any(|a| is_disallowed_ssrf_ip(a.ip())) {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("SSRF guard blocked private/loopback DNS resolution for '{host}'"),
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            let iter: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

const MAX_CACHED_GRABBER_CLIENTS: usize = 4;

fn grabber_client_cache()
-> &'static std::sync::Mutex<HashMap<String, (Instant, Instant, Client)>> {
    static GRABBER_CLIENT_CACHE: std::sync::OnceLock<
        std::sync::Mutex<HashMap<String, (Instant, Instant, Client)>>,
    > = std::sync::OnceLock::new();
    GRABBER_CLIENT_CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Clears cached Site Grabber HTTP clients cleanly.
pub fn clear_grabber_client_cache() {
    if let Ok(mut guard) = grabber_client_cache().lock() {
        guard.clear();
    }
}

/// Builds (or returns a cached) non-redirecting HTTP client for Site Grabber. When `start_url`
/// is a public origin, attaches [`SsrfGuardedDnsResolver`] so DNS-resolved private/loopback
/// hosts are blocked before TCP connect while avoiding repeated TLS root-store initialization.
pub fn build_grabber_http_client(
    start_url: &str,
    proxy: Option<&zing_ipc::ProxyConfig>,
) -> Result<Client, CoreError> {
    let start_is_local = Url::parse(start_url.trim())
        .ok()
        .and_then(|u| u.host_str().map(is_private_or_loopback_host))
        .unwrap_or(false);

    if start_is_local {
        return crate::net::proxy::build_http_client_no_redirect_with_proxy(proxy);
    }

    if let Some(cfg) = proxy
        && !matches!(cfg.kind, zing_ipc::ProxyKind::None | zing_ipc::ProxyKind::System)
    {
        let mut allowed = vec![cfg.host.clone()];
        for fb in &cfg.fallback_proxies {
            allowed.push(fb.host.clone());
        }
        return crate::net::proxy::build_http_client_no_redirect_with_proxy_and_dns(
            proxy,
            Some(Arc::new(ProxyAwareSsrfDnsResolver::new(allowed))),
        );
    }

    let cache_key = serde_json::to_string(&proxy).ok().map(|raw| {
        let zeroized = Zeroizing::new(raw);
        hex::encode(Sha256::digest(zeroized.as_bytes()))
    });
    let is_system_proxy = proxy.is_some_and(|p| p.kind == zing_ipc::ProxyKind::System);

    if let Some(ref key) = cache_key
        && let Ok(mut guard) = grabber_client_cache().lock()
        && let Some((created_at, last_used, client)) = guard.get_mut(key)
        && (!is_system_proxy || created_at.elapsed() <= Duration::from_secs(120))
    {
        *last_used = Instant::now();
        return Ok(client.clone());
    }

    let mut allowed_proxy_hosts = Vec::new();
    let system_rules = if is_system_proxy {
        crate::net::proxy::detect_windows_system_proxy_rules()
    } else {
        None
    };
    if let Some(ref rules) = system_rules {
        allowed_proxy_hosts = crate::net::proxy::windows_proxy_hosts(rules);
    }

    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(ProxyAwareSsrfDnsResolver::new(allowed_proxy_hosts)))
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .user_agent(concat!("Zing/", env!("CARGO_PKG_VERSION")))
        .pool_max_idle_per_host(8)
        .pool_idle_timeout(Duration::from_secs(20))
        .http2_adaptive_window(true)
        .http2_initial_stream_window_size(512 * 1024)
        .http2_initial_connection_window_size(2 * 1024 * 1024)
        .no_gzip()
        .no_brotli()
        .no_deflate();

    if proxy.is_some_and(|p| p.kind == zing_ipc::ProxyKind::None) {
        builder = builder.no_proxy();
    } else if let Some(ref rules) = system_rules {
        builder = crate::net::proxy::apply_windows_proxy_rules_to_builder(builder, rules)?;
    }

    let built = builder
        .build()
        .map_err(|e| CoreError::Network(sanitize_error_text(&e.to_string())))?;

    if let Some(key) = cache_key
        && let Ok(mut guard) = grabber_client_cache().lock()
    {
        if !guard.contains_key(&key) && guard.len() >= MAX_CACHED_GRABBER_CLIENTS
            && let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, (_, last_used, _))| *last_used)
                .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest_key);
        }
        let now = Instant::now();
        guard.insert(key, (now, now, built.clone()));
    }

    Ok(built)
}

/// Blocks SSRF redirects from public origins into loopback/private/link-local addresses while
/// still allowing local/loopback crawls started directly against a loopback origin.
fn is_redirect_ssrf_blocked(start_url: &Url, target_url: &Url) -> bool {
    let start_is_local = start_url
        .host_str()
        .is_some_and(is_private_or_loopback_host);
    let target_is_local = target_url
        .host_str()
        .is_some_and(is_private_or_loopback_host);
    !start_is_local && target_is_local
}

struct NodeOutcome {
    requested_url: Url,
    final_url: Url,
    depth: u32,
    external_hops: u32,
    is_page: bool,
    asset: Option<GrabberAsset>,
    rewritable_disk_path: Option<(PathBuf, bool)>,
    discovered_links: Vec<DiscoveredLink>,
}

fn empty_outcome(requested_url: Url, final_url: Url, depth: u32, external_hops: u32) -> NodeOutcome {
    NodeOutcome {
        requested_url,
        final_url,
        depth,
        external_hops,
        is_page: false,
        asset: None,
        rewritable_disk_path: None,
        discovered_links: Vec::new(),
    }
}

async fn fetch_and_process_node(
    client: &Client,
    project: &GrabberProject,
    start_url: &Url,
    save_root: &Path,
    task: CrawlTask,
    prior_assets: &Arc<HashMap<String, GrabberAsset>>,
    robots_cache: &Arc<Mutex<HashMap<String, Arc<tokio::sync::OnceCell<RobotsRules>>>>>,
) -> NodeOutcome {
    let requested_url = task.url.clone();
    let mut current_url = task.url.clone();
    let mut current_ext_hops = task.external_hops;
    let mut seen_hops: HashSet<String> = HashSet::new();
    seen_hops.insert(current_url.as_str().to_string());

    let (resp, final_url, prior, prior_local_exists) = {
        let mut hops = 0usize;
        loop {
            let prior = prior_assets
                .get(current_url.as_str())
                .or_else(|| prior_assets.get(requested_url.as_str()))
                .cloned();
            let prior_local_exists = prior.as_ref().is_some_and(|p| {
                join_confined_rel_path(save_root, &p.local_rel_path)
                    .map(|disk| to_windows_extended_path(&disk).is_file())
                    .unwrap_or(false)
            });

            let mut req = client.get(current_url.clone());
            if prior_local_exists && let Some(ref p) = prior {
                if let Some(ref etag) = p.etag {
                    req = req.header(IF_NONE_MATCH, etag);
                }
                if let Some(ref lm) = p.last_modified {
                    req = req.header(IF_MODIFIED_SINCE, lm);
                }
            }

            let resp = match req.send().await {
                Ok(r) => r,
                Err(_) => {
                    return empty_outcome(requested_url, current_url, task.depth, current_ext_hops);
                }
            };

            let status = resp.status();
            // Manual redirect validation when client has `Policy::none()`: validate every hop
            // against redirect loops, SSRF/loopback boundaries, DomainScope, and robots.txt.
            if status.is_redirection()
                && let Some(loc_val) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok())
            {
                hops += 1;
                if hops > MAX_REDIRECT_HOPS {
                    return empty_outcome(requested_url, current_url, task.depth, current_ext_hops);
                }
                let Some(next_url) = resolve_crawl_url(&current_url, loc_val) else {
                    return empty_outcome(requested_url, current_url, task.depth, current_ext_hops);
                };
                if !seen_hops.insert(next_url.as_str().to_string()) {
                    return empty_outcome(requested_url, next_url, task.depth, current_ext_hops);
                }
                if is_redirect_ssrf_blocked(start_url, &next_url) {
                    return empty_outcome(requested_url, next_url, task.depth, current_ext_hops);
                }
                let Some(next_ext) = check_domain_scope(
                    start_url,
                    &next_url,
                    project.domain_scope,
                    project.external_max_depth,
                    current_ext_hops,
                ) else {
                    return empty_outcome(requested_url, next_url, task.depth, current_ext_hops);
                };
                if project.respect_robots_txt {
                    let rules =
                        get_or_fetch_robots(client, &origin_key_for(&next_url), robots_cache).await;
                    if !rules.is_allowed(&path_and_query_for(&next_url)) {
                        return empty_outcome(requested_url, next_url, task.depth, next_ext);
                    }
                }
                current_url = next_url;
                current_ext_hops = next_ext;
                continue;
            }

            // Defense-in-depth if caller passed a redirect-following Client: validate final URL too.
            let mut final_url = resp.url().clone();
            final_url.set_fragment(None);
            if final_url != current_url {
                if !matches!(final_url.scheme(), "http" | "https")
                    || is_redirect_ssrf_blocked(start_url, &final_url)
                {
                    return empty_outcome(requested_url, final_url, task.depth, current_ext_hops);
                }
                let Some(next_ext) = check_domain_scope(
                    start_url,
                    &final_url,
                    project.domain_scope,
                    project.external_max_depth,
                    current_ext_hops,
                ) else {
                    return empty_outcome(requested_url, final_url, task.depth, current_ext_hops);
                };
                if project.respect_robots_txt {
                    let rules =
                        get_or_fetch_robots(client, &origin_key_for(&final_url), robots_cache)
                            .await;
                    if !rules.is_allowed(&path_and_query_for(&final_url)) {
                        return empty_outcome(requested_url, final_url, task.depth, next_ext);
                    }
                }
                current_ext_hops = next_ext;
            }

            let eff_prior = prior.or_else(|| prior_assets.get(final_url.as_str()).cloned());
            let eff_prior_exists = prior_local_exists
                || eff_prior.as_ref().is_some_and(|p| {
                    join_confined_rel_path(save_root, &p.local_rel_path)
                        .map(|disk| to_windows_extended_path(&disk).is_file())
                        .unwrap_or(false)
                });
            break (resp, final_url, eff_prior, eff_prior_exists);
        }
    };

    let status = resp.status();

    // Handle `304 Not Modified` during periodic sync!
    if status == StatusCode::NOT_MODIFIED
        && prior_local_exists
        && let Some(mut p) = prior
    {
        let mut discovered_links = Vec::new();
        let is_html = p
            .content_type
            .as_deref()
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/html"));
        let is_css = p
            .content_type
            .as_deref()
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/css"));
        let disk_path = join_confined_rel_path(save_root, &p.local_rel_path).ok();
        if !p.discovered_links.is_empty() {
            // Authoritative original remote URLs persisted on Run 1 so 304 sync NEVER crawls
            // already-rewritten offline filenames (`docs/guide.html`, `_external/...`) as URLs.
            for link in &p.discovered_links {
                if let Ok(u) = Url::parse(&link.url) {
                    discovered_links.push(DiscoveredLink {
                        url: u,
                        is_embedded_asset: link.is_embedded_asset,
                    });
                }
            }
        } else if !(project.rewrite_links_offline || project.template == GrabberTemplate::OfflineMirror)
            && let Some(ref dp) = disk_path
            && (is_html || is_css)
            && let Ok(raw) = tokio::fs::read(to_windows_extended_path(dp)).await
        {
            let (text, _) = decode_bytes_preserving_pua(&raw);
            discovered_links = if is_html {
                extract_html_links(&text, &final_url)
            } else {
                extract_css_links(&text, &final_url)
            };
        }
        p.status = "skipped_unchanged".to_string();
        return NodeOutcome {
            requested_url,
            final_url,
            depth: task.depth,
            external_hops: current_ext_hops,
            is_page: is_html,
            asset: Some(p),
            rewritable_disk_path: disk_path.filter(|_| is_html || is_css).map(|d| (d, is_css)),
            discovered_links,
        };
    }

    if !status.is_success() {
        return empty_outcome(requested_url, final_url, task.depth, current_ext_hops);
    }

    let content_type = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let etag = resp
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let last_modified = resp
        .headers()
        .get(LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let content_len = resp
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());

    let ct_lower = content_type
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_html = ct_lower.contains("text/html") || ct_lower.contains("application/xhtml");
    let is_css = ct_lower.contains("text/css")
        || extract_url_extension(&final_url).as_deref() == Some("css");

    // Pre-filter huge non-HTML/non-CSS assets before reading body if filters exclude them.
    if !is_html
        && !is_css
        && !matches_asset_filters(project, &final_url, content_type.as_deref(), content_len)
    {
        return empty_outcome(requested_url, final_url, task.depth, current_ext_hops);
    }

    let local_rel = map_url_to_local_rel_path(start_url, &final_url, content_type.as_deref());
    let disk_path_opt = join_confined_rel_path(save_root, &local_rel).ok();

    // Non-HTML/non-CSS binary assets stream directly to disk (~64 KiB RAM) instead of
    // buffering the entire response into heap memory.
    if !is_html && !is_css {
        let Some(disk_path) = disk_path_opt else {
            return empty_outcome(requested_url, final_url, task.depth, current_ext_hops);
        };
        if let Some(parent) = disk_path.parent()
            && tokio::fs::create_dir_all(to_windows_extended_path(parent))
                .await
                .is_err()
        {
            return empty_outcome(requested_url, final_url, task.depth, current_ext_hops);
        }
        let tmp_path = PathBuf::from(format!(
            "{}.zinggrabtmp.{}",
            disk_path.display(),
            uuid::Uuid::now_v7()
        ));
        let tmp_eff = to_windows_extended_path(&tmp_path);
        let Ok(file) = tokio::fs::File::create(&tmp_eff).await else {
            return empty_outcome(requested_url, final_url, task.depth, current_ext_hops);
        };
        let mut writer = tokio::io::BufWriter::with_capacity(64 * 1024, file);
        let mut actual_size = 0u64;
        // Enforce a 512 MiB default per-file cap when `max_file_bytes` is unset so tarpit/endless
        // responses cannot exhaust disk space.
        let max_file_bytes = Some(project.max_file_bytes.unwrap_or(512 * 1024 * 1024));
        let mut stream = resp.bytes_stream();
        let mut ok = true;

        while let Some(chunk_res) = stream.next().await {
            let Ok(chunk) = chunk_res else {
                ok = false;
                break;
            };
            actual_size = actual_size.saturating_add(chunk.len() as u64);
            if let Some(max_b) = max_file_bytes
                && actual_size > max_b
            {
                ok = false;
                break;
            }
            if writer.write_all(&chunk).await.is_err() {
                ok = false;
                break;
            }
        }
        if ok && writer.flush().await.is_err() {
            ok = false;
        }
        drop(writer);

        let should_save = ok
            && matches_asset_filters(
                project,
                &final_url,
                content_type.as_deref(),
                Some(actual_size),
            );
        if !should_save {
            let _ = tokio::fs::remove_file(&tmp_eff).await;
            return empty_outcome(requested_url, final_url, task.depth, current_ext_hops);
        }
        let dst_eff = to_windows_extended_path(&disk_path);
        let _ = tokio::fs::remove_file(&dst_eff).await;
        if tokio::fs::rename(&tmp_eff, &dst_eff).await.is_err() {
            let _ = tokio::fs::remove_file(&tmp_eff).await;
            return empty_outcome(requested_url, final_url, task.depth, current_ext_hops);
        }

        let asset = GrabberAsset {
            url: final_url.as_str().to_string(),
            local_rel_path: local_rel,
            content_type,
            size_bytes: Some(actual_size),
            depth: task.depth,
            status: "downloaded".to_string(),
            etag,
            last_modified,
            discovered_links: Vec::new(),
        };
        return NodeOutcome {
            requested_url,
            final_url,
            depth: task.depth,
            external_hops: current_ext_hops,
            is_page: false,
            asset: Some(asset),
            rewritable_disk_path: None,
            discovered_links: Vec::new(),
        };
    }

    // HTML / CSS path: buffer up to `MAX_PARSE_BYTES` in RAM for link discovery; if the body
    // exceeds `MAX_PARSE_BYTES`, spill straight to disk so mislabeled huge responses never OOM.
    let mut body_buf: Vec<u8> = Vec::with_capacity(
        content_len
            .map(|n| (n as usize).min(MAX_PARSE_BYTES))
            .unwrap_or(16 * 1024),
    );
    let mut spilled_tmp: Option<(PathBuf, tokio::io::BufWriter<tokio::fs::File>)> = None;
    let mut actual_size = 0u64;
    let max_file_bytes = Some(project.max_file_bytes.unwrap_or(512 * 1024 * 1024));
    let mut stream = resp.bytes_stream();

    while let Some(chunk_res) = stream.next().await {
        let Ok(chunk) = chunk_res else {
            if let Some((tp, w)) = spilled_tmp {
                drop(w);
                let _ = tokio::fs::remove_file(to_windows_extended_path(&tp)).await;
            }
            return NodeOutcome {
                requested_url,
                final_url,
                depth: task.depth,
                external_hops: current_ext_hops,
                is_page: is_html,
                asset: None,
                rewritable_disk_path: None,
                discovered_links: Vec::new(),
            };
        };
        actual_size = actual_size.saturating_add(chunk.len() as u64);
        if spilled_tmp.is_none() && body_buf.len().saturating_add(chunk.len()) <= MAX_PARSE_BYTES {
            body_buf.extend_from_slice(&chunk);
            continue;
        }
        // Spill oversized HTML/CSS to disk (no link parsing beyond MAX_PARSE_BYTES).
        if spilled_tmp.is_none() {
            if let Some(max_b) = max_file_bytes
                && actual_size > max_b
            {
                return NodeOutcome {
                    requested_url,
                    final_url,
                    depth: task.depth,
                    external_hops: current_ext_hops,
                    is_page: is_html,
                    asset: None,
                    rewritable_disk_path: None,
                    discovered_links: Vec::new(),
                };
            }
            let Some(ref disk_path) = disk_path_opt else {
                return NodeOutcome {
                    requested_url,
                    final_url,
                    depth: task.depth,
                    external_hops: current_ext_hops,
                    is_page: is_html,
                    asset: None,
                    rewritable_disk_path: None,
                    discovered_links: Vec::new(),
                };
            };
            if let Some(parent) = disk_path.parent()
                && tokio::fs::create_dir_all(to_windows_extended_path(parent))
                    .await
                    .is_err()
            {
                return NodeOutcome {
                    requested_url,
                    final_url,
                    depth: task.depth,
                    external_hops: current_ext_hops,
                    is_page: is_html,
                    asset: None,
                    rewritable_disk_path: None,
                    discovered_links: Vec::new(),
                };
            }
            let tmp_path = PathBuf::from(format!(
                "{}.zinggrabtmp.{}",
                disk_path.display(),
                uuid::Uuid::now_v7()
            ));
            let Ok(file) = tokio::fs::File::create(to_windows_extended_path(&tmp_path)).await
            else {
                return NodeOutcome {
                    requested_url,
                    final_url,
                    depth: task.depth,
                    external_hops: current_ext_hops,
                    is_page: is_html,
                    asset: None,
                    rewritable_disk_path: None,
                    discovered_links: Vec::new(),
                };
            };
            let mut writer = tokio::io::BufWriter::with_capacity(64 * 1024, file);
            if writer.write_all(&body_buf).await.is_err() {
                drop(writer);
                let _ = tokio::fs::remove_file(to_windows_extended_path(&tmp_path)).await;
                return NodeOutcome {
                    requested_url,
                    final_url,
                    depth: task.depth,
                    external_hops: current_ext_hops,
                    is_page: is_html,
                    asset: None,
                    rewritable_disk_path: None,
                    discovered_links: Vec::new(),
                };
            }
            body_buf = Vec::new();
            spilled_tmp = Some((tmp_path, writer));
        }
        if let Some(max_b) = max_file_bytes
            && actual_size > max_b
        {
            if let Some((tp, w)) = spilled_tmp.take() {
                drop(w);
                let _ = tokio::fs::remove_file(to_windows_extended_path(&tp)).await;
            }
            return NodeOutcome {
                requested_url,
                final_url,
                depth: task.depth,
                external_hops: current_ext_hops,
                is_page: is_html,
                asset: None,
                rewritable_disk_path: None,
                discovered_links: Vec::new(),
            };
        }
        if let Some((ref tp, ref mut w)) = spilled_tmp
            && w.write_all(&chunk).await.is_err()
        {
            let tp_rm = tp.clone();
            drop(spilled_tmp);
            let _ = tokio::fs::remove_file(to_windows_extended_path(&tp_rm)).await;
            return NodeOutcome {
                requested_url,
                final_url,
                depth: task.depth,
                external_hops: current_ext_hops,
                is_page: is_html,
                asset: None,
                rewritable_disk_path: None,
                discovered_links: Vec::new(),
            };
        }
    }

    let discovered_links = if spilled_tmp.is_none() && body_buf.len() <= MAX_PARSE_BYTES {
        if is_html {
            let (text, _) = decode_bytes_preserving_pua(&body_buf);
            extract_html_links(&text, &final_url)
        } else if is_css {
            let (text, _) = decode_bytes_preserving_pua(&body_buf);
            extract_css_links(&text, &final_url)
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let should_save = matches_asset_filters(
        project,
        &final_url,
        content_type.as_deref(),
        Some(actual_size),
    );
    if !should_save {
        if let Some((tp, w)) = spilled_tmp {
            drop(w);
            let _ = tokio::fs::remove_file(to_windows_extended_path(&tp)).await;
        }
        return NodeOutcome {
            requested_url,
            final_url,
            depth: task.depth,
            external_hops: current_ext_hops,
            is_page: is_html,
            asset: None,
            rewritable_disk_path: None,
            discovered_links,
        };
    }

    let Some(disk_path) = disk_path_opt else {
        if let Some((tp, w)) = spilled_tmp {
            drop(w);
            let _ = tokio::fs::remove_file(to_windows_extended_path(&tp)).await;
        }
        return NodeOutcome {
            requested_url,
            final_url,
            depth: task.depth,
            external_hops: current_ext_hops,
            is_page: is_html,
            asset: None,
            rewritable_disk_path: None,
            discovered_links,
        };
    };

    let write_ok = if let Some((tp, mut w)) = spilled_tmp {
        let flushed = w.flush().await.is_ok();
        drop(w);
        let tp_eff = to_windows_extended_path(&tp);
        if flushed {
            let dst_eff = to_windows_extended_path(&disk_path);
            let _ = tokio::fs::remove_file(&dst_eff).await;
            if tokio::fs::rename(&tp_eff, &dst_eff).await.is_ok() {
                true
            } else {
                let _ = tokio::fs::remove_file(&tp_eff).await;
                false
            }
        } else {
            let _ = tokio::fs::remove_file(&tp_eff).await;
            false
        }
    } else {
        let dp_clone = disk_path.clone();
        // Move owned `body_buf` directly into `spawn_blocking` with zero extra allocation.
        tokio::task::spawn_blocking(move || write_bytes_to_path(&dp_clone, &body_buf))
            .await
            .is_ok_and(|r| r.is_ok())
    };

    if !write_ok {
        return NodeOutcome {
            requested_url,
            final_url,
            depth: task.depth,
            external_hops: current_ext_hops,
            is_page: is_html,
            asset: None,
            rewritable_disk_path: None,
            discovered_links,
        };
    }

    let keep_discovered_for_offline =
        project.rewrite_links_offline || project.template == GrabberTemplate::OfflineMirror;
    let asset = GrabberAsset {
        url: final_url.as_str().to_string(),
        local_rel_path: local_rel,
        content_type,
        size_bytes: Some(actual_size),
        depth: task.depth,
        status: "downloaded".to_string(),
        etag,
        last_modified,
        discovered_links: if (is_html || is_css) && keep_discovered_for_offline {
            discovered_links
                .iter()
                .map(|l| GrabberDiscoveredLink {
                    url: l.url.as_str().to_string(),
                    is_embedded_asset: l.is_embedded_asset,
                })
                .collect()
        } else {
            Vec::new()
        },
    };

    let rewritable_disk_path = if is_html || is_css {
        Some((disk_path, is_css))
    } else {
        None
    };

    NodeOutcome {
        requested_url,
        final_url,
        depth: task.depth,
        external_hops: current_ext_hops,
        is_page: is_html,
        asset: Some(asset),
        rewritable_disk_path,
        discovered_links,
    }
}

/// Computes the next scheduled sync timestamp (epoch ms) from `now_ms` for a `PeriodicSyncConfig`.
pub fn compute_next_sync_ms(
    cfg: &zing_ipc::PeriodicSyncConfig,
    now_ms: i64,
) -> Option<i64> {
    if !cfg.enabled {
        return None;
    }
    cfg.frequency
        .interval_ms()
        .map(|interval| now_ms.saturating_add(interval))
}

/// Normalizes a `GrabberProject` before persisting (assigning ID, timestamps, template defaults if empty, and `next_sync_ms`).
pub fn normalize_grabber_project(mut project: GrabberProject, default_save_dir: &Path) -> GrabberProject {
    let now_ms = Utc::now().timestamp_millis();
    if project.id.trim().is_empty() {
        project.id = uuid::Uuid::now_v7().to_string();
    }
    if project.name.trim().is_empty() {
        let host = Url::parse(&project.start_url)
            .ok()
            .and_then(|u| u.host_str().map(ToString::to_string))
            .unwrap_or_else(|| "Website".to_string());
        project.name = format!("Grab {host}");
    }
    if project.save_dir.trim().is_empty() {
        let safe_name = sanitize_windows_filename(&project.name);
        let folder = if safe_name.is_empty() {
            "grabber-project".to_string()
        } else {
            safe_name
        };
        project.save_dir = default_save_dir
            .join("Grabber")
            .join(folder)
            .to_string_lossy()
            .into_owned();
    }
    if project.created_at_ms == 0 {
        project.created_at_ms = now_ms;
    }
    project.concurrency = project.concurrency.clamp(1, 16);
    project.max_depth = project.max_depth.min(10);
    project.max_files = project.max_files.clamp(1, 10_000);
    if project.template == GrabberTemplate::OfflineMirror {
        project.rewrite_links_offline = true;
    }
    if project.sync.enabled && project.sync.next_sync_ms.is_none() {
        project.sync.next_sync_ms = compute_next_sync_ms(&project.sync, now_ms);
    } else if !project.sync.enabled {
        project.sync.next_sync_ms = None;
    }
    project
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn robots_txt_parses_allow_disallow_longest_match_and_crawl_delay() {
        let body = r#"
User-agent: *
Disallow: /private/
Allow: /private/public.html
Crawl-delay: 0.5
"#;
        let rules = RobotsRules::parse(body);
        assert!(!rules.is_allowed("/private/secret.pdf"));
        assert!(rules.is_allowed("/private/public.html"));
        assert!(rules.is_allowed("/images/photo.png"));
        assert_eq!(rules.crawl_delay_ms, Some(500));
    }

    #[test]
    fn domain_scope_enforces_same_subdomain_and_external_depth() {
        let start = Url::parse("https://www.example.com/index.html").unwrap();
        let same = Url::parse("https://www.example.com/about").unwrap();
        let sub = Url::parse("https://cdn.example.com/a.png").unwrap();
        let ext = Url::parse("https://other.org/file.pdf").unwrap();

        assert_eq!(
            check_domain_scope(&start, &same, DomainScope::SameDomain, 0, 0),
            Some(0)
        );
        assert_eq!(
            check_domain_scope(&start, &sub, DomainScope::SameDomain, 0, 0),
            None
        );
        assert_eq!(
            check_domain_scope(&start, &sub, DomainScope::AllowSubdomains, 0, 0),
            Some(0)
        );
        assert_eq!(
            check_domain_scope(&start, &ext, DomainScope::AllowSubdomains, 0, 0),
            None
        );
        assert_eq!(
            check_domain_scope(&start, &ext, DomainScope::ExternalLimited, 1, 0),
            Some(1)
        );
        assert_eq!(
            check_domain_scope(&start, &ext, DomainScope::ExternalLimited, 1, 1),
            None
        );
    }

    #[test]
    fn html_and_css_offline_link_rewriter_produces_relative_paths() {
        let page_url = Url::parse("https://site.test/docs/index.html").unwrap();
        let html = r#"<html><head><link rel="stylesheet" href="/assets/app.css"></head>
<body><a href="/about.html#team">About</a><img src="/assets/logo.png"></body></html>"#;

        let mut map = HashMap::new();
        map.insert(
            "https://site.test/assets/app.css".to_string(),
            "assets/app.css".to_string(),
        );
        map.insert(
            "https://site.test/about.html".to_string(),
            "about.html".to_string(),
        );
        map.insert(
            "https://site.test/assets/logo.png".to_string(),
            "assets/logo.png".to_string(),
        );

        let (rewritten, count) =
            rewrite_html_links_offline(html, &page_url, "docs/index.html", &map);
        assert_eq!(count, 3);
        assert!(rewritten.contains(r#"href="../assets/app.css""#));
        assert!(rewritten.contains(r#"href="../about.html#team""#));
        assert!(rewritten.contains(r#"src="../assets/logo.png""#));

        let css_url = Url::parse("https://site.test/assets/app.css").unwrap();
        let css = r#"body { background: url("/assets/logo.png"); }"#;
        let (rewritten_css, css_count) =
            rewrite_css_links_offline(css, &css_url, "assets/app.css", &map);
        assert_eq!(css_count, 1);
        assert!(rewritten_css.contains(r#"url("logo.png")"#));
    }

    #[test]
    fn robots_crawl_delay_is_clamped_and_cannot_overflow_instant() {
        let rules = RobotsRules::parse("User-agent: *\nCrawl-delay: 1e15\n");
        assert_eq!(rules.crawl_delay_ms, Some(MAX_CRAWL_DELAY_MS));
        let delay = Duration::from_millis(rules.crawl_delay_ms.unwrap());
        assert!(Instant::now().checked_add(delay).is_some());
    }

    #[test]
    fn pagination_link_and_iframe_increment_depth_unlike_stylesheets() {
        let base = Url::parse("https://site.test/posts").unwrap();
        let html = r#"<html><head>
            <link rel="stylesheet" href="/assets/app.css">
            <link rel="icon" href="/favicon.ico">
            <link rel="next" href="/posts?page=2">
            <link rel="canonical" href="https://site.test/posts">
        </head><body>
            <img src="/hero.png">
            <iframe src="/embed?page=2"></iframe>
        </body></html>"#;

        let links = extract_html_links(html, &base);
        let find_embedded = |needle: &str| {
            links
                .iter()
                .find(|l| l.url.as_str().contains(needle))
                .map(|l| l.is_embedded_asset)
        };
        assert_eq!(find_embedded("app.css"), Some(true));
        assert_eq!(find_embedded("favicon.ico"), Some(true));
        assert_eq!(find_embedded("hero.png"), Some(true));
        assert_eq!(find_embedded("posts?page=2"), Some(false));
        assert_eq!(find_embedded("embed?page=2"), Some(false));
    }

    #[test]
    fn ssrf_redirect_guard_blocks_public_to_loopback_and_private_ips() {
        let public = Url::parse("https://public.example/start").unwrap();
        let loopback = Url::parse("http://127.0.0.1:9222/json").unwrap();
        let localhost = Url::parse("http://localhost:8080/admin").unwrap();
        let link_local = Url::parse("http://169.254.169.254/latest/meta-data/").unwrap();
        let ipv6_loop = Url::parse("http://[::1]:3000/").unwrap();
        let other_public = Url::parse("https://cdn.example/img.png").unwrap();

        assert!(is_redirect_ssrf_blocked(&public, &loopback));
        assert!(is_redirect_ssrf_blocked(&public, &localhost));
        assert!(is_redirect_ssrf_blocked(&public, &link_local));
        assert!(is_redirect_ssrf_blocked(&public, &ipv6_loop));
        assert!(!is_redirect_ssrf_blocked(&public, &other_public));

        // Crawling a local dev/test server on 127.0.0.1 remains allowed.
        let local_start = Url::parse("http://127.0.0.1:8080/").unwrap();
        let local_next = Url::parse("http://127.0.0.1:8080/docs/").unwrap();
        assert!(!is_redirect_ssrf_blocked(&local_start, &local_next));
    }

    #[test]
    fn robots_txt_treats_question_mark_as_literal_query_delimiter() {
        let rules = RobotsRules::parse("User-agent: *\nDisallow: /docs?*\nDisallow: /*?private=1\n");
        assert!(!rules.is_allowed("/docs?page=2"));
        assert!(
            rules.is_allowed("/docs/index.html"),
            "RFC 9309: literal '?' must not match '/'"
        );
        assert!(rules.is_allowed("/aXprivate=1"));
        assert!(!rules.is_allowed("/foo?private=1"));
    }

    #[test]
    fn offline_rewriter_preserves_scripts_code_and_non_utf8_strips_base_and_encodes_uris() {
        let page_url = Url::parse("https://site.test/sub/page.html").unwrap();
        // Deliberately includes:
        // - commented/fake basefont tag and real <base href="https://site.test/app/">
        // - <script> containing quotes, `<`, and "/assets/logo.png" & url(/assets/logo.png)
        // - <pre><code>href="/about"</code></pre>
        // - unquoted href=/about and data-src with spaces & `#` in local target path
        // - non-UTF-8 Windows-1252 copyright byte 0xA9
        let mut raw_html = br#"<!doctype html><html><head>
<!-- <base href="https://wrong.example/"> -->
<basefont size="3">
<base href="https://site.test/app/">
<style>.hero{background:url("assets/logo.png")}</style>
<script>if (a < b) { let s = "src=\"/assets/logo.png\" url(/assets/logo.png)"; }</script>
</head><body>
<pre><code>href="/about"</code></pre>
<a href=/about>About</a>
<img data-src="photo.png">
<footer>"#.to_vec();
        raw_html.push(0xA9);
        raw_html.extend_from_slice(b" 2026</footer></body></html>");

        let (decoded, had_non_utf8) = decode_bytes_preserving_pua(&raw_html);
        assert!(had_non_utf8);

        let discovered = extract_html_links(&decoded, &page_url);
        assert!(discovered.iter().any(|l| l.url.as_str() == "https://site.test/app/assets/logo.png"));
        assert!(discovered.iter().any(|l| l.url.as_str() == "https://site.test/about"));
        assert!(discovered.iter().any(|l| l.url.as_str() == "https://site.test/app/photo.png"));

        let mut map = HashMap::new();
        map.insert(
            "https://site.test/app/assets/logo.png".to_string(),
            "assets/logo.png".to_string(),
        );
        map.insert(
            "https://site.test/about".to_string(),
            "about.html".to_string(),
        );
        map.insert(
            "https://site.test/app/photo.png".to_string(),
            "assets/my photo#1.png".to_string(),
        );

        let (rewritten, count) =
            rewrite_html_links_offline(&decoded, &page_url, "sub/page.html", &map);
        assert!(count >= 4);
        assert!(!rewritten.contains(r#"<base href="https://site.test/app/">"#));
        assert!(rewritten.contains(r#"<a href=../about.html>About</a>"#), "{rewritten}");
        assert!(rewritten.contains(r#"data-src="../assets/my%20photo%231.png""#), "{rewritten}");
        assert!(rewritten.contains(r#"url("../assets/logo.png")"#), "{rewritten}");
        assert!(
            rewritten.contains(r#"let s = "src=\"/assets/logo.png\" url(/assets/logo.png)";"#),
            "<script> body must never be rewritten: {rewritten}"
        );
        assert!(
            rewritten.contains(r#"<pre><code>href="/about"</code></pre>"#),
            "code text must never be rewritten: {rewritten}"
        );

        let out_bytes = encode_bytes_restoring_pua(&rewritten, had_non_utf8);
        assert!(
            out_bytes.contains(&0xA9),
            "raw Windows-1252 0xA9 byte must be preserved untouched"
        );
    }

    #[test]
    fn map_url_trims_trailing_dots_after_truncation_and_preserves_same_origin_external_path() {
        let start = Url::parse("https://site.test/").unwrap();
        let long_dots = format!("https://site.test/{}.dir/file.png", "a".repeat(63));
        let u_dots = Url::parse(&long_dots).unwrap();
        let rel_dots = map_url_to_local_rel_path(&start, &u_dots, Some("image/png"));
        let dir_seg = rel_dots.split('/').next().unwrap();
        assert!(
            !dir_seg.ends_with('.') && !dir_seg.ends_with(' '),
            "truncated directory segment must not end with dot/space: {rel_dots}"
        );

        let same_origin_ext = Url::parse("https://site.test/_external/logo.png").unwrap();
        let rel_ext = map_url_to_local_rel_path(&start, &same_origin_ext, Some("image/png"));
        assert_eq!(
            rel_ext, "_external/logo.png",
            "same-origin /_external/file path must not receive /index.html"
        );

        let cross_origin_root = Url::parse("https://cdn.other.test/assets").unwrap();
        let rel_cross = map_url_to_local_rel_path(&start, &cross_origin_root, Some("text/html"));
        assert_eq!(rel_cross, "_external/cdn.other.test/assets.html");
    }

    #[test]
    fn grabber_client_supports_windows_proxy_rules_with_ssrf_resolver() {
        let rules = crate::net::proxy::WindowsProxyRules {
            http_proxy: Some(zing_ipc::ProxyConfig {
                kind: zing_ipc::ProxyKind::Http,
                host: "127.0.0.1".to_string(),
                port: 8888,
                username: None,
                password: None,
                no_proxy: Vec::new(),
                fallback_proxies: Vec::new(),
                fallback_to_direct: false,
            }),
            bypass_local: true,
            ..Default::default()
        };
        let builder = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(Arc::new(SsrfGuardedDnsResolver))
            .read_timeout(Duration::from_secs(30))
            .user_agent(concat!("Zing/", env!("CARGO_PKG_VERSION")));
        let client = crate::net::proxy::apply_windows_proxy_rules_to_builder(builder, &rules)
            .expect("apply rules")
            .build();
        assert!(client.is_ok());

        assert!(build_grabber_http_client(
            "https://example.com/",
            Some(&zing_ipc::ProxyConfig {
                kind: zing_ipc::ProxyKind::System,
                host: String::new(),
                port: 0,
                username: None,
                password: None,
                no_proxy: Vec::new(),
                fallback_proxies: Vec::new(),
                fallback_to_direct: false,
            })
        )
        .is_ok());
    }

    #[test]
    fn ssrf_filters_block_trailing_dot_special_ipv4_and_ipv6_tunnels() {
        for blocked_host in [
            "localhost.",
            "api.localhost.",
            "0.1.2.3",
            "192.0.0.1",
            "198.18.0.1",
            "240.0.0.1",
            "::127.0.0.1",
            "64:ff9b::127.0.0.1",
            "64:ff9b:1::1",
            "fec0::1",
            "2002:7f00:0001::",
            "2001::1",
        ] {
            assert!(
                is_private_or_loopback_host(blocked_host),
                "expected SSRF filter to block '{blocked_host}'"
            );
        }

        for allowed_host in [
            "1.1.1.1",
            "2606:4700:4700::1111",
            "64:ff9b::1.1.1.1",
            "2002:0101:0101::",
            "cdn.example.com",
        ] {
            assert!(
                !is_private_or_loopback_host(allowed_host),
                "expected SSRF filter to allow public host '{allowed_host}'"
            );
        }
    }

    #[test]
    fn robots_txt_strips_utf8_bom_and_disallow_all_blocks_root() {
        let bom_robots = "\u{FEFF}User-agent: *\nDisallow: /private/\n";
        let rules = RobotsRules::parse(bom_robots);
        assert!(!rules.is_allowed("/private/secret.html"));
        assert!(rules.is_allowed("/public/index.html"));

        let strict = RobotsRules::disallow_all();
        assert!(!strict.is_allowed("/"));
        assert!(!strict.is_allowed("/anything"));
    }

    #[tokio::test]
    async fn proxy_aware_ssrf_dns_resolver_allows_only_configured_proxy_host() {
        use reqwest::dns::Resolve as _;
        let resolver = ProxyAwareSsrfDnsResolver::new(vec!["localhost".to_string()]);
        let ok_name: reqwest::dns::Name = "localhost".parse().unwrap();
        assert!(resolver.resolve(ok_name).await.is_ok());

        let blocked_name: reqwest::dns::Name = "127.0.0.1".parse().unwrap();
        let plain = ProxyAwareSsrfDnsResolver::new(vec!["proxy.example.com".to_string()]);
        assert!(plain.resolve(blocked_name).await.is_err());
    }
}
