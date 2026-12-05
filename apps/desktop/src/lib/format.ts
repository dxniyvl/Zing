/**
 * Zero-jitter formatting utilities (`docs/DESIGN_SYSTEM.md` §3.2)
 * - Fixed decimal places so live 60 Hz telemetry columns never jump horizontally.
 * - Middle-ellipsis truncation preserving file extensions (`.iso`, `.mp4`, `.tar.gz`).
 */

const KB = 1024;
const MB = 1024 * KB;
const GB = 1024 * MB;
const TB = 1024 * GB;

export function formatBytes(bytes: number | null | undefined): string {
  if (bytes == null || !Number.isFinite(bytes) || bytes < 0) return "--";
  if (bytes < KB) return `${Math.round(bytes)} B`;
  if (bytes < MB) return `${(bytes / KB).toFixed(1)} KB`;
  if (bytes < GB) return `${(bytes / MB).toFixed(2)} MB`;
  if (bytes < TB) return `${(bytes / GB).toFixed(2)} GB`;
  return `${(bytes / TB).toFixed(2)} TB`;
}

/**
 * Formats an estimated total size with a `~` prefix and coarse rounding (e.g. `~140 MB`)
 * so partial clip or HLS/DASH estimates look clean and steady while downloading.
 */
export function formatEstimatedBytes(bytes: number | null | undefined): string {
  if (bytes == null || !Number.isFinite(bytes) || bytes < 0) return "--";
  if (bytes < KB) return `~${Math.round(bytes)} B`;
  if (bytes < MB) return `~${Math.round(bytes / KB)} KB`;
  if (bytes < 10 * MB) return `~${(bytes / MB).toFixed(1)} MB`;
  if (bytes < GB) return `~${Math.round(bytes / MB)} MB`;
  if (bytes < TB) return `~${(bytes / GB).toFixed(1)} GB`;
  return `~${(bytes / TB).toFixed(1)} TB`;
}

export function formatSpeed(bps: number | null | undefined): string {
  if (bps == null || !Number.isFinite(bps) || bps <= 0) return "0 KB/s";
  if (bps < KB) return `${Math.round(bps)} B/s`;
  if (bps < MB) return `${Math.round(bps / KB)} KB/s`;
  if (bps < GB) return `${(bps / MB).toFixed(1)} MB/s`;
  return `${(bps / GB).toFixed(1)} GB/s`;
}

export function formatPercent(downloaded: number, total: number | null | undefined): string {
  if (total == null || total <= 0) return "--.-%";
  const pct = Math.max(0, Math.min(100, (downloaded / total) * 100));
  return `${pct.toFixed(1)}%`;
}

export function formatEta(seconds: number | null | undefined): string {
  if (seconds == null || !Number.isFinite(seconds) || seconds < 0) return "--:--";
  const s = Math.floor(seconds);
  if (s >= 86400) {
    const days = Math.floor(s / 86400);
    const hrs = Math.floor((s % 86400) / 3600);
    return `${days}d ${String(hrs).padStart(2, "0")}h`;
  }
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const rem = s % 60;
  if (h > 0) {
    return `${String(h).padStart(2, "0")}:${String(m).padStart(2, "0")}:${String(rem).padStart(2, "0")}`;
  }
  return `${String(m).padStart(2, "0")}:${String(rem).padStart(2, "0")}`;
}

/**
 * Truncates long filenames with middle ellipsis while always preserving the file extension
 * (e.g., `ubuntu-24.04.1-desktop...amd64.iso`).
 */
export function truncateMiddleFilename(filename: string, maxChars = 46): string {
  if (filename.length <= maxChars || maxChars < 12) return filename;
  const lastDot = filename.lastIndexOf(".");
  const hasExt = lastDot > 0 && filename.length - lastDot <= 12;
  const ext = hasExt ? filename.slice(lastDot) : "";
  const stem = hasExt ? filename.slice(0, lastDot) : filename;

  const budget = maxChars - ext.length - 1; // 1 for '…'
  if (budget <= 4) {
    return `${filename.slice(0, Math.max(4, maxChars - 1))}…`;
  }
  const head = Math.ceil(budget * 0.65);
  const tail = Math.max(2, budget - head);
  return `${stem.slice(0, head)}…${stem.slice(-tail)}${ext}`;
}

/** Exponential frame-rate-independent smoothing alpha (`docs/DESIGN_SYSTEM.md` §4.3). */
export function computeLerpAlpha(dtSeconds: number, rate = 18): number {
  if (!Number.isFinite(dtSeconds) || dtSeconds <= 0) return 0;
  return 1 - Math.exp(-rate * Math.min(dtSeconds, 0.25));
}

export function extractDomain(rawUrl: string): string {
  try {
    return new URL(rawUrl).hostname;
  } catch {
    return "";
  }
}

export function formatRatio(ratioPercent: number | null | undefined): string {
  if (ratioPercent == null || !Number.isFinite(ratioPercent) || ratioPercent < 0) return "0.0x";
  const rounded = Math.round(ratioPercent);
  const ratio = rounded / 100;
  return rounded % 10 === 0 ? `${ratio.toFixed(1)}x` : `${ratio.toFixed(2)}x`;
}

export function formatInfoHashShort(
  infoHash: string | null | undefined,
  head = 8,
  tail = 4
): string {
  const clean = (infoHash ?? "").trim();
  if (!clean) return "--";
  if (clean.toLowerCase() === "ephemeral") return "ephemeral";
  if (clean.length <= head + tail + 1) return clean;
  return `${clean.slice(0, head)}…${clean.slice(-tail)}`;
}

export function isMagnetUri(raw: string): boolean {
  return /^\s*magnet:\?/i.test(raw);
}

export function isTorrentUrlOrMagnet(raw: string): boolean {
  const trimmed = raw.trim();
  if (!trimmed) return false;
  if (isMagnetUri(trimmed)) return true;
  try {
    const parsed = new URL(trimmed);
    return (
      (parsed.protocol === "http:" || parsed.protocol === "https:") &&
      parsed.pathname.toLowerCase().endsWith(".torrent")
    );
  } catch {
    return false;
  }
}
