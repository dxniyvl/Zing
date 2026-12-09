import type { MediaSelection } from "@zing/protocol";
import {
  formatMediaBytes,
  formatVariantLabel,
  inferProgressiveExtension,
} from "../shared/media-sniffer";
import type { ExtensionMediaSummary, ExtensionMessage } from "../shared/types";
import { sendRuntimeMessage } from "./runtime";

const HOST_ELEMENT_ID = "zing-media-pill-host";

const PILL_STYLES = `
:host {
  all: initial;
  position: fixed;
  z-index: 2147483646;
  pointer-events: none;
  font-family: "Inter Variable", "Inter", system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
  -webkit-font-smoothing: antialiased;
  --zing-surface: rgba(18, 18, 21, 0.84);
  --zing-surface-hover: rgba(24, 24, 28, 0.94);
  --zing-popover: rgba(18, 18, 21, 0.93);
  --zing-row-bg: rgba(255, 255, 255, 0.035);
  --zing-border: rgba(255, 255, 255, 0.14);
  --zing-divider: rgba(255, 255, 255, 0.08);
  --zing-text: #FAFAFA;
  --zing-text-sec: #A1A1AA;
  --zing-text-muted: #71717A;
  --zing-accent: #A1A1AA;
  --zing-accent-soft: rgba(113, 113, 122, 0.22);
  --zing-shadow: 0 8px 24px rgba(0, 0, 0, 0.38);
}

:host([data-theme="light"]) {
  --zing-surface: rgba(255, 255, 255, 0.86);
  --zing-surface-hover: rgba(255, 255, 255, 0.96);
  --zing-popover: rgba(255, 255, 255, 0.95);
  --zing-row-bg: rgba(9, 9, 11, 0.035);
  --zing-border: rgba(9, 9, 11, 0.14);
  --zing-divider: rgba(9, 9, 11, 0.08);
  --zing-text: #09090B;
  --zing-text-sec: #52525B;
  --zing-text-muted: #71717A;
  --zing-accent: #52525B;
  --zing-accent-soft: rgba(113, 113, 122, 0.14);
  --zing-shadow: 0 8px 24px rgba(9, 9, 11, 0.14);
}

*, *::before, *::after {
  box-sizing: border-box;
}

.zing-pill-wrap {
  pointer-events: auto;
  display: flex;
  flex-direction: column;
  align-items: flex-end;
  gap: 6px;
  opacity: 1;
  transform: translate3d(0, 0, 0) scale(1);
  transition: transform 220ms cubic-bezier(0.22, 1, 0.36, 1), opacity 160ms ease;
}

.zing-pill-wrap.hidden {
  opacity: 0;
  pointer-events: none;
  transform: translate3d(0, -4px, 0) scale(0.96);
}

.zing-pill-btn {
  display: inline-flex;
  align-items: center;
  gap: 7px;
  height: 30px;
  padding: 0 11px 0 9px;
  border-radius: 9999px;
  border: 1px solid var(--zing-border);
  background: var(--zing-surface);
  backdrop-filter: blur(12px);
  -webkit-backdrop-filter: blur(12px);
  color: var(--zing-text);
  font-size: 12px;
  font-weight: 500;
  letter-spacing: -0.008em;
  cursor: pointer;
  box-shadow: var(--zing-shadow);
  transition: transform 180ms cubic-bezier(0.22, 1, 0.36, 1), border-color 140ms ease, background 140ms ease;
}

.zing-pill-btn:hover {
  border-color: var(--zing-accent);
  background: var(--zing-surface-hover);
  transform: translate3d(0, -1px, 0);
}

.zing-pill-btn:active {
  transform: scale(0.97);
}

.zing-dot {
  width: 7px;
  height: 7px;
  border-radius: 9999px;
  background: var(--zing-accent);
  flex-shrink: 0;
}

.zing-dot.drm {
  background: #EF4444;
}

.zing-spinner {
  width: 10px;
  height: 10px;
  border-radius: 9999px;
  border: 1.5px solid var(--zing-accent-soft);
  border-top-color: var(--zing-accent);
  flex-shrink: 0;
  animation: zing-spin 720ms linear infinite;
}

@keyframes zing-spin {
  to {
    transform: rotate(360deg);
  }
}

.zing-probing-row {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 6px 8px;
  border-radius: 6px;
  background: var(--zing-row-bg);
  color: var(--zing-text-sec);
  font-size: 11.5px;
  margin-bottom: 4px;
}

.zing-count-badge {
  font-variant-numeric: tabular-nums;
  font-feature-settings: "tnum" 1, "lnum" 1;
  font-size: 11px;
  font-weight: 600;
  color: var(--zing-accent);
  background: var(--zing-accent-soft);
  padding: 1px 6px;
  border-radius: 9999px;
}

.zing-close-x {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 16px;
  height: 16px;
  margin-left: 2px;
  border-radius: 9999px;
  color: var(--zing-text-muted);
  font-size: 12px;
  line-height: 1;
}

.zing-close-x:hover {
  color: var(--zing-text);
  background: var(--zing-row-bg);
}

.zing-popover {
  width: 284px;
  max-height: 340px;
  overflow-y: auto;
  border-radius: 10px;
  border: 1px solid var(--zing-border);
  background: var(--zing-popover);
  backdrop-filter: blur(12px);
  -webkit-backdrop-filter: blur(12px);
  box-shadow: var(--zing-shadow);
  padding: 8px;
  color: var(--zing-text);
  transform-origin: top right;
  opacity: 0;
  transform: translate3d(0, -6px, 0) scale(0.96);
  pointer-events: none;
  transition: transform 220ms cubic-bezier(0.22, 1, 0.36, 1), opacity 140ms ease;
}

.zing-popover.open {
  opacity: 1;
  transform: translate3d(0, 0, 0) scale(1);
  pointer-events: auto;
}

.zing-stream-hdr {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  padding: 4px 6px 6px;
  border-bottom: 1px solid var(--zing-divider);
  margin-bottom: 6px;
}

.zing-stream-title {
  font-size: 12px;
  font-weight: 600;
  color: var(--zing-text);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}

.zing-stream-type {
  font-size: 10px;
  font-weight: 600;
  text-transform: uppercase;
  letter-spacing: 0.04em;
  color: var(--zing-accent);
  background: var(--zing-accent-soft);
  padding: 2px 6px;
  border-radius: 4px;
  flex-shrink: 0;
}

.zing-drm-banner {
  padding: 8px 10px;
  border-radius: 6px;
  background: rgba(239, 68, 68, 0.14);
  border: 1px solid rgba(239, 68, 68, 0.32);
  color: #EF4444;
  font-size: 11px;
  font-weight: 500;
  line-height: 1.4;
}

.zing-variant-list {
  display: flex;
  flex-direction: column;
  gap: 4px;
}

.zing-variant-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  width: 100%;
  padding: 6px 8px;
  border-radius: 6px;
  border: 1px solid transparent;
  background: var(--zing-row-bg);
  color: var(--zing-text);
  font-size: 12px;
  cursor: pointer;
  text-align: left;
  transition: background 120ms ease, border-color 120ms ease;
}

.zing-variant-row:hover {
  background: var(--zing-accent-soft);
  border-color: var(--zing-accent);
}

.zing-variant-row:disabled {
  opacity: 0.55;
  cursor: not-allowed;
}

.zing-variant-label {
  font-weight: 500;
  font-variant-numeric: tabular-nums;
  font-feature-settings: "tnum" 1, "lnum" 1;
}

.zing-variant-meta {
  font-family: "JetBrains Mono Variable", ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-variant-numeric: tabular-nums;
  font-feature-settings: "tnum" 1, "lnum" 1;
  font-size: 11px;
  color: var(--zing-text-sec);
}

.zing-clip-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  width: 100%;
  margin-top: 4px;
  padding: 6px 8px;
  border-radius: 6px;
  border: 1px dashed var(--zing-border);
  background: var(--zing-accent-soft);
  color: var(--zing-text);
  font-size: 12px;
  cursor: pointer;
  text-align: left;
  transition: background 120ms ease, border-color 120ms ease;
}

.zing-clip-row:hover {
  border-style: solid;
  border-color: var(--zing-accent);
  background: var(--zing-surface-hover);
}

.zing-clip-row:disabled {
  opacity: 0.55;
  cursor: not-allowed;
}

.zing-clip-label {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  font-weight: 600;
}

.zing-clip-icon {
  width: 13px;
  height: 13px;
  flex-shrink: 0;
  color: var(--zing-accent);
}

.zing-footer {
  display: flex;
  justify-content: flex-end;
  padding-top: 6px;
  margin-top: 6px;
  border-top: 1px solid var(--zing-divider);
}

.zing-dismiss-site {
  background: none;
  border: none;
  color: var(--zing-text-muted);
  font-size: 11px;
  cursor: pointer;
  padding: 2px 4px;
}

.zing-dismiss-site:hover {
  color: var(--zing-text-sec);
}

@media (prefers-reduced-motion: reduce) {
  .zing-pill-wrap,
  .zing-pill-btn,
  .zing-popover,
  .zing-variant-row {
    transition: opacity 80ms linear !important;
    transform: none !important;
  }
  .zing-spinner {
    animation-duration: 1800ms;
  }
}
`;

export interface MediaPillAppearance {
  theme?: string;
  accentHex?: string;
}

export class ZingMediaPill {
  private host: HTMLDivElement | null = null;
  private shadow: ShadowRoot | null = null;
  private wrap: HTMLDivElement | null = null;
  private popover: HTMLDivElement | null = null;
  private streams: ExtensionMediaSummary[] = [];
  private appearance: MediaPillAppearance = {};
  private expanded = false;
  private dismissed = false;
  private lastStreamKey: string | null = null;
  private rafPending = false;
  private mutationObserver: MutationObserver | null = null;
  private resizeObserver: ResizeObserver | null = null;
  private observedAnchor: HTMLElement | null = null;

  public update(streams: ExtensionMediaSummary[], appearance?: MediaPillAppearance) {
    const nextKey = streams[0]?.manifest_url ?? streams[0]?.stream_key ?? null;
    if (nextKey !== this.lastStreamKey) {
      this.lastStreamKey = nextKey;
      this.dismissed = false;
      this.expanded = false;
    }
    this.streams = streams;
    if (appearance) {
      this.appearance = { ...this.appearance, ...appearance };
    }
    if (streams.length === 0 || this.dismissed) {
      this.unmount();
      return;
    }
    this.ensureMounted();
    this.applyAppearance();
    this.render();
    this.scheduleReposition();
  }

  public destroy() {
    this.unmount();
  }

  private applyAppearance() {
    if (!this.host) return;
    const prefersDark =
      typeof window !== "undefined" &&
      window.matchMedia?.("(prefers-color-scheme: dark)")?.matches;
    const pref = this.appearance.theme ?? "system";
    const effTheme =
      pref === "dark" || pref === "light" ? pref : prefersDark ? "dark" : "light";
    this.host.setAttribute("data-theme", effTheme);

    const hex = (this.appearance.accentHex ?? "#71717A").trim().toUpperCase();
    if (/^#[0-9A-F]{6}$/.test(hex)) {
      if (hex === "#71717A") {
        this.host.style.setProperty("--zing-accent", effTheme === "dark" ? "#A1A1AA" : "#52525B");
        this.host.style.setProperty(
          "--zing-accent-soft",
          effTheme === "dark" ? "rgba(113, 113, 122, 0.22)" : "rgba(113, 113, 122, 0.14)"
        );
      } else {
        this.host.style.setProperty("--zing-accent", hex);
        this.host.style.setProperty("--zing-accent-soft", `${hex}2B`);
      }
    }
  }

  private ensureMounted() {
    if (this.host && document.contains(this.host)) return;
    if (this.host) {
      // Host was detached by SPA DOM replacement — clean up prior observers/listeners before remount.
      this.unmount();
    }
    const host = document.createElement("div");
    host.id = HOST_ELEMENT_ID;
    const enforceHostAntiClickjackStyles = () => {
      host.style.setProperty("opacity", "1", "important");
      host.style.setProperty("visibility", "visible", "important");
      host.style.setProperty("transform", "none", "important");
      host.style.setProperty("clip-path", "none", "important");
      host.style.setProperty("filter", "none", "important");
      host.style.setProperty("pointer-events", "auto", "important");
    };
    enforceHostAntiClickjackStyles();
    const shadow = host.attachShadow({ mode: "closed" });

    // Prefer Constructable Stylesheets (`adoptedStyleSheets`) so nonce-based `style-src` CSP
    // cannot block inline `<style>` tags inside Shadow DOM.
    let adopted = false;
    try {
      if (typeof CSSStyleSheet !== "undefined" && "adoptedStyleSheets" in shadow) {
        const sheet = new CSSStyleSheet();
        sheet.replaceSync(PILL_STYLES);
        shadow.adoptedStyleSheets = [sheet];
        adopted = true;
      }
    } catch {
      adopted = false;
    }
    if (!adopted) {
      const style = document.createElement("style");
      style.textContent = PILL_STYLES;
      shadow.appendChild(style);
    }

    const wrap = document.createElement("div");
    wrap.className = "zing-pill-wrap";
    shadow.appendChild(wrap);

    (document.body || document.documentElement).appendChild(host);
    this.host = host;
    this.shadow = shadow;
    this.wrap = wrap;

    window.addEventListener("scroll", this.onViewportChange, { passive: true, capture: true });
    window.addEventListener("resize", this.onViewportChange, { passive: true });
    document.addEventListener("fullscreenchange", this.onViewportChange, { passive: true });

    if (typeof MutationObserver !== "undefined" && document.documentElement) {
      const listHasMediaNode = (nodes: NodeList): boolean => {
        for (let i = 0; i < nodes.length; i++) {
          const node = nodes[i];
          if (node.nodeType !== 1) continue;
          const el = node as HTMLElement;
          const tag = el.tagName;
          if (tag === "VIDEO" || tag === "AUDIO" || el.querySelector?.("video, audio")) {
            return true;
          }
        }
        return false;
      };
      this.mutationObserver = new MutationObserver((mutations) => {
        // Fast path: if the current video anchor is still connected, ignore unrelated SPA churn
        // (e.g. YouTube live chat messages, comments, recommendation cards).
        if (this.observedAnchor && this.observedAnchor.isConnected) {
          return;
        }
        for (let i = 0; i < mutations.length; i++) {
          const m = mutations[i];
          if (listHasMediaNode(m.addedNodes) || listHasMediaNode(m.removedNodes)) {
            this.scheduleReposition();
            return;
          }
        }
      });
      this.mutationObserver.observe(document.documentElement, {
        childList: true,
        subtree: true,
      });
    }

    if (typeof ResizeObserver !== "undefined") {
      this.resizeObserver = new ResizeObserver(() => {
        this.scheduleReposition();
      });
    }
  }

  private unmount() {
    window.removeEventListener("scroll", this.onViewportChange, true);
    window.removeEventListener("resize", this.onViewportChange);
    document.removeEventListener("fullscreenchange", this.onViewportChange);
    this.mutationObserver?.disconnect();
    this.mutationObserver = null;
    this.resizeObserver?.disconnect();
    this.resizeObserver = null;
    this.observedAnchor = null;
    if (this.host) {
      this.host.remove();
      this.host = null;
      this.shadow = null;
      this.wrap = null;
      this.popover = null;
    }
  }

  private onViewportChange = (ev?: Event) => {
    // Ignore scroll events from unrelated scrollable sub-containers (e.g. YouTube live chat).
    if (ev && ev.type === "scroll") {
      const target = ev.target;
      if (
        target &&
        target !== document &&
        target !== window &&
        target !== document.documentElement &&
        target !== document.body &&
        (!this.observedAnchor ||
          !(target instanceof Node) ||
          !target.contains(this.observedAnchor))
      ) {
        return;
      }
    }
    this.scheduleReposition();
  };

  private scheduleReposition() {
    if (this.rafPending) return;
    this.rafPending = true;
    requestAnimationFrame(() => {
      this.rafPending = false;
      this.reposition();
    });
  }

  private findAnchorMediaElement(): { el: HTMLElement; rect: DOMRect } | null {
    const videos = document.querySelectorAll<HTMLVideoElement>("video");
    let bestEl: HTMLElement | null = null;
    let bestRect: DOMRect | null = null;
    let bestArea = 0;
    for (let i = 0; i < videos.length; i++) {
      const v = videos[i];
      const rect = v.getBoundingClientRect();
      if (rect.width >= 120 && rect.height >= 80 && rect.bottom > 0 && rect.top < window.innerHeight) {
        const area = rect.width * rect.height;
        if (area > bestArea) {
          bestArea = area;
          bestEl = v;
          bestRect = rect;
        }
      }
    }
    if (bestEl && bestRect) return { el: bestEl, rect: bestRect };

    const audio = document.querySelector<HTMLAudioElement>("audio[controls]");
    if (audio) {
      const rect = audio.getBoundingClientRect();
      if (rect.width > 0 && rect.height > 0) return { el: audio, rect };
    }
    return null;
  }

  private reposition() {
    if (!this.host || !this.wrap) return;
    if (document.fullscreenElement) {
      this.wrap.classList.add("hidden");
      return;
    }
    this.wrap.classList.remove("hidden");

    const found = this.findAnchorMediaElement();
    const anchor = found?.el ?? null;
    if (anchor !== this.observedAnchor) {
      if (this.observedAnchor && this.resizeObserver) {
        this.resizeObserver.unobserve(this.observedAnchor);
      }
      this.observedAnchor = anchor;
      if (anchor && this.resizeObserver) {
        this.resizeObserver.observe(anchor);
      }
    }

    if (found) {
      const { rect } = found;
      const top = Math.max(12, Math.min(window.innerHeight - 48, rect.top + 10));
      const right = Math.max(12, window.innerWidth - rect.right + 10);
      this.host.style.top = `${Math.round(top)}px`;
      this.host.style.right = `${Math.round(right)}px`;
    } else {
      this.host.style.top = "14px";
      this.host.style.right = "14px";
    }
  }

  private isHostTampered(): boolean {
    if (!this.host || typeof getComputedStyle !== "function") return false;
    try {
      const cs = getComputedStyle(this.host);
      const opacity = Number.parseFloat(cs.opacity || "1");
      if (!Number.isFinite(opacity) || opacity < 0.99) return true;
      if (cs.visibility !== "visible") return true;
      if (cs.transform && cs.transform !== "none") return true;
      if (cs.clipPath && cs.clipPath !== "none") return true;
    } catch {
      return false;
    }
    return false;
  }

  private render() {
    if (!this.wrap || !this.shadow) return;
    // Use `replaceChildren()` rather than `innerHTML = ""` so Trusted Types CSP
    // (`require-trusted-types-for 'script'` on YouTube) never throws a TrustedHTML TypeError.
    this.wrap.replaceChildren();

    const primary = this.streams[0];
    const hasDrm = this.streams.every((s) => s.drm_protected);
    const isProbing = this.streams.every((s) => Boolean(s.probing));

    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "zing-pill-btn";
    btn.setAttribute("aria-expanded", String(this.expanded));

    const dot = document.createElement("span");
    dot.className = hasDrm ? "zing-dot drm" : isProbing ? "zing-spinner" : "zing-dot";
    btn.appendChild(dot);

    const label = document.createElement("span");
    label.textContent = hasDrm
      ? "DRM Protected"
      : isProbing
        ? "Probing…"
        : "Download video";
    btn.appendChild(label);

    if (!isProbing) {
      const badge = document.createElement("span");
      badge.className = "zing-count-badge";
      badge.textContent = String(
        primary.video_variants.length > 0 ? primary.video_variants.length : this.streams.length
      );
      btn.appendChild(badge);
    }

    const closeX = document.createElement("span");
    closeX.className = "zing-close-x";
    closeX.textContent = "×";
    closeX.title = "Hide pill on this page";
    closeX.addEventListener("click", (ev) => {
      if (!ev.isTrusted) return;
      ev.stopPropagation();
      this.dismissed = true;
      this.unmount();
    });
    btn.appendChild(closeX);

    btn.addEventListener("click", (ev) => {
      if (!ev.isTrusted || this.isHostTampered()) return;
      this.expanded = !this.expanded;
      btn.setAttribute("aria-expanded", String(this.expanded));
      this.popover?.classList.toggle("open", this.expanded);
    });

    this.wrap.appendChild(btn);

    const pop = document.createElement("div");
    pop.className = this.expanded ? "zing-popover open" : "zing-popover";
    this.popover = pop;

    for (const stream of this.streams.slice(0, 3)) {
      const hdr = document.createElement("div");
      hdr.className = "zing-stream-hdr";
      const titleEl = document.createElement("div");
      titleEl.className = "zing-stream-title";
      titleEl.textContent = stream.title || "Video stream";
      const typeEl = document.createElement("span");
      typeEl.className = "zing-stream-type";
      typeEl.textContent = stream.probing
        ? "PROBING"
        : stream.stream_type === "extractor"
          ? "VIDEO"
          : stream.stream_type.toUpperCase();
      hdr.append(titleEl, typeEl);
      pop.appendChild(hdr);

      if (stream.drm_protected) {
        const drmBanner = document.createElement("div");
        drmBanner.className = "zing-drm-banner";
        drmBanner.textContent = `[DRM Protected - Unsupported]${stream.drm_system ? ` (${stream.drm_system})` : ""}`;
        pop.appendChild(drmBanner);
        continue;
      }

      if (stream.probing) {
        const probingRow = document.createElement("div");
        probingRow.className = "zing-probing-row";
        const spin = document.createElement("span");
        spin.className = "zing-spinner";
        const probingText = document.createElement("span");
        probingText.textContent = "Probing video qualities…";
        probingRow.append(spin, probingText);
        pop.appendChild(probingRow);
      }

      const list = document.createElement("div");
      list.className = "zing-variant-list";

      const containerLabel =
        stream.stream_type === "progressive"
          ? inferProgressiveExtension(stream.manifest_url).toUpperCase()
          : "MP4";

      const variants =
        stream.video_variants.length > 0
          ? stream.video_variants
          : [
              {
                variant_id: "v_1",
                width: 0,
                height: 0,
                fps: null,
                vcodec: containerLabel.toLowerCase(),
                acodec: null,
                bandwidth_bps: 0,
                estimated_bytes: null,
              },
            ];

      const maxVariants = stream.stream_type === "extractor" ? 6 : 5;
      for (const v of variants.slice(0, maxVariants)) {
        const row = this.createVariantRow(
          formatVariantLabel(v, containerLabel),
          formatMediaBytes(v.estimated_bytes),
          () =>
            this.triggerDownload(stream, {
              stream_key: stream.stream_key,
              video_variant_id: v.variant_id,
              audio_track_id: stream.audio_tracks[0]?.track_id ?? null,
              subtitle_track_ids: [],
              container: "mp4",
            })
        );
        list.appendChild(row);
      }

      if (
        stream.stream_type === "hls" ||
        stream.stream_type === "dash" ||
        stream.stream_type === "extractor"
      ) {
        const audioRowM4a = this.createVariantRow("Audio Only (M4A)", "M4A", () =>
          this.triggerDownload(stream, {
            stream_key: stream.stream_key,
            video_variant_id: null,
            audio_track_id: stream.audio_tracks[0]?.track_id ?? null,
            subtitle_track_ids: [],
            container: "m4a",
          })
        );
        list.appendChild(audioRowM4a);

        if (stream.stream_type === "extractor") {
          const audioRowMp3 = this.createVariantRow("Audio Only (MP3)", "MP3", () =>
            this.triggerDownload(stream, {
              stream_key: stream.stream_key,
              video_variant_id: null,
              audio_track_id: stream.audio_tracks[0]?.track_id ?? null,
              subtitle_track_ids: [],
              container: "mp3",
            })
          );
          list.appendChild(audioRowMp3);
        }
      }

      if (stream.stream_type === "extractor" && !stream.is_live) {
        const clipRow = this.createClipActionRow(stream);
        list.appendChild(clipRow);
      }

      pop.appendChild(list);
    }

    const footer = document.createElement("div");
    footer.className = "zing-footer";
    const dismissSite = document.createElement("button");
    dismissSite.type = "button";
    dismissSite.className = "zing-dismiss-site";
    dismissSite.textContent = "Disable on this site";
    dismissSite.addEventListener("click", (ev) => {
      if (!ev.isTrusted) return;
      this.dismissed = true;
      this.unmount();
      void sendRuntimeMessage({
        type: "dismiss_media_pill_site",
        host: window.location.hostname,
      } satisfies ExtensionMessage);
    });
    footer.appendChild(dismissSite);
    pop.appendChild(footer);

    this.wrap.appendChild(pop);
  }

  private createVariantRow(
    labelText: string,
    metaText: string,
    onClick: () => Promise<void>
  ): HTMLButtonElement {
    const row = document.createElement("button");
    row.type = "button";
    row.className = "zing-variant-row";

    const lbl = document.createElement("span");
    lbl.className = "zing-variant-label";
    lbl.textContent = labelText;

    const meta = document.createElement("span");
    meta.className = "zing-variant-meta";
    meta.textContent = metaText;

    row.append(lbl, meta);
    row.addEventListener("click", async (ev) => {
      if (!ev.isTrusted) return;
      row.disabled = true;
      meta.textContent = "Sending…";
      try {
        await onClick();
        meta.textContent = "Queued";
      } catch {
        meta.textContent = "Failed";
        row.disabled = false;
      }
    });
    return row;
  }

  private createClipActionRow(stream: ExtensionMediaSummary): HTMLButtonElement {
    const row = document.createElement("button");
    row.type = "button";
    row.className = "zing-clip-row";
    row.title = "Open in Zing to select start and end time";

    const lbl = document.createElement("span");
    lbl.className = "zing-clip-label";

    // Build scissors SVG via createElementNS so YouTube's Trusted Types CSP never triggers.
    const svgNS = "http://www.w3.org/2000/svg";
    const svg = document.createElementNS(svgNS, "svg");
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("fill", "none");
    svg.setAttribute("stroke", "currentColor");
    svg.setAttribute("stroke-width", "2");
    svg.setAttribute("stroke-linecap", "round");
    svg.setAttribute("stroke-linejoin", "round");
    svg.setAttribute("aria-hidden", "true");
    svg.classList.add("zing-clip-icon");

    const c1 = document.createElementNS(svgNS, "circle");
    c1.setAttribute("cx", "6");
    c1.setAttribute("cy", "6");
    c1.setAttribute("r", "3");
    const c2 = document.createElementNS(svgNS, "circle");
    c2.setAttribute("cx", "6");
    c2.setAttribute("cy", "18");
    c2.setAttribute("r", "3");
    const p1 = document.createElementNS(svgNS, "line");
    p1.setAttribute("x1", "20");
    p1.setAttribute("y1", "4");
    p1.setAttribute("x2", "8.12");
    p1.setAttribute("y2", "15.88");
    const p2 = document.createElementNS(svgNS, "line");
    p2.setAttribute("x1", "14.47");
    p2.setAttribute("y1", "14.48");
    p2.setAttribute("x2", "20");
    p2.setAttribute("y2", "20");
    const p3 = document.createElementNS(svgNS, "line");
    p3.setAttribute("x1", "8.12");
    p3.setAttribute("y1", "8.12");
    p3.setAttribute("x2", "12");
    p3.setAttribute("y2", "12");
    svg.append(c1, c2, p1, p2, p3);

    const text = document.createElement("span");
    text.textContent = "Trim / Download Clip…";
    lbl.append(svg, text);

    const meta = document.createElement("span");
    meta.className = "zing-variant-meta";
    meta.textContent = "Range";

    row.append(lbl, meta);
    row.addEventListener("click", async (ev) => {
      if (!ev.isTrusted) return;
      row.disabled = true;
      meta.textContent = "Opening…";
      try {
        await this.triggerOpenTrimDialog(stream);
        meta.textContent = "Opened";
        setTimeout(() => {
          meta.textContent = "Range";
          row.disabled = false;
        }, 1800);
      } catch {
        meta.textContent = "Failed";
        row.disabled = false;
      }
    });
    return row;
  }

  private async triggerOpenTrimDialog(stream: ExtensionMediaSummary) {
    const res = (await sendRuntimeMessage({
      type: "open_media_trim_dialog",
      url: stream.manifest_url,
      stream,
    } satisfies ExtensionMessage)) as { ok?: boolean; error?: string } | undefined;
    if (!res?.ok) {
      throw new Error(res?.error || "Failed to open Zing clip dialog");
    }
  }

  private async triggerDownload(stream: ExtensionMediaSummary, selection: MediaSelection) {
    const res = (await sendRuntimeMessage({
      type: "download_media_stream",
      url: stream.manifest_url,
      title: stream.title,
      mediaSelection: stream.stream_type === "progressive" ? null : selection,
    } satisfies ExtensionMessage)) as { ok?: boolean; error?: string } | undefined;
    if (!res?.ok) {
      throw new Error(res?.error || "Failed to send download to Zing");
    }
  }
}
