import type { LinkRefreshWatcherInfo } from "@zing/protocol";
import {
  isExtractorWatchUrl,
  isInstagramCdnHost,
  normalizeExtractorWatchUrl,
} from "./media-sniffer";
import type { BypassModifier, ExtensionConfig, PageLinkItem } from "./types";

export const DEFAULT_INTERCEPT_EXTENSIONS: string[] = [
  "zip",
  "rar",
  "7z",
  "tar",
  "gz",
  "bz2",
  "xz",
  "exe",
  "msi",
  "msix",
  "iso",
  "img",
  "mp4",
  "mkv",
  "webm",
  "avi",
  "mov",
  "mp3",
  "flac",
  "wav",
  "aac",
  "pdf",
  "doc",
  "docx",
  "xls",
  "xlsx",
  "ppt",
  "pptx",
  "apk",
  "dmg",
  "deb",
  "rpm",
];

export const DEFAULT_EXTENSION_CONFIG: ExtensionConfig = {
  enabled: true,
  showMediaPill: true,
  captureTorrents: true,
  captureMagnets: true,
  bypassModifier: "alt",
  minFileSizeBytes: 0,
  interceptExtensions: [...DEFAULT_INTERCEPT_EXTENSIONS],
  bypassDomains: [],
};

export function isMagnetUri(raw: string): boolean {
  const trimmed = raw.trim();
  if (!/^magnet:\?/i.test(trimmed)) return false;
  try {
    const parsed = new URL(trimmed);
    return parsed.protocol === "magnet:" && /xt=urn:/i.test(parsed.search);
  } catch {
    return false;
  }
}

export function isTorrentCandidate(
  url: string,
  filename?: string | null,
  mimeType?: string | null
): boolean {
  if (isMagnetUri(url)) return true;
  const ext = extractUrlExtension(url, filename);
  if (ext === "torrent") return true;
  const mime = (mimeType ?? "").toLowerCase();
  return mime.includes("bittorrent");
}

export function normalizeDomain(raw: string): string {
  return raw
    .trim()
    .toLowerCase()
    .replace(/^https?:\/\//, "")
    .replace(/^\*\./, "")
    .split("/")[0]
    .split(":")[0];
}

export function parseExtensionList(raw: string): string[] {
  const seen = new Set<string>();
  const out: string[] = [];
  for (const part of raw.split(/[\s,;]+/)) {
    const clean = part.trim().toLowerCase().replace(/^\./, "");
    if (clean && /^[a-z0-9]{1,12}$/.test(clean) && !seen.has(clean)) {
      seen.add(clean);
      out.push(clean);
    }
  }
  return out;
}

export function extractUrlExtension(rawUrl: string, filename?: string | null): string {
  const pick = (name: string): string => {
    const clean = name.split("?")[0].split("#")[0];
    const base = clean.split("/").pop() ?? clean;
    const dot = base.lastIndexOf(".");
    if (dot <= 0 || dot >= base.length - 1) return "";
    const ext = base.slice(dot + 1).toLowerCase();
    return /^[a-z0-9]{1,10}$/.test(ext) ? ext : "";
  };

  if (filename) {
    const fromName = pick(filename);
    if (fromName) return fromName;
  }
  try {
    const u = new URL(rawUrl);
    return pick(decodeURIComponent(u.pathname));
  } catch {
    return pick(rawUrl);
  }
}

export function isHostBypassed(host: string | null, bypassDomains: string[]): boolean {
  if (!host) return false;
  const target = normalizeDomain(host);
  if (!target) return false;
  return bypassDomains.some((rule) => {
    const r = normalizeDomain(rule);
    return r.length > 0 && (target === r || target.endsWith(`.${r}`));
  });
}

/**
 * Removes all bypass domain rules matching `host` (exact or parent domain/suffix match)
 * so toggling site bypass off on a subdomain clears inherited parent rules too.
 */
export function removeBypassRulesForHost(bypassDomains: string[], host: string): string[] {
  const norm = normalizeDomain(host);
  if (!norm) return [...bypassDomains];
  return bypassDomains.filter((d) => !isHostBypassed(norm, [d]));
}

/**
 * Merges desktop-configured `bypass_domains` and `capture_extensions` into the effective
 * interception configuration without overwriting the user's local extension rules.
 */
export function mergeDesktopInterceptionConfig(
  local: ExtensionConfig,
  desktop: { bypass_domains?: string[]; capture_extensions?: string[] } | null | undefined
): ExtensionConfig {
  if (!desktop) return local;

  const bypassSet = new Set<string>();
  const mergedBypass: string[] = [];
  for (const raw of [...local.bypassDomains, ...(desktop.bypass_domains ?? [])]) {
    const norm = normalizeDomain(raw);
    if (norm && !bypassSet.has(norm)) {
      bypassSet.add(norm);
      mergedBypass.push(norm);
    }
  }

  let mergedExts = local.interceptExtensions;
  const desktopExts = (desktop.capture_extensions ?? [])
    .map((e) => e.trim().replace(/^\.+/, "").toLowerCase())
    .filter(Boolean);
  if (local.interceptExtensions.length > 0 && desktopExts.length > 0) {
    const extSet = new Set(local.interceptExtensions.map((e) => e.trim().replace(/^\.+/, "").toLowerCase()).filter(Boolean));
    for (const ext of desktopExts) {
      extSet.add(ext);
    }
    mergedExts = Array.from(extSet);
  }

  return {
    ...local,
    bypassDomains: mergedBypass,
    interceptExtensions: mergedExts,
  };
}

function normalizedOriginPath(raw: string | null | undefined): string | null {
  if (!raw) return null;
  try {
    const u = new URL(raw);
    return `${u.origin}${u.pathname.replace(/\/+$/, "")}`.toLowerCase();
  } catch {
    return null;
  }
}

function normalizedHost(raw: string | null | undefined): string | null {
  if (!raw) return null;
  try {
    return new URL(raw).hostname.trim().toLowerCase() || null;
  } catch {
    return null;
  }
}

const MULTI_LABEL_PUBLIC_SUFFIXES = new Set([
  "co.uk",
  "org.uk",
  "ac.uk",
  "gov.uk",
  "com.au",
  "net.au",
  "org.au",
  "co.jp",
  "ne.jp",
  "or.jp",
  "com.br",
  "com.cn",
  "com.mx",
  "co.nz",
  "co.in",
  "com.sg",
  "com.tw",
  "com.hk",
  "co.kr",
  "co.za",
  "com.tr",
  "com.ar",
  "com.pl",
  "com.ua",
  "com.my",
  "com.ph",
  "com.vn",
  "co.id",
  "com.pk",
  "com.sa",
  "com.eg",
  "com.ng",
]);

function registrableRoot(host: string): string {
  const parts = host.split(".").filter(Boolean);
  if (parts.length <= 2) return parts.join(".");
  const lastTwo = parts.slice(-2).join(".");
  if (MULTI_LABEL_PUBLIC_SUFFIXES.has(lastTwo) || parts[parts.length - 2].length <= 2) {
    return parts.slice(-3).join(".");
  }
  return lastTwo;
}

export function hostsShareSite(a: string | null, b: string | null): boolean {
  if (!a || !b) return false;
  if (a === b || a.endsWith(`.${b}`) || b.endsWith(`.${a}`)) return true;
  const partsA = a.split(".").filter(Boolean);
  const partsB = b.split(".").filter(Boolean);
  if (partsA.length >= 2 && partsB.length >= 2) {
    return registrableRoot(a) === registrableRoot(b);
  }
  return false;
}

/**
 * Checks whether an incoming browser download/request matches an armed expired-link
 * `LinkRefreshWatcher` from the Zing desktop engine.
 */
export function findMatchingRefreshWatcher(
  watchers: LinkRefreshWatcherInfo[],
  candidate: {
    url: string;
    tabUrl?: string | null;
    filename?: string | null;
    totalBytes?: number | null;
  }
): LinkRefreshWatcherInfo | null {
  const now = Date.now();
  const candTab = normalizedOriginPath(candidate.tabUrl);
  const candTabHost = normalizedHost(candidate.tabUrl);
  const candUrlHost = normalizedHost(candidate.url);
  const candExt = extractUrlExtension(candidate.url, candidate.filename);
  const candName = (candidate.filename ?? "").trim().toLowerCase();

  for (const w of watchers) {
    if (w.expires_at_ms > 0 && w.expires_at_ms < now) continue;
    if (
      w.total_bytes != null &&
      candidate.totalBytes != null &&
      candidate.totalBytes > 0 &&
      w.total_bytes !== candidate.totalBytes
    ) {
      continue;
    }

    const watcherTab = normalizedOriginPath(w.source_page_url);
    const watcherHost = normalizedHost(w.source_page_url);
    const watcherExt = extractUrlExtension("", w.filename);
    const watcherName = w.filename.trim().toLowerCase();

    const tabMatch = Boolean(candTab && watcherTab && candTab === watcherTab);
    const domainMatch =
      !watcherHost ||
      hostsShareSite(candTabHost, watcherHost) ||
      hostsShareSite(candUrlHost, watcherHost);
    const nameMatch = Boolean(candName && watcherName && candName === watcherName && domainMatch);
    const extMatch = Boolean(candExt && watcherExt && candExt === watcherExt);

    if (nameMatch || (tabMatch && (extMatch || !watcherExt))) {
      return w;
    }
  }
  return null;
}

export interface InterceptDecision {
  intercept: boolean;
  reason: string;
  matchedRefreshId?: string;
}

/**
 * Pure capture decision engine evaluating enabled toggle, bypass modifier key,
 * armed refresh watchers, per-site bypass domains, file size threshold, and extensions.
 */
export function shouldInterceptDownload(
  candidate: {
    url: string;
    tabUrl?: string | null;
    filename?: string | null;
    mimeType?: string | null;
    fileSize?: number | null;
  },
  config: ExtensionConfig,
  modifierHeld: boolean,
  watchers: LinkRefreshWatcherInfo[] = []
): InterceptDecision {
  // 1. Validate downloadable scheme
  let parsed: URL;
  try {
    parsed = new URL(candidate.url);
  } catch {
    return { intercept: false, reason: "invalid_url" };
  }
  if (!["http:", "https:", "ftp:", "ftps:"].includes(parsed.protocol)) {
    return { intercept: false, reason: "unsupported_scheme" };
  }

  // 2. Armed expired-link refresh watches take priority over normal bypass rules
  const matchedWatcher = findMatchingRefreshWatcher(watchers, {
    url: candidate.url,
    tabUrl: candidate.tabUrl,
    filename: candidate.filename,
    totalBytes: candidate.fileSize,
  });
  if (matchedWatcher) {
    return {
      intercept: true,
      reason: "matched_refresh_watcher",
      matchedRefreshId: matchedWatcher.download_id,
    };
  }

  // 3. Global capture toggle & temporary bypass modifier key (e.g., holding Alt)
  if (!config.enabled) {
    return { intercept: false, reason: "capture_disabled" };
  }
  if (modifierHeld && config.bypassModifier !== "none") {
    return { intercept: false, reason: "bypass_modifier_held" };
  }

  // 4. Per-site bypass (check both download host and originating tab host)
  let tabHost: string | null = null;
  if (candidate.tabUrl) {
    try {
      tabHost = new URL(candidate.tabUrl).hostname;
    } catch {}
  }
  if (
    isHostBypassed(parsed.hostname, config.bypassDomains) ||
    isHostBypassed(tabHost, config.bypassDomains)
  ) {
    return { intercept: false, reason: "site_bypassed" };
  }

  // 5. Dedicated BitTorrent .torrent file capture toggle (checked before minFileSizeBytes
  //    so small metadata files are still captured unless captureTorrents is false).
  const ext = extractUrlExtension(candidate.url, candidate.filename);
  const mime = (candidate.mimeType ?? "").toLowerCase();
  if (ext === "torrent" || mime.includes("bittorrent")) {
    if (!config.captureTorrents) {
      return { intercept: false, reason: "torrents_disabled" };
    }
    return {
      intercept: true,
      reason:
        ext === "torrent" ? "matched_ext:torrent" : "matched_mime:application/x-bittorrent",
    };
  }

  // 6. Minimum file size threshold (only when size is known & > 0)
  if (
    config.minFileSizeBytes > 0 &&
    candidate.fileSize != null &&
    candidate.fileSize > 0 &&
    candidate.fileSize < config.minFileSizeBytes
  ) {
    return { intercept: false, reason: "below_min_size" };
  }

  // 7. Intercepted extensions filter
  if (config.interceptExtensions.length === 0) {
    return { intercept: true, reason: "all_extensions" };
  }
  if (ext && config.interceptExtensions.includes(ext)) {
    return { intercept: true, reason: `matched_ext:${ext}` };
  }

  // Fallback: explicit binary attachment MIME even when URL lacks extension
  if (
    mime === "application/octet-stream" ||
    mime.startsWith("video/") ||
    mime.startsWith("audio/") ||
    mime === "application/zip" ||
    mime === "application/x-7z-compressed" ||
    mime === "application/x-rar-compressed"
  ) {
    return { intercept: true, reason: `matched_mime:${mime}` };
  }

  return { intercept: false, reason: "extension_not_listed" };
}

export function classifyExtension(ext: string): PageLinkItem["category"] {
  if (["zip", "rar", "7z", "tar", "gz", "bz2", "xz", "iso"].includes(ext)) return "archives";
  if (["mp4", "mkv", "webm", "avi", "mov", "m3u8", "mpd"].includes(ext)) return "video";
  if (["mp3", "flac", "wav", "aac", "ogg", "m4a"].includes(ext)) return "audio";
  if (["pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "epub"].includes(ext)) {
    return "documents";
  }
  if (["exe", "msi", "msix", "apk", "dmg", "deb", "rpm", "appimage"].includes(ext)) {
    return "programs";
  }
  return "other";
}

export function deduplicatePageLinks(
  rawLinks: Array<{ href: string; text?: string }>,
  baseUrl: string
): PageLinkItem[] {
  const seen = new Set<string>();
  const out: PageLinkItem[] = [];

  for (const entry of rawLinks) {
    let resolved: URL;
    try {
      resolved = new URL(entry.href, baseUrl);
    } catch {
      continue;
    }
    if (!["http:", "https:", "ftp:", "ftps:"].includes(resolved.protocol)) continue;
    resolved.hash = "";
    const normalized = resolved.toString();
    if (seen.has(normalized)) continue;
    seen.add(normalized);

    const pathPart = decodeURIComponent(resolved.pathname).split("/").pop() || resolved.hostname;
    const ext = extractUrlExtension(normalized, pathPart);
    out.push({
      url: normalized,
      filename: pathPart || "download",
      extension: ext,
      text: (entry.text ?? "").trim().slice(0, 80) || pathPart,
      category: classifyExtension(ext),
    });
  }

  return out;
}

export const OBSERVED_WEBREQUEST_TYPES = [
  "main_frame",
  "sub_frame",
  "xmlhttprequest",
  "media",
  "other",
] as const;

export interface GlobalModifierSnapshot {
  held: boolean;
  modifier: BypassModifier;
  updatedAt: number;
  windowId?: number;
}

export function resolveBypassModifierHeld(opts: {
  tabId?: number | null;
  windowId?: number | null;
  configuredModifier: BypassModifier;
  byTab: Map<number, { held: boolean; modifier: BypassModifier }>;
  lastGlobal: GlobalModifierSnapshot | null;
  nowMs?: number;
  graceMs?: number;
}): boolean {
  const {
    tabId,
    windowId,
    configuredModifier,
    byTab,
    lastGlobal,
    nowMs = Date.now(),
    graceMs = 1500,
  } = opts;
  if (configuredModifier === "none") return false;
  if (tabId != null && byTab.has(tabId)) {
    const entry = byTab.get(tabId);
    return Boolean(entry?.held && entry.modifier === configuredModifier);
  }
  if (!lastGlobal || lastGlobal.modifier !== configuredModifier) return false;
  if (windowId != null && lastGlobal.windowId != null && windowId !== lastGlobal.windowId) {
    return false;
  }
  return lastGlobal.held || nowMs - lastGlobal.updatedAt <= graceMs;
}

export function shouldPersistTabMedia(
  tabId: number,
  normalTabIds: ReadonlySet<number>,
  incognitoTabIds: ReadonlySet<number>
): boolean {
  return normalTabIds.has(tabId) && !incognitoTabIds.has(tabId);
}

export function shouldSyncRefreshWatchersOnCandidate(opts: {
  isEphemeral: boolean;
  lastWatchersSyncMs: number;
  nowMs: number;
  ttlMs: number;
  desktopOffline: boolean;
}): boolean {
  if (opts.isEphemeral || opts.desktopOffline) return false;
  return opts.nowMs - opts.lastWatchersSyncMs > opts.ttlMs;
}

export function isAllowedIncognitoMediaRehydration(
  requestedUrl: string,
  tabUrl: string | undefined | null
): boolean {
  if (!tabUrl) return false;
  let req: URL;
  let tab: URL;
  try {
    req = new URL(requestedUrl);
    tab = new URL(tabUrl);
  } catch {
    return false;
  }
  if (
    (req.protocol !== "http:" && req.protocol !== "https:") ||
    (tab.protocol !== "http:" && tab.protocol !== "https:")
  ) {
    return false;
  }
  if (
    isExtractorWatchUrl(tabUrl) &&
    normalizeExtractorWatchUrl(requestedUrl) === normalizeExtractorWatchUrl(tabUrl)
  ) {
    return true;
  }
  if (req.origin === tab.origin) {
    return true;
  }
  if (isInstagramCdnHost(req.hostname)) {
    return true;
  }
  return /\.(m3u8|mpd|mp4|webm|m4a|mp3|mov|mkv)(?:$|\?)/i.test(req.pathname);
}

export function groupUrlsByOrigin(urls: string[]): Map<string, string[]> {
  const byOrigin = new Map<string, string[]>();
  for (const raw of urls) {
    try {
      const origin = new URL(raw).origin;
      const list = byOrigin.get(origin);
      if (list) list.push(raw);
      else byOrigin.set(origin, [raw]);
    } catch {
      // Ignore malformed URLs
    }
  }
  return byOrigin;
}

export function shouldFailClosedCookieQuery(opts: {
  isFirefox: boolean;
  isIncognito: boolean;
  tab?: { incognito?: boolean; cookieStoreId?: string } | null;
  storeId?: string;
}): boolean {
  if ((opts.isIncognito || Boolean(opts.tab?.incognito)) && !opts.storeId) {
    return true;
  }
  if (opts.isFirefox && !opts.tab && !opts.storeId) {
    return true;
  }
  return false;
}
