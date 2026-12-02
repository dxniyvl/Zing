import { describe, expect, it, vi, beforeEach } from "vitest";
import {
  applyUiScaleToDocument,
  clampUiScalePercent,
  DEFAULT_UI_SCALE_PERCENT,
  effectiveBackdropForOs,
  isWindows10Build,
  MAX_UI_SCALE_PERCENT,
  MIN_UI_SCALE_PERCENT,
} from "../lib/appearance";

describe("Desktop UI scaling & Windows 10 Solid fallback", () => {
  beforeEach(() => {
    vi.restoreAllMocks();
  });

  it("clamps ui_scale_percent within [80, 150] and defaults invalid values to 100", () => {
    expect(clampUiScalePercent(undefined)).toBe(DEFAULT_UI_SCALE_PERCENT);
    expect(clampUiScalePercent(null)).toBe(100);
    expect(clampUiScalePercent(Number.NaN)).toBe(100);
    expect(clampUiScalePercent(25)).toBe(MIN_UI_SCALE_PERCENT);
    expect(clampUiScalePercent(220)).toBe(MAX_UI_SCALE_PERCENT);
    expect(clampUiScalePercent(114.6)).toBe(115);
  });

  it("detects Windows 10 builds (< 22000) and forces Solid fallback only on Windows 10", () => {
    expect(isWindows10Build(19045)).toBe(true);
    expect(isWindows10Build(10240)).toBe(true);
    expect(isWindows10Build(22000)).toBe(false);
    expect(isWindows10Build(22631)).toBe(false);
    expect(isWindows10Build(0)).toBe(false);

    expect(effectiveBackdropForOs("auto", 19045)).toBe("solid");
    expect(effectiveBackdropForOs("mica", 19045)).toBe("solid");
    expect(effectiveBackdropForOs("acrylic", 19045)).toBe("solid");

    expect(effectiveBackdropForOs("auto", 22631)).toBe("mica");
    expect(effectiveBackdropForOs("mica", 22631)).toBe("mica");
    expect(effectiveBackdropForOs("acrylic", 22631)).toBe("acrylic");
    expect(effectiveBackdropForOs("solid", 22631)).toBe("solid");
  });

  it("applies scale attributes and skips redundant re-application", () => {
    const tracker = { current: 100 };
    expect(applyUiScaleToDocument(100, tracker)).toBe(100);
    expect(applyUiScaleToDocument(125, tracker)).toBe(125);
    expect(tracker.current).toBe(125);
    expect(applyUiScaleToDocument(180, tracker)).toBe(150);
    expect(tracker.current).toBe(150);
  });
});
