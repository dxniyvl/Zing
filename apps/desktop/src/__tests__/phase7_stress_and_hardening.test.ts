import { describe, expect, it, vi } from "vitest";
import {
  computeLerpAlpha,
  formatBytes,
  formatEta,
  formatPercent,
  formatSpeed,
  truncateMiddleFilename,
} from "../lib/format";
import { EtaEstimator, telemetryStore } from "../lib/telemetryStore";

describe("Phase 7 Edge Cases: >4 GB Formatting & Unicode Filenames", () => {
  it("formats >4 GB and >1 TB sizes, percentages, and ETAs with zero 32-bit overflow", () => {
    const GIB = 1024 ** 3;
    const TIB = 1024 ** 4;
    const fiveGb = 5.5 * GIB; // 5,905,580,032 bytes (> u32::MAX)
    const twoTb = 2.25 * TIB;

    expect(formatBytes(fiveGb)).toBe("5.50 GB");
    expect(formatBytes(twoTb)).toBe("2.25 TB");
    expect(formatPercent(2.75 * GIB, fiveGb)).toBe("50.0%");
    expect(formatPercent(fiveGb, fiveGb)).toBe("100.0%");
    expect(formatSpeed(1.5 * GIB)).toBe("1.5 GB/s");
    expect(formatEta(93_600)).toBe("1d 02h");

    // EtaEstimator with >4 GB file transferring at 100 MB/s
    const est = new EtaEstimator();
    const total = 6 * GIB;
    const rate = 100 * 1024 * 1024;
    const eta0 = est.sample(0, total, rate, 0);
    expect(eta0).toBe(Math.round(total / rate));
    const etaHalf = est.sample(3 * GIB, total, rate, 1000);
    expect(etaHalf).toBeGreaterThan(0);
  });

  it("preserves extensions on long Unicode / CJK / Arabic filenames", () => {
    const longUnicode =
      "日本語の非常に長いアーカイブファイル名_تقارير_المشروع_2026_final_release_build.tar.gz";
    const truncated = truncateMiddleFilename(longUnicode, 40);
    expect(truncated.length).toBeLessThanOrEqual(40);
    expect(truncated.endsWith(".gz")).toBe(true);
    expect(truncated).toContain("…");
  });
});

describe("Phase 7 Stress Test: 150 Active Downloads @ 60 Hz UI Fluidity", () => {
  it("ingests 150 active downloads across 60 consecutive 60Hz ticks within frame budget and drives requestAnimationFrame scaleX transforms", () => {
    const ITEM_COUNT = 150;
    const FRAMES = 60;
    const TOTAL_BYTES = 5 * 1024 ** 3; // 5 GiB each (> 4 GB)

    const origRaf = globalThis.requestAnimationFrame;
    const origCancelRaf = globalThis.cancelAnimationFrame;
    let rafSeq = 0;
    const pendingRaf = new Map<number, FrameRequestCallback>();
    (globalThis as unknown as { requestAnimationFrame: typeof requestAnimationFrame }).requestAnimationFrame =
      (cb: FrameRequestCallback) => {
        const id = ++rafSeq;
        pendingRaf.set(id, cb);
        return id;
      };
    (globalThis as unknown as { cancelAnimationFrame: typeof cancelAnimationFrame }).cancelAnimationFrame =
      (id: number) => {
        pendingRaf.delete(id);
      };

    const flushRafFrames = (count: number, stepMs = 16.667) => {
      let now = performance.now();
      for (let k = 0; k < count && pendingRaf.size > 0; k++) {
        now += stepMs;
        const batch = Array.from(pendingRaf.entries());
        pendingRaf.clear();
        for (const [, cb] of batch) {
          cb(now);
        }
      }
    };

    // Simulate 18 virtualized visible progress bar DOM elements + attached row listeners
    const VISIBLE_ROWS = 18;
    const mockNodes: Array<{ id: string; el: { style: { transform: string } } }> = [];
    const rowSpy = vi.fn();
    const unsubs: Array<() => void> = [];

    for (let i = 0; i < VISIBLE_ROWS; i++) {
      const id = `stress-item-${i}`;
      const el = { style: { transform: "" } };
      mockNodes.push({ id, el });
      unsubs.push(telemetryStore.registerProgressBar(id, el as unknown as HTMLElement, 0));
      unsubs.push(telemetryStore.subscribeItem(id, rowSpy));
    }

    const globalSpy = vi.fn();
    const unsubGlobal = telemetryStore.subscribeGlobal(globalSpy);

    try {
      const start = performance.now();
      for (let f = 1; f <= FRAMES; f++) {
        const items = [];
        for (let i = 0; i < ITEM_COUNT; i++) {
          items.push({
            id: `stress-item-${i}`,
            dl_bytes: Math.floor((f / FRAMES) * TOTAL_BYTES),
            total_bytes: TOTAL_BYTES,
            bps: 25_000_000 + i * 1000,
            eta_s: 200 - f,
            conn: 8,
            stage_pct: null,
          });
        }
        telemetryStore.ingestTick({
          tick_ms: 10_000 + f * 16,
          global_bps: 3_750_000_000,
          active_count: ITEM_COUNT,
          queued_count: 50,
          items,
        });
        flushRafFrames(1);
      }
      // Drain final smoothing tail
      flushRafFrames(40);
      const elapsedMs = performance.now() - start;

      // 60 full 150-item ticks + RAF frames should process well under 500ms total (< 8ms per frame)
      expect(elapsedMs).toBeLessThan(500);
      expect(globalSpy).toHaveBeenCalledTimes(FRAMES);
      expect(rowSpy).toHaveBeenCalledTimes(FRAMES * VISIBLE_ROWS);
      expect(telemetryStore.getGlobal().activeCount).toBe(ITEM_COUNT);
      expect(rafSeq).toBeGreaterThan(FRAMES - 1);

      // Verify actual smoothed CSS transform output converged cleanly toward 100%
      for (const node of mockNodes) {
        const m = /^scaleX\(([0-9.]+)\)$/.exec(node.el.style.transform);
        expect(m).not.toBeNull();
        const ratio = Number(m![1]);
        expect(ratio).toBeGreaterThan(0.95);
        expect(ratio).toBeLessThanOrEqual(1);
      }

      // Sparkline ring buffers strictly capped at 60 points per item (zero unbounded growth)
      expect(telemetryStore.getSpeedHistory("stress-item-0").length).toBe(60);
      expect(telemetryStore.getSpeedHistory("stress-item-149").length).toBe(60);

      // Verify exponential smoothing alpha stays finite and smooth at 60Hz / 144Hz
      const alpha60 = computeLerpAlpha(1 / 60, 18);
      const alpha144 = computeLerpAlpha(1 / 144, 18);
      expect(alpha60).toBeGreaterThan(0.2);
      expect(alpha60).toBeLessThan(0.35);
      expect(alpha144).toBeGreaterThan(0.08);
      expect(alpha144).toBeLessThan(0.2);
    } finally {
      unsubGlobal();
      for (const u of unsubs) u();
      for (let i = 0; i < ITEM_COUNT; i++) {
        telemetryStore.clearItem(`stress-item-${i}`);
      }
      (globalThis as unknown as { requestAnimationFrame: unknown }).requestAnimationFrame = origRaf;
      (globalThis as unknown as { cancelAnimationFrame: unknown }).cancelAnimationFrame = origCancelRaf;
    }
  });
});
