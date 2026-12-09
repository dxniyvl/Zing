import React, { useEffect, useState } from "react";
import { motion } from "motion/react";
import {
  AlertTriangle,
  ArrowUpCircle,
  CheckCircle2,
  Download,
  ExternalLink,
  FolderOpen,
  Globe,
  Layers,
  X,
} from "lucide-react";
import type { AppUpdateInfo, AppUpdateProgress } from "../lib/ipc";
import type {
  DownloadSummary,
  MediaToolKind,
  MediaToolsStatus,
  PostQueueAction,
  ToolsInstallProgressEvent,
} from "@zing/protocol";
import { formatBytes } from "../lib/format";
import { useI18n, type TranslationKey } from "../i18n";
import { useZingMotion } from "../lib/motion";

export const TOOL_META: Record<MediaToolKind, { label: string; approxMb: number }> = {
  ytdlp: { label: "yt-dlp", approxMb: 23 },
  ffmpeg: { label: "FFmpeg (LGPL)", approxMb: 5 },
  quickjs: { label: "QuickJS", approxMb: 2 },
};

export function getMissingTools(status: MediaToolsStatus | null): MediaToolKind[] {
  if (!status) return [];
  const missing: MediaToolKind[] = [];
  if (!status.ytdlp.installed) missing.push("ytdlp");
  if (!status.ffmpeg.installed) missing.push("ffmpeg");
  if (!status.quickjs.installed) missing.push("quickjs");
  return missing;
}

export const ActionErrorToast: React.FC<{
  message: string;
  reducedMotion: string;
  onDismiss: () => void;
}> = ({ message, reducedMotion, onDismiss }) => {
  const { silk, exit, reduced } = useZingMotion(reducedMotion);

  return (
    <motion.div
      role="alert"
      initial={reduced ? { opacity: 0 } : { opacity: 0, y: 16, scale: 0.96 }}
      animate={{ opacity: 1, y: 0, scale: 1 }}
      exit={reduced ? { opacity: 0 } : { opacity: 0, y: 12, scale: 0.96, transition: exit }}
      transition={silk}
      className="zing-popover fixed bottom-4 start-4 z-50 w-[360px] rounded-2xl border-[var(--state-error)]/40 p-3.5 text-xs"
    >
      <div className="flex items-start justify-between gap-2">
        <div className="flex min-w-0 items-start gap-2.5">
          <AlertTriangle
            className="mt-0.5 h-4 w-4 shrink-0 text-[var(--state-error)]"
            strokeWidth={1.8}
          />
          <div className="min-w-0 break-words text-[12px] text-[var(--text-primary)]">
            {message}
          </div>
        </div>
        <button
          type="button"
          onClick={onDismiss}
          aria-label="Dismiss error"
          className="rounded p-0.5 text-[var(--text-muted)] hover:text-[var(--text-primary)]"
        >
          <X className="h-3.5 w-3.5" />
        </button>
      </div>
    </motion.div>
  );
};

export const DownloadCompleteToast: React.FC<{
  item: DownloadSummary;
  reducedMotion: string;
  onOpenFile: () => void;
  onOpenFolder: () => void;
  onDismiss: () => void;
}> = ({ item, reducedMotion, onOpenFile, onOpenFolder, onDismiss }) => {
  const { t } = useI18n();
  const { silk, exit, reduced } = useZingMotion(reducedMotion);

  return (
    <motion.div
      role="status"
      initial={reduced ? { opacity: 0 } : { opacity: 0, y: 16, scale: 0.96 }}
      animate={{ opacity: 1, y: 0, scale: 1 }}
      exit={reduced ? { opacity: 0 } : { opacity: 0, y: 12, scale: 0.96, transition: exit }}
      transition={silk}
      className="zing-popover fixed bottom-4 end-4 z-50 w-[340px] rounded-2xl p-3.5 text-xs"
    >
      <div className="flex items-start justify-between gap-2">
        <div className="flex items-start gap-2.5">
          <CheckCircle2
            className="mt-0.5 h-4 w-4 shrink-0 text-[var(--state-completed)]"
            strokeWidth={1.8}
          />
          <div className="min-w-0">
            <div className="font-semibold text-[var(--text-primary)]">{t("complete.title")}</div>
            <div className="mt-0.5 truncate text-[12px] text-[var(--text-secondary)]">
              {item.filename}
            </div>
            <div className="font-telemetry mt-0.5 text-[11px] text-[var(--text-muted)]">
              {formatBytes(item.total_bytes ?? item.downloaded_bytes)}
            </div>
          </div>
        </div>
        <button
          type="button"
          onClick={onDismiss}
          className="rounded p-0.5 text-[var(--text-muted)] hover:text-[var(--text-primary)]"
        >
          <X className="h-3.5 w-3.5" />
        </button>
      </div>
      <div className="mt-3 flex items-center justify-end gap-2">
        <button
          type="button"
          onClick={() => {
            onOpenFolder();
            onDismiss();
          }}
          className="flex items-center gap-1 rounded-lg border border-[var(--border-strong)] px-2.5 py-1 text-[11.5px] font-medium text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)]"
        >
          <FolderOpen className="h-3 w-3" />
          {t("complete.openFolder")}
        </button>
        <button
          type="button"
          onClick={() => {
            onOpenFile();
            onDismiss();
          }}
          className="flex items-center gap-1 rounded-lg bg-[var(--accent)] px-3 py-1 text-[11.5px] font-semibold text-[var(--accent-contrast)]"
        >
          <ExternalLink className="h-3 w-3" />
          {t("complete.open")}
        </button>
      </div>
    </motion.div>
  );
};

export function formatPostQueueActionLabel(
  action: PostQueueAction,
  t: (k: TranslationKey) => string
): string {
  switch (action.action) {
    case "none":
      return t("scheduler.actionNone");
    case "exit_app":
      return t("scheduler.actionExit");
    case "sleep":
      return t("scheduler.actionSleep");
    case "hibernate":
      return t("scheduler.actionHibernate");
    case "shutdown":
      return t("scheduler.actionShutdown");
    case "disable_network_adapter":
      return t("scheduler.actionDisableNetwork");
    default:
      return String((action as { action: string }).action).replace(/_/g, " ");
  }
}

export const PostActionBanner: React.FC<{
  queueId: string;
  action: PostQueueAction;
  graceSecs: number;
  onCancel: () => void;
}> = ({ queueId, action, graceSecs, onCancel }) => {
  const { t } = useI18n();
  const [remaining, setRemaining] = useState(graceSecs);

  useEffect(() => {
    setRemaining(graceSecs);
    const id = window.setInterval(() => {
      setRemaining((r) => Math.max(0, r - 1));
    }, 1000);
    return () => window.clearInterval(id);
  }, [queueId, graceSecs]);

  return (
    <div
      role="alert"
      className="flex items-center justify-between gap-3 border-b border-[var(--state-warning)]/40 bg-[var(--state-warning)]/15 px-4 py-2 text-[12px] text-[var(--text-primary)]"
    >
      <div className="flex items-center gap-2">
        <AlertTriangle className="h-4 w-4 text-[var(--state-warning)]" />
        <span className="font-medium">
          {t("postAction.pending", {
            queue: queueId,
            action: formatPostQueueActionLabel(action, t),
            secs: remaining,
          })}
        </span>
      </div>
      <button
        type="button"
        onClick={onCancel}
        className="rounded-md bg-[var(--state-warning)] px-3 py-1 text-[11.5px] font-semibold text-black"
      >
        {t("postAction.cancel")}
      </button>
    </div>
  );
};

export const MissingToolsBanner: React.FC<{
  status: MediaToolsStatus;
  installing: boolean;
  progress: ToolsInstallProgressEvent | null;
  error: string | null;
  onInstallMissing: (tools: MediaToolKind[]) => void;
  onCancel: () => void;
  onDismiss: () => void;
}> = ({ status, installing, progress, error, onInstallMissing, onCancel, onDismiss }) => {
  const { t } = useI18n();
  const missing = getMissingTools(status);
  if (missing.length === 0 && !installing && !error) return null;

  const missingNames = missing.map((k) => TOOL_META[k].label).join(", ");
  const approxMb = missing.reduce((sum, k) => sum + TOOL_META[k].approxMb, 0);

  const stageLabel = (stage: ToolsInstallProgressEvent["stage"]): string => {
    switch (stage) {
      case "resolving":
        return t("tools.stageResolving");
      case "downloading":
        return t("tools.stageDownloading");
      case "verifying":
        return t("tools.stageVerifying");
      case "extracting":
        return t("tools.stageExtracting");
      case "completed":
        return t("tools.stageCompleted");
      case "error":
        return t("tools.stageError");
    }
  };

  const ratio =
    progress && progress.total_bytes && progress.total_bytes > 0
      ? Math.max(0, Math.min(1, progress.downloaded_bytes / progress.total_bytes))
      : null;

  return (
    <div
      role="region"
      aria-label={t("tools.title")}
      className="flex flex-col gap-1.5 border-b border-[var(--border-subtle)] bg-[var(--surface-elevated)] px-4 py-2 text-[12px] text-[var(--text-primary)]"
    >
      <div className="flex items-center justify-between gap-3">
        <div className="flex min-w-0 items-center gap-2">
          <Download className="h-3.5 w-3.5 shrink-0 text-[var(--accent)]" strokeWidth={1.8} />
          {installing && progress ? (
            <div className="flex min-w-0 items-center gap-2">
              <span className="font-medium text-[var(--text-primary)]">
                {TOOL_META[progress.tool].label}
              </span>
              <span className="text-[var(--text-secondary)]">{stageLabel(progress.stage)}</span>
              {progress.stage === "downloading" && (
                <span className="font-telemetry text-[11px] text-[var(--text-muted)]">
                  {progress.total_bytes
                    ? `${formatBytes(progress.downloaded_bytes)} / ${formatBytes(progress.total_bytes)} (${(
                        (ratio ?? 0) * 100
                      ).toFixed(1)}%)`
                    : formatBytes(progress.downloaded_bytes)}
                </span>
              )}
            </div>
          ) : error ? (
            <span className="truncate text-[var(--state-error)]">{error}</span>
          ) : (
            <span className="truncate text-[var(--text-secondary)]">
              {t("tools.bannerPrompt", { tools: missingNames, size: approxMb })}
            </span>
          )}
        </div>

        <div className="flex shrink-0 items-center gap-2">
          {installing ? (
            <button
              type="button"
              onClick={onCancel}
              className="rounded-md border border-[var(--border-strong)] px-2.5 py-1 text-[11.5px] font-medium text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)]"
            >
              {t("common.cancel")}
            </button>
          ) : (
            <>
              <button
                type="button"
                onClick={onDismiss}
                className="rounded-md px-2 py-1 text-[11.5px] text-[var(--text-secondary)] hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)]"
              >
                {t("tools.later")}
              </button>
              {missing.length > 0 && (
                <button
                  type="button"
                  onClick={() => onInstallMissing(missing)}
                  className="rounded-md bg-[var(--accent)] px-3 py-1 text-[11.5px] font-semibold text-[var(--accent-contrast)] hover:opacity-90"
                >
                  {t("tools.installMissing")}
                </button>
              )}
            </>
          )}
        </div>
      </div>

      {installing && (
        <div className="relative h-[3px] w-full overflow-hidden rounded-full bg-[var(--border-subtle)]">
          {ratio !== null && progress?.stage === "downloading" ? (
            <div
              className="h-full w-full origin-left rtl:origin-right rounded-full bg-[var(--accent)] transition-transform duration-100"
              style={{ transform: `scaleX(${ratio})`, willChange: "transform" }}
            />
          ) : (
            <div
              className="zing-indeterminate-bar h-full w-full rounded-full"
              style={{ backgroundColor: "var(--state-stage)" }}
            />
          )}
        </div>
      )}
    </div>
  );
};

export const UpdateAvailableBanner: React.FC<{
  update: AppUpdateInfo;
  installing: boolean;
  progress: AppUpdateProgress | null;
  error: string | null;
  onInstall: () => void;
  onOpenRelease: () => void;
  onDismiss: () => void;
}> = ({ update, installing, progress, error, onInstall, onOpenRelease, onDismiss }) => {
  const { t } = useI18n();

  const ratio =
    progress && progress.total_bytes && progress.total_bytes > 0
      ? Math.max(0, Math.min(1, progress.downloaded_bytes / progress.total_bytes))
      : null;

  const stageText = (): string => {
    switch (progress?.stage) {
      case "verifying":
        return t("update.verifying");
      case "opening":
        return t("update.opening");
      case "launching":
        return t("update.launching");
      default:
        return t("update.downloading", { latest: update.latest_version });
    }
  };

  return (
    <div
      role="region"
      aria-label={t("about.updates")}
      className="flex flex-col gap-1.5 border-b border-[var(--border-subtle)] bg-[var(--surface-elevated)] px-4 py-2 text-[12px] text-[var(--text-primary)]"
    >
      <div className="flex items-center justify-between gap-3">
        <div className="flex min-w-0 items-center gap-2">
          <ArrowUpCircle className="h-3.5 w-3.5 shrink-0 text-[var(--accent)]" strokeWidth={1.8} />
          {installing ? (
            <div className="flex min-w-0 items-center gap-2">
              <span className="font-medium text-[var(--text-primary)]">{stageText()}</span>
              {progress?.stage === "downloading" && (
                <span className="font-telemetry text-[11px] text-[var(--text-muted)]">
                  {progress.total_bytes
                    ? `${formatBytes(progress.downloaded_bytes)} / ${formatBytes(progress.total_bytes)} (${(
                        (ratio ?? 0) * 100
                      ).toFixed(1)}%)`
                    : formatBytes(progress.downloaded_bytes)}
                </span>
              )}
            </div>
          ) : error ? (
            <span className="truncate text-[var(--state-error)]" title={error}>
              {error}
            </span>
          ) : (
            <span className="truncate text-[var(--text-secondary)]">
              {t("update.bannerPrompt", {
                latest: update.latest_version,
                current: update.current_version,
              })}
            </span>
          )}
        </div>

        {!installing && (
          <div className="flex shrink-0 items-center gap-2">
            <button
              type="button"
              onClick={onDismiss}
              className="rounded-md px-2 py-1 text-[11.5px] text-[var(--text-secondary)] hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)]"
            >
              {t("update.later")}
            </button>
            {error ? (
              <>
                <button
                  type="button"
                  onClick={onOpenRelease}
                  className="inline-flex items-center gap-1 rounded-md border border-[var(--border-strong)] px-2.5 py-1 text-[11.5px] text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)]"
                >
                  <span>{t("update.openReleasePage")}</span>
                  <ExternalLink className="h-3 w-3 text-[var(--text-muted)]" />
                </button>
                <button
                  type="button"
                  onClick={onInstall}
                  className="rounded-md bg-[var(--accent)] px-3 py-1 text-[11.5px] font-semibold text-[var(--accent-contrast)] hover:opacity-90"
                >
                  {t("context.retry")}
                </button>
              </>
            ) : (
              <>
                <button
                  type="button"
                  onClick={onOpenRelease}
                  className="inline-flex items-center gap-1 rounded-md border border-[var(--border-strong)] px-2.5 py-1 text-[11.5px] text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)]"
                >
                  <span>{t("update.releaseNotes")}</span>
                  <ExternalLink className="h-3 w-3 text-[var(--text-muted)]" />
                </button>
                <button
                  type="button"
                  onClick={onInstall}
                  className="rounded-md bg-[var(--accent)] px-3 py-1 text-[11.5px] font-semibold text-[var(--accent-contrast)] hover:opacity-90"
                >
                  {update.is_portable
                    ? t("update.download")
                    : update.can_auto_install
                    ? t("update.updateNow")
                    : t("update.download")}
                </button>
              </>
            )}
          </div>
        )}
      </div>

      {installing && (
        <div className="relative h-[3px] w-full overflow-hidden rounded-full bg-[var(--border-subtle)]">
          {ratio !== null && progress?.stage === "downloading" ? (
            <div
              className="h-full w-full origin-left rtl:origin-right rounded-full bg-[var(--accent)] transition-transform duration-100"
              style={{ transform: `scaleX(${ratio})`, willChange: "transform" }}
            />
          ) : (
            <div
              className="zing-indeterminate-bar h-full w-full rounded-full"
              style={{ backgroundColor: "var(--state-stage)" }}
            />
          )}
        </div>
      )}
    </div>
  );
};

export const GrabberEmptyView: React.FC<{ onOpenBatch: () => void }> = ({ onOpenBatch }) => {
  const { t } = useI18n();
  return (
    <div className="flex flex-1 flex-col items-center justify-center bg-[var(--surface-main)] p-8 text-center">
      <div className="mb-3 flex h-12 w-12 items-center justify-center rounded-2xl border border-[var(--border-strong)] bg-[var(--surface-card)]">
        <Globe className="h-5 w-5 text-[var(--accent)]" strokeWidth={1.5} />
      </div>
      <h3 className="text-[15px] font-semibold text-[var(--text-primary)]">{t("grabber.title")}</h3>
      <p className="mt-1.5 max-w-md text-[12px] leading-relaxed text-[var(--text-secondary)]">
        {t("grabber.subtitle")}
      </p>
      <button
        type="button"
        onClick={onOpenBatch}
        className="mt-4 flex items-center gap-1.5 rounded-lg bg-[var(--accent)] px-4 py-2 text-[12px] font-semibold text-[var(--accent-contrast)] hover:opacity-90"
      >
        <Layers className="h-3.5 w-3.5" />
        <span>{t("grabber.openBatch")}</span>
      </button>
    </div>
  );
};
