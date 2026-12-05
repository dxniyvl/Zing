import { describe, expect, it } from "vitest";
import {
  estimateClipBytes,
  formatClipFilenameSuffix,
  formatSecondsToTimestamp,
  parseTimestampToSeconds,
  validateClipSelection,
} from "../lib/clipRange";
import { telemetryStore } from "../lib/telemetryStore";
import { formatEstimatedBytes } from "../lib/format";

describe("clipRange timestamp parsing, formatting, and validation", () => {
  it("parses SS, MM:SS, HH:MM:SS, and fractional seconds", () => {
    expect(parseTimestampToSeconds("0")).toBe(0);
    expect(parseTimestampToSeconds("75")).toBe(75);
    expect(parseTimestampToSeconds("1:15")).toBe(75);
    expect(parseTimestampToSeconds("01:15.5")).toBe(75.5);
    expect(parseTimestampToSeconds("1:02:03")).toBe(3723);
    expect(parseTimestampToSeconds("0:18:09")).toBe(1089);

    expect(parseTimestampToSeconds("")).toBeNull();
    expect(parseTimestampToSeconds("-5")).toBeNull();
    expect(parseTimestampToSeconds("1:60")).toBeNull();
    expect(parseTimestampToSeconds("1:60:00")).toBeNull();
    expect(parseTimestampToSeconds("abc")).toBeNull();
    expect(parseTimestampToSeconds("1:2:3:4")).toBeNull();
  });

  it("formats timestamps and Windows-safe filename suffixes without colons", () => {
    expect(formatSecondsToTimestamp(0)).toBe("0:00");
    expect(formatSecondsToTimestamp(75)).toBe("1:15");
    expect(formatSecondsToTimestamp(3723)).toBe("1:02:03");
    expect(formatSecondsToTimestamp(75, true)).toBe("0:01:15");

    const suffix = formatClipFilenameSuffix(75, 220);
    expect(suffix).toBe("[01-15 - 03-40]");
    expect(suffix).not.toContain(":");

    const longSuffix = formatClipFilenameSuffix(3723, 4000);
    expect(longSuffix).toBe("[01-02-03 - 01-06-40]");
    expect(longSuffix).not.toContain(":");
  });

  it("validates partial vs full ranges and rejects inverted or out-of-bounds bounds", () => {
    const full = validateClipSelection("0:00", "18:09", 1089);
    expect(full.valid).toBe(true);
    expect(full.isPartial).toBe(false);

    const partial = validateClipSelection("1:15", "3:40", 1089);
    expect(partial.valid).toBe(true);
    expect(partial.isPartial).toBe(true);
    expect(partial.startSecs).toBe(75);
    expect(partial.endSecs).toBe(220);
    expect(partial.clipDurationSecs).toBe(145);

    const inverted = validateClipSelection("4:00", "2:00", 1089);
    expect(inverted.valid).toBe(false);
    expect(inverted.error).toMatch(/after start time/i);

    const overflow = validateClipSelection("0:00", "25:00", 1089);
    expect(overflow.valid).toBe(false);
    expect(overflow.error).toMatch(/exceeds video duration/i);

    // Tolerates rounded-up display duration (e.g. 1089.3s shown as 18:09 or 18:10)
    const roundedEnd = validateClipSelection("1:00", "18:10", 1089.3);
    expect(roundedEnd.valid).toBe(true);
    expect(roundedEnd.endSecs).toBe(1089.3);
  });

  it("estimates clipped bytes proportionally", () => {
    expect(estimateClipBytes(100_000_000, 60, 600)).toBe(10_000_000);
    expect(estimateClipBytes(null, 60, 600)).toBeNull();
    expect(estimateClipBytes(100_000_000, 0, 600)).toBeNull();
  });

  it("preserves backend eta_s and stagePct ratio when total_bytes is null", () => {
    telemetryStore.ingestTick({
      tick_ms: 1000,
      global_bps: 500_000,
      active_count: 1,
      queued_count: 0,
      items: [
        {
          id: "clip-item-1",
          dl_bytes: 0,
          total_bytes: null,
          bps: 500_000,
          eta_s: 42,
          conn: 1,
          stage_pct: 25.0,
          total_estimated: true,
        },
      ],
    });
    const m = telemetryStore.getItem("clip-item-1");
    expect(m).toBeDefined();
    expect(m?.stagePct).toBe(25.0);
    expect(m?.totalEstimated).toBe(true);
    expect(m?.ratio).toBeCloseTo(0.25, 5);
    expect(m?.displayEtaS).toBe(42);
    expect(m?.displayBps).toBe(500_000);
    expect(formatEstimatedBytes(140 * 1024 * 1024)).toBe("~140 MB");
  });
});
