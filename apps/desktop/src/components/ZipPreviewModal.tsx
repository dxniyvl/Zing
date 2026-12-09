import React, { useEffect, useMemo, useState } from "react";
import { motion } from "motion/react";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { Archive, CheckCircle2, Download, File, Folder, Loader2, Search, X } from "lucide-react";
import type { ZipArchivePreview, ZipEntryInfo } from "@zing/protocol";
import { formatBytes } from "../lib/format";
import { api, isTauriRuntime } from "../lib/ipc";
import { useI18n } from "../i18n";
import { useZingMotion } from "../lib/motion";

interface ZipPreviewModalProps {
  url: string;
  defaultSaveDir: string;
  reducedMotion: string;
  onClose: () => void;
}

export const ZipPreviewModal: React.FC<ZipPreviewModalProps> = ({
  url,
  defaultSaveDir,
  reducedMotion,
  onClose,
}) => {
  const { t } = useI18n();
  const { silk, exit, reduced } = useZingMotion(reducedMotion);
  const [loading, setLoading] = useState(true);
  const [preview, setPreview] = useState<ZipArchivePreview | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [filter, setFilter] = useState("");
  const [selected, setSelected] = useState<Set<number>>(new Set());
  const [extracting, setExtracting] = useState(false);
  const [statusMsg, setStatusMsg] = useState<string | null>(null);

  useEffect(() => {
    let active = true;
    setLoading(true);
    setError(null);
    api
      .previewZip(url)
      .then((res) => {
        if (!active) return;
        setPreview(res);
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
  }, [url]);

  const fileEntries = useMemo(() => {
    if (!preview) return [];
    const q = filter.trim().toLowerCase();
    return preview.entries.filter((e) => !q || e.name.toLowerCase().includes(q));
  }, [preview, filter]);

  const toggle = (entry: ZipEntryInfo) => {
    if (entry.is_dir) return;
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(entry.index)) next.delete(entry.index);
      else next.add(entry.index);
      return next;
    });
  };

  const selectAll = () => {
    setSelected(new Set(fileEntries.filter((e) => !e.is_dir).map((e) => e.index)));
  };

  const handleExtract = async () => {
    if (!preview || selected.size === 0) return;
    let dest = defaultSaveDir;
    if (isTauriRuntime()) {
      try {
        const picked = await openDialog({
          directory: true,
          multiple: false,
          defaultPath: defaultSaveDir || undefined,
        });
        if (typeof picked === "string" && picked.trim()) {
          dest = picked;
        } else {
          return;
        }
      } catch (err) {
        setError(String(err));
        return;
      }
    }

    const entries = preview.entries.filter((e) => selected.has(e.index) && !e.is_dir);
    setExtracting(true);
    setError(null);
    setStatusMsg(null);
    try {
      const res = await api.extractZipEntries(
        preview.url,
        entries,
        dest,
        preview.preview_token
      );
      setStatusMsg(t("zip.extractedSuccess", { count: res.extracted_paths.length }));
    } catch (err) {
      setError(
        typeof err === "object" && err && "message" in err
          ? String((err as { message: string }).message)
          : String(err)
      );
    } finally {
      setExtracting(false);
    }
  };

  const pctFetched =
    preview && preview.total_archive_bytes > 0
      ? ((preview.bytes_fetched / preview.total_archive_bytes) * 100).toFixed(2)
      : "0.00";

  return (
    <div className="zing-modal-overlay fixed inset-0 z-50 flex items-center justify-center p-4">
      <motion.div
        role="dialog"
        aria-modal="true"
        aria-label={t("zip.title")}
        initial={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.96, y: 8 }}
        animate={{ opacity: 1, scale: 1, y: 0 }}
        exit={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.97, y: 6, transition: exit }}
        transition={silk}
        className="zing-modal flex max-h-[82vh] w-full max-w-[720px] flex-col overflow-hidden rounded-2xl"
      >
        {/* Header */}
        <div className="flex items-center justify-between border-b border-[var(--border-subtle)] px-5 py-3.5">
          <div className="flex items-center gap-2">
            <Archive className="h-4 w-4 text-[var(--accent)]" strokeWidth={1.5} />
            <h2 className="text-[15px] font-semibold text-[var(--text-primary)]">
              {t("zip.title")}
            </h2>
            {preview?.is_zip64 && (
              <span className="rounded bg-[var(--accent-soft)] px-1.5 py-0.5 text-[10px] font-semibold text-[var(--accent)]">
                {t("zip.zip64")}
              </span>
            )}
          </div>
          <button
            type="button"
            onClick={onClose}
            className="rounded-md p-1 text-[var(--text-muted)] hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)]"
          >
            <X className="h-4 w-4" strokeWidth={1.5} />
          </button>
        </div>

        {/* Savings & filter bar */}
        {preview && (
          <div className="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--border-subtle)] px-5 py-2.5 text-[12px]">
            <span className="font-telemetry rounded-full bg-[var(--state-completed)]/12 px-2.5 py-0.5 text-[11px] font-medium text-[var(--state-completed)]">
              {t("zip.savings", {
                fetched: formatBytes(preview.bytes_fetched),
                total: formatBytes(preview.total_archive_bytes),
                pct: pctFetched,
              })}
            </span>
            <div className="flex items-center gap-2">
              <div className="relative">
                <Search className="pointer-events-none absolute start-2 top-1.5 h-3.5 w-3.5 text-[var(--text-muted)]" />
                <input
                  type="text"
                  value={filter}
                  onChange={(e) => setFilter(e.target.value)}
                  placeholder="Filter files..."
                  className="h-[26px] rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] ps-7 pe-2 text-[11.5px] text-[var(--text-primary)]"
                />
              </div>
              <button
                type="button"
                onClick={selectAll}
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

        {/* Content */}
        <div className="min-h-[260px] flex-1 overflow-y-auto px-5 py-2 text-[12px]">
          {loading ? (
            <div className="flex h-48 items-center justify-center gap-2 text-[var(--text-secondary)]">
              <Loader2 className="h-4 w-4 animate-spin text-[var(--accent)]" />
              <span>Reading remote Central Directory via HTTP Range...</span>
            </div>
          ) : error && !preview ? (
            <div className="my-4 rounded-xl border border-[var(--state-error)]/40 bg-[var(--state-error)]/10 p-3 text-[var(--state-error)]">
              {error}
            </div>
          ) : (
            <>
              {error && (
                <div className="my-2 rounded-xl border border-[var(--state-error)]/40 bg-[var(--state-error)]/10 px-3 py-2 text-[var(--state-error)]">
                  {error}
                </div>
              )}
              <table className="w-full border-collapse">
              <thead>
                <tr className="border-b border-[var(--border-subtle)] text-[11px] uppercase tracking-wider text-[var(--text-muted)]">
                  <th className="w-7 py-1.5 text-start" />
                  <th className="py-1.5 text-start">{t("zip.name")}</th>
                  <th className="w-24 py-1.5 text-end">{t("zip.compressed")}</th>
                  <th className="w-24 py-1.5 text-end">{t("zip.uncompressed")}</th>
                  <th className="w-24 py-1.5 text-end">{t("zip.crc")}</th>
                </tr>
              </thead>
              <tbody>
                {fileEntries.map((entry) => {
                  const checked = selected.has(entry.index);
                  return (
                    <tr
                      key={entry.index}
                      onClick={() => toggle(entry)}
                      className={`border-b border-[var(--border-subtle)] transition-colors ${
                        entry.is_dir
                          ? "opacity-65"
                          : checked
                          ? "bg-[var(--accent-soft)]"
                          : "cursor-pointer hover:bg-[var(--surface-row-hover)]"
                      }`}
                    >
                      <td className="py-1.5">
                        {!entry.is_dir && (
                          <input
                            type="checkbox"
                            checked={checked}
                            onChange={() => toggle(entry)}
                            onClick={(e) => e.stopPropagation()}
                            className="accent-[var(--accent)]"
                          />
                        )}
                      </td>
                      <td className="py-1.5">
                        <div className="flex items-center gap-2">
                          {entry.is_dir ? (
                            <Folder className="h-3.5 w-3.5 text-[var(--text-muted)]" />
                          ) : (
                            <File className="h-3.5 w-3.5 text-[var(--text-secondary)]" />
                          )}
                          <span className="font-telemetry truncate text-[11.5px] text-[var(--text-primary)]">
                            {entry.name}
                          </span>
                        </div>
                      </td>
                      <td className="font-telemetry py-1.5 text-end text-[11.5px] text-[var(--text-secondary)]">
                        {entry.is_dir ? "--" : formatBytes(entry.compressed_size)}
                      </td>
                      <td className="font-telemetry py-1.5 text-end text-[11.5px] text-[var(--text-primary)]">
                        {entry.is_dir ? "--" : formatBytes(entry.uncompressed_size)}
                      </td>
                      <td className="font-telemetry py-1.5 text-end text-[11px] text-[var(--text-muted)]">
                        {entry.is_dir
                          ? "--"
                          : entry.crc32.toString(16).toUpperCase().padStart(8, "0")}
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
            </>
          )}
        </div>

        {/* Footer */}
        <div className="flex items-center justify-between border-t border-[var(--border-subtle)] px-5 py-3">
          <div className="text-[12px]">
            {statusMsg && (
              <span className="flex items-center gap-1.5 text-[var(--state-completed)]">
                <CheckCircle2 className="h-3.5 w-3.5" />
                {statusMsg}
              </span>
            )}
          </div>
          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={onClose}
              className="rounded-lg px-3 py-1.5 text-[12px] text-[var(--text-secondary)] hover:bg-[var(--surface-row-hover)]"
            >
              {t("common.close")}
            </button>
            <button
              type="button"
              disabled={extracting || selected.size === 0}
              onClick={handleExtract}
              className="flex items-center gap-1.5 rounded-lg bg-[var(--accent)] px-4 py-1.5 text-[12px] font-semibold text-[var(--accent-contrast)] hover:opacity-90 disabled:opacity-45"
            >
              {extracting ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : (
                <Download className="h-3.5 w-3.5" strokeWidth={1.6} />
              )}
              <span>
                {extracting
                  ? t("zip.extracting")
                  : t("zip.extractSelected", { count: selected.size })}
              </span>
            </button>
          </div>
        </div>
      </motion.div>
    </div>
  );
};
