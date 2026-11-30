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
  isHostBypassed,
  parseExtensionList,
  shouldInterceptDownload,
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
});
