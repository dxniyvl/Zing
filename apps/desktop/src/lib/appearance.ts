import { getCurrentWebview } from "@tauri-apps/api/webview";

export const MIN_UI_SCALE_PERCENT = 80;
export const MAX_UI_SCALE_PERCENT = 150;
export const UI_SCALE_STEP_PERCENT = 5;
export const DEFAULT_UI_SCALE_PERCENT = 100;

export function clampUiScalePercent(raw?: number | null): number {
  if (typeof raw !== "number" || !Number.isFinite(raw)) {
    return DEFAULT_UI_SCALE_PERCENT;
  }
  return Math.min(MAX_UI_SCALE_PERCENT, Math.max(MIN_UI_SCALE_PERCENT, Math.round(raw)));
}

export function isWindows10Build(windowsBuild?: number | null): boolean {
  return typeof windowsBuild === "number" && windowsBuild > 0 && windowsBuild < 22000;
}

export function effectiveBackdropForOs(backdropMode: string, windowsBuild?: number | null): string {
  if (isWindows10Build(windowsBuild)) {
    return "solid";
  }
  return backdropMode === "solid"
    ? "solid"
    : backdropMode === "acrylic"
      ? "acrylic"
      : "mica";
}

export function applyUiScaleToDocument(
  rawPercent?: number | null,
  lastApplied?: { current: number }
): number {
  const pct = clampUiScalePercent(rawPercent);
  const factor = pct / 100;

  if (lastApplied && lastApplied.current === pct) {
    return pct;
  }
  if (lastApplied) {
    lastApplied.current = pct;
  }

  if (typeof document !== "undefined") {
    document.documentElement.setAttribute("data-ui-scale", String(pct));
  }

  const inTauri = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
  if (inTauri) {
    getCurrentWebview()
      .setZoom(factor)
      .catch(() => {
        if (typeof document !== "undefined") {
          document.documentElement.style.zoom = pct === 100 ? "" : String(factor);
        }
      });
  } else if (typeof document !== "undefined") {
    document.documentElement.style.zoom = pct === 100 ? "" : String(factor);
  }

  try {
    if (typeof localStorage !== "undefined") {
      localStorage.setItem("zing.uiScalePercent", String(pct));
    }
  } catch {}

  return pct;
}
