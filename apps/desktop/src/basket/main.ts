import { Channel, invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { readText } from "@tauri-apps/plugin-clipboard-manager";
import type { AppearanceState, AppSettings, ProgressTick, ServerEvent } from "@zing/protocol";
import { applyAccentToDocument, DEFAULT_ACCENT_HEX } from "../lib/accent";
import { formatSpeed } from "../lib/format";
import zingIconUrl from "../assets/zing-icon.png";
import "./basket.css";

type LocaleCode = "en" | "es" | "fr" | "ur";

interface BasketStrings {
  idle: string;
  dropHint: string;
  openZing: string;
  pasteUrl: string;
  pauseAll: string;
  hide: string;
  active: string;
}

const BASKET_I18N: Record<LocaleCode, BasketStrings> = {
  en: {
    idle: "IDLE",
    dropHint: "Drop URL",
    openZing: "Open Zing",
    pasteUrl: "Paste URL",
    pauseAll: "Pause All",
    hide: "Hide Basket",
    active: "active",
  },
  es: {
    idle: "INACTIVO",
    dropHint: "Soltar URL",
    openZing: "Abrir Zing",
    pasteUrl: "Pegar URL",
    pauseAll: "Pausar Todo",
    hide: "Ocultar Cesta",
    active: "activas",
  },
  fr: {
    idle: "INACTIF",
    dropHint: "Déposer URL",
    openZing: "Ouvrir Zing",
    pasteUrl: "Coller URL",
    pauseAll: "Tout Mettre en Pause",
    hide: "Masquer le Panier",
    active: "actifs",
  },
  ur: {
    idle: "خالی",
    dropHint: "لنک ڈراپ کریں",
    openZing: "Zing کھولیں",
    pasteUrl: "لنک پیسٹ کریں",
    pauseAll: "سب روکیں",
    hide: "باسکٹ چھپائیں",
    active: "فعال",
  },
};

function normalizeBasketLocale(code?: string | null): LocaleCode {
  if (code === "es" || code === "fr" || code === "ur") return code;
  return "en";
}

class BasketSpeedAverager {
  private displayBps = 0;
  private windowStartMs: number | null = null;
  private sum = 0;
  private count = 0;

  sample(bps: number, tickMs: number): number {
    if (this.windowStartMs === null) {
      if (bps > 0) {
        this.displayBps = Math.round(bps);
        this.windowStartMs = tickMs;
        this.sum = 0;
        this.count = 0;
      } else {
        this.displayBps = 0;
      }
      return this.displayBps;
    }
    if (tickMs < this.windowStartMs) {
      this.windowStartMs = tickMs;
      this.sum = 0;
      this.count = 0;
    }
    this.sum += bps;
    this.count += 1;
    if (tickMs - this.windowStartMs >= 1000) {
      this.displayBps = Math.round(this.sum / this.count);
      this.sum = 0;
      this.count = 0;
      this.windowStartMs = this.displayBps > 0 ? tickMs : null;
    }
    return this.displayBps;
  }

  reset(): void {
    this.displayBps = 0;
    this.windowStartMs = null;
    this.sum = 0;
    this.count = 0;
  }
}

const SVG_ARROW_DOWN =
  '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 17V3"/><path d="m6 11 6 6 6-6"/><path d="M19 21H5"/></svg>';
const SVG_FOLDER_OPEN =
  '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m6 14 1.5-2.9A2 2 0 0 1 9.24 10H20a2 2 0 0 1 1.94 2.5l-1.54 6a2 2 0 0 1-1.95 1.5H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h3.9a2 2 0 0 1 1.69.9l.81 1.2a2 2 0 0 0 1.67.9H18a2 2 0 0 1 2 2v2"/></svg>';
const SVG_CLIPBOARD_PASTE =
  '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M15 2H9a1 1 0 0 0-1 1v2c0 .6.4 1 1 1h6c.6 0 1-.4 1-1V3c0-.6-.4-1-1-1Z"/><path d="M8 4H6a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2M16 4h2a2 2 0 0 1 2 2v2M11 14h10"/><path d="m17 10 4 4-4 4"/></svg>';
const SVG_PAUSE =
  '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="14" y="4" width="4" height="16" rx="1"/><rect x="6" y="4" width="4" height="16" rx="1"/></svg>';
const SVG_EYE_OFF =
  '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M10.733 5.076a10.744 10.744 0 0 1 11.205 6.575 1 1 0 0 1 0 .696 10.747 10.747 0 0 1-1.444 2.49"/><path d="M14.084 14.158a3 3 0 0 1-4.242-4.242"/><path d="M17.479 17.499a10.75 10.75 0 0 1-15.417-5.151 1 1 0 0 1 0-.696 10.75 10.75 0 0 1 4.446-5.143"/><path d="m2 2 20 20"/></svg>';

function mountDropBasket(): void {
  const root = document.getElementById("root");
  if (!root) return;

  root.innerHTML = `
    <div class="basket-shell">
      <div class="basket-pill" data-tauri-drag-region>
        <span class="basket-ring" aria-hidden="true"></span>
        <div class="basket-glyph" data-tauri-drag-region>
          <span class="basket-drop-icon">${SVG_ARROW_DOWN}</span>
          <img alt="Zing" draggable="false" data-tauri-drag-region />
        </div>
        <div class="basket-readout" data-tauri-drag-region>
          <div class="basket-speed"></div>
          <div class="basket-active"></div>
        </div>
        <div class="basket-track"><div class="basket-fill"></div></div>
      </div>
      <div class="basket-menu" role="menu">
        <button type="button" class="basket-menu-btn" data-action="open">${SVG_FOLDER_OPEN}</button>
        <button type="button" class="basket-menu-btn" data-action="paste">${SVG_CLIPBOARD_PASTE}</button>
        <button type="button" class="basket-menu-btn" data-action="pause">${SVG_PAUSE}</button>
        <button type="button" class="basket-menu-btn is-danger" data-action="hide">${SVG_EYE_OFF}</button>
      </div>
    </div>
  `;

  const shellEl = root.querySelector(".basket-shell") as HTMLDivElement;
  const pillEl = root.querySelector(".basket-pill") as HTMLDivElement;
  const imgEl = root.querySelector(".basket-glyph img") as HTMLImageElement;
  const speedEl = root.querySelector(".basket-speed") as HTMLDivElement;
  const activeEl = root.querySelector(".basket-active") as HTMLDivElement;
  const fillEl = root.querySelector(".basket-fill") as HTMLDivElement;
  const menuEl = root.querySelector(".basket-menu") as HTMLDivElement;
  const btnOpen = root.querySelector('[data-action="open"]') as HTMLButtonElement;
  const btnPaste = root.querySelector('[data-action="paste"]') as HTMLButtonElement;
  const btnPause = root.querySelector('[data-action="pause"]') as HTMLButtonElement;
  const btnHide = root.querySelector('[data-action="hide"]') as HTMLButtonElement;

  imgEl.src = zingIconUrl;

  let strings = BASKET_I18N.en;
  let globalBps = 0;
  let activeCount = 0;
  let dragging = false;
  let pulseTimer: number | null = null;
  const speedAvg = new BasketSpeedAverager();

  const renderReadout = () => {
    pillEl.classList.toggle("is-dragging", dragging);
    if (dragging) {
      speedEl.textContent = strings.dropHint;
      activeEl.style.display = "none";
      return;
    }
    speedEl.textContent =
      activeCount > 0 || globalBps > 0 ? formatSpeed(globalBps) : strings.idle;
    if (activeCount > 0) {
      activeEl.textContent = `${activeCount} ${strings.active}`;
      activeEl.style.display = "block";
    } else {
      activeEl.style.display = "none";
    }
  };

  const applyLocaleStrings = (loc: LocaleCode) => {
    strings = BASKET_I18N[loc];
    document.documentElement.lang = loc;
    document.documentElement.dir = loc === "ur" ? "rtl" : "ltr";
    btnOpen.title = strings.openZing;
    btnPaste.title = strings.pasteUrl;
    btnPause.title = strings.pauseAll;
    btnHide.title = strings.hide;
    renderReadout();
  };

  const triggerPulse = () => {
    pillEl.classList.remove("is-pulse");
    // Force reflow so rapid consecutive drops restart the CSS pulse cleanly
    void pillEl.offsetWidth;
    pillEl.classList.add("is-pulse");
    if (pulseTimer !== null) window.clearTimeout(pulseTimer);
    pulseTimer = window.setTimeout(() => {
      pulseTimer = null;
      pillEl.classList.remove("is-pulse");
    }, 550);
  };

  const setMenuOpen = (open: boolean) => {
    menuEl.classList.toggle("is-open", open);
  };

  applyLocaleStrings("en");

  shellEl.addEventListener("dragover", (e) => {
    e.preventDefault();
    if (e.dataTransfer) e.dataTransfer.dropEffect = "copy";
    if (!dragging) {
      dragging = true;
      renderReadout();
    }
  });

  shellEl.addEventListener("dragleave", () => {
    dragging = false;
    renderReadout();
  });

  shellEl.addEventListener("drop", (e) => {
    e.preventDefault();
    dragging = false;
    renderReadout();
    if (!e.dataTransfer) return;
    const uriList = e.dataTransfer.getData("text/uri-list");
    const plain = e.dataTransfer.getData("text/plain");
    const html = e.dataTransfer.getData("text/html");
    const payload = [uriList, plain, html].filter(Boolean).join("\n");
    if (payload.trim()) {
      triggerPulse();
      invoke("dispatch_dropped_payload", { rawText: payload, filePaths: null }).catch(() => {});
    }
  });

  shellEl.addEventListener("dblclick", () => {
    invoke("open_main_window", { action: null }).catch(() => {});
  });

  shellEl.addEventListener("contextmenu", (e) => {
    e.preventDefault();
    setMenuOpen(!menuEl.classList.contains("is-open"));
  });

  btnOpen.addEventListener("click", () => {
    setMenuOpen(false);
    invoke("open_main_window", { action: null }).catch(() => {});
  });

  btnPaste.addEventListener("click", async () => {
    setMenuOpen(false);
    try {
      const text = await readText();
      if (text?.trim()) {
        triggerPulse();
        await invoke("dispatch_dropped_payload", { rawText: text, filePaths: null });
      }
    } catch {
      await invoke("open_main_window", { action: "add_url" }).catch(() => {});
    }
  });

  btnPause.addEventListener("click", () => {
    setMenuOpen(false);
    invoke("rpc_call", { method: "download.pause_all", params: {} }).catch(() => {});
  });

  btnHide.addEventListener("click", () => {
    setMenuOpen(false);
    invoke("set_basket_visible", { visible: false }).catch(() => {});
  });

  if (typeof window === "undefined" || !("__TAURI_INTERNALS__" in window)) {
    return;
  }

  const syncSettings = async () => {
    try {
      const [s, appearance] = await Promise.all([
        invoke<AppSettings>("rpc_call", { method: "settings.get", params: {} }),
        invoke<AppearanceState>("get_appearance_state", { isBasket: true }).catch(() => null),
      ]);
      applyLocaleStrings(normalizeBasketLocale(s.locale));
      const osReduced = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
      const isReduced =
        s.reduced_motion === "always"
          ? true
          : s.reduced_motion === "never"
            ? false
            : osReduced;
      document.documentElement.setAttribute("data-reduced-motion", String(isReduced));

      const effTheme =
        appearance?.effective_theme === "dark" || appearance?.effective_theme === "light"
          ? appearance.effective_theme
          : s.theme === "dark" || s.theme === "light"
            ? s.theme
            : window.matchMedia("(prefers-color-scheme: dark)").matches
              ? "dark"
              : "light";
      document.documentElement.setAttribute("data-theme", effTheme);
      if (appearance?.effective_backdrop) {
        document.documentElement.setAttribute("data-backdrop", appearance.effective_backdrop);
      }
      applyAccentToDocument(s.accent_hex || DEFAULT_ACCENT_HEX, effTheme);
    } catch {}
  };

  void syncSettings();

  const applyTick = (tick: ProgressTick) => {
    if (tick.active_count === 0 && tick.global_bps === 0) {
      speedAvg.reset();
      globalBps = 0;
    } else {
      globalBps = speedAvg.sample(tick.global_bps, tick.tick_ms);
    }
    activeCount = tick.active_count;
    const ratio = tick.overall_ratio ?? (tick.active_count > 0 ? 0.35 : 0);
    const clamped = Math.max(0, Math.min(1, ratio));
    fillEl.style.willChange = activeCount > 0 ? "transform" : "auto";
    fillEl.style.transform = `scaleX(${clamped.toFixed(4)})`;
    renderReadout();
  };

  let pollTimer: number | null = null;
  let pollInFlight = false;
  let pendingWake = false;

  const clearPollTimer = () => {
    if (pollTimer !== null) {
      window.clearTimeout(pollTimer);
      pollTimer = null;
    }
  };

  const runPoll = async () => {
    if (document.hidden || pollInFlight) return;
    pollInFlight = true;
    try {
      const tick = await invoke<ProgressTick>("poll_telemetry", {
        inspectedId: null,
        includeItems: false,
      });
      applyTick(tick);
    } catch {
      // Ignore transient errors while basket closes
    } finally {
      pollInFlight = false;
    }
    if (!document.hidden && pendingWake) {
      pendingWake = false;
      clearPollTimer();
      void runPoll();
      return;
    }
    if (!document.hidden && activeCount > 0) {
      clearPollTimer();
      pollTimer = window.setTimeout(() => {
        pollTimer = null;
        void runPoll();
      }, 250);
    }
  };

  const wakePoll = () => {
    if (document.hidden) return;
    if (pollInFlight) {
      pendingWake = true;
      return;
    }
    pendingWake = false;
    clearPollTimer();
    void runPoll();
  };

  document.addEventListener("visibilitychange", () => {
    if (document.hidden) {
      clearPollTimer();
    } else {
      wakePoll();
    }
  });

  // Discrete lifecycle events wake the 4 Hz pull-poll loop from 0 Hz idle without ExecuteScript telemetry pushes
  const eventChannel = new Channel<ServerEvent>();
  eventChannel.onmessage = (evt) => {
    if (evt.topic === "evt.item_added" || evt.topic === "evt.state_changed") {
      wakePoll();
    }
  };
  invoke("subscribe_events", { onEvent: eventChannel }).catch(() => {});
  void runPoll();

  getCurrentWebview()
    .onDragDropEvent((event) => {
      if (event.payload.type === "over" || event.payload.type === "enter") {
        dragging = true;
        renderReadout();
      } else if (event.payload.type === "leave") {
        dragging = false;
        renderReadout();
      } else if (event.payload.type === "drop") {
        dragging = false;
        renderReadout();
        triggerPulse();
        invoke("dispatch_dropped_payload", {
          rawText: null,
          filePaths: event.payload.paths,
        }).catch(() => {});
      }
    })
    .catch(() => {});

  listen<AppearanceState>("zing://appearance-changed", (ev) => {
    document.documentElement.setAttribute("data-theme", ev.payload.effective_theme);
    document.documentElement.setAttribute("data-backdrop", ev.payload.effective_backdrop);
    void syncSettings();
  }).catch(() => {});
}

mountDropBasket();
