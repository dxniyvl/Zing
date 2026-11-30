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
  buildFallbackManifestSummary,
  classifyMediaRequest,
  inferProgressiveExtension,
  isExtractorWatchUrl,
  normalizeExtractorWatchUrl,
  parseContentRangeTotalBytes,
} from "../shared/media-sniffer";
import { nativeHost } from "../shared/native";
import {
  DEFAULT_EXTENSION_CONFIG,
  isHostBypassed,
  normalizeDomain,
  shouldInterceptDownload,
} from "../shared/rules";
import type {
  BypassModifier,
  ExtensionConfig,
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
const TAB_MEDIA_SESSION_KEY = "zing.ext.tab_media";
const modifierHeldByTab = new Map<number, { held: boolean; modifier: BypassModifier }>();
const processedDownloadIds = new Set<number>();
const mediaStreamsByTab = new Map<number, Map<string, MediaManifestSummary>>();
const incognitoTabIds = new Set<number>();
const mediaMimeByUrl = new Map<string, { mime: string; tabId: number }>();
const inFlightMediaKeys = new Set<string>();
let mediaSessionHydrated = false;
let cachedDesktopTheme = "system";
let cachedDesktopAccent = "#71717A";
let lastAppearanceRefreshMs = 0;
let persistSessionTimer: ReturnType<typeof setTimeout> | null = null;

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

function persistTabMediaStreams(): Promise<void> {
  if (persistSessionTimer !== null) {
    clearTimeout(persistSessionTimer);
  }
  return new Promise((resolve) => {
    persistSessionTimer = setTimeout(() => {
      persistSessionTimer = null;
      const session = getSessionStorage();
      if (!session) {
        resolve();
        return;
      }
      const serialized: Record<string, Array<[string, MediaManifestSummary]>> = {};
      for (const [tabId, map] of mediaStreamsByTab.entries()) {
        // Never persist Incognito / Private Window media URLs or titles into browser.storage.session.
        if (incognitoTabIds.has(tabId)) continue;
        if (map.size > 0) {
          serialized[String(tabId)] = Array.from(map.entries());
        }
      }
      session
        .set({ [TAB_MEDIA_SESSION_KEY]: serialized })
        .catch(() => {})
        .finally(resolve);
    }, 350);
  });
}

function addStreamToTabMap(
  tabMap: Map<string, MediaManifestSummary>,
  url: string,
  summary: MediaManifestSummary
) {
  tabMap.set(url, summary);
  while (tabMap.size > MAX_STREAMS_PER_TAB) {
    const oldest = tabMap.keys().next().value;
    if (oldest) tabMap.delete(oldest);
    else break;
  }
}

async function refreshDesktopAppearanceCache(): Promise<void> {
  const now = Date.now();
  if (now - lastAppearanceRefreshMs < APPEARANCE_CACHE_TTL_MS) return;
  lastAppearanceRefreshMs = now;
  try {
    const status = await nativeHost.getStatus();
    if (status?.theme) cachedDesktopTheme = status.theme;
    if (status?.accent_hex) cachedDesktopAccent = status.accent_hex;
  } catch {
    // Keep last known theme/accent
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

    const headerEntry = recentHeaders.get(details.url);
    const cookies = await collectCookiesForUrl(details.url, tab.cookieStoreId);

    let summary: MediaManifestSummary;
    if (streamKind === "hls" || streamKind === "dash") {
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
        summary = buildFallbackManifestSummary(details.url, streamKind, tab.title, effectiveLength);
      }
    } else {
      summary = buildFallbackManifestSummary(details.url, streamKind, tab.title, effectiveLength);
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

async function probeExtractorWatchPage(
  tabId: number,
  rawUrl: string,
  titleHint?: string | null
) {
  if (tabId < 0 || !isExtractorWatchUrl(rawUrl)) return;
  const normalizedUrl = normalizeExtractorWatchUrl(rawUrl);

  const flightKey = `${tabId}:extractor:${normalizedUrl}`;
  if (inFlightMediaKeys.has(flightKey)) return;
  inFlightMediaKeys.add(flightKey);

  try {
    await hydrateTabMediaStreams();
    let tabMap = mediaStreamsByTab.get(tabId);
    if (tabMap?.has(normalizedUrl)) {
      await notifyTabMediaStreams(tabId);
      return;
    }

    let tab: Tabs.Tab | null = null;
    try {
      tab = await browser.tabs.get(tabId);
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

    const cookies = await collectCookiesForUrl(rawUrl, tab.cookieStoreId);
    const headers: Record<string, string> = {
      Referer: rawUrl,
      "User-Agent": navigator.userAgent,
    };

    const summary = await nativeHost.reportMediaStream({
      tab_id: tabId,
      tab_url: rawUrl,
      page_title: titleHint ?? tab.title ?? null,
      manifest_url: normalizedUrl,
      stream_type: "extractor",
      mime_type: null,
      content_length: null,
      headers,
      cookies,
      ephemeral_session: Boolean(tab.incognito),
    });

    // Guard against stale results if the user navigated to a different video while yt-dlp probed.
    try {
      const latestTab = await browser.tabs.get(tabId);
      if (latestTab.url && normalizeExtractorWatchUrl(latestTab.url) !== normalizedUrl) {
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
    if (tab.incognito) {
      incognitoTabIds.add(tabId);
    }
    addStreamToTabMap(tabMap, normalizedUrl, summary);
    void persistTabMediaStreams();
    void refreshDesktopAppearanceCache();
    await updateTabBadge(tabId);
    await notifyTabMediaStreams(tabId);
  } catch {
    // Desktop disconnected or yt-dlp unavailable — fail silently so the user isn't shown broken pills.
  } finally {
    inFlightMediaKeys.delete(flightKey);
  }
}

function purgeTabTransientCaches(tabId: number) {
  for (const [url, entry] of recentHeaders.entries()) {
    if (entry.tabId === tabId) recentHeaders.delete(url);
  }
  for (const [url, entry] of mediaMimeByUrl.entries()) {
    if (entry.tabId === tabId) mediaMimeByUrl.delete(url);
  }
}

browser.tabs.onRemoved.addListener((tabId) => {
  mediaStreamsByTab.delete(tabId);
  incognitoTabIds.delete(tabId);
  modifierHeldByTab.delete(tabId);
  purgeTabTransientCaches(tabId);
  void persistTabMediaStreams();
});

browser.tabs.onUpdated.addListener((tabId, changeInfo, tab) => {
  if (changeInfo.url) {
    mediaStreamsByTab.delete(tabId);
    void persistTabMediaStreams();
    void updateTabBadge(tabId);
    void notifyTabMediaStreams(tabId);
    if (isExtractorWatchUrl(changeInfo.url)) {
      void probeExtractorWatchPage(tabId, changeInfo.url, tab?.title ?? null);
    }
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

async function syncRefreshWatchers(): Promise<LinkRefreshWatcherInfo[]> {
  try {
    const res = await nativeHost.getRefreshWatchers();
    activeRefreshWatchers = res.watchers ?? [];
  } catch {
    // Desktop may be closed or disconnected; keep empty safely
  }
  return activeRefreshWatchers;
}

/** Captures Referer, Origin, User-Agent, Accept-Language, and Authorization for handoff to Zing. */
function recordRequestHeaders(
  url: string,
  tabId: number,
  headers?: WebRequest.HttpHeaders | chrome.webRequest.HttpHeader[]
) {
  if (!headers || headers.length === 0) return;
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
  recentHeaders.delete(url);
  recentHeaders.set(url, { headers: captured, tabId, capturedAt: now });
  if (recentHeaders.size > HEADER_CACHE_MAX) {
    const oldestKey = recentHeaders.keys().next().value;
    if (oldestKey) recentHeaders.delete(oldestKey);
  }
}

async function collectCookiesForUrl(
  url: string,
  cookieStoreId?: string
): Promise<CookieSpec[]> {
  try {
    const query: Cookies.GetAllDetailsType = { url };
    if (cookieStoreId) query.storeId = cookieStoreId;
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

async function resolveActiveTab(): Promise<Tabs.Tab | null> {
  try {
    const tabs = await browser.tabs.query({ active: true, lastFocusedWindow: true });
    return tabs[0] ?? null;
  } catch {
    return null;
  }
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

  const config = await loadConfig();
  await syncRefreshWatchers();

  const headerEntry = recentHeaders.get(effectiveUrl) ?? recentHeaders.get(item.url);
  let tab: Tabs.Tab | null = null;
  if (headerEntry && headerEntry.tabId >= 0) {
    try {
      tab = await browser.tabs.get(headerEntry.tabId);
    } catch {}
  }
  if (!tab) {
    tab = await resolveActiveTab();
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
  const cookies = await collectCookiesForUrl(effectiveUrl, tab?.cookieStoreId);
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
      await syncRefreshWatchers();
    } else {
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
        ui_behavior: "auto_start",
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
  const cookies = await collectCookiesForUrl(url, tab?.cookieStoreId);
  const headers: Record<string, string> = {};
  if (tab?.url) headers["Referer"] = tab.url;

  await nativeHost.interceptDownload({
    url,
    tab_url: tab?.url ?? null,
    tab_title: tab?.title ?? null,
    referrer: tab?.url ?? null,
    user_agent: navigator.userAgent,
    request_headers: headers,
    cookies,
    ephemeral_session: Boolean(tab?.incognito),
    ui_behavior: "auto_start",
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
  "sub_frame",
  "xmlhttprequest",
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

browser.contextMenus.onClicked.addListener((info, tab) => {
  if (info.menuItemId === "zing-download-link") {
    const targetUrl = info.linkUrl || info.srcUrl;
    if (targetUrl) {
      sendSingleUrlFromContext(targetUrl, tab).catch(() => {});
    }
  } else if (info.menuItemId === "zing-download-all" && tab?.id != null) {
    extractLinksFromTab(tab.id)
      .then(async (links) => {
        if (links.length === 0) return;
        const cookies = tab.url
          ? await collectCookiesForUrl(tab.url, tab.cookieStoreId)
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
        await nativeHost.addBatch(items);
      })
      .catch(() => {});
  }
});

browser.runtime.onMessage.addListener((raw: unknown, sender: Runtime.MessageSender) => {
  const msg = raw as ExtensionMessage;
  if (!msg || typeof msg !== "object" || !("type" in msg)) return undefined;

  if (msg.type === "modifier_state") {
    if (sender.tab?.id != null) {
      modifierHeldByTab.set(sender.tab.id, { held: msg.held, modifier: msg.modifier });
    }
    return undefined;
  }

  return (async () => {
    switch (msg.type) {
      case "get_popup_state": {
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
        try {
          desktop = await nativeHost.getStatus();
          activeRefreshWatchers = desktop.refresh_watchers ?? [];
        } catch {
          desktop = null;
        }
        await hydrateTabMediaStreams();
        if (desktop?.theme) cachedDesktopTheme = desktop.theme;
        if (desktop?.accent_hex) cachedDesktopAccent = desktop.accent_hex;
        const mediaStreams =
          tab?.id != null ? Array.from(mediaStreamsByTab.get(tab.id)?.values() ?? []) : [];
        const state: PopupState = {
          config,
          currentHost: host,
          currentTabId: tab?.id ?? null,
          currentTabUrl: tab?.url ?? null,
          siteBypassed: isHostBypassed(host, config.bypassDomains),
          desktop,
          refreshWatchers: activeRefreshWatchers,
          mediaStreams,
        };
        return state;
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
          ? await collectCookiesForUrl(tab.url, tab.cookieStoreId)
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
        const res = await nativeHost.addBatch(items);
        return { ok: true, count: res.added_ids.length };
      }

      case "page_url_changed": {
        const tabId = sender.tab?.id;
        if (tabId == null) return { ok: false };
        await hydrateTabMediaStreams();
        const existing = mediaStreamsByTab.get(tabId);
        const normNext = normalizeExtractorWatchUrl(msg.url);
        if (!existing?.has(normNext)) {
          mediaStreamsByTab.delete(tabId);
          await persistTabMediaStreams();
          await updateTabBadge(tabId);
          await notifyTabMediaStreams(tabId);
        }
        if (isExtractorWatchUrl(msg.url)) {
          void probeExtractorWatchPage(tabId, msg.url, msg.title ?? sender.tab?.title ?? null);
        }
        return { ok: true };
      }

      case "get_tab_media_streams": {
        await hydrateTabMediaStreams();
        const tabId = sender.tab?.id;
        const config = await loadConfig();
        const streams =
          tabId != null && config.showMediaPill
            ? Array.from(mediaStreamsByTab.get(tabId)?.values() ?? [])
            : [];
        if (
          tabId != null &&
          streams.length === 0 &&
          sender.tab?.url &&
          isExtractorWatchUrl(sender.tab.url)
        ) {
          void probeExtractorWatchPage(tabId, sender.tab.url, sender.tab.title ?? null);
        }
        return {
          streams,
          showMediaPill: config.showMediaPill,
          accentHex: cachedDesktopAccent,
          theme: cachedDesktopTheme,
        };
      }

      case "download_media_stream": {
        const tab = sender.tab ?? (await resolveActiveTab());
        const cookies = await collectCookiesForUrl(msg.url, tab?.cookieStoreId);
        const headerEntry = recentHeaders.get(msg.url);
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

      case "dismiss_media_pill_site": {
        const current = await loadConfig();
        const norm = normalizeDomain(msg.host);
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
