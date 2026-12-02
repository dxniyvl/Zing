import React, { useEffect, useMemo, useState } from "react";
import { motion } from "motion/react";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import {
  AlertTriangle,
  Clock,
  FolderOpen,
  HardDrive,
  Loader2,
  Lock,
  Magnet,
  Play,
  RotateCw,
  Search,
  Shield,
  X,
} from "lucide-react";
import type {
  AddDownloadParams,
  QueueConfig,
  SeedingMode,
  SeedingPolicy,
  TorrentPreview,
  TorrentSettings,
} from "@zing/protocol";
import { formatBytes, formatInfoHashShort } from "../lib/format";
import { api, isTauriRuntime } from "../lib/ipc";
import { useI18n } from "../i18n";
import { useZingMotion } from "../lib/motion";

export interface TorrentPromptRequest {
  input?: string | null;
  torrent_base64?: string | null;
  filename?: string | null;
  ephemeral_session?: boolean;
}

interface TorrentPreviewModalProps {
  target: TorrentPromptRequest;
  defaultSaveDir: string;
  defaultTorrentSettings: TorrentSettings;
  queues: QueueConfig[];
  reducedMotion: string;
  onClose: () => void;
  onSubmitted: (params: AddDownloadParams) => Promise<void>;
}

export const TorrentPreviewModal: React.FC<TorrentPreviewModalProps> = ({
  target,
  defaultSaveDir,
  defaultTorrentSettings,
  queues,
  reducedMotion,
  onClose,
  onSubmitted,
}) => {
  const { t } = useI18n();
  const { silk, exit, reduced } = useZingMotion(reducedMotion);

  const [loading, setLoading] = useState(true);
  const [preview, setPreview] = useState<TorrentPreview | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [retryToken, setRetryToken] = useState(0);

  const [filter, setFilter] = useState("");
  const [selected, setSelected] = useState<Set<number>>(new Set());
  const [saveDir, setSaveDir] = useState(defaultSaveDir);
  const [queueId, setQueueId] = useState(queues[0]?.id ?? "main");
  const [seedingMode, setSeedingMode] = useState<SeedingMode>(
    defaultTorrentSettings.default_seeding_policy.mode
  );
  const [ratioInput, setRatioInput] = useState(
    (defaultTorrentSettings.default_seeding_policy.ratio_limit_percent / 100).toFixed(1)
  );
  const [timeSecsInput, setTimeSecsInput] = useState(
    String(defaultTorrentSettings.default_seeding_policy.time_limit_secs)
  );
  const [sequential, setSequential] = useState(defaultTorrentSettings.sequential_default);
  const [submitting, setSubmitting] = useState(false);

  useEffect(() => {
    let active = true;
    setLoading(true);
    setError(null);
    setPreview(null);
    api
      .previewTorrent({
        input: target.input ?? null,
        torrent_base64: target.torrent_base64 ?? null,
      })
      .then((res) => {
        if (!active) return;
        setPreview(res);
        setSelected(new Set(res.files.map((f) => f.index)));
      })
      .catch((err) => {
        if (!active) return;
        setError(
          typeof err === "object" && err && "message" in err
            ? String((err as { message: string }).message)
            : String(err)
        );
      })
      .finally(() => {
        if (active) setLoading(false);
      });
    return () => {
      active = false;
    };
  }, [target.input, target.torrent_base64, retryToken]);

  const filteredFiles = useMemo(() => {
    if (!preview) return [];
    const q = filter.trim().toLowerCase();
    return preview.files.filter((f) => !q || f.path.toLowerCase().includes(q));
  }, [preview, filter]);

  const selectedBytes = useMemo(() => {
    if (!preview) return 0;
    let total = 0;
    for (const f of preview.files) {
      if (selected.has(f.index)) total += f.size_bytes;
    }
    return total;
  }, [preview, selected]);

  const diskOverflow =
    preview?.disk_free_bytes != null && selectedBytes > preview.disk_free_bytes;

  const toggleFile = (idx: number) => {
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(idx)) next.delete(idx);
      else next.add(idx);
      return next;
    });
  };

  const selectAllVisible = () => {
    setSelected((prev) => {
      const next = new Set(prev);
      for (const f of filteredFiles) next.add(f.index);
      return next;
    });
  };

  const browseFolder = async () => {
    if (!isTauriRuntime()) return;
    const picked = await openDialog({
      directory: true,
      multiple: false,
      defaultPath: saveDir || undefined,
    });
    if (typeof picked === "string" && picked.trim()) {
      setSaveDir(picked);
    }
  };

  const buildSeedingPolicy = (): SeedingPolicy => {
    const parsedRatio = Number(ratioInput);
    const ratioPct =
      Number.isFinite(parsedRatio) && parsedRatio > 0
        ? Math.max(10, Math.min(10000, Math.round(parsedRatio * 100)))
        : 100;
    const parsedSecs = Number(timeSecsInput);
    const timeSecs =
      Number.isFinite(parsedSecs) && parsedSecs >= 0 ? Math.round(parsedSecs) : 3600;
    return {
      mode: seedingMode,
      ratio_limit_percent: ratioPct,
      time_limit_secs: timeSecs,
    };
  };

  const handleSubmit = async (startMode: "now" | "queue") => {
    if (!preview || selected.size === 0 || submitting) return;
    setSubmitting(true);
    setError(null);
    try {
      const selectedIndices = preview.files
        .filter((f) => selected.has(f.index))
        .map((f) => f.index);
      const effectiveUrl =
        target.input?.trim() ||
        (preview.info_hash
          ? `magnet:?xt=urn:btih:${preview.info_hash}`
          : `torrent://local/${target.filename || preview.name || "download.torrent"}`);
      const params: AddDownloadParams = {
        url: effectiveUrl,
        save_dir_override:
          saveDir.trim() && saveDir.trim() !== defaultSaveDir.trim() ? saveDir.trim() : null,
        queue_id: queueId,
        start_mode: startMode,
        ephemeral_session: Boolean(target.ephemeral_session),
        torrent_selection: {
          info_hash: preview.info_hash,
          selected_file_indices: selectedIndices,
          torrent_base64: target.torrent_base64 ?? null,
          seeding_policy: buildSeedingPolicy(),
          sequential,
          preview_token: preview.preview_token,
        },
      };
      await onSubmitted(params);
      onClose();
    } catch (err) {
      setError(
        typeof err === "object" && err && "message" in err
          ? String((err as { message: string }).message)
          : String(err)
      );
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/45 p-4">
      <motion.div
        role="dialog"
        aria-modal="true"
        aria-label={t("torrent.previewTitle")}
        initial={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.96, y: 8 }}
        animate={{ opacity: 1, scale: 1, y: 0 }}
        exit={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.97, y: 6, transition: exit }}
        transition={silk}
        className="flex max-h-[86vh] w-full max-w-[740px] flex-col overflow-hidden rounded-2xl border border-[var(--border-strong)] bg-[var(--surface-elevated)] shadow-2xl"
      >
        {/* Header */}
        <div className="flex items-center justify-between gap-2 border-b border-[var(--border-subtle)] px-5 py-3.5">
          <div className="flex min-w-0 items-center gap-2">
            <Magnet className="h-4 w-4 shrink-0 text-[var(--accent)]" strokeWidth={1.6} />
            <h2
              title={preview?.name ?? target.filename ?? t("torrent.previewTitle")}
              className="truncate text-[15px] font-semibold tracking-[-0.015em] text-[var(--text-primary)]"
            >
              {preview?.name ?? target.filename ?? t("torrent.previewTitle")}
            </h2>
            {preview?.info_hash && (
              <span
                title={preview.info_hash}
                className="font-telemetry shrink-0 rounded bg-[var(--accent-soft)] px-1.5 py-0.5 text-[10.5px] font-medium text-[var(--accent)]"
              >
                {formatInfoHashShort(preview.info_hash)}
              </span>
            )}
            {preview?.private_torrent && (
              <span className="inline-flex shrink-0 items-center gap-1 rounded bg-[var(--state-warning)]/15 px-1.5 py-0.5 text-[10px] font-semibold text-[var(--state-warning)]">
                <Lock className="h-2.5 w-2.5" />
                {t("torrent.privateBadge")}
              </span>
            )}
            {target.ephemeral_session && (
              <span className="inline-flex shrink-0 items-center gap-1 rounded bg-[var(--border-subtle)] px-1.5 py-0.5 text-[10px] font-semibold text-[var(--text-secondary)]">
                <Shield className="h-2.5 w-2.5" />
                {t("torrent.incognitoBadge")}
              </span>
            )}
          </div>
          <button
            type="button"
            onClick={onClose}
            aria-label={t("common.close")}
            className="rounded-md p-1 text-[var(--text-muted)] hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)]"
          >
            <X className="h-4 w-4" strokeWidth={1.5} />
          </button>
        </div>

        {/* Summary & filter bar */}
        {preview && (
          <div className="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--border-subtle)] px-5 py-2.5 text-[12px]">
            <div className="flex flex-wrap items-center gap-2">
              <span className="font-telemetry rounded-full bg-[var(--accent-soft)] px-2.5 py-0.5 text-[11px] font-medium text-[var(--text-primary)]">
                {t("torrent.selectedSummary", {
                  selected: formatBytes(selectedBytes),
                  total: formatBytes(preview.total_bytes),
                  count: selected.size,
                })}
              </span>
              {preview.disk_free_bytes != null && (
                <span
                  className={`font-telemetry inline-flex items-center gap-1 text-[11px] ${
                    diskOverflow ? "font-semibold text-[var(--state-error)]" : "text-[var(--text-muted)]"
                  }`}
                >
                  <HardDrive className="h-3 w-3" />
                  {t("addModal.freeSpace", { size: formatBytes(preview.disk_free_bytes) })}
                </span>
              )}
            </div>
            <div className="flex items-center gap-2">
              <div className="relative">
                <Search className="pointer-events-none absolute left-2 top-1.5 h-3.5 w-3.5 text-[var(--text-muted)]" />
                <input
                  type="text"
                  value={filter}
                  onChange={(e) => setFilter(e.target.value)}
                  placeholder={t("torrent.filterPlaceholder")}
                  className="h-[26px] rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] pl-7 pr-2 text-[11.5px] text-[var(--text-primary)]"
                />
              </div>
              <button
                type="button"
                onClick={selectAllVisible}
                className="text-[11.5px] font-medium text-[var(--accent)] hover:underline"
              >
                {t("zip.selectAll")}
              </button>
              <button
                type="button"
                onClick={() => setSelected(new Set())}
                className="text-[11.5px] text-[var(--text-muted)] hover:text-[var(--text-primary)]"
              >
                {t("zip.selectNone")}
              </button>
            </div>
          </div>
        )}

        {/* Alerts + File table */}
        <div className="min-h-[210px] flex-1 overflow-y-auto px-5 py-2.5 text-[12px]">
          {loading ? (
            <div className="flex h-48 items-center justify-center gap-2 text-[var(--text-secondary)]">
              <Loader2 className="h-4 w-4 animate-spin text-[var(--accent)]" />
              <span>{t("torrent.resolving")}</span>
            </div>
          ) : error && !preview ? (
            <div className="my-4 space-y-2.5 rounded-xl border border-[var(--state-error)]/40 bg-[var(--state-error)]/10 p-3.5 text-[var(--state-error)]">
              <div className="flex items-start gap-2">
                <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
                <span className="break-words">{error}</span>
              </div>
              <button
                type="button"
                onClick={() => setRetryToken((n) => n + 1)}
                className="inline-flex items-center gap-1.5 rounded-md border border-[var(--border-strong)] bg-[var(--surface-card)] px-2.5 py-1 text-[11.5px] font-medium text-[var(--text-primary)] hover:bg-[var(--accent-soft)]"
              >
                <RotateCw className="h-3 w-3" />
                <span>{t("torrent.retryMetadata")}</span>
              </button>
            </div>
          ) : preview ? (
            <div className="space-y-2">
              {preview.duplicate_of_id && (
                <div className="flex items-center gap-2 rounded-lg border border-[var(--state-warning)]/40 bg-[var(--state-warning)]/10 px-3 py-1.5 text-[11.5px] text-[var(--state-warning)]">
                  <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
                  <span>{t("torrent.duplicateWarning")}</span>
                </div>
              )}
              {diskOverflow && preview.disk_free_bytes != null && (
                <div className="flex items-center gap-2 rounded-lg border border-[var(--state-error)]/40 bg-[var(--state-error)]/10 px-3 py-1.5 text-[11.5px] text-[var(--state-error)]">
                  <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
                  <span>
                    {t("torrent.diskSpaceWarning", {
                      selected: formatBytes(selectedBytes),
                      free: formatBytes(preview.disk_free_bytes),
                    })}
                  </span>
                </div>
              )}
              {error && (
                <div className="rounded-lg border border-[var(--state-error)]/40 bg-[var(--state-error)]/10 px-3 py-1.5 text-[11.5px] text-[var(--state-error)]">
                  {error}
                </div>
              )}
              <table className="w-full border-collapse">
                <thead>
                  <tr className="border-b border-[var(--border-subtle)] text-left text-[11px] uppercase text-[var(--text-muted)]">
                    <th className="w-7 py-1.5" />
                    <th className="py-1.5">{t("zip.name")}</th>
                    <th className="py-1.5 text-right">{t("table.size")}</th>
                  </tr>
                </thead>
                <tbody>
                  {filteredFiles.map((f) => {
                    const checked = selected.has(f.index);
                    return (
                      <tr
                        key={f.index}
                        onClick={() => toggleFile(f.index)}
                        className={`cursor-pointer border-b border-[var(--border-subtle)]/60 hover:bg-[var(--surface-row-hover)] ${
                          checked ? "bg-[var(--accent-soft)]/35" : ""
                        }`}
                      >
                        <td className="py-1.5 pr-1">
                          <input
                            type="checkbox"
                            checked={checked}
                            onChange={() => toggleFile(f.index)}
                            onClick={(e) => e.stopPropagation()}
                            className="h-3.5 w-3.5 accent-[var(--accent)]"
                          />
                        </td>
                        <td className="max-w-[460px] truncate py-1.5 pr-3 text-[var(--text-primary)]">
                          {f.path}
                        </td>
                        <td className="font-telemetry py-1.5 text-right text-[var(--text-secondary)]">
                          {formatBytes(f.size_bytes)}
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          ) : null}
        </div>

        {/* Options & Footer */}
        <div className="space-y-3 border-t border-[var(--border-subtle)] bg-[var(--surface-card)]/40 px-5 py-3 text-[12px]">
          <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-12">
            <div className="sm:col-span-5">
              <label className="mb-1 block text-[11px] font-medium text-[var(--text-secondary)]">
                {t("addModal.saveDir")}
              </label>
              <div className="flex items-center gap-1.5">
                <input
                  type="text"
                  value={saveDir}
                  onChange={(e) => setSaveDir(e.target.value)}
                  className="font-telemetry min-w-0 flex-1 rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[11.5px] text-[var(--text-primary)]"
                />
                <button
                  type="button"
                  onClick={browseFolder}
                  title={t("addModal.browse")}
                  className="rounded-lg border border-[var(--border-strong)] bg-[var(--surface-card)] p-1.5 text-[var(--text-secondary)] hover:bg-[var(--accent-soft)] hover:text-[var(--text-primary)]"
                >
                  <FolderOpen className="h-3.5 w-3.5" strokeWidth={1.5} />
                </button>
              </div>
            </div>

            <div className="sm:col-span-3">
              <label className="mb-1 block text-[11px] font-medium text-[var(--text-secondary)]">
                {t("addModal.queue")}
              </label>
              <select
                value={queueId}
                onChange={(e) => setQueueId(e.target.value)}
                className="w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[12px] text-[var(--text-primary)]"
              >
                {queues.map((q) => (
                  <option key={q.id} value={q.id}>
                    {q.name}
                  </option>
                ))}
              </select>
            </div>

            <div className="sm:col-span-4">
              <label className="mb-1 block text-[11px] font-medium text-[var(--text-secondary)]">
                {t("torrent.seedingPolicy")}
              </label>
              <div className="flex items-center gap-1.5">
                <select
                  value={seedingMode}
                  onChange={(e) => setSeedingMode(e.target.value as SeedingMode)}
                  className="min-w-0 flex-1 rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-2 py-1.5 text-[11.5px] text-[var(--text-primary)]"
                >
                  <option value="seed_until_ratio">{t("torrent.seedingUntilRatio")}</option>
                  <option value="stop_at_100">{t("torrent.seedingStopAt100")}</option>
                  <option value="seed_until_time">{t("torrent.seedingUntilTime")}</option>
                  <option value="unlimited">{t("torrent.seedingUnlimited")}</option>
                </select>
                {seedingMode === "seed_until_ratio" && (
                  <input
                    type="number"
                    step="0.1"
                    min="0.1"
                    max="100"
                    value={ratioInput}
                    onChange={(e) => setRatioInput(e.target.value)}
                    aria-label={t("torrent.ratioLimit")}
                    className="font-telemetry w-[60px] rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-2 py-1.5 text-right text-[11.5px] text-[var(--text-primary)]"
                  />
                )}
                {seedingMode === "seed_until_time" && (
                  <input
                    type="number"
                    min="60"
                    step="60"
                    value={timeSecsInput}
                    onChange={(e) => setTimeSecsInput(e.target.value)}
                    aria-label={t("torrent.timeLimitSecs")}
                    className="font-telemetry w-[72px] rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-2 py-1.5 text-right text-[11.5px] text-[var(--text-primary)]"
                  />
                )}
              </div>
            </div>
          </div>

          <div className="flex flex-wrap items-center justify-between gap-2 pt-0.5">
            <label className="flex cursor-pointer items-center gap-2 text-[11.5px] text-[var(--text-secondary)]">
              <input
                type="checkbox"
                checked={sequential}
                onChange={(e) => setSequential(e.target.checked)}
                className="h-3.5 w-3.5 accent-[var(--accent)]"
              />
              <span>{t("torrent.sequential")}</span>
            </label>

            <div className="flex items-center gap-2">
              <button
                type="button"
                onClick={onClose}
                className="rounded-lg px-3 py-1.5 text-[12px] font-medium text-[var(--text-secondary)] hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)]"
              >
                {t("addModal.cancel")}
              </button>
              <button
                type="button"
                disabled={loading || !preview || selected.size === 0 || submitting}
                onClick={() => handleSubmit("queue")}
                className="flex items-center gap-1.5 rounded-lg border border-[var(--border-strong)] bg-[var(--surface-card)] px-3.5 py-1.5 text-[12px] font-medium text-[var(--text-primary)] hover:bg-[var(--accent-soft)] disabled:opacity-45"
              >
                <Clock className="h-3.5 w-3.5" strokeWidth={1.5} />
                <span>{t("addModal.downloadLater")}</span>
              </button>
              <button
                type="button"
                disabled={loading || !preview || selected.size === 0 || submitting}
                onClick={() => handleSubmit("now")}
                className="flex items-center gap-1.5 rounded-lg bg-[var(--accent)] px-4 py-1.5 text-[12px] font-semibold text-[var(--accent-contrast)] hover:opacity-90 disabled:opacity-45"
              >
                <Play className="h-3.5 w-3.5" strokeWidth={1.8} />
                <span>{t("addModal.startDownload")}</span>
              </button>
            </div>
          </div>
        </div>
      </motion.div>
    </div>
  );
};
