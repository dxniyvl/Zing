import { describe, expect, it } from "vitest";
import type { LinkRefreshWatcherInfo } from "@zing/protocol";
import {
  buildExtensionManifest,
  CHROMIUM_EXTENSION_ID,
  CHROMIUM_MANIFEST_KEY,
  FIREFOX_ADDON_ID,
} from "../shared/manifest";
import {
  DEFAULT_EXTENSION_CONFIG,
  deduplicatePageLinks,
  extractUrlExtension,
  findMatchingRefreshWatcher,
  groupUrlsByOrigin,
  hostsShareSite,
  isAllowedIncognitoMediaRehydration,
  isHostBypassed,
  isMagnetUri,
  isTorrentCandidate,
  mergeDesktopInterceptionConfig,
  OBSERVED_WEBREQUEST_TYPES,
  parseExtensionList,
  removeBypassRulesForHost,
  resolveBypassModifierHeld,
  shouldFailClosedCookieQuery,
  shouldInterceptDownload,
  shouldPersistTabMedia,
  shouldSyncRefreshWatchersOnCandidate,
} from "../shared/rules";

describe("@zing/extension capture rules & bypasses", () => {
  it("intercepts configured archive/media/installer extensions and ignores web pages", () => {
    const zipDecision = shouldInterceptDownload(
      { url: "https://cdn.example.com/releases/zing-v1.zip", filename: "zing-v1.zip" },
      DEFAULT_EXTENSION_CONFIG,
      false
    );
    expect(zipDecision.intercept).toBe(true);
    expect(zipDecision.reason).toBe("matched_ext:zip");

    const htmlDecision = shouldInterceptDownload(
      { url: "https://example.com/index.html", filename: "index.html", mimeType: "text/html" },
      DEFAULT_EXTENSION_CONFIG,
      false
    );
    expect(htmlDecision.intercept).toBe(false);
    expect(htmlDecision.reason).toBe("extension_not_listed");
  });

  it("respects hold-Alt bypass modifier, global toggle, per-site bypass domains, and min file size", () => {
    const req = {
      url: "https://files.sub.example.org/build.iso",
      tabUrl: "https://example.org/downloads",
      filename: "build.iso",
      fileSize: 500_000,
    };

    // Holding Alt lets browser download natively
    expect(shouldInterceptDownload(req, DEFAULT_EXTENSION_CONFIG, true)).toEqual({
      intercept: false,
      reason: "bypass_modifier_held",
    });

    // Global capture disabled
    expect(
      shouldInterceptDownload(req, { ...DEFAULT_EXTENSION_CONFIG, enabled: false }, false)
    ).toEqual({
      intercept: false,
      reason: "capture_disabled",
    });

    // Per-site domain bypass (matches parent domain and subdomains)
    expect(isHostBypassed("files.sub.example.org", ["example.org"])).toBe(true);
    expect(
      shouldInterceptDownload(
        req,
        { ...DEFAULT_EXTENSION_CONFIG, bypassDomains: ["example.org"] },
        false
      )
    ).toEqual({
      intercept: false,
      reason: "site_bypassed",
    });

    // Minimum file size threshold
    expect(
      shouldInterceptDownload(
        req,
        { ...DEFAULT_EXTENSION_CONFIG, minFileSizeBytes: 1024 * 1024 },
        false
      )
    ).toEqual({
      intercept: false,
      reason: "below_min_size",
    });
  });

  it("prioritizes armed LinkRefreshWatchers even when bypass rules or size limits exist", () => {
    const watcher: LinkRefreshWatcherInfo = {
      download_id: "0195f3a4-1110-7b00-9f12-001122334455",
      source_page_url: "https://portal.example.com/account/files",
      filename: "backup-2026.7z",
      total_bytes: 4_000_000,
      etag: '"etag-1"',
      armed_at_ms: Date.now() - 1000,
      expires_at_ms: Date.now() + 60_000,
    };

    const match = findMatchingRefreshWatcher([watcher], {
      url: "https://edge-9.cdn.example.com/signed/backup-2026.7z?sig=new",
      tabUrl: "https://portal.example.com/account/files?ref=refresh",
      filename: "backup-2026.7z",
      totalBytes: 4_000_000,
    });
    expect(match?.download_id).toBe(watcher.download_id);

    // Even if domain is in bypassDomains, an armed refresh watcher intercepts to recover the file
    const decision = shouldInterceptDownload(
      {
        url: "https://edge-9.cdn.example.com/signed/backup-2026.7z?sig=new",
        tabUrl: "https://portal.example.com/account/files",
        filename: "backup-2026.7z",
        fileSize: 4_000_000,
      },
      { ...DEFAULT_EXTENSION_CONFIG, bypassDomains: ["example.com"] },
      false,
      [watcher]
    );
    expect(decision.intercept).toBe(true);
    expect(decision.matchedRefreshId).toBe(watcher.download_id);

    // Unrelated origin with matching filename must NOT match or hijack an armed refresh watcher
    const unrelatedMatch = findMatchingRefreshWatcher([watcher], {
      url: "https://evil.org/phish/backup-2026.7z",
      tabUrl: "https://evil.org/downloads",
      filename: "backup-2026.7z",
      totalBytes: 4_000_000,
    });
    expect(unrelatedMatch).toBeNull();
  });

  it("parses extension lists, resolves URL extensions, and deduplicates extracted page links", () => {
    expect(parseExtensionList(".ZIP, rar; 7z  MP4, zip")).toEqual(["zip", "rar", "7z", "mp4"]);
    expect(extractUrlExtension("https://cdn.test/path/movie.mkv?token=123#t=5")).toBe("mkv");

    const links = deduplicatePageLinks(
      [
        { href: "/files/a.zip", text: "Archive A" },
        { href: "https://example.com/files/a.zip#section", text: "Duplicate" },
        { href: "javascript:void(0)", text: "Ignore JS" },
        { href: "https://cdn.example.com/video.mp4", text: "4K Video" },
      ],
      "https://example.com/downloads/"
    );
    expect(links.length).toBe(2);
    expect(links[0].category).toBe("archives");
    expect(links[1].category).toBe("video");
  });

  it("handles .torrent MIME/extension capture, captureTorrents opt-out, bypass, and magnet validation", () => {
    expect(DEFAULT_EXTENSION_CONFIG.captureTorrents).toBe(true);
    expect(DEFAULT_EXTENSION_CONFIG.captureMagnets).toBe(true);

    // .torrent extension and application/x-bittorrent MIME are captured even below minFileSizeBytes
    const byExt = shouldInterceptDownload(
      {
        url: "https://releases.ubuntu.com/24.04/ubuntu.torrent",
        filename: "ubuntu.torrent",
        fileSize: 45_000,
      },
      { ...DEFAULT_EXTENSION_CONFIG, minFileSizeBytes: 5_000_000 },
      false
    );
    expect(byExt).toEqual({ intercept: true, reason: "matched_ext:torrent" });

    const byMime = shouldInterceptDownload(
      {
        url: "https://tracker.example.com/download?id=42",
        mimeType: "application/x-bittorrent",
      },
      DEFAULT_EXTENSION_CONFIG,
      false
    );
    expect(byMime).toEqual({
      intercept: true,
      reason: "matched_mime:application/x-bittorrent",
    });

    // Alt bypass suppresses .torrent interception
    expect(
      shouldInterceptDownload(
        { url: "https://releases.ubuntu.com/ubuntu.torrent" },
        DEFAULT_EXTENSION_CONFIG,
        true
      )
    ).toEqual({ intercept: false, reason: "bypass_modifier_held" });

    // captureTorrents == false returns torrents_disabled even when interceptExtensions is empty ("all")
    expect(
      shouldInterceptDownload(
        {
          url: "https://releases.ubuntu.com/ubuntu.torrent",
          mimeType: "application/x-bittorrent",
        },
        { ...DEFAULT_EXTENSION_CONFIG, captureTorrents: false, interceptExtensions: [] },
        false
      )
    ).toEqual({ intercept: false, reason: "torrents_disabled" });

    // Magnet URI validation & torrent candidate classifier
    expect(isMagnetUri("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567")).toBe(true);
    expect(isMagnetUri("magnet:?dn=missingxt")).toBe(false);
    expect(isMagnetUri("https://example.com/a.torrent")).toBe(false);
    expect(isTorrentCandidate("https://example.com/a.torrent")).toBe(true);
    expect(isTorrentCandidate("https://example.com/dl", "file.bin", "application/x-bittorrent")).toBe(true);
    expect(isTorrentCandidate("magnet:?xt=urn:btih:0123456789abcdef")).toBe(true);
  });
});

describe("@zing/extension Manifest V3 & Firefox Manifest Generation", () => {
  it("generates valid Chromium MV3 and Firefox WebExtension manifests with deterministic key", async () => {
    const chrome = buildExtensionManifest("chrome");
    expect(chrome.manifest_version).toBe(3);
    expect((chrome.background as Record<string, unknown>).service_worker).toBe("background.js");
    expect(chrome.permissions).toContain("nativeMessaging");
    expect(chrome.permissions).toContain("cookies");
    expect(chrome.permissions).toContain("downloads");
    expect(chrome.browser_specific_settings).toBeUndefined();
    expect(chrome.key).toBe(CHROMIUM_MANIFEST_KEY);

    // Deterministically verify SHA-256(DER(key)) -> canonical [a-p]{32} Chromium extension ID
    expect(CHROMIUM_EXTENSION_ID).toMatch(/^[a-p]{32}$/);
    const bin = atob(CHROMIUM_MANIFEST_KEY);
    const der = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) der[i] = bin.charCodeAt(i);
    const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", der));
    const derivedId = Array.from(digest.slice(0, 16))
      .flatMap((b) => [b >> 4, b & 0x0f])
      .map((nibble) => String.fromCharCode("a".charCodeAt(0) + nibble))
      .join("");
    expect(derivedId).toBe(CHROMIUM_EXTENSION_ID);

    const firefox = buildExtensionManifest("firefox");
    expect(firefox.manifest_version).toBe(3);
    expect((firefox.background as Record<string, unknown>).scripts).toEqual(["background.js"]);
    expect(firefox.key).toBeUndefined();
    expect(
      ((firefox.browser_specific_settings as Record<string, Record<string, unknown>>).gecko).id
    ).toBe(FIREFOX_ADDON_ID);
  });

  it("fails closed on Firefox Private/Container and incognito cookie queries when storeId is unresolved", () => {
    expect(
      shouldFailClosedCookieQuery({
        isFirefox: true,
        isIncognito: true,
        tab: null,
        storeId: undefined,
      })
    ).toBe(true);
    expect(
      shouldFailClosedCookieQuery({
        isFirefox: true,
        isIncognito: false,
        tab: null,
        storeId: undefined,
      })
    ).toBe(true);
    expect(
      shouldFailClosedCookieQuery({
        isFirefox: false,
        isIncognito: true,
        tab: null,
        storeId: undefined,
      })
    ).toBe(true);
    expect(
      shouldFailClosedCookieQuery({
        isFirefox: true,
        isIncognito: true,
        tab: null,
        storeId: "firefox-private",
      })
    ).toBe(false);
    expect(
      shouldFailClosedCookieQuery({
        isFirefox: true,
        isIncognito: false,
        tab: { incognito: false, cookieStoreId: "firefox-container-1" },
        storeId: "firefox-container-1",
      })
    ).toBe(false);
  });

  it("never matches persistent link-refresh watchers when incognito suppresses watcher list", () => {
    const watchers: LinkRefreshWatcherInfo[] = [
      {
        download_id: "01950000-0000-7000-8000-000000000001",
        source_page_url: "https://example.com/files",
        filename: "archive.zip",
        total_bytes: 10_000,
        etag: null,
        armed_at_ms: Date.now() - 1000,
        expires_at_ms: Date.now() + 60_000,
      },
    ];
    const normalDecision = shouldInterceptDownload(
      {
        url: "https://cdn.example.com/archive.zip?sig=new",
        tabUrl: "https://example.com/files",
        filename: "archive.zip",
        fileSize: 10_000,
      },
      DEFAULT_EXTENSION_CONFIG,
      false,
      watchers
    );
    expect(normalDecision.matchedRefreshId).toBe("01950000-0000-7000-8000-000000000001");

    const incognitoDecision = shouldInterceptDownload(
      {
        url: "https://cdn.example.com/archive.zip?sig=new",
        tabUrl: "https://example.com/files",
        filename: "archive.zip",
        fileSize: 10_000,
      },
      DEFAULT_EXTENSION_CONFIG,
      false,
      []
    );
    expect(incognitoDecision.matchedRefreshId).toBeUndefined();
  });

  it("includes xmlhttprequest and sub_frame in shared OBSERVED_WEBREQUEST_TYPES (AUD-034)", () => {
    expect(OBSERVED_WEBREQUEST_TYPES).toEqual([
      "main_frame",
      "sub_frame",
      "xmlhttprequest",
      "media",
      "other",
    ]);
  });

  it("enables all_frames content script and inherits Hold-to-Bypass across target=_blank tabs (AUD-063)", () => {
    const chrome = buildExtensionManifest("chrome");
    const firefox = buildExtensionManifest("firefox");
    const chromeScripts = chrome.content_scripts as Array<{ all_frames?: boolean }>;
    const firefoxScripts = firefox.content_scripts as Array<{ all_frames?: boolean }>;
    expect(chromeScripts[0].all_frames).toBe(true);
    expect(firefoxScripts[0].all_frames).toBe(true);

    const byTab = new Map([[10, { held: true, modifier: "alt" as const }]]);
    const lastGlobal = { held: true, modifier: "alt" as const, updatedAt: 1000, windowId: 1 };

    // New tab id=99 opened via target="_blank" in same window inherits modifier
    expect(
      resolveBypassModifierHeld({
        tabId: 99,
        windowId: 1,
        configuredModifier: "alt",
        byTab,
        lastGlobal,
        nowMs: 1500,
      })
    ).toBe(true);

    // Different browser window does not inherit
    expect(
      resolveBypassModifierHeld({
        tabId: 99,
        windowId: 2,
        configuredModifier: "alt",
        byTab,
        lastGlobal,
        nowMs: 1500,
      })
    ).toBe(false);

    // Expired released modifier past 1500ms grace window is rejected
    expect(
      resolveBypassModifierHeld({
        tabId: 99,
        windowId: 1,
        configuredModifier: "alt",
        byTab,
        lastGlobal: { held: false, modifier: "alt", updatedAt: 1000, windowId: 1 },
        nowMs: 3000,
      })
    ).toBe(false);
  });

  it("groups batch download URLs by target origin instead of reusing tab.url cookies (AUD-064)", () => {
    const grouped = groupUrlsByOrigin([
      "https://cdn1.example.com/a.zip",
      "https://cdn1.example.com/b.zip",
      "https://other.org/c.iso",
      "not-a-url",
    ]);
    expect(Array.from(grouped.keys())).toEqual([
      "https://cdn1.example.com",
      "https://other.org",
    ]);
    expect(grouped.get("https://cdn1.example.com")).toHaveLength(2);
    expect(grouped.get("https://other.org")).toEqual(["https://other.org/c.iso"]);
  });

  it("enforces fail-closed incognito persistence, MV3 idle pill recovery, and watcher sync without popup (AUD-065)", () => {
    const normalTabs = new Set([1]);
    const incognitoTabs = new Set([2]);
    // Confirmed normal tab persists; unknown cold-wake tab (3) and incognito tab (2) never persist
    expect(shouldPersistTabMedia(1, normalTabs, incognitoTabs)).toBe(true);
    expect(shouldPersistTabMedia(2, normalTabs, incognitoTabs)).toBe(false);
    expect(shouldPersistTabMedia(3, normalTabs, incognitoTabs)).toBe(false);

    // MV3 idle termination recovery for Incognito pill
    expect(
      isAllowedIncognitoMediaRehydration(
        "https://www.youtube.com/watch?v=abc123",
        "https://www.youtube.com/watch?v=abc123&t=12s"
      )
    ).toBe(true);
    expect(
      isAllowedIncognitoMediaRehydration(
        "https://cdn.example.net/video/clip.mp4?token=1",
        "https://example.com/player"
      )
    ).toBe(true);
    expect(
      isAllowedIncognitoMediaRehydration("file:///C:/Windows/win.ini", "https://example.com/")
    ).toBe(false);
    expect(
      isAllowedIncognitoMediaRehydration(
        "https://unrelated.example.net/page.html",
        "https://example.com/"
      )
    ).toBe(false);

    // Refresh watcher sync runs on cold start even when activeRefreshWatchers is initially empty
    expect(
      shouldSyncRefreshWatchersOnCandidate({
        isEphemeral: false,
        lastWatchersSyncMs: 0,
        nowMs: 100_000,
        ttlMs: 30_000,
        desktopOffline: false,
      })
    ).toBe(true);
    expect(
      shouldSyncRefreshWatchersOnCandidate({
        isEphemeral: true,
        lastWatchersSyncMs: 0,
        nowMs: 100_000,
        ttlMs: 30_000,
        desktopOffline: false,
      })
    ).toBe(false);
  });

  it("removes parent/suffix bypass rules for a subdomain and merges desktop interception config", () => {
    const cleaned = removeBypassRulesForHost(
      ["example.com", "*.example.com", "other.org"],
      "cdn.example.com"
    );
    expect(cleaned).toEqual(["other.org"]);
    expect(isHostBypassed("cdn.example.com", cleaned)).toBe(false);

    const merged = mergeDesktopInterceptionConfig(
      {
        ...DEFAULT_EXTENSION_CONFIG,
        bypassDomains: ["local.test"],
        interceptExtensions: ["zip"],
      },
      {
        bypass_domains: ["DesktopSite.org", "local.test"],
        capture_extensions: [".tar.gz", "zip"],
      }
    );
    expect(merged.bypassDomains).toEqual(["local.test", "desktopsite.org"]);
    expect(merged.interceptExtensions).toEqual(["zip", "tar.gz"]);
  });

  it("handles multi-label public suffixes accurately in hostsShareSite", () => {
    expect(hostsShareSite("cdn.site.com.au", "www.site.com.au")).toBe(true);
    expect(hostsShareSite("a.com.au", "b.com.au")).toBe(false);
    expect(hostsShareSite("dl.example.co.uk", "static.example.co.uk")).toBe(true);
    expect(hostsShareSite("alpha.co.uk", "beta.co.uk")).toBe(false);
  });
});
