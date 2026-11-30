import { describe, expect, it } from "vitest";
import {
  ACCENT_PRESETS,
  computeAccentTokens,
  DEFAULT_ACCENT_HEX,
  normalizeHex,
  relativeLuminance,
} from "../lib/accent";

function contrastRatio(hex1: string, hex2: string): number {
  const l1 = relativeLuminance(hex1);
  const l2 = relativeLuminance(hex2);
  const hi = Math.max(l1, l2);
  const lo = Math.min(l1, l2);
  return (hi + 0.05) / (lo + 0.05);
}

describe("Accent Color Engine", () => {
  it("uses Neutral Graphite Grey (#71717A) calibrated per theme as default", () => {
    const dark = computeAccentTokens(DEFAULT_ACCENT_HEX, "dark");
    expect(dark.accent).toBe("#A1A1AA");
    expect(dark.accentRaw).toBe("#71717A");
    expect(dark.accentContrast).toBe("#09090B");
    expect(contrastRatio(dark.accent, dark.accentContrast)).toBeGreaterThanOrEqual(7.0);

    const light = computeAccentTokens(DEFAULT_ACCENT_HEX, "light");
    expect(light.accent).toBe("#52525B");
    expect(light.accentRaw).toBe("#71717A");
    expect(light.accentContrast).toBe("#FAFAFA");
    expect(contrastRatio(light.accent, light.accentContrast)).toBeGreaterThanOrEqual(6.8);
  });

  it("produces accessible contrast across all curated presets in both Dark and Light mode", () => {
    for (const preset of ACCENT_PRESETS) {
      for (const theme of ["dark", "light"] as const) {
        const tokens = computeAccentTokens(preset.hex, theme);
        expect(tokens.accent).toMatch(/^#[0-9A-F]{6}$/);
        expect(tokens.accentSoft).toMatch(/^rgba\(/);
        expect(tokens.accentGlow).toMatch(/^rgba\(/);
        expect(contrastRatio(tokens.accent, tokens.accentContrast)).toBeGreaterThanOrEqual(4.5);
      }
    }
  });

  it("clamps extreme custom hex inputs so dark and light surfaces remain legible", () => {
    const pitchBlackDark = computeAccentTokens("#050505", "dark");
    expect(contrastRatio(pitchBlackDark.accent, "#09090B")).toBeGreaterThanOrEqual(4.0);

    const nearWhiteLight = computeAccentTokens("#FFFFEE", "light");
    expect(contrastRatio(nearWhiteLight.accent, "#FFFFFF")).toBeGreaterThanOrEqual(3.0);

    // 3-digit hex expansion & invalid fallback
    expect(normalizeHex("#abc")).toBe("#AABBCC");
    expect(normalizeHex("not-a-color")).toBeNull();
    const fallback = computeAccentTokens("invalid", "dark");
    expect(fallback.accentRaw).toBe(DEFAULT_ACCENT_HEX);
  });
});
