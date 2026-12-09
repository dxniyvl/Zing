/**
 * Helpers for controlled numeric draft inputs (listen port, seeding ratio, seeding duration)
 * so digit-by-digit typing is never snapped back before onBlur clamping.
 */

export function parseListenPortDraft(raw: string): number | null | undefined {
  const trimmed = raw.trim();
  if (trimmed === "" || trimmed === "0") {
    return null;
  }
  const v = Number(trimmed);
  if (!Number.isFinite(v)) {
    return undefined;
  }
  const rounded = Math.round(v);
  if (rounded >= 1024 && rounded <= 65535) {
    return rounded;
  }
  return undefined;
}

export function clampListenPortOnBlur(raw: string): { value: number | null; text: string } {
  const trimmed = raw.trim();
  const v = Number(trimmed);
  if (!trimmed || !Number.isFinite(v) || v <= 0) {
    return { value: null, text: "0" };
  }
  const clamped = Math.min(65535, Math.max(1024, Math.round(v)));
  return { value: clamped, text: String(clamped) };
}

export function formatRatioPercentDraft(percent: number): string {
  const x = Math.max(0.1, percent / 100);
  return String(Number(x.toFixed(2)));
}

export function parseRatioLimitDraft(raw: string): number | undefined {
  const trimmed = raw.trim();
  if (!trimmed) return undefined;
  const v = Number(trimmed);
  if (!Number.isFinite(v) || v < 0.1) {
    return undefined;
  }
  const clamped = Math.min(100, v);
  return Math.round(clamped * 100);
}

export function clampRatioLimitOnBlur(
  raw: string,
  fallbackPercent: number
): { percent: number; text: string } {
  const trimmed = raw.trim();
  const v = Number(trimmed);
  const effective =
    trimmed !== "" && Number.isFinite(v) && v > 0
      ? Math.min(100, Math.max(0.1, v))
      : Math.min(100, Math.max(0.1, fallbackPercent / 100));
  const percent = Math.round(effective * 100);
  return { percent, text: formatRatioPercentDraft(percent) };
}

export function parseTimeLimitDraft(raw: string): number | undefined {
  const trimmed = raw.trim();
  if (!trimmed) return undefined;
  const v = Number(trimmed);
  if (!Number.isFinite(v) || v < 60) {
    return undefined;
  }
  return Math.round(v);
}

export function clampTimeLimitOnBlur(
  raw: string,
  fallbackSecs: number
): { secs: number; text: string } {
  const trimmed = raw.trim();
  const v = Number(trimmed);
  const secs =
    trimmed !== "" && Number.isFinite(v) && v > 0
      ? Math.max(60, Math.round(v))
      : Math.max(60, Math.round(fallbackSecs));
  return { secs, text: String(secs) };
}
