import { describe, expect, it } from "vitest";
import {
  computeLerpAlpha,
  extractDomain,
  formatBytes,
  formatEta,
  formatPercent,
  formatSpeed,
  truncateMiddleFilename,
} from "../lib/format";
import { resolveReducedMotion } from "../lib/motion";

describe("Zero-Jitter Telemetry Formatters", () => {
  it("formats speeds with fixed decimal places per DESIGN_SYSTEM.md", () => {
    expect(formatSpeed(0)).toBe("0 KB/s");
    expect(formatSpeed(null)).toBe("0 KB/s");
    expect(formatSpeed(842 * 1024)).toBe("842 KB/s");
    expect(formatSpeed(14.23 * 1024 * 1024)).toBe("14.2 MB/s");
    expect(formatSpeed(1.25 * 1024 * 1024 * 1024)).toBe("1.3 GB/s");
  });

  it("formats byte sizes and percentages consistently", () => {
    expect(formatBytes(null)).toBe("--");
    expect(formatBytes(512)).toBe("512 B");
    expect(formatBytes(1536)).toBe("1.5 KB");
    expect(formatBytes(2.5 * 1024 * 1024)).toBe("2.50 MB");
    expect(formatPercent(50, 100)).toBe("50.0%");
    expect(formatPercent(120, 100)).toBe("100.0%");
    expect(formatPercent(10, null)).toBe("--.-%");
  });

  it("formats ETA durations without horizontal jitter", () => {
    expect(formatEta(null)).toBe("--:--");
    expect(formatEta(65)).toBe("01:05");
    expect(formatEta(3661)).toBe("01:01:01");
    expect(formatEta(90000)).toBe("1d 01h");
  });

  it("truncates long filenames using middle ellipsis while preserving file extension", () => {
    const longIso = "ubuntu-24.04.1-desktop-development-daily-build-amd64.iso";
    const truncated = truncateMiddleFilename(longIso, 34);
    expect(truncated.endsWith(".iso")).toBe(true);
    expect(truncated.includes("…")).toBe(true);
    expect(truncated.length).toBeLessThanOrEqual(34);
    expect(truncateMiddleFilename("short.zip", 34)).toBe("short.zip");
  });

  it("computes monotonic frame-rate-independent exponential smoothing alpha", () => {
    const a144 = computeLerpAlpha(1 / 144, 18);
    const a60 = computeLerpAlpha(1 / 60, 18);
    const a30 = computeLerpAlpha(1 / 30, 18);
    expect(a144).toBeGreaterThan(0);
    expect(a144).toBeLessThan(a60);
    expect(a60).toBeLessThan(a30);
    expect(a30).toBeLessThan(1);
    expect(computeLerpAlpha(0, 18)).toBe(0);
  });

  it("extracts domains and resolves reduced motion overrides", () => {
    expect(extractDomain("https://cdn.example.org/files/test.bin")).toBe("cdn.example.org");
    expect(extractDomain("not a url")).toBe("");
    expect(resolveReducedMotion("system", true)).toBe(true);
    expect(resolveReducedMotion("system", false)).toBe(false);
    expect(resolveReducedMotion("always", false)).toBe(true);
    expect(resolveReducedMotion("never", true)).toBe(false);
  });
});
