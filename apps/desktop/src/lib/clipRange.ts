export interface ClipValidationResult {
  valid: boolean;
  startSecs: number | null;
  endSecs: number | null;
  clipDurationSecs: number | null;
  isPartial: boolean;
  error: string | null;
}

const MAX_CLIP_SECS = 7 * 86_400;

/**
 * Parses a user-entered timestamp (`SS`, `SS.d`, `MM:SS`, `MM:SS.d`, `HH:MM:SS`, `HH:MM:SS.d`)
 * into non-negative seconds. Returns `null` for malformed or out-of-range inputs.
 */
export function parseTimestampToSeconds(raw: string): number | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;

  const parts = trimmed.split(":");
  if (parts.length > 3) return null;

  const numRe = /^\d+(?:\.\d{1,3})?$/;
  const intRe = /^\d+$/;

  let total = 0;
  if (parts.length === 1) {
    if (!numRe.test(parts[0])) return null;
    total = Number.parseFloat(parts[0]);
  } else if (parts.length === 2) {
    if (!intRe.test(parts[0]) || !numRe.test(parts[1])) return null;
    const m = Number.parseInt(parts[0], 10);
    const s = Number.parseFloat(parts[1]);
    if (s >= 60) return null;
    total = m * 60 + s;
  } else {
    if (!intRe.test(parts[0]) || !intRe.test(parts[1]) || !numRe.test(parts[2])) return null;
    const h = Number.parseInt(parts[0], 10);
    const m = Number.parseInt(parts[1], 10);
    const s = Number.parseFloat(parts[2]);
    if (m >= 60 || s >= 60) return null;
    total = h * 3600 + m * 60 + s;
  }

  if (!Number.isFinite(total) || total < 0 || total > MAX_CLIP_SECS) {
    return null;
  }
  return Math.round(total * 1000) / 1000;
}

/**
 * Formats seconds into `M:SS` or `H:MM:SS` (preserving tenths only when fractional).
 */
export function formatSecondsToTimestamp(secs: number, forceHours = false): string {
  if (!Number.isFinite(secs) || secs < 0) return "0:00";
  const rounded = Math.round(secs * 10) / 10;
  const whole = Math.floor(rounded);
  const tenths = Math.round((rounded - whole) * 10);

  const h = Math.floor(whole / 3600);
  const m = Math.floor((whole % 3600) / 60);
  const s = whole % 60;
  const frac = tenths > 0 && tenths < 10 ? `.${tenths}` : "";

  if (h > 0 || forceHours) {
    return `${h}:${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}${frac}`;
  }
  return `${m}:${String(s).padStart(2, "0")}${frac}`;
}

/**
 * Formats a Windows-safe filename clip suffix (using `-` instead of `:`), e.g. `[01-15 to 03-40]`.
 */
export function formatClipFilenameSuffix(startSecs: number, endSecs: number | null): string {
  const showHours = startSecs >= 3600 || (endSecs != null && endSecs >= 3600);
  const fmt = (val: number) => {
    const whole = Math.max(0, Math.round(val));
    const h = Math.floor(whole / 3600);
    const m = Math.floor((whole % 3600) / 60);
    const s = whole % 60;
    if (showHours) {
      return `${String(h).padStart(2, "0")}-${String(m).padStart(2, "0")}-${String(s).padStart(2, "0")}`;
    }
    return `${String(m).padStart(2, "0")}-${String(s).padStart(2, "0")}`;
  };
  return endSecs != null ? `[${fmt(startSecs)} - ${fmt(endSecs)}]` : `[${fmt(startSecs)} - end]`;
}

/**
 * Validates Start / End timestamp text fields against an optional total video duration.
 */
export function validateClipSelection(
  startRaw: string,
  endRaw: string,
  durationSecs?: number | null
): ClipValidationResult {
  const hasDur = durationSecs != null && Number.isFinite(durationSecs) && durationSecs > 0;
  const maxDur = hasDur ? durationSecs! : null;

  const trimmedStart = startRaw.trim();
  const trimmedEnd = endRaw.trim();

  const startSecs = trimmedStart === "" ? 0 : parseTimestampToSeconds(trimmedStart);
  if (startSecs === null) {
    return {
      valid: false,
      startSecs: null,
      endSecs: null,
      clipDurationSecs: null,
      isPartial: false,
      error: "Invalid start time. Use MM:SS or HH:MM:SS.",
    };
  }

  let endSecs: number | null;
  if (trimmedEnd === "") {
    endSecs = maxDur;
  } else {
    endSecs = parseTimestampToSeconds(trimmedEnd);
    if (endSecs === null) {
      return {
        valid: false,
        startSecs,
        endSecs: null,
        clipDurationSecs: null,
        isPartial: false,
        error: "Invalid end time. Use MM:SS or HH:MM:SS.",
      };
    }
  }

  if (maxDur != null && startSecs >= maxDur) {
    return {
      valid: false,
      startSecs,
      endSecs,
      clipDurationSecs: null,
      isPartial: false,
      error: `Start time must be before video end (${formatSecondsToTimestamp(maxDur)}).`,
    };
  }

  if (maxDur != null && endSecs != null) {
    // Tolerate up to 0.9s rounding from displayed rounded duration (e.g. 1089.3 -> 18:09 / 18:10).
    if (endSecs > maxDur + 0.9) {
      return {
        valid: false,
        startSecs,
        endSecs,
        clipDurationSecs: null,
        isPartial: false,
        error: `End time exceeds video duration (${formatSecondsToTimestamp(maxDur)}).`,
      };
    }
    if (endSecs > maxDur) {
      endSecs = maxDur;
    }
  }

  if (endSecs != null && endSecs - startSecs < 0.1) {
    return {
      valid: false,
      startSecs,
      endSecs,
      clipDurationSecs: null,
      isPartial: false,
      error: "End time must be after start time.",
    };
  }

  const startsAfterZero = startSecs > 0.05;
  const endsBeforeFull =
    endSecs != null && (maxDur == null || endSecs < maxDur - 0.5);
  const isPartial = startsAfterZero || endsBeforeFull;
  const clipDurationSecs = endSecs != null ? Math.max(0, endSecs - startSecs) : null;

  return {
    valid: true,
    startSecs,
    endSecs,
    clipDurationSecs,
    isPartial,
    error: null,
  };
}

/**
 * Estimates clipped file size proportionally from full video size and duration.
 */
export function estimateClipBytes(
  fullBytes: number | null | undefined,
  clipDurationSecs: number | null,
  totalDurationSecs: number | null | undefined
): number | null {
  if (
    fullBytes == null ||
    !Number.isFinite(fullBytes) ||
    fullBytes <= 0 ||
    clipDurationSecs == null ||
    !Number.isFinite(clipDurationSecs) ||
    clipDurationSecs <= 0 ||
    totalDurationSecs == null ||
    !Number.isFinite(totalDurationSecs) ||
    totalDurationSecs <= 0
  ) {
    return null;
  }
  const ratio = Math.min(1, Math.max(0, clipDurationSecs / totalDurationSecs));
  return Math.max(1024, Math.round(fullBytes * ratio));
}
