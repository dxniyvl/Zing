import React, { useState } from "react";
import { motion } from "motion/react";
import { RefreshCw, X } from "lucide-react";
import type { DownloadSummary } from "@zing/protocol";
import { api } from "../lib/ipc";
import { useI18n } from "../i18n";
import { useZingMotion } from "../lib/motion";

interface RefreshAddressModalProps {
  item: DownloadSummary;
  reducedMotion: string;
  onClose: () => void;
  onRefreshed: (updated: DownloadSummary) => void;
}

export const RefreshAddressModal: React.FC<RefreshAddressModalProps> = ({
  item,
  reducedMotion,
  onClose,
  onRefreshed,
}) => {
  const { t } = useI18n();
  const { silk, exit, reduced } = useZingMotion(reducedMotion);
  const [newUrl, setNewUrl] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const submit = async (armOnly: boolean) => {
    setBusy(true);
    setError(null);
    try {
      if (armOnly) {
        const armed = await api.armLinkRefresh(item.id);
        if (armed.watcher.source_page_url) {
          await api.openExternalUrl(armed.watcher.source_page_url).catch(() => {});
        }
        const refreshed = await api.getDownload(item.id);
        onRefreshed(refreshed.item);
        onClose();
      } else {
        const res = await api.refreshAddress(item.id, newUrl.trim(), true);
        onRefreshed(res.item);
        onClose();
      }
    } catch (err) {
      setError(
        typeof err === "object" && err && "message" in err
          ? String((err as { message: string }).message)
          : String(err)
      );
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/45 p-4">
      <motion.div
        role="dialog"
        aria-modal="true"
        aria-label={t("refresh.title")}
        initial={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.96, y: 8 }}
        animate={{ opacity: 1, scale: 1, y: 0 }}
        exit={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.97, y: 6, transition: exit }}
        transition={silk}
        className="w-full max-w-[500px] overflow-hidden rounded-2xl border border-[var(--border-strong)] bg-[var(--surface-elevated)] shadow-2xl"
      >
        <div className="flex items-center justify-between border-b border-[var(--border-subtle)] px-5 py-3.5">
          <h2 className="flex items-center gap-2 text-[15px] font-semibold text-[var(--text-primary)]">
            <RefreshCw className="h-4 w-4 text-[var(--accent)]" strokeWidth={1.5} />
            {t("refresh.title")}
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
          <p className="text-[var(--text-secondary)]">{t("refresh.description")}</p>
          <div>
            <label className="mb-1 block text-[11px] font-medium text-[var(--text-muted)]">
              {t("refresh.currentUrl")}
            </label>
            <div className="font-telemetry selectable truncate rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-card)] px-3 py-1.5 text-[11px] text-[var(--text-secondary)]">
              {item.url}
            </div>
          </div>
          <div>
            <label className="mb-1 block font-medium text-[var(--text-secondary)]">
              {t("refresh.newUrl")}
            </label>
            <input
              type="url"
              autoFocus
              value={newUrl}
              onChange={(e) => setNewUrl(e.target.value)}
              placeholder="https://..."
              className="font-telemetry w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-2 text-[12px] text-[var(--text-primary)]"
            />
          </div>
          {error && (
            <div className="rounded-lg border border-[var(--state-error)]/40 bg-[var(--state-error)]/10 px-3 py-2 text-[11.5px] text-[var(--state-error)]">
              {error}
            </div>
          )}
        </div>

        <div className="flex items-center justify-end gap-2 border-t border-[var(--border-subtle)] px-5 py-3">
          <button
            type="button"
            disabled={busy}
            onClick={() => submit(true)}
            className="rounded-lg border border-[var(--border-strong)] px-3 py-1.5 text-[12px] font-medium text-[var(--text-primary)] hover:bg-[var(--accent-soft)]"
          >
            {t("refresh.armOnly")}
          </button>
          <button
            type="button"
            disabled={busy || !newUrl.trim()}
            onClick={() => submit(false)}
            className="rounded-lg bg-[var(--accent)] px-4 py-1.5 text-[12px] font-semibold text-[var(--accent-contrast)] hover:opacity-90 disabled:opacity-45"
          >
            {t("refresh.swapAndResume")}
          </button>
        </div>
      </motion.div>
    </div>
  );
};
