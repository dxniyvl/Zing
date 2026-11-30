import React, { useState } from "react";
import { AnimatePresence, motion } from "motion/react";
import {
  ArrowDown,
  ArrowUp,
  CalendarClock,
  Globe,
  Layers,
  Pause,
  Play,
  Plus,
  RotateCcw,
  Settings,
  SlidersHorizontal,
  Square,
  Trash2,
} from "lucide-react";
import type { DownloadState } from "@zing/protocol";
import { useI18n, type TranslationKey } from "../i18n";
import { useZingMotion } from "../lib/motion";

export type ToolbarButtonId =
  | "add_url"
  | "resume"
  | "pause"
  | "stop_all"
  | "delete"
  | "batch"
  | "scheduler"
  | "grabber"
  | "settings";

export const ALL_TOOLBAR_BUTTONS: Array<{
  id: ToolbarButtonId;
  labelKey: TranslationKey;
  Icon: React.ComponentType<{ className?: string; strokeWidth?: number }>;
}> = [
  { id: "add_url", labelKey: "toolbar.addUrl", Icon: Plus },
  { id: "resume", labelKey: "toolbar.resume", Icon: Play },
  { id: "pause", labelKey: "toolbar.pause", Icon: Pause },
  { id: "stop_all", labelKey: "toolbar.stopAll", Icon: Square },
  { id: "delete", labelKey: "toolbar.delete", Icon: Trash2 },
  { id: "batch", labelKey: "toolbar.batch", Icon: Layers },
  { id: "scheduler", labelKey: "toolbar.scheduler", Icon: CalendarClock },
  { id: "grabber", labelKey: "toolbar.grabber", Icon: Globe },
  { id: "settings", labelKey: "toolbar.settings", Icon: Settings },
];

export const DEFAULT_TOOLBAR_ORDER: ToolbarButtonId[] = ALL_TOOLBAR_BUTTONS.map((b) => b.id);

export type StatusFilter = "all" | DownloadState;

const STATUS_PILLS: Array<{ id: StatusFilter; labelKey: TranslationKey }> = [
  { id: "all", labelKey: "status.all" },
  { id: "downloading", labelKey: "status.downloading" },
  { id: "queued", labelKey: "status.queued" },
  { id: "paused", labelKey: "status.paused" },
  { id: "error", labelKey: "status.error" },
];

interface ToolbarProps {
  visibleItems: ToolbarButtonId[];
  onChangeVisibleItems: (items: ToolbarButtonId[]) => void;
  hasSelection: boolean;
  statusFilter: StatusFilter;
  onChangeStatusFilter: (f: StatusFilter) => void;
  reducedMotion: string;
  onAction: (id: ToolbarButtonId) => void;
}

export const Toolbar: React.FC<ToolbarProps> = ({
  visibleItems,
  onChangeVisibleItems,
  hasSelection,
  statusFilter,
  onChangeStatusFilter,
  reducedMotion,
  onAction,
}) => {
  const { t } = useI18n();
  const { snappy, silk, exit, reduced } = useZingMotion(reducedMotion);
  const [showCustomize, setShowCustomize] = useState(false);

  const activeSet = new Set(visibleItems);
  const renderedButtons = visibleItems
    .map((id) => ALL_TOOLBAR_BUTTONS.find((b) => b.id === id))
    .filter((b): b is (typeof ALL_TOOLBAR_BUTTONS)[number] => Boolean(b));

  const toggleButton = (id: ToolbarButtonId) => {
    if (activeSet.has(id)) {
      if (visibleItems.length <= 1) return;
      onChangeVisibleItems(visibleItems.filter((x) => x !== id));
    } else {
      onChangeVisibleItems([...visibleItems, id]);
    }
  };

  const moveButton = (id: ToolbarButtonId, delta: -1 | 1) => {
    const idx = visibleItems.indexOf(id);
    if (idx < 0) return;
    const target = idx + delta;
    if (target < 0 || target >= visibleItems.length) return;
    const copy = [...visibleItems];
    [copy[idx], copy[target]] = [copy[target], copy[idx]];
    onChangeVisibleItems(copy);
  };

  return (
    <div className="flex h-[44px] shrink-0 items-center justify-between gap-2 border-b border-[var(--border-subtle)] bg-[var(--surface-toolbar)] px-3">
      {/* Left: Customizable action buttons */}
      <div className="flex items-center gap-1 overflow-x-auto">
        {renderedButtons.map(({ id, labelKey, Icon }) => {
          const isPrimary = id === "add_url";
          const needsSelection = id === "resume" || id === "pause" || id === "delete";
          const disabled = needsSelection && !hasSelection;
          return (
            <motion.button
              key={id}
              type="button"
              disabled={disabled}
              whileTap={reduced || disabled ? undefined : { scale: 0.96 }}
              transition={snappy}
              onClick={() => onAction(id)}
              title={t(labelKey)}
              className={`flex h-[30px] items-center gap-1.5 rounded-lg px-2.5 text-[12px] font-medium transition-colors ${
                isPrimary
                  ? "bg-[var(--accent)] text-[var(--accent-contrast)] hover:opacity-90"
                  : disabled
                  ? "cursor-not-allowed text-[var(--text-muted)] opacity-45"
                  : "text-[var(--text-secondary)] hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)]"
              }`}
            >
              <Icon className="h-3.5 w-3.5 shrink-0" strokeWidth={1.5} />
              <span className="hidden whitespace-nowrap lg:inline">{t(labelKey)}</span>
            </motion.button>
          );
        })}
      </div>

      {/* Right: Status Filter Pills (layoutId) + Customize Toolbar */}
      <div className="flex shrink-0 items-center gap-2">
        <div className="hidden items-center gap-0.5 rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-input)] p-0.5 md:flex">
          {STATUS_PILLS.map(({ id, labelKey }) => {
            const active = statusFilter === id;
            return (
              <button
                key={id}
                type="button"
                onClick={() => onChangeStatusFilter(id)}
                className={`relative rounded-md px-2 py-1 text-[11px] font-medium transition-colors ${
                  active
                    ? "text-[var(--text-primary)]"
                    : "text-[var(--text-muted)] hover:text-[var(--text-secondary)]"
                }`}
              >
                {active && (
                  <motion.span
                    layoutId={reduced ? undefined : "status-filter-pill"}
                    transition={snappy}
                    className="pointer-events-none absolute inset-0 rounded-md border border-[var(--border-strong)] bg-[var(--accent-soft)]"
                  />
                )}
                <span className="relative z-10">{t(labelKey)}</span>
              </button>
            );
          })}
        </div>

        {/* Customize Toolbar Popover */}
        <div className="relative">
          <button
            type="button"
            onClick={() => setShowCustomize((s) => !s)}
            title={t("toolbar.customize")}
            className="flex h-[28px] w-[28px] items-center justify-center rounded-md text-[var(--text-muted)] transition-colors hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)]"
          >
            <SlidersHorizontal className="h-3.5 w-3.5" strokeWidth={1.5} />
          </button>

          <AnimatePresence>
            {showCustomize && (
              <React.Fragment key="toolbar-customize">
                <div
                  className="fixed inset-0 z-40"
                  onClick={() => setShowCustomize(false)}
                />
                <motion.div
                  initial={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.96, y: -4 }}
                  animate={{ opacity: 1, scale: 1, y: 0 }}
                  exit={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.97, y: -3, transition: exit }}
                  transition={silk}
                  className="zing-popover absolute right-0 top-9 z-50 w-[240px] rounded-xl p-3 text-xs"
                >
                  <div className="mb-2 flex items-center justify-between">
                    <span className="font-semibold text-[var(--text-primary)]">
                      {t("toolbar.customize")}
                    </span>
                    <button
                      type="button"
                      onClick={() => onChangeVisibleItems(DEFAULT_TOOLBAR_ORDER)}
                      title={t("toolbar.resetOrder")}
                      className="flex items-center gap-1 rounded px-1.5 py-0.5 text-[11px] text-[var(--text-muted)] hover:text-[var(--text-primary)]"
                    >
                      <RotateCcw className="h-3 w-3" />
                    </button>
                  </div>
                  <div className="space-y-1">
                    {/* Show visible items in order first, then hidden items */}
                    {[
                      ...visibleItems,
                      ...DEFAULT_TOOLBAR_ORDER.filter((id) => !activeSet.has(id)),
                    ].map((id) => {
                      const def = ALL_TOOLBAR_BUTTONS.find((b) => b.id === id);
                      if (!def) return null;
                      const enabled = activeSet.has(id);
                      const idx = visibleItems.indexOf(id);
                      return (
                        <div
                          key={id}
                          className="flex items-center justify-between rounded-md px-1.5 py-1 hover:bg-[var(--surface-row-hover)]"
                        >
                          <label className="flex flex-1 cursor-pointer items-center gap-2 text-[var(--text-primary)]">
                            <input
                              type="checkbox"
                              checked={enabled}
                              onChange={() => toggleButton(id)}
                              className="accent-[var(--accent)]"
                            />
                            <def.Icon className="h-3.5 w-3.5 text-[var(--text-muted)]" strokeWidth={1.5} />
                            <span>{t(def.labelKey)}</span>
                          </label>
                          {enabled && (
                            <div className="flex items-center gap-0.5">
                              <button
                                type="button"
                                disabled={idx <= 0}
                                onClick={() => moveButton(id, -1)}
                                className="rounded p-0.5 text-[var(--text-muted)] hover:text-[var(--text-primary)] disabled:opacity-30"
                              >
                                <ArrowUp className="h-3 w-3" />
                              </button>
                              <button
                                type="button"
                                disabled={idx >= visibleItems.length - 1}
                                onClick={() => moveButton(id, 1)}
                                className="rounded p-0.5 text-[var(--text-muted)] hover:text-[var(--text-primary)] disabled:opacity-30"
                              >
                                <ArrowDown className="h-3 w-3" />
                              </button>
                            </div>
                          )}
                        </div>
                      );
                    })}
                  </div>
                </motion.div>
              </React.Fragment>
            )}
          </AnimatePresence>
        </div>
      </div>
    </div>
  );
};
