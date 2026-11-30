/**
 * Zing Accent Color Engine (`docs/DESIGN_SYSTEM.md` §2.2)
 *
 * Default accent is Neutral Graphite Grey (#71717A) with optical contrast adaptation
 * in both Dark Mode and Light Mode. Custom `#RRGGBB` inputs are clamped in OKLCH
 * lightness space and paired with WCAG-compliant `--accent-contrast`.
 */

export interface AccentPreset {
  id: string;
  name: string;
  hex: string;
}

export const DEFAULT_ACCENT_HEX = "#71717A";

export const ACCENT_PRESETS: AccentPreset[] = [
  { id: "graphite", name: "Graphite Grey", hex: "#71717A" },
  { id: "slate-ice", name: "Slate Ice", hex: "#64748B" },
  { id: "cobalt", name: "Cobalt", hex: "#3B82F6" },
  { id: "violet", name: "Violet", hex: "#8B5CF6" },
  { id: "emerald", name: "Emerald", hex: "#10B981" },
  { id: "amber", name: "Amber", hex: "#F59E0B" },
  { id: "crimson", name: "Crimson", hex: "#E11D48" },
];

export interface AccentTokens {
  accent: string;
  accentRaw: string;
  accentSoft: string;
  accentContrast: "#09090B" | "#FAFAFA";
  accentGlow: string;
}

export function normalizeHex(input: string): string | null {
  const cleaned = input.trim().replace(/^#/, "");
  if (/^[0-9a-fA-F]{3}$/.test(cleaned)) {
    const expanded = cleaned
      .split("")
      .map((c) => c + c)
      .join("")
      .toUpperCase();
    return `#${expanded}`;
  }
  if (/^[0-9a-fA-F]{6}$/.test(cleaned)) {
    return `#${cleaned.toUpperCase()}`;
  }
  return null;
}

export function hexToRgb(hex: string): [number, number, number] {
  const norm = normalizeHex(hex) ?? DEFAULT_ACCENT_HEX;
  const r = parseInt(norm.slice(1, 3), 16);
  const g = parseInt(norm.slice(3, 5), 16);
  const b = parseInt(norm.slice(5, 7), 16);
  return [r, g, b];
}

export function rgbToHex(r: number, g: number, b: number): string {
  const clamp = (n: number) => Math.max(0, Math.min(255, Math.round(n)));
  return (
    "#" +
    [clamp(r), clamp(g), clamp(b)]
      .map((v) => v.toString(16).padStart(2, "0"))
      .join("")
      .toUpperCase()
  );
}

function srgbToLinear(c: number): number {
  const v = c / 255;
  return v <= 0.04045 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4);
}

function linearToSrgb(l: number): number {
  const clamped = Math.max(0, Math.min(1, l));
  const v =
    clamped <= 0.0031308
      ? 12.92 * clamped
      : 1.055 * Math.pow(clamped, 1 / 2.4) - 0.055;
  return Math.round(v * 255);
}

export function relativeLuminance(hex: string): number {
  const [r, g, b] = hexToRgb(hex);
  return 0.2126 * srgbToLinear(r) + 0.7152 * srgbToLinear(g) + 0.0722 * srgbToLinear(b);
}

/** Converts sRGB (0..255) to OKLCH `(L, C, H_rad)` for perceptual lightness clamping. */
function rgbToOklch(r: number, g: number, b: number): [number, number, number] {
  const lr = srgbToLinear(r);
  const lg = srgbToLinear(g);
  const lb = srgbToLinear(b);

  const l = Math.cbrt(0.4122214708 * lr + 0.5363325363 * lg + 0.0514459929 * lb);
  const m = Math.cbrt(0.2119034982 * lr + 0.6806995451 * lg + 0.1073969566 * lb);
  const s = Math.cbrt(0.0883024619 * lr + 0.2817188376 * lg + 0.6299787005 * lb);

  const L = 0.2104542553 * l + 0.793617785 * m - 0.0040720468 * s;
  const a = 1.9779984951 * l - 2.428592205 * m + 0.4505937099 * s;
  const bk = 0.0259040371 * l + 0.7827717662 * m - 0.808675766 * s;

  const C = Math.hypot(a, bk);
  const H = Math.atan2(bk, a);
  return [L, C, H];
}

function oklchToRgb(L: number, C: number, H: number): [number, number, number] {
  const a = C * Math.cos(H);
  const bk = C * Math.sin(H);

  const l_ = L + 0.3963377774 * a + 0.2158037573 * bk;
  const m_ = L - 0.1055613458 * a - 0.0638541728 * bk;
  const s_ = L - 0.0894841775 * a - 1.291485548 * bk;

  const l = l_ * l_ * l_;
  const m = m_ * m_ * m_;
  const s = s_ * s_ * s_;

  const lr = +4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s;
  const lg = -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s;
  const lb = -0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s;

  return [linearToSrgb(lr), linearToSrgb(lg), linearToSrgb(lb)];
}

/**
 * Computes calibrated `--accent`, `--accent-soft`, `--accent-contrast`, and `--accent-glow`
 * tokens for a given `#RRGGBB` color and effective theme (`"dark"` | `"light"`).
 */
export function computeAccentTokens(rawHex: string, theme: "dark" | "light"): AccentTokens {
  const norm = normalizeHex(rawHex) ?? DEFAULT_ACCENT_HEX;

  // Hand-calibrated default Neutral Graphite Grey per `docs/DESIGN_SYSTEM.md` §2.2
  if (norm === DEFAULT_ACCENT_HEX) {
    if (theme === "dark") {
      return {
        accent: "#A1A1AA",
        accentRaw: DEFAULT_ACCENT_HEX,
        accentSoft: "rgba(113, 113, 122, 0.18)",
        accentContrast: "#09090B",
        accentGlow: "rgba(161, 161, 170, 0.24)",
      };
    }
    return {
      accent: "#52525B",
      accentRaw: DEFAULT_ACCENT_HEX,
      accentSoft: "rgba(113, 113, 122, 0.13)",
      accentContrast: "#FAFAFA",
      accentGlow: "rgba(113, 113, 122, 0.20)",
    };
  }

  const [r, g, b] = hexToRgb(norm);
  const [L, C, H] = rgbToOklch(r, g, b);
  const clampedL =
    theme === "dark"
      ? Math.max(0.58, Math.min(0.82, L))
      : Math.max(0.38, Math.min(0.62, L));

  const [ar, ag, ab] = oklchToRgb(clampedL, C, H);
  const adjustedHex = rgbToHex(ar, ag, ab);
  const lum = relativeLuminance(adjustedHex);
  const darkLum = relativeLuminance("#09090B");
  const lightLum = relativeLuminance("#FAFAFA");
  const contrastWithDark = (Math.max(lum, darkLum) + 0.05) / (Math.min(lum, darkLum) + 0.05);
  const contrastWithLight = (Math.max(lum, lightLum) + 0.05) / (Math.min(lum, lightLum) + 0.05);
  const contrast: "#09090B" | "#FAFAFA" =
    contrastWithDark >= contrastWithLight ? "#09090B" : "#FAFAFA";
  const softAlpha = theme === "dark" ? 0.18 : 0.14;
  const glowAlpha = theme === "dark" ? 0.28 : 0.24;

  return {
    accent: adjustedHex,
    accentRaw: norm,
    accentSoft: `rgba(${ar}, ${ag}, ${ab}, ${softAlpha})`,
    accentContrast: contrast,
    accentGlow: `rgba(${ar}, ${ag}, ${ab}, ${glowAlpha})`,
  };
}

/** Applies computed accent CSS custom properties directly onto `document.documentElement`. */
export function applyAccentToDocument(rawHex: string, theme: "dark" | "light"): AccentTokens {
  const tokens = computeAccentTokens(rawHex, theme);
  if (typeof document !== "undefined") {
    const root = document.documentElement;
    root.style.setProperty("--accent", tokens.accent);
    root.style.setProperty("--accent-raw", tokens.accentRaw);
    root.style.setProperty("--accent-soft", tokens.accentSoft);
    root.style.setProperty("--accent-contrast", tokens.accentContrast);
    root.style.setProperty("--accent-glow", tokens.accentGlow);
  }
  return tokens;
}
