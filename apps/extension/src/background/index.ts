import browser, {
  type Cookies,
  type Downloads,
  type Runtime,
  type Tabs,
  type WebRequest,
} from "webextension-polyfill";
import type {
  AddDownloadParams,
  CookieSpec,
  ExtInterceptParams,
  LinkRefreshWatcherInfo,
  MediaManifestSummary,
} from "@zing/protocol";
import {
  buildFallbackExtractorSummary,
  buildFallbackManifestSummary,
  classifyMediaRequest,
  inferProgressiveExtension,
  isExtractorWatchUrl,
  isGenericMediaTitle,
  isInstagramCdnHost,
  isInstagramHost,
  normalizeExtractorWatchUrl,
  parseContentRangeTotalBytes,
} from "../shared/media-sniffer";
import { nativeHost, NativeHostError } from "../shared/native";
import {
  DEFAULT_EXTENSION_CONFIG,
  isHostBypassed,
  isMagnetUri,
  isTorrentCandidate,
  normalizeDomain,
  shouldInterceptDownload,
} from "../shared/rules";
import type {
  BypassModifier,
  DesktopConnectionState,
  ExtensionConfig,
  ExtensionMediaSummary,
  ExtensionMessage,
  PageLinkItem,
  PopupState,
} from "../shared/types";

const CONFIG_STORAGE_KEY = "zing.ext.config";
const HEADER_CACHE_MAX = 256;
const IS_FIREFOX =
  typeof navigator !== "undefined" && /firefox/i.test(navigator.userAgent);

interface CachedRequestHeaders {
  headers: Record<string, string>;
  tabId: number;
  incognito: boolean | null;
  capturedAt: number;
}

interface DownloadCandidateLike {
  id: number;
  url: string;
  finalUrl?: string;
  filename?: string;
  mime?: string;
  totalBytes?: number;
  referrer?: string;
  incognito?: boolean;
}

let cachedConfig: ExtensionConfig = { ...DEFAULT_EXTENSION_CONFIG };
let configLoaded = false;
let activeRefreshWatchers: LinkRefreshWatcherInfo[] = [];
const recentHeaders = new Map<string, CachedRequestHeaders>();
const HEADER_CACHE_TTL_MS = 60_000;
const MAX_STREAMS_PER_TAB = 24;
const APPEARANCE_CACHE_TTL_MS = 5 * 60_000;
const DESKTOP_OFFLINE_COOLDOWN_MS = 20_000;
const WATCHER_BG_REFRESH_TTL_MS = 30_000;
const TAB_MEDIA_SESSION_KEY = "zing.ext.tab_media";
const EXT_STATE_SESSION_KEY = "zing.ext.session_state";
const modifierHeldByTab = new Map<number, { held: boolean; modifier: BypassModifier }>();
const processedDownloadIds = new Set<number>();
const mediaStreamsByTab = new Map<number, Map<string, ExtensionMediaSummary>>();
const incognitoTabIds = new Set<number>();
const normalTabIds = new Set<number>();
const mediaMimeByUrl = new Map<string, { mime: string; tabId: number }>();
const inFlightMediaKeys = new Set<string>();
const activeExtractorTargetByTab = new Map<number, string>();
const igProbeTimersByTab = new Map<number, ReturnType<typeof setTimeout>>();
const captionHintsByTabUrl = new Map<string, string>();
const INSTAGRAM_PROBE_DEBOUNCE_MS = 450;
let mediaSessionHydrated = false;
let extSessionHydrated = false;
let cachedDesktopTheme = "system";
let cachedDesktopAccent = "#71717A";
let lastAppearanceRefreshMs = 0;
let lastWatchersSyncMs = 0;
let desktopOfflineUntil = 0;
let persistSessionTimer: ReturnType<typeof setTimeout> | null = null;

interface PersistedExtensionSessionState {
  cachedDesktopTheme?: string;
  cachedDesktopAccent?: string;
  lastAppearanceRefreshMs?: number;
  activeRefreshWatchers?: LinkRefreshWatcherInfo[];
  desktopOfflineUntil?: number;
}

async function hydrateExtensionSessionState(): Promise<void> {
  if (extSessionHydrated) return;
  extSessionHydrated = true;
  const session = getSessionStorage();
  if (!session) return;
  try {
    const data = await session.get(EXT_STATE_SESSION_KEY);
    const raw = data?.[EXT_STATE_SESSION_KEY] as PersistedExtensionSessionState | undefined;
    if (!raw || typeof raw !== "object") return;
    if (typeof raw.cachedDesktopTheme === "string" && raw.cachedDesktopTheme) {
      cachedDesktopTheme = raw.cachedDesktopTheme;
    }
    if (typeof raw.cachedDesktopAccent === "string" && raw.cachedDesktopAccent) {
      cachedDesktopAccent = raw.cachedDesktopAccent;
    }
    if (typeof raw.lastAppearanceRefreshMs === "number") {
      lastAppearanceRefreshMs = raw.lastAppearanceRefreshMs;
    }
    if (typeof raw.desktopOfflineUntil === "number") {
      desktopOfflineUntil = raw.desktopOfflineUntil;
    }
    if (Array.isArray(raw.activeRefreshWatchers)) {
      const now = Date.now();
      activeRefreshWatchers = raw.activeRefreshWatchers.filter(
        (w) => w && (w.expires_at_ms <= 0 || w.expires_at_ms > now)
      );
    }
  } catch {
    // Ignore session storage errors in restricted contexts
  }
}

function persistExtensionSessionState(): void {
  const session = getSessionStorage();
  if (!session) return;
  const payload: PersistedExtensionSessionState = {
    cachedDesktopTheme,
    cachedDesktopAccent,
    lastAppearanceRefreshMs,
    activeRefreshWatchers,
    desktopOfflineUntil,
  };
  void session.set({ [EXT_STATE_SESSION_KEY]: payload }).catch(() => {});
}

function isDesktopOfflineCooldownActive(): boolean {
  return Date.now() < desktopOfflineUntil;
}

function markDesktopOfflineCooldown(): void {
  desktopOfflineUntil = Date.now() + DESKTOP_OFFLINE_COOLDOWN_MS;
  persistExtensionSessionState();
}

function clearDesktopOfflineCooldown(): void {
  if (desktopOfflineUntil !== 0) {
    desktopOfflineUntil = 0;
    persistExtensionSessionState();
  }
}

nativeHost.setStatusHooks({
  onReachable: clearDesktopOfflineCooldown,
  onDesktopClosed: markDesktopOfflineCooldown,
});

function updateTabIncognitoCache(tab?: Tabs.Tab | null): void {
  if (!tab || tab.id == null || tab.id < 0) return;
  if (tab.incognito) {
    incognitoTabIds.add(tab.id);
    normalTabIds.delete(tab.id);
  } else {
    normalTabIds.add(tab.id);
    incognitoTabIds.delete(tab.id);
  }
}

interface SessionStorageLike {
  get(key: string): Promise<Record<string, unknown>>;
  set(items: Record<string, unknown>): Promise<void>;
}

function getSessionStorage(): SessionStorageLike | null {
  const storage = browser.storage as unknown as { session?: SessionStorageLike };
  return storage?.session ?? null;
}

async function hydrateTabMediaStreams(): Promise<void> {
  if (mediaSessionHydrated) return;
  mediaSessionHydrated = true;
  const session = getSessionStorage();
  if (!session) return;
  try {
    const data = await session.get(TAB_MEDIA_SESSION_KEY);
    const raw = data?.[TAB_MEDIA_SESSION_KEY] as
      | Record<string, Array<[string, MediaManifestSummary]>>
      | undefined;
    if (!raw || typeof raw !== "object") return;
    for (const [tabIdStr, entries] of Object.entries(raw)) {
      const tabId = Number.parseInt(tabIdStr, 10);
      if (!Number.isFinite(tabId) || !Array.isArray(entries)) continue;
      let tabMap = mediaStreamsByTab.get(tabId);
      if (!tabMap) {
        tabMap = new Map<string, MediaManifestSummary>();
        mediaStreamsByTab.set(tabId, tabMap);
      }
      for (const [url, summary] of entries) {
        if (!tabMap.has(url)) tabMap.set(url, summary);
      }
    }
  } catch {
    // Ignore session storage errors in restricted contexts
  }
}

let persistSessionResolvers: Array<() => void> = [];

function persistTabMediaStreams(): Promise<void> {
  if (persistSessionTimer !== null) {
    clearTimeout(persistSessionTimer);
  }
  return new Promise((resolve) => {
    persistSessionResolvers.push(resolve);
    persistSessionTimer = setTimeout(() => {
      persistSessionTimer = null;
      const waiters = persistSessionResolvers;
      persistSessionResolvers = [];
      const flush = () => {
        for (const done of waiters) done();
      };
      const session = getSessionStorage();
      if (!session) {
        flush();
        return;
      }
      const serialized: Record<string, Array<[string, ExtensionMediaSummary]>> = {};
      for (const [tabId, map] of mediaStreamsByTab.entries()) {
        // Never persist Incognito / Private Window media URLs or titles into browser.storage.session.
        if (incognitoTabIds.has(tabId)) continue;
        if (map.size > 0) {
          serialized[String(tabId)] = Array.from(map.entries()).map(([k, v]) => {
            if (!v.probing) return [k, v];
            const { probing: _ignored, ...rest } = v;
            return [k, rest];
          });
        }
      }
      session
        .set({ [TAB_MEDIA_SESSION_KEY]: serialized })
        .catch(() => {})
        .finally(flush);
    }, 350);
  });
}

function addStreamToTabMap(
  tabMap: Map<string, ExtensionMediaSummary>,
  url: string,
  summary: ExtensionMediaSummary
) {
  tabMap.set(url, summary);
  while (tabMap.size > MAX_STREAMS_PER_TAB) {
    const oldest = tabMap.keys().next().value;
    if (oldest) tabMap.delete(oldest);
    else break;
  }
}

async function refreshDesktopAppearanceCache(): Promise<void> {
  await hydrateExtensionSessionState();
  if (isDesktopOfflineCooldownActive()) return;
  const now = Date.now();
  if (now - lastAppearanceRefreshMs < APPEARANCE_CACHE_TTL_MS) return;
  lastAppearanceRefreshMs = now;
  try {
    const status = await nativeHost.getStatus();
    if (status?.theme) cachedDesktopTheme = status.theme;
    if (status?.accent_hex) cachedDesktopAccent = status.accent_hex;
    persistExtensionSessionState();
  } catch {
    // Keep last known theme/accent
  }
}

async function showActionErrorBadge(tabId: number | undefined, reason: string): Promise<void> {
  try {
    const actionApi =
      browser.action ??
      (browser as unknown as { browserAction?: typeof browser.action }).browserAction;
    if (!actionApi) return;
    await actionApi.setBadgeText({ text: "!", tabId });
    await actionApi.setBadgeBackgroundColor({ color: "#EF4444", tabId });
    await actionApi.setTitle({ title: `Zing: ${reason}`, tabId });
    setTimeout(() => {
      void (async () => {
        try {
          if (tabId != null && tabId >= 0) {
            await updateTabBadge(tabId);
          } else {
            await actionApi.setBadgeText({ text: "" });
          }
          await actionApi.setTitle({ title: "Zing Download Manager", tabId });
        } catch {}
      })();
    }, 4000);
  } catch {
    // Ignore action badge errors
  }
}

async function updateTabBadge(tabId: number) {
  if (tabId < 0) return;
  const count = mediaStreamsByTab.get(tabId)?.size ?? 0;
  try {
    const actionApi = browser.action ?? (browser as unknown as { browserAction?: typeof browser.action }).browserAction;
    if (!actionApi) return;
    await actionApi.setBadgeText({ text: count > 0 ? String(count) : "", tabId });
    if (count > 0) {
      await actionApi.setBadgeBackgroundColor({ color: cachedDesktopAccent || "#71717A", tabId });
    }
  } catch {
    // Tab may have closed
  }
}

async function notifyTabMediaStreams(tabId: number) {
  if (tabId < 0) return;
  const config = await loadConfig();
  const streams = config.showMediaPill
    ? Array.from(mediaStreamsByTab.get(tabId)?.values() ?? [])
    : [];
  try {
    await browser.tabs.sendMessage(tabId, {
      type: "media_streams_updated",
      streams,
      accentHex: cachedDesktopAccent,
      theme: cachedDesktopTheme,
    } satisfies ExtensionMessage);
  } catch {
    // Content script may not be injected on special pages
  }
}

async function handleObservedMediaResponse(
  details: WebRequest.OnHeadersReceivedDetailsType
) {
  if (details.tabId < 0) return;
  if (details.statusCode < 200 || details.statusCode >= 400) return;

  let contentType: string | null = null;
  let contentLength: number | null = null;
  let contentRange: string | null = null;
  for (const h of details.responseHeaders ?? []) {
    const lower = h.name.toLowerCase();
    if (lower === "content-type" && h.value) contentType = h.value;
    if (lower === "content-range" && h.value) contentRange = h.value;
    if (lower === "content-length" && h.value) {
      const parsed = Number.parseInt(h.value, 10);
      if (Number.isFinite(parsed) && parsed > 0) contentLength = parsed;
    }
  }

  const streamKind = classifyMediaRequest(details.url, contentType, details.type);
  if (!streamKind) return;

  // For HTTP 206 Partial Content media probes, prefer the full entity length from Content-Range.
  const effectiveLength =
    details.statusCode === 206
      ? (parseContentRangeTotalBytes(contentRange) ?? contentLength)
      : contentLength;

  // Ignore tiny progressive probes (< 64 KB) ONLY when full entity size is known (not an unknown 206 chunk).
  if (
    streamKind === "progressive" &&
    effectiveLength !== null &&
    effectiveLength < 64 * 1024 &&
    !(details.statusCode === 206 && parseContentRangeTotalBytes(contentRange) === null)
  ) {
    return;
  }

  // Deduplicate synchronously BEFORE any await to prevent concurrent duplicate native RPCs.
  const flightKey = `${details.tabId}:${details.url}`;
  if (inFlightMediaKeys.has(flightKey)) return;
  inFlightMediaKeys.add(flightKey);

  try {
    await hydrateTabMediaStreams();
    let tabMap = mediaStreamsByTab.get(details.tabId);
    if (!tabMap) {
      tabMap = new Map<string, MediaManifestSummary>();
      mediaStreamsByTab.set(details.tabId, tabMap);
    }
    if (tabMap.has(details.url)) return;
    if (
      streamKind === "progressive" &&
      Array.from(tabMap.values()).some((s) => s.stream_type === "extractor")
    ) {
      return;
    }

    if (contentType) {
      mediaMimeByUrl.set(details.url, { mime: contentType, tabId: details.tabId });
      if (mediaMimeByUrl.size > HEADER_CACHE_MAX) {
        const oldest = mediaMimeByUrl.keys().next().value;
        if (oldest) mediaMimeByUrl.delete(oldest);
      }
    }

    let tab: Tabs.Tab | null = null;
    try {
      tab = await browser.tabs.get(details.tabId);
      updateTabIncognitoCache(tab);
    } catch {
      return;
    }

    const config = await loadConfig();
    if (!config.enabled) return;
    let host: string | null = null;
    if (tab.url) {
      try {
        host = new URL(tab.url).hostname;
      } catch {}
    }
    if (isHostBypassed(host, config.bypassDomains)) return;

    await hydrateExtensionSessionState();
    const headerEntry = getTabRequestHeaders(details.tabId, details.url);
    const cookies = await collectCookiesWithTabFallback(details.url, tab);

    let summary: ExtensionMediaSummary;
    if ((streamKind === "hls" || streamKind === "dash") && !isDesktopOfflineCooldownActive()) {
      const probingSummary: ExtensionMediaSummary = {
        ...buildFallbackManifestSummary(
          details.url,
          streamKind,
          tab.title,
          effectiveLength,
          tab.url
        ),
        probing: true,
      };
      if (tab.incognito) {
        incognitoTabIds.add(details.tabId);
      }
      addStreamToTabMap(tabMap, details.url, probingSummary);
      await updateTabBadge(details.tabId);
      await notifyTabMediaStreams(details.tabId);
      try {
        summary = await nativeHost.reportMediaStream({
          tab_id: details.tabId,
          tab_url: tab.url ?? null,
          page_title: tab.title ?? null,
          manifest_url: details.url,
          stream_type: streamKind,
          mime_type: contentType,
          content_length: effectiveLength,
          headers: headerEntry?.headers ?? {},
          cookies,
          ephemeral_session: Boolean(tab.incognito),
        });
      } catch {
        summary = buildFallbackManifestSummary(
          details.url,
          streamKind,
          tab.title,
          effectiveLength,
          tab.url
        );
      }
    } else {
      summary = buildFallbackManifestSummary(
        details.url,
        streamKind,
        tab.title,
        effectiveLength,
        tab.url
      );
    }

    if (tab.incognito) {
      incognitoTabIds.add(details.tabId);
    }
    addStreamToTabMap(tabMap, details.url, summary);
    void persistTabMediaStreams();
    void refreshDesktopAppearanceCache();
    await updateTabBadge(details.tabId);
    await notifyTabMediaStreams(details.tabId);
  } finally {
    inFlightMediaKeys.delete(flightKey);
  }
}

const OBSERVED_WEBREQUEST_TYPES: WebRequest.ResourceType[] = [
  "main_frame",
  "sub_frame",
  "xmlhttprequest",
  "media",
  "other",
];

if (browser.webRequest?.onHeadersReceived) {
  browser.webRequest.onHeadersReceived.addListener(
    (details) => {
      void handleObservedMediaResponse(details);
    },
    { urls: ["http://*/*", "https://*/*"], types: OBSERVED_WEBREQUEST_TYPES },
    ["responseHeaders"]
  );
}

function isInstagramPostUrl(rawUrl: string): boolean {
  try {
    const u = new URL(rawUrl);
    return isInstagramHost(u.hostname) && /^\/(?:[^/]+\/)?p\//i.test(u.pathname);
  } catch {
    return false;
  }
}

function isInstagramWatchUrl(rawUrl: string): boolean {
  try {
    return isInstagramHost(new URL(rawUrl).hostname) && isExtractorWatchUrl(rawUrl);
  } catch {
    return false;
  }
}

function isFallbackInstagramTitle(title?: string | null): boolean {
  const t = (title ?? "").trim();
  return isGenericMediaTitle(t) || /^Instagram - [A-Za-z0-9_-]+$/i.test(t);
}

function recordCaptionHint(tabId: number, normalizedUrl: string, titleHint?: string | null): string | null {
  const clean = titleHint && !isGenericMediaTitle(titleHint) ? titleHint.trim() : null;
  const key = `${tabId}:${normalizedUrl}`;
  if (clean) {
    captionHintsByTabUrl.set(key, clean);
    return clean;
  }
  return captionHintsByTabUrl.get(key) ?? null;
}

async function seedOptimisticExtractorStream(
  tabId: number,
  rawUrl: string,
  titleHint?: string | null,
  hasVideo?: boolean
): Promise<boolean> {
  if (tabId < 0 || !isExtractorWatchUrl(rawUrl)) return false;
  // On Instagram /p/ posts (which may be photos), wait for an observed <video> or yt-dlp result.
  if (isInstagramPostUrl(rawUrl) && hasVideo !== true) return false;

  const normalizedUrl = normalizeExtractorWatchUrl(rawUrl);
  const cleanHint = recordCaptionHint(tabId, normalizedUrl, titleHint);
  await hydrateTabMediaStreams();
  const config = await loadConfig();
  if (!config.enabled) return false;
  try {
    if (isHostBypassed(new URL(rawUrl).hostname, config.bypassDomains)) return false;
  } catch {
    return false;
  }

  let tabMap = mediaStreamsByTab.get(tabId);
  if (!tabMap) {
    tabMap = new Map<string, ExtensionMediaSummary>();
    mediaStreamsByTab.set(tabId, tabMap);
  }
  const existing = tabMap.get(normalizedUrl);
  if (existing) {
    if (cleanHint && isFallbackInstagramTitle(existing.title) && existing.title !== cleanHint) {
      existing.title = cleanHint;
      void persistTabMediaStreams();
      await notifyTabMediaStreams(tabId);
    }
    return true;
  }

  const optimistic = buildFallbackExtractorSummary(normalizedUrl, cleanHint, rawUrl, true);
  addStreamToTabMap(tabMap, normalizedUrl, optimistic);
  await updateTabBadge(tabId);
  await notifyTabMediaStreams(tabId);
  return true;
}

function scheduleInstagramExtractorProbe(
  tabId: number,
  rawUrl: string,
  titleHint?: string | null,
  hasVideo?: boolean
) {
  const existingTimer = igProbeTimersByTab.get(tabId);
  if (existingTimer !== undefined) {
    clearTimeout(existingTimer);
    igProbeTimersByTab.delete(tabId);
  }
  const normalizedUrl = normalizeExtractorWatchUrl(rawUrl);
  const timer = setTimeout(() => {
    igProbeTimersByTab.delete(tabId);
    if (activeExtractorTargetByTab.get(tabId) !== normalizedUrl) return;
    const latestHint = captionHintsByTabUrl.get(`${tabId}:${normalizedUrl}`) ?? titleHint ?? null;
    void probeExtractorWatchPage(tabId, rawUrl, latestHint, hasVideo);
  }, INSTAGRAM_PROBE_DEBOUNCE_MS);
  igProbeTimersByTab.set(tabId, timer);
}

async function triggerExtractorWatchDetection(
  tabId: number,
  rawUrl: string,
  titleHint?: string | null,
  hasVideo?: boolean
) {
  await seedOptimisticExtractorStream(tabId, rawUrl, titleHint, hasVideo);
  if (isInstagramWatchUrl(rawUrl)) {
    scheduleInstagramExtractorProbe(tabId, rawUrl, titleHint, hasVideo);
  } else {
    void probeExtractorWatchPage(tabId, rawUrl, titleHint, hasVideo);
  }
}

async function probeExtractorWatchPage(
  tabId: number,
  rawUrl: string,
  titleHint?: string | null,
  hasVideo?: boolean
) {
  if (tabId < 0 || !isExtractorWatchUrl(rawUrl)) return;
  const normalizedUrl = normalizeExtractorWatchUrl(rawUrl);
  activeExtractorTargetByTab.set(tabId, normalizedUrl);
  const seededHint = recordCaptionHint(tabId, normalizedUrl, titleHint);

  const flightKey = `${tabId}:extractor:${normalizedUrl}`;
  if (inFlightMediaKeys.has(flightKey)) return;
  inFlightMediaKeys.add(flightKey);

  try {
    await Promise.all([hydrateTabMediaStreams(), hydrateExtensionSessionState()]);
    let tabMap = mediaStreamsByTab.get(tabId);
    const existingEntry = tabMap?.get(normalizedUrl);
    if (
      existingEntry &&
      !existingEntry.probing &&
      !(existingEntry.video_variants.length === 1 && existingEntry.video_variants[0]?.variant_id === "")
    ) {
      if (seededHint && isFallbackInstagramTitle(existingEntry.title)) {
        existingEntry.title = seededHint;
        void persistTabMediaStreams();
      }
      await notifyTabMediaStreams(tabId);
      return;
    }

    let tab: Tabs.Tab | null = null;
    try {
      tab = await browser.tabs.get(tabId);
      updateTabIncognitoCache(tab);
    } catch {
      return;
    }

    const config = await loadConfig();
    if (!config.enabled) return;

    let host: string | null = null;
    try {
      host = new URL(rawUrl).hostname;
    } catch {}
    if (isHostBypassed(host, config.bypassDomains)) return;

    const cookies = await collectCookiesForUrl(rawUrl, tab);
    const headers: Record<string, string> = {
      Referer: rawUrl,
      "User-Agent": navigator.userAgent,
    };
    const rawPageTitle = seededHint ?? tab.title ?? null;
    const effectiveTitleHint =
      rawPageTitle && !isGenericMediaTitle(rawPageTitle) ? rawPageTitle : null;

    let summary: ExtensionMediaSummary;
    try {
      summary = await nativeHost.reportMediaStream({
        tab_id: tabId,
        tab_url: rawUrl,
        page_title: effectiveTitleHint,
        manifest_url: normalizedUrl,
        stream_type: "extractor",
        mime_type: null,
        content_length: null,
        headers,
        cookies,
        ephemeral_session: Boolean(tab.incognito),
      });
    } catch (err) {
      const errMsg = err instanceof Error ? err.message : String(err);
      if (
        /there is no video|no video formats|no video in this post/i.test(errMsg) ||
        (isInstagramPostUrl(rawUrl) && hasVideo === false)
      ) {
        const currentMap = mediaStreamsByTab.get(tabId);
        if (currentMap?.delete(normalizedUrl)) {
          await updateTabBadge(tabId);
          await notifyTabMediaStreams(tabId);
        }
        return;
      }
      const latestHint =
        captionHintsByTabUrl.get(`${tabId}:${normalizedUrl}`) ?? effectiveTitleHint;
      summary = buildFallbackExtractorSummary(normalizedUrl, latestHint, rawUrl, false);
    }

    // Prefer a late-arrived DOM caption hint over a generic/shortcode fallback title.
    const latestHintAfterProbe =
      captionHintsByTabUrl.get(`${tabId}:${normalizedUrl}`) ?? effectiveTitleHint;
    if (latestHintAfterProbe && isFallbackInstagramTitle(summary.title)) {
      summary = { ...summary, title: latestHintAfterProbe };
    }

    // Guard against stale results if the user navigated or scrolled to a different video while yt-dlp probed.
    try {
      const latestTab = await browser.tabs.get(tabId);
      const expectedTarget = activeExtractorTargetByTab.get(tabId);
      if (expectedTarget && expectedTarget !== normalizedUrl) {
        return;
      }
      if (
        latestTab.url &&
        isExtractorWatchUrl(latestTab.url) &&
        normalizeExtractorWatchUrl(latestTab.url) !== normalizedUrl
      ) {
        return;
      }
    } catch {
      return;
    }

    tabMap = mediaStreamsByTab.get(tabId);
    if (!tabMap) {
      tabMap = new Map<string, MediaManifestSummary>();
      mediaStreamsByTab.set(tabId, tabMap);
    }
    // Suppress/prune raw CDN progressive noise once an extractor stream is resolved for this tab.
    for (const [k, existing] of tabMap.entries()) {
      if (existing.stream_type === "progressive") {
        tabMap.delete(k);
      }
    }
    if (tab.incognito) {
      incognitoTabIds.add(tabId);
    }
    addStreamToTabMap(tabMap, normalizedUrl, summary);
    void persistTabMediaStreams();
    void refreshDesktopAppearanceCache();
    await updateTabBadge(tabId);
    await notifyTabMediaStreams(tabId);
  } catch {
    // Ignore unexpected browser tab/storage errors cleanly
  } finally {
    inFlightMediaKeys.delete(flightKey);
  }
}

function purgeTabTransientCaches(tabId: number) {
  const igTimer = igProbeTimersByTab.get(tabId);
  if (igTimer !== undefined) {
    clearTimeout(igTimer);
    igProbeTimersByTab.delete(tabId);
  }
  const prefix = `${tabId}:`;
  for (const k of captionHintsByTabUrl.keys()) {
    if (k.startsWith(prefix)) captionHintsByTabUrl.delete(k);
  }
  for (const [url, entry] of recentHeaders.entries()) {
    if (entry.tabId === tabId) recentHeaders.delete(url);
  }
  for (const [url, entry] of mediaMimeByUrl.entries()) {
    if (entry.tabId === tabId) mediaMimeByUrl.delete(url);
  }
}

browser.tabs.onCreated.addListener((tab) => {
  updateTabIncognitoCache(tab);
});

browser.tabs.onRemoved.addListener((tabId) => {
  void (async () => {
    await hydrateTabMediaStreams();
    mediaStreamsByTab.delete(tabId);
    activeExtractorTargetByTab.delete(tabId);
    incognitoTabIds.delete(tabId);
    normalTabIds.delete(tabId);
    modifierHeldByTab.delete(tabId);
    purgeTabTransientCaches(tabId);
    await persistTabMediaStreams();
  })();
});

browser.tabs.onUpdated.addListener((tabId, changeInfo, tab) => {
  updateTabIncognitoCache(tab);
  if (changeInfo.url) {
    const nextUrl = changeInfo.url;
    const normNext = normalizeExtractorWatchUrl(nextUrl);
    if (isExtractorWatchUrl(nextUrl)) {
      activeExtractorTargetByTab.set(tabId, normNext);
    } else {
      activeExtractorTargetByTab.delete(tabId);
    }
    void (async () => {
      await hydrateTabMediaStreams();
      const existing = mediaStreamsByTab.get(tabId);
      const isExtractor = isExtractorWatchUrl(nextUrl);
      if (!existing?.has(normNext)) {
        mediaStreamsByTab.delete(tabId);
        if (!isExtractor) {
          await persistTabMediaStreams();
          await updateTabBadge(tabId);
          await notifyTabMediaStreams(tabId);
        }
      } else {
        await notifyTabMediaStreams(tabId);
      }
      if (isExtractor) {
        const titleHint =
          tab?.title && !isGenericMediaTitle(tab.title) ? tab.title : null;
        await triggerExtractorWatchDetection(tabId, nextUrl, titleHint);
      }
    })();
  } else if (changeInfo.status === "complete" && tab?.url && isExtractorWatchUrl(tab.url)) {
    const tabUrl = tab.url;
    const normUrl = normalizeExtractorWatchUrl(tabUrl);
    void (async () => {
      await hydrateTabMediaStreams();
      if (!mediaStreamsByTab.get(tabId)?.has(normUrl)) {
        const titleHint =
          tab.title && !isGenericMediaTitle(tab.title) ? tab.title : null;
        await triggerExtractorWatchDetection(tabId, tabUrl, titleHint);
      }
    })();
  }
});

if (browser.storage?.onChanged) {
  browser.storage.onChanged.addListener((changes, areaName) => {
    if (areaName === "local" && CONFIG_STORAGE_KEY in changes) {
      const saved = changes[CONFIG_STORAGE_KEY]?.newValue as Partial<ExtensionConfig> | undefined;
      cachedConfig = {
        ...DEFAULT_EXTENSION_CONFIG,
        ...(saved ?? {}),
        interceptExtensions:
          saved?.interceptExtensions ?? DEFAULT_EXTENSION_CONFIG.interceptExtensions,
        bypassDomains: saved?.bypassDomains ?? DEFAULT_EXTENSION_CONFIG.bypassDomains,
      };
      configLoaded = true;
    }
  });
}

async function loadConfig(): Promise<ExtensionConfig> {
  if (configLoaded) return cachedConfig;
  try {
    const res = await browser.storage.local.get(CONFIG_STORAGE_KEY);
    const saved = res[CONFIG_STORAGE_KEY] as Partial<ExtensionConfig> | undefined;
    cachedConfig = {
      ...DEFAULT_EXTENSION_CONFIG,
      ...(saved ?? {}),
      interceptExtensions:
        saved?.interceptExtensions ?? DEFAULT_EXTENSION_CONFIG.interceptExtensions,
      bypassDomains: saved?.bypassDomains ?? DEFAULT_EXTENSION_CONFIG.bypassDomains,
    };
    configLoaded = true;
  } catch {
    cachedConfig = { ...DEFAULT_EXTENSION_CONFIG };
  }
  return cachedConfig;
}

async function saveConfig(patch: Partial<ExtensionConfig>): Promise<ExtensionConfig> {
  const current = await loadConfig();
  const next: ExtensionConfig = { ...current, ...patch };
  cachedConfig = next;
  await browser.storage.local.set({ [CONFIG_STORAGE_KEY]: next });
  return next;
}

async function syncRefreshWatchers(force = false): Promise<LinkRefreshWatcherInfo[]> {
  await hydrateExtensionSessionState();
  if (!force && isDesktopOfflineCooldownActive()) {
    return activeRefreshWatchers;
  }
  try {
    const res = await nativeHost.getRefreshWatchers();
    activeRefreshWatchers = res.watchers ?? [];
    lastWatchersSyncMs = Date.now();
    persistExtensionSessionState();
  } catch {
    // Desktop may be closed or disconnected; keep cached watchers safely
  }
  return activeRefreshWatchers;
}

function headerCacheKey(tabId: number, url: string): string {
  return `${tabId}:${url}`;
}

function getTabRequestHeaders(
  tabId: number | undefined,
  url: string
): CachedRequestHeaders | undefined {
  if (tabId == null || tabId < 0) return undefined;
  return recentHeaders.get(headerCacheKey(tabId, url));
}

/** Captures Referer, Origin, User-Agent, Accept-Language, and Authorization for handoff to Zing. */
function recordRequestHeaders(
  url: string,
  tabId: number,
  headers?: WebRequest.HttpHeaders | chrome.webRequest.HttpHeader[]
) {
  if (!headers || headers.length === 0 || tabId < 0) return;
  const captured: Record<string, string> = {};
  for (const h of headers) {
    const lower = h.name.toLowerCase();
    if (
      h.value &&
      (lower === "referer" ||
        lower === "origin" ||
        lower === "user-agent" ||
        lower === "accept-language" ||
        lower === "authorization")
    ) {
      captured[h.name] = h.value;
    }
  }
  if (Object.keys(captured).length === 0) return;

  const now = Date.now();
  // Sweep expired Authorization/Referer headers (> 60s old) to minimize RAM retention.
  for (const [k, entry] of recentHeaders.entries()) {
    if (now - entry.capturedAt > HEADER_CACHE_TTL_MS) {
      recentHeaders.delete(k);
    } else {
      break; // Map iterates in insertion order
    }
  }
  const incognito = incognitoTabIds.has(tabId)
    ? true
    : normalTabIds.has(tabId)
    ? false
    : null;
  const key = headerCacheKey(tabId, url);
  recentHeaders.delete(key);
  recentHeaders.set(key, { headers: captured, tabId, incognito, capturedAt: now });
  if (recentHeaders.size > HEADER_CACHE_MAX) {
    const oldestKey = recentHeaders.keys().next().value;
    if (oldestKey) recentHeaders.delete(oldestKey);
  }
}

async function resolveCookieStoreId(tab?: Tabs.Tab | null): Promise<string | undefined> {
  if (tab?.cookieStoreId) return tab.cookieStoreId;
  if (tab?.id != null && typeof browser.cookies?.getAllCookieStores === "function") {
    try {
      const stores = await browser.cookies.getAllCookieStores();
      const matched = stores.find((s) => Array.isArray(s.tabIds) && s.tabIds.includes(tab.id!));
      if (matched?.id) return matched.id;
    } catch {}
  }
  return undefined;
}

async function collectCookiesForUrl(
  url: string,
  tab?: Tabs.Tab | null
): Promise<CookieSpec[]> {
  try {
    const storeId = await resolveCookieStoreId(tab);
    // Fail closed for Incognito/Private tabs: never query the default normal-profile cookie store
    // when the Incognito cookie store ID could not be resolved.
    if (tab?.incognito && !storeId) {
      return [];
    }
    const query: Cookies.GetAllDetailsType = { url };
    if (storeId) query.storeId = storeId;
    const raw = await browser.cookies.getAll(query);
    return raw.map((c) => ({
      name: c.name,
      value: c.value,
      domain: c.domain,
      path: c.path,
      secure: c.secure,
      http_only: c.httpOnly,
      expires_at_ms: c.expirationDate ? Math.round(c.expirationDate * 1000) : null,
    }));
  } catch {
    return [];
  }
}

async function collectCookiesWithTabFallback(
  url: string,
  tab?: Tabs.Tab | null
): Promise<CookieSpec[]> {
  const direct = await collectCookiesForUrl(url, tab);
  if (direct.length > 0 || !tab?.url || tab.url === url) {
    return direct;
  }
  try {
    const host = new URL(url).hostname;
    if (isInstagramCdnHost(host)) {
      return await collectCookiesForUrl(tab.url, tab);
    }
  } catch {
    // Ignore malformed URL
  }
  return direct;
}

async function resolveActiveTab(): Promise<Tabs.Tab | null> {
  try {
    const tabs = await browser.tabs.query({ active: true, lastFocusedWindow: true });
    const tab = tabs[0] ?? null;
    updateTabIncognitoCache(tab);
    return tab;
  } catch {
    return null;
  }
}

async function findDownloadContextAndHeaders(
  urls: string[],
  itemIncognito: boolean
): Promise<{ tab: Tabs.Tab | null; headerEntry: CachedRequestHeaders | undefined }> {
  const activeTab = await resolveActiveTab();
  // Prefer the active tab if its incognito state matches and it recorded headers for this URL.
  if (activeTab?.id != null && Boolean(activeTab.incognito) === itemIncognito) {
    for (const u of urls) {
      if (!u) continue;
      const entry = getTabRequestHeaders(activeTab.id, u);
      if (entry) return { tab: activeTab, headerEntry: entry };
    }
  }

  // Otherwise scan recentHeaders strictly within the same incognito context (newest first),
  // skipping mismatched incognito entries without issuing sequential `browser.tabs.get` calls.
  const entries = Array.from(recentHeaders.entries()).reverse();
  for (const [key, entry] of entries) {
    const colon = key.indexOf(":");
    if (colon < 0) continue;
    const entryUrl = key.slice(colon + 1);
    if (!urls.includes(entryUrl)) continue;
    if (entry.incognito !== null && entry.incognito !== itemIncognito) continue;
    if (activeTab?.id === entry.tabId && Boolean(activeTab.incognito) === itemIncognito) {
      return { tab: activeTab, headerEntry: entry };
    }
    try {
      const candidateTab = await browser.tabs.get(entry.tabId);
      updateTabIncognitoCache(candidateTab);
      entry.incognito = Boolean(candidateTab.incognito);
      if (Boolean(candidateTab.incognito) === itemIncognito) {
        return { tab: candidateTab, headerEntry: entry };
      }
    } catch {}
  }

  const fallbackTab =
    activeTab && Boolean(activeTab.incognito) === itemIncognito ? activeTab : null;
  return { tab: fallbackTab, headerEntry: undefined };
}

async function handleDownloadCandidate(item: DownloadCandidateLike): Promise<boolean> {
  if (processedDownloadIds.has(item.id)) return false;
  processedDownloadIds.add(item.id);
  if (processedDownloadIds.size > 512) {
    const first = processedDownloadIds.values().next().value;
    if (first !== undefined) processedDownloadIds.delete(first);
  }

  const effectiveUrl = item.finalUrl || item.url;
  if (!effectiveUrl || !/^(https?|ftps?):\/\//i.test(effectiveUrl)) return false;

  await hydrateExtensionSessionState();
  if (isDesktopOfflineCooldownActive()) return false;

  const [config, { tab, headerEntry }] = await Promise.all([
    loadConfig(),
    findDownloadContextAndHeaders([effectiveUrl, item.url], Boolean(item.incognito)),
  ]);

  // Opportunistically refresh armed watchers in the background without blocking onDeterminingFilename.
  if (
    activeRefreshWatchers.length > 0 &&
    Date.now() - lastWatchersSyncMs > WATCHER_BG_REFRESH_TTL_MS &&
    !isDesktopOfflineCooldownActive()
  ) {
    void syncRefreshWatchers(false);
  }

  const modState = tab?.id != null ? modifierHeldByTab.get(tab.id) : undefined;
  const isModifierHeld = Boolean(
    modState?.held && modState.modifier === config.bypassModifier
  );

  const suggestedName = item.filename ? item.filename.split(/[\\/]/).pop() ?? null : null;
  const decision = shouldInterceptDownload(
    {
      url: effectiveUrl,
      tabUrl: tab?.url ?? item.referrer ?? null,
      filename: suggestedName,
      mimeType: item.mime ?? null,
      fileSize: item.totalBytes && item.totalBytes > 0 ? item.totalBytes : null,
    },
    config,
    isModifierHeld,
    activeRefreshWatchers
  );

  if (!decision.intercept) return false;

  // Preserve Incognito / Private Window & Firefox Container isolation
  const cookies = await collectCookiesForUrl(effectiveUrl, tab);
  const requestHeaders: Record<string, string> = { ...(headerEntry?.headers ?? {}) };
  if (item.referrer && !Object.keys(requestHeaders).some((k) => k.toLowerCase() === "referer")) {
    requestHeaders["Referer"] = item.referrer;
  }

  const isEphemeral = Boolean(item.incognito || tab?.incognito);

  try {
    let tookOver = false;
    if (decision.matchedRefreshId) {
      await nativeHost.refreshAddress(
        decision.matchedRefreshId,
        effectiveUrl,
        requestHeaders,
        cookies
      );
      tookOver = true;
      void syncRefreshWatchers(true);
    } else {
      const isTorrent = isTorrentCandidate(
        effectiveUrl,
        suggestedName,
        item.mime ?? null
      );
      const payload: ExtInterceptParams = {
        url: item.url,
        final_url: item.finalUrl || null,
        method: "GET",
        tab_url: tab?.url ?? item.referrer ?? null,
        tab_title: tab?.title ?? null,
        referrer: item.referrer || requestHeaders["Referer"] || null,
        mime_type: item.mime || null,
        suggested_filename: suggestedName,
        content_length: item.totalBytes && item.totalBytes > 0 ? item.totalBytes : null,
        user_agent: navigator.userAgent,
        request_headers: requestHeaders,
        cookies,
        ephemeral_session: isEphemeral,
        ui_behavior: isTorrent ? "prompt_dialog" : "auto_start",
      };
      const ack = await nativeHost.interceptDownload(payload);
      tookOver = ack.action === "take_over" || ack.action === "matched_refresh";
    }

    // Cancel browser download ONLY AFTER zing-nmh explicitly confirmed takeover
    if (tookOver) {
      await browser.downloads.cancel(item.id).catch(() => {});
      await browser.downloads.erase({ id: item.id }).catch(() => {});
      return true;
    }
  } catch {
    // Fail open: if zing-nmh is unavailable, let the browser finish natively with zero lost downloads
  }
  return false;
}

async function sendSingleUrlFromContext(url: string, tab?: Tabs.Tab): Promise<void> {
  const magnet = isMagnetUri(url);
  if (!magnet) {
    let protocol: string;
    try {
      protocol = new URL(url).protocol.toLowerCase();
    } catch {
      return;
    }
    if (protocol !== "http:" && protocol !== "https:" && protocol !== "ftp:" && protocol !== "ftps:") {
      return;
    }
  }
  const cookies = magnet ? [] : await collectCookiesForUrl(url, tab);
  const headers: Record<string, string> = {};
  if (!magnet && tab?.url) headers["Referer"] = tab.url;

  const isTorrent = magnet || isTorrentCandidate(url);
  await nativeHost.interceptDownload({
    url,
    tab_url: tab?.url ?? null,
    tab_title: tab?.title ?? null,
    referrer: tab?.url ?? null,
    user_agent: navigator.userAgent,
    request_headers: headers,
    cookies,
    ephemeral_session: Boolean(tab?.incognito),
    ui_behavior: isTorrent ? "prompt_dialog" : "auto_start",
  });
}

async function extractLinksFromTab(tabId: number): Promise<PageLinkItem[]> {
  try {
    const resp = (await browser.tabs.sendMessage(tabId, {
      type: "extract_page_links",
    } satisfies ExtensionMessage)) as { links?: PageLinkItem[] } | undefined;
    return resp?.links ?? [];
  } catch {
    return [];
  }
}

async function registerContextMenus(): Promise<void> {
  try {
    await browser.contextMenus.removeAll();
    browser.contextMenus.create({
      id: "zing-download-link",
      title: "Download with Zing",
      contexts: ["link", "video", "audio", "image"],
    });
    browser.contextMenus.create({
      id: "zing-download-all",
      title: "Download all links with Zing",
      contexts: ["page", "selection"],
    });
  } catch {
    // Ignore duplicate-menu races during rapid reload
  }
}

// --- Event Registration ---

browser.runtime.onInstalled.addListener(() => {
  loadConfig().catch(() => {});
  registerContextMenus().catch(() => {});
  syncRefreshWatchers().catch(() => {});
});

browser.runtime.onStartup.addListener(() => {
  loadConfig().catch(() => {});
  registerContextMenus().catch(() => {});
  syncRefreshWatchers().catch(() => {});
});

const CHROME_BEFORE_SEND_TYPES: chrome.webRequest.ResourceType[] = [
  "main_frame",
  "media",
  "other",
];

// Capture Referer/Origin/Authorization headers; Chromium requires `"extraHeaders"` for
// sensitive headers like Referer/Origin, whereas Firefox throws if `"extraHeaders"` is passed.
if (typeof chrome !== "undefined" && !IS_FIREFOX && chrome.webRequest?.onBeforeSendHeaders) {
  try {
    chrome.webRequest.onBeforeSendHeaders.addListener(
      (details) => {
        recordRequestHeaders(details.url, details.tabId, details.requestHeaders);
      },
      { urls: ["http://*/*", "https://*/*"], types: CHROME_BEFORE_SEND_TYPES },
      ["requestHeaders", "extraHeaders"]
    );
  } catch {
    chrome.webRequest.onBeforeSendHeaders.addListener(
      (details) => {
        recordRequestHeaders(details.url, details.tabId, details.requestHeaders);
      },
      { urls: ["http://*/*", "https://*/*"], types: CHROME_BEFORE_SEND_TYPES },
      ["requestHeaders"]
    );
  }
} else if (browser.webRequest?.onBeforeSendHeaders) {
  browser.webRequest.onBeforeSendHeaders.addListener(
    (details) => {
      recordRequestHeaders(details.url, details.tabId, details.requestHeaders);
      return undefined;
    },
    { urls: ["http://*/*", "https://*/*"], types: OBSERVED_WEBREQUEST_TYPES },
    ["requestHeaders"]
  );
}

// On Chromium MV3, `onDeterminingFilename` fires once Content-Disposition filename & MIME type
// are resolved; on Firefox (where `onDeterminingFilename` does not exist), fall back to `onCreated`.
if (typeof chrome !== "undefined" && !IS_FIREFOX && chrome.downloads?.onDeterminingFilename) {
  chrome.downloads.onDeterminingFilename.addListener((item, suggest) => {
    handleDownloadCandidate(item)
      .catch(() => false)
      .finally(() => {
        try {
          suggest();
        } catch {
          // Download was already cancelled after successful takeover
        }
      });
    return true;
  });
} else {
  browser.downloads.onCreated.addListener((item: Downloads.DownloadItem) => {
    handleDownloadCandidate(item).catch(() => {});
  });
}

const BATCH_CHUNK_SIZE = 50;

async function addItemsInBatches(items: AddDownloadParams[]): Promise<string[]> {
  const addedIds: string[] = [];
  for (let i = 0; i < items.length; i += BATCH_CHUNK_SIZE) {
    const chunk = items.slice(i, i + BATCH_CHUNK_SIZE);
    const res = await nativeHost.addBatch(chunk);
    addedIds.push(...res.added_ids);
  }
  return addedIds;
}

browser.contextMenus.onClicked.addListener((info, tab) => {
  if (info.menuItemId === "zing-download-link") {
    const targetUrl = info.linkUrl || info.srcUrl;
    if (targetUrl) {
      sendSingleUrlFromContext(targetUrl, tab).catch((err) => {
        const msg = err instanceof Error ? err.message : "Failed to reach Zing";
        void showActionErrorBadge(tab?.id, msg);
      });
    }
  } else if (info.menuItemId === "zing-download-all" && tab?.id != null) {
    extractLinksFromTab(tab.id)
      .then(async (links) => {
        if (links.length === 0) return;
        const cookies = tab.url
          ? await collectCookiesForUrl(tab.url, tab)
          : [];
        const batchHeaders: Record<string, string> = tab.url
          ? { Referer: tab.url, "User-Agent": navigator.userAgent }
          : {};
        const items: AddDownloadParams[] = links.slice(0, 200).map((l) => ({
          url: l.url,
          source_page_url: tab.url ?? null,
          filename_override: l.filename,
          headers: batchHeaders,
          cookies,
          start_mode: "queue",
          ephemeral_session: Boolean(tab.incognito),
        }));
        await addItemsInBatches(items);
      })
      .catch((err) => {
        const msg = err instanceof Error ? err.message : "Failed to send batch to Zing";
        void showActionErrorBadge(tab.id, msg);
      });
  }
});

const POPUP_ONLY_MESSAGE_TYPES = new Set<string>([
  "get_popup_state",
  "launch_desktop",
  "update_config",
  "toggle_site_bypass",
  "quick_send_url",
  "extract_active_tab_links",
  "send_batch_links",
]);

browser.runtime.onMessage.addListener((raw: unknown, sender: Runtime.MessageSender) => {
  if (sender.id && sender.id !== browser.runtime.id) return undefined;
  const msg = raw as ExtensionMessage;
  if (!msg || typeof msg !== "object" || !("type" in msg)) return undefined;

  if (msg.type === "modifier_state") {
    if (sender.tab?.id != null) {
      modifierHeldByTab.set(sender.tab.id, { held: msg.held, modifier: msg.modifier });
    }
    return undefined;
  }

  // Reject privileged popup-only actions when sent from a content script (`sender.tab != null`).
  if (POPUP_ONLY_MESSAGE_TYPES.has(msg.type) && sender.tab != null) {
    return Promise.resolve({ ok: false, error: "unauthorized sender for privileged action" });
  }

  return (async () => {
    switch (msg.type) {
      case "get_popup_state": {
        await hydrateExtensionSessionState();
        const config = await loadConfig();
        const tab = await resolveActiveTab();
        let host: string | null = null;
        if (tab?.url) {
          try {
            const u = new URL(tab.url);
            if (u.protocol === "http:" || u.protocol === "https:") {
              host = u.hostname;
            }
          } catch {}
        }
        let desktop = null;
        let connectionState: DesktopConnectionState = "desktop_closed";
        try {
          desktop = await nativeHost.getStatus();
          activeRefreshWatchers = desktop.refresh_watchers ?? [];
          lastWatchersSyncMs = Date.now();
          connectionState = "connected";
        } catch (err) {
          desktop = null;
          connectionState =
            err instanceof NativeHostError && err.kind === "host_missing"
              ? "host_missing"
              : "desktop_closed";
        }
        await hydrateTabMediaStreams();
        if (desktop?.theme) {
          cachedDesktopTheme = desktop.theme;
          lastAppearanceRefreshMs = Date.now();
        }
        if (desktop?.accent_hex) cachedDesktopAccent = desktop.accent_hex;
        persistExtensionSessionState();
        const mediaStreams =
          tab?.id != null ? Array.from(mediaStreamsByTab.get(tab.id)?.values() ?? []) : [];
        if (
          connectionState === "connected" &&
          tab?.id != null &&
          tab?.url &&
          isExtractorWatchUrl(tab.url) &&
          (mediaStreams.length === 0 ||
            mediaStreams.every(
              (s) =>
                s.stream_type === "extractor" &&
                s.video_variants.length === 1 &&
                s.video_variants[0]?.variant_id === ""
            ))
        ) {
          const titleHint =
            tab.title && !isGenericMediaTitle(tab.title) ? tab.title : null;
          void probeExtractorWatchPage(tab.id, tab.url, titleHint);
        }
        const state: PopupState = {
          config,
          currentHost: host,
          currentTabId: tab?.id ?? null,
          currentTabUrl: tab?.url ?? null,
          siteBypassed: isHostBypassed(host, config.bypassDomains),
          connectionState,
          desktop,
          refreshWatchers: activeRefreshWatchers,
          mediaStreams,
        };
        return state;
      }

      case "launch_desktop": {
        await nativeHost.focusUi("main");
        return { ok: true };
      }

      case "update_config": {
        const updated = await saveConfig(msg.patch);
        if (typeof msg.patch.showMediaPill === "boolean") {
          const active = await resolveActiveTab();
          if (active?.id != null) {
            await hydrateTabMediaStreams();
            await notifyTabMediaStreams(active.id);
          }
        }
        return { ok: true, config: updated };
      }

      case "toggle_site_bypass": {
        const current = await loadConfig();
        const norm = normalizeDomain(msg.host);
        if (!norm) {
          return { ok: false };
        }
        const exists = isHostBypassed(norm, current.bypassDomains);
        const bypassDomains = exists
          ? current.bypassDomains.filter((d) => normalizeDomain(d) !== norm)
          : [...current.bypassDomains, norm];
        const updated = await saveConfig({ bypassDomains });
        return { ok: true, config: updated, siteBypassed: !exists };
      }

      case "quick_send_url": {
        const tab = await resolveActiveTab();
        await sendSingleUrlFromContext(msg.url, tab ?? undefined);
        return { ok: true };
      }

      case "capture_magnet": {
        if (!isMagnetUri(msg.url)) {
          return { ok: false, fallback: true };
        }
        const config = await loadConfig();
        if (!config.enabled || !config.captureMagnets) {
          return { ok: false, fallback: true };
        }
        const tab = sender.tab ?? (await resolveActiveTab());
        const tabUrl = sender.tab?.url ?? msg.pageUrl ?? tab?.url ?? null;
        let host: string | null = null;
        if (tabUrl) {
          try {
            host = new URL(tabUrl).hostname;
          } catch {}
        }
        if (isHostBypassed(host, config.bypassDomains)) {
          return { ok: false, fallback: true };
        }
        const tabId = sender.tab?.id ?? tab?.id;
        const modState = tabId != null ? modifierHeldByTab.get(tabId) : undefined;
        if (modState?.held && config.bypassModifier !== "none" && modState.modifier === config.bypassModifier) {
          return { ok: false, fallback: true };
        }
        try {
          const ack = await nativeHost.interceptDownload({
            url: msg.url,
            tab_url: tabUrl,
            tab_title: sender.tab?.title ?? tab?.title ?? null,
            referrer: tabUrl,
            user_agent: navigator.userAgent,
            request_headers: {},
            cookies: [],
            ephemeral_session: Boolean(sender.tab?.incognito ?? tab?.incognito),
            ui_behavior: "prompt_dialog",
          });
          if (ack.action === "take_over" || ack.action === "matched_refresh") {
            return { ok: true };
          }
          return { ok: false, fallback: true };
        } catch {
          return { ok: false, fallback: true };
        }
      }

      case "extract_active_tab_links": {
        const tab = await resolveActiveTab();
        if (!tab?.id) {
          return { links: [] };
        }
        const links = await extractLinksFromTab(tab.id);
        return { links, tabUrl: tab.url ?? null };
      }

      case "send_batch_links": {
        const tab = await resolveActiveTab();
        const baseCookies = tab?.url
          ? await collectCookiesForUrl(tab.url, tab)
          : [];
        const batchHeaders: Record<string, string> = tab?.url
          ? { Referer: tab.url, "User-Agent": navigator.userAgent }
          : {};
        const items: AddDownloadParams[] = msg.urls.map((u) => ({
          url: u,
          source_page_url: msg.tabUrl ?? tab?.url ?? null,
          headers: batchHeaders,
          cookies: baseCookies,
          start_mode: "queue",
          ephemeral_session: Boolean(tab?.incognito),
        }));
        const addedIds = await addItemsInBatches(items);
        return { ok: true, count: addedIds.length };
      }

      case "page_url_changed": {
        const tabId = sender.tab?.id;
        if (tabId == null) return { ok: false };
        await hydrateTabMediaStreams();
        const targetUrl = msg.resolvedUrl ?? msg.url;
        const existing = mediaStreamsByTab.get(tabId);
        const normNext = normalizeExtractorWatchUrl(targetUrl);
        if (isExtractorWatchUrl(targetUrl)) {
          activeExtractorTargetByTab.set(tabId, normNext);
        } else {
          activeExtractorTargetByTab.delete(tabId);
        }
        const isExtractor = isExtractorWatchUrl(targetUrl);
        if (!existing?.has(normNext)) {
          mediaStreamsByTab.delete(tabId);
          if (!isExtractor) {
            await persistTabMediaStreams();
            await updateTabBadge(tabId);
            await notifyTabMediaStreams(tabId);
          }
        }
        if (isExtractor) {
          const rawTitle = msg.title ?? sender.tab?.title ?? null;
          const titleHint =
            rawTitle && !isGenericMediaTitle(rawTitle) ? rawTitle : null;
          await triggerExtractorWatchDetection(tabId, targetUrl, titleHint, msg.hasVideo);
        }
        return { ok: true };
      }

      case "get_tab_media_streams": {
        await Promise.all([hydrateTabMediaStreams(), hydrateExtensionSessionState()]);
        const tabId = sender.tab?.id;
        const config = await loadConfig();
        const targetUrl = msg.resolvedUrl ?? sender.tab?.url;
        if (
          tabId != null &&
          targetUrl &&
          isExtractorWatchUrl(targetUrl)
        ) {
          activeExtractorTargetByTab.set(tabId, normalizeExtractorWatchUrl(targetUrl));
          const rawTitle = msg.title ?? sender.tab?.title ?? null;
          const titleHint =
            rawTitle && !isGenericMediaTitle(rawTitle) ? rawTitle : null;
          const existingCount = mediaStreamsByTab.get(tabId)?.size ?? 0;
          if (existingCount === 0) {
            await triggerExtractorWatchDetection(tabId, targetUrl, titleHint, msg.hasVideo);
          } else if (titleHint) {
            await seedOptimisticExtractorStream(tabId, targetUrl, titleHint, msg.hasVideo);
          }
        }
        const streams =
          tabId != null && config.showMediaPill
            ? Array.from(mediaStreamsByTab.get(tabId)?.values() ?? [])
            : [];
        return {
          streams,
          showMediaPill: config.showMediaPill,
          accentHex: cachedDesktopAccent,
          theme: cachedDesktopTheme,
        };
      }

      case "download_media_stream": {
        const tab = sender.tab ?? (await resolveActiveTab());
        // When invoked from a content script, ensure the requested URL was actually detected on
        // this tab rather than an arbitrary URL forged by page script.
        if (sender.tab?.id != null) {
          await hydrateTabMediaStreams();
          const tabStreams = mediaStreamsByTab.get(sender.tab.id);
          const known =
            tabStreams != null &&
            Array.from(tabStreams.values()).some((s) => s.manifest_url === msg.url);
          if (!known) {
            return { ok: false, error: "requested media URL is not registered for this tab" };
          }
        }
        const cookies = await collectCookiesWithTabFallback(msg.url, tab);
        const headerEntry = getTabRequestHeaders(tab?.id, msg.url);
        const headers: Record<string, string> = { ...(headerEntry?.headers ?? {}) };
        if (tab?.url && !Object.keys(headers).some((k) => k.toLowerCase() === "referer")) {
          headers["Referer"] = tab.url;
        }
        if (!Object.keys(headers).some((k) => k.toLowerCase() === "user-agent")) {
          headers["User-Agent"] = navigator.userAgent;
        }
        const ext =
          msg.mediaSelection?.container ??
          inferProgressiveExtension(msg.url, mediaMimeByUrl.get(msg.url)?.mime);
        const cleanTitle = (msg.title || "video")
          .replace(/[<>:"/\\|?*]+/g, "_")
          .replace(/\.[a-z0-9]{2,5}$/i, "")
          .slice(0, 120)
          .trim();
        await nativeHost.addDownload({
          url: msg.url,
          source_page_url: tab?.url ?? null,
          filename_override: msg.filename ?? `${cleanTitle || "video"}.${ext}`,
          headers,
          cookies,
          start_mode: "now",
          ephemeral_session: Boolean(tab?.incognito),
          media_selection: msg.mediaSelection ?? null,
        });
        return { ok: true };
      }

      case "open_media_trim_dialog": {
        const tab = sender.tab ?? (await resolveActiveTab());
        let registeredStream: ExtensionMediaSummary | null = null;
        if (sender.tab?.id != null) {
          await hydrateTabMediaStreams();
          const tabStreams = mediaStreamsByTab.get(sender.tab.id);
          registeredStream =
            tabStreams != null
              ? (Array.from(tabStreams.values()).find((s) => s.manifest_url === msg.url) ?? null)
              : null;
          if (!registeredStream) {
            return { ok: false, error: "requested media URL is not registered for this tab" };
          }
        }
        const cookies = await collectCookiesWithTabFallback(msg.url, tab);
        const headerEntry = getTabRequestHeaders(tab?.id, msg.url);
        const headers: Record<string, string> = { ...(headerEntry?.headers ?? {}) };
        if (tab?.url && !Object.keys(headers).some((k) => k.toLowerCase() === "referer")) {
          headers["Referer"] = tab.url;
        }
        if (!Object.keys(headers).some((k) => k.toLowerCase() === "user-agent")) {
          headers["User-Agent"] = navigator.userAgent;
        }
        const candidate = registeredStream ?? msg.stream ?? null;
        const hasRealManifest =
          candidate != null &&
          !candidate.probing &&
          !(
            candidate.video_variants.length === 1 &&
            candidate.video_variants[0]?.variant_id === ""
          );
        let manifest: MediaManifestSummary | null = null;
        if (hasRealManifest && candidate) {
          const { probing: _ignored, ...cleanManifest } = candidate;
          manifest = cleanManifest;
        }
        await nativeHost.openAddDialog({
          url: msg.url,
          source_page_url: tab?.url ?? null,
          manifest,
          focus_trim: true,
          headers,
          cookies,
          ephemeral_session: Boolean(tab?.incognito),
        });
        return { ok: true };
      }

      case "dismiss_media_pill_site": {
        let hostToDismiss = msg.host;
        if (sender.tab?.url) {
          try {
            const tabHost = new URL(sender.tab.url).hostname;
            if (normalizeDomain(hostToDismiss) !== normalizeDomain(tabHost)) {
              return { ok: false, error: "host mismatch with sender tab" };
            }
            hostToDismiss = tabHost;
          } catch {
            return { ok: false, error: "invalid sender tab URL" };
          }
        }
        const current = await loadConfig();
        const norm = normalizeDomain(hostToDismiss);
        if (norm && !isHostBypassed(norm, current.bypassDomains)) {
          await saveConfig({ bypassDomains: [...current.bypassDomains, norm] });
        }
        return { ok: true };
      }

      default:
        return undefined;
    }
  })().catch((err) => ({
    ok: false,
    error: err instanceof Error ? err.message : String(err),
  }));
});

loadConfig().catch(() => {});
hydrateExtensionSessionState().catch(() => {});
if (browser.tabs?.query) {
  browser.tabs
    .query({})
    .then((tabs) => {
      for (const t of tabs) updateTabIncognitoCache(t);
    })
    .catch(() => {});
}
