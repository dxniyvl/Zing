export const FIREFOX_ADDON_ID = "zing@zing-dm.dev";

/**
 * Deterministic RSA-2048 SubjectPublicKeyInfo (DER base64) key for Chromium MV3 unpacked installs
 * so Chrome, Edge, and Brave always assign the canonical `CHROMIUM_EXTENSION_ID` matching the
 * registered Native Messaging Host `allowed_origins`.
 */
export const CHROMIUM_MANIFEST_KEY =
  "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAsqQz1Z43+6ys/fTxb0zP1eQLFW6liZmyOB9ve5kztd+hVWclZV+IsFf3r+gsx2lpzHwRWPAWh9wdNxKRKGLCG1/9N70NHLI1mov+zIRXboebHX4CR7n0ekT0DVgAuPhSVK9OaM34PmBr9u8wOGzAGJoaiL6DTkaPv8kX7Jv0ehexV3DUQNqK97sft/TGznq4/emqs2XotNl/8Pu6i7BswUUeU/eR0Me25kFNjcWtaaEkh5bCudLoh5IyN51G6caLt2mGX3SVOuyaLPLPHCoTA/OTUY+YgtmeNqIgjQTyEUT7gFZZpgjg0eRVc09pC2+nw4PgJKYQYAEDUluotDW+TwIDAQAB";

/** Canonical `[a-p]{32}` Chromium extension ID derived from SHA-256(DER(CHROMIUM_MANIFEST_KEY)). */
export const CHROMIUM_EXTENSION_ID = "flenmfgcogbmkpkofogapodpcohdbjhf";

/**
 * Single source of truth for generating valid Chromium MV3 (`chrome` for Chrome/Edge/Brave)
 * and Firefox WebExtension (`firefox`) manifests. Shared by `scripts/build.mjs` and tests.
 */
export function buildExtensionManifest(target) {
  const base = {
    manifest_version: 3,
    name: "Zing Download Manager",
    short_name: "Zing",
    version: "1.2.21",
    author: "dxniyvl",
    homepage_url: "https://github.com/dxniyvl/Zing",
    description:
      "Capture browser downloads, hand off session cookies/headers, and recover expired links seamlessly with Zing.",
    icons: {
      "32": "icons/32.png",
      "128": "icons/128.png",
    },
    action: {
      default_title: "Zing Download Manager",
      default_popup: "popup.html",
      default_icon: {
        "32": "icons/32.png",
        "128": "icons/128.png",
      },
    },
    permissions: [
      "downloads",
      "cookies",
      "contextMenus",
      "storage",
      "tabs",
      "webRequest",
      "nativeMessaging",
      "activeTab",
    ],
    host_permissions: ["<all_urls>"],
    content_scripts: [
      {
        matches: ["http://*/*", "https://*/*"],
        js: ["content.js"],
        run_at: "document_start",
        all_frames: true,
      },
    ],
  };

  if (target === "firefox") {
    return {
      ...base,
      background: {
        scripts: ["background.js"],
        type: "module",
      },
      browser_specific_settings: {
        gecko: {
          id: FIREFOX_ADDON_ID,
          strict_min_version: "140.0",
          data_collection_permissions: {
            required: ["none"],
          },
        },
      },
    };
  }

  return {
    ...base,
    incognito: "split",
    key: CHROMIUM_MANIFEST_KEY,
    background: {
      service_worker: "background.js",
      type: "module",
    },
  };
}
