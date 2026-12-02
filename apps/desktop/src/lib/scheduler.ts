const ALLOWED_SCHEDULED_PROTOCOLS = new Set(["http:", "https:", "ftp:", "ftps:", "magnet:"]);

/** Formats a local `Date` as `YYYY-MM-DD` for `<input type="date">`. */
export function formatLocalDateInput(date: Date): string {
  const y = date.getFullYear();
  const m = String(date.getMonth() + 1).padStart(2, "0");
  const d = String(date.getDate()).padStart(2, "0");
  return `${y}-${m}-${d}`;
}

/** Formats a local `Date` as `HH:MM` for `<input type="time">`. */
export function formatLocalTimeInput(date: Date): string {
  const hh = String(date.getHours()).padStart(2, "0");
  const mm = String(date.getMinutes()).padStart(2, "0");
  return `${hh}:${mm}`;
}

/** Returns default future local date/time values (1 hour from `now`, zeroed seconds). */
export function defaultScheduledDateTime(now: Date = new Date()): {
  date: string;
  time: string;
} {
  const target = new Date(now.getTime() + 60 * 60 * 1000);
  target.setSeconds(0, 0);
  return {
    date: formatLocalDateInput(target),
    time: formatLocalTimeInput(target),
  };
}

/**
 * Resolves `YYYY-MM-DD` and `HH:MM` (or `HH:MM:SS`) inputs as local wall-clock Unix epoch ms.
 * Returns `null` if either string is malformed or does not represent a real calendar date.
 */
export function parseLocalDateTimeMs(dateStr: string, timeStr: string): number | null {
  const dm = /^(\d{4})-(\d{2})-(\d{2})$/.exec(dateStr.trim());
  const tm = /^(\d{2}):(\d{2})(?::(\d{2}))?$/.exec(timeStr.trim());
  if (!dm || !tm) return null;

  const year = Number(dm[1]);
  const month = Number(dm[2]);
  const day = Number(dm[3]);
  const hour = Number(tm[1]);
  const minute = Number(tm[2]);
  const second = tm[3] ? Number(tm[3]) : 0;

  if (
    month < 1 ||
    month > 12 ||
    day < 1 ||
    day > 31 ||
    hour > 23 ||
    minute > 59 ||
    second > 59
  ) {
    return null;
  }

  const dt = new Date(year, month - 1, day, hour, minute, second, 0);
  if (
    Number.isNaN(dt.getTime()) ||
    dt.getFullYear() !== year ||
    dt.getMonth() !== month - 1 ||
    dt.getDate() !== day
  ) {
    return null;
  }
  return dt.getTime();
}

/** Validates whether `raw` is a supported scheduled download URL (`http`, `https`, `ftp`, `ftps`, `magnet`). */
export function isValidScheduledDownloadUrl(raw: string): boolean {
  const trimmed = raw.trim();
  if (!trimmed) return false;
  try {
    const parsed = new URL(trimmed);
    const proto = parsed.protocol.toLowerCase();
    if (!ALLOWED_SCHEDULED_PROTOCOLS.has(proto)) return false;
    if (proto === "magnet:") {
      return trimmed.length > "magnet:".length;
    }
    return parsed.hostname.length > 0;
  } catch {
    return false;
  }
}

/**
 * Parses an optional KB/s string into `bytes/sec`, returning `{ ok: true, bps }` or `{ ok: false }`.
 * Empty input resolves to `null` (unlimited); non-empty input must be a positive finite number.
 */
export function parseOptionalSpeedLimitKbps(
  raw: string
): { ok: true; bps: number | null } | { ok: false } {
  const trimmed = raw.trim();
  if (!trimmed) {
    return { ok: true, bps: null };
  }
  const n = Number(trimmed);
  if (!Number.isFinite(n) || n <= 0) {
    return { ok: false };
  }
  return { ok: true, bps: Math.round(n * 1024) };
}
