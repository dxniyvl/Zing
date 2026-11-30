import browser from "webextension-polyfill";
import { isExtractorWatchUrl } from "../shared/media-sniffer";
import { deduplicatePageLinks } from "../shared/rules";
import type { BypassModifier, ExtensionMessage } from "../shared/types";
import { ZingMediaPill } from "./media-pill";

const mediaPill = new ZingMediaPill();

let lastHeld = false;
let lastMod: BypassModifier = "alt";

function reportModifier(held: boolean, modifier: BypassModifier) {
  if (held === lastHeld && modifier === lastMod) return;
  lastHeld = held;
  lastMod = modifier;
  try {
    void browser.runtime
      .sendMessage({
        type: "modifier_state",
        held,
        modifier,
      } satisfies ExtensionMessage)
      .catch(() => {});
  } catch {
    // Ignore when extension context reloads
  }
}

function activeModifierFromEvent(e: KeyboardEvent): { held: boolean; mod: BypassModifier } {
  if (e.ctrlKey && e.altKey) return { held: true, mod: "ctrl_alt" };
  if (e.altKey) return { held: true, mod: "alt" };
  if (e.shiftKey) return { held: true, mod: "shift" };
  return { held: false, mod: lastMod };
}

window.addEventListener(
  "keydown",
  (e) => {
    const { held, mod } = activeModifierFromEvent(e);
    if (held) reportModifier(true, mod);
  },
  { passive: true }
);

window.addEventListener(
  "keyup",
  (e) => {
    const { held, mod } = activeModifierFromEvent(e);
    reportModifier(held, mod);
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

browser.runtime.onMessage.addListener((raw: unknown) => {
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
    try {
      void browser.runtime
        .sendMessage({
          type: "page_url_changed",
          url: href,
          title: document.title || undefined,
        } satisfies ExtensionMessage)
        .catch(() => {});
    } catch {
      // Ignore when extension context reloads
    }
  }
}

window.addEventListener("yt-navigate-finish", notifyPageUrlIfChanged, { passive: true });
window.addEventListener("popstate", notifyPageUrlIfChanged, { passive: true });
window.addEventListener("hashchange", notifyPageUrlIfChanged, { passive: true });

if (typeof MutationObserver !== "undefined") {
  const titleTarget = document.querySelector("title") ?? document.head ?? document.documentElement;
  if (titleTarget) {
    const navObserver = new MutationObserver(() => {
      if (window.location.href !== lastReportedPageUrl) {
        notifyPageUrlIfChanged();
      }
    });
    navObserver.observe(titleTarget, { childList: true, subtree: true, characterData: true });
  }
}

notifyPageUrlIfChanged();

// Hydrate any streams already detected before content script finished loading
void browser.runtime
  .sendMessage({ type: "get_tab_media_streams" } satisfies ExtensionMessage)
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
