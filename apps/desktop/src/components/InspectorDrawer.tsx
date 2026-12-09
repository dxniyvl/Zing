import React, { useEffect, useRef, useState } from "react";
import { motion } from "motion/react";
import {
  Activity,
  ArrowUp,
  CheckCircle2,
  ExternalLink,
  FolderOpen,
  Gauge,
  Layers,
  Lock,
  Magnet,
  Pause,
  Play,
  Power,
  ShieldCheck,
  Square,
  Terminal,
  X,
} from "lucide-react";
import type {
  DownloadInspectorDetail,
  DownloadSummary,
  PostQueueAction,
  QueueConfig,
  SeedingMode,
  SeedingPolicy,
  SegmentSpan,
} from "@zing/protocol";
import {
  computeLerpAlpha,
  formatBytes,
  formatEstimatedBytes,
  formatEta,
  formatInfoHashShort,
  formatPercent,
  formatRatio,
  formatSpeed,
} from "../lib/format";
import {
  clampRatioLimitOnBlur,
  clampTimeLimitOnBlur,
  formatRatioPercentDraft,
  parseRatioLimitDraft,
  parseTimeLimitDraft,
} from "../lib/numericDraft";
import { api } from "../lib/ipc";
import { telemetryStore } from "../lib/telemetryStore";
import { useI18n } from "../i18n";
import { useZingMotion } from "../lib/motion";
import { ZingSelect } from "./ZingSelect";

type HttpInspectorTab = "segments" | "limiter" | "completion" | "headers";
type TorrentInspectorTab = "pieces" | "files" | "peers" | "seeding";
type InspectorTab = HttpInspectorTab | TorrentInspectorTab;

interface InspectorDrawerProps {
  item: DownloadSummary;
  queue: QueueConfig | undefined;
  queues?: QueueConfig[];
  globalUploadLimitBps?: number | null;
  reducedMotion: string;
  onClose: () => void;
  onPause: () => void;
  onResume: () => void;
  onOpenFile: () => void;
  onOpenFolder: () => void;
  onUpdateQueuePostAction: (queue: QueueConfig, action: PostQueueAction) => void;
  onMoveToQueue?: (queueId: string) => void;
  onStartSeeding?: (policy?: SeedingPolicy) => void | Promise<void>;
  onStopSeeding?: () => void | Promise<void>;
}

const EMPTY_PIECES: number[] = [];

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

    const resizeObs = new ResizeObserver(schedule);
    resizeObs.observe(canvas);

    schedule();
    return () => {
      unsubSeg();
      themeObs.disconnect();
      resizeObs.disconnect();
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

    const resizeObs = new ResizeObserver(schedule);
    resizeObs.observe(canvas);

    const unsub = telemetryStore.subscribeItem(itemId, schedule);
    draw();

    return () => {
      unsub();
      themeObs.disconnect();
      resizeObs.disconnect();
      if (raf !== 0) cancelAnimationFrame(raf);
    };
  }, [itemId]);

  return <canvas ref={canvasRef} className="h-[34px] w-[160px] shrink-0 rounded" />;
};

/**
 * HiDPI `<canvas>` strip visualizing BitTorrent piece states (`0` = missing, `1` = partial, `2` = have).
 */
const TorrentPiecesCanvas: React.FC<{
  pieceStates?: number[];
  completed: boolean;
  progressRatio: number;
  heightClass?: string;
}> = ({ pieceStates = EMPTY_PIECES, completed, progressRatio, heightClass = "h-[14px]" }) => {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const dataRef = useRef({ pieceStates, completed, progressRatio });
  const drawRef = useRef<(() => void) | null>(null);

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

    const draw = () => {
      const { pieceStates: curPieces, completed: curCompleted, progressRatio: curRatio } =
        dataRef.current;
      const rect = canvas.getBoundingClientRect();
      if (rect.width <= 0 || rect.height <= 0) return;
      const dpr = window.devicePixelRatio || 1;
      const w = Math.round(rect.width * dpr);
      const h = Math.round(rect.height * dpr);
      if (canvas.width !== w || canvas.height !== h) {
        canvas.width = w;
        canvas.height = h;
      }

      ctx.save();
      ctx.scale(dpr, dpr);
      ctx.clearRect(0, 0, rect.width, rect.height);

      const radius = Math.min(4, rect.height / 2);
      ctx.beginPath();
      ctx.roundRect(0, 0, rect.width, rect.height, radius);
      ctx.clip();

      ctx.fillStyle = palette.trackBg;
      ctx.fillRect(0, 0, rect.width, rect.height);

      const total = curPieces.length;
      if (curCompleted) {
        ctx.fillStyle = palette.completedColor;
        ctx.fillRect(0, 0, rect.width, rect.height);
      } else if (total > 0) {
        const hasAnyPiece = curPieces.some((v) => v > 0);
        if (!hasAnyPiece && curRatio > 0) {
          ctx.fillStyle = palette.accent;
          ctx.fillRect(0, 0, rect.width * Math.min(1, Math.max(0, curRatio)), rect.height);
        } else {
          // Downsample into pixel columns when piece count exceeds CSS width so every column stays crisp.
          const cols = Math.min(total, Math.max(1, Math.floor(rect.width)));
          const colW = rect.width / cols;
          for (let c = 0; c < cols; c++) {
            const startIdx = Math.floor((c * total) / cols);
            const endIdx = Math.max(startIdx + 1, Math.floor(((c + 1) * total) / cols));
            let have = 0;
            let partial = 0;
            for (let p = startIdx; p < endIdx; p++) {
              const v = curPieces[p] ?? 0;
              if (v >= 2) have++;
              else if (v === 1) partial++;
            }
            const bucketLen = endIdx - startIdx;
            if (have === bucketLen) {
              ctx.fillStyle = palette.completedColor;
              ctx.fillRect(c * colW, 0, Math.ceil(colW), rect.height);
            } else if (have > 0 || partial > 0) {
              ctx.fillStyle = palette.accent;
              ctx.fillRect(c * colW, 0, Math.ceil(colW), rect.height);
            }
          }
        }
      } else if (curRatio > 0) {
        ctx.fillStyle = palette.accent;
        ctx.fillRect(0, 0, rect.width * Math.min(1, Math.max(0, curRatio)), rect.height);
      }

      ctx.restore();
    };

    drawRef.current = draw;
    const themeObs = new MutationObserver(() => {
      palette = readPalette();
      draw();
    });
    themeObs.observe(document.documentElement, {
      attributes: true,
      attributeFilter: ["data-theme", "style"],
    });

    const resizeObs = new ResizeObserver(draw);
    resizeObs.observe(canvas);
    draw();

    return () => {
      drawRef.current = null;
      themeObs.disconnect();
      resizeObs.disconnect();
    };
  }, []);

  useEffect(() => {
    dataRef.current = { pieceStates, completed, progressRatio };
    drawRef.current?.();
  }, [pieceStates, completed, progressRatio]);

  return <canvas ref={canvasRef} className={`w-full rounded ${heightClass}`} />;
};

export const InspectorDrawer: React.FC<InspectorDrawerProps> = ({
  item,
  queue,
  queues = [],
  globalUploadLimitBps = null,
  reducedMotion,
  onClose,
  onPause,
  onResume,
  onOpenFile,
  onOpenFolder,
  onUpdateQueuePostAction,
  onMoveToQueue,
  onStartSeeding,
  onStopSeeding,
}) => {
  const isTorrent = item.source_kind === "torrent";
  const { t } = useI18n();
  const { snappy, silk, exit, reduced } = useZingMotion(reducedMotion);
  const [tab, setTab] = useState<InspectorTab>(() => (isTorrent ? "pieces" : "segments"));
  const tabRef = useRef<InspectorTab>(tab);
  tabRef.current = tab;
  const [detail, setDetail] = useState<DownloadInspectorDetail | null>(null);
  const [liveSpans, setLiveSpans] = useState<SegmentSpan[]>([]);
  const [liveMetrics, setLiveMetrics] = useState(() => telemetryStore.getItem(item.id));
  const [fileSelectionError, setFileSelectionError] = useState<string | null>(null);
  const [fileSelectionBusy, setFileSelectionBusy] = useState(false);

  const defaultPolicy: SeedingPolicy = item.torrent?.seeding_policy ?? {
    mode: "seed_until_ratio",
    ratio_limit_percent: 100,
    time_limit_secs: 3600,
  };
  const [seedingPolicy, setSeedingPolicy] = useState<SeedingPolicy>(defaultPolicy);
  const [seedingDirty, setSeedingDirty] = useState(false);
  const [ratioLimitInput, setRatioLimitInput] = useState<string>(() =>
    formatRatioPercentDraft(defaultPolicy.ratio_limit_percent)
  );
  const [timeLimitInput, setTimeLimitInput] = useState<string>(() =>
    String(defaultPolicy.time_limit_secs)
  );
  const [seedingBusy, setSeedingBusy] = useState(false);

  // Live speed limiter & connections state
  const [limitKbps, setLimitKbps] = useState(
    item.speed_limit_bps ? String(Math.round(item.speed_limit_bps / 1024)) : ""
  );
  const [maxConns, setMaxConns] = useState(item.max_connections);
  const committedConnsRef = useRef(item.max_connections);

  useEffect(() => {
    setLimitKbps(item.speed_limit_bps ? String(Math.round(item.speed_limit_bps / 1024)) : "");
    setMaxConns(item.max_connections);
    committedConnsRef.current = item.max_connections;
  }, [item.id, item.speed_limit_bps, item.max_connections]);

  useEffect(() => {
    setTab(item.source_kind === "torrent" ? "pieces" : "segments");
    setFileSelectionError(null);
  }, [item.id, item.source_kind]);

  useEffect(() => {
    setSeedingDirty(false);
  }, [item.id]);

  const polRef = detail?.torrent?.seeding_policy ?? item.torrent?.seeding_policy;
  const polMode = polRef?.mode;
  const polRatio = polRef?.ratio_limit_percent;
  const polTime = polRef?.time_limit_secs;

  useEffect(() => {
    if (seedingDirty || !polMode || polRatio == null || polTime == null) {
      return;
    }
    setSeedingPolicy({
      mode: polMode,
      ratio_limit_percent: polRatio,
      time_limit_secs: polTime,
    });
    setRatioLimitInput(formatRatioPercentDraft(polRatio));
    setTimeLimitInput(String(polTime));
  }, [item.id, polMode, polRatio, polTime, seedingDirty]);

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

  const isSeeding =
    isTorrent &&
    item.state === "completed" &&
    (liveMetrics?.seeding ?? item.torrent?.seeding ?? false);

  // Periodically refresh peer/tracker/piece snapshots while a torrent is active or seeding;
  // skip polling once completed and not seeding.
  useEffect(() => {
    if (!isTorrent || (item.state === "completed" && !isSeeding) || (!isActive && !isSeeding)) {
      return;
    }
    let active = true;
    const timer = window.setInterval(() => {
      api
        .inspectDownload(item.id)
        .then((d) => {
          if (active) setDetail(d);
        })
        .catch(() => {});
    }, 2000);
    return () => {
      active = false;
      window.clearInterval(timer);
    };
  }, [isTorrent, isActive, isSeeding, item.id]);

  const dlBytes = isActive && liveMetrics ? liveMetrics.dlBytes : item.downloaded_bytes;
  const totalBytes =
    isActive && liveMetrics?.totalBytes != null ? liveMetrics.totalBytes : item.total_bytes;
  const bps = isActive ? (liveMetrics?.displayBps ?? item.speed_bps) : 0;
  const etaS = isActive ? (liveMetrics ? liveMetrics.displayEtaS : item.eta_seconds) : null;
  const activeConns = isActive ? (liveMetrics?.conn ?? item.active_connections) : 0;

  const torrentMeta = detail?.torrent;
  const upBps = liveMetrics?.upBps ?? torrentMeta?.upload_bps ?? item.torrent?.upload_bps ?? 0;
  const uploadedBytes =
    liveMetrics?.uploadedBytes ?? torrentMeta?.uploaded_bytes ?? item.torrent?.uploaded_bytes ?? 0;
  const peerCount = liveMetrics?.peers ?? torrentMeta?.peers.length ?? item.torrent?.peers ?? 0;
  const seedCount = liveMetrics?.seeds ?? item.torrent?.seeds ?? 0;
  const ratioBasis = totalBytes && totalBytes > 0 ? totalBytes : dlBytes;
  const shareRatioPercent =
    ratioBasis > 0 ? Math.round((uploadedBytes * 100) / ratioBasis) : 0;

  const applyPerItemLimit = async (e: React.FormEvent) => {
    e.preventDefault();
    const num = Number(limitKbps);
    const bpsVal = !limitKbps.trim() || !Number.isFinite(num) || num <= 0 ? null : Math.round(num * 1024);
    try {
      await api.setSpeedLimit(bpsVal, item.id);
    } catch (err) {
      setFileSelectionError(String(err));
    }
  };

  const commitConnections = async (val: number) => {
    if (committedConnsRef.current === val) return;
    committedConnsRef.current = val;
    try {
      await api.setConnections(item.id, val);
    } catch (err) {
      setMaxConns(item.max_connections);
      committedConnsRef.current = item.max_connections;
      setFileSelectionError(String(err));
    }
  };

  const toggleTorrentFile = async (fileIndex: number) => {
    const files = detail?.torrent?.files ?? [];
    if (files.length === 0 || fileSelectionBusy) return;
    const currentlySelected = new Set(files.filter((f) => f.selected).map((f) => f.index));
    if (currentlySelected.has(fileIndex)) {
      currentlySelected.delete(fileIndex);
    } else {
      currentlySelected.add(fileIndex);
    }
    if (currentlySelected.size === 0) {
      setFileSelectionError(t("torrent.applySelectionError"));
      return;
    }
    setFileSelectionError(null);
    const nextIndices = Array.from(currentlySelected).sort((a, b) => a - b);
    setFileSelectionBusy(true);
    setDetail((prev) =>
      prev?.torrent
        ? {
            ...prev,
            torrent: {
              ...prev.torrent,
              files: prev.torrent.files.map((f) => ({
                ...f,
                selected: currentlySelected.has(f.index),
              })),
            },
          }
        : prev
    );
    try {
      await api.setTorrentFileSelection(item.id, nextIndices);
      const refreshed = await api.inspectDownload(item.id).catch(() => null);
      if (refreshed) setDetail(refreshed);
    } catch (err) {
      setFileSelectionError(err instanceof Error ? err.message : String(err));
    } finally {
      setFileSelectionBusy(false);
    }
  };

  const handleApplySeedingPolicy = async () => {
    if (seedingBusy) return;
    const { percent, text: ratioText } = clampRatioLimitOnBlur(
      ratioLimitInput,
      seedingPolicy.ratio_limit_percent
    );
    const { secs, text: timeText } = clampTimeLimitOnBlur(
      timeLimitInput,
      seedingPolicy.time_limit_secs
    );
    const nextPolicy: SeedingPolicy = {
      ...seedingPolicy,
      ratio_limit_percent: percent,
      time_limit_secs: secs,
    };
    setRatioLimitInput(ratioText);
    setTimeLimitInput(timeText);
    setSeedingPolicy(nextPolicy);
    setSeedingBusy(true);
    try {
      await api.setTorrentSeedingPolicy(item.id, nextPolicy);
      setSeedingDirty(false);
      const refreshed = await api.inspectDownload(item.id).catch(() => null);
      if (refreshed) setDetail(refreshed);
    } catch {
    } finally {
      setSeedingBusy(false);
    }
  };

  const handleToggleSeeding = async () => {
    if (seedingBusy) return;
    setSeedingBusy(true);
    try {
      if (isSeeding) {
        if (onStopSeeding) {
          await onStopSeeding();
        } else {
          await api.stopSeeding(item.id);
        }
      } else {
        if (onStartSeeding) {
          await onStartSeeding(seedingPolicy);
        } else {
          await api.startSeeding(item.id, seedingPolicy);
        }
      }
      const refreshed = await api.inspectDownload(item.id).catch(() => null);
      if (refreshed) setDetail(refreshed);
    } catch {
    } finally {
      setSeedingBusy(false);
    }
  };

  const tabItems = isTorrent
    ? ([
        { id: "pieces", label: t("torrent.tabPieces"), Icon: Layers },
        { id: "files", label: t("torrent.tabFiles"), Icon: FolderOpen },
        { id: "peers", label: t("torrent.tabPeersTrackers"), Icon: Activity },
        { id: "seeding", label: t("torrent.tabLimitsSeeding"), Icon: Gauge },
      ] as const)
    : ([
        { id: "segments", label: t("inspector.tabSegments"), Icon: Layers },
        { id: "limiter", label: t("inspector.tabLimiter"), Icon: Gauge },
        { id: "completion", label: t("inspector.tabCompletion"), Icon: Power },
        { id: "headers", label: t("inspector.tabHeaders"), Icon: Terminal },
      ] as const);

  return (
    <motion.section
      aria-label={t("inspector.title")}
      initial={reduced ? { opacity: 0 } : { opacity: 0, y: 18 }}
      animate={{ opacity: 1, y: 0 }}
      exit={reduced ? { opacity: 0 } : { opacity: 0, y: 14, transition: exit }}
      transition={silk}
      className="flex h-[min(248px,42vh)] shrink-0 flex-col border-t border-[var(--border-strong)] bg-[var(--surface-elevated)]"
    >
      {/* Top Summary Strip */}
      <div className="flex items-center justify-between gap-3 border-b border-[var(--border-subtle)] px-4 py-2.5">
        <div className="min-w-0 flex-1">
          <div className="flex items-center gap-2">
            <span className="truncate text-[13px] font-semibold text-[var(--text-primary)]">
              {item.filename}
            </span>
            {isTorrent ? (
              <>
                <span className="inline-flex shrink-0 items-center gap-1 rounded bg-[var(--accent-soft)] px-1.5 py-0.5 text-[10.5px] font-medium text-[var(--accent)]">
                  <Magnet className="h-3 w-3" />
                  {t("torrent.magnetBadge")}
                </span>
                {item.torrent?.private_torrent && (
                  <span className="inline-flex shrink-0 items-center gap-1 rounded bg-[var(--state-warning)]/15 px-1.5 py-0.5 text-[10.5px] font-medium text-[var(--state-warning)]">
                    <Lock className="h-3 w-3" />
                    {t("torrent.privateBadge")}
                  </span>
                )}
                {item.torrent?.info_hash === "ephemeral" && (
                  <span className="shrink-0 rounded bg-[var(--border-subtle)] px-1.5 py-0.5 text-[10.5px] font-medium text-[var(--text-secondary)]">
                    {t("torrent.incognitoBadge")}
                  </span>
                )}
              </>
            ) : (
              <span
                className={`shrink-0 rounded px-1.5 py-0.5 text-[10.5px] font-medium ${
                  item.resumable
                    ? "bg-[var(--state-completed)]/15 text-[var(--state-completed)]"
                    : "bg-[var(--border-subtle)] text-[var(--text-muted)]"
                }`}
              >
                {item.resumable ? t("addModal.resumable") : t("addModal.singleStream")}
              </span>
            )}
          </div>
          <div className="mt-1.5">
            {isTorrent ? (
              <TorrentPiecesCanvas
                pieceStates={torrentMeta?.piece_states ?? EMPTY_PIECES}
                completed={item.state === "completed"}
                progressRatio={totalBytes && totalBytes > 0 ? dlBytes / totalBytes : 0}
              />
            ) : (
              <MultiSegmentCanvas
                itemId={item.id}
                initialSpans={liveSpans}
                totalBytes={totalBytes}
                completed={item.state === "completed"}
                isActive={isActive}
                reduced={reduced}
              />
            )}
          </div>
        </div>

        {/* Live Telemetry Block + Sparkline */}
        <div className="flex shrink-0 items-center gap-4">
          <SpeedSparkline itemId={item.id} />
          <div className="font-telemetry text-end">
            <div className="text-[16px] font-semibold leading-tight text-[var(--text-primary)]">
              {isSeeding
                ? t("status.seeding")
                : isActive && liveMetrics?.stagePct != null
                ? `${liveMetrics.stagePct.toFixed(1)}%`
                : formatPercent(dlBytes, totalBytes)}
            </div>
            <div className="text-[11px] text-[var(--text-secondary)]">
              {isTorrent ? (
                <>
                  ↓ {formatSpeed(bps)} · ↑ {formatSpeed(upBps)}
                  {!isSeeding ? ` · ${formatEta(etaS)}` : ""}
                </>
              ) : (
                <>
                  {formatSpeed(bps)} · {formatEta(etaS)}
                </>
              )}
            </div>
            <div className="text-[10.5px] text-[var(--text-muted)]">
              {isTorrent
                ? `${formatBytes(dlBytes)} / ${formatBytes(totalBytes)} · ${peerCount}p (${seedCount}s) · ${formatRatio(shareRatioPercent)}`
                : `${formatBytes(dlBytes)} / ${
                    isActive && liveMetrics?.totalEstimated && totalBytes != null
                      ? formatEstimatedBytes(totalBytes)
                      : formatBytes(totalBytes)
                  } · ${activeConns}/${maxConns}`}
            </div>
          </div>

          <div className="flex items-center gap-1">
            {item.state === "completed" ? (
              <>
                {isTorrent && (
                  <button
                    type="button"
                    disabled={seedingBusy}
                    onClick={handleToggleSeeding}
                    title={isSeeding ? t("context.stopSeeding") : t("context.startSeeding")}
                    className={`rounded-md border px-2 py-1.5 text-[11px] font-medium transition-colors ${
                      isSeeding
                        ? "border-[var(--state-completed)]/40 bg-[var(--state-completed)]/15 text-[var(--state-completed)] hover:bg-[var(--state-completed)]/25"
                        : "border-[var(--border-strong)] text-[var(--text-primary)] hover:bg-[var(--accent-soft)]"
                    }`}
                  >
                    <span className="flex items-center gap-1">
                      {isSeeding ? (
                        <Square className="h-3 w-3" strokeWidth={1.75} />
                      ) : (
                        <ArrowUp className="h-3 w-3" strokeWidth={1.75} />
                      )}
                      {isSeeding ? t("context.stopSeeding") : t("context.startSeeding")}
                    </span>
                  </button>
                )}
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
        {tabItems.map(({ id, label, Icon }) => {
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
        {isTorrent && tab === "pieces" && (
          <div className="space-y-3">
            <TorrentPiecesCanvas
              pieceStates={torrentMeta?.piece_states ?? EMPTY_PIECES}
              completed={item.state === "completed"}
              progressRatio={totalBytes && totalBytes > 0 ? dlBytes / totalBytes : 0}
              heightClass="h-[18px]"
            />
            <div className="grid grid-cols-2 gap-2 sm:grid-cols-5">
              <div className="rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-card)] px-2.5 py-1.5">
                <div className="text-[10.5px] text-[var(--text-muted)]">{t("torrent.pieceCount")}</div>
                <div className="font-telemetry text-[12px] font-semibold text-[var(--text-primary)]">
                  {torrentMeta ? torrentMeta.piece_count.toLocaleString() : "—"}
                </div>
              </div>
              <div className="rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-card)] px-2.5 py-1.5">
                <div className="text-[10.5px] text-[var(--text-muted)]">{t("torrent.pieceSize")}</div>
                <div className="font-telemetry text-[12px] font-semibold text-[var(--text-primary)]">
                  {torrentMeta ? formatBytes(torrentMeta.piece_length) : "—"}
                </div>
              </div>
              <div className="rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-card)] px-2.5 py-1.5">
                <div className="text-[10.5px] text-[var(--text-muted)]">{t("torrent.uploaded")}</div>
                <div className="font-telemetry text-[12px] font-semibold text-[var(--text-primary)]">
                  {formatBytes(uploadedBytes)}
                </div>
              </div>
              <div className="rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-card)] px-2.5 py-1.5">
                <div className="text-[10.5px] text-[var(--text-muted)]">{t("torrent.ratio")}</div>
                <div className="font-telemetry text-[12px] font-semibold text-[var(--text-primary)]">
                  {formatRatio(shareRatioPercent)}
                </div>
              </div>
              <div className="rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-card)] px-2.5 py-1.5">
                <div className="text-[10.5px] text-[var(--text-muted)]">{t("torrent.infoHash")}</div>
                <div
                  className="font-telemetry selectable truncate text-[12px] font-semibold text-[var(--text-primary)]"
                  title={torrentMeta?.info_hash ?? item.torrent?.info_hash ?? ""}
                >
                  {formatInfoHashShort(torrentMeta?.info_hash ?? item.torrent?.info_hash ?? "")}
                </div>
              </div>
            </div>
          </div>
        )}

        {isTorrent && tab === "files" && (
          <div className="space-y-2">
            {fileSelectionError && (
              <div className="rounded-md border border-[var(--state-error)]/40 bg-[var(--state-error)]/10 px-2.5 py-1 text-[11px] text-[var(--state-error)]">
                {fileSelectionError}
              </div>
            )}
            <div className="divide-y divide-[var(--border-subtle)] rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-card)]">
              {(torrentMeta?.files ?? []).map((f) => {
                const filePct =
                  f.size_bytes > 0 ? Math.min(100, (f.downloaded_bytes / f.size_bytes) * 100) : 0;
                return (
                  <label
                    key={f.index}
                    className="flex cursor-pointer items-center justify-between gap-3 px-2.5 py-1.5 hover:bg-[var(--surface-row-hover)]"
                  >
                    <span className="flex min-w-0 items-center gap-2">
                      <input
                        type="checkbox"
                        checked={f.selected}
                        disabled={fileSelectionBusy}
                        onChange={() => toggleTorrentFile(f.index)}
                        className="accent-[var(--accent)]"
                      />
                      <span className="truncate text-[11.5px] text-[var(--text-primary)]" title={f.path}>
                        {f.path}
                      </span>
                    </span>
                    <span className="font-telemetry shrink-0 text-[11px] text-[var(--text-muted)]">
                      {formatBytes(f.downloaded_bytes)} / {formatBytes(f.size_bytes)} ({filePct.toFixed(0)}%)
                    </span>
                  </label>
                );
              })}
              {(!torrentMeta || torrentMeta.files.length === 0) && (
                <div className="px-3 py-3 text-[11px] text-[var(--text-muted)]">
                  {t("torrent.resolving")}
                </div>
              )}
            </div>
          </div>
        )}

        {isTorrent && tab === "peers" && (
          <div className="grid grid-cols-1 gap-3 md:grid-cols-2">
            <div className="space-y-1.5">
              <div className="flex items-center justify-between">
                <span className="text-[11px] font-semibold uppercase tracking-wider text-[var(--text-muted)]">
                  {t("torrent.peersTitle")} ({torrentMeta?.peers.length ?? 0})
                </span>
                <div className="flex items-center gap-1.5 text-[10px] font-medium">
                  <span
                    className={`rounded px-1.5 py-0.5 ${
                      torrentMeta?.dht_enabled
                        ? "bg-[var(--state-completed)]/15 text-[var(--state-completed)]"
                        : "bg-[var(--border-subtle)] text-[var(--text-muted)]"
                    }`}
                  >
                    {t("torrent.dhtEnabled")}
                  </span>
                  <span
                    className={`rounded px-1.5 py-0.5 ${
                      torrentMeta?.pex_enabled
                        ? "bg-[var(--state-completed)]/15 text-[var(--state-completed)]"
                        : "bg-[var(--border-subtle)] text-[var(--text-muted)]"
                    }`}
                  >
                    {t("torrent.pexEnabled")}
                  </span>
                </div>
              </div>
              {torrentMeta && torrentMeta.peers.length > 0 ? (
                <div className="divide-y divide-[var(--border-subtle)] rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-card)]">
                  {torrentMeta.peers.map((p, idx) => (
                    <div
                      key={`${p.addr}-${idx}`}
                      className="flex items-center justify-between gap-2 px-2.5 py-1 text-[11px]"
                    >
                      <div className="min-w-0">
                        <div className="font-telemetry truncate text-[var(--text-primary)]">{p.addr}</div>
                        <div className="truncate text-[10px] text-[var(--text-muted)]">
                          {p.client || "BitTorrent"} {p.flags ? `· ${p.flags}` : ""}
                        </div>
                      </div>
                      <div className="font-telemetry shrink-0 text-end text-[10.5px] text-[var(--text-secondary)]">
                        <div>
                          ↓ {formatSpeed(p.dl_bps)} · ↑ {formatSpeed(p.up_bps)}
                        </div>
                        <div className="text-[10px] text-[var(--text-muted)]">
                          {p.progress_percent.toFixed(0)}%
                        </div>
                      </div>
                    </div>
                  ))}
                </div>
              ) : (
                <div className="text-[11px] text-[var(--text-muted)]">{t("torrent.noPeers")}</div>
              )}
            </div>

            <div className="space-y-1.5">
              <div className="text-[11px] font-semibold uppercase tracking-wider text-[var(--text-muted)]">
                {t("torrent.trackersTitle")} ({torrentMeta?.trackers.length ?? 0})
              </div>
              {torrentMeta && torrentMeta.trackers.length > 0 ? (
                <div className="divide-y divide-[var(--border-subtle)] rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-card)]">
                  {torrentMeta.trackers.map((tr) => (
                    <div key={tr.url} className="px-2.5 py-1 text-[11px]">
                      <div className="font-telemetry truncate text-[var(--text-primary)]" title={tr.url}>
                        {tr.url}
                      </div>
                      <div className="flex items-center justify-between text-[10px] text-[var(--text-muted)]">
                        <span>{tr.status}</span>
                        <span className="font-telemetry">
                          {tr.seeds != null ? `${tr.seeds}s` : ""}
                          {tr.next_announce_secs != null ? ` · ${tr.next_announce_secs}s` : ""}
                        </span>
                      </div>
                      {tr.last_error && (
                        <div className="truncate text-[10px] text-[var(--state-error)]">{tr.last_error}</div>
                      )}
                    </div>
                  ))}
                </div>
              ) : (
                <div className="text-[11px] text-[var(--text-muted)]">{t("torrent.noTrackers")}</div>
              )}
            </div>
          </div>
        )}

        {isTorrent && tab === "seeding" && (
          <div className="grid max-w-4xl grid-cols-1 gap-4 md:grid-cols-3">
            <div className="space-y-2">
              <form onSubmit={applyPerItemLimit} className="space-y-1.5">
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
                    className="font-telemetry w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1 text-[12px] text-[var(--text-primary)]"
                  />
                  <button
                    type="submit"
                    className="rounded-md bg-[var(--accent)] px-2.5 py-1 text-[11.5px] font-medium text-[var(--accent-contrast)]"
                  >
                    {t("inspector.apply")}
                  </button>
                </div>
              </form>
              <div className="text-[11px] text-[var(--text-muted)]">
                {t("torrent.globalUploadLimit")}:{" "}
                <span className="font-telemetry text-[var(--text-secondary)]">
                  {globalUploadLimitBps ? formatSpeed(globalUploadLimitBps) : t("titlebar.unlimited")}
                </span>
              </div>
              {queues.length > 0 && onMoveToQueue && (
                <label className="block space-y-1">
                  <span className="block text-[11px] font-medium text-[var(--text-secondary)]">
                    {t("addModal.queue")}
                  </span>
                  <ZingSelect
                    value={item.queue_id}
                    onChange={(e) => onMoveToQueue(e.target.value)}
                    className="w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2 py-1 text-[12px] text-[var(--text-primary)]"
                  >
                    {queues.map((q) => (
                      <option key={q.id} value={q.id}>
                        {q.name}
                      </option>
                    ))}
                  </ZingSelect>
                </label>
              )}
            </div>

            <div className="space-y-2 md:col-span-2">
              <div className="grid grid-cols-1 gap-2 sm:grid-cols-3">
                <label className="block space-y-1 sm:col-span-2">
                  <span className="block text-[11.5px] font-medium text-[var(--text-secondary)]">
                    {t("torrent.seedingPolicy")}
                  </span>
                  <ZingSelect
                    value={seedingPolicy.mode}
                    onChange={(e) => {
                      setSeedingDirty(true);
                      setSeedingPolicy((p) => ({
                        ...p,
                        mode: e.target.value as SeedingMode,
                      }));
                    }}
                    className="w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1 text-[12px] text-[var(--text-primary)]"
                  >
                    <option value="stop_at100">{t("torrent.seedingStopAt100")}</option>
                    <option value="seed_until_ratio">{t("torrent.seedingUntilRatio")}</option>
                    <option value="seed_until_time">{t("torrent.seedingUntilTime")}</option>
                    <option value="unlimited">{t("torrent.seedingUnlimited")}</option>
                  </ZingSelect>
                </label>

                {seedingPolicy.mode === "seed_until_ratio" && (
                  <label className="block space-y-1">
                    <span className="block text-[11.5px] font-medium text-[var(--text-secondary)]">
                      {t("torrent.ratioLimit")} (x)
                    </span>
                    <input
                      type="number"
                      min={0.1}
                      max={100}
                      step={0.1}
                      value={ratioLimitInput}
                      onChange={(e) => {
                        const raw = e.target.value;
                        setSeedingDirty(true);
                        setRatioLimitInput(raw);
                        const pct = parseRatioLimitDraft(raw);
                        if (pct !== undefined) {
                          setSeedingPolicy((p) => ({
                            ...p,
                            ratio_limit_percent: pct,
                          }));
                        }
                      }}
                      onBlur={() => {
                        const { percent, text } = clampRatioLimitOnBlur(
                          ratioLimitInput,
                          seedingPolicy.ratio_limit_percent
                        );
                        setRatioLimitInput(text);
                        setSeedingPolicy((p) => ({
                          ...p,
                          ratio_limit_percent: percent,
                        }));
                      }}
                      className="font-telemetry w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2 py-1 text-[12px] text-[var(--text-primary)]"
                    />
                  </label>
                )}

                {seedingPolicy.mode === "seed_until_time" && (
                  <label className="block space-y-1">
                    <span className="block text-[11.5px] font-medium text-[var(--text-secondary)]">
                      {t("torrent.timeLimitSecs")}
                    </span>
                    <input
                      type="number"
                      min={60}
                      step={60}
                      value={timeLimitInput}
                      onChange={(e) => {
                        const raw = e.target.value;
                        setSeedingDirty(true);
                        setTimeLimitInput(raw);
                        const secs = parseTimeLimitDraft(raw);
                        if (secs !== undefined) {
                          setSeedingPolicy((p) => ({
                            ...p,
                            time_limit_secs: secs,
                          }));
                        }
                      }}
                      onBlur={() => {
                        const { secs, text } = clampTimeLimitOnBlur(
                          timeLimitInput,
                          seedingPolicy.time_limit_secs
                        );
                        setTimeLimitInput(text);
                        setSeedingPolicy((p) => ({
                          ...p,
                          time_limit_secs: secs,
                        }));
                      }}
                      className="font-telemetry w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2 py-1 text-[12px] text-[var(--text-primary)]"
                    />
                  </label>
                )}
              </div>

              <div className="flex flex-wrap items-center gap-2 pt-1">
                <button
                  type="button"
                  disabled={seedingBusy}
                  onClick={handleApplySeedingPolicy}
                  className="rounded-md border border-[var(--border-strong)] px-3 py-1.5 text-[12px] font-medium text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)] disabled:opacity-50"
                >
                  {t("inspector.apply")}
                </button>
                {item.state === "completed" && (
                  <>
                    <button
                      type="button"
                      disabled={seedingBusy}
                      onClick={handleToggleSeeding}
                      className={`rounded-md px-3 py-1.5 text-[12px] font-medium ${
                        isSeeding
                          ? "border border-[var(--border-strong)] text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)]"
                          : "bg-[var(--accent)] text-[var(--accent-contrast)]"
                      }`}
                    >
                      {isSeeding ? t("context.stopSeeding") : t("context.startSeeding")}
                    </button>
                    <span className="font-telemetry text-[11px] text-[var(--text-muted)]">
                      {formatBytes(uploadedBytes)} · {formatRatio(shareRatioPercent)}
                    </span>
                  </>
                )}
              </div>
            </div>
          </div>
        )}

        {!isTorrent && tab === "segments" && (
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
                onChange={(e) => setMaxConns(Number(e.target.value))}
                onPointerUp={(e) => void commitConnections(Number(e.currentTarget.value))}
                onKeyUp={(e) => void commitConnections(Number(e.currentTarget.value))}
                onBlur={(e) => void commitConnections(Number(e.currentTarget.value))}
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
                  <ZingSelect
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
                  </ZingSelect>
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
