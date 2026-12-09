import React, { useEffect, useMemo, useState } from "react";
import { motion } from "motion/react";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import {
  AlertTriangle,
  CheckSquare,
  Download,
  FolderOpen,
  Loader2,
  Lock,
  Magnet,
  RefreshCw,
  Search,
  Square,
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
import {
  clampRatioLimitOnBlur,
  clampTimeLimitOnBlur,
  formatRatioPercentDraft,
  parseRatioLimitDraft,
  parseTimeLimitDraft,
} from "../lib/numericDraft";
import { api, isTauriRuntime } from "../lib/ipc";
import { useI18n } from "../i18n";
import { useZingMotion } from "../lib/motion";
import { ZingSelect } from "./ZingSelect";

export interface TorrentPromptRequest {
  input?: string;
  torrent_base64?: string;
  filename?: string;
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

  const [retryNonce, setRetryNonce] = useState(0);
  const [loading, setLoading] = useState(true);
  const [preview, setPreview] = useState<TorrentPreview | null>(null);
  const [error, setError] = useState<string | null>(null);

  const [filter, setFilter] = useState("");
  const [selectedIndices, setSelectedIndices] = useState<Set<number>>(new Set());
  const [saveDir, setSaveDir] = useState(defaultSaveDir);
  const [queueId, setQueueId] = useState(() => queues[0]?.id ?? "main");
  const [seedingPolicy, setSeedingPolicy] = useState<SeedingPolicy>(() => ({
    ...defaultTorrentSettings.default_seeding_policy,
  }));
  const [ratioLimitInput, setRatioLimitInput] = useState<string>(() =>
    formatRatioPercentDraft(defaultTorrentSettings.default_seeding_policy.ratio_limit_percent)
  );
  const [timeLimitInput, setTimeLimitInput] = useState<string>(() =>
    String(defaultTorrentSettings.default_seeding_policy.time_limit_secs)
  );
  const sequential = defaultTorrentSettings.sequential_default;
  const [submitting, setSubmitting] = useState(false);

  useEffect(() => {
    let active = true;
    setLoading(true);
    setError(null);

    api
      .previewTorrent({
        input: target.input ?? null,
        torrent_base64: target.torrent_base64 ?? null,
        ephemeral_session: Boolean(target.ephemeral_session),
      })
      .then((res) => {
        if (!active) return;
        setPreview(res);
        const initial = new Set<number>();
        for (const f of res.files) {
          if (f.selected) initial.add(f.index);
        }
        if (initial.size === 0) {
          for (const f of res.files) initial.add(f.index);
        }
        setSelectedIndices(initial);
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
  }, [target.input, target.torrent_base64, retryNonce]);

  const filteredFiles = useMemo(() => {
    if (!preview) return [];
    const q = filter.trim().toLowerCase();
    return preview.files.filter((f) => !q || f.path.toLowerCase().includes(q));
  }, [preview, filter]);

  const selectedBytes = useMemo(() => {
    if (!preview) return 0;
    let sum = 0;
    for (const f of preview.files) {
      if (selectedIndices.has(f.index)) sum += f.size_bytes;
    }
    return sum;
  }, [preview, selectedIndices]);

  const toggleFile = (index: number) => {
    setSelectedIndices((prev) => {
      const next = new Set(prev);
      if (next.has(index)) next.delete(index);
      else next.add(index);
      return next;
    });
  };

  const selectAllVisible = () => {
    setSelectedIndices((prev) => {
      const next = new Set(prev);
      for (const f of filteredFiles) next.add(f.index);
      return next;
    });
  };

  const selectNoneVisible = () => {
    setSelectedIndices((prev) => {
      const next = new Set(prev);
      for (const f of filteredFiles) next.delete(f.index);
      return next;
    });
  };

  const browseSaveDir = async () => {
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

  const handleSubmit = async (startMode: "now" | "queue") => {
    if (!preview || submitting) return;
    if (selectedIndices.size === 0) {
      setError(t("torrent.applySelectionError"));
      return;
    }
    setSubmitting(true);
    setError(null);
    try {
      const indices = Array.from(selectedIndices).sort((a, b) => a - b);
      await onSubmitted({
        url: target.input ?? `torrent://local/${preview.info_hash}`,
        filename_override: preview.name || target.filename || null,
        save_dir_override: saveDir.trim() || null,
        queue_id: queueId,
        start_mode: startMode,
        ephemeral_session: Boolean(target.ephemeral_session),
        torrent_selection: {
          info_hash: preview.info_hash,
          selected_file_indices: indices,
          torrent_base64: target.torrent_base64 ?? null,
          seeding_policy: seedingPolicy,
          sequential,
          preview_token: preview.preview_token,
        },
      });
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

  const diskOverflow =
    preview?.disk_free_bytes != null && selectedBytes > preview.disk_free_bytes;

  return (
    <div className="zing-modal-overlay fixed inset-0 z-50 flex items-center justify-center p-4">
      <motion.div
        role="dialog"
        aria-modal="true"
        aria-label={t("torrent.previewTitle")}
        initial={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.96, y: 10 }}
        animate={{ opacity: 1, scale: 1, y: 0 }}
        exit={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.97, y: 6, transition: exit }}
        transition={silk}
        className="zing-modal flex max-h-[88vh] w-full max-w-[680px] flex-col overflow-hidden rounded-2xl"
      >
        {/* Header */}
        <div className="flex items-center justify-between border-b border-[var(--border-subtle)] px-5 py-3.5">
          <div className="flex min-w-0 items-center gap-2">
            <Magnet className="h-4 w-4 shrink-0 text-[var(--accent)]" />
            <h2 className="truncate text-[14px] font-semibold text-[var(--text-primary)]">
              {preview?.name || target.filename || t("torrent.previewTitle")}
            </h2>
            {preview?.private_torrent && (
              <span className="inline-flex shrink-0 items-center gap-1 rounded bg-[var(--state-warning)]/15 px-1.5 py-0.5 text-[10.5px] font-medium text-[var(--state-warning)]">
                <Lock className="h-3 w-3" />
                {t("torrent.privateBadge")}
              </span>
            )}
            {target.ephemeral_session && (
              <span className="shrink-0 rounded bg-[var(--border-subtle)] px-1.5 py-0.5 text-[10.5px] font-medium text-[var(--text-secondary)]">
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
            <X className="h-4 w-4" />
          </button>
        </div>

        {/* Body */}
        <div className="min-h-0 flex-1 space-y-3 overflow-y-auto px-5 py-4 text-[12px]">
          {loading ? (
            <div className="flex flex-col items-center justify-center gap-2 py-12 text-[var(--text-secondary)]">
              <Loader2 className="h-5 w-5 animate-spin text-[var(--accent)]" />
              <span>{t("torrent.resolving")}</span>
            </div>
          ) : error && !preview ? (
            <div className="space-y-3 rounded-lg border border-[var(--state-error)]/40 bg-[var(--state-error)]/10 p-4">
              <div className="text-[12px] text-[var(--state-error)]">{error}</div>
              <button
                type="button"
                onClick={() => setRetryNonce((n) => n + 1)}
                className="inline-flex items-center gap-1.5 rounded-md border border-[var(--border-strong)] bg-[var(--surface-card)] px-3 py-1.5 text-[12px] font-medium text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)]"
              >
                <RefreshCw className="h-3.5 w-3.5" />
                {t("torrent.retryMetadata")}
              </button>
            </div>
          ) : (
            preview && (
              <>
                {error && (
                  <div className="rounded-md border border-[var(--state-error)]/40 bg-[var(--state-error)]/10 px-3 py-1.5 text-[11.5px] text-[var(--state-error)]">
                    {error}
                  </div>
                )}

                {preview.duplicate_of_id && (
                  <div className="flex items-center gap-2 rounded-md border border-[var(--state-warning)]/40 bg-[var(--state-warning)]/10 px-3 py-2 text-[11.5px] text-[var(--state-warning)]">
                    <AlertTriangle className="h-4 w-4 shrink-0" />
                    <span>{t("torrent.duplicateWarning")}</span>
                  </div>
                )}

                {diskOverflow && preview.disk_free_bytes != null && (
                  <div className="flex items-center gap-2 rounded-md border border-[var(--state-warning)]/40 bg-[var(--state-warning)]/10 px-3 py-2 text-[11.5px] text-[var(--state-warning)]">
                    <AlertTriangle className="h-4 w-4 shrink-0" />
                    <span>
                      {t("torrent.diskSpaceWarning")
                        .replace("{selected}", formatBytes(selectedBytes))
                        .replace("{free}", formatBytes(preview.disk_free_bytes))}
                    </span>
                  </div>
                )}

                {/* Summary strip + filter */}
                <div className="flex flex-wrap items-center justify-between gap-2 text-[11.5px]">
                  <div className="font-telemetry flex flex-wrap items-center gap-3 text-[var(--text-secondary)]">
                    <span>
                      {t("torrent.selectedSummary")
                        .replace("{selected}", formatBytes(selectedBytes))
                        .replace("{total}", formatBytes(preview.total_bytes))
                        .replace("{count}", String(selectedIndices.size))}
                    </span>
                    <span className="text-[var(--text-muted)]">
                      {formatInfoHashShort(preview.info_hash)} · {preview.piece_count.toLocaleString()} ×{" "}
                      {formatBytes(preview.piece_length)}
                    </span>
                  </div>

                  <div className="flex items-center gap-1.5">
                    <button
                      type="button"
                      onClick={selectAllVisible}
                      className="rounded border border-[var(--border-subtle)] px-2 py-0.5 text-[11px] text-[var(--text-secondary)] hover:bg-[var(--surface-row-hover)]"
                    >
                      {t("zip.selectAll")}
                    </button>
                    <button
                      type="button"
                      onClick={selectNoneVisible}
                      className="rounded border border-[var(--border-subtle)] px-2 py-0.5 text-[11px] text-[var(--text-secondary)] hover:bg-[var(--surface-row-hover)]"
                    >
                      {t("zip.selectNone")}
                    </button>
                  </div>
                </div>

                {/* Search + File List */}
                <div className="relative">
                  <Search className="pointer-events-none absolute start-2.5 top-2 h-3.5 w-3.5 text-[var(--text-muted)]" />
                  <input
                    type="text"
                    value={filter}
                    onChange={(e) => setFilter(e.target.value)}
                    placeholder={t("torrent.filterPlaceholder")}
                    className="w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] py-1.5 ps-8 pe-2.5 text-[12px] text-[var(--text-primary)]"
                  />
                </div>

                <div className="max-h-[190px] divide-y divide-[var(--border-subtle)] overflow-y-auto rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-card)]">
                  {filteredFiles.map((f) => {
                    const checked = selectedIndices.has(f.index);
                    return (
                      <label
                        key={f.index}
                        className="flex cursor-pointer items-center justify-between gap-3 px-3 py-1.5 hover:bg-[var(--surface-row-hover)]"
                      >
                        <span className="flex min-w-0 items-center gap-2">
                          <input
                            type="checkbox"
                            checked={checked}
                            onChange={() => toggleFile(f.index)}
                            className="sr-only"
                          />
                          {checked ? (
                            <CheckSquare className="h-3.5 w-3.5 shrink-0 text-[var(--accent)]" />
                          ) : (
                            <Square className="h-3.5 w-3.5 shrink-0 text-[var(--text-muted)]" />
                          )}
                          <span className="truncate text-[11.5px] text-[var(--text-primary)]" title={f.path}>
                            {f.path}
                          </span>
                        </span>
                        <span className="font-telemetry shrink-0 text-[11px] text-[var(--text-muted)]">
                          {formatBytes(f.size_bytes)}
                        </span>
                      </label>
                    );
                  })}
                </div>

                {/* Save dir & Queue */}
                <div className="grid grid-cols-1 gap-3 sm:grid-cols-3">
                  <label className="block space-y-1 sm:col-span-2">
                    <span className="block text-[11.5px] font-medium text-[var(--text-secondary)]">
                      {t("addModal.saveDir")}
                    </span>
                    <div className="flex items-center gap-1.5">
                      <input
                        type="text"
                        value={saveDir}
                        onChange={(e) => setSaveDir(e.target.value)}
                        className="font-telemetry w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[12px] text-[var(--text-primary)]"
                      />
                      {isTauriRuntime() && (
                        <button
                          type="button"
                          onClick={browseSaveDir}
                          title={t("addModal.browse")}
                          className="rounded-md border border-[var(--border-strong)] p-1.5 text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)]"
                        >
                          <FolderOpen className="h-3.5 w-3.5" />
                        </button>
                      )}
                    </div>
                  </label>

                  <label className="block space-y-1">
                    <span className="block text-[11.5px] font-medium text-[var(--text-secondary)]">
                      {t("addModal.queue")}
                    </span>
                    <ZingSelect
                      value={queueId}
                      onChange={(e) => setQueueId(e.target.value)}
                      className="w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[12px] text-[var(--text-primary)]"
                    >
                      {queues.map((q) => (
                        <option key={q.id} value={q.id}>
                          {q.name}
                        </option>
                      ))}
                    </ZingSelect>
                  </label>
                </div>

                {/* Seeding Policy & Sequential */}
                <div className="grid grid-cols-1 gap-3 sm:grid-cols-3">
                  <label className="block space-y-1 sm:col-span-2">
                    <span className="block text-[11.5px] font-medium text-[var(--text-secondary)]">
                      {t("torrent.seedingPolicy")}
                    </span>
                    <ZingSelect
                      value={seedingPolicy.mode}
                      onChange={(e) =>
                        setSeedingPolicy((p) => ({
                          ...p,
                          mode: e.target.value as SeedingMode,
                        }))
                      }
                      className="w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[12px] text-[var(--text-primary)]"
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
                        className="font-telemetry w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[12px] text-[var(--text-primary)]"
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
                        className="font-telemetry w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[12px] text-[var(--text-primary)]"
                      />
                    </label>
                  )}
                </div>

                <label
                  className="flex cursor-not-allowed items-center gap-2 text-[12px] text-[var(--text-muted)] opacity-60"
                  title={t("torrent.unsupportedSettingHint")}
                >
                  <input
                    type="checkbox"
                    checked={sequential}
                    disabled
                    className="accent-[var(--accent)]"
                  />
                  <span>
                    {t("torrent.sequential")} ({t("torrent.unsupportedSettingShort")})
                  </span>
                </label>
              </>
            )
          )}
        </div>

        {/* Footer */}
        <div className="flex items-center justify-end gap-2 border-t border-[var(--border-subtle)] px-5 py-3">
          <button
            type="button"
            onClick={onClose}
            className="rounded-md border border-[var(--border-strong)] px-3 py-1.5 text-[12px] font-medium text-[var(--text-secondary)] hover:bg-[var(--surface-row-hover)]"
          >
            {t("common.cancel")}
          </button>
          <button
            type="button"
            disabled={loading || !preview || submitting}
            onClick={() => handleSubmit("queue")}
            className="rounded-md border border-[var(--border-strong)] px-3 py-1.5 text-[12px] font-medium text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)] disabled:opacity-50"
          >
            {t("addModal.downloadLater")}
          </button>
          <button
            type="button"
            disabled={loading || !preview || submitting}
            onClick={() => handleSubmit("now")}
            className="inline-flex items-center gap-1.5 rounded-md bg-[var(--accent)] px-3.5 py-1.5 text-[12px] font-semibold text-[var(--accent-contrast)] disabled:opacity-50"
          >
            <Download className="h-3.5 w-3.5" />
            {t("addModal.startDownload")}
          </button>
        </div>
      </motion.div>
    </div>
  );
};
