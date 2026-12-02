pub mod preview;
pub mod runtime;
pub mod sanitize;
pub mod supervisor;

/// Returns `true` when `raw` is a `magnet:` URI (case-insensitive).
pub fn is_magnet_uri(raw: &str) -> bool {
    raw.trim_start()
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("magnet:"))
}

/// Returns `true` when `raw` is an `http://` or `https://` URL whose path ends with `.torrent`.
pub fn is_torrent_file_url(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    parsed.path().to_ascii_lowercase().ends_with(".torrent")
}

/// Returns `true` when `raw` looks like a BitTorrent input (`magnet:` or `.torrent` HTTP/HTTPS URL).
pub fn is_torrent_input(raw: &str) -> bool {
    is_magnet_uri(raw) || is_torrent_file_url(raw)
}
