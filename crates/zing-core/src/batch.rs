use url::Url;
use zing_ipc::{BatchPreviewItem, Ef2Entry};

use crate::error::CoreError;
use crate::net::probe::resolve_filename;

const MAX_BATCH_EXPANSION: usize = 100_000;
const MAX_PAD_WIDTH: usize = 20;
const MAX_BATCH_TOTAL_BYTES: usize = 32 * 1024 * 1024;

/// Expands IDM-style wildcard bracket ranges inside a URL template into concrete URLs:
/// - Zero-padded numeric ranges: `[001..050]`, `[001-050]`, `[01..10:2]`, `[10..01]`
/// - Alphabetic ranges: `[a..z]`, `[a-f]`, `[A..F:2]`
/// - Multiple bracket expressions expand via Cartesian product (capped at 100,000 items).
pub fn expand_url_pattern(pattern: &str) -> Result<Vec<BatchPreviewItem>, CoreError> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return Err(CoreError::BatchPattern("empty URL pattern".to_string()));
    }

    let tokens = parse_pattern_tokens(trimmed)?;
    let mut urls = vec![String::new()];
    let mut total_bytes: usize = 0;

    for token in tokens {
        match token {
            PatternToken::Literal(lit) => {
                let added = urls.len().saturating_mul(lit.len());
                total_bytes = total_bytes.saturating_add(added);
                if total_bytes > MAX_BATCH_TOTAL_BYTES {
                    return Err(CoreError::BatchPattern(format!(
                        "pattern expansion output exceeds safety limit ({total_bytes} > {MAX_BATCH_TOTAL_BYTES} bytes)"
                    )));
                }
                for u in &mut urls {
                    u.push_str(&lit);
                }
            }
            PatternToken::Range(values) => {
                let next_count = urls.len().saturating_mul(values.len());
                if next_count > MAX_BATCH_EXPANSION {
                    return Err(CoreError::BatchPattern(format!(
                        "pattern expansion exceeds safety limit ({next_count} > {MAX_BATCH_EXPANSION})"
                    )));
                }
                let val_sum: usize = values.iter().fold(0usize, |acc, v| acc.saturating_add(v.len()));
                let base_sum: usize = urls.iter().fold(0usize, |acc, b| acc.saturating_add(b.len()));
                let next_bytes = base_sum
                    .saturating_mul(values.len())
                    .saturating_add(val_sum.saturating_mul(urls.len()));
                if next_bytes > MAX_BATCH_TOTAL_BYTES {
                    return Err(CoreError::BatchPattern(format!(
                        "pattern expansion output exceeds safety limit ({next_bytes} > {MAX_BATCH_TOTAL_BYTES} bytes)"
                    )));
                }
                total_bytes = next_bytes;
                let mut next_urls = Vec::with_capacity(next_count);
                for base in &urls {
                    for val in &values {
                        let mut combined = String::with_capacity(base.len() + val.len());
                        combined.push_str(base);
                        combined.push_str(val);
                        next_urls.push(combined);
                    }
                }
                urls = next_urls;
            }
        }
    }

    let mut out = Vec::with_capacity(urls.len());
    for u in urls {
        let suggested_filename = Url::parse(&u)
            .map(|parsed| resolve_filename(None, &parsed))
            .unwrap_or_else(|_| "download.bin".to_string());
        out.push(BatchPreviewItem {
            url: u,
            suggested_filename,
        });
    }
    Ok(out)
}

enum PatternToken {
    Literal(String),
    Range(Vec<String>),
}

fn parse_pattern_tokens(input: &str) -> Result<Vec<PatternToken>, CoreError> {
    let mut tokens = Vec::new();
    let mut rest = input;

    while let Some(open) = rest.find('[') {
        if open > 0 {
            tokens.push(PatternToken::Literal(rest[..open].to_string()));
        }
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find(']') else {
            return Err(CoreError::BatchPattern(
                "unclosed '[' in URL pattern".to_string(),
            ));
        };
        let expr = &after_open[..close];

        // Preserve IPv6 literal brackets like `http://[::1]:8080/file.bin` and non-range query keys
        // like `?filter[sort-order]=asc`.
        let is_range = !expr.contains("::")
            && (expr.contains("..") || (expr.contains('-') && looks_like_hyphen_range(expr)));
        if !is_range {
            tokens.push(PatternToken::Literal(format!("[{expr}]")));
        } else {
            let expanded = expand_bracket_expr(expr)?;
            tokens.push(PatternToken::Range(expanded));
        }

        rest = &after_open[close + 1..];
    }

    if !rest.is_empty() {
        tokens.push(PatternToken::Literal(rest.to_string()));
    }
    Ok(tokens)
}

fn looks_like_hyphen_range(expr: &str) -> bool {
    let trimmed = expr.trim();
    let range_part = trimmed
        .split_once(':')
        .or_else(|| trimmed.split_once('/'))
        .map_or(trimmed, |(r, _)| r.trim());
    let Some((a, b)) = range_part.split_once('-') else {
        return false;
    };
    let a = a.trim();
    let b = b.trim();
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let both_digits =
        a.bytes().all(|ch| ch.is_ascii_digit()) && b.bytes().all(|ch| ch.is_ascii_digit());
    let both_single_alpha = a.len() == 1
        && b.len() == 1
        && a.as_bytes()[0].is_ascii_alphabetic()
        && b.as_bytes()[0].is_ascii_alphabetic();
    both_digits || both_single_alpha
}

fn expand_bracket_expr(expr: &str) -> Result<Vec<String>, CoreError> {
    let trimmed = expr.trim();
    let (range_part, step) = if let Some((r, s)) = trimmed.split_once(':').or_else(|| trimmed.split_once('/')) {
        let step_val: usize = s
            .trim()
            .parse()
            .map_err(|_| CoreError::BatchPattern(format!("invalid step '{s}' in '[{expr}]'")))?;
        if step_val == 0 {
            return Err(CoreError::BatchPattern("step must be >= 1".to_string()));
        }
        (r.trim(), step_val)
    } else {
        (trimmed, 1usize)
    };

    let (start_s, end_s) = range_part
        .split_once("..")
        .or_else(|| range_part.split_once('-'))
        .ok_or_else(|| CoreError::BatchPattern(format!("invalid range '[{expr}]'")))?;
    let start_s = start_s.trim();
    let end_s = end_s.trim();

    // Case 1: Numeric range (preserves zero-padding width from `start_s` / `end_s`)
    if let (Ok(start_n), Ok(end_n)) = (start_s.parse::<u64>(), end_s.parse::<u64>()) {
        let pad_width = if start_s.starts_with('0') && start_s.len() > 1 {
            start_s.len()
        } else if end_s.starts_with('0') && end_s.len() > 1 {
            end_s.len()
        } else {
            0
        };
        if pad_width > MAX_PAD_WIDTH {
            return Err(CoreError::BatchPattern(format!(
                "zero-padding width {pad_width} exceeds safety limit ({MAX_PAD_WIDTH})"
            )));
        }

        let mut out = Vec::new();
        let step_u64 = step as u64;
        if start_n <= end_n {
            let mut cur = start_n;
            while cur <= end_n {
                out.push(format_padded(cur, pad_width));
                if out.len() > MAX_BATCH_EXPANSION {
                    return Err(CoreError::BatchPattern("numeric range too large".to_string()));
                }
                match cur.checked_add(step_u64) {
                    Some(next) => cur = next,
                    None => break,
                }
            }
        } else {
            let mut cur = start_n;
            while cur >= end_n {
                out.push(format_padded(cur, pad_width));
                if out.len() > MAX_BATCH_EXPANSION {
                    return Err(CoreError::BatchPattern("numeric range too large".to_string()));
                }
                if cur < step_u64 || cur - step_u64 < end_n {
                    break;
                }
                cur -= step_u64;
            }
        }
        return Ok(out);
    }

    // Case 2: Single ASCII alphabetic range (`[a..z]`, `[A..F]`)
    let sc: Vec<char> = start_s.chars().collect();
    let ec: Vec<char> = end_s.chars().collect();
    if sc.len() == 1 && ec.len() == 1 && sc[0].is_ascii_alphabetic() && ec[0].is_ascii_alphabetic()
    {
        let a = sc[0] as u8;
        let b = ec[0] as u8;
        if sc[0].is_ascii_lowercase() != ec[0].is_ascii_lowercase() {
            return Err(CoreError::BatchPattern(format!(
                "mixed-case alphabetic range '[{expr}]'"
            )));
        }
        let mut out = Vec::new();
        let step_u8 = step.min(26) as u8;
        if a <= b {
            let mut c = a;
            while c <= b {
                out.push((c as char).to_string());
                match c.checked_add(step_u8) {
                    Some(n) => c = n,
                    None => break,
                }
            }
        } else {
            let mut c = a;
            while c >= b {
                out.push((c as char).to_string());
                if c < step_u8 || c - step_u8 < b {
                    break;
                }
                c -= step_u8;
            }
        }
        return Ok(out);
    }

    Err(CoreError::BatchPattern(format!(
        "unsupported range syntax '[{expr}]'"
    )))
}

fn format_padded(val: u64, width: usize) -> String {
    if width > 0 {
        format!("{val:0width$}")
    } else {
        val.to_string()
    }
}

/// Parses plain-text URL lists (`.txt`), ignoring blank lines and `#` comments.
pub fn import_txt_urls(content: &str) -> Vec<String> {
    content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_string)
        .collect()
}

/// Exports a list of URLs to newline-delimited `.txt` format.
pub fn export_txt_urls(urls: &[String]) -> String {
    let mut out = urls.join("\r\n");
    if !out.is_empty() {
        out.push_str("\r\n");
    }
    out
}

fn sanitize_ef2_value(raw: &str) -> String {
    raw.chars()
        .filter(|&c| c != '\r' && c != '\n' && c != '\0')
        .collect()
}

/// Exports entries into IDM-compatible `.ef2` text export format (`< ... >` blocks).
pub fn export_ef2(entries: &[Ef2Entry]) -> String {
    let mut out = String::new();
    for entry in entries {
        out.push_str("<\r\n");
        out.push_str(&sanitize_ef2_value(entry.url.trim()));
        out.push_str("\r\n");
        if let Some(referer) = &entry.referer
            && !referer.is_empty()
        {
            out.push_str(&format!("referer: {}\r\n", sanitize_ef2_value(referer)));
        }
        if let Some(cookies) = &entry.cookies
            && !cookies.is_empty()
        {
            out.push_str(&format!("cookie: {}\r\n", sanitize_ef2_value(cookies)));
        }
        if let Some(ua) = &entry.user_agent
            && !ua.is_empty()
        {
            out.push_str(&format!("User-Agent: {}\r\n", sanitize_ef2_value(ua)));
        }
        if let Some(desc) = &entry.description
            && !desc.is_empty()
        {
            out.push_str(&format!("description: {}\r\n", sanitize_ef2_value(desc)));
        }
        if let Some(fname) = &entry.filename
            && !fname.is_empty()
        {
            out.push_str(&format!("filename: {}\r\n", sanitize_ef2_value(fname)));
        }
        if let Some(dir) = &entry.save_dir
            && !dir.is_empty()
        {
            out.push_str(&format!("savedir: {}\r\n", sanitize_ef2_value(dir)));
        }
        if let Some(user) = &entry.username
            && !user.is_empty()
        {
            out.push_str(&format!("username: {}\r\n", sanitize_ef2_value(user)));
        }
        if let Some(pass) = &entry.password
            && !pass.is_empty()
        {
            out.push_str(&format!("password: {}\r\n", sanitize_ef2_value(pass)));
        }
        out.push_str(">\r\n");
    }
    out
}

/// Parses IDM-compatible `.ef2` files containing `< ... >` download blocks.
pub fn import_ef2(content: &str) -> Result<Vec<Ef2Entry>, CoreError> {
    let mut entries = Vec::new();
    let mut current: Option<Ef2Entry> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line == "<" {
            current = Some(Ef2Entry::default());
            continue;
        }
        if line == ">" {
            if let Some(entry) = current.take()
                && !entry.url.is_empty()
            {
                entries.push(entry);
            }
            continue;
        }

        let Some(entry) = current.as_mut() else {
            continue;
        };

        if entry.url.is_empty() && !line.contains(": ") {
            entry.url = line.to_string();
            continue;
        }

        if let Some((key, val)) = line.split_once(':') {
            let k = key.trim().to_ascii_lowercase();
            let v = val.trim().to_string();
            match k.as_str() {
                "referer" => entry.referer = Some(v),
                "cookie" | "cookies" => entry.cookies = Some(v),
                "user-agent" => entry.user_agent = Some(v),
                "description" => entry.description = Some(v),
                "filename" => entry.filename = Some(v),
                "savedir" | "save_dir" => entry.save_dir = Some(v),
                "username" => entry.username = Some(v),
                "password" => entry.password = Some(v),
                _ if entry.url.is_empty() => entry.url = line.to_string(),
                _ => {}
            }
        } else if entry.url.is_empty() {
            entry.url = line.to_string();
        }
    }

    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_zero_padded_numeric_and_alpha_ranges_with_steps() {
        let nums = expand_url_pattern("https://example.com/img_[01..10].jpg").expect("expand");
        assert_eq!(nums.len(), 10);
        assert_eq!(nums[0].url, "https://example.com/img_01.jpg");
        assert_eq!(nums[0].suggested_filename, "img_01.jpg");
        assert_eq!(nums[9].url, "https://example.com/img_10.jpg");

        let stepped = expand_url_pattern("https://example.com/p_[001..009:2].png").expect("step");
        let urls: Vec<&str> = stepped.iter().map(|i| i.url.as_str()).collect();
        assert_eq!(
            urls,
            vec![
                "https://example.com/p_001.png",
                "https://example.com/p_003.png",
                "https://example.com/p_005.png",
                "https://example.com/p_007.png",
                "https://example.com/p_009.png",
            ]
        );

        let alpha = expand_url_pattern("https://example.com/file_[a..f].zip").expect("alpha");
        assert_eq!(alpha.len(), 6);
        assert_eq!(alpha[0].url, "https://example.com/file_a.zip");
        assert_eq!(alpha[5].url, "https://example.com/file_f.zip");
    }

    #[test]
    fn ef2_import_export_roundtrip() {
        let original = vec![
            Ef2Entry {
                url: "https://cdn.example.com/releases/app.exe".to_string(),
                referer: Some("https://example.com/download".to_string()),
                cookies: Some("session=xyz; theme=dark".to_string()),
                user_agent: Some("Mozilla/5.0 Zing".to_string()),
                description: Some("App installer".to_string()),
                filename: Some("app_v2.exe".to_string()),
                save_dir: Some(r"C:\Downloads\Programs".to_string()),
                username: Some("alice".to_string()),
                password: Some("s3cr3t".to_string()),
            },
            Ef2Entry {
                url: "https://cdn.example.com/releases/checksums.txt".to_string(),
                referer: None,
                cookies: None,
                user_agent: None,
                description: None,
                filename: None,
                save_dir: None,
                username: None,
                password: None,
            },
        ];

        let serialized = export_ef2(&original);
        assert!(serialized.contains("<\r\nhttps://cdn.example.com/releases/app.exe\r\n"));
        let parsed = import_ef2(&serialized).expect("import ef2");
        assert_eq!(parsed, original);
    }

    #[test]
    fn rejects_excessive_zero_padding_preserves_hyphenated_query_keys_and_strips_ef2_crlf() {
        let zeros = "0".repeat(1_000);
        let huge_pad = format!("https://example.com/[{zeros}1..2].bin");
        assert!(matches!(
            expand_url_pattern(&huge_pad),
            Err(CoreError::BatchPattern(_))
        ));

        let with_query = expand_url_pattern("https://example.com/api?filter[sort-order]=asc&p=[1..2]")
            .expect("hyphenated query key should remain literal");
        assert_eq!(with_query.len(), 2);
        assert_eq!(
            with_query[0].url,
            "https://example.com/api?filter[sort-order]=asc&p=1"
        );
        assert_eq!(
            with_query[1].url,
            "https://example.com/api?filter[sort-order]=asc&p=2"
        );

        let injected = vec![Ef2Entry {
            url: "https://example.com/file.bin\r\n>\r\n<\r\nhttps://evil.com/x".to_string(),
            description: Some("line1\r\nusername: evil\r\n>\r\n<".to_string()),
            referer: Some("https://example.com/\nreferer: https://evil.com".to_string()),
            cookies: None,
            user_agent: None,
            filename: None,
            save_dir: None,
            username: None,
            password: None,
        }];
        let exported = export_ef2(&injected);
        let reparsed = import_ef2(&exported).expect("import sanitized ef2");
        assert_eq!(reparsed.len(), 1);
        assert_eq!(reparsed[0].username, None);
    }
}
