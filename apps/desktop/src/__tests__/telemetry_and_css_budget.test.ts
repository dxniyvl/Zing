import { describe, expect, it, vi } from "vitest";
import indexCss from "../styles/index.css?raw";
import indexHtml from "../../index.html?raw";
import {
  ETA_DISPLAY_INTERVAL_MS,
  ETA_WINDOW_MS,
  EtaEstimator,
  SPEED_DISPLAY_INTERVAL_MS,
  SpeedAverager,
  telemetryStore,
} from "../lib/telemetryStore";

describe("SpeedAverager 1-second readable average", () => {
  it("seeds immediately on first active sample, holds steady for 1 second, then emits window average", () => {
    expect(SPEED_DISPLAY_INTERVAL_MS).toBe(1000);
    const avg = new SpeedAverager(SPEED_DISPLAY_INTERVAL_MS);
    expect(avg.sample(0, 1000)).toBe(0);

    // First non-zero speed displays immediately so newly started downloads don't show 0
    expect(avg.sample(1_000_000, 1050)).toBe(1_000_000);

    // Samples within the 1000ms window are accumulated without flickering the displayed value
    expect(avg.sample(2_000_000, 1400)).toBe(1_000_000);
    expect(avg.sample(4_000_000, 1800)).toBe(1_000_000);

    // At >= 1000ms elapsed (2050 - 1050 = 1000), updates to average of (2M, 4M, 3M) = 3M
    expect(avg.sample(3_000_000, 2050)).toBe(3_000_000);

    // Holds steady again until the next 1-second boundary
    expect(avg.sample(9_000_000, 2500)).toBe(3_000_000);

    // Reset snaps immediately to 0 (e.g. on pause/idle)
    avg.reset(0);
    expect(avg.value).toBe(0);
  });
});

describe("EtaEstimator 10-second rolling average speed ETA", () => {
  it("computes remaining bytes / average speed over the last 10 seconds and refreshes once per second", () => {
    expect(ETA_WINDOW_MS).toBe(10_000);
    const MB = 1_000_000;
    const total = 120 * MB;
    const est = new EtaEstimator(ETA_WINDOW_MS, ETA_DISPLAY_INTERVAL_MS);

    // Initial tick at t=0: seeds from instant speed (10 MB/s -> 12s)
    expect(est.sample(0, total, 10 * MB, 0)).toBe(12);

    // First 5 seconds at 10 MB/s -> 50 MB downloaded by t=5000ms
    for (let t = 500; t <= 5000; t += 500) {
      est.sample((t / 1000) * 10 * MB, total, 10 * MB, t);
    }

    // Next 5 seconds at 2 MB/s -> +10 MB downloaded (total 60 MB at t=10000ms)
    // Rolling 10s avg speed = 60 MB / 10s = 6 MB/s, remaining = 60 MB => ETA = 10s
    let lastEta: number | null = null;
    for (let t = 5500; t <= 10_000; t += 500) {
      const dl = 50 * MB + ((t - 5000) / 1000) * 2 * MB;
      lastEta = est.sample(dl, total, 2 * MB, t);
    }
    expect(lastEta).toBe(10);

    // Within the next 1s window (t=10_400ms), ETA holds steady at 10s despite instant spike
    expect(est.sample(60.8 * MB, total, 50 * MB, 10_400)).toBe(10);

    // Completion snaps immediately to 0
    expect(est.sample(total, total, 0, 10_500)).toBe(0);

    // Reset clears ETA
    est.reset();
    expect(est.value).toBeNull();
  });
});

describe("TelemetryStore isolation & backpressure", () => {
  it("notifies only subscribed download items and caps sparkline ring buffer", () => {
    const spyA = vi.fn();
    const spyB = vi.fn();
    const unsubA = telemetryStore.subscribeItem("item-a", spyA);
    const unsubB = telemetryStore.subscribeItem("item-b", spyB);

    for (let i = 1; i <= 75; i++) {
      telemetryStore.ingestTick({
        tick_ms: 1000 + i * 33,
        global_bps: i * 1024,
        active_count: 1,
        queued_count: 0,
        items: [
          {
            id: "item-a",
            dl_bytes: i * 4096,
            total_bytes: 75 * 4096,
            bps: i * 1024,
            eta_s: 75 - i,
            conn: 8,
            stage_pct: null,
          },
        ],
        inspected_segments: {
          id: "item-a",
          spans: [[0, 1000, 500, 1]],
        },
      });
    }

    expect(spyA).toHaveBeenCalledTimes(75);
    expect(spyB).toHaveBeenCalledTimes(0);
    expect(telemetryStore.getSpeedHistory("item-a").length).toBe(60);
    expect(telemetryStore.getGlobal().globalBps).toBe(75 * 1024);
    expect(telemetryStore.getInspectedSegments()?.id).toBe("item-a");

    telemetryStore.snapItem("item-a", 1, 75 * 4096, 75 * 4096, 0);
    expect(telemetryStore.getItem("item-a")).toBeUndefined();
    expect(telemetryStore.getSpeedHistory("item-a")).toEqual([]);

    telemetryStore.snapItem("item-b", 0.5, 512, 1024, 0);
    expect(telemetryStore.getItem("item-b")?.ratio).toBe(0.5);
    telemetryStore.clearItem("item-b");

    unsubA();
    unsubB();
    telemetryStore.clearItem("item-a");
  });

  it("reconcileItems prunes stopped seeding torrent metrics on zing://resync", () => {
    telemetryStore.ingestTick({
      tick_ms: 5000,
      global_bps: 0,
      active_count: 1,
      queued_count: 0,
      items: [
        {
          id: "tor-1",
          dl_bytes: 1024,
          total_bytes: 1024,
          bps: 0,
          eta_s: 0,
          conn: 2,
          stage_pct: null,
          up_bps: 50_000,
          uploaded_bytes: 2048,
          peers: 2,
          seeds: 1,
          seeding: true,
        },
      ],
    });
    expect(telemetryStore.getItem("tor-1")?.seeding).toBe(true);

    telemetryStore.reconcileItems([
      {
        id: "tor-1",
        url: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
        source_page_url: null,
        filename: "ubuntu.iso",
        save_dir: "C:\\Downloads",
        category: "programs",
        queue_id: "main",
        state: "completed",
        source_kind: "torrent",
        resumable: true,
        total_bytes: 1024,
        downloaded_bytes: 1024,
        speed_bps: 0,
        eta_seconds: null,
        active_connections: 0,
        max_connections: 8,
        speed_limit_bps: null,
        etag: null,
        last_modified: null,
        error: null,
        expected_checksum: null,
        created_at_ms: 0,
        completed_at_ms: 1000,
        ephemeral_session: false,
        link_refresh_armed: false,
        torrent: {
          info_hash: "0123456789abcdef0123456789abcdef01234567",
          seeding: false,
          upload_bps: 0,
          uploaded_bytes: 2048,
          ratio_percent: 200,
          peers: 0,
          seeds: 0,
          piece_count: 4,
          pieces_completed: 4,
          seeding_policy: { mode: "seed_until_ratio", ratio_limit_percent: 200, time_limit_secs: 3600 },
          private_torrent: false,
        },
      },
    ]);
    expect(telemetryStore.getItem("tor-1")).toBeUndefined();
    expect(telemetryStore.getGlobal().activeCount).toBe(0);
  });
});

describe("Design System Performance & Offline Font Budget", () => {
  it("enforces zero layout-thrashing @keyframes and scoped CSS backdrop-filter only on .zing-popover", () => {
    const backdropMatches = indexCss.match(/backdrop-filter\s*:/g) ?? [];
    expect(backdropMatches.length).toBeLessThanOrEqual(2);
    expect(indexCss).toContain(".zing-popover");

    const keyframeBlocks = indexCss.match(/@keyframes[\s\S]*?\n\}/g) ?? [];
    expect(keyframeBlocks.length).toBeGreaterThan(0);
    for (const block of keyframeBlocks) {
      expect(block).not.toMatch(/\b(width|height|left|top|padding|margin)\s*:/);
    }

    expect(indexCss).toContain("contain: strict");
    expect(indexCss).toContain("contain: layout paint");
    expect(indexCss).toContain("tabular-nums");
  });

  it("defines distinct Mica, Acrylic, and Solid main-window tokens while keeping menus and modals solid", () => {
    for (const theme of ["dark", "light"]) {
      for (const backdrop of ["mica", "acrylic", "solid"]) {
        expect(indexCss).toContain(`[data-theme="${theme}"][data-backdrop="${backdrop}"]`);
      }
    }
    expect(indexCss).toContain("--surface-elevated: #18181b;");
    expect(indexCss).toContain("--surface-elevated: #ffffff;");
    expect(indexCss).toContain(".zing-modal");
    expect(indexCss).toContain(".zing-modal-overlay");
  });

  it("bundles Inter Variable and JetBrains Mono Variable locally with zero external font CDNs", () => {
    expect(indexCss).toContain("@fontsource-variable/inter");
    expect(indexCss).toContain("@fontsource-variable/jetbrains-mono");
    expect(indexHtml).not.toContain("fonts.googleapis.com");
    expect(indexHtml).not.toContain("fonts.gstatic.com");
  });
});
