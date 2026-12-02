import React, { useEffect, useState } from "react";
import { motion } from "motion/react";
import {
  Archive,
  ChevronRight,
  Copy,
  ExternalLink,
  FolderOpen,
  Info,
  ListOrdered,
  Pause,
  Play,
  RefreshCw,
  RotateCw,
  Trash2,
} from "lucide-react";
import type { DownloadSummary, QueueConfig } from "@zing/protocol";
import { useI18n } from "../i18n";
import { useZingMotion } from "../lib/motion";

interface ContextMenuProps {
  x: number;
  y: number;
  item: DownloadSummary;
  selectedCount: number;
  queues: QueueConfig[];
  reducedMotion: string;
  onClose: () => void;
  onResume: () => void;
  onPause: () => void;
  onRetry: () => void;
  onStartSeeding: () => void;
  onStopSeeding: () => void;
  onRefreshAddress: () => void;
  onOpenFile: () => void;
  onOpenFolder: () => void;
  onZipPreview: () => void;
  onTrackSync: () => void;
  onMoveToQueue: (queueId: string) => void;
  onInspect: () => void;
  onCopyUrl: () => void;
  onRemove: (deleteFiles: boolean) => void;
}

export const ContextMenu: React.FC<ContextMenuProps> = ({
  x,
  y,
  item,
  selectedCount,
  queues,
  reducedMotion,
  onClose,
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
  onInspect,
  onCopyUrl,
  onRemove,
}) => {
  const { t } = useI18n();
  const { silk, exit, reduced } = useZingMotion(reducedMotion);
  const [showQueueSub, setShowQueueSub] = useState(false);

  useEffect(() => {
    const onKeyDown = (ev: KeyboardEvent) => {
      if (ev.key === "Escape") {
        ev.preventDefault();
        onClose();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [onClose]);

  // Clamp coordinates so menu stays inside viewport
  const menuW = 224;
  const menuH = 360;
  const clampedX =
    typeof window !== "undefined" ? Math.min(x, window.innerWidth - menuW - 10) : x;
  const clampedY =
    typeof window !== "undefined" ? Math.min(y, window.innerHeight - menuH - 10) : y;

  const isActive =
    item.state === "downloading" ||
    item.state === "probing" ||
    item.state === "merging" ||
    item.state === "scanning";
  const isCompleted = item.state === "completed";
  const isError = item.state === "error";
  const isTorrent = item.source_kind === "torrent";
  const isSeeding = isTorrent && isCompleted && (item.torrent?.seeding ?? false);

  const entry = (
    label: string,
    Icon: React.ComponentType<{ className?: string; strokeWidth?: number }>,
    onClick: () => void,
    danger = false,
    disabled = false
  ) => (
    <button
      type="button"
      disabled={disabled}
      onClick={() => {
        if (disabled) return;
        onClick();
        onClose();
      }}
      className={`flex w-full items-center gap-2.5 rounded-md px-2.5 py-1.5 text-left text-[12px] transition-colors ${
        disabled
          ? "cursor-not-allowed opacity-40"
          : danger
          ? "text-[var(--state-error)] hover:bg-[var(--state-error)]/12"
          : "text-[var(--text-primary)] hover:bg-[var(--accent-soft)]"
      }`}
    >
      <Icon className="h-3.5 w-3.5 shrink-0 opacity-80" strokeWidth={1.5} />
      <span className="truncate">{label}</span>
    </button>
  );

  return (
    <>
      <div
        className="fixed inset-0 z-50"
        onClick={onClose}
        onContextMenu={(e) => {
          e.preventDefault();
          onClose();
        }}
      />
      <motion.div
        role="menu"
        initial={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.95 }}
        animate={{ opacity: 1, scale: 1 }}
        exit={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.96, transition: exit }}
        transition={silk}
        style={{ left: Math.max(8, clampedX), top: Math.max(8, clampedY) }}
        className="zing-popover fixed z-50 w-[224px] rounded-xl p-1.5"
      >
        {selectedCount > 1 && (
          <div className="mb-1 border-b border-[var(--border-subtle)] px-2.5 py-1 text-[11px] font-medium text-[var(--text-muted)]">
            {t("table.selectedCount", { count: selectedCount })}
          </div>
        )}

        {!isCompleted && !isActive && entry(t("context.resume"), Play, onResume)}
        {isActive && entry(t("context.pause"), Pause, onPause)}
        {isError && entry(t("context.retry"), RotateCw, onRetry)}
        {isTorrent && isCompleted && isSeeding && entry(t("context.stopSeeding"), Pause, onStopSeeding)}
        {isTorrent && isCompleted && !isSeeding && entry(t("context.startSeeding"), Play, onStartSeeding)}
        {!isTorrent &&
          entry(t("context.refreshAddress"), RefreshCw, onRefreshAddress, false, isCompleted)}

        <div className="my-1 border-t border-[var(--border-subtle)]" />

        {entry(t("context.openFile"), ExternalLink, onOpenFile, false, !isCompleted)}
        {entry(t("context.openFolder"), FolderOpen, onOpenFolder)}
        {!isTorrent && entry(t("context.zipPreview"), Archive, onZipPreview)}
        {!isTorrent && entry(t("context.trackSync"), RefreshCw, onTrackSync)}
        {entry(t("context.properties"), Info, onInspect)}

        {/* Move to Queue submenu */}
        <div
          className="relative"
          onMouseEnter={() => setShowQueueSub(true)}
          onMouseLeave={() => setShowQueueSub(false)}
        >
          <button
            type="button"
            onClick={() => setShowQueueSub((s) => !s)}
            className="flex w-full items-center justify-between rounded-md px-2.5 py-1.5 text-left text-[12px] text-[var(--text-primary)] hover:bg-[var(--accent-soft)]"
          >
            <span className="flex items-center gap-2.5">
              <ListOrdered className="h-3.5 w-3.5 opacity-80" strokeWidth={1.5} />
              <span>{t("context.moveToQueue")}</span>
            </span>
            <ChevronRight className="h-3.5 w-3.5 text-[var(--text-muted)]" />
          </button>

          {showQueueSub && (
            <div
              className={`zing-popover absolute top-0 w-[176px] rounded-xl p-1.5 ${
                clampedX + menuW + 184 > window.innerWidth
                  ? "right-full mr-1"
                  : "left-full ml-1"
              }`}
            >
              {queues.map((q) => (
                <button
                  key={q.id}
                  type="button"
                  onClick={() => {
                    onMoveToQueue(q.id);
                    onClose();
                  }}
                  className={`flex w-full items-center justify-between rounded-md px-2.5 py-1.5 text-left text-[12px] hover:bg-[var(--accent-soft)] ${
                    q.id === item.queue_id
                      ? "font-semibold text-[var(--accent)]"
                      : "text-[var(--text-primary)]"
                  }`}
                >
                  <span className="truncate">{q.name}</span>
                  {q.id === item.queue_id && (
                    <span className="h-1.5 w-1.5 rounded-full bg-[var(--accent)]" />
                  )}
                </button>
              ))}
            </div>
          )}
        </div>

        <div className="my-1 border-t border-[var(--border-subtle)]" />

        {entry(isTorrent ? t("context.copyMagnet") : t("context.copyUrl"), Copy, onCopyUrl)}
        {entry(t("context.remove"), Trash2, () => onRemove(false))}
        {entry(t("context.removeAndDelete"), Trash2, () => onRemove(true), true)}
      </motion.div>
    </>
  );
};
