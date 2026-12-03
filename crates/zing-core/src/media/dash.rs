use std::collections::HashSet;

use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use url::Url;
use zing_ipc::{MediaAudioTrack, MediaSubtitleTrack, MediaVideoVariant};

use crate::error::CoreError;

#[derive(Debug, Clone)]
pub struct DashSegmentSpec {
    pub url: String,
    pub is_init: bool,
}

#[derive(Debug, Clone)]
pub struct DashRepresentation {
    pub id: String,
    pub content_type: String,
    pub mime_type: String,
    pub codecs: String,
    pub width: u32,
    pub height: u32,
    pub fps: Option<f64>,
    pub bandwidth_bps: u64,
    pub language: String,
    pub init_url: Option<String>,
    pub segments: Vec<DashSegmentSpec>,
}

#[derive(Debug, Clone)]
pub struct DashManifest {
    pub duration_seconds: Option<f64>,
    pub is_live: bool,
    pub drm_protected: bool,
    pub drm_system: Option<String>,
    pub video_variants: Vec<(MediaVideoVariant, DashRepresentation)>,
    pub audio_tracks: Vec<(MediaAudioTrack, DashRepresentation)>,
    pub subtitle_tracks: Vec<(MediaSubtitleTrack, DashRepresentation)>,
}

#[derive(Debug, Clone, Default)]
struct SegmentTemplateCfg {
    media: Option<String>,
    initialization: Option<String>,
    timescale: Option<u64>,
    duration: Option<u64>,
    start_number: Option<u64>,
    presentation_time_offset: Option<u64>,
    timeline: Vec<TimelineEntry>,
}

fn merge_segment_template(
    rep: Option<&SegmentTemplateCfg>,
    adapt: Option<&SegmentTemplateCfg>,
) -> Option<SegmentTemplateCfg> {
    match (rep, adapt) {
        (None, None) => None,
        (Some(r), None) => Some(r.clone()),
        (None, Some(a)) => Some(a.clone()),
        (Some(r), Some(a)) => Some(SegmentTemplateCfg {
            media: r.media.clone().or_else(|| a.media.clone()),
            initialization: r
                .initialization
                .clone()
                .or_else(|| a.initialization.clone()),
            timescale: r.timescale.or(a.timescale),
            duration: r.duration.or(a.duration),
            start_number: r.start_number.or(a.start_number),
            presentation_time_offset: r.presentation_time_offset.or(a.presentation_time_offset),
            timeline: if !r.timeline.is_empty() {
                r.timeline.clone()
            } else {
                a.timeline.clone()
            },
        }),
    }
}

#[derive(Debug, Clone, Copy)]
struct TimelineEntry {
    t: Option<u64>,
    d: u64,
    r: i64,
}

#[derive(Debug, Clone, Default)]
struct SegmentListCfg {
    init_url: Option<String>,
    segment_urls: Vec<String>,
}

fn attr_str(e: &BytesStart<'_>, name: &str) -> Option<String> {
    for attr in e.attributes().flatten() {
        let key = attr.key.as_ref();
        if key.eq_ignore_ascii_case(name.as_bytes()) {
            let val = String::from_utf8_lossy(attr.value.as_ref());
            return Some(val.replace("&amp;", "&"));
        }
    }
    None
}

/// Parses ISO-8601 duration strings such as `PT1H2M3.5S`, `PT12.0S`, `P0Y0M0DT0H1M30.000S`,
/// `P0DT0H0M10S`, and `P1DT2H`.
pub fn parse_iso8601_duration(raw: &str) -> Option<f64> {
    let s = raw.trim();
    let rest = s.strip_prefix('P').or_else(|| s.strip_prefix('p'))?;
    if rest.is_empty() {
        return None;
    }

    let (date_part, time_part) = match rest.find(['T', 't']) {
        Some(idx) => (&rest[..idx], Some(&rest[idx + 1..])),
        None => (rest, None),
    };

    let mut total = 0.0f64;
    let mut parsed_any = false;

    let parse_section = |section: &str,
                         is_time: bool,
                         total: &mut f64,
                         parsed_any: &mut bool|
     -> Option<()> {
        let mut num_buf = String::new();
        for ch in section.chars() {
            if ch.is_ascii_digit() || ch == '.' {
                num_buf.push(ch);
            } else {
                let val = num_buf.parse::<f64>().ok()?;
                if !val.is_finite() || val < 0.0 {
                    return None;
                }
                num_buf.clear();
                *parsed_any = true;
                if is_time {
                    match ch {
                        'H' | 'h' => *total += val * 3600.0,
                        'M' | 'm' => *total += val * 60.0,
                        'S' | 's' => *total += val,
                        _ => return None,
                    }
                } else {
                    match ch {
                        'Y' | 'y' => *total += val * 365.0 * 86_400.0,
                        'M' | 'm' => *total += val * 30.0 * 86_400.0,
                        'W' | 'w' => *total += val * 7.0 * 86_400.0,
                        'D' | 'd' => *total += val * 86_400.0,
                        _ => return None,
                    }
                }
            }
        }
        if !num_buf.is_empty() {
            return None;
        }
        Some(())
    };

    if !date_part.is_empty() {
        parse_section(date_part, false, &mut total, &mut parsed_any)?;
    }
    if let Some(tp) = time_part
        && !tp.is_empty()
    {
        parse_section(tp, true, &mut total, &mut parsed_any)?;
    }

    if parsed_any && total.is_finite() {
        Some(total)
    } else {
        None
    }
}

fn parse_fps(raw: &str) -> Option<f64> {
    if let Some((num, den)) = raw.split_once('/') {
        let n = num.trim().parse::<f64>().ok()?;
        let d = den.trim().parse::<f64>().ok()?;
        if d > 0.0 { Some(n / d) } else { None }
    } else {
        raw.trim().parse::<f64>().ok()
    }
}

fn detect_drm_scheme(e: &BytesStart<'_>) -> Option<String> {
    let scheme = attr_str(e, "schemeIdUri")?.to_ascii_lowercase();
    if scheme.contains("edef8ba9-79d6-4ace-a3c8-27dcd51d21ed") || scheme.contains("widevine") {
        return Some("Widevine".to_string());
    }
    if scheme.contains("9a04f079-9840-4286-ab92-e65be0885f95") || scheme.contains("playready") {
        return Some("PlayReady".to_string());
    }
    if scheme.contains("94ce86fb-07ff-4f43-adb8-93d2fa968ca2") || scheme.contains("fairplay") {
        return Some("FairPlay".to_string());
    }
    if scheme.contains("e2719d58-a985-b3c9-781a-b030af78d30e")
        || scheme.contains("1077efec-c0b2-4d02-ace3-3c1e52e2fb4b")
        || scheme.contains("clearkey")
    {
        return Some("ClearKey".to_string());
    }
    if scheme.contains("mp4protection:2011") {
        let val = attr_str(e, "value").unwrap_or_default().to_ascii_lowercase();
        if val.contains("cenc") || val.contains("cbcs") || val.contains("cbc1") || val.contains("cens") {
            return Some(format!("CENC ({val})"));
        }
        return Some("MPEG-DASH ContentProtection".to_string());
    }
    if !scheme.is_empty() {
        return Some(format!("DRM ({scheme})"));
    }
    None
}

fn ensure_http_scheme(url: &Url) -> Result<(), CoreError> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(CoreError::InvalidUrl(format!(
            "unsupported scheme '{}' in DASH URL (only http/https allowed)",
            url.scheme()
        )));
    }
    Ok(())
}

fn join_base(base: &Url, rel: Option<&str>) -> Result<Url, CoreError> {
    let joined = match rel {
        Some(r) if !r.trim().is_empty() => base
            .join(r.trim())
            .map_err(|e| CoreError::Media(format!("invalid DASH URL '{r}': {e}")))?,
        _ => base.clone(),
    };
    ensure_http_scheme(&joined)?;
    Ok(joined)
}

fn format_printf_u64(val: u64, fmt_spec: &str) -> String {
    let trimmed = fmt_spec.trim_start_matches('%');
    let digits = trimmed.trim_end_matches(['d', 'u', 'i', 'x', 'X']);
    let width = digits
        .trim_start_matches('0')
        .parse::<usize>()
        .unwrap_or(1)
        .clamp(1, 32);
    if trimmed.ends_with('x') {
        format!("{val:0>width$x}")
    } else if trimmed.ends_with('X') {
        format!("{val:0>width$X}")
    } else if digits.starts_with('0') {
        format!("{val:0>width$}")
    } else {
        format!("{val:>width$}")
    }
}

pub fn expand_template(
    pattern: &str,
    rep_id: &str,
    number: u64,
    time: u64,
    bandwidth: u64,
) -> String {
    let bytes = pattern.as_bytes();
    let mut out = String::with_capacity(pattern.len() + 16);
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'$' {
                out.push('$');
                i += 2;
                continue;
            }
            if let Some(end_rel) = pattern[i + 1..].find('$') {
                let token = &pattern[i + 1..i + 1 + end_rel];
                let replaced = if token == "RepresentationID" {
                    Some(rep_id.to_string())
                } else if token == "Number" {
                    Some(number.to_string())
                } else if let Some(fmt) = token.strip_prefix("Number%") {
                    Some(format_printf_u64(number, fmt))
                } else if token == "Time" {
                    Some(time.to_string())
                } else if let Some(fmt) = token.strip_prefix("Time%") {
                    Some(format_printf_u64(time, fmt))
                } else if token == "Bandwidth" {
                    Some(bandwidth.to_string())
                } else if let Some(fmt) = token.strip_prefix("Bandwidth%") {
                    Some(format_printf_u64(bandwidth, fmt))
                } else {
                    None
                };
                if let Some(val) = replaced {
                    out.push_str(&val);
                    i = i + 1 + end_rel + 1;
                    continue;
                }
            }
        }
        let ch = pattern[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[derive(Debug, Clone, Default)]
struct AdaptationContext {
    content_type: String,
    mime_type: String,
    codecs: String,
    frame_rate: Option<f64>,
    language: String,
    base_url: Option<String>,
    seg_template: Option<SegmentTemplateCfg>,
    seg_list: Option<SegmentListCfg>,
}

#[derive(Debug, Clone, Default)]
struct RepContext {
    id: String,
    bandwidth: u64,
    width: u32,
    height: u32,
    codecs: String,
    mime_type: String,
    frame_rate: Option<f64>,
    base_url: Option<String>,
    seg_template: Option<SegmentTemplateCfg>,
    seg_list: Option<SegmentListCfg>,
}

fn parse_rep_context(e: &BytesStart<'_>) -> RepContext {
    RepContext {
        id: attr_str(e, "id").unwrap_or_else(|| "rep".to_string()),
        bandwidth: attr_str(e, "bandwidth")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0),
        width: attr_str(e, "width")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0),
        height: attr_str(e, "height")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0),
        codecs: attr_str(e, "codecs").unwrap_or_default(),
        mime_type: attr_str(e, "mimeType").unwrap_or_default(),
        frame_rate: attr_str(e, "frameRate").and_then(|s| parse_fps(&s)),
        base_url: None,
        seg_template: None,
        seg_list: None,
    }
}

#[derive(Clone, Copy)]
enum SegmentExpansion<'a> {
    All,
    None,
    Selected(&'a HashSet<String>),
}

#[allow(clippy::too_many_arguments)]
fn finalize_representation(
    rep: &RepContext,
    adapt: &AdaptationContext,
    root_url: &Url,
    mpd_base: Option<&str>,
    period_base: Option<&str>,
    eff_dur: Option<f64>,
    expansion: SegmentExpansion<'_>,
    video_variants: &mut Vec<(MediaVideoVariant, DashRepresentation)>,
    audio_tracks: &mut Vec<(MediaAudioTrack, DashRepresentation)>,
    subtitle_tracks: &mut Vec<(MediaSubtitleTrack, DashRepresentation)>,
) -> Result<(), CoreError> {
    let rep_url_base = {
        let u = join_base(root_url, mpd_base)?;
        let u = join_base(&u, period_base)?;
        let u = join_base(&u, adapt.base_url.as_deref())?;
        join_base(&u, rep.base_url.as_deref())?
    };
    let eff_mime = if !rep.mime_type.is_empty() {
        rep.mime_type.clone()
    } else {
        adapt.mime_type.clone()
    };
    let eff_codecs = if !rep.codecs.is_empty() {
        rep.codecs.clone()
    } else {
        adapt.codecs.clone()
    };
    let eff_fps = rep.frame_rate.or(adapt.frame_rate);
    let eff_ctype = if !adapt.content_type.is_empty() {
        adapt.content_type.to_ascii_lowercase()
    } else if eff_mime.starts_with("video") {
        "video".to_string()
    } else if eff_mime.starts_with("audio") {
        "audio".to_string()
    } else if eff_mime.starts_with("text") || eff_codecs == "wvtt" {
        "text".to_string()
    } else if rep.height > 0 || rep.width > 0 {
        "video".to_string()
    } else {
        "audio".to_string()
    };

    const MAX_GLOBAL_MPD_SEGMENTS: usize = 200_000;
    let allocated_segments: usize = video_variants
        .iter()
        .map(|(_, r)| r.segments.len())
        .chain(audio_tracks.iter().map(|(_, r)| r.segments.len()))
        .chain(subtitle_tracks.iter().map(|(_, r)| r.segments.len()))
        .sum();
    let remaining_budget = MAX_GLOBAL_MPD_SEGMENTS.saturating_sub(allocated_segments);

    let expand_segments = match expansion {
        SegmentExpansion::All => true,
        SegmentExpansion::None => false,
        SegmentExpansion::Selected(ids) => ids.contains(&rep.id),
    };
    let (init_url, segments) = if expand_segments && remaining_budget > 0 {
        let merged_tmpl =
            merge_segment_template(rep.seg_template.as_ref(), adapt.seg_template.as_ref());
        let (init, mut segs) = resolve_rep_segments(
            &rep_url_base,
            &rep.id,
            rep.bandwidth,
            eff_dur,
            merged_tmpl.as_ref(),
            rep.seg_list.as_ref().or(adapt.seg_list.as_ref()),
            rep.base_url.as_deref(),
        )?;
        if segs.len() > remaining_budget {
            segs.truncate(remaining_budget);
        }
        (init, segs)
    } else {
        (None, Vec::new())
    };

    let dash_rep = DashRepresentation {
        id: rep.id.clone(),
        content_type: eff_ctype.clone(),
        mime_type: eff_mime.clone(),
        codecs: eff_codecs.clone(),
        width: rep.width,
        height: rep.height,
        fps: eff_fps,
        bandwidth_bps: rep.bandwidth,
        language: adapt.language.clone(),
        init_url,
        segments,
    };

    let est_bytes = eff_dur.map(|d| ((d * rep.bandwidth as f64) / 8.0) as u64);

    match eff_ctype.as_str() {
        "video" => {
            video_variants.push((
                MediaVideoVariant {
                    variant_id: rep.id.clone(),
                    width: rep.width,
                    height: rep.height,
                    fps: eff_fps,
                    vcodec: eff_codecs,
                    acodec: None,
                    bandwidth_bps: rep.bandwidth,
                    estimated_bytes: est_bytes,
                },
                dash_rep,
            ));
        }
        "audio" => {
            audio_tracks.push((
                MediaAudioTrack {
                    track_id: rep.id.clone(),
                    language: adapt.language.clone(),
                    label: format!("{} ({} kbps)", adapt.language, rep.bandwidth / 1000),
                    acodec: eff_codecs,
                    bandwidth_bps: rep.bandwidth,
                },
                dash_rep,
            ));
        }
        "text" => {
            let fmt = if eff_mime.contains("ttml") {
                "ttml"
            } else {
                "vtt"
            };
            subtitle_tracks.push((
                MediaSubtitleTrack {
                    track_id: rep.id.clone(),
                    language: adapt.language.clone(),
                    label: adapt.language.clone(),
                    format: fmt.to_string(),
                },
                dash_rep,
            ));
        }
        _ => {}
    }

    Ok(())
}

/// Parses an MPEG-DASH `.mpd` XML manifest, expanding all segment URLs.
pub fn parse_mpd(base_url: &str, xml: &str) -> Result<DashManifest, CoreError> {
    parse_mpd_inner(base_url, xml, SegmentExpansion::All)
}

/// Parses an MPEG-DASH `.mpd` XML manifest for track/variant metadata only,
/// skipping full segment URL expansion (avoids allocating up to 1M URLs during probe).
pub fn parse_mpd_metadata_only(base_url: &str, xml: &str) -> Result<DashManifest, CoreError> {
    parse_mpd_inner(base_url, xml, SegmentExpansion::None)
}

/// Parses an MPEG-DASH `.mpd` XML manifest, expanding segment URLs ONLY for the
/// selected representation IDs (skipping unselected resolutions/audio tracks/subtitles).
pub fn parse_mpd_for_representations(
    base_url: &str,
    xml: &str,
    selected_ids: &HashSet<String>,
) -> Result<DashManifest, CoreError> {
    parse_mpd_inner(base_url, xml, SegmentExpansion::Selected(selected_ids))
}

fn parse_mpd_inner(
    base_url: &str,
    xml: &str,
    expansion: SegmentExpansion<'_>,
) -> Result<DashManifest, CoreError> {
    let root_url = Url::parse(base_url)
        .map_err(|e| CoreError::Media(format!("invalid DASH URL '{base_url}': {e}")))?;

    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut duration_seconds: Option<f64> = None;
    let mut is_live = false;
    let mut drm_protected = false;
    let mut drm_system: Option<String> = None;

    let mut mpd_base: Option<String> = None;
    let mut period_base: Option<String> = None;
    let mut period_duration: Option<f64> = None;
    let mut total_period_duration = 0.0f64;

    let mut in_period = false;
    let mut in_adaptation = false;
    let mut in_rep = false;
    let mut in_seg_template = false;
    let mut in_seg_list = false;
    let mut reading_base_url = false;
    let mut base_url_buf = String::new();

    let mut adapt = AdaptationContext::default();
    let mut rep = RepContext::default();
    let mut current_template = SegmentTemplateCfg::default();
    let mut current_list = SegmentListCfg::default();

    let mut video_variants = Vec::new();
    let mut audio_tracks = Vec::new();
    let mut subtitle_tracks = Vec::new();

    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Eof) => break,
            Ok(Event::Start(ref e)) => {
                match std::str::from_utf8(e.local_name().into_inner()).unwrap_or("") {
                    "MPD" => {
                        if let Some(d) = attr_str(e, "mediaPresentationDuration") {
                            duration_seconds = parse_iso8601_duration(&d);
                        }
                        if let Some(t) = attr_str(e, "type") {
                            is_live = t.eq_ignore_ascii_case("dynamic");
                        }
                    }
                    "Period" => {
                        in_period = true;
                        period_base = None;
                        period_duration = attr_str(e, "duration")
                            .and_then(|d| parse_iso8601_duration(&d));
                    }
                    "AdaptationSet" => {
                        in_adaptation = true;
                        adapt = AdaptationContext {
                            content_type: attr_str(e, "contentType").unwrap_or_default(),
                            mime_type: attr_str(e, "mimeType").unwrap_or_default(),
                            codecs: attr_str(e, "codecs").unwrap_or_default(),
                            frame_rate: attr_str(e, "frameRate").and_then(|s| parse_fps(&s)),
                            language: attr_str(e, "lang").unwrap_or_else(|| "und".to_string()),
                            base_url: None,
                            seg_template: None,
                            seg_list: None,
                        };
                    }
                    "Representation" => {
                        in_rep = true;
                        rep = parse_rep_context(e);
                    }
                    "SegmentTemplate" => {
                        in_seg_template = true;
                        current_template = SegmentTemplateCfg {
                            media: attr_str(e, "media"),
                            initialization: attr_str(e, "initialization"),
                            timescale: attr_str(e, "timescale")
                                .and_then(|s| s.parse::<u64>().ok())
                                .filter(|&v| v > 0),
                            duration: attr_str(e, "duration").and_then(|s| s.parse::<u64>().ok()),
                            start_number: attr_str(e, "startNumber")
                                .and_then(|s| s.parse::<u64>().ok()),
                            presentation_time_offset: attr_str(e, "presentationTimeOffset")
                                .and_then(|s| s.parse::<u64>().ok()),
                            timeline: Vec::new(),
                        };
                    }
                    "SegmentList" => {
                        in_seg_list = true;
                        current_list = SegmentListCfg::default();
                    }
                    "S" if in_seg_template => {
                        if let Some(d) = attr_str(e, "d").and_then(|s| s.parse::<u64>().ok()) {
                            let t = attr_str(e, "t").and_then(|s| s.parse::<u64>().ok());
                            let r = attr_str(e, "r")
                                .and_then(|s| s.parse::<i64>().ok())
                                .unwrap_or(0);
                            current_template.timeline.push(TimelineEntry { t, d, r });
                        }
                    }
                    "Initialization" if in_seg_list => {
                        current_list.init_url = attr_str(e, "sourceURL");
                    }
                    "SegmentURL" if in_seg_list => {
                        if let Some(m) = attr_str(e, "media") {
                            current_list.segment_urls.push(m);
                        }
                    }
                    "ContentProtection" => {
                        if let Some(sys) = detect_drm_scheme(e) {
                            drm_protected = true;
                            if drm_system.is_none() {
                                drm_system = Some(sys);
                            }
                        }
                    }
                    "BaseURL" => {
                        reading_base_url = true;
                        base_url_buf.clear();
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(ref e)) => {
                match std::str::from_utf8(e.local_name().into_inner()).unwrap_or("") {
                    "Representation" => {
                        let empty_rep = parse_rep_context(e);
                        let eff_dur = period_duration.or(duration_seconds);
                        finalize_representation(
                            &empty_rep,
                            &adapt,
                            &root_url,
                            mpd_base.as_deref(),
                            period_base.as_deref(),
                            eff_dur,
                            expansion,
                            &mut video_variants,
                            &mut audio_tracks,
                            &mut subtitle_tracks,
                        )?;
                    }
                    "ContentProtection" => {
                        if let Some(sys) = detect_drm_scheme(e) {
                            drm_protected = true;
                            if drm_system.is_none() {
                                drm_system = Some(sys);
                            }
                        }
                    }
                    "SegmentTemplate" => {
                        let tmpl = SegmentTemplateCfg {
                            media: attr_str(e, "media"),
                            initialization: attr_str(e, "initialization"),
                            timescale: attr_str(e, "timescale")
                                .and_then(|s| s.parse::<u64>().ok())
                                .filter(|&v| v > 0),
                            duration: attr_str(e, "duration").and_then(|s| s.parse::<u64>().ok()),
                            start_number: attr_str(e, "startNumber")
                                .and_then(|s| s.parse::<u64>().ok()),
                            presentation_time_offset: attr_str(e, "presentationTimeOffset")
                                .and_then(|s| s.parse::<u64>().ok()),
                            timeline: Vec::new(),
                        };
                        if in_rep {
                            rep.seg_template = Some(tmpl);
                        } else if in_adaptation {
                            adapt.seg_template = Some(tmpl);
                        }
                    }
                    "S" if in_seg_template => {
                        if let Some(d) = attr_str(e, "d").and_then(|s| s.parse::<u64>().ok()) {
                            let t = attr_str(e, "t").and_then(|s| s.parse::<u64>().ok());
                            let r = attr_str(e, "r")
                                .and_then(|s| s.parse::<i64>().ok())
                                .unwrap_or(0);
                            current_template.timeline.push(TimelineEntry { t, d, r });
                        }
                    }
                    "Initialization" if in_seg_list => {
                        current_list.init_url = attr_str(e, "sourceURL");
                    }
                    "SegmentURL" if in_seg_list => {
                        if let Some(m) = attr_str(e, "media") {
                            current_list.segment_urls.push(m);
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(ref t)) if reading_base_url => {
                base_url_buf.push_str(&String::from_utf8_lossy(t.as_ref()));
            }
            Ok(Event::CData(ref c)) if reading_base_url => {
                base_url_buf.push_str(&String::from_utf8_lossy(c.as_ref()));
            }
            Ok(Event::GeneralRef(ref r)) if reading_base_url => {
                if let Ok(Some(ch)) = r.resolve_char_ref() {
                    base_url_buf.push(ch);
                } else {
                    match std::str::from_utf8(r.as_ref()).unwrap_or("") {
                        "amp" => base_url_buf.push('&'),
                        "lt" => base_url_buf.push('<'),
                        "gt" => base_url_buf.push('>'),
                        "quot" => base_url_buf.push('"'),
                        "apos" => base_url_buf.push('\''),
                        other => {
                            base_url_buf.push('&');
                            base_url_buf.push_str(other);
                            base_url_buf.push(';');
                        }
                    }
                }
            }
            Ok(Event::End(ref e)) => {
                match std::str::from_utf8(e.local_name().into_inner()).unwrap_or("") {
                    "BaseURL" => {
                        reading_base_url = false;
                        let val = base_url_buf.trim().to_string();
                        base_url_buf.clear();
                        if !val.is_empty() {
                            if in_rep {
                                rep.base_url = Some(val);
                            } else if in_adaptation {
                                adapt.base_url = Some(val);
                            } else if in_period {
                                period_base = Some(val);
                            } else {
                                mpd_base = Some(val);
                            }
                        }
                    }
                    "SegmentTemplate" => {
                        in_seg_template = false;
                        if in_rep {
                            rep.seg_template = Some(current_template.clone());
                        } else if in_adaptation {
                            adapt.seg_template = Some(current_template.clone());
                        }
                    }
                    "SegmentList" => {
                        in_seg_list = false;
                        if in_rep {
                            rep.seg_list = Some(current_list.clone());
                        } else if in_adaptation {
                            adapt.seg_list = Some(current_list.clone());
                        }
                    }
                    "Representation" => {
                        in_rep = false;
                        let eff_dur = period_duration.or(duration_seconds);
                        finalize_representation(
                            &rep,
                            &adapt,
                            &root_url,
                            mpd_base.as_deref(),
                            period_base.as_deref(),
                            eff_dur,
                            expansion,
                            &mut video_variants,
                            &mut audio_tracks,
                            &mut subtitle_tracks,
                        )?;
                    }
                    "AdaptationSet" => in_adaptation = false,
                    "Period" => {
                        in_period = false;
                        if let Some(pd) = period_duration.take() {
                            total_period_duration += pd;
                        }
                        period_base = None;
                    }
                    _ => {}
                }
            }
            Err(e) => {
                return Err(CoreError::Media(format!("DASH MPD XML parse error: {e}")));
            }
            _ => {}
        }
        buf.clear();
    }

    video_variants.sort_by(|a, b| {
        b.0.height
            .cmp(&a.0.height)
            .then_with(|| b.0.bandwidth_bps.cmp(&a.0.bandwidth_bps))
    });
    audio_tracks.sort_by(|a, b| b.0.bandwidth_bps.cmp(&a.0.bandwidth_bps));

    Ok(DashManifest {
        duration_seconds: duration_seconds
            .or(period_duration)
            .or_else(|| (total_period_duration > 0.0).then_some(total_period_duration)),
        is_live,
        drm_protected,
        drm_system,
        video_variants,
        audio_tracks,
        subtitle_tracks,
    })
}

const MAX_TIMELINE_SEGMENTS: u64 = 100_000;

fn resolve_rep_segments(
    base: &Url,
    rep_id: &str,
    bandwidth: u64,
    duration_secs: Option<f64>,
    tmpl: Option<&SegmentTemplateCfg>,
    list: Option<&SegmentListCfg>,
    rep_base_url: Option<&str>,
) -> Result<(Option<String>, Vec<DashSegmentSpec>), CoreError> {
    if let Some(t) = tmpl {
        let timescale = t.timescale.unwrap_or(1).max(1);
        let start_number = t.start_number.unwrap_or(1);

        let init_url = t
            .initialization
            .as_deref()
            .map(|p| {
                let rel = expand_template(p, rep_id, start_number, 0, bandwidth);
                resolve_url_str(base, &rel)
            })
            .transpose()?;

        let mut segments = Vec::new();
        if let Some(media_pat) = t.media.as_deref() {
            if !t.timeline.is_empty() {
                let period_start_ticks = t
                    .presentation_time_offset
                    .or_else(|| t.timeline.first().and_then(|e| e.t))
                    .unwrap_or(0);
                let mut cur_time = 0u64;
                let mut cur_num = start_number;
                for (idx, entry) in t.timeline.iter().enumerate() {
                    if let Some(explicit_t) = entry.t {
                        cur_time = explicit_t;
                    }
                    let count = if entry.r >= 0 {
                        (entry.r as u64).saturating_add(1)
                    } else {
                        // MPEG-DASH `r < 0` (`r="-1"`): repeat until next `<S t="..."/>` or end of period.
                        let next_t = t.timeline.get(idx + 1).and_then(|n| n.t);
                        let end_ticks = next_t.or_else(|| {
                            duration_secs
                                .filter(|&d| d > 0.0)
                                .map(|d| period_start_ticks.saturating_add((d * timescale as f64).ceil() as u64))
                        });
                        if let Some(end_t) = end_ticks
                            && end_t > cur_time
                            && entry.d > 0
                        {
                            let span = end_t - cur_time;
                            span.div_ceil(entry.d).max(1)
                        } else {
                            1
                        }
                    }
                    .min(MAX_TIMELINE_SEGMENTS.saturating_sub(segments.len() as u64));

                    for _ in 0..count {
                        let rel = expand_template(media_pat, rep_id, cur_num, cur_time, bandwidth);
                        segments.push(DashSegmentSpec {
                            url: resolve_url_str(base, &rel)?,
                            is_init: false,
                        });
                        cur_time = cur_time.saturating_add(entry.d);
                        cur_num = cur_num.saturating_add(1);
                    }
                }
            } else if let Some(seg_dur) = t.duration
                && seg_dur > 0
            {
                let total_dur = duration_secs.unwrap_or(0.0);
                let seg_secs = seg_dur as f64 / timescale as f64;
                let count = if total_dur > 0.0 && seg_secs > 0.0 {
                    ((total_dur / seg_secs).ceil().max(1.0) as u64).min(MAX_TIMELINE_SEGMENTS)
                } else {
                    1
                };
                for idx in 0..count {
                    let num = start_number.saturating_add(idx);
                    let time = idx.saturating_mul(seg_dur);
                    let rel = expand_template(media_pat, rep_id, num, time, bandwidth);
                    segments.push(DashSegmentSpec {
                        url: resolve_url_str(base, &rel)?,
                        is_init: false,
                    });
                }
            }
        }
        return Ok((init_url, segments));
    }

    if let Some(l) = list {
        let init_url = l
            .init_url
            .as_deref()
            .map(|u| resolve_url_str(base, u))
            .transpose()?;
        let mut segments = Vec::with_capacity(l.segment_urls.len());
        for s in &l.segment_urls {
            segments.push(DashSegmentSpec {
                url: resolve_url_str(base, s)?,
                is_init: false,
            });
        }
        return Ok((init_url, segments));
    }

    if rep_base_url.is_some() {
        return Ok((
            None,
            vec![DashSegmentSpec {
                url: base.to_string(),
                is_init: false,
            }],
        ));
    }

    Ok((None, Vec::new()))
}

fn resolve_url_str(base: &Url, rel: &str) -> Result<String, CoreError> {
    let joined = base
        .join(rel.trim())
        .map_err(|e| CoreError::Media(format!("invalid DASH segment URL '{rel}': {e}")))?;
    ensure_http_scheme(&joined)?;
    Ok(joined.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_date_prefixed_iso8601_durations() {
        assert_eq!(parse_iso8601_duration("P0Y0M0DT0H1M30.000S"), Some(90.0));
        assert_eq!(parse_iso8601_duration("P0DT0H0M10S"), Some(10.0));
        assert_eq!(parse_iso8601_duration("PT1H2M3.5S"), Some(3723.5));
        assert_eq!(parse_iso8601_duration("P1DT2H"), Some(86_400.0 + 7200.0));
        assert_eq!(parse_iso8601_duration("P"), None);
        assert_eq!(parse_iso8601_duration("INVALID"), None);
    }

    #[test]
    fn parses_self_closing_representation_explicit_s_and_entity_baseurl() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD type="static" mediaPresentationDuration="P0Y0M0DT0H0M10.000S">
  <BaseURL>https://cdn.example/stream/?token=abc&amp;exp=999&amp;sig=xyz</BaseURL>
  <Period>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" initialization="init_$RepresentationID$.mp4" media="seg_$RepresentationID$_$Time$.m4s">
        <SegmentTimeline>
          <S t="0" d="5000"></S>
          <S t="5000" d="5000"></S>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="720p" bandwidth="2500000" width="1280" height="720" codecs="avc1.64001f"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

        let manifest = parse_mpd("https://origin.example/live/manifest.mpd", xml)
            .expect("parse standard DASH MPD");
        assert_eq!(manifest.duration_seconds, Some(10.0));
        assert!(!manifest.is_live);
        assert_eq!(manifest.video_variants.len(), 1);

        let (variant, rep) = &manifest.video_variants[0];
        assert_eq!(variant.variant_id, "720p");
        assert_eq!(variant.height, 720);
        assert_eq!(rep.segments.len(), 2);
        assert_eq!(
            rep.init_url.as_deref(),
            Some("https://cdn.example/stream/init_720p.mp4")
        );
        assert_eq!(
            rep.segments[0].url,
            "https://cdn.example/stream/seg_720p_0.m4s"
        );
        assert_eq!(
            rep.segments[1].url,
            "https://cdn.example/stream/seg_720p_5000.m4s"
        );

        // Also verify full query-bearing BaseURL (single-file Representation) preserves `&` cleanly
        let xml_single = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD type="static" mediaPresentationDuration="PT5S">
  <Period>
    <AdaptationSet contentType="audio" mimeType="audio/mp4" codecs="mp4a.40.2" lang="en">
      <Representation id="a1" bandwidth="128000">
        <BaseURL>https://cdn.example/audio.m4a?token=abc&amp;exp=999</BaseURL>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let m2 = parse_mpd("https://origin.example/manifest.mpd", xml_single)
            .expect("parse single-file BaseURL");
        assert_eq!(m2.audio_tracks.len(), 1);
        assert_eq!(
            m2.audio_tracks[0].1.segments[0].url,
            "https://cdn.example/audio.m4a?token=abc&exp=999"
        );
    }

    #[test]
    fn dash_r_neg1_anchors_to_presentation_time_offset_and_isolates_period_durations() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD type="static">
  <Period id="p1" duration="PT30S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" presentationTimeOffset="1000000" initialization="init_p1.mp4" media="seg_$Time$.m4s">
        <SegmentTimeline>
          <S t="1000000" d="5000" r="-1"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v1" bandwidth="1500000" width="1280" height="720" codecs="avc1.4d401f"/>
    </AdaptationSet>
  </Period>
  <Period id="p2">
    <AdaptationSet contentType="audio" mimeType="audio/mp4" codecs="mp4a.40.2" lang="en">
      <SegmentTemplate timescale="1000" duration="2000" startNumber="1" media="a_$Number$.m4s"/>
      <Representation id="a1" bandwidth="128000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let m = parse_mpd("https://cdn.example/manifest.mpd", xml).expect("parse multi-period");
        let (_, v_rep) = &m.video_variants[0];
        assert_eq!(
            v_rep.segments.len(),
            6,
            "r=-1 with presentationTimeOffset=1000000 and PT30S must expand to 6 segments, got {:?}",
            v_rep.segments
        );
        assert_eq!(v_rep.segments[0].url, "https://cdn.example/seg_1000000.m4s");
        assert_eq!(v_rep.segments[5].url, "https://cdn.example/seg_1025000.m4s");

        // Period 2 without @duration must NOT inherit Period 1's PT30S!
        let (_, a_rep) = &m.audio_tracks[0];
        assert_eq!(
            a_rep.segments.len(),
            1,
            "Period 2 without duration must not inherit Period 1 duration"
        );
    }

    #[test]
    fn dash_clamps_printf_width_and_flags_clearkey_drm() {
        let expanded = expand_template("seg_$Number%0999999999d$.m4s", "v1", 7, 0, 1000);
        assert_eq!(expanded, "seg_00000000000000000000000000000007.m4s");

        let xml_clearkey = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD type="static" mediaPresentationDuration="PT10S">
  <Period>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <ContentProtection schemeIdUri="urn:uuid:e2719d58-a985-b3c9-781a-b030af78d30e" value="ClearKey"/>
      <Representation id="v1" bandwidth="1000000" width="1280" height="720" codecs="avc1.4d401f">
        <SegmentTemplate duration="2" startNumber="1" media="v_$Number$.m4s"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let m = parse_mpd("https://cdn.example/clearkey.mpd", xml_clearkey).expect("parse clearkey");
        assert!(m.drm_protected, "ClearKey MPD must be marked drm_protected");
        assert_eq!(m.drm_system.as_deref(), Some("ClearKey"));
    }

    #[test]
    fn parse_mpd_for_representations_expands_only_selected_ids() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD type="static" mediaPresentationDuration="PT10S">
  <Period>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="2000" startNumber="1" media="v_$RepresentationID$_$Number$.m4s"/>
      <Representation id="1080p" bandwidth="5000000" width="1920" height="1080" codecs="avc1.640028"/>
      <Representation id="720p" bandwidth="2500000" width="1280" height="720" codecs="avc1.64001f"/>
      <Representation id="480p" bandwidth="1000000" width="854" height="480" codecs="avc1.4d401f"/>
    </AdaptationSet>
    <AdaptationSet contentType="audio" mimeType="audio/mp4" lang="en">
      <SegmentTemplate timescale="1000" duration="2000" startNumber="1" media="a_$RepresentationID$_$Number$.m4s"/>
      <Representation id="a_en" bandwidth="128000" codecs="mp4a.40.2"/>
      <Representation id="a_es" bandwidth="128000" codecs="mp4a.40.2"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let selected: HashSet<String> = ["720p".to_string(), "a_en".to_string()].into_iter().collect();
        let m = parse_mpd_for_representations("https://cdn.example/manifest.mpd", xml, &selected)
            .expect("selective MPD parse");

        let v1080 = m.video_variants.iter().find(|(v, _)| v.variant_id == "1080p").unwrap();
        let v720 = m.video_variants.iter().find(|(v, _)| v.variant_id == "720p").unwrap();
        let v480 = m.video_variants.iter().find(|(v, _)| v.variant_id == "480p").unwrap();
        assert!(v1080.1.segments.is_empty());
        assert_eq!(v720.1.segments.len(), 5);
        assert!(v480.1.segments.is_empty());

        let a_en = m.audio_tracks.iter().find(|(a, _)| a.track_id == "a_en").unwrap();
        let a_es = m.audio_tracks.iter().find(|(a, _)| a.track_id == "a_es").unwrap();
        assert_eq!(a_en.1.segments.len(), 5);
        assert!(a_es.1.segments.is_empty());
    }
}
