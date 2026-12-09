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
  filterCookiesForMediaProbe,
  inferProgressiveExtension,
  isExtractorWatchUrl,
  isGenericMediaTitle,
  isInstagramCdnHost,
  isInstagramHost,
  normalizeExtractorWatchUrl,
  parseContentRangeTotalBytes,
  shouldAutoProbeObservedMedia,
} from "../shared/media-sniffer";
import { nativeHost, NativeHostError } from "../shared/native";
import {
  DEFAULT_EXTENSION_CONFIG,
  groupUrlsByOrigin,
  isAllowedIncognitoMediaRehydration,
  isHostBypassed,
  isMagnetUri,
  isTorrentCandidate,
  mergeDesktopInterceptionConfig,
  normalizeDomain,
  OBSERVED_WEBREQUEST_TYPES,
  removeBypassRulesForHost,
  resolveBypassModifierHeld,
  shouldFailClosedCookieQuery,
  shouldInterceptDownload,
  shouldPersistTabMedia,
  shouldSyncRefreshWatchersOnCandidate,
  type GlobalModifierSnapshot,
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
const IS_INCOGNITO_CTX = Boolean(
  (browser.extension as { inIncognitoContext?: boolean } | undefined)?.inIncognitoContext
);
const ephemeralBypassDomains = new Set<string>();

interface CachedRequestHeaders {
  headers: Record<string, string>;
  tabId: number;
  incognito: boolean | null;
  cookieStoreId?: string;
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
  cookieStoreId?: string;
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
let lastGlobalModifier: GlobalModifierSnapshot | null = null;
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
let mediaSessionHydrationPromise: Promise<void> | null = null;
let extSessionHydrationPromise: Promise<void> | null = null;
let configLoadPromise: Promise<ExtensionConfig> | null = null;
let cachedDesktopTheme = "system";
let cachedDesktopAccent = "#71717A";
let cachedDesktopBypassDomains: string[] = [];
let cachedDesktopCaptureExtensions: string[] = [];
let lastAppearanceRefreshMs = 0;
let lastWatchersSyncMs = 0;
let desktopOfflineUntil = 0;
let persistSessionTimer: ReturnType<typeof setTimeout> | null = null;

interface PersistedExtensionSessionState {
  cachedDesktopTheme?: string;
  cachedDesktopAccent?: string;
  cachedDesktopBypassDomains?: string[];
  cachedDesktopCaptureExtensions?: string[];
  lastAppearanceRefreshMs?: number;
  activeRefreshWatchers?: LinkRefreshWatcherInfo[];
  desktopOfflineUntil?: number;
}

async function hydrateExtensionSessionState(): Promise<void> {
  if (!extSessionHydrationPromise) {
    extSessionHydrationPromise = (async () => {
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
        if (Array.isArray(raw.cachedDesktopBypassDomains)) {
          cachedDesktopBypassDomains = raw.cachedDesktopBypassDomains.filter(
            (d): d is string => typeof d === "string"
          );
        }
        if (Array.isArray(raw.cachedDesktopCaptureExtensions)) {
          cachedDesktopCaptureExtensions = raw.cachedDesktopCaptureExtensions.filter(
            (e): e is string => typeof e === "string"
          );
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
        extSessionHydrationPromise = null;
      }
    })();
  }
  return extSessionHydrationPromise;
}

function persistExtensionSessionState(): void {
  const session = getSessionStorage();
  if (!session) return;
  const payload: PersistedExtensionSessionState = {
    cachedDesktopTheme,
    cachedDesktopAccent,
    cachedDesktopBypassDomains,
    cachedDesktopCaptureExtensions,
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
  if (!mediaSessionHydrationPromise) {
    mediaSessionHydrationPromise = (async () => {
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
        mediaSessionHydrationPromise = null;
      }
    })();
  }
  return mediaSessionHydrationPromise;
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
      void tabsInitPromise.finally(() => {
        const serialized: Record<string, Array<[string, ExtensionMediaSummary]>> = {};
        for (const [tabId, map] of mediaStreamsByTab.entries()) {
          // Fail closed: persist ONLY positively confirmed non-incognito tabs into browser.storage.session.
          if (!shouldPersistTabMedia(tabId, normalTabIds, incognitoTabIds)) continue;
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
      });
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
  if (details.statusCode < 200 || details.statusCode >= 300) return;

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
    const canAutoProbe = shouldAutoProbeObservedMedia({
      streamKind,
      statusCode: details.statusCode,
      contentType,
      requestUrl: details.url,
      tabUrl: tab.url,
    });

    let summary: ExtensionMediaSummary;
    if (canAutoProbe && !isDesktopOfflineCooldownActive()) {
      const cookies = await collectCookiesWithTabFallback(
        details.url,
        tab,
        Boolean(tab.incognito),
        tab.url ?? null
      );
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

    updateTabIncognitoCache(tab);
    addStreamToTabMap(tabMap, details.url, summary);
    void persistTabMediaStreams();
    void refreshDesktopAppearanceCache();
    await updateTabBadge(details.tabId);
    await notifyTabMediaStreams(details.tabId);
  } finally {
    inFlightMediaKeys.delete(flightKey);
  }
}

if (browser.webRequest?.onHeadersReceived) {
  browser.webRequest.onHeadersReceived.addListener(
    (details) => {
      void handleObservedMediaResponse(details);
    },
    { urls: ["http://*/*", "https://*/*"], types: [...OBSERVED_WEBREQUEST_TYPES] },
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

    const cookies = await collectCookiesForUrl(rawUrl, tab, Boolean(tab.incognito), tab.url ?? rawUrl);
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
    updateTabIncognitoCache(tab);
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
  if (!configLoadPromise) {
    configLoadPromise = (async () => {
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
        configLoadPromise = null;
      }
      return cachedConfig;
    })();
  }
  return configLoadPromise;
}

async function saveConfig(patch: Partial<ExtensionConfig>): Promise<ExtensionConfig> {
  const current = await loadConfig();
  const next: ExtensionConfig = { ...current, ...patch };
  cachedConfig = next;
  configLoaded = true;
  configLoadPromise = Promise.resolve(next);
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
  headers?: WebRequest.HttpHeaders | chrome.webRequest.HttpHeader[],
  cookieStoreId?: string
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
  recentHeaders.set(key, {
    headers: captured,
    tabId,
    incognito,
    ...(cookieStoreId ? { cookieStoreId } : {}),
    capturedAt: now,
  });
  if (recentHeaders.size > HEADER_CACHE_MAX) {
    const oldestKey = recentHeaders.keys().next().value;
    if (oldestKey) recentHeaders.delete(oldestKey);
  }
}

async function resolveCookieStoreId(
  tab?: Tabs.Tab | null,
  overrideStoreId?: string
): Promise<string | undefined> {
  if (overrideStoreId) return overrideStoreId;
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
  tab?: Tabs.Tab | null,
  isIncognito = false,
  filterCrossSiteForTabUrl?: string | null,
  overrideStoreId?: string
): Promise<CookieSpec[]> {
  try {
    const storeId = await resolveCookieStoreId(tab, overrideStoreId);
    // Fail closed for Incognito/Private tabs and unresolved Firefox tabless/Container queries:
    // never query `firefox-default` when a private or container storeId cannot be resolved.
    if (
      shouldFailClosedCookieQuery({
        isFirefox: IS_FIREFOX,
        isIncognito,
        tab,
        storeId,
      })
    ) {
      return [];
    }
    const query: Cookies.GetAllDetailsType = { url };
    if (storeId) query.storeId = storeId;
    const raw = await browser.cookies.getAll(query);

    // Also query partitioned cookies (CHIPS / Firefox dFPI) when tab top-level site is known.
    let partitionedRaw: Cookies.Cookie[] = [];
    if (tab?.url) {
      try {
        const topLevelSite = new URL(tab.url).origin;
        if (topLevelSite.startsWith("http://") || topLevelSite.startsWith("https://")) {
          const partQuery = {
            ...query,
            partitionKey: { topLevelSite },
          } as unknown as Cookies.GetAllDetailsType;
          partitionedRaw = await browser.cookies.getAll(partQuery);
        }
      } catch {
        // Browsers without partitionKey support reject unknown query properties; ignore safely.
      }
    }

    const deduped = new Map<string, Cookies.Cookie>();
    for (const c of [...raw, ...partitionedRaw]) {
      const key = `${c.name}\0${c.domain}\0${c.path}\0${Boolean(c.hostOnly)}`;
      if (!deduped.has(key)) deduped.set(key, c);
    }

    const merged = Array.from(deduped.values());
    const filtered =
      filterCrossSiteForTabUrl !== undefined
        ? filterCookiesForMediaProbe(merged, filterCrossSiteForTabUrl, url)
        : merged;
    return filtered.map((c) => ({
      name: c.name,
      value: c.value,
      domain: c.domain,
      path: c.path,
      secure: c.secure,
      http_only: c.httpOnly,
      host_only: Boolean(c.hostOnly),
      expires_at_ms: c.expirationDate ? Math.round(c.expirationDate * 1000) : null,
    }));
  } catch {
    return [];
  }
}

async function collectCookiesByOrigin(
  urls: string[],
  tab?: Tabs.Tab | null,
  isIncognito = false,
  filterCrossSiteForTabUrl?: string | null
): Promise<Map<string, CookieSpec[]>> {
  const grouped = groupUrlsByOrigin(urls);
  const result = new Map<string, CookieSpec[]>();
  await Promise.all(
    Array.from(grouped.entries()).map(async ([origin, originUrls]) => {
      const sampleUrl = originUrls[0];
      if (!sampleUrl) return;
      const cookies = await collectCookiesForUrl(
        sampleUrl,
        tab,
        isIncognito,
        filterCrossSiteForTabUrl ?? tab?.url ?? null
      );
      result.set(origin, cookies);
    })
  );
  return result;
}

async function collectCookiesWithTabFallback(
  url: string,
  tab?: Tabs.Tab | null,
  isIncognito = false,
  filterCrossSiteForTabUrl?: string | null
): Promise<CookieSpec[]> {
  const direct = await collectCookiesForUrl(url, tab, isIncognito, filterCrossSiteForTabUrl);
  if (direct.length > 0 || !tab?.url || tab.url === url) {
    return direct;
  }
  try {
    const host = new URL(url).hostname;
    const tabHost = new URL(tab.url).hostname;
    if (isInstagramCdnHost(host) && isInstagramHost(tabHost)) {
      return await collectCookiesForUrl(tab.url, tab, isIncognito, filterCrossSiteForTabUrl);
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
  itemIncognito: boolean,
  itemCookieStoreId?: string
): Promise<{ tab: Tabs.Tab | null; headerEntry: CachedRequestHeaders | undefined }> {
  const activeTab = await resolveActiveTab();
  const matchesStore = (tabOrEntryStoreId?: string) =>
    !itemCookieStoreId || !tabOrEntryStoreId || tabOrEntryStoreId === itemCookieStoreId;

  // Prefer the active tab if its incognito state and cookieStoreId match and it recorded headers for this URL.
  if (
    activeTab?.id != null &&
    Boolean(activeTab.incognito) === itemIncognito &&
    matchesStore(activeTab.cookieStoreId)
  ) {
    for (const u of urls) {
      if (!u) continue;
      const entry = getTabRequestHeaders(activeTab.id, u);
      if (entry && matchesStore(entry.cookieStoreId)) {
        return { tab: activeTab, headerEntry: entry };
      }
    }
  }

  // Otherwise scan recentHeaders strictly within the same incognito and cookieStoreId context (newest first),
  // skipping mismatched entries without issuing sequential `browser.tabs.get` calls.
  const entries = Array.from(recentHeaders.entries()).reverse();
  for (const [key, entry] of entries) {
    const colon = key.indexOf(":");
    if (colon < 0) continue;
    const entryUrl = key.slice(colon + 1);
    if (!urls.includes(entryUrl)) continue;
    if (entry.incognito !== null && entry.incognito !== itemIncognito) continue;
    if (!matchesStore(entry.cookieStoreId)) continue;
    if (
      activeTab?.id === entry.tabId &&
      Boolean(activeTab.incognito) === itemIncognito &&
      matchesStore(activeTab.cookieStoreId)
    ) {
      return { tab: activeTab, headerEntry: entry };
    }
    try {
      const candidateTab = await browser.tabs.get(entry.tabId);
      updateTabIncognitoCache(candidateTab);
      entry.incognito = Boolean(candidateTab.incognito);
      if (candidateTab.cookieStoreId) {
        entry.cookieStoreId = candidateTab.cookieStoreId;
      }
      if (
        Boolean(candidateTab.incognito) === itemIncognito &&
        matchesStore(candidateTab.cookieStoreId)
      ) {
        return { tab: candidateTab, headerEntry: entry };
      }
    } catch {}
  }

  const fallbackTab =
    activeTab &&
    Boolean(activeTab.incognito) === itemIncognito &&
    matchesStore(activeTab.cookieStoreId)
      ? activeTab
      : null;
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

  const [localConfig, { tab, headerEntry }] = await Promise.all([
    loadConfig(),
    findDownloadContextAndHeaders(
      [effectiveUrl, item.url],
      Boolean(item.incognito),
      item.cookieStoreId
    ),
  ]);
  const config = mergeDesktopInterceptionConfig(localConfig, {
    bypass_domains: cachedDesktopBypassDomains,
    capture_extensions: cachedDesktopCaptureExtensions,
  });

  const isEphemeral = Boolean(IS_INCOGNITO_CTX || item.incognito || tab?.incognito);

  // Sync armed refresh watchers (bounded to 250ms) even when activeRefreshWatchers is currently empty,
  // so watchers armed in Desktop work without manually opening the extension popup first.
  if (
    shouldSyncRefreshWatchersOnCandidate({
      isEphemeral,
      lastWatchersSyncMs,
      nowMs: Date.now(),
      ttlMs: WATCHER_BG_REFRESH_TTL_MS,
      desktopOffline: isDesktopOfflineCooldownActive(),
    })
  ) {
    await Promise.race([
      syncRefreshWatchers(false),
      new Promise<void>((resolve) => setTimeout(resolve, 250)),
    ]);
  }

  const isModifierHeld = resolveBypassModifierHeld({
    tabId: tab?.id,
    windowId: tab?.windowId,
    configuredModifier: config.bypassModifier,
    byTab: modifierHeldByTab,
    lastGlobal: lastGlobalModifier,
  });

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
    isEphemeral ? [] : activeRefreshWatchers
  );

  if (!decision.intercept) return false;

  // Preserve Incognito / Private Window & Firefox Container isolation
  const cookies = await collectCookiesForUrl(
    effectiveUrl,
    tab,
    isEphemeral,
    null,
    item.cookieStoreId
  );
  const requestHeaders: Record<string, string> = { ...(headerEntry?.headers ?? {}) };
  if (item.referrer && !Object.keys(requestHeaders).some((k) => k.toLowerCase() === "referer")) {
    requestHeaders["Referer"] = item.referrer;
  }

  try {
    let tookOver = false;
    if (decision.matchedRefreshId && !isEphemeral) {
      await nativeHost.refreshAddress(
        decision.matchedRefreshId,
        effectiveUrl,
        requestHeaders,
        cookies,
        isEphemeral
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
      if (IS_FIREFOX && (item as { state?: string }).state === "complete") {
        await browser.downloads.removeFile(item.id).catch(() => {});
      }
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
  const isEphemeral = Boolean(IS_INCOGNITO_CTX || tab?.incognito);
  const cookies = magnet ? [] : await collectCookiesForUrl(url, tab, isEphemeral);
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
    ephemeral_session: isEphemeral,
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

// Capture Referer/Origin/Authorization headers; Chromium requires `"extraHeaders"` for
// sensitive headers like Referer/Origin, whereas Firefox throws if `"extraHeaders"` is passed.
if (typeof chrome !== "undefined" && !IS_FIREFOX && chrome.webRequest?.onBeforeSendHeaders) {
  try {
    chrome.webRequest.onBeforeSendHeaders.addListener(
      (details) => {
        recordRequestHeaders(details.url, details.tabId, details.requestHeaders);
      },
      { urls: ["http://*/*", "https://*/*"], types: [...OBSERVED_WEBREQUEST_TYPES] },
      ["requestHeaders", "extraHeaders"]
    );
  } catch {
    chrome.webRequest.onBeforeSendHeaders.addListener(
      (details) => {
        recordRequestHeaders(details.url, details.tabId, details.requestHeaders);
      },
      { urls: ["http://*/*", "https://*/*"], types: [...OBSERVED_WEBREQUEST_TYPES] },
      ["requestHeaders"]
    );
  }
} else if (browser.webRequest?.onBeforeSendHeaders) {
  browser.webRequest.onBeforeSendHeaders.addListener(
    (details) => {
      const cookieStoreId = (details as { cookieStoreId?: string }).cookieStoreId;
      recordRequestHeaders(details.url, details.tabId, details.requestHeaders, cookieStoreId);
      return undefined;
    },
    { urls: ["http://*/*", "https://*/*"], types: [...OBSERVED_WEBREQUEST_TYPES] },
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
    const candidateUrl = (item as DownloadCandidateLike).finalUrl || item.url;
    const isHttpOrFtp = Boolean(candidateUrl && /^(https?|ftps?):\/\//i.test(candidateUrl));
    if (!isHttpOrFtp) return;

    void (async () => {
      await hydrateExtensionSessionState();
      if (isDesktopOfflineCooldownActive()) return;
      const localConfig = await loadConfig();
      const mergedConfig = mergeDesktopInterceptionConfig(localConfig, {
        bypass_domains: cachedDesktopBypassDomains,
        capture_extensions: cachedDesktopCaptureExtensions,
      });
      if (!mergedConfig.enabled) return;

      const preDecision = shouldInterceptDownload(
        {
          url: candidateUrl,
          tabUrl: item.referrer ?? null,
          filename: item.filename ? item.filename.split(/[\\/]/).pop() ?? null : null,
          mimeType: item.mime ?? null,
          fileSize: item.totalBytes && item.totalBytes > 0 ? item.totalBytes : null,
        },
        mergedConfig,
        resolveBypassModifierHeld({
          configuredModifier: mergedConfig.bypassModifier,
          byTab: modifierHeldByTab,
          lastGlobal: lastGlobalModifier,
        }),
        []
      );
      if (!preDecision.intercept && preDecision.reason !== "extension_not_listed") {
        return;
      }

      const shouldPauseFirst = item.state !== "complete" && item.state !== "interrupted";
      let pausedByZing = false;
      if (shouldPauseFirst) {
        try {
          await browser.downloads.pause(item.id);
          pausedByZing = true;
        } catch {
          // Download may already have completed or browser declined pause
        }
      }
      let tookOver = false;
      try {
        tookOver = await handleDownloadCandidate(item);
      } catch {
        tookOver = false;
      }
      if (!tookOver && pausedByZing) {
        await browser.downloads.resume(item.id).catch(() => {});
      }
    })();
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
        const sliced = links.slice(0, 200);
        const cookiesByOrigin = await collectCookiesByOrigin(
          sliced.map((l) => l.url),
          tab,
          Boolean(tab.incognito)
        );
        const batchHeaders: Record<string, string> = tab.url
          ? { Referer: tab.url, "User-Agent": navigator.userAgent }
          : {};
        const items: AddDownloadParams[] = sliced.map((l) => {
          let origin = "";
          try {
            origin = new URL(l.url).origin;
          } catch {}
          return {
            url: l.url,
            source_page_url: tab.url ?? null,
            filename_override: l.filename,
            headers: batchHeaders,
            cookies: cookiesByOrigin.get(origin) ?? [],
            start_mode: "queue",
            ephemeral_session: Boolean(tab.incognito),
          };
        });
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
  updateTabIncognitoCache(sender.tab);
  const msg = raw as ExtensionMessage;
  if (!msg || typeof msg !== "object" || !("type" in msg)) return undefined;

  if (msg.type === "modifier_state") {
    lastGlobalModifier = {
      held: msg.held,
      modifier: msg.modifier,
      updatedAt: Date.now(),
      windowId: sender.tab?.windowId,
    };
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
        if (desktop) {
          cachedDesktopBypassDomains = desktop.bypass_domains ?? [];
          cachedDesktopCaptureExtensions = desktop.capture_extensions ?? [];
        }
        persistExtensionSessionState();
        const effectiveConfig = mergeDesktopInterceptionConfig(config, desktop);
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
        const isTabIncognito = Boolean(IS_INCOGNITO_CTX || tab?.incognito);
        const effectiveBypassDomains = isTabIncognito
          ? [...effectiveConfig.bypassDomains, ...ephemeralBypassDomains]
          : effectiveConfig.bypassDomains;
        const state: PopupState = {
          config: effectiveConfig,
          currentHost: host,
          currentTabId: tab?.id ?? null,
          currentTabUrl: tab?.url ?? null,
          siteBypassed: isHostBypassed(host, effectiveBypassDomains),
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
        const activeTab = sender.tab ?? (await resolveActiveTab());
        if (IS_INCOGNITO_CTX || activeTab?.incognito) {
          const exists = ephemeralBypassDomains.has(norm) || isHostBypassed(norm, current.bypassDomains);
          if (ephemeralBypassDomains.has(norm)) {
            ephemeralBypassDomains.delete(norm);
          } else {
            ephemeralBypassDomains.add(norm);
          }
          return { ok: true, config: current, siteBypassed: !exists };
        }
        const exists = isHostBypassed(norm, current.bypassDomains);
        const bypassDomains = exists
          ? removeBypassRulesForHost(current.bypassDomains, norm)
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
        if (
          resolveBypassModifierHeld({
            tabId,
            windowId: sender.tab?.windowId ?? tab?.windowId,
            configuredModifier: config.bypassModifier,
            byTab: modifierHeldByTab,
            lastGlobal: lastGlobalModifier,
          })
        ) {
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
            ephemeral_session: Boolean(IS_INCOGNITO_CTX || sender.tab?.incognito || tab?.incognito),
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
        const isIncognito = Boolean(IS_INCOGNITO_CTX || tab?.incognito);
        const cookiesByOrigin = await collectCookiesByOrigin(msg.urls, tab, isIncognito);
        const batchHeaders: Record<string, string> = tab?.url
          ? { Referer: tab.url, "User-Agent": navigator.userAgent }
          : {};
        const items: AddDownloadParams[] = msg.urls.map((u) => {
          let origin = "";
          try {
            origin = new URL(u).origin;
          } catch {}
          return {
            url: u,
            source_page_url: msg.tabUrl ?? tab?.url ?? null,
            headers: batchHeaders,
            cookies: cookiesByOrigin.get(origin) ?? [],
            start_mode: "queue",
            ephemeral_session: isIncognito,
          };
        });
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
          const incognitoRehydrated =
            !known &&
            Boolean(sender.tab.incognito) &&
            isAllowedIncognitoMediaRehydration(msg.url, sender.tab.url);
          if (!known && !incognitoRehydrated) {
            return { ok: false, error: "requested media URL is not registered for this tab" };
          }
        }
        const cookies = await collectCookiesWithTabFallback(
          msg.url,
          tab,
          Boolean(tab?.incognito),
          tab?.url ?? null
        );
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
          const incognitoRehydrated =
            !registeredStream &&
            Boolean(sender.tab.incognito) &&
            isAllowedIncognitoMediaRehydration(msg.url, sender.tab.url);
          if (!registeredStream && !incognitoRehydrated) {
            return { ok: false, error: "requested media URL is not registered for this tab" };
          }
        }
        const cookies = await collectCookiesWithTabFallback(
          msg.url,
          tab,
          Boolean(tab?.incognito),
          tab?.url ?? null
        );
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
        if (IS_INCOGNITO_CTX || sender.tab?.incognito) {
          if (norm) ephemeralBypassDomains.add(norm);
          return { ok: true };
        }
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
const tabsInitPromise: Promise<void> = browser.tabs?.query
  ? browser.tabs
      .query({})
      .then((tabs) => {
        for (const t of tabs) updateTabIncognitoCache(t);
      })
      .catch(() => {})
  : Promise.resolve();
