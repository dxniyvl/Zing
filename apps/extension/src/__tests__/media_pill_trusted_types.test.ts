import { afterEach, describe, expect, it, vi } from "vitest";
import type { MediaManifestSummary } from "@zing/protocol";

vi.mock("webextension-polyfill", () => ({
  default: {
    runtime: {
      sendMessage: vi.fn().mockResolvedValue({ ok: true }),
    },
  },
}));

import { ZingMediaPill } from "../content/media-pill";

class TrustedTypesElement {
  public tagName: string;
  public id = "";
  public className = "";
  public title = "";
  public type = "";
  public disabled = false;
  public textContent = "";
  public children: TrustedTypesElement[] = [];
  public parentNode: TrustedTypesElement | null = null;
  public shadowRoot: TrustedTypesElement | null = null;
  public attributes = new Map<string, string>();
  public style = {
    top: "",
    right: "",
    setProperty: vi.fn(),
  };
  public classList = {
    set: new Set<string>(),
    add: (...cls: string[]) => cls.forEach((c) => this.classList.set.add(c)),
    remove: (...cls: string[]) => cls.forEach((c) => this.classList.set.delete(c)),
    toggle: (cls: string, force?: boolean) => {
      if (force === true) this.classList.set.add(cls);
      else if (force === false) this.classList.set.delete(cls);
      else if (this.classList.set.has(cls)) this.classList.set.delete(cls);
      else this.classList.set.add(cls);
    },
  };

  constructor(tag: string) {
    this.tagName = tag.toUpperCase();
  }

  /**
   * Simulates YouTube's `Content-Security-Policy: require-trusted-types-for 'script'`, which
   * throws TypeError on ANY raw-string assignment to `innerHTML` (including `""`) even inside
   * Shadow DOM.
   */
  set innerHTML(_raw: string) {
    throw new TypeError(
      "Failed to set the 'innerHTML' property on 'Element': This document requires 'TrustedHTML' assignment."
    );
  }

  set outerHTML(_raw: string) {
    throw new TypeError(
      "Failed to set the 'outerHTML' property on 'Element': This document requires 'TrustedHTML' assignment."
    );
  }

  insertAdjacentHTML(_pos: string, _raw: string): void {
    throw new TypeError(
      "Failed to execute 'insertAdjacentHTML' on 'Element': This document requires 'TrustedHTML' assignment."
    );
  }

  attachShadow(_init: ShadowRootInit): TrustedTypesElement {
    const root = new TrustedTypesElement("#shadow-root");
    this.shadowRoot = root;
    return root;
  }

  appendChild(child: TrustedTypesElement): TrustedTypesElement {
    child.parentNode = this;
    this.children.push(child);
    return child;
  }

  append(...nodes: TrustedTypesElement[]): void {
    for (const n of nodes) this.appendChild(n);
  }

  replaceChildren(...nodes: TrustedTypesElement[]): void {
    for (const c of this.children) c.parentNode = null;
    this.children = [];
    for (const n of nodes) this.appendChild(n);
  }

  remove(): void {
    if (!this.parentNode) return;
    this.parentNode.children = this.parentNode.children.filter((c) => c !== this);
    this.parentNode = null;
  }

  setAttribute(name: string, val: string): void {
    this.attributes.set(name, val);
  }

  addEventListener(_ev: string, _fn: unknown): void {}

  contains(target: TrustedTypesElement | null): boolean {
    if (!target) return false;
    if (target === this) return true;
    return this.children.some((c) => c.contains(target));
  }

  collectTexts(out: string[] = []): string[] {
    if (this.textContent) out.push(this.textContent);
    for (const c of this.children) c.collectTexts(out);
    return out;
  }
}

describe("ZingMediaPill under YouTube Trusted Types CSP (P0-1)", () => {
  const origDocument = globalThis.document;
  const origWindow = globalThis.window;
  const origRaf = globalThis.requestAnimationFrame;

  afterEach(() => {
    (globalThis as unknown as { document: unknown }).document = origDocument;
    (globalThis as unknown as { window: unknown }).window = origWindow;
    (globalThis as unknown as { requestAnimationFrame: unknown }).requestAnimationFrame = origRaf;
  });

  it("mounts and re-renders cleanly when innerHTML throws TrustedHTML TypeError", () => {
    const body = new TrustedTypesElement("body");
    const docEl = new TrustedTypesElement("html");
    docEl.appendChild(body);

    const fakeDoc = {
      body,
      documentElement: docEl,
      fullscreenElement: null,
      createElement: (tag: string) => new TrustedTypesElement(tag),
      createElementNS: (_ns: string, tag: string) => new TrustedTypesElement(tag),
      contains: (node: TrustedTypesElement | null) => docEl.contains(node),
      querySelectorAll: () => [],
      querySelector: () => null,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    };

    const fakeWin = {
      innerWidth: 1280,
      innerHeight: 720,
      location: { hostname: "www.youtube.com" },
      matchMedia: () => ({ matches: true }),
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    };

    (globalThis as unknown as { document: unknown }).document = fakeDoc;
    (globalThis as unknown as { window: unknown }).window = fakeWin;
    (globalThis as unknown as { requestAnimationFrame: unknown }).requestAnimationFrame = (
      cb: FrameRequestCallback
    ) => {
      cb(0);
      return 1;
    };

    const ytSummary: MediaManifestSummary = {
      stream_key: "yt_key_1",
      stream_type: "extractor",
      manifest_url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
      title: "YouTube 4K Test Video",
      duration_seconds: 212,
      is_live: false,
      drm_protected: false,
      drm_system: null,
      aes_128_encrypted: false,
      video_variants: [
        {
          variant_id: "313",
          width: 3840,
          height: 2160,
          fps: 60,
          vcodec: "vp9",
          acodec: null,
          bandwidth_bps: 16_000_000,
          estimated_bytes: 420_000_000,
        },
        {
          variant_id: "299",
          width: 1920,
          height: 1080,
          fps: 60,
          vcodec: "avc1",
          acodec: null,
          bandwidth_bps: 5_500_000,
          estimated_bytes: 140_000_000,
        },
      ],
      audio_tracks: [
        {
          track_id: "251",
          language: "en",
          label: "English Opus",
          acodec: "opus",
          bandwidth_bps: 160_000,
        },
      ],
      subtitle_tracks: [],
    };

    const pill = new ZingMediaPill();
    // Initial render + SPA update re-render must both succeed without touching innerHTML
    expect(() => pill.update([ytSummary], { theme: "dark", accentHex: "#71717A" })).not.toThrow();
    expect(() => pill.update([ytSummary], { theme: "light", accentHex: "#3B82F6" })).not.toThrow();

    const host = body.children.find((el) => el.id === "zing-media-pill-host");
    expect(host).toBeDefined();
    expect(host?.shadowRoot).toBeDefined();

    const texts = host!.shadowRoot!.collectTexts();
    expect(texts).toContain("Download video");
    expect(texts).toContain("4K60 MP4");
    expect(texts).toContain("1080p60 MP4");
    expect(texts).toContain("Audio Only (M4A)");
    expect(texts).toContain("Audio Only (MP3)");
    expect(texts).toContain("Trim / Download Clip…");

    pill.destroy();
    expect(body.children.length).toBe(0);
  });
});
