import React, { useState } from "react";
import { motion } from "motion/react";
import { CalendarClock, Play, Plus, Square, Trash2, X } from "lucide-react";
import type { PostQueueAction, QueueConfig, Weekday } from "@zing/protocol";
import { api } from "../lib/ipc";
import { useI18n } from "../i18n";
import { useZingMotion } from "../lib/motion";

const ALL_DAYS: Weekday[] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

function formatHhmm(val: [number, number] | null): string {
  if (!val) return "";
  return `${String(val[0]).padStart(2, "0")}:${String(val[1]).padStart(2, "0")}`;
}

function parseHhmm(str: string): [number, number] | null {
  const m = /^(\d{2}):(\d{2})$/.exec(str.trim());
  if (!m) return null;
  const h = Number(m[1]);
  const min = Number(m[2]);
  if (h > 23 || min > 59) return null;
  return [h, min];
}

interface SchedulerModalProps {
  queues: QueueConfig[];
  reducedMotion: string;
  onClose: () => void;
  onRefreshQueues: () => Promise<void>;
}

export const SchedulerModal: React.FC<SchedulerModalProps> = ({
  queues,
  reducedMotion,
  onClose,
  onRefreshQueues,
}) => {
  const { t } = useI18n();
  const { silk, exit, reduced } = useZingMotion(reducedMotion);
  const [selectedId, setSelectedId] = useState(queues[0]?.id ?? "main");
  const current = queues.find((q) => q.id === selectedId) ?? queues[0];

  const [draft, setDraft] = useState<QueueConfig>(
    current ?? {
      id: "main",
      name: "Main Download Queue",
      max_concurrent: 4,
      max_retries: 5,
      speed_limit_bps: null,
      schedule: {
        enabled: false,
        start_at_ms: null,
        recurring_days: [],
        daily_start_hhmm: null,
        daily_stop_hhmm: null,
      },
      post_action: { action: "none" },
      post_action_grace_secs: 30,
      running: false,
    }
  );
  const [busy, setBusy] = useState(false);

  const selectQueue = (q: QueueConfig) => {
    setSelectedId(q.id);
    setDraft(structuredClone(q));
  };

  const createNew = () => {
    const id = `queue-${Date.now().toString(36)}`;
    const fresh: QueueConfig = {
      id,
      name: `Queue ${queues.length + 1}`,
      max_concurrent: 2,
      max_retries: 5,
      speed_limit_bps: null,
      schedule: {
        enabled: false,
        start_at_ms: null,
        recurring_days: [],
        daily_start_hhmm: [23, 0],
        daily_stop_hhmm: [6, 0],
      },
      post_action: { action: "none" },
      post_action_grace_secs: 30,
      running: false,
    };
    setSelectedId(id);
    setDraft(fresh);
  };

  const toggleDay = (day: Weekday) => {
    setDraft((prev) => {
      const has = prev.schedule.recurring_days.includes(day);
      return {
        ...prev,
        schedule: {
          ...prev.schedule,
          recurring_days: has
            ? prev.schedule.recurring_days.filter((d) => d !== day)
            : [...prev.schedule.recurring_days, day],
        },
      };
    });
  };

  const [errorMsg, setErrorMsg] = useState<string | null>(null);

  const save = async () => {
    setBusy(true);
    setErrorMsg(null);
    try {
      await api.upsertQueue(draft);
      await onRefreshQueues();
    } catch (err) {
      setErrorMsg(String(err));
    } finally {
      setBusy(false);
    }
  };

  const toggleRun = async () => {
    setBusy(true);
    setErrorMsg(null);
    try {
      if (draft.running) {
        await api.stopQueue(draft.id);
      } else {
        await api.upsertQueue(draft);
        await api.startQueue(draft.id);
      }
      await onRefreshQueues();
      setDraft((d) => ({ ...d, running: !d.running }));
    } catch (err) {
      setErrorMsg(String(err));
    } finally {
      setBusy(false);
    }
  };

  const handleDelete = async () => {
    if (draft.id === "main" || draft.id === "sync") return;
    setBusy(true);
    setErrorMsg(null);
    try {
      await api.deleteQueue(draft.id);
      await onRefreshQueues();
      if (queues[0]) selectQueue(queues[0]);
    } catch (err) {
      setErrorMsg(String(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/45 p-4">
      <motion.div
        role="dialog"
        aria-modal="true"
        aria-label={t("scheduler.title")}
        initial={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.96, y: 8 }}
        animate={{ opacity: 1, scale: 1, y: 0 }}
        exit={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.97, y: 6, transition: exit }}
        transition={silk}
        className="flex max-h-[84vh] w-full max-w-[700px] flex-col overflow-hidden rounded-2xl border border-[var(--border-strong)] bg-[var(--surface-elevated)] shadow-2xl"
      >
        <div className="flex items-center justify-between border-b border-[var(--border-subtle)] px-5 py-3.5">
          <h2 className="flex items-center gap-2 text-[15px] font-semibold text-[var(--text-primary)]">
            <CalendarClock className="h-4 w-4 text-[var(--accent)]" strokeWidth={1.5} />
            {t("scheduler.title")}
          </h2>
          <button
            type="button"
            onClick={onClose}
            className="rounded-md p-1 text-[var(--text-muted)] hover:bg-[var(--surface-row-hover)]"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <div className="flex min-h-0 flex-1">
          {/* Queue list */}
          <div className="w-[196px] shrink-0 border-r border-[var(--border-subtle)] p-3">
            <div className="space-y-1">
              {queues.map((q) => {
                const active = q.id === selectedId;
                return (
                  <button
                    key={q.id}
                    type="button"
                    onClick={() => selectQueue(q)}
                    className={`flex w-full items-center justify-between rounded-lg px-2.5 py-2 text-left text-[12px] font-medium transition-colors ${
                      active
                        ? "bg-[var(--accent-soft)] text-[var(--text-primary)]"
                        : "text-[var(--text-secondary)] hover:bg-[var(--surface-row-hover)]"
                    }`}
                  >
                    <span className="truncate">{q.name}</span>
                    {q.running && (
                      <span className="h-2 w-2 shrink-0 rounded-full bg-[var(--state-completed)]" />
                    )}
                  </button>
                );
              })}
            </div>
            <button
              type="button"
              onClick={createNew}
              className="mt-3 flex w-full items-center justify-center gap-1.5 rounded-lg border border-dashed border-[var(--border-strong)] py-1.5 text-[11.5px] font-medium text-[var(--text-secondary)] hover:text-[var(--text-primary)]"
            >
              <Plus className="h-3.5 w-3.5" />
              {t("scheduler.createQueue")}
            </button>
          </div>

          {/* Queue editor */}
          <div className="flex-1 space-y-3.5 overflow-y-auto p-5 text-[12px]">
            <div className="grid grid-cols-2 gap-3">
              <div>
                <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                  {t("scheduler.queueName")}
                </label>
                <input
                  type="text"
                  value={draft.name}
                  onChange={(e) => setDraft({ ...draft, name: e.target.value })}
                  className="w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-1.5 text-[var(--text-primary)]"
                />
              </div>
              <div>
                <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                  {t("scheduler.speedLimit")}
                </label>
                <input
                  type="number"
                  min={0}
                  value={draft.speed_limit_bps ? Math.round(draft.speed_limit_bps / 1024) : ""}
                  onChange={(e) => {
                    const n = Number(e.target.value);
                    setDraft({
                      ...draft,
                      speed_limit_bps: !e.target.value || n <= 0 ? null : Math.round(n * 1024),
                    });
                  }}
                  placeholder={t("titlebar.unlimited")}
                  className="font-telemetry w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-1.5 text-[var(--text-primary)]"
                />
              </div>
            </div>

            <div className="grid grid-cols-2 gap-3">
              <div>
                <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                  {t("scheduler.maxConcurrent")}: <span className="font-telemetry">{draft.max_concurrent}</span>
                </label>
                <input
                  type="range"
                  min={1}
                  max={16}
                  value={draft.max_concurrent}
                  onChange={(e) => setDraft({ ...draft, max_concurrent: Number(e.target.value) })}
                  className="w-full accent-[var(--accent)]"
                />
              </div>
              <div>
                <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                  {t("scheduler.maxRetries")}: <span className="font-telemetry">{draft.max_retries}</span>
                </label>
                <input
                  type="range"
                  min={0}
                  max={20}
                  value={draft.max_retries}
                  onChange={(e) => setDraft({ ...draft, max_retries: Number(e.target.value) })}
                  className="w-full accent-[var(--accent)]"
                />
              </div>
            </div>

            {/* Schedule Window */}
            <div className="rounded-xl border border-[var(--border-subtle)] bg-[var(--surface-card)] p-3.5">
              <label className="flex cursor-pointer items-center gap-2 font-medium text-[var(--text-primary)]">
                <input
                  type="checkbox"
                  checked={draft.schedule.enabled}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      schedule: { ...draft.schedule, enabled: e.target.checked },
                    })
                  }
                  className="accent-[var(--accent)]"
                />
                <span>{t("scheduler.enableSchedule")}</span>
              </label>

              {draft.schedule.enabled && (
                <div className="mt-3 space-y-3">
                  <div className="grid grid-cols-2 gap-3">
                    <div>
                      <label className="mb-1 block text-[11px] text-[var(--text-secondary)]">
                        {t("scheduler.startTime")}
                      </label>
                      <input
                        type="time"
                        value={formatHhmm(draft.schedule.daily_start_hhmm)}
                        onChange={(e) =>
                          setDraft({
                            ...draft,
                            schedule: {
                              ...draft.schedule,
                              daily_start_hhmm: parseHhmm(e.target.value),
                            },
                          })
                        }
                        className="font-telemetry w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1 text-[var(--text-primary)]"
                      />
                    </div>
                    <div>
                      <label className="mb-1 block text-[11px] text-[var(--text-secondary)]">
                        {t("scheduler.stopTime")}
                      </label>
                      <input
                        type="time"
                        value={formatHhmm(draft.schedule.daily_stop_hhmm)}
                        onChange={(e) =>
                          setDraft({
                            ...draft,
                            schedule: {
                              ...draft.schedule,
                              daily_stop_hhmm: parseHhmm(e.target.value),
                            },
                          })
                        }
                        className="font-telemetry w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1 text-[var(--text-primary)]"
                      />
                    </div>
                  </div>
                  <div>
                    <span className="mb-1.5 block text-[11px] text-[var(--text-secondary)]">
                      {t("scheduler.days")}
                    </span>
                    <div className="flex flex-wrap gap-1">
                      {ALL_DAYS.map((day) => {
                        const on = draft.schedule.recurring_days.includes(day);
                        return (
                          <button
                            key={day}
                            type="button"
                            onClick={() => toggleDay(day)}
                            className={`rounded-md border px-2 py-1 text-[11px] uppercase transition-colors ${
                              on
                                ? "border-[var(--accent)] bg-[var(--accent)] text-[var(--accent-contrast)]"
                                : "border-[var(--border-strong)] text-[var(--text-secondary)]"
                            }`}
                          >
                            {day}
                          </button>
                        );
                      })}
                    </div>
                  </div>
                </div>
              )}
            </div>

            {/* Post-Queue Action */}
            <div>
              <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                {t("scheduler.postAction")}
              </label>
              <select
                value={draft.post_action.action}
                onChange={(e) => {
                  const val = e.target.value;
                  const post_action: PostQueueAction =
                    val === "exit_app"
                      ? { action: "exit_app" }
                      : val === "sleep"
                      ? { action: "sleep" }
                      : val === "hibernate"
                      ? { action: "hibernate" }
                      : val === "shutdown"
                      ? { action: "shutdown" }
                      : val === "disable_network_adapter" &&
                        draft.post_action.action === "disable_network_adapter"
                      ? draft.post_action
                      : { action: "none" };
                  setDraft({ ...draft, post_action });
                }}
                className="w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-1.5 text-[var(--text-primary)]"
              >
                <option value="none">{t("scheduler.actionNone")}</option>
                <option value="exit_app">{t("scheduler.actionExit")}</option>
                <option value="sleep">{t("scheduler.actionSleep")}</option>
                <option value="hibernate">{t("scheduler.actionHibernate")}</option>
                <option value="shutdown">{t("scheduler.actionShutdown")}</option>
                {draft.post_action.action === "disable_network_adapter" && (
                  <option value="disable_network_adapter">
                    Disable network adapter ({draft.post_action.adapter_name})
                  </option>
                )}
              </select>
              {errorMsg && (
                <p className="mt-2 rounded-lg border border-[var(--state-error)]/40 bg-[var(--state-error)]/10 px-3 py-1.5 text-[11.5px] text-[var(--state-error)]">
                  {errorMsg}
                </p>
              )}
            </div>
          </div>
        </div>

        {/* Footer */}
        <div className="flex items-center justify-between border-t border-[var(--border-subtle)] px-5 py-3">
          <div className="flex items-center gap-2">
            <button
              type="button"
              disabled={busy}
              onClick={toggleRun}
              className={`flex items-center gap-1.5 rounded-lg border px-3 py-1.5 text-[12px] font-medium ${
                draft.running
                  ? "border-[var(--state-warning)]/50 text-[var(--state-warning)]"
                  : "border-[var(--border-strong)] text-[var(--text-primary)] hover:bg-[var(--accent-soft)]"
              }`}
            >
              {draft.running ? <Square className="h-3.5 w-3.5" /> : <Play className="h-3.5 w-3.5" />}
              <span>{draft.running ? t("scheduler.stopQueue") : t("scheduler.startQueue")}</span>
            </button>
            {draft.id !== "main" && draft.id !== "sync" && (
              <button
                type="button"
                disabled={busy}
                onClick={handleDelete}
                className="flex items-center gap-1 rounded-lg px-2.5 py-1.5 text-[12px] text-[var(--state-error)] hover:bg-[var(--state-error)]/10"
              >
                <Trash2 className="h-3.5 w-3.5" />
                {t("scheduler.deleteQueue")}
              </button>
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
              disabled={busy}
              onClick={save}
              className="rounded-lg bg-[var(--accent)] px-4 py-1.5 text-[12px] font-semibold text-[var(--accent-contrast)] hover:opacity-90"
            >
              {t("scheduler.saveQueue")}
            </button>
          </div>
        </div>
      </motion.div>
    </div>
  );
};
