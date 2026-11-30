import type {
  MediaManifestSummary,
  MediaStreamKind,
  MediaVideoVariant,
} from "@zing/protocol";

const HLS_MIME_RE = /application\/(?:vnd\.apple\.mpegurl|x-mpegurl)|audio\/mpegurl/i;
const DASH_MIME_RE = /application\/dash\+xml/i;
const PROGRESSIVE_MIME_RE = /^(?:video\/(?:mp4|webm|quicktime|x-matroska)|audio\/(?:mp4|mpeg|webm|aac|ogg))/i;
const CONTENT_RANGE_TOTAL_RE = /^bytes\s+\d+-\d+\/(\d+)$/i;

const DIRECT_FILE_EXT_RE =
  /\.(?:m3u8|mpd|mp4|mkv|webm|mp3|m4a|zip|7z|rar|exe|msi|pdf|iso|tar|gz|png|jpe?g|gif|webp|css|js|json|xml|svg|woff2?)$/i;

/**
 * Returns `true` when `rawUrl` is a watch/media page on a known custom-MSE site
 * (YouTube, YouTube Music, SoundCloud, Bilibili, Vimeo, Twitch VOD/clip, Dailymotion, TikTok, etc.)
 * that should be probed via Zing's `yt-dlp` extractor backend.
 */
export function isExtractorWatchUrl(rawUrl: string): boolean {
  let u: URL;
  try {
    u = new URL(rawUrl.trim());
  } catch {
    return false;
  }
  if (u.protocol !== "http:" && u.protocol !== "https:") return false;

  const host = u.hostname.toLowerCase();
  const path = u.pathname.toLowerCase();

  if (host === "googlevideo.com" || host.endsWith(".googlevideo.com")) return false;
  if (DIRECT_FILE_EXT_RE.test(path)) return false;

  if (
    host === "youtube.com" ||
    host.endsWith(".youtube.com") ||
    host === "youtube-nocookie.com" ||
    host.endsWith(".youtube-nocookie.com")
  ) {
    if (path === "/watch" && Boolean(u.searchParams.get("v"))) return true;
    return (
      (path.startsWith("/shorts/") && path.length > "/shorts/".length) ||
      (path.startsWith("/live/") && path.length > "/live/".length) ||
      (path.startsWith("/embed/") && path.length > "/embed/".length)
    );
  }
  if (host === "youtu.be" || host === "www.youtu.be") {
    return path.replace(/^\/+|\/+$/g, "").length > 0;
  }
  if (host === "vimeo.com" || host.endsWith(".vimeo.com")) {
    return /^\/(?:video\/)?\d+(?:\/|$)/.test(path);
  }
  if (host === "soundcloud.com" || host.endsWith(".soundcloud.com")) {
    const segs = path.split("/").filter(Boolean);
    if (segs.length !== 2) return false;
    return !["discover", "stream", "search", "you", "charts", "upload", "sets"].includes(segs[0]) &&
      !["sets", "likes", "reposts", "following", "followers", "tracks", "albums", "popular-tracks"].includes(
        segs[1]
      );
  }
  if (host === "bilibili.com" || host.endsWith(".bilibili.com")) {
    return (
      (path.startsWith("/video/") && path.length > "/video/".length) ||
      (path.startsWith("/bangumi/play/") && path.length > "/bangumi/play/".length)
    );
  }
  if (host === "b23.tv") {
    return path.replace(/^\/+|\/+$/g, "").length > 0;
  }
  if (host === "clips.twitch.tv") {
    return path.replace(/^\/+|\/+$/g, "").length > 0;
  }
  if (host === "twitch.tv" || host.endsWith(".twitch.tv")) {
    return path.startsWith("/videos/") || path.includes("/clip/");
  }
  if (host === "dailymotion.com" || host.endsWith(".dailymotion.com")) {
    return path.startsWith("/video/");
  }
  if (host === "dai.ly") {
    return path.replace(/^\/+|\/+$/g, "").length > 0;
  }
  if (host === "tiktok.com" || host.endsWith(".tiktok.com")) {
    return path.includes("/video/");
  }
  if (
    host === "x.com" ||
    host.endsWith(".x.com") ||
    host === "twitter.com" ||
    host.endsWith(".twitter.com")
  ) {
    return path.includes("/status/");
  }
  if (host === "rumble.com" || host.endsWith(".rumble.com")) {
    return path.startsWith("/v");
  }
  if (host === "odysee.com" || host.endsWith(".odysee.com")) {
    return path.split("/").filter(Boolean).length >= 2;
  }

  return false;
}

/**
 * Normalizes an extractor watch URL for deduplication (e.g. strips transient YouTube seek
 * timestamps `&t=42s` and tracking params `&si=`, `&pp=`, `&feature=`).
 */
export function normalizeExtractorWatchUrl(rawUrl: string): string {
  try {
    const u = new URL(rawUrl.trim());
    const host = u.hostname.toLowerCase();
    if (
      (host === "youtube.com" || host.endsWith(".youtube.com")) &&
      u.pathname.toLowerCase() === "/watch"
    ) {
      const vid = u.searchParams.get("v");
      if (vid) {
        return `https://${u.hostname}/watch?v=${encodeURIComponent(vid)}`;
      }
    }
    u.hash = "";
    return u.toString();
  } catch {
    return rawUrl.trim();
  }
}

/**
 * Parses the total entity length from an HTTP `206 Partial Content` `Content-Range` header
 * (e.g. `bytes 0-65535/150000000` -> `150000000`). Returns `null` when absent or unknown (`*`).
 */
export function parseContentRangeTotalBytes(contentRange?: string | null): number | null {
  if (!contentRange) return null;
  const match = CONTENT_RANGE_TOTAL_RE.exec(contentRange.trim());
  if (!match) return null;
  const total = Number.parseInt(match[1], 10);
  return Number.isFinite(total) && total > 0 ? total : null;
}

/**
 * Infers the appropriate file extension for a progressive media URL from its pathname or MIME type.
 */
export function inferProgressiveExtension(rawUrl: string, mimeType?: string | null): string {
  try {
    const pathname = new URL(rawUrl).pathname.toLowerCase();
    const extMatch = /\.([a-z0-9]{2,5})$/.exec(pathname);
    if (extMatch) {
      const ext = extMatch[1];
      if (
        ["mp4", "webm", "mkv", "mov", "m4v", "m4a", "mp3", "ogg", "oga", "aac", "opus", "flac", "wav"].includes(
          ext
        )
      ) {
        return ext;
      }
    }
  } catch {
    // Fall back to MIME mapping
  }

  const ct = (mimeType ?? "").split(";")[0].trim().toLowerCase();
  switch (ct) {
    case "audio/mpeg":
    case "audio/mp3":
      return "mp3";
    case "audio/mp4":
    case "audio/x-m4a":
      return "m4a";
    case "audio/aac":
      return "aac";
    case "audio/ogg":
      return "ogg";
    case "audio/opus":
      return "opus";
    case "audio/flac":
      return "flac";
    case "audio/wav":
    case "audio/x-wav":
      return "wav";
    case "video/webm":
    case "audio/webm":
      return "webm";
    case "video/quicktime":
      return "mov";
    case "video/x-matroska":
      return "mkv";
    default:
      return "mp4";
  }
}

/**
 * Classifies an HTTP response/request as an HLS manifest, DASH manifest, or progressive media stream.
 */
export function classifyMediaRequest(
  rawUrl: string,
  contentType?: string | null,
  resourceType?: string
): MediaStreamKind | null {
  let pathname = "";
  let hostname = "";
  let search = "";
  try {
    const u = new URL(rawUrl);
    if (u.protocol !== "http:" && u.protocol !== "https:") return null;
    pathname = u.pathname.toLowerCase();
    hostname = u.hostname.toLowerCase();
    search = u.search.toLowerCase();
  } catch {
    return null;
  }

  // Never snag YouTube / Google MSE videoplayback byte-range chunks; YouTube watch pages are
  // handled via the `extractor` (yt-dlp) pipeline instead.
  if (
    hostname === "googlevideo.com" ||
    hostname.endsWith(".googlevideo.com") ||
    (pathname.includes("/videoplayback") && (search.includes("range=") || search.includes("sq=")))
  ) {
    return null;
  }

  const ct = (contentType ?? "").split(";")[0].trim().toLowerCase();

  if (pathname.endsWith(".m3u8") || HLS_MIME_RE.test(ct)) {
    return "hls";
  }
  if (pathname.endsWith(".mpd") || DASH_MIME_RE.test(ct)) {
    return "dash";
  }

  // Progressive media streams fetched via XHR/fetch/media elements
  const isMediaResource =
    resourceType === "media" ||
    resourceType === "xmlhttprequest" ||
    resourceType === "other" ||
    !resourceType;

  if (
    isMediaResource &&
    (pathname.endsWith(".mp4") ||
      pathname.endsWith(".webm") ||
      pathname.endsWith(".m4a") ||
      pathname.endsWith(".mp3") ||
      PROGRESSIVE_MIME_RE.test(ct))
  ) {
    // Ignore tiny media range/init fragments if clearly a DASH/HLS chunk
    if (pathname.endsWith(".m4s") || pathname.endsWith(".ts")) return null;
    return "progressive";
  }

  return null;
}

/** Formats a video variant as a crisp badge label such as `1080p60 MP4`, `1080p MP4`, or `4K MP4`. */
export function formatVariantLabel(variant: MediaVideoVariant, container = "MP4"): string {
  const h = variant.height;
  const highFps = variant.fps != null && variant.fps >= 50 ? Math.round(variant.fps) : null;
  const res =
    h >= 2160
      ? highFps
        ? `4K${highFps}`
        : "4K"
      : h > 0
        ? highFps
          ? `${h}p${highFps}`
          : `${h}p`
        : variant.bandwidth_bps > 0
          ? `${Math.round(variant.bandwidth_bps / 1000)}k`
          : "Video";
  return `${res} ${container.toUpperCase()}`;
}

/** Formats byte counts using fixed-width decimals for `tabular-nums` badges. */
export function formatMediaBytes(bytes?: number | null): string {
  if (bytes == null || !Number.isFinite(bytes) || bytes <= 0) return "--";
  const units = ["B", "KB", "MB", "GB"];
  let val = bytes;
  let idx = 0;
  while (val >= 1024 && idx < units.length - 1) {
    val /= 1024;
    idx += 1;
  }
  return idx <= 1 ? `${Math.round(val)} ${units[idx]}` : `${val.toFixed(1)} ${units[idx]}`;
}

/** Builds a fallback `MediaManifestSummary` when the desktop engine is unreachable. */
export function buildFallbackManifestSummary(
  manifestUrl: string,
  streamType: MediaStreamKind,
  pageTitle?: string | null,
  contentLength?: number | null
): MediaManifestSummary {
  let title = (pageTitle ?? "").trim();
  if (!title) {
    try {
      const seg = new URL(manifestUrl).pathname.split("/").filter(Boolean).pop() ?? "stream";
      title = seg.replace(/\.(m3u8|mpd)$/i, "") || "stream";
    } catch {
      title = "stream";
    }
  }
  return {
    stream_key: manifestUrl,
    stream_type: streamType,
    manifest_url: manifestUrl,
    title,
    duration_seconds: null,
    is_live: false,
    drm_protected: false,
    drm_system: null,
    aes_128_encrypted: false,
    video_variants: [
      {
        variant_id: "v_1",
        width: 0,
        height: 0,
        fps: null,
        vcodec: streamType === "progressive" ? "mp4" : "avc1",
        acodec: null,
        bandwidth_bps: 0,
        estimated_bytes: contentLength ?? null,
      },
    ],
    audio_tracks: [],
    subtitle_tracks: [],
  };
}
