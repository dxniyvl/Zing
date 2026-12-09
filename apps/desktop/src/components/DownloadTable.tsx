import React, { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { AnimatePresence } from "motion/react";
import {
  AlertCircle,
  Archive,
  ArrowDown,
  ArrowUp,
  CheckCircle2,
  Clock,
  Download,
  File,
  FileText,
  Film,
  FolderOpen,
  Magnet,
  Music,
  Package,
  Pause,
  PauseCircle,
  Play,
  RefreshCw,
  RotateCw,
} from "lucide-react";
import type { CategoryKind, DownloadState, DownloadSummary, QueueConfig } from "@zing/protocol";
import {
  extractDomain,
  formatBytes,
  formatEstimatedBytes,
  formatEta,
  formatPercent,
  formatRatio,
  formatSpeed,
  truncateMiddleFilename,
} from "../lib/format";
import { telemetryStore, type LiveItemMetrics } from "../lib/telemetryStore";
import { useI18n, type TranslationKey } from "../i18n";
import { ContextMenu } from "./ContextMenu";

export type SortColumn = "filename" | "size" | "status" | "speed" | "eta" | "queue" | "created";
export type SortDir = "asc" | "desc";

const ROW_HEIGHT = 48;
const OVERSCAN = 6;

function CategoryIcon({ kind }: { kind: CategoryKind }) {
  const cls = "h-4 w-4 text-[var(--text-secondary)]";
  switch (kind) {
    case "compressed":
      return <Archive className={cls} strokeWidth={1.5} />;
    case "documents":
      return <FileText className={cls} strokeWidth={1.5} />;
    case "music":
      return <Music className={cls} strokeWidth={1.5} />;
    case "programs":
      return <Package className={cls} strokeWidth={1.5} />;
    case "video":
      return <Film className={cls} strokeWidth={1.5} />;
    default:
      return <File className={cls} strokeWidth={1.5} />;
  }
}

function stateLabelKey(state: DownloadState): TranslationKey {
  switch (state) {
    case "queued":
      return "status.queued";
    case "probing":
      return "status.probing";
    case "downloading":
      return "status.downloading";
    case "paused":
      return "status.paused";
    case "error":
      return "status.error";
    case "merging":
      return "status.merging";
    case "scanning":
      return "status.scanning";
    case "completed":
      return "status.completed";
  }
}

interface DownloadRowProps {
  item: DownloadSummary;
  queueName: string;
  selected: boolean;
  inspected: boolean;
  top: number;
  onSelect: (e: React.MouseEvent, id: string) => void;
  onDoubleClick: (id: string) => void;
  onContextMenu: (e: React.MouseEvent, item: DownloadSummary) => void;
  onPause: (ids: string[]) => void;
  onResume: (ids: string[]) => void;
  onRetry: (ids: string[]) => void;
  onStopSeeding: (id: string) => void;
  onOpenFolder: (item: DownloadSummary) => void;
}

const DownloadRow: React.FC<DownloadRowProps> = React.memo(
  ({
    item,
    queueName,
    selected,
    inspected,
    top,
    onSelect,
    onDoubleClick,
    onContextMenu,
    onPause,
    onResume,
    onRetry,
    onStopSeeding,
    onOpenFolder,
  }) => {
    const { t } = useI18n();
    const fillRef = useRef<HTMLDivElement | null>(null);
    const [live, setLive] = useState<LiveItemMetrics | undefined>(() =>
      telemetryStore.getItem(item.id)
    );

    useEffect(() => {
      setLive(telemetryStore.getItem(item.id));
    }, [item.id, item.state, item.torrent?.seeding]);

    const isTorrent = item.source_kind === "torrent";
    const isActive =
      item.state === "downloading" ||
      item.state === "probing" ||
      item.state === "merging" ||
      item.state === "scanning";
    const isSeeding =
      isTorrent &&
      item.state === "completed" &&
      (live?.seeding ?? item.torrent?.seeding ?? false);

    const dlBytes = isActive && live ? live.dlBytes : item.downloaded_bytes;
    const totalBytes = isActive && live?.totalBytes != null ? live.totalBytes : item.total_bytes;
    const bps = isActive ? (live?.displayBps ?? item.speed_bps) : 0;
    const upBps = isSeeding || isActive ? (live?.upBps ?? item.torrent?.upload_bps ?? 0) : 0;
    const uploadedBytes = live?.uploadedBytes ?? item.torrent?.uploaded_bytes ?? 0;
    const ratioPercent =
      totalBytes && totalBytes > 0
        ? Math.round((uploadedBytes / totalBytes) * 100)
        : (item.torrent?.ratio_percent ?? 0);
    const etaS = isActive ? (live ? live.displayEtaS : item.eta_seconds) : null;
    const conn = isActive ? (live?.conn ?? item.active_connections) : 0;
    const peers = isActive || isSeeding ? (live?.peers ?? item.torrent?.peers ?? 0) : 0;

    const hasStagePct =
      live?.stagePct != null &&
      (item.state === "downloading" || item.state === "merging" || item.state === "scanning");

    const baseRatio =
      item.state === "completed"
        ? 1
        : hasStagePct
        ? Math.max(0, Math.min(1, live.stagePct! / 100))
        : totalBytes && totalBytes > 0
        ? Math.max(0, Math.min(1, dlBytes / totalBytes))
        : 0;

    const isIndeterminate =
      item.state === "probing" ||
      (item.state === "downloading" && totalBytes == null && !hasStagePct);
    const showInlineError = item.state === "error" && Boolean(item.error?.message);

    // Register GPU scaleX progress bar node whenever the determinate bar mounts;
    // updates happen in rAF with zero React re-renders.
    useEffect(() => {
      if (isIndeterminate || showInlineError) return;
      const el = fillRef.current;
      if (!el) return;
      return telemetryStore.registerProgressBar(item.id, el, baseRatio);
      // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [item.id, isIndeterminate, showInlineError]);

    useEffect(() => {
      telemetryStore.updateBarTarget(item.id, baseRatio);
    }, [item.id, baseRatio]);

    // Subscribe to per-item telemetry ONLY while active or seeding; GPU scaleX bar updates at 60-144fps
    // directly in rAF while text columns coalesce cleanly at ~12 Hz to keep 100+ active rows fluid.
    useEffect(() => {
      if (!isActive && !isSeeding) return;
      let lastUpdate = 0;
      let pendingTimer: number | null = null;
      const unsub = telemetryStore.subscribeItem(item.id, () => {
        const now = performance.now();
        if (now - lastUpdate >= 80) {
          lastUpdate = now;
          if (pendingTimer !== null) {
            window.clearTimeout(pendingTimer);
            pendingTimer = null;
          }
          setLive(telemetryStore.getItem(item.id));
        } else if (pendingTimer === null) {
          pendingTimer = window.setTimeout(() => {
            pendingTimer = null;
            lastUpdate = performance.now();
            setLive(telemetryStore.getItem(item.id));
          }, 80 - (now - lastUpdate));
        }
      });
      return () => {
        unsub();
        if (pendingTimer !== null) window.clearTimeout(pendingTimer);
      };
    }, [item.id, isActive, isSeeding]);

    const barColor =
      item.state === "error"
        ? "var(--state-error)"
        : item.state === "completed"
        ? "var(--state-completed)"
        : item.state === "probing" || item.state === "merging" || item.state === "scanning"
        ? "var(--state-stage)"
        : item.state === "paused" || item.state === "queued"
        ? "var(--state-paused)"
        : "var(--accent)";

    const domain = useMemo(() => extractDomain(item.url), [item.url]);

    return (
      <div
        role="row"
        aria-selected={selected}
        style={{
          position: "absolute",
          top: 0,
          left: 0,
          right: 0,
          transform: `translate3d(0, ${top}px, 0)`,
        }}
        onClick={(e) => onSelect(e, item.id)}
        onDoubleClick={() => onDoubleClick(item.id)}
        onContextMenu={(e) => onContextMenu(e, item)}
        className={`group zing-table-row grid cursor-default grid-cols-[minmax(220px,1fr)_104px_118px_92px_74px_92px] items-center gap-2 border-b border-[var(--border-subtle)] px-3 transition-colors ${
          selected
            ? "bg-[var(--surface-row-selected)]"
            : inspected
            ? "bg-[var(--surface-row-hover)]"
            : "hover:bg-[var(--surface-row-hover)]"
        }`}
      >
        {/* Filename + inline GPU scaleX progress bar + quick Pause/Resume toggle */}
        <div className="flex min-w-0 items-center gap-2.5">
          <div className="flex h-7 w-7 shrink-0 items-center justify-center rounded-md border border-[var(--border-subtle)] bg-[var(--surface-card)]">
            <CategoryIcon kind={item.category} />
          </div>
          <div className="min-w-0 flex-1">
            <div className="flex items-center gap-1.5">
              {isTorrent && (
                <span
                  title={t("torrent.magnetBadge")}
                  className="inline-flex shrink-0 items-center gap-0.5 rounded bg-[var(--accent-soft)] px-1 py-0.5 text-[10px] font-medium text-[var(--accent)]"
                >
                  <Magnet className="h-2.5 w-2.5" />
                </span>
              )}
              <span
                title={item.filename}
                className="truncate text-[13px] font-medium tracking-[-0.008em] text-[var(--text-primary)]"
              >
                {truncateMiddleFilename(item.filename, 50)}
              </span>
              {item.link_refresh_armed && (
                <span
                  title="Link refresh armed"
                  className="inline-flex shrink-0 items-center gap-0.5 rounded bg-[var(--state-warning)]/15 px-1 py-0.5 text-[10px] font-medium text-[var(--state-warning)]"
                >
                  <RefreshCw className="h-2.5 w-2.5" />
                </span>
              )}
            </div>
            <div className="mt-1 flex items-center gap-2">
              {showInlineError ? (
                <span
                  title={item.error!.message}
                  className="min-w-0 flex-1 truncate text-[10.5px] leading-tight text-[var(--state-error)]/90"
                >
                  {item.error!.message}
                </span>
              ) : (
                <div className="relative h-[3px] flex-1 overflow-hidden rounded-full bg-[var(--border-subtle)]">
                  {isIndeterminate ? (
                    <div
                      className="zing-indeterminate-bar h-full w-full rounded-full"
                      style={{ backgroundColor: barColor }}
                    />
                  ) : (
                    <div
                      ref={fillRef}
                      className="relative h-full w-full origin-left rtl:origin-right overflow-hidden rounded-full"
                      style={{
                        transform: `scaleX(${baseRatio.toFixed(5)})`,
                        willChange: isActive ? "transform" : undefined,
                        backgroundColor: barColor,
                      }}
                    >
                      {item.state === "downloading" && <span className="zing-shimmer" />}
                    </div>
                  )}
                </div>
              )}
              {domain && (
                <span className="hidden max-w-[110px] truncate text-[10.5px] text-[var(--text-muted)] xl:inline">
                  {domain}
                </span>
              )}
            </div>
          </div>

          {/* Inline quick action toggle aligned at the trailing edge of Filename */}
          {item.state === "downloading" || item.state === "probing" ? (
            <button
              type="button"
              title={t("context.pause")}
              aria-label={`${t("context.pause")} ${item.filename}`}
              onClick={(e) => {
                e.stopPropagation();
                onPause([item.id]);
              }}
              onDoubleClick={(e) => e.stopPropagation()}
              className="flex h-[26px] w-[26px] shrink-0 items-center justify-center rounded-md border border-[var(--border-subtle)] bg-[var(--surface-card)] text-[var(--text-secondary)] transition-colors hover:border-[var(--accent)] hover:bg-[var(--accent-soft)] hover:text-[var(--text-primary)]"
            >
              <Pause className="h-3 w-3" strokeWidth={1.75} />
            </button>
          ) : item.state === "paused" || item.state === "queued" ? (
            <button
              type="button"
              title={t("context.resume")}
              aria-label={`${t("context.resume")} ${item.filename}`}
              onClick={(e) => {
                e.stopPropagation();
                onResume([item.id]);
              }}
              onDoubleClick={(e) => e.stopPropagation()}
              className="flex h-[26px] w-[26px] shrink-0 items-center justify-center rounded-md border border-[var(--border-subtle)] bg-[var(--surface-card)] text-[var(--text-secondary)] transition-colors hover:border-[var(--accent)] hover:bg-[var(--accent-soft)] hover:text-[var(--text-primary)]"
            >
              <Play className="h-3 w-3 translate-x-[0.5px]" strokeWidth={1.75} />
            </button>
          ) : item.state === "error" ? (
            <button
              type="button"
              title={t("context.retry")}
              aria-label={`${t("context.retry")} ${item.filename}`}
              onClick={(e) => {
                e.stopPropagation();
                onRetry([item.id]);
              }}
              onDoubleClick={(e) => e.stopPropagation()}
              className="flex h-[26px] w-[26px] shrink-0 items-center justify-center rounded-md border border-[var(--state-error)]/30 bg-[var(--state-error)]/10 text-[var(--state-error)] transition-colors hover:border-[var(--state-error)]/60 hover:bg-[var(--state-error)]/20"
            >
              <RotateCw className="h-3 w-3" strokeWidth={1.75} />
            </button>
          ) : item.state === "completed" && isSeeding ? (
            <button
              type="button"
              title={t("context.stopSeeding")}
              aria-label={`${t("context.stopSeeding")} ${item.filename}`}
              onClick={(e) => {
                e.stopPropagation();
                onStopSeeding(item.id);
              }}
              onDoubleClick={(e) => e.stopPropagation()}
              className="flex h-[26px] w-[26px] shrink-0 items-center justify-center rounded-md border border-[var(--accent)]/40 bg-[var(--accent-soft)] text-[var(--accent)] transition-colors hover:bg-[var(--accent)] hover:text-[var(--accent-contrast)]"
            >
              <Pause className="h-3 w-3" strokeWidth={1.75} />
            </button>
          ) : item.state === "completed" ? (
            <button
              type="button"
              title={t("context.openFolder")}
              aria-label={`${t("context.openFolder")} ${item.filename}`}
              onClick={(e) => {
                e.stopPropagation();
                onOpenFolder(item);
              }}
              onDoubleClick={(e) => e.stopPropagation()}
              className="flex h-[26px] w-[26px] shrink-0 items-center justify-center rounded-md border border-transparent text-[var(--text-muted)] opacity-0 transition-opacity hover:border-[var(--border-strong)] hover:bg-[var(--surface-card)] hover:text-[var(--text-primary)] focus-visible:opacity-100 group-hover:opacity-100"
            >
              <FolderOpen className="h-3.5 w-3.5" strokeWidth={1.5} />
            </button>
          ) : (
            <div className="h-[26px] w-[26px] shrink-0" aria-hidden="true" />
          )}
        </div>

        {/* Size */}
        <div className="font-telemetry text-end text-[12px] text-[var(--text-secondary)]">
          {totalBytes != null
            ? isActive && live?.totalEstimated
              ? formatEstimatedBytes(totalBytes)
              : formatBytes(totalBytes)
            : formatBytes(dlBytes)}
        </div>

        {/* Status / % */}
        <div className="flex items-center justify-end gap-1.5 text-[12px]">
          {item.state === "completed" && isSeeding ? (
            <span className="flex items-center gap-1.5">
              <span className="rounded-full bg-[var(--accent-soft)] px-1.5 py-0.5 text-[10.5px] font-semibold text-[var(--accent)]">
                {t("status.seeding")}
              </span>
              <span className="font-telemetry text-[11px] font-medium text-[var(--text-secondary)]">
                {formatRatio(ratioPercent)}
              </span>
            </span>
          ) : item.state === "completed" ? (
            <span className="flex items-center gap-1 text-[var(--state-completed)]">
              <CheckCircle2 className="h-3.5 w-3.5" strokeWidth={1.7} />
              <span className="text-[11.5px] font-medium">{t("status.completed")}</span>
            </span>
          ) : item.state === "error" ? (
            <span
              title={item.error?.message}
              className="flex items-center gap-1 text-[var(--state-error)]"
            >
              <AlertCircle className="h-3.5 w-3.5 shrink-0" strokeWidth={1.7} />
              <span className="truncate text-[11.5px] font-medium">
                {item.error?.http_status ? `HTTP ${item.error.http_status}` : t("status.error")}
              </span>
            </span>
          ) : item.state === "paused" ? (
            <span className="flex items-center gap-1 text-[var(--text-muted)]">
              <PauseCircle className="h-3.5 w-3.5" strokeWidth={1.6} />
              <span className="font-telemetry text-[11.5px]">
                {formatPercent(dlBytes, totalBytes)}
              </span>
            </span>
          ) : item.state === "queued" ? (
            <span className="flex items-center gap-1 text-[var(--text-muted)]">
              <Clock className="h-3.5 w-3.5" strokeWidth={1.6} />
              <span className="text-[11.5px]">{t("status.queued")}</span>
            </span>
          ) : (
            <span className="flex items-center gap-1.5">
              <span className="text-[11px] text-[var(--text-muted)]">
                {item.state === "downloading"
                  ? isTorrent
                    ? `${peers}p`
                    : `${conn}c`
                  : t(stateLabelKey(item.state))}
              </span>
              <span className="font-telemetry min-w-[42px] text-end text-[12px] font-medium text-[var(--text-primary)]">
                {hasStagePct
                  ? `${live.stagePct!.toFixed(1)}%`
                  : formatPercent(dlBytes, totalBytes)}
              </span>
            </span>
          )}
        </div>

        {/* Speed */}
        <div className="font-telemetry text-end text-[12px] font-medium text-[var(--text-primary)]">
          {isSeeding ? (
            <span className="text-[var(--accent)]">↑ {formatSpeed(upBps)}</span>
          ) : bps > 0 ? (
            formatSpeed(bps)
          ) : (
            <span className="text-[var(--text-muted)]">--</span>
          )}
        </div>

        {/* ETA */}
        <div className="font-telemetry text-end text-[12px] text-[var(--text-secondary)]">
          {item.state === "downloading" ? formatEta(etaS) : "--:--"}
        </div>

        {/* Queue */}
        <div className="truncate text-end text-[11px] font-medium text-[var(--text-muted)]">
          {queueName}
        </div>
      </div>
    );
  }
);

DownloadRow.displayName = "DownloadRow";

interface DownloadTableProps {
  items: DownloadSummary[];
  queues: QueueConfig[];
  selectedIds: Set<string>;
  inspectedId: string | null;
  sortCol: SortColumn;
  sortDir: SortDir;
  reducedMotion: string;
  onChangeSort: (col: SortColumn) => void;
  onSelectionChange: (ids: Set<string>) => void;
  onInspect: (id: string) => void;
  onResume: (ids: string[]) => void;
  onPause: (ids: string[]) => void;
  onRetry: (ids: string[]) => void;
  onStartSeeding: (id: string) => void;
  onStopSeeding: (id: string) => void;
  onRefreshAddress: (item: DownloadSummary) => void;
  onOpenFile: (item: DownloadSummary) => void;
  onOpenFolder: (item: DownloadSummary) => void;
  onZipPreview: (item: DownloadSummary) => void;
  onTrackSync: (item: DownloadSummary) => void;
  onMoveToQueue: (ids: string[], queueId: string) => void;
  onCopyUrl: (item: DownloadSummary) => void;
  onRemove: (ids: string[], deleteFiles: boolean) => void;
  onOpenAddModal: () => void;
}

export const DownloadTable: React.FC<DownloadTableProps> = ({
  items,
  queues,
  selectedIds,
  inspectedId,
  sortCol,
  sortDir,
  reducedMotion,
  onChangeSort,
  onSelectionChange,
  onInspect,
  onResume,
  onPause,
  onRetry,
  onStartSeeding,
  onStopSeeding,
  onRefreshAddress,
  onOpenFile,
  onOpenFolder,
  onZipPreview,
  onTrackSync,
  onMoveToQueue,
  onCopyUrl,
  onRemove,
  onOpenAddModal,
}) => {
  const { t } = useI18n();
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const [scrollTop, setScrollTop] = useState(0);
  const [viewportHeight, setViewportHeight] = useState(500);
  const lastClickedRef = useRef<string | null>(null);
  const [ctxMenu, setCtxMenu] = useState<{
    x: number;
    y: number;
    item: DownloadSummary;
  } | null>(null);

  const queueMap = useMemo(() => {
    const map = new Map<string, string>();
    for (const q of queues) map.set(q.id, q.name);
    return map;
  }, [queues]);

  useEffect(() => {
    const el = scrollRef.current;
    if (!el) return;
    const ro = new ResizeObserver((entries) => {
      for (const entry of entries) {
        setViewportHeight(entry.contentRect.height);
      }
    });
    ro.observe(el);
    setViewportHeight(el.clientHeight || 500);
    return () => ro.disconnect();
  }, []);

  const itemsRef = useRef(items);
  itemsRef.current = items;
  const selectedIdsRef = useRef(selectedIds);
  selectedIdsRef.current = selectedIds;

  const handleSelect = useCallback(
    (e: React.MouseEvent, id: string) => {
      const curItems = itemsRef.current;
      const curSelected = selectedIdsRef.current;
      if (e.shiftKey && lastClickedRef.current) {
        const startIdx = curItems.findIndex((x) => x.id === lastClickedRef.current);
        const endIdx = curItems.findIndex((x) => x.id === id);
        if (startIdx >= 0 && endIdx >= 0) {
          const [lo, hi] = startIdx < endIdx ? [startIdx, endIdx] : [endIdx, startIdx];
          const next = new Set(e.ctrlKey || e.metaKey ? curSelected : []);
          for (let i = lo; i <= hi; i++) next.add(curItems[i].id);
          onSelectionChange(next);
          return;
        }
      }
      if (e.ctrlKey || e.metaKey) {
        const next = new Set(curSelected);
        if (next.has(id)) next.delete(id);
        else next.add(id);
        onSelectionChange(next);
      } else {
        onSelectionChange(new Set([id]));
      }
      lastClickedRef.current = id;
    },
    [onSelectionChange]
  );

  const handleContextMenu = useCallback(
    (e: React.MouseEvent, item: DownloadSummary) => {
      e.preventDefault();
      if (!selectedIdsRef.current.has(item.id)) {
        onSelectionChange(new Set([item.id]));
        lastClickedRef.current = item.id;
      }
      setCtxMenu({ x: e.clientX, y: e.clientY, item });
    },
    [onSelectionChange]
  );

  // Virtualized slice bounds
  const totalHeight = items.length * ROW_HEIGHT;
  const startIdx = Math.max(0, Math.floor(scrollTop / ROW_HEIGHT) - OVERSCAN);
  const endIdx = Math.min(
    items.length,
    Math.ceil((scrollTop + viewportHeight) / ROW_HEIGHT) + OVERSCAN
  );
  const visibleSlice = items.slice(startIdx, endIdx);

  const headerBtn = (col: SortColumn, label: string, align: "left" | "right" = "right") => {
    const active = sortCol === col;
    return (
      <button
        type="button"
        onClick={() => onChangeSort(col)}
        className={`flex items-center gap-1 text-[11px] font-medium uppercase tracking-[0.02em] transition-colors hover:text-[var(--text-primary)] ${
          align === "right" ? "justify-end" : "justify-start"
        } ${active ? "text-[var(--text-primary)]" : "text-[var(--text-muted)]"}`}
      >
        <span>{label}</span>
        {active &&
          (sortDir === "asc" ? (
            <ArrowUp className="h-3 w-3 text-[var(--accent)]" />
          ) : (
            <ArrowDown className="h-3 w-3 text-[var(--accent)]" />
          ))}
      </button>
    );
  };

  const targetIds = useCallback(
    (fallbackId: string) =>
      selectedIds.size > 0 && selectedIds.has(fallbackId)
        ? Array.from(selectedIds)
        : [fallbackId],
    [selectedIds]
  );

  return (
    <div className="flex min-h-0 flex-1 flex-col overflow-x-auto bg-[var(--surface-main)]">
      <div className="flex min-h-0 min-w-[700px] flex-1 flex-col">
      {/* Column Header */}
      <div className="grid h-[30px] shrink-0 grid-cols-[minmax(220px,1fr)_104px_118px_92px_74px_92px] items-center gap-2 border-b border-[var(--border-subtle)] px-3">
        {headerBtn("filename", t("table.filename"), "left")}
        {headerBtn("size", t("table.size"))}
        {headerBtn("status", t("table.status"))}
        {headerBtn("speed", t("table.speed"))}
        {headerBtn("eta", t("table.eta"))}
        {headerBtn("queue", t("table.queue"))}
      </div>

      {/* Virtualized Rows Viewport */}
      {items.length === 0 ? (
        <div className="flex flex-1 flex-col items-center justify-center p-8 text-center">
          <div className="mb-3 flex h-12 w-12 items-center justify-center rounded-2xl border border-[var(--border-strong)] bg-[var(--surface-card)]">
            <Download className="h-5 w-5 text-[var(--accent)]" strokeWidth={1.5} />
          </div>
          <p className="text-[14px] font-semibold text-[var(--text-primary)]">
            {t("table.emptyTitle")}
          </p>
          <p className="mt-1 max-w-sm text-[12px] text-[var(--text-muted)]">
            {t("table.emptySubtitle")}
          </p>
          <button
            type="button"
            onClick={onOpenAddModal}
            className="mt-4 rounded-lg bg-[var(--accent)] px-3.5 py-1.5 text-[12px] font-medium text-[var(--accent-contrast)] transition-opacity hover:opacity-90"
          >
            {t("toolbar.addUrl")}
          </button>
        </div>
      ) : (
        <div
          ref={scrollRef}
          role="grid"
          aria-rowcount={items.length}
          onScroll={(e) => {
            const quantized = Math.floor(e.currentTarget.scrollTop / ROW_HEIGHT) * ROW_HEIGHT;
            setScrollTop((prev) => (prev === quantized ? prev : quantized));
          }}
          className="zing-table-viewport relative flex-1 overflow-y-auto"
        >
          <div style={{ height: totalHeight, position: "relative" }}>
            {visibleSlice.map((item, offset) => {
              const idx = startIdx + offset;
              return (
                <DownloadRow
                  key={item.id}
                  item={item}
                  queueName={queueMap.get(item.queue_id) ?? item.queue_id}
                  selected={selectedIds.has(item.id)}
                  inspected={inspectedId === item.id}
                  top={idx * ROW_HEIGHT}
                  onSelect={handleSelect}
                  onDoubleClick={onInspect}
                  onContextMenu={handleContextMenu}
                  onPause={onPause}
                  onResume={onResume}
                  onRetry={onRetry}
                  onStopSeeding={onStopSeeding}
                  onOpenFolder={onOpenFolder}
                />
              );
            })}
          </div>
        </div>
      )}
      </div>

      {/* Spring-animated Context Menu */}
      <AnimatePresence>
        {ctxMenu && (
          <ContextMenu
            key={`ctx-menu-${ctxMenu.item.id}`}
            x={ctxMenu.x}
            y={ctxMenu.y}
            item={ctxMenu.item}
            selectedCount={selectedIds.size}
            queues={queues}
            reducedMotion={reducedMotion}
            onClose={() => setCtxMenu(null)}
            onResume={() => onResume(targetIds(ctxMenu.item.id))}
            onPause={() => onPause(targetIds(ctxMenu.item.id))}
            onRetry={() => onRetry(targetIds(ctxMenu.item.id))}
            onStartSeeding={() => onStartSeeding(ctxMenu.item.id)}
            onStopSeeding={() => onStopSeeding(ctxMenu.item.id)}
            onRefreshAddress={() => onRefreshAddress(ctxMenu.item)}
            onOpenFile={() => onOpenFile(ctxMenu.item)}
            onOpenFolder={() => onOpenFolder(ctxMenu.item)}
            onZipPreview={() => onZipPreview(ctxMenu.item)}
            onTrackSync={() => onTrackSync(ctxMenu.item)}
            onMoveToQueue={(qid) => onMoveToQueue(targetIds(ctxMenu.item.id), qid)}
            onInspect={() => onInspect(ctxMenu.item.id)}
            onCopyUrl={() => onCopyUrl(ctxMenu.item)}
            onRemove={(del) => onRemove(targetIds(ctxMenu.item.id), del)}
          />
        )}
      </AnimatePresence>
    </div>
  );
};
