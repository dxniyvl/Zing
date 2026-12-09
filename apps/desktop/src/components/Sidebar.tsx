import React from "react";
import { motion } from "motion/react";
import {
  Archive,
  CheckCircle2,
  ChevronLeft,
  ChevronRight,
  Clock,
  Download,
  FileText,
  Film,
  FolderKanban,
  Globe,
  ListOrdered,
  Music,
  Package,
  Plus,
} from "lucide-react";
import type { CategoryKind, GrabberProject, QueueConfig } from "@zing/protocol";
import { useI18n, type TranslationKey } from "../i18n";
import { useZingMotion } from "../lib/motion";

export type SidebarFilter =
  | { kind: "view"; value: "all" | "unfinished" | "finished" }
  | { kind: "category"; value: CategoryKind }
  | { kind: "grabber"; projectId?: string | null }
  | { kind: "queue"; value: string };

interface SidebarProps {
  collapsed: boolean;
  onToggleCollapse: () => void;
  activeFilter: SidebarFilter;
  onSelectFilter: (filter: SidebarFilter) => void;
  queues: QueueConfig[];
  grabberProjects: GrabberProject[];
  counts: {
    all: number;
    unfinished: number;
    finished: number;
    byCategory: Record<CategoryKind, number>;
    byQueue: Record<string, number>;
  };
  reducedMotion: string;
  onNewQueue: () => void;
  onNewGrabberProject: () => void;
}

const CATEGORIES: Array<{
  kind: CategoryKind;
  labelKey: TranslationKey;
  Icon: React.ComponentType<{ className?: string; strokeWidth?: number }>;
}> = [
  { kind: "compressed", labelKey: "category.compressed", Icon: Archive },
  { kind: "documents", labelKey: "category.documents", Icon: FileText },
  { kind: "music", labelKey: "category.music", Icon: Music },
  { kind: "programs", labelKey: "category.programs", Icon: Package },
  { kind: "video", labelKey: "category.video", Icon: Film },
];

function filterKey(f: SidebarFilter): string {
  if (f.kind === "grabber") return f.projectId ? `grabber:${f.projectId}` : "grabber";
  return `${f.kind}:${f.value}`;
}

export const Sidebar: React.FC<SidebarProps> = ({
  collapsed,
  onToggleCollapse,
  activeFilter,
  onSelectFilter,
  queues,
  grabberProjects,
  counts,
  reducedMotion,
  onNewQueue,
  onNewGrabberProject,
}) => {
  const { t } = useI18n();
  const { snappy, reduced } = useZingMotion(reducedMotion);
  const currentKey = filterKey(activeFilter);

  const renderItem = (
    key: string,
    label: string,
    Icon: React.ComponentType<{ className?: string; strokeWidth?: number }>,
    count: number | undefined,
    onClick: () => void,
    runningDot?: boolean
  ) => {
    const active = currentKey === key;
    return (
      <button
        key={key}
        type="button"
        title={collapsed ? label : undefined}
        onClick={onClick}
        className={`relative flex w-full items-center gap-2.5 rounded-lg px-2.5 py-1.5 text-[12px] font-medium transition-colors ${
          active
            ? "text-[var(--text-primary)]"
            : "text-[var(--text-secondary)] hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)]"
        } ${collapsed ? "justify-center px-0" : ""}`}
      >
        {active && (
          <motion.span
            layoutId={reduced ? undefined : "sidebar-active-pill"}
            transition={snappy}
            className="pointer-events-none absolute inset-0 rounded-lg border border-[var(--border-strong)] bg-[var(--accent-soft)]"
          />
        )}
        <span className="relative z-10 flex items-center gap-2.5 truncate">
          <Icon
            className={`h-4 w-4 shrink-0 ${
              active ? "text-[var(--accent)]" : "text-[var(--text-muted)]"
            }`}
            strokeWidth={1.5}
          />
          {!collapsed && <span className="truncate">{label}</span>}
        </span>
        {!collapsed && (
          <span className="relative z-10 ms-auto flex items-center gap-1.5">
            {runningDot && (
              <span
                className="h-1.5 w-1.5 rounded-full bg-[var(--state-completed)]"
                title="Running"
              />
            )}
            {count !== undefined && count > 0 && (
              <span className="font-telemetry text-[11px] text-[var(--text-muted)]">
                {count}
              </span>
            )}
          </span>
        )}
      </button>
    );
  };

  return (
    <aside
      className={`flex shrink-0 flex-col border-e border-[var(--border-subtle)] bg-[var(--surface-sidebar)] transition-[width] duration-150 ${
        collapsed ? "w-[56px]" : "w-[208px]"
      }`}
    >
      <div className="flex-1 space-y-4 overflow-y-auto px-2 py-3">
        {/* Status Views */}
        <div>
          {!collapsed && (
            <div className="mb-1 px-2.5 text-[10.5px] font-semibold uppercase tracking-wider text-[var(--text-muted)]">
              {t("sidebar.views")}
            </div>
          )}
          <div className="space-y-0.5">
            {renderItem(
              "view:all",
              t("sidebar.allDownloads"),
              Download,
              counts.all,
              () => onSelectFilter({ kind: "view", value: "all" })
            )}
            {renderItem(
              "view:unfinished",
              t("sidebar.unfinished"),
              Clock,
              counts.unfinished,
              () => onSelectFilter({ kind: "view", value: "unfinished" })
            )}
            {renderItem(
              "view:finished",
              t("sidebar.finished"),
              CheckCircle2,
              counts.finished,
              () => onSelectFilter({ kind: "view", value: "finished" })
            )}
          </div>
        </div>

        {/* Categories */}
        <div>
          {!collapsed && (
            <div className="mb-1 px-2.5 text-[10.5px] font-semibold uppercase tracking-wider text-[var(--text-muted)]">
              {t("sidebar.categories")}
            </div>
          )}
          <div className="space-y-0.5">
            {CATEGORIES.map(({ kind, labelKey, Icon }) =>
              renderItem(
                `category:${kind}`,
                t(labelKey),
                Icon,
                counts.byCategory[kind] ?? 0,
                () => onSelectFilter({ kind: "category", value: kind })
              )
            )}
          </div>
        </div>

        {/* Grabber Projects */}
        <div>
          {!collapsed && (
            <div className="mb-1 flex items-center justify-between px-2.5">
              <span className="text-[10.5px] font-semibold uppercase tracking-wider text-[var(--text-muted)]">
                {t("sidebar.grabberProjects")}
              </span>
              <button
                type="button"
                onClick={onNewGrabberProject}
                title={t("grabber.newProject")}
                className="rounded p-0.5 text-[var(--text-muted)] hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)]"
              >
                <Plus className="h-3.5 w-3.5" strokeWidth={1.6} />
              </button>
            </div>
          )}
          <div className="space-y-0.5">
            {renderItem(
              "grabber",
              t("sidebar.grabberProjects"),
              Globe,
              grabberProjects.length,
              () => onSelectFilter({ kind: "grabber", projectId: null })
            )}
            {!collapsed &&
              grabberProjects.map((p) => {
                const running =
                  p.state === "crawling" ||
                  p.state === "downloading" ||
                  p.state === "rewriting";
                return renderItem(
                  `grabber:${p.id}`,
                  p.name,
                  Globe,
                  p.assets_downloaded > 0 ? p.assets_downloaded : undefined,
                  () => onSelectFilter({ kind: "grabber", projectId: p.id }),
                  running
                );
              })}
          </div>
        </div>

        {/* Queues */}
        <div>
          {!collapsed && (
            <div className="mb-1 flex items-center justify-between px-2.5">
              <span className="text-[10.5px] font-semibold uppercase tracking-wider text-[var(--text-muted)]">
                {t("sidebar.queues")}
              </span>
              <button
                type="button"
                onClick={onNewQueue}
                title={t("sidebar.newQueue")}
                className="rounded p-0.5 text-[var(--text-muted)] hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)]"
              >
                <Plus className="h-3.5 w-3.5" strokeWidth={1.6} />
              </button>
            </div>
          )}
          <div className="space-y-0.5">
            {queues.map((q) =>
              renderItem(
                `queue:${q.id}`,
                q.name,
                q.id === "main" ? ListOrdered : FolderKanban,
                counts.byQueue[q.id] ?? 0,
                () => onSelectFilter({ kind: "queue", value: q.id }),
                q.running
              )
            )}
          </div>
        </div>
      </div>

      {/* Bottom collapse toggle */}
      <div className="border-t border-[var(--border-subtle)] p-2">
        <button
          type="button"
          onClick={onToggleCollapse}
          title={collapsed ? t("sidebar.expand") : t("sidebar.collapse")}
          className="flex w-full items-center justify-center rounded-md py-1.5 text-[var(--text-muted)] transition-colors hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)]"
        >
          {collapsed ? (
            <ChevronRight className="h-4 w-4 rtl:rotate-180" strokeWidth={1.5} />
          ) : (
            <ChevronLeft className="h-4 w-4 rtl:rotate-180" strokeWidth={1.5} />
          )}
        </button>
      </div>
    </aside>
  );
};
