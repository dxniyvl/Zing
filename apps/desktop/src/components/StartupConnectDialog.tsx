import React, { useId } from "react";
import { motion } from "motion/react";
import { AlertTriangle, CheckCircle2, Loader2, X } from "lucide-react";
import { useI18n } from "../i18n";
import { useZingMotion } from "../lib/motion";

export interface StartupConnectChip {
  key: string;
  label: string;
  active: boolean;
}

export interface StartupConnectDialogProps {
  icon: React.ReactNode;
  title: string;
  description: string;
  repairHint: string;
  chips: StartupConnectChip[];
  chipColumnsClass?: string;
  warning?: string | null;
  yesLabel: string;
  busyLabel: string;
  remindLaterLabel: string;
  noLabel: string;
  reducedMotion: string;
  installing: boolean;
  error: string | null;
  onConfirm: () => void;
  onRemindLater: () => void;
  onOptOut: () => void;
}

export const StartupConnectDialog: React.FC<StartupConnectDialogProps> = ({
  icon,
  title,
  description,
  repairHint,
  chips,
  chipColumnsClass = "grid-cols-2 sm:grid-cols-4",
  warning = null,
  yesLabel,
  busyLabel,
  remindLaterLabel,
  noLabel,
  reducedMotion,
  installing,
  error,
  onConfirm,
  onRemindLater,
  onOptOut,
}) => {
  const { t } = useI18n();
  const { silk, exit, reduced } = useZingMotion(reducedMotion);
  const titleId = useId();

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/45 p-4">
      <motion.div
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        initial={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.96, y: 8 }}
        animate={{ opacity: 1, scale: 1, y: 0 }}
        exit={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.97, y: 6, transition: exit }}
        transition={silk}
        className="flex w-full max-w-[460px] flex-col overflow-hidden rounded-2xl border border-[var(--border-strong)] bg-[var(--surface-elevated)] shadow-2xl"
      >
        {/* Header */}
        <div className="flex items-center justify-between border-b border-[var(--border-subtle)] px-5 py-3.5">
          <h2
            id={titleId}
            className="flex items-center gap-2 text-[15px] font-semibold text-[var(--text-primary)]"
          >
            {icon}
            <span>{title}</span>
          </h2>
          <button
            type="button"
            disabled={installing}
            onClick={onRemindLater}
            aria-label={t("common.close")}
            className="rounded-md p-1 text-[var(--text-muted)] hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)] disabled:opacity-45"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        {/* Body */}
        <div className="space-y-3.5 px-5 py-4">
          <p className="text-[12.5px] leading-relaxed text-[var(--text-secondary)]">
            {description}
          </p>

          <div className={`grid gap-1.5 ${chipColumnsClass}`}>
            {chips.map((chip) => (
              <div
                key={chip.key}
                className="flex items-center justify-between rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-card)] px-2.5 py-1.5 text-[11px]"
              >
                <span className="font-medium text-[var(--text-primary)]">{chip.label}</span>
                {chip.active ? (
                  <CheckCircle2 className="h-3.5 w-3.5 text-[var(--state-completed)]" />
                ) : (
                  <span className="h-2 w-2 rounded-full bg-[var(--text-muted)]" />
                )}
              </div>
            ))}
          </div>

          {warning && (
            <div className="flex items-start gap-2 rounded-lg border border-[var(--state-warning)]/40 bg-[var(--state-warning)]/10 px-3 py-2 text-[11.5px] text-[var(--state-warning)]">
              <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
              <span>{warning}</span>
            </div>
          )}

          <p className="text-[11.5px] leading-relaxed text-[var(--text-muted)]">{repairHint}</p>

          {error && (
            <div
              role="alert"
              className="rounded-lg border border-[var(--state-error)]/40 bg-[var(--state-error)]/10 px-3 py-2 text-[11.5px] text-[var(--state-error)]"
            >
              {error}
            </div>
          )}
        </div>

        {/* Footer */}
        <div className="flex items-center justify-between gap-2 border-t border-[var(--border-subtle)] px-5 py-3.5">
          <button
            type="button"
            disabled={installing}
            onClick={onOptOut}
            className="rounded-lg px-2.5 py-1.5 text-[12px] font-medium text-[var(--text-muted)] hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)] disabled:opacity-45"
          >
            {noLabel}
          </button>

          <div className="flex items-center gap-2">
            <button
              type="button"
              disabled={installing}
              onClick={onRemindLater}
              className="rounded-lg border border-[var(--border-strong)] px-3 py-1.5 text-[12px] font-medium text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)] disabled:opacity-45"
            >
              {remindLaterLabel}
            </button>
            <button
              type="button"
              disabled={installing}
              onClick={onConfirm}
              className="inline-flex items-center gap-1.5 rounded-lg bg-[var(--accent)] px-3.5 py-1.5 text-[12px] font-semibold text-[var(--accent-contrast)] hover:opacity-90 disabled:opacity-60"
            >
              {installing && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
              <span>{installing ? busyLabel : yesLabel}</span>
            </button>
          </div>
        </div>
      </motion.div>
    </div>
  );
};
