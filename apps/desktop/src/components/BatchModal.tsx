import React, { useState } from "react";
import { motion } from "motion/react";
import { open as openDialog, save as saveDialog } from "@tauri-apps/plugin-dialog";
import { Download, FileUp, FileDown, Layers, Sparkles, X } from "lucide-react";
import type { AddDownloadParams, BatchPreviewItem, DownloadSummary, QueueConfig } from "@zing/protocol";
import { api, isTauriRuntime } from "../lib/ipc";
import { useI18n } from "../i18n";
import { useZingMotion } from "../lib/motion";

interface BatchModalProps {
  queues: QueueConfig[];
  existingDownloads: DownloadSummary[];
  reducedMotion: string;
  onClose: () => void;
  onBatchAdded: () => void;
}

export const BatchModal: React.FC<BatchModalProps> = ({
  queues,
  existingDownloads,
  reducedMotion,
  onClose,
  onBatchAdded,
}) => {
  const { t } = useI18n();
  const { silk, exit, reduced } = useZingMotion(reducedMotion);
  const [pattern, setPattern] = useState("https://example.com/media/img_[001..010].jpg");
  const [queueId, setQueueId] = useState(queues[0]?.id ?? "main");
  const [preview, setPreview] = useState<BatchPreviewItem[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const expand = async () => {
    setError(null);
    try {
      const res = await api.expandBatch(pattern);
      setPreview(res.items);
    } catch (err) {
      setError(
        typeof err === "object" && err && "message" in err
          ? String((err as { message: string }).message)
          : String(err)
      );
    }
  };

  const handleImport = async () => {
    if (!isTauriRuntime()) return;
    const picked = await openDialog({
      multiple: false,
      filters: [{ name: "Batch Lists", extensions: ["ef2", "txt"] }],
    });
    if (typeof picked !== "string") return;
    setError(null);
    try {
      const content = await api.readTextFile(picked);
      if (picked.toLowerCase().endsWith(".ef2")) {
        const parsed = await api.parseEf2(content);
        setPreview(
          parsed.entries.map((e) => ({
            url: e.url,
            suggested_filename: e.filename || e.url.split("/").pop() || "download.bin",
          }))
        );
      } else {
        const lines = content
          .split(/\r?\n/)
          .map((l) => l.trim())
          .filter((l) => /^https?:|^ftps?:/i.test(l));
        setPreview(
          lines.map((u) => ({
            url: u,
            suggested_filename: u.split("/").pop() || "download.bin",
          }))
        );
      }
    } catch (err) {
      setError(String(err));
    }
  };

  const handleExportEf2 = async () => {
    if (!isTauriRuntime()) return;
    const entries =
      preview.length > 0
        ? preview.map((p) => ({ url: p.url, filename: p.suggested_filename }))
        : existingDownloads.map((d) => ({
            url: d.url,
            filename: d.filename,
            save_dir: d.save_dir,
          }));
    if (entries.length === 0) return;
    const target = await saveDialog({
      defaultPath: "zing-export.ef2",
      filters: [{ name: "IDM Export (.ef2)", extensions: ["ef2"] }],
    });
    if (!target) return;
    const res = await api.formatEf2(entries);
    await api.writeTextFile(target, res.content);
  };

  const handleAddAll = async () => {
    if (preview.length === 0) return;
    setBusy(true);
    setError(null);
    try {
      const items: AddDownloadParams[] = preview.map((p) => ({
        url: p.url,
        filename_override: p.suggested_filename,
        queue_id: queueId,
        start_mode: "queue",
      }));
      await api.addBatch(items, queueId);
      onBatchAdded();
      onClose();
    } catch (err) {
      setError(String(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/45 p-4">
      <motion.div
        role="dialog"
        aria-modal="true"
        aria-label={t("batch.title")}
        initial={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.96, y: 8 }}
        animate={{ opacity: 1, scale: 1, y: 0 }}
        exit={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.97, y: 6, transition: exit }}
        transition={silk}
        className="flex max-h-[82vh] w-full max-w-[640px] flex-col overflow-hidden rounded-2xl border border-[var(--border-strong)] bg-[var(--surface-elevated)] shadow-2xl"
      >
        <div className="flex items-center justify-between border-b border-[var(--border-subtle)] px-5 py-3.5">
          <h2 className="flex items-center gap-2 text-[15px] font-semibold text-[var(--text-primary)]">
            <Layers className="h-4 w-4 text-[var(--accent)]" strokeWidth={1.5} />
            {t("batch.title")}
          </h2>
          <button
            type="button"
            onClick={onClose}
            className="rounded-md p-1 text-[var(--text-muted)] hover:bg-[var(--surface-row-hover)]"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <div className="space-y-3 px-5 py-4 text-[12px]">
          <div>
            <label className="mb-1 block font-medium text-[var(--text-secondary)]">
              {t("batch.patternLabel")}
            </label>
            <div className="flex items-center gap-2">
              <input
                type="text"
                value={pattern}
                onChange={(e) => setPattern(e.target.value)}
                placeholder={t("batch.patternPlaceholder")}
                className="font-telemetry flex-1 rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-2 text-[12px] text-[var(--text-primary)]"
              />
              <button
                type="button"
                onClick={expand}
                className="flex h-[34px] items-center gap-1.5 rounded-lg bg-[var(--accent)] px-3 font-medium text-[var(--accent-contrast)]"
              >
                <Sparkles className="h-3.5 w-3.5" />
                <span>{t("batch.expand")}</span>
              </button>
            </div>
          </div>

          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex items-center gap-2">
              <button
                type="button"
                onClick={handleImport}
                className="flex items-center gap-1.5 rounded-lg border border-[var(--border-strong)] px-2.5 py-1 text-[11.5px] text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)]"
              >
                <FileUp className="h-3.5 w-3.5" />
                {t("batch.importEf2")}
              </button>
              <button
                type="button"
                onClick={handleExportEf2}
                className="flex items-center gap-1.5 rounded-lg border border-[var(--border-strong)] px-2.5 py-1 text-[11.5px] text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)]"
              >
                <FileDown className="h-3.5 w-3.5" />
                {t("batch.exportEf2")}
              </button>
            </div>
            <div className="flex items-center gap-2">
              <span className="text-[11px] text-[var(--text-muted)]">
                {t("batch.previewCount", { count: preview.length })}
              </span>
              <select
                value={queueId}
                onChange={(e) => setQueueId(e.target.value)}
                className="rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2 py-1 text-[11.5px] text-[var(--text-primary)]"
              >
                {queues.map((q) => (
                  <option key={q.id} value={q.id}>
                    {q.name}
                  </option>
                ))}
              </select>
            </div>
          </div>

          {error && (
            <div className="rounded-lg border border-[var(--state-error)]/40 bg-[var(--state-error)]/10 px-3 py-2 text-[var(--state-error)]">
              {error}
            </div>
          )}

          <div className="max-h-[240px] overflow-y-auto rounded-xl border border-[var(--border-subtle)] bg-[var(--surface-card)]">
            {preview.length === 0 ? (
              <div className="p-6 text-center text-[var(--text-muted)]">
                Enter a pattern like <code className="font-telemetry">[001..050]</code> or{" "}
                <code className="font-telemetry">[a..z]</code> and click Expand.
              </div>
            ) : (
              <div className="divide-y divide-[var(--border-subtle)]">
                {preview.slice(0, 200).map((item, idx) => (
                  <div
                    key={idx}
                    className="flex items-center justify-between gap-3 px-3 py-1.5 text-[11.5px]"
                  >
                    <span className="font-telemetry truncate text-[var(--text-secondary)]">
                      {item.url}
                    </span>
                    <span className="shrink-0 font-medium text-[var(--text-primary)]">
                      {item.suggested_filename}
                    </span>
                  </div>
                ))}
                {preview.length > 200 && (
                  <div className="px-3 py-2 text-center text-[11px] text-[var(--text-muted)]">
                    +{preview.length - 200} more URLs
                  </div>
                )}
              </div>
            )}
          </div>
        </div>

        <div className="flex items-center justify-end gap-2 border-t border-[var(--border-subtle)] px-5 py-3">
          <button
            type="button"
            onClick={onClose}
            className="rounded-lg px-3 py-1.5 text-[12px] text-[var(--text-secondary)] hover:bg-[var(--surface-row-hover)]"
          >
            {t("common.cancel")}
          </button>
          <button
            type="button"
            disabled={busy || preview.length === 0}
            onClick={handleAddAll}
            className="flex items-center gap-1.5 rounded-lg bg-[var(--accent)] px-4 py-1.5 text-[12px] font-semibold text-[var(--accent-contrast)] hover:opacity-90 disabled:opacity-45"
          >
            <Download className="h-3.5 w-3.5" />
            <span>{t("batch.addAll", { count: preview.length })}</span>
          </button>
        </div>
      </motion.div>
    </div>
  );
};
