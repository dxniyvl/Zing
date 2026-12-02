import { isExtractorWatchUrl } from "../shared/media-sniffer";
import { deduplicatePageLinks, isHostBypassed, isMagnetUri } from "../shared/rules";
import type { BypassModifier, ExtensionConfig, ExtensionMessage } from "../shared/types";
import { ZingMediaPill } from "./media-pill";
import {
  addRuntimeMessageListener,
  getLocalStorageKey,
  onLocalStorageChanged,
  sendRuntimeMessage,
} from "./runtime";

const CONFIG_STORAGE_KEY = "zing.ext.config";
const mediaPill = new ZingMediaPill();

let configuredBypassModifier: BypassModifier = "alt";
let extEnabled = true;
let captureMagnets = true;
let bypassDomains: string[] = [];
let lastHeld = false;
let lastMod: BypassModifier = "alt";

function applyContentConfig(raw: unknown) {
  const cfg = raw as Partial<ExtensionConfig> | undefined;
  if (!cfg || typeof cfg !== "object") return;
  if (typeof cfg.enabled === "boolean") extEnabled = cfg.enabled;
  if (typeof cfg.captureMagnets === "boolean") captureMagnets = cfg.captureMagnets;
  if (Array.isArray(cfg.bypassDomains)) bypassDomains = cfg.bypassDomains;
  if (cfg.bypassModifier) {
    configuredBypassModifier = cfg.bypassModifier;
    if (configuredBypassModifier === "none" && lastHeld) {
      reportModifier(false, lastMod);
    }
  }
}

void getLocalStorageKey(CONFIG_STORAGE_KEY).then(applyContentConfig);
onLocalStorageChanged(CONFIG_STORAGE_KEY, applyContentConfig);

function isEditableTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  const tag = target.tagName;
  return (
    tag === "INPUT" ||
    tag === "TEXTAREA" ||
    tag === "SELECT" ||
    target.isContentEditable
  );
}

function reportModifier(held: boolean, modifier: BypassModifier) {
  if (held === lastHeld && modifier === lastMod) return;
  lastHeld = held;
  lastMod = modifier;
  void sendRuntimeMessage({
    type: "modifier_state",
    held,
    modifier,
  } satisfies ExtensionMessage);
}

function isConfiguredModifierHeld(e: KeyboardEvent | MouseEvent): boolean {
  switch (configuredBypassModifier) {
    case "ctrl_alt":
      return e.ctrlKey && e.altKey;
    case "alt":
      return e.altKey && !e.ctrlKey;
    case "shift":
      return e.shiftKey;
    case "none":
    default:
      return false;
  }
}

document.addEventListener(
  "click",
  (e) => {
    if (!e.isTrusted) return;
    if (e.defaultPrevented || e.button !== 0 || e.ctrlKey || e.metaKey) return;
    if (isConfiguredModifierHeld(e) || e.shiftKey) return;
    if (!extEnabled || !captureMagnets) return;
    if (isHostBypassed(window.location.hostname, bypassDomains)) return;

    const targetEl = e.target instanceof Element ? e.target : null;
    const anchor = targetEl?.closest("a[href]") as HTMLAnchorElement | null;
    if (!anchor || !anchor.href || !isMagnetUri(anchor.href)) return;

    const magnetHref = anchor.href;
    e.preventDefault();
    void sendRuntimeMessage({
      type: "capture_magnet",
      url: magnetHref,
      pageUrl: window.location.href,
    } satisfies ExtensionMessage)
      .then((raw) => {
        const res = raw as { ok?: boolean; fallback?: boolean } | undefined;
        if (!res || res.ok !== true || res.fallback) {
          window.location.assign(magnetHref);
        }
      })
      .catch(() => {
        window.location.assign(magnetHref);
      });
  },
  { capture: true }
);

window.addEventListener(
  "keydown",
  (e) => {
    if (configuredBypassModifier === "none" || isEditableTarget(e.target)) return;
    if (isConfiguredModifierHeld(e)) {
      reportModifier(true, configuredBypassModifier);
    }
  },
  { passive: true }
);

window.addEventListener(
  "keyup",
  (e) => {
    if (!lastHeld) return;
    if (!isConfiguredModifierHeld(e)) {
      reportModifier(false, lastMod);
    }
  },
  { passive: true }
);

window.addEventListener(
  "blur",
  () => {
    if (lastHeld) reportModifier(false, lastMod);
  },
  { passive: true }
);

addRuntimeMessageListener((raw: unknown) => {
  const msg = raw as ExtensionMessage;
  if (!msg) return undefined;

  if (msg.type === "media_streams_updated") {
    mediaPill.update(msg.streams, {
      theme: msg.theme,
      accentHex: msg.accentHex,
    });
    return undefined;
  }

  if (msg.type !== "extract_page_links") return undefined;

  const collected: Array<{ href: string; text?: string }> = [];

  document.querySelectorAll<HTMLAnchorElement>("a[href]").forEach((el) => {
    if (el.href) {
      collected.push({ href: el.href, text: el.textContent ?? "" });
    }
  });
  document
    .querySelectorAll<HTMLElement>("video[src], audio[src], source[src]")
    .forEach((el) => {
      const src = el.getAttribute("src");
      if (src) collected.push({ href: src, text: el.tagName.toLowerCase() });
    });

  const links = deduplicatePageLinks(collected, window.location.href);
  return Promise.resolve({ links });
});

// Track SPA navigations (e.g. YouTube `yt-navigate-finish` / `history.pushState`) so the
// floating video pill updates immediately without full page reloads.
let lastReportedPageUrl = "";
function notifyPageUrlIfChanged() {
  const href = window.location.href;
  if (href === lastReportedPageUrl) return;
  const prevWasExtractor = lastReportedPageUrl !== "" && isExtractorWatchUrl(lastReportedPageUrl);
  lastReportedPageUrl = href;
  if (isExtractorWatchUrl(href) || prevWasExtractor) {
    void sendRuntimeMessage({
      type: "page_url_changed",
      url: href,
      title: document.title || undefined,
    } satisfies ExtensionMessage);
  }
}

window.addEventListener("yt-navigate-finish", notifyPageUrlIfChanged, { passive: true });
window.addEventListener("popstate", notifyPageUrlIfChanged, { passive: true });
window.addEventListener("hashchange", notifyPageUrlIfChanged, { passive: true });

// Never attach a MutationObserver to `document.documentElement` at `document_start`:
// wait until `<title>` exists and observe strictly `<title>` (no `subtree: true`).
let navObserver: MutationObserver | null = null;
function attachTitleNavObserver() {
  if (navObserver || typeof MutationObserver === "undefined") return;
  const titleEl = document.querySelector("title");
  if (!titleEl) return;
  navObserver = new MutationObserver(() => {
    if (window.location.href !== lastReportedPageUrl) {
      notifyPageUrlIfChanged();
    }
  });
  navObserver.observe(titleEl, { childList: true, characterData: true });
}

if (document.readyState === "loading") {
  document.addEventListener("DOMContentLoaded", attachTitleNavObserver, { once: true });
} else {
  attachTitleNavObserver();
}

function hydrateTabMediaStreams() {
  void sendRuntimeMessage({ type: "get_tab_media_streams" } satisfies ExtensionMessage)
    .then((res) => {
      const data = res as
        | {
            streams?: Parameters<ZingMediaPill["update"]>[0];
            showMediaPill?: boolean;
            theme?: string;
            accentHex?: string;
          }
        | undefined;
      if (data?.showMediaPill !== false && Array.isArray(data?.streams) && data.streams.length > 0) {
        mediaPill.update(data.streams, { theme: data.theme, accentHex: data.accentHex });
      }
    })
    .catch(() => {});
}

window.addEventListener(
  "pagehide",
  () => {
    navObserver?.disconnect();
    navObserver = null;
    mediaPill.destroy();
  },
  { passive: true }
);

window.addEventListener(
  "pageshow",
  (ev) => {
    if (ev.persisted) {
      attachTitleNavObserver();
      notifyPageUrlIfChanged();
      hydrateTabMediaStreams();
    }
  },
  { passive: true }
);

notifyPageUrlIfChanged();

// Hydrate any streams already detected before content script finished loading
hydrateTabMediaStreams();
