import type {
  DownloadSummary,
  InspectedSegments,
  ProgressDelta,
  ProgressTick,
} from "@zing/protocol";
import { computeLerpAlpha } from "./format";

export interface LiveItemMetrics {
  dlBytes: number;
  totalBytes: number | null;
  bps: number;
  /** 1-second averaged speed (bytes/sec) updated every 1 second for readable UI display. */
  displayBps: number;
  etaS: number | null;
  /** ETA (seconds) computed from remaining bytes / 10-second rolling average speed, refreshed every 1s. */
  displayEtaS: number | null;
  conn: number;
  stagePct: number | null;
  totalEstimated?: boolean;
  ratio: number;
  upBps?: number;
  uploadedBytes?: number;
  peers?: number;
  seeds?: number;
  seeding?: boolean;
}

export interface GlobalTelemetrySnapshot {
  tickMs: number;
  globalBps: number;
  /** 1-second averaged global speed (bytes/sec) updated every 1 second for readable UI display. */
  displayGlobalBps: number;
  activeCount: number;
  queuedCount: number;
  overallRatio: number;
}

type VoidListener = () => void;
type SegmentListener = (segments: InspectedSegments | null) => void;

const SPARKLINE_POINTS = 60;
export const SPEED_DISPLAY_INTERVAL_MS = 1000;
export const ETA_WINDOW_MS = 10_000;
export const ETA_DISPLAY_INTERVAL_MS = 1000;
const ETA_SAMPLE_STEP_MS = 200;

/**
 * Computes a steady, human-readable window average of speed samples, updating its
 * displayed value once every `intervalMs` (default 1,000 ms).
 */
export class SpeedAverager {
  private displayBps = 0;
  private windowStartMs: number | null = null;
  private sum = 0;
  private count = 0;

  constructor(private readonly intervalMs: number = SPEED_DISPLAY_INTERVAL_MS) {}

  sample(bps: number, tickMs: number): number {
    if (this.windowStartMs === null) {
      if (bps > 0) {
        this.displayBps = Math.round(bps);
        this.windowStartMs = tickMs;
        this.sum = 0;
        this.count = 0;
      } else {
        this.displayBps = 0;
      }
      return this.displayBps;
    }

    if (tickMs < this.windowStartMs) {
      this.windowStartMs = tickMs;
      this.sum = 0;
      this.count = 0;
    }

    this.sum += bps;
    this.count += 1;

    if (tickMs - this.windowStartMs >= this.intervalMs) {
      this.displayBps = Math.round(this.sum / this.count);
      this.sum = 0;
      this.count = 0;
      this.windowStartMs = this.displayBps > 0 ? tickMs : null;
    }

    return this.displayBps;
  }

  reset(bps = 0): void {
    this.displayBps = Math.round(bps);
    this.windowStartMs = null;
    this.sum = 0;
    this.count = 0;
  }

  get value(): number {
    return this.displayBps;
  }
}

/**
 * Estimates remaining download time (`remainingBytes / avgSpeedLast10s`) using a rolling
 * 10-second byte-progress window and refreshes the displayed ETA once per second so
 * the countdown reads cleanly without millisecond jitter.
 */
export class EtaEstimator {
  private samples: Array<{ tickMs: number; dlBytes: number }> = [];
  private displayEtaS: number | null = null;
  private lastDisplayUpdateMs: number | null = null;

  constructor(
    private readonly windowMs: number = ETA_WINDOW_MS,
    private readonly displayIntervalMs: number = ETA_DISPLAY_INTERVAL_MS
  ) {}

  sample(
    dlBytes: number,
    totalBytes: number | null,
    instantBps: number,
    tickMs: number
  ): number | null {
    if (totalBytes == null || totalBytes <= 0) {
      this.displayEtaS = null;
      return null;
    }
    if (dlBytes >= totalBytes) {
      this.displayEtaS = 0;
      this.lastDisplayUpdateMs = tickMs;
      return 0;
    }

    // Reset sliding window if clock jumped backwards or download restarted from fewer bytes
    const last = this.samples[this.samples.length - 1];
    if (last && (tickMs < last.tickMs || dlBytes < last.dlBytes)) {
      this.samples = [];
      this.lastDisplayUpdateMs = null;
    }

    if (
      this.samples.length === 0 ||
      tickMs - this.samples[this.samples.length - 1].tickMs >= ETA_SAMPLE_STEP_MS
    ) {
      this.samples.push({ tickMs, dlBytes });
    }

    // Prune samples older than the rolling window while keeping one anchor near `tickMs - windowMs`
    while (
      this.samples.length > 1 &&
      tickMs - this.samples[1].tickMs >= this.windowMs
    ) {
      this.samples.shift();
    }

    const oldest = this.samples[0];
    const elapsedMs = tickMs - oldest.tickMs;
    const deltaBytes = dlBytes - oldest.dlBytes;

    // Use exact rolling bytes/sec over the last <=10s once >=500ms of progress exists;
    // fall back to instantaneous speed during the initial startup half-second.
    const avgBps =
      elapsedMs >= 500 && deltaBytes >= 0
        ? deltaBytes / (elapsedMs / 1000)
        : instantBps > 0
        ? instantBps
        : 0;

    const remaining = Math.max(0, totalBytes - dlBytes);
    const computedEta =
      avgBps > 0 ? Math.max(1, Math.round(remaining / avgBps)) : null;

    if (
      this.lastDisplayUpdateMs === null ||
      (this.displayEtaS === null && computedEta !== null) ||
      tickMs - this.lastDisplayUpdateMs >= this.displayIntervalMs
    ) {
      this.displayEtaS = computedEta;
      this.lastDisplayUpdateMs = tickMs;
    }

    return this.displayEtaS;
  }

  reset(): void {
    this.samples = [];
    this.displayEtaS = null;
    this.lastDisplayUpdateMs = null;
  }

  get value(): number | null {
    return this.displayEtaS;
  }
}

/**
 * High-frequency telemetry store keeping 30–60 Hz `ProgressTick` mutations outside
 * React's full-tree reconciliation.
 *
 * - Per-row progress bars register DOM fill elements directly into a single shared
 *   `requestAnimationFrame` loop that smoothly interpolates `transform: scaleX(...)`
 *   using frame-rate-independent exponential smoothing (`1 - exp(-18 * dt)`) — zero
 *   React re-renders per animation frame!
 * - Inspector speed sparkline & 32-segment `<canvas>` read directly from ring buffers.
 */
class TelemetryStore {
  private items = new Map<string, LiveItemMetrics>();
  private itemSpeedAvg = new Map<string, SpeedAverager>();
  private itemEtaEst = new Map<string, EtaEstimator>();
  private globalSpeedAvg = new SpeedAverager();
  private itemListeners = new Map<string, Set<VoidListener>>();
  private globalListeners = new Set<VoidListener>();
  private segmentListeners = new Set<SegmentListener>();
  private speedHistory = new Map<string, number[]>();
  private inspectedSegments: InspectedSegments | null = null;

  private globalState: GlobalTelemetrySnapshot = {
    tickMs: 0,
    globalBps: 0,
    displayGlobalBps: 0,
    activeCount: 0,
    queuedCount: 0,
    overallRatio: 0,
  };

  // rAF-driven GPU scaleX interpolator
  private barNodes = new Map<
    string,
    { el: HTMLElement; currentRatio: number; targetRatio: number }
  >();
  private rafId: number | null = null;
  private lastRafMs = 0;

  // Visibility-gated pull-polling state (zero ExecuteScript push calls)
  private pollFetcher: ((inspectedId: string | null) => Promise<ProgressTick>) | null = null;
  private pollTimer: number | null = null;
  private pollInFlight = false;
  private pollHasActive = false;
  private pollInspectedId: string | null = null;
  private pollActive = false;

  startPolling(fetcher: (inspectedId: string | null) => Promise<ProgressTick>): () => void {
    this.stopPolling();
    this.pollFetcher = fetcher;
    this.pollActive = true;

    const onVisibilityOrFocus = () => {
      if (typeof document !== "undefined" && document.hidden) {
        this.clearPollTimer();
      } else if (this.pollHasActive || this.globalState.activeCount > 0) {
        this.wakePoll();
      }
    };

    if (typeof document !== "undefined") {
      document.addEventListener("visibilitychange", onVisibilityOrFocus);
    }
    if (typeof window !== "undefined") {
      window.addEventListener("focus", onVisibilityOrFocus);
    }

    if (this.pollHasActive || this.globalState.activeCount > 0) {
      this.wakePoll();
    }

    return () => {
      this.stopPolling();
      if (typeof document !== "undefined") {
        document.removeEventListener("visibilitychange", onVisibilityOrFocus);
      }
      if (typeof window !== "undefined") {
        window.removeEventListener("focus", onVisibilityOrFocus);
      }
    };
  }

  private stopPolling() {
    this.pollActive = false;
    this.pollFetcher = null;
    this.clearPollTimer();
  }

  private clearPollTimer() {
    if (this.pollTimer !== null && typeof window !== "undefined") {
      window.clearTimeout(this.pollTimer);
      this.pollTimer = null;
    }
  }

  setPollingContext(hasActive: boolean, inspectedId: string | null) {
    const becameActive = !this.pollHasActive && hasActive;
    const inspectedChanged = this.pollInspectedId !== inspectedId;
    this.pollHasActive = hasActive;
    this.pollInspectedId = inspectedId;

    if (!hasActive && this.globalState.activeCount === 0) {
      this.clearPollTimer();
      return;
    }
    if (becameActive || (inspectedChanged && hasActive)) {
      this.wakePoll();
    }
  }

  wakePoll() {
    if (!this.pollActive || !this.pollFetcher) return;
    if (typeof document !== "undefined" && document.hidden) return;
    if (this.pollInFlight) return;
    this.clearPollTimer();
    void this.runPollTick();
  }

  private async runPollTick() {
    if (!this.pollActive || !this.pollFetcher || this.pollInFlight) return;
    if (typeof document !== "undefined" && document.hidden) return;

    this.pollInFlight = true;
    try {
      const tick = await this.pollFetcher(this.pollInspectedId);
      if (this.pollActive) {
        this.ingestTick(tick);
      }
    } catch {
      // Ignore transient IPC errors while window is closing/reopening
    } finally {
      this.pollInFlight = false;
    }

    if (
      this.pollActive &&
      (typeof document === "undefined" || !document.hidden) &&
      (this.pollHasActive || this.globalState.activeCount > 0) &&
      typeof window !== "undefined"
    ) {
      const delay = this.pollInspectedId ? 60 : 100;
      this.clearPollTimer();
      this.pollTimer = window.setTimeout(() => {
        this.pollTimer = null;
        void this.runPollTick();
      }, delay);
    }
  }

  ingestTick(tick: ProgressTick) {
    let totalDl = 0;
    let totalAll = 0;

    if (tick.items) {
      for (const d of tick.items) {
        this.applyDelta(d, tick.tick_ms);
        if (d.total_bytes && d.total_bytes > 0) {
          totalDl += Math.min(d.dl_bytes, d.total_bytes);
          totalAll += d.total_bytes;
        }
      }
    }

    const overallRatio =
      tick.overall_ratio != null
        ? tick.overall_ratio
        : totalAll > 0
        ? Math.min(1, totalDl / totalAll)
        : tick.active_count === 0
        ? 0
        : this.globalState.overallRatio;

    let displayGlobalBps: number;
    if (tick.active_count === 0 && tick.global_bps === 0) {
      this.globalSpeedAvg.reset(0);
      displayGlobalBps = 0;
    } else {
      displayGlobalBps = this.globalSpeedAvg.sample(tick.global_bps, tick.tick_ms);
    }

    this.globalState = {
      tickMs: tick.tick_ms,
      globalBps: tick.global_bps,
      displayGlobalBps,
      activeCount: tick.active_count,
      queuedCount: tick.queued_count,
      overallRatio,
    };

    for (const fn of this.globalListeners) fn();

    if (tick.inspected_segments !== undefined) {
      this.inspectedSegments = tick.inspected_segments ?? null;
      for (const fn of this.segmentListeners) fn(this.inspectedSegments);
    }
  }

  private applyDelta(d: ProgressDelta, tickMs: number) {
    const ratio =
      d.stage_pct != null
        ? Math.max(0, Math.min(1, d.stage_pct / 100))
        : d.total_bytes && d.total_bytes > 0
        ? Math.max(0, Math.min(1, d.dl_bytes / d.total_bytes))
        : 0;

    let avg = this.itemSpeedAvg.get(d.id);
    if (!avg) {
      avg = new SpeedAverager();
      this.itemSpeedAvg.set(d.id, avg);
    }
    const displayBps = avg.sample(d.bps, tickMs);

    let etaEst = this.itemEtaEst.get(d.id);
    if (!etaEst) {
      etaEst = new EtaEstimator();
      this.itemEtaEst.set(d.id, etaEst);
    }
    const byteEtaS = etaEst.sample(d.dl_bytes, d.total_bytes, d.bps, tickMs);
    const displayEtaS =
      d.stage_pct != null && d.eta_s != null ? d.eta_s : (byteEtaS ?? d.eta_s);

    const metrics: LiveItemMetrics = {
      dlBytes: d.dl_bytes,
      totalBytes: d.total_bytes,
      bps: d.bps,
      displayBps,
      etaS: d.eta_s,
      displayEtaS,
      conn: d.conn,
      stagePct: d.stage_pct,
      totalEstimated: d.total_estimated,
      ratio,
      upBps: d.up_bps,
      uploadedBytes: d.uploaded_bytes,
      peers: d.peers,
      seeds: d.seeds,
      seeding: d.seeding,
    };
    this.items.set(d.id, metrics);

    // Push speed sample to per-item sparkline ring buffer
    let hist = this.speedHistory.get(d.id);
    if (!hist) {
      hist = new Array<number>(SPARKLINE_POINTS).fill(0);
      this.speedHistory.set(d.id, hist);
    }
    hist.push(d.bps);
    if (hist.length > SPARKLINE_POINTS) hist.shift();

    // Update target ratio on mounted progress bar DOM node
    const node = this.barNodes.get(d.id);
    if (node) {
      node.targetRatio = ratio;
      this.ensureRaf();
    }

    const listeners = this.itemListeners.get(d.id);
    if (listeners) {
      for (const fn of listeners) fn();
    }
  }

  /** Snaps an item's metrics & progress bar immediately on discrete state transition. */
  snapItem(id: string, ratio: number, dlBytes: number, totalBytes: number | null, bps = 0) {
    const clamped = Math.max(0, Math.min(1, ratio));
    const node = this.barNodes.get(id);
    if (node) {
      node.currentRatio = clamped;
      node.targetRatio = clamped;
      node.el.style.transform = `scaleX(${clamped.toFixed(5)})`;
    }

    if (clamped >= 1 && bps === 0) {
      // Completed download no longer needs rolling speed/ETA estimators, sparkline, or live map entry.
      this.itemSpeedAvg.delete(id);
      this.itemEtaEst.delete(id);
      this.speedHistory.delete(id);
      this.items.delete(id);
    } else {
      const avg = this.itemSpeedAvg.get(id);
      if (avg) {
        avg.reset(bps);
      }
      const etaEst = this.itemEtaEst.get(id);
      if (etaEst) {
        etaEst.reset();
      }
      this.items.set(id, {
        dlBytes,
        totalBytes,
        bps,
        displayBps: Math.round(bps),
        etaS: null,
        displayEtaS: null,
        conn: 0,
        stagePct: null,
        ratio: clamped,
      });
    }

    const listeners = this.itemListeners.get(id);
    if (listeners) {
      for (const fn of listeners) fn();
    }
  }

  clearItem(id: string) {
    this.items.delete(id);
    this.itemSpeedAvg.delete(id);
    this.itemEtaEst.delete(id);
    this.speedHistory.delete(id);
    this.barNodes.delete(id);
  }

  /**
   * Reconciles cached live metrics against an authoritative `download.list` snapshot
   * (e.g. after WebView2 `TrySuspend()` wake or `zing://resync`), pruning removed or
   * no-longer-active/seeding entries so stopped torrents never remain stuck "Seeding".
   */
  reconcileItems(downloads: DownloadSummary[]) {
    const byId = new Map<string, DownloadSummary>();
    let activeOrSeeding = 0;
    for (const d of downloads) {
      byId.set(d.id, d);
      const active =
        d.state === "downloading" ||
        d.state === "probing" ||
        d.state === "merging" ||
        d.state === "scanning";
      const seeding =
        d.source_kind === "torrent" && d.state === "completed" && Boolean(d.torrent?.seeding);
      if (active || seeding) {
        activeOrSeeding += 1;
      }
    }

    const trackedIds = new Set<string>([
      ...this.items.keys(),
      ...this.itemSpeedAvg.keys(),
      ...this.itemEtaEst.keys(),
      ...this.speedHistory.keys(),
    ]);

    for (const id of trackedIds) {
      const dl = byId.get(id);
      if (!dl) {
        const listeners = this.itemListeners.get(id);
        this.clearItem(id);
        if (listeners) {
          for (const fn of listeners) fn();
        }
        continue;
      }
      const active =
        dl.state === "downloading" ||
        dl.state === "probing" ||
        dl.state === "merging" ||
        dl.state === "scanning";
      const seeding =
        dl.source_kind === "torrent" && dl.state === "completed" && Boolean(dl.torrent?.seeding);
      if (!active && !seeding) {
        this.items.delete(id);
        this.itemSpeedAvg.delete(id);
        this.itemEtaEst.delete(id);
        this.speedHistory.delete(id);
        const node = this.barNodes.get(id);
        if (node) {
          const staticRatio =
            dl.state === "completed"
              ? 1
              : dl.total_bytes && dl.total_bytes > 0
              ? Math.max(0, Math.min(1, dl.downloaded_bytes / dl.total_bytes))
              : 0;
          node.currentRatio = staticRatio;
          node.targetRatio = staticRatio;
          node.el.style.transform = `scaleX(${staticRatio.toFixed(5)})`;
        }
        const listeners = this.itemListeners.get(id);
        if (listeners) {
          for (const fn of listeners) fn();
        }
      }
    }

    if (activeOrSeeding === 0) {
      this.globalSpeedAvg.reset(0);
      this.globalState = {
        ...this.globalState,
        globalBps: 0,
        displayGlobalBps: 0,
        activeCount: 0,
      };
      for (const fn of this.globalListeners) fn();
    }
  }

  getItem(id: string): LiveItemMetrics | undefined {
    return this.items.get(id);
  }

  getGlobal(): GlobalTelemetrySnapshot {
    return this.globalState;
  }

  getSpeedHistory(id: string): number[] {
    return this.speedHistory.get(id) ?? [];
  }

  getInspectedSegments(): InspectedSegments | null {
    return this.inspectedSegments;
  }

  subscribeGlobal(listener: VoidListener): () => void {
    this.globalListeners.add(listener);
    return () => this.globalListeners.delete(listener);
  }

  subscribeItem(id: string, listener: VoidListener): () => void {
    let set = this.itemListeners.get(id);
    if (!set) {
      set = new Set();
      this.itemListeners.set(id, set);
    }
    set.add(listener);
    return () => {
      set?.delete(listener);
      if (set && set.size === 0) this.itemListeners.delete(id);
    };
  }

  subscribeSegments(listener: SegmentListener): () => void {
    this.segmentListeners.add(listener);
    return () => this.segmentListeners.delete(listener);
  }

  registerProgressBar(id: string, el: HTMLElement, initialRatio: number): () => void {
    const clamped = Math.max(0, Math.min(1, initialRatio));
    el.style.transform = `scaleX(${clamped.toFixed(5)})`;
    this.barNodes.set(id, { el, currentRatio: clamped, targetRatio: clamped });
    return () => {
      const existing = this.barNodes.get(id);
      if (existing && existing.el === el) {
        this.barNodes.delete(id);
      }
    };
  }

  updateBarTarget(id: string, ratio: number) {
    const node = this.barNodes.get(id);
    if (!node) return;
    const clamped = Math.max(0, Math.min(1, ratio));
    node.targetRatio = clamped;
    if (Math.abs(node.targetRatio - node.currentRatio) > 0.0002) {
      this.ensureRaf();
    }
  }

  private ensureRaf() {
    if (this.rafId !== null || typeof requestAnimationFrame === "undefined") return;
    this.lastRafMs = performance.now();
    this.rafId = requestAnimationFrame(this.stepRaf);
  }

  private stepRaf = (nowMs: number) => {
    const dtSec = Math.max(0.001, (nowMs - this.lastRafMs) / 1000);
    this.lastRafMs = nowMs;
    const alpha = computeLerpAlpha(dtSec, 18);
    let anyActive = false;

    for (const node of this.barNodes.values()) {
      const diff = node.targetRatio - node.currentRatio;
      if (Math.abs(diff) < 0.0004) {
        if (node.currentRatio !== node.targetRatio) {
          node.currentRatio = node.targetRatio;
          node.el.style.transform = `scaleX(${node.currentRatio.toFixed(5)})`;
        }
      } else {
        node.currentRatio += diff * alpha;
        node.el.style.transform = `scaleX(${node.currentRatio.toFixed(5)})`;
        anyActive = true;
      }
    }

    if (anyActive) {
      this.rafId = requestAnimationFrame(this.stepRaf);
    } else {
      this.rafId = null;
    }
  };
}

export const telemetryStore = new TelemetryStore();
