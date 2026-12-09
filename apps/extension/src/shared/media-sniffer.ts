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
const URL_TOKEN_RE = /^(?:https?:\/\/|www\.)\S+$/i;
const GENERIC_MEDIA_TITLE_RE =
  /^(?:instagram(?:\s*[•|\-–—:]\s*.*)?|.*?\s+•\s+instagram(?:\s+photos\s+and\s+videos)?|(?:video|reel|post|story|photo)\s+by\s+.+|video|stream)$/i;

export function isInstagramHost(hostname: string): boolean {
  const host = hostname.toLowerCase();
  return host === "instagram.com" || host.endsWith(".instagram.com") || host === "instagr.am";
}

export function isInstagramCdnHost(hostname: string): boolean {
  const host = hostname.toLowerCase();
  return (
    host === "cdninstagram.com" ||
    host.endsWith(".cdninstagram.com") ||
    host === "fbcdn.net" ||
    host.endsWith(".fbcdn.net")
  );
}

interface InstagramMediaTarget {
  kind: "reel" | "p" | "tv" | "stories";
  id: string;
  user?: string;
}

export function parseInstagramMediaTarget(u: URL): InstagramMediaTarget | null {
  if (!isInstagramHost(u.hostname)) return null;
  const segs = u.pathname.split("/").filter(Boolean);
  if (segs.length < 2) return null;

  const first = segs[0].toLowerCase();
  if (first === "reel" && segs[1]) {
    return { kind: "reel", id: segs[1] };
  }
  if (first === "reels" && segs[1] && segs[1].toLowerCase() !== "audio") {
    return { kind: "reel", id: segs[1] };
  }
  if ((first === "p" || first === "tv") && segs[1]) {
    return { kind: first, id: segs[1] };
  }
  if (first === "stories" && segs.length >= 3 && segs[1] && segs[2]) {
    return { kind: "stories", user: segs[1], id: segs[2] };
  }
  if (segs.length >= 3 && segs[2]) {
    const second = segs[1].toLowerCase();
    if (second === "reel" || (second === "reels" && segs[2].toLowerCase() !== "audio")) {
      return { kind: "reel", id: segs[2] };
    }
    if (second === "p" || second === "tv") {
      return { kind: second, id: segs[2] };
    }
  }
  return null;
}

export function extractInstagramShortcode(rawUrl?: string | null): string | null {
  if (!rawUrl) return null;
  try {
    return parseInstagramMediaTarget(new URL(rawUrl.trim()))?.id ?? null;
  } catch {
    return null;
  }
}

export function isGenericMediaTitle(title?: string | null): boolean {
  const trimmed = (title ?? "").trim();
  if (!trimmed) return true;
  return GENERIC_MEDIA_TITLE_RE.test(trimmed);
}

/**
 * Formats a social video caption into a short, readable, Windows-safe title using
 * the first `maxWords` words (capped at `maxChars` code points on a word boundary).
 */
export function formatCaptionTitle(
  rawCaption?: string | null,
  maxWords = 7,
  maxChars = 60
): string | null {
  if (!rawCaption) return null;
  let tokens = rawCaption
    .trim()
    .split(/\s+/)
    .filter((tok) => tok.length > 0 && !URL_TOKEN_RE.test(tok));
  if (tokens.length === 0) return null;

  const hasNonHashtag = tokens.some((tok) => !tok.startsWith("#"));
  if (hasNonHashtag) {
    while (tokens.length > 1 && tokens[tokens.length - 1].startsWith("#")) {
      tokens.pop();
    }
  } else {
    tokens = tokens.map((tok) => tok.replace(/^#+/, "")).filter(Boolean);
  }
  if (tokens.length === 0) return null;

  const chosen: string[] = [];
  let currentLen = 0;
  for (const tok of tokens) {
    if (chosen.length >= maxWords) break;
    const tokLen = Array.from(tok).length;
    const nextLen = chosen.length === 0 ? tokLen : currentLen + 1 + tokLen;
    if (nextLen > maxChars) {
      if (chosen.length === 0) {
        chosen.push(Array.from(tok).slice(0, maxChars).join(""));
      }
      break;
    }
    chosen.push(tok);
    currentLen = nextLen;
  }

  const sanitized = chosen
    .join(" ")
    .replace(/[\u200E\u200F\u202A-\u202E\u2066-\u2069]/g, "")
    .replace(/[<>:"/\\|?*\x00-\x1F]/g, "_")
    .trim()
    .replace(/[. ]+$/, "");
  if (!sanitized || sanitized === "." || sanitized === ".." || /^[_.\s]+$/.test(sanitized)) {
    return null;
  }
  return sanitized;
}

function extractGoogleDriveFileId(u: URL): string | null {
  const host = u.hostname.toLowerCase();
  if (host !== "drive.google.com" && host !== "docs.google.com") return null;

  const segs = u.pathname.split("/").filter(Boolean);
  if (segs.length === 0) return null;

  let offset = 0;
  if (segs.length >= 2 && segs[0].toLowerCase() === "u" && /^\d+$/.test(segs[1])) {
    offset = 2;
  } else if (segs.length >= 2 && segs[0].toLowerCase() === "a" && segs[1].length > 0) {
    offset = 2;
  }

  const tail = segs.slice(offset);
  if (
    tail.length >= 3 &&
    tail[0].toLowerCase() === "file" &&
    tail[1].toLowerCase() === "d" &&
    /^[a-zA-Z0-9_-]{10,}$/.test(tail[2]) &&
    (tail.length === 3 || /^(?:view|preview|edit)$/i.test(tail[3]))
  ) {
    return tail[2];
  }

  if (host === "drive.google.com" && tail.length === 1 && tail[0].toLowerCase() === "open") {
    const id = (u.searchParams.get("id") ?? "").trim();
    if (/^[a-zA-Z0-9_-]{10,}$/.test(id)) return id;
  }

  return null;
}

/**
 * Returns `true` when `rawUrl` is a watch/media page on a known custom-MSE site
 * (YouTube, YouTube Music, SoundCloud, Bilibili, Vimeo, Twitch VOD/clip, Dailymotion, TikTok, Google Drive, etc.)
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
  if (parseInstagramMediaTarget(u) !== null) {
    return true;
  }
  if (extractGoogleDriveFileId(u) !== null) {
    return true;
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
    const igTarget = parseInstagramMediaTarget(u);
    if (igTarget) {
      if (igTarget.kind === "stories" && igTarget.user) {
        return `https://www.instagram.com/stories/${encodeURIComponent(igTarget.user)}/${encodeURIComponent(igTarget.id)}/`;
      }
      return `https://www.instagram.com/${igTarget.kind}/${encodeURIComponent(igTarget.id)}/`;
    }
    const gdriveId = extractGoogleDriveFileId(u);
    if (gdriveId) {
      const resourceKey = u.searchParams.get("resourcekey");
      const base = `https://drive.google.com/file/d/${encodeURIComponent(gdriveId)}/view`;
      return resourceKey ? `${base}?resourcekey=${encodeURIComponent(resourceKey)}` : base;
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
  let hasByteRangeParams = false;
  try {
    const u = new URL(rawUrl);
    if (u.protocol !== "http:" && u.protocol !== "https:") return null;
    pathname = u.pathname.toLowerCase();
    hostname = u.hostname.toLowerCase();
    search = u.search.toLowerCase();
    hasByteRangeParams = u.searchParams.has("bytestart") || u.searchParams.has("byteend");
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

  // Never snag Meta / Instagram MSE byte-range chunks (`bytestart=...&byteend=...`).
  if (hasByteRangeParams || search.includes("bytestart=") || search.includes("byteend=")) {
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
  contentLength?: number | null,
  pageUrl?: string | null
): MediaManifestSummary {
  const rawTitle = (pageTitle ?? "").trim();
  let title = !isGenericMediaTitle(rawTitle) ? rawTitle : "";
  if (!title) {
    const igShortcode =
      extractInstagramShortcode(pageUrl) ?? extractInstagramShortcode(manifestUrl);
    if (igShortcode) {
      title = `Instagram - ${igShortcode}`;
    } else {
      try {
        const seg = new URL(manifestUrl).pathname.split("/").filter(Boolean).pop() ?? "stream";
        const cleanedSeg = seg.replace(/\.(m3u8|mpd)$/i, "");
        title = isGenericMediaTitle(cleanedSeg) ? "stream" : cleanedSeg || "stream";
      } catch {
        title = "stream";
      }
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

/**
 * Builds a fallback `MediaManifestSummary` for an `extractor` watch page when `yt-dlp`
 * metadata probing is slow/unavailable or the desktop engine is closed, keeping the pill
 * visible and routing clicks through `SourceKind::YtDlp`.
 */
export function buildFallbackExtractorSummary(
  normalizedUrl: string,
  pageTitle?: string | null,
  pageUrl?: string | null,
  probing = false
): MediaManifestSummary & { probing?: boolean } {
  const rawTitle = (pageTitle ?? "").trim();
  let title = !isGenericMediaTitle(rawTitle) ? rawTitle : "";
  if (!title) {
    const igShortcode =
      extractInstagramShortcode(pageUrl) ?? extractInstagramShortcode(normalizedUrl);
    if (igShortcode) {
      title = `Instagram - ${igShortcode}`;
    } else {
      try {
        const u = new URL(normalizedUrl);
        title = u.hostname.replace(/^www\./i, "") + " video";
      } catch {
        title = "Video";
      }
    }
  }
  return {
    stream_key: normalizedUrl,
    stream_type: "extractor",
    manifest_url: normalizedUrl,
    title,
    duration_seconds: null,
    is_live: false,
    drm_protected: false,
    drm_system: null,
    aes_128_encrypted: false,
    video_variants: [
      {
        variant_id: "",
        width: 0,
        height: 0,
        fps: null,
        vcodec: "mp4",
        acodec: null,
        bandwidth_bps: 0,
        estimated_bytes: null,
      },
    ],
    audio_tracks: [],
    subtitle_tracks: [],
    ...(probing ? { probing: true } : {}),
  };
}

const MULTI_PART_PUBLIC_SUFFIXES = new Set([
  "co.uk",
  "org.uk",
  "ac.uk",
  "gov.uk",
  "com.au",
  "net.au",
  "org.au",
  "com.br",
  "co.jp",
  "co.in",
  "com.sg",
  "co.nz",
  "co.za",
  "com.mx",
  "com.tr",
  "com.cn",
  "com.tw",
  "com.hk",
  "co.kr",
]);

function isIpLiteral(host: string): boolean {
  if (host.includes(":")) return true; // IPv6
  return /^\d{1,3}(?:\.\d{1,3}){3}$/.test(host);
}

function registrableSite(hostname: string): string {
  const clean = hostname.toLowerCase().replace(/\.+$/, "");
  if (!clean || isIpLiteral(clean)) return clean;
  const parts = clean.split(".").filter(Boolean);
  if (parts.length <= 2) return clean;
  const lastTwo = `${parts[parts.length - 2]}.${parts[parts.length - 1]}`;
  if (MULTI_PART_PUBLIC_SUFFIXES.has(lastTwo) && parts.length >= 3) {
    return `${parts[parts.length - 3]}.${lastTwo}`;
  }
  return lastTwo;
}

export function isExplicitManifestMime(
  streamKind: MediaStreamKind,
  contentType: string | null | undefined
): boolean {
  const ct = (contentType ?? "").split(";")[0].trim().toLowerCase();
  if (!ct) return false;
  if (streamKind === "hls") return HLS_MIME_RE.test(ct);
  if (streamKind === "dash") return DASH_MIME_RE.test(ct);
  return false;
}

export function isSameSiteUrl(
  tabUrl: string | null | undefined,
  requestUrl: string
): boolean {
  if (!tabUrl) return false;
  try {
    const tabParsed = new URL(tabUrl);
    const reqParsed = new URL(requestUrl);
    if (tabParsed.protocol !== reqParsed.protocol) return false;
    const tabHost = tabParsed.hostname.toLowerCase().replace(/\.+$/, "");
    const reqHost = reqParsed.hostname.toLowerCase().replace(/\.+$/, "");
    if (!tabHost || !reqHost) return false;
    if (tabHost === reqHost) return true;
    if (isIpLiteral(tabHost) || isIpLiteral(reqHost)) return false;
    return registrableSite(tabHost) === registrableSite(reqHost);
  } catch {
    return false;
  }
}

export function shouldAutoProbeObservedMedia(opts: {
  streamKind: MediaStreamKind;
  statusCode: number;
  contentType?: string | null;
  requestUrl: string;
  tabUrl?: string | null;
}): boolean {
  if (opts.streamKind !== "hls" && opts.streamKind !== "dash") return false;
  if (opts.statusCode < 200 || opts.statusCode >= 300) return false;
  if (isExplicitManifestMime(opts.streamKind, opts.contentType)) {
    return true;
  }
  if (!isSameSiteUrl(opts.tabUrl, opts.requestUrl)) {
    return false;
  }
  const ct = (opts.contentType ?? "").split(";")[0].trim().toLowerCase();
  if (ct === "" || ct === "text/plain" || ct === "application/octet-stream") {
    return true;
  }
  if (opts.streamKind === "dash" && (ct === "application/xml" || ct === "text/xml")) {
    return true;
  }
  return false;
}

export function filterCookiesForMediaProbe<T extends { sameSite?: string }>(
  cookies: T[],
  tabUrl: string | null | undefined,
  requestUrl: string
): T[] {
  if (isSameSiteUrl(tabUrl, requestUrl)) {
    return cookies;
  }
  return cookies.filter((c) => c.sameSite === "no_restriction");
}
