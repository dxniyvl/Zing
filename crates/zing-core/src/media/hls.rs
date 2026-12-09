use std::collections::HashMap;

use url::Url;
use zing_ipc::{MediaAudioTrack, MediaSubtitleTrack, MediaVideoVariant};

use crate::error::CoreError;

#[derive(Debug, Clone)]
pub struct HlsVariantStream {
    pub summary: MediaVideoVariant,
    pub playlist_url: String,
    pub audio_group: Option<String>,
    pub subtitle_group: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HlsAudioRendition {
    pub summary: MediaAudioTrack,
    pub group_id: String,
    pub playlist_url: Option<String>,
    pub is_default: bool,
}

#[derive(Debug, Clone)]
pub struct HlsSubtitleRendition {
    pub summary: MediaSubtitleTrack,
    pub group_id: String,
    pub playlist_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HlsMasterPlaylist {
    pub variants: Vec<HlsVariantStream>,
    pub audio_renditions: Vec<HlsAudioRendition>,
    pub subtitle_renditions: Vec<HlsSubtitleRendition>,
    pub drm_protected: bool,
    pub drm_system: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsKeyInfo {
    pub method: String,
    pub uri: Option<String>,
    pub iv: Option<[u8; 16]>,
    pub key_format: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HlsSegment {
    pub sequence: u64,
    pub url: String,
    pub duration_secs: f64,
    pub byte_range: Option<(u64, u64)>,
    pub key: Option<HlsKeyInfo>,
    pub init_map_url: Option<String>,
    pub init_map_byte_range: Option<(u64, u64)>,
    pub init_map_key: Option<HlsKeyInfo>,
    pub discontinuity: bool,
}

#[derive(Debug, Clone)]
pub struct HlsMediaPlaylist {
    pub segments: Vec<HlsSegment>,
    pub target_duration: f64,
    pub total_duration_secs: f64,
    pub is_live: bool,
    pub drm_protected: bool,
    pub drm_system: Option<String>,
    pub aes_128_encrypted: bool,
}

/// Parses an HLS `#EXT-X-...` attribute list (`KEY=VALUE,KEY2="VALUE 2"`).
pub fn parse_attr_list(raw: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    let len = bytes.len();

    while i < len {
        while i < len && (bytes[i] == b' ' || bytes[i] == b',' || bytes[i] == b'\t') {
            i += 1;
        }
        if i >= len {
            break;
        }
        let key_start = i;
        while i < len && bytes[i] != b'=' {
            i += 1;
        }
        if i >= len {
            break;
        }
        let key = raw[key_start..i].trim().to_ascii_uppercase();
        i += 1; // skip '='
        if i >= len {
            break;
        }
        let val = if bytes[i] == b'"' {
            i += 1;
            let val_start = i;
            while i < len && bytes[i] != b'"' {
                i += 1;
            }
            let v = raw[val_start..i].to_string();
            if i < len && bytes[i] == b'"' {
                i += 1;
            }
            v
        } else {
            let val_start = i;
            while i < len && bytes[i] != b',' {
                i += 1;
            }
            raw[val_start..i].trim().to_string()
        };
        map.insert(key, val);
    }
    map
}

pub fn resolve_url(base: &Url, rel: &str) -> Result<String, CoreError> {
    let joined = base
        .join(rel.trim())
        .map_err(|e| CoreError::Media(format!("invalid HLS URL '{rel}': {e}")))?;
    if !matches!(joined.scheme(), "http" | "https") {
        return Err(CoreError::InvalidUrl(format!(
            "unsupported scheme '{}' in HLS URL (only http/https allowed)",
            joined.scheme()
        )));
    }
    Ok(joined.to_string())
}

fn detect_drm_from_key_attrs(attrs: &HashMap<String, String>) -> Option<String> {
    let method = attrs
        .get("METHOD")
        .map(|s| s.to_ascii_uppercase())
        .unwrap_or_default();
    let key_format = attrs
        .get("KEYFORMAT")
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let uri = attrs
        .get("URI")
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    if key_format.contains("edef8ba9") || key_format.contains("widevine") {
        return Some("Widevine".to_string());
    }
    if key_format.contains("9a04f079") || key_format.contains("playready") {
        return Some("PlayReady".to_string());
    }
    if key_format.contains("fairplay")
        || key_format.contains("com.apple.streamingkeydelivery")
        || uri.starts_with("skd://")
    {
        return Some("FairPlay".to_string());
    }
    if method.starts_with("SAMPLE-AES") {
        return Some(format!("HLS {method}"));
    }
    if !key_format.is_empty() && key_format != "identity" {
        return Some(format!("Unsupported HLS KEYFORMAT ({key_format})"));
    }
    if method != "NONE" && method != "AES-128" {
        return Some(format!("Unsupported HLS encryption ({method})"));
    }
    None
}

fn parse_iv_hex(raw: &str) -> Result<[u8; 16], CoreError> {
    let trimmed = raw.trim();
    let hex_part = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if hex_part.is_empty() || hex_part.len() > 32 || !hex_part.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(CoreError::Media(format!(
            "invalid HLS #EXT-X-KEY IV attribute '{trimmed}' (expected 1..=32 hex digits)"
        )));
    }
    let padded = if hex_part.len() < 32 {
        format!("{hex_part:0>32}")
    } else {
        hex_part.to_string()
    };
    let bytes = hex::decode(&padded)
        .map_err(|e| CoreError::Media(format!("invalid HLS IV hex '{trimmed}': {e}")))?;
    if bytes.len() != 16 {
        return Err(CoreError::Media(format!(
            "invalid HLS IV length {} bytes",
            bytes.len()
        )));
    }
    let mut out = [0u8; 16];
    out.copy_from_slice(&bytes);
    Ok(out)
}

fn parse_byte_range(raw: &str, prev_end: u64) -> Option<(u64, u64)> {
    let mut parts = raw.trim().split('@');
    let len = parts.next()?.parse::<u64>().ok()?;
    let offset = match parts.next() {
        Some(o) => o.parse::<u64>().ok()?,
        None => prev_end,
    };
    offset.checked_add(len)?;
    Some((offset, len))
}

fn parse_resolution(raw: &str) -> (u32, u32) {
    let mut parts = raw.trim().split('x');
    let w = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    let h = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    (w, h)
}

fn split_codecs(codecs: &str) -> (String, Option<String>) {
    let mut vcodec = String::new();
    let mut acodec = None;
    for part in codecs.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let lower = part.to_ascii_lowercase();
        if lower.starts_with("mp4a")
            || lower.starts_with("ac-3")
            || lower.starts_with("ec-3")
            || lower.starts_with("opus")
            || lower.starts_with("flac")
            || lower.starts_with("vorbis")
        {
            if acodec.is_none() {
                acodec = Some(part.to_string());
            }
        } else if vcodec.is_empty() {
            vcodec = part.to_string();
        }
    }
    if vcodec.is_empty() {
        vcodec = codecs.to_string();
    }
    (vcodec, acodec)
}

/// Returns `true` if the playlist text is an HLS master playlist.
pub fn is_master_playlist(content: &str) -> bool {
    content
        .lines()
        .any(|l| l.trim_start().starts_with("#EXT-X-STREAM-INF"))
}

/// Parses an HLS master playlist (`#EXT-X-STREAM-INF` + `#EXT-X-MEDIA`).
pub fn parse_master_playlist(
    base_url: &str,
    content: &str,
) -> Result<HlsMasterPlaylist, CoreError> {
    let base = Url::parse(base_url)
        .map_err(|e| CoreError::Media(format!("invalid HLS base URL '{base_url}': {e}")))?;

    let mut variants = Vec::new();
    let mut audio_renditions = Vec::new();
    let mut subtitle_renditions = Vec::new();
    let mut drm_protected = false;
    let mut drm_system = None;

    let lines: Vec<&str> = content.lines().map(str::trim).collect();
    let mut i = 0usize;
    let mut variant_idx = 0usize;
    let mut audio_idx = 0usize;
    let mut sub_idx = 0usize;

    while i < lines.len() {
        let line = lines[i];
        if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA:") {
            let attrs = parse_attr_list(rest);
            let media_type = attrs
                .get("TYPE")
                .map(|s| s.to_ascii_uppercase())
                .unwrap_or_default();
            let group_id = attrs.get("GROUP-ID").cloned().unwrap_or_default();
            let language = attrs
                .get("LANGUAGE")
                .cloned()
                .unwrap_or_else(|| "und".to_string());
            let label = attrs
                .get("NAME")
                .cloned()
                .unwrap_or_else(|| language.clone());
            let playlist_url = attrs
                .get("URI")
                .map(|u| resolve_url(&base, u))
                .transpose()?;
            let is_default = attrs
                .get("DEFAULT")
                .is_some_and(|v| v.eq_ignore_ascii_case("YES"));

            if media_type == "AUDIO" {
                audio_idx += 1;
                audio_renditions.push(HlsAudioRendition {
                    summary: MediaAudioTrack {
                        track_id: format!("audio_{audio_idx}"),
                        language,
                        label,
                        acodec: "mp4a.40.2".to_string(),
                        bandwidth_bps: 0,
                    },
                    group_id,
                    playlist_url,
                    is_default,
                });
            } else if media_type == "SUBTITLES" {
                sub_idx += 1;
                subtitle_renditions.push(HlsSubtitleRendition {
                    summary: MediaSubtitleTrack {
                        track_id: format!("sub_{sub_idx}"),
                        language,
                        label,
                        format: "vtt".to_string(),
                    },
                    group_id,
                    playlist_url,
                });
            }
        } else if let Some(rest) = line.strip_prefix("#EXT-X-SESSION-KEY:") {
            let attrs = parse_attr_list(rest);
            if let Some(sys) = detect_drm_from_key_attrs(&attrs) {
                drm_protected = true;
                drm_system = Some(sys);
            }
        } else if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let attrs = parse_attr_list(rest);
            // Find the next non-empty, non-comment URI line
            let mut j = i + 1;
            while j < lines.len() && (lines[j].is_empty() || lines[j].starts_with('#')) {
                j += 1;
            }
            if j < lines.len() {
                variant_idx += 1;
                let bandwidth_bps = attrs
                    .get("BANDWIDTH")
                    .or_else(|| attrs.get("AVERAGE-BANDWIDTH"))
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                let (width, height) = attrs
                    .get("RESOLUTION")
                    .map(|r| parse_resolution(r))
                    .unwrap_or((0, 0));
                let fps = attrs
                    .get("FRAME-RATE")
                    .and_then(|f| f.parse::<f64>().ok());
                let (vcodec, acodec) = attrs
                    .get("CODECS")
                    .map(|c| split_codecs(c))
                    .unwrap_or_else(|| ("avc1".to_string(), None));
                let playlist_url = resolve_url(&base, lines[j])?;
                let audio_group = attrs.get("AUDIO").cloned();
                let subtitle_group = attrs.get("SUBTITLES").cloned();

                variants.push(HlsVariantStream {
                    summary: MediaVideoVariant {
                        variant_id: format!("v_{variant_idx}"),
                        width,
                        height,
                        fps,
                        vcodec,
                        acodec,
                        bandwidth_bps,
                        estimated_bytes: None,
                    },
                    playlist_url,
                    audio_group,
                    subtitle_group,
                });
                i = j;
            }
        }
        i += 1;
    }

    // Sort variants highest resolution/bandwidth first
    variants.sort_by(|a, b| {
        b.summary
            .height
            .cmp(&a.summary.height)
            .then_with(|| b.summary.bandwidth_bps.cmp(&a.summary.bandwidth_bps))
    });

    Ok(HlsMasterPlaylist {
        variants,
        audio_renditions,
        subtitle_renditions,
        drm_protected,
        drm_system,
    })
}

/// Parses an HLS media playlist (segments, `#EXT-X-KEY`, `#EXT-X-MAP`, `#EXT-X-ENDLIST`).
pub fn parse_media_playlist(
    base_url: &str,
    content: &str,
) -> Result<HlsMediaPlaylist, CoreError> {
    let base = Url::parse(base_url)
        .map_err(|e| CoreError::Media(format!("invalid HLS playlist URL '{base_url}': {e}")))?;

    let mut segments = Vec::new();
    let mut target_duration = 0.0f64;
    let mut total_duration_secs = 0.0f64;
    let mut media_seq = 0u64;
    let mut is_live = true;
    let mut drm_protected = false;
    let mut drm_system = None;
    let mut aes_128_encrypted = false;

    let mut current_key: Option<HlsKeyInfo> = None;
    let mut current_map_url: Option<String> = None;
    let mut current_map_range: Option<(u64, u64)> = None;
    let mut current_map_key: Option<HlsKeyInfo> = None;
    let mut pending_duration = 0.0f64;
    let mut pending_range: Option<(u64, u64)> = None;
    let mut last_range_end = 0u64;
    let mut pending_discontinuity = false;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line == "#EXT-X-ENDLIST" {
            is_live = false;
            continue;
        }
        if line == "#EXT-X-DISCONTINUITY" {
            pending_discontinuity = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            target_duration = rest.trim().parse::<f64>().unwrap_or(0.0);
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            media_seq = rest.trim().parse::<u64>().unwrap_or(0);
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
            let attrs = parse_attr_list(rest);
            let method = attrs
                .get("METHOD")
                .map(|s| s.to_ascii_uppercase())
                .unwrap_or_else(|| "NONE".to_string());
            if method == "NONE" {
                current_key = None;
                continue;
            }
            let is_drm = if let Some(sys) = detect_drm_from_key_attrs(&attrs) {
                drm_protected = true;
                drm_system = Some(sys);
                true
            } else {
                if method == "AES-128" {
                    aes_128_encrypted = true;
                }
                false
            };
            let uri = if is_drm {
                attrs.get("URI").cloned()
            } else {
                attrs
                    .get("URI")
                    .map(|u| resolve_url(&base, u))
                    .transpose()?
            };
            let iv = if is_drm {
                attrs.get("IV").and_then(|s| parse_iv_hex(s).ok())
            } else {
                attrs.get("IV").map(|s| parse_iv_hex(s)).transpose()?
            };
            let key_format = attrs.get("KEYFORMAT").cloned();
            current_key = Some(HlsKeyInfo {
                method,
                uri,
                iv,
                key_format,
            });
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            let attrs = parse_attr_list(rest);
            if let Some(u) = attrs.get("URI") {
                current_map_url = Some(resolve_url(&base, u)?);
            }
            current_map_range = attrs
                .get("BYTERANGE")
                .and_then(|r| parse_byte_range(r, 0));
            current_map_key = current_key.clone();
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            let Some((off, len)) = parse_byte_range(rest, last_range_end) else {
                return Err(CoreError::Media(format!(
                    "invalid or overflowing HLS #EXT-X-BYTERANGE '{rest}'"
                )));
            };
            pending_range = Some((off, len));
            last_range_end = off
                .checked_add(len)
                .ok_or_else(|| CoreError::Media("HLS #EXT-X-BYTERANGE offset overflow".to_string()))?;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let dur_str = rest.split(',').next().unwrap_or("0").trim();
            pending_duration = dur_str.parse::<f64>().unwrap_or(0.0);
            continue;
        }
        if line.starts_with('#') {
            continue;
        }

        // Media segment URI
        if segments.len() >= MAX_HLS_SEGMENTS {
            return Err(CoreError::Media(format!(
                "HLS playlist exceeds maximum segment count ({MAX_HLS_SEGMENTS})"
            )));
        }
        let seg_url = resolve_url(&base, line)?;
        let seq = media_seq.saturating_add(segments.len() as u64);
        total_duration_secs += pending_duration;
        let discontinuity = std::mem::take(&mut pending_discontinuity);
        segments.push(HlsSegment {
            sequence: seq,
            url: seg_url,
            duration_secs: pending_duration,
            byte_range: pending_range.take(),
            key: current_key.clone(),
            init_map_url: current_map_url.clone(),
            init_map_byte_range: current_map_range,
            init_map_key: current_map_key.clone(),
            discontinuity,
        });
        pending_duration = 0.0;
    }

    Ok(HlsMediaPlaylist {
        segments,
        target_duration,
        total_duration_secs,
        is_live,
        drm_protected,
        drm_system,
        aes_128_encrypted,
    })
}

/// Hard cap on HLS media segments per playlist (matches DASH `MAX_GLOBAL_MPD_SEGMENTS`)
/// to prevent OOM DoS from pathological playlists.
pub const MAX_HLS_SEGMENTS: usize = 200_000;

/// Computes the 16-byte AES-128-CBC IV for an HLS segment (explicit `IV` or big-endian sequence).
pub fn effective_segment_iv(key: &HlsKeyInfo, media_sequence: u64) -> [u8; 16] {
    if let Some(iv) = key.iv {
        return iv;
    }
    let mut iv = [0u8; 16];
    iv[8..16].copy_from_slice(&media_sequence.to_be_bytes());
    iv
}

#[cfg(test)]
mod p1_hls_tests {
    use super::*;

    #[test]
    fn flags_apple_streamingkeydelivery_and_unknown_methods_and_rejects_byterange_overflow() {
        let fairplay_m3u8 = "\
#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI=\"https://keys.example.com/k\",KEYFORMAT=\"com.apple.streamingkeydelivery\"
#EXTINF:4.0,
https://cdn.example.com/seg0.ts
#EXT-X-ENDLIST
";
        let fp = parse_media_playlist("https://cdn.example.com/pl.m3u8", fairplay_m3u8).unwrap();
        assert!(fp.drm_protected, "Apple streamingkeydelivery KEYFORMAT must be flagged DRM");

        let unknown_m3u8 = "\
#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-256-CTR,URI=\"https://keys.example.com/k\"
#EXTINF:4.0,
https://cdn.example.com/seg0.ts
#EXT-X-ENDLIST
";
        let unk = parse_media_playlist("https://cdn.example.com/pl.m3u8", unknown_m3u8).unwrap();
        assert!(unk.drm_protected, "Unknown encryption METHOD must not pass as clear");

        let overflow_m3u8 = "\
#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-BYTERANGE:10@18446744073709551610
https://cdn.example.com/seg0.ts
#EXT-X-ENDLIST
";
        assert!(
            parse_media_playlist("https://cdn.example.com/pl.m3u8", overflow_m3u8).is_err(),
            "overflowing BYTERANGE must fail"
        );

        let discont_m3u8 = "\
#EXTM3U
#EXT-X-TARGETDURATION:2
#EXT-X-KEY:METHOD=AES-128,URI=\"https://keys.example.com/map.key\"
#EXT-X-MAP:URI=\"https://cdn.example.com/init1.mp4\"
#EXTINF:2.0,
https://cdn.example.com/s1.m4s
#EXT-X-DISCONTINUITY
#EXT-X-MAP:URI=\"https://cdn.example.com/init2.mp4\"
#EXTINF:2.0,
https://cdn.example.com/s2.m4s
#EXT-X-ENDLIST
";
        let dm = parse_media_playlist("https://cdn.example.com/pl.m3u8", discont_m3u8).unwrap();
        assert_eq!(dm.segments.len(), 2);
        assert!(!dm.segments[0].discontinuity);
        assert!(dm.segments[1].discontinuity);
        assert!(dm.segments[0].init_map_key.is_some());
    }
}
