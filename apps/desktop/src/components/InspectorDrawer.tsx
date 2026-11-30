import React, { useEffect, useRef, useState } from "react";
import { motion } from "motion/react";
import {
  Activity,
  CheckCircle2,
  ExternalLink,
  FolderOpen,
  Gauge,
  Layers,
  Pause,
  Play,
  Power,
  ShieldCheck,
  Terminal,
  X,
} from "lucide-react";
import type {
  DownloadInspectorDetail,
  DownloadSummary,
  PostQueueAction,
  QueueConfig,
  SegmentSpan,
} from "@zing/protocol";
import { computeLerpAlpha, formatBytes, formatEta, formatPercent, formatSpeed } from "../lib/format";
import { api } from "../lib/ipc";
import { telemetryStore } from "../lib/telemetryStore";
import { useI18n } from "../i18n";
import { useZingMotion } from "../lib/motion";

type InspectorTab = "segments" | "limiter" | "completion" | "headers";

interface InspectorDrawerProps {
  item: DownloadSummary;
  queue: QueueConfig | undefined;
  reducedMotion: string;
  onClose: () => void;
  onPause: () => void;
  onResume: () => void;
  onOpenFile: () => void;
  onOpenFolder: () => void;
  onUpdateQueuePostAction: (queue: QueueConfig, action: PostQueueAction) => void;
}

/**
 * Silky-smooth HiDPI `<canvas>` multi-segment strip (`docs/DESIGN_SYSTEM.md` §4.3).
 * Interpolates each segment's fill ratio at native monitor refresh rate without mounting
 * 32+ rapidly mutating DOM nodes.
 */
const MultiSegmentCanvas: React.FC<{
  itemId: string;
  initialSpans: SegmentSpan[];
  totalBytes: number | null;
  completed: boolean;
  isActive: boolean;
  reduced: boolean;
}> = ({ itemId, initialSpans, totalBytes, completed, isActive, reduced }) => {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const smoothRef = useRef<Map<number, number>>(new Map());
  const spansRef = useRef<SegmentSpan[]>(initialSpans);
  const isActiveRef = useRef<boolean>(isActive);
  const scheduleRef = useRef<(() => void) | null>(null);

  useEffect(() => {
    isActiveRef.current = isActive;
    if (initialSpans.length > 0 && spansRef.current.length === 0) {
      spansRef.current = initialSpans;
    } else if (completed || initialSpans.length > 0) {
      spansRef.current = initialSpans;
    }
    scheduleRef.current?.();
  }, [initialSpans, completed, isActive]);

  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    const ctx = canvas.getContext("2d");
    if (!ctx) return;

    const readPalette = () => {
      const cs = getComputedStyle(document.documentElement);
      return {
        accent: cs.getPropertyValue("--accent").trim() || "#A1A1AA",
        completedColor: cs.getPropertyValue("--state-completed").trim() || "#22C55E",
        trackBg: cs.getPropertyValue("--border-subtle").trim() || "rgba(255,255,255,0.08)",
      };
    };
    let palette = readPalette();
    const themeObs = new MutationObserver(() => {
      palette = readPalette();
      schedule();
    });
    themeObs.observe(document.documentElement, {
      attributes: true,
      attributeFilter: ["data-theme", "style"],
    });

    // Hoist a single reusable shimmer gradient (translated per segment) to avoid per-frame allocations
    const shimmerGrad = ctx.createLinearGradient(-24, 0, 24, 0);
    shimmerGrad.addColorStop(0, "rgba(255,255,255,0)");
    shimmerGrad.addColorStop(0.5, "rgba(255,255,255,0.28)");
    shimmerGrad.addColorStop(1, "rgba(255,255,255,0)");

    let raf = 0;
    let lastMs = performance.now();
    let lastDrawMs = 0;
    let shimmerPhase = 0;
    let isFocused = typeof document !== "undefined" ? document.hasFocus() : true;

    const schedule = () => {
      if (typeof document !== "undefined" && document.hidden) return;
      if (raf === 0) {
        lastMs = performance.now();
        raf = requestAnimationFrame(render);
      }
    };
    scheduleRef.current = schedule;

    const onVisibilityChange = () => {
      if (document.hidden) {
        if (raf !== 0) {
          cancelAnimationFrame(raf);
          raf = 0;
        }
      } else {
        schedule();
      }
    };
    const onFocus = () => {
      isFocused = true;
      schedule();
    };
    const onBlur = () => {
      isFocused = false;
    };
    document.addEventListener("visibilitychange", onVisibilityChange);
    window.addEventListener("focus", onFocus);
    window.addEventListener("blur", onBlur);

    const render = (now: number) => {
      raf = 0;
      if (typeof document !== "undefined" && document.hidden) {
        return;
      }
      if (!isFocused && now - lastDrawMs < 33) {
        raf = requestAnimationFrame(render);
        return;
      }
      lastDrawMs = now;
      const dt = Math.max(0.001, (now - lastMs) / 1000);
      lastMs = now;
      const alpha = reduced ? 1 : computeLerpAlpha(dt, 18);
      shimmerPhase = (shimmerPhase + dt * 0.75) % 1;

      const dpr = window.devicePixelRatio || 1;
      const w = canvas.clientWidth || 400;
      const h = canvas.clientHeight || 16;
      if (canvas.width !== Math.round(w * dpr) || canvas.height !== Math.round(h * dpr)) {
        canvas.width = Math.round(w * dpr);
        canvas.height = Math.round(h * dpr);
      }

      ctx.save();
      ctx.scale(dpr, dpr);
      ctx.clearRect(0, 0, w, h);

      // Outer rounded clip
      ctx.beginPath();
      ctx.roundRect(0, 0, w, h, 4);
      ctx.clip();

      ctx.fillStyle = palette.trackBg;
      ctx.fillRect(0, 0, w, h);

      const list = spansRef.current;
      let anyAnimating = false;

      if (completed) {
        ctx.fillStyle = palette.completedColor;
        ctx.fillRect(0, 0, w, h);
      } else if (list.length > 0 && totalBytes && totalBytes > 0) {
        const gap = list.length > 1 ? 1.5 : 0;
        for (const seg of list) {
          const segLen = Math.max(1, seg.end_byte - seg.start_byte);
          const targetRatio = Math.max(0, Math.min(1, seg.downloaded_bytes / segLen));
          const prev = smoothRef.current.get(seg.index) ?? targetRatio;
          const next = Math.abs(targetRatio - prev) < 0.0005 ? targetRatio : prev + (targetRatio - prev) * alpha;
          smoothRef.current.set(seg.index, next);
          const segActive = isActiveRef.current && seg.active;
          if (Math.abs(targetRatio - next) >= 0.0005 || segActive) {
            anyAnimating = true;
          }

          const x0 = (seg.start_byte / totalBytes) * w + gap * 0.5;
          const segW = Math.max(1, ((seg.end_byte - seg.start_byte) / totalBytes) * w - gap);
          const fillW = segW * next;

          // Segment base slot
          ctx.fillStyle = "rgba(128,128,138,0.14)";
          ctx.fillRect(x0, 0, segW, h);

          // Filled portion
          ctx.fillStyle = palette.accent;
          ctx.globalAlpha = segActive ? 1.0 : 0.72;
          ctx.fillRect(x0, 0, fillW, h);

          // Subtle liquid shimmer on active chunks (reusing hoisted gradient via translate)
          if (segActive && !reduced && fillW > 6) {
            const gx = x0 + shimmerPhase * fillW;
            ctx.save();
            ctx.translate(gx, 0);
            ctx.fillStyle = shimmerGrad;
            ctx.fillRect(x0 - gx, 0, fillW, h);
            ctx.restore();
          }
          ctx.globalAlpha = 1;
        }
      }

      ctx.restore();

      if (anyAnimating && !reduced && !document.hidden) {
        raf = requestAnimationFrame(render);
      }
    };

    const unsubSeg = telemetryStore.subscribeSegments((seg) => {
      if (seg && seg.id === itemId) {
        spansRef.current = seg.spans.map((tuple, idx) => ({
          index: idx,
          start_byte: tuple[0],
          end_byte: tuple[1],
          downloaded_bytes: tuple[2],
          active: tuple[3] !== 0,
        }));
        schedule();
      }
    });

    schedule();
    return () => {
      unsubSeg();
      themeObs.disconnect();
      document.removeEventListener("visibilitychange", onVisibilityChange);
      window.removeEventListener("focus", onFocus);
      window.removeEventListener("blur", onBlur);
      if (raf !== 0) cancelAnimationFrame(raf);
    };
  }, [itemId, totalBytes, completed, reduced]);

  return (
    <canvas
      ref={canvasRef}
      aria-label="Multi-segment download progress"
      className="h-[16px] w-full rounded"
    />
  );
};

/** Compact HiDPI live speed sparkline canvas painted imperatively from telemetryStore (zero React re-renders). */
const SpeedSparkline: React.FC<{ itemId: string }> = ({ itemId }) => {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);

  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    const ctx = canvas.getContext("2d");
    if (!ctx) return;

    const readPalette = () => {
      const cs = getComputedStyle(document.documentElement);
      return {
        accent: cs.getPropertyValue("--accent").trim() || "#A1A1AA",
        glow: cs.getPropertyValue("--accent-soft").trim() || "rgba(161,161,170,0.18)",
      };
    };
    let palette = readPalette();
    let raf = 0;

    const draw = () => {
      raf = 0;
      const history = telemetryStore.getSpeedHistory(itemId);
      const dpr = window.devicePixelRatio || 1;
      const w = canvas.clientWidth || 160;
      const h = canvas.clientHeight || 34;
      if (canvas.width !== Math.round(w * dpr) || canvas.height !== Math.round(h * dpr)) {
        canvas.width = Math.round(w * dpr);
        canvas.height = Math.round(h * dpr);
      }

      ctx.save();
      ctx.scale(dpr, dpr);
      ctx.clearRect(0, 0, w, h);

      const pts = history.length > 1 ? history : [0, 0];
      let maxVal = 1024;
      for (let i = 0; i < pts.length; i++) {
        if (pts[i] > maxVal) maxVal = pts[i];
      }
      const stepX = w / Math.max(1, pts.length - 1);

      ctx.beginPath();
      for (let i = 0; i < pts.length; i++) {
        const x = i * stepX;
        const y = h - 3 - (pts[i] / maxVal) * (h - 6);
        if (i === 0) ctx.moveTo(x, y);
        else ctx.lineTo(x, y);
      }
      ctx.strokeStyle = palette.accent;
      ctx.lineWidth = 1.5;
      ctx.stroke();

      ctx.lineTo(w, h);
      ctx.lineTo(0, h);
      ctx.closePath();
      ctx.fillStyle = palette.glow;
      ctx.fill();

      ctx.restore();
    };

    const schedule = () => {
      if (raf === 0) raf = requestAnimationFrame(draw);
    };

    const themeObs = new MutationObserver(() => {
      palette = readPalette();
      schedule();
    });
    themeObs.observe(document.documentElement, {
      attributes: true,
      attributeFilter: ["data-theme", "style"],
    });

    const unsub = telemetryStore.subscribeItem(itemId, schedule);
    draw();

    return () => {
      unsub();
      themeObs.disconnect();
      if (raf !== 0) cancelAnimationFrame(raf);
    };
  }, [itemId]);

  return <canvas ref={canvasRef} className="h-[34px] w-[160px] shrink-0 rounded" />;
};

export const InspectorDrawer: React.FC<InspectorDrawerProps> = ({
  item,
  queue,
  reducedMotion,
  onClose,
  onPause,
  onResume,
  onOpenFile,
  onOpenFolder,
  onUpdateQueuePostAction,
}) => {
  const { t } = useI18n();
  const { snappy, silk, exit, reduced } = useZingMotion(reducedMotion);
  const [tab, setTab] = useState<InspectorTab>("segments");
  const tabRef = useRef<InspectorTab>(tab);
  tabRef.current = tab;
  const [detail, setDetail] = useState<DownloadInspectorDetail | null>(null);
  const [liveSpans, setLiveSpans] = useState<SegmentSpan[]>([]);
  const [liveMetrics, setLiveMetrics] = useState(() => telemetryStore.getItem(item.id));

  // Live speed limiter & connections state
  const [limitKbps, setLimitKbps] = useState(
    item.speed_limit_bps ? String(Math.round(item.speed_limit_bps / 1024)) : ""
  );
  const [maxConns, setMaxConns] = useState(item.max_connections);

  useEffect(() => {
    setLimitKbps(item.speed_limit_bps ? String(Math.round(item.speed_limit_bps / 1024)) : "");
    setMaxConns(item.max_connections);
  }, [item.id, item.speed_limit_bps, item.max_connections]);

  // Fetch initial full inspector snapshot; throttle React text/card re-renders to ~8 Hz
  // while canvases paint at full frame rate directly from `telemetryStore`.
  useEffect(() => {
    let active = true;
    let lastMetricsMs = 0;
    let lastSpansMs = 0;

    api
      .inspectDownload(item.id)
      .then((d) => {
        if (!active) return;
        setDetail(d);
        setLiveSpans(d.segments);
      })
      .catch(() => {});

    const unsubItem = telemetryStore.subscribeItem(item.id, () => {
      const now = performance.now();
      if (now - lastMetricsMs < 125) return;
      lastMetricsMs = now;
      setLiveMetrics(telemetryStore.getItem(item.id));
    });

    const unsubSeg = telemetryStore.subscribeSegments((seg) => {
      if (!seg || seg.id !== item.id || tabRef.current !== "segments") return;
      const now = performance.now();
      if (now - lastSpansMs < 125) return;
      lastSpansMs = now;
      setLiveSpans(
        seg.spans.map((tuple, idx) => ({
          index: idx,
          start_byte: tuple[0],
          end_byte: tuple[1],
          downloaded_bytes: tuple[2],
          active: tuple[3] !== 0,
        }))
      );
    });

    return () => {
      active = false;
      unsubItem();
      unsubSeg();
    };
  }, [item.id]);

  // Refresh persisted inspector details (retry_log, final segments) when item state/attempts change.
  useEffect(() => {
    let active = true;
    api
      .inspectDownload(item.id)
      .then((d) => {
        if (!active) return;
        setDetail(d);
        if (item.state !== "downloading") {
          setLiveSpans(d.segments);
        }
      })
      .catch(() => {});
    return () => {
      active = false;
    };
  }, [item.id, item.state, item.error?.attempts]);

  const isActive =
    item.state === "downloading" ||
    item.state === "probing" ||
    item.state === "merging" ||
    item.state === "scanning";

  const dlBytes = isActive && liveMetrics ? liveMetrics.dlBytes : item.downloaded_bytes;
  const totalBytes =
    isActive && liveMetrics?.totalBytes != null ? liveMetrics.totalBytes : item.total_bytes;
  const bps = isActive ? (liveMetrics?.displayBps ?? item.speed_bps) : 0;
  const etaS = isActive ? (liveMetrics ? liveMetrics.displayEtaS : item.eta_seconds) : null;
  const activeConns = isActive ? (liveMetrics?.conn ?? item.active_connections) : 0;

  const applyPerItemLimit = async (e: React.FormEvent) => {
    e.preventDefault();
    const num = Number(limitKbps);
    const bpsVal = !limitKbps.trim() || !Number.isFinite(num) || num <= 0 ? null : Math.round(num * 1024);
    await api.setSpeedLimit(bpsVal, item.id);
  };

  const applyConnections = async (val: number) => {
    setMaxConns(val);
    await api.setConnections(item.id, val);
  };

  return (
    <motion.section
      aria-label={t("inspector.title")}
      initial={reduced ? { opacity: 0 } : { opacity: 0, y: 18 }}
      animate={{ opacity: 1, y: 0 }}
      exit={reduced ? { opacity: 0 } : { opacity: 0, y: 14, transition: exit }}
      transition={silk}
      className="flex h-[248px] shrink-0 flex-col border-t border-[var(--border-strong)] bg-[var(--surface-elevated)]"
    >
      {/* Top Summary Strip */}
      <div className="flex items-center justify-between gap-3 border-b border-[var(--border-subtle)] px-4 py-2.5">
        <div className="min-w-0 flex-1">
          <div className="flex items-center gap-2">
            <span className="truncate text-[13px] font-semibold text-[var(--text-primary)]">
              {item.filename}
            </span>
            <span
              className={`shrink-0 rounded px-1.5 py-0.5 text-[10.5px] font-medium ${
                item.resumable
                  ? "bg-[var(--state-completed)]/15 text-[var(--state-completed)]"
                  : "bg-[var(--border-subtle)] text-[var(--text-muted)]"
              }`}
            >
              {item.resumable ? t("addModal.resumable") : t("addModal.singleStream")}
            </span>
          </div>
          <div className="mt-1.5">
            <MultiSegmentCanvas
              itemId={item.id}
              initialSpans={liveSpans}
              totalBytes={totalBytes}
              completed={item.state === "completed"}
              isActive={isActive}
              reduced={reduced}
            />
          </div>
        </div>

        {/* Live Telemetry Block + Sparkline */}
        <div className="flex shrink-0 items-center gap-4">
          <SpeedSparkline itemId={item.id} />
          <div className="font-telemetry text-right">
            <div className="text-[16px] font-semibold leading-tight text-[var(--text-primary)]">
              {formatPercent(dlBytes, totalBytes)}
            </div>
            <div className="text-[11px] text-[var(--text-secondary)]">
              {formatSpeed(bps)} · {formatEta(etaS)}
            </div>
            <div className="text-[10.5px] text-[var(--text-muted)]">
              {formatBytes(dlBytes)} / {formatBytes(totalBytes)} · {activeConns}/{maxConns}
            </div>
          </div>

          <div className="flex items-center gap-1">
            {item.state === "completed" ? (
              <>
                <button
                  type="button"
                  onClick={onOpenFile}
                  title={t("context.openFile")}
                  className="rounded-md border border-[var(--border-strong)] p-1.5 text-[var(--text-primary)] hover:bg-[var(--accent-soft)]"
                >
                  <ExternalLink className="h-3.5 w-3.5" strokeWidth={1.5} />
                </button>
                <button
                  type="button"
                  onClick={onOpenFolder}
                  title={t("context.openFolder")}
                  className="rounded-md border border-[var(--border-strong)] p-1.5 text-[var(--text-primary)] hover:bg-[var(--accent-soft)]"
                >
                  <FolderOpen className="h-3.5 w-3.5" strokeWidth={1.5} />
                </button>
              </>
            ) : isActive ? (
              <button
                type="button"
                onClick={onPause}
                title={t("context.pause")}
                className="rounded-md border border-[var(--border-strong)] p-1.5 text-[var(--text-primary)] hover:bg-[var(--accent-soft)]"
              >
                <Pause className="h-3.5 w-3.5" strokeWidth={1.5} />
              </button>
            ) : (
              <button
                type="button"
                onClick={onResume}
                title={t("context.resume")}
                className="rounded-md bg-[var(--accent)] p-1.5 text-[var(--accent-contrast)]"
              >
                <Play className="h-3.5 w-3.5" strokeWidth={1.5} />
              </button>
            )}
            <button
              type="button"
              onClick={onClose}
              aria-label={t("common.close")}
              className="rounded-md p-1.5 text-[var(--text-muted)] hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)]"
            >
              <X className="h-3.5 w-3.5" strokeWidth={1.5} />
            </button>
          </div>
        </div>
      </div>

      {/* Inspector Tabs with layoutId indicator */}
      <div className="flex shrink-0 items-center gap-1 border-b border-[var(--border-subtle)] px-4">
        {(
          [
            { id: "segments", label: t("inspector.tabSegments"), Icon: Layers },
            { id: "limiter", label: t("inspector.tabLimiter"), Icon: Gauge },
            { id: "completion", label: t("inspector.tabCompletion"), Icon: Power },
            { id: "headers", label: t("inspector.tabHeaders"), Icon: Terminal },
          ] as const
        ).map(({ id, label, Icon }) => {
          const active = tab === id;
          return (
            <button
              key={id}
              type="button"
              onClick={() => setTab(id)}
              className={`relative flex items-center gap-1.5 px-3 py-2 text-[11.5px] font-medium transition-colors ${
                active
                  ? "text-[var(--text-primary)]"
                  : "text-[var(--text-muted)] hover:text-[var(--text-secondary)]"
              }`}
            >
              <Icon className="h-3.5 w-3.5" strokeWidth={1.5} />
              <span>{label}</span>
              {active && (
                <motion.span
                  layoutId={reduced ? undefined : "inspector-tab-indicator"}
                  transition={snappy}
                  className="absolute inset-x-1 bottom-0 h-[2px] rounded-full bg-[var(--accent)]"
                />
              )}
            </button>
          );
        })}
      </div>

      {/* Tab Content */}
      <div className="min-h-0 flex-1 overflow-y-auto px-4 py-2.5 text-[12px]">
        {tab === "segments" && (
          <div className="grid grid-cols-1 gap-1 sm:grid-cols-2 lg:grid-cols-4">
            {liveSpans.length === 0 ? (
              <div className="col-span-full flex items-center gap-2 py-4 text-[var(--text-muted)]">
                <Activity className="h-4 w-4" />
                <span>
                  {item.state === "completed"
                    ? `${t("status.completed")} (${formatBytes(item.downloaded_bytes)})`
                    : "Single stream / awaiting segment allocation"}
                </span>
              </div>
            ) : (
              liveSpans.map((seg) => {
                const segTotal = Math.max(1, seg.end_byte - seg.start_byte);
                const pct = Math.min(100, (seg.downloaded_bytes / segTotal) * 100);
                return (
                  <div
                    key={seg.index}
                    className="rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-card)] px-2.5 py-1.5"
                  >
                    <div className="flex items-center justify-between text-[11px]">
                      <span className="font-telemetry font-medium text-[var(--text-primary)]">
                        #{seg.index + 1}
                      </span>
                      <span
                        className={`text-[10.5px] font-medium ${
                          pct >= 99.9
                            ? "text-[var(--state-completed)]"
                            : seg.active
                            ? "text-[var(--accent)]"
                            : "text-[var(--text-muted)]"
                        }`}
                      >
                        {pct >= 99.9
                          ? t("inspector.segmentDone")
                          : seg.active
                          ? t("inspector.segmentActive")
                          : t("inspector.segmentIdle")}
                      </span>
                    </div>
                    <div className="font-telemetry mt-0.5 text-[10.5px] text-[var(--text-muted)]">
                      {formatBytes(seg.downloaded_bytes)} / {formatBytes(segTotal)} ({pct.toFixed(0)}%)
                    </div>
                  </div>
                );
              })
            )}
          </div>
        )}

        {tab === "limiter" && (
          <div className="grid max-w-2xl grid-cols-1 gap-4 sm:grid-cols-2">
            <form onSubmit={applyPerItemLimit} className="space-y-2">
              <label className="block text-[11.5px] font-medium text-[var(--text-secondary)]">
                {t("inspector.perItemLimit")} (KB/s)
              </label>
              <div className="flex items-center gap-2">
                <input
                  type="number"
                  min={0}
                  value={limitKbps}
                  onChange={(e) => setLimitKbps(e.target.value)}
                  placeholder={t("titlebar.unlimited")}
                  className="font-telemetry w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[12px] text-[var(--text-primary)]"
                />
                <button
                  type="submit"
                  className="rounded-md bg-[var(--accent)] px-3 py-1.5 text-[12px] font-medium text-[var(--accent-contrast)]"
                >
                  {t("inspector.apply")}
                </button>
              </div>
            </form>

            <div className="space-y-2">
              <div className="flex items-center justify-between text-[11.5px]">
                <span className="font-medium text-[var(--text-secondary)]">
                  {t("inspector.maxConnections")}
                </span>
                <span className="font-telemetry font-semibold text-[var(--text-primary)]">
                  {maxConns}
                </span>
              </div>
              <input
                type="range"
                min={1}
                max={32}
                value={maxConns}
                onChange={(e) => applyConnections(Number(e.target.value))}
                className="w-full accent-[var(--accent)]"
              />
              <div className="font-telemetry flex justify-between text-[10px] text-[var(--text-muted)]">
                <span>1</span>
                <span>8</span>
                <span>16</span>
                <span>32</span>
              </div>
            </div>
          </div>
        )}

        {tab === "completion" && (
          <div className="flex flex-wrap items-start justify-between gap-4">
            <div className="max-w-md space-y-2">
              <p className="text-[11.5px] text-[var(--text-secondary)]">
                {t("inspector.completionNote")}
              </p>
              {queue && (
                <div className="flex items-center gap-2">
                  <label className="text-[11.5px] font-medium text-[var(--text-primary)]">
                    {t("inspector.queuePostAction")} ({queue.name}):
                  </label>
                  <select
                    value={queue.post_action.action}
                    onChange={(e) => {
                      const val = e.target.value;
                      const nextAction: PostQueueAction =
                        val === "exit_app"
                          ? { action: "exit_app" }
                          : val === "sleep"
                          ? { action: "sleep" }
                          : val === "hibernate"
                          ? { action: "hibernate" }
                          : val === "shutdown"
                          ? { action: "shutdown" }
                          : { action: "none" };
                      onUpdateQueuePostAction(queue, nextAction);
                    }}
                    className="rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1 text-[12px] text-[var(--text-primary)]"
                  >
                    <option value="none">{t("scheduler.actionNone")}</option>
                    <option value="exit_app">{t("scheduler.actionExit")}</option>
                    <option value="sleep">{t("scheduler.actionSleep")}</option>
                    <option value="hibernate">{t("scheduler.actionHibernate")}</option>
                    <option value="shutdown">{t("scheduler.actionShutdown")}</option>
                  </select>
                </div>
              )}
            </div>

            {item.expected_checksum && (
              <div className="rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-card)] px-3 py-2">
                <div className="flex items-center gap-1.5 text-[11px] font-medium text-[var(--text-secondary)]">
                  <ShieldCheck className="h-3.5 w-3.5 text-[var(--accent)]" />
                  <span>{item.expected_checksum.algo.toUpperCase()}</span>
                </div>
                <div className="font-telemetry selectable mt-0.5 text-[10.5px] text-[var(--text-muted)]">
                  {item.expected_checksum.hex}
                </div>
              </div>
            )}
          </div>
        )}

        {tab === "headers" && (
          <div className="grid grid-cols-1 gap-3 md:grid-cols-2">
            <div>
              <div className="mb-1 text-[11px] font-semibold uppercase tracking-wider text-[var(--text-muted)]">
                URL & Headers
              </div>
              <div className="font-telemetry selectable mb-1.5 truncate rounded bg-[var(--surface-input)] px-2 py-1 text-[11px] text-[var(--text-secondary)]">
                {item.url}
              </div>
              {detail && Object.keys(detail.request_headers).length > 0 ? (
                <div className="space-y-0.5">
                  {Object.entries(detail.request_headers).map(([k, v]) => (
                    <div key={k} className="font-telemetry text-[11px]">
                      <span className="text-[var(--text-muted)]">{k}: </span>
                      <span className="text-[var(--text-primary)]">{v}</span>
                    </div>
                  ))}
                </div>
              ) : (
                <span className="text-[11px] text-[var(--text-muted)]">
                  {t("inspector.noHeaders")}
                </span>
              )}
            </div>
            <div>
              <div className="mb-1 text-[11px] font-semibold uppercase tracking-wider text-[var(--text-muted)]">
                {t("inspector.retryLog")}
              </div>
              {item.error && (
                <div className="mb-1.5 rounded-md border border-[var(--state-error)]/40 bg-[var(--state-error)]/10 px-2 py-1 text-[11px] text-[var(--state-error)]">
                  [{item.error.code}] {item.error.message} (attempts: {item.error.attempts})
                </div>
              )}
              {detail && detail.retry_log.length > 0 ? (
                <ul className="font-telemetry space-y-0.5 text-[11px] text-[var(--text-secondary)]">
                  {detail.retry_log.map((line, i) => (
                    <li key={i}>{line}</li>
                  ))}
                </ul>
              ) : (
                <div className="flex items-center gap-1.5 text-[11px] text-[var(--text-muted)]">
                  <CheckCircle2 className="h-3.5 w-3.5" />
                  <span>No errors recorded.</span>
                </div>
              )}
            </div>
          </div>
        )}
      </div>
    </motion.section>
  );
};
