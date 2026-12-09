import React, { useEffect, useRef, useState } from "react";
import { motion } from "motion/react";
import {
  CheckCircle2,
  Clock,
  Edit3,
  FolderOpen,
  Globe,
  Layers,
  Play,
  Plus,
  RefreshCw,
  Square,
  Trash2,
} from "lucide-react";
import type {
  GrabberAsset,
  GrabberProject,
  SyncFrequency,
  SyncTrackedUrl,
} from "@zing/protocol";
import { api } from "../lib/ipc";
import { formatBytes } from "../lib/format";
import { useI18n } from "../i18n";
import { useZingMotion } from "../lib/motion";
import { ZingSelect } from "./ZingSelect";

interface GrabberProjectsViewProps {
  projects: GrabberProject[];
  syncItems: SyncTrackedUrl[];
  selectedProjectId: string | null;
  defaultSaveDir: string;
  reducedMotion: string;
  onNewProject: () => void;
  onEditProject: (project: GrabberProject) => void;
  onRunProject: (id: string) => void;
  onCancelProject: (id: string) => void;
  onDeleteProject: (id: string) => void;
  onOpenFolder: (projectId: string) => void;
  onAddSyncItem: (item: SyncTrackedUrl) => Promise<void>;
  onRunSyncItem: (id: string) => Promise<void>;
  onDeleteSyncItem: (id: string) => Promise<void>;
  onOpenBatch: () => void;
}

export const GrabberProjectsView: React.FC<GrabberProjectsViewProps> = ({
  projects,
  syncItems,
  selectedProjectId,
  defaultSaveDir,
  reducedMotion,
  onNewProject,
  onEditProject,
  onRunProject,
  onCancelProject,
  onDeleteProject,
  onOpenFolder,
  onAddSyncItem,
  onRunSyncItem,
  onDeleteSyncItem,
  onOpenBatch,
}) => {
  const { t } = useI18n();
  const { snappy, reduced } = useZingMotion(reducedMotion);
  const [tab, setTab] = useState<"projects" | "sync">("projects");
  const [expandedId, setExpandedId] = useState<string | null>(selectedProjectId);
  const [assetsByProject, setAssetsByProject] = useState<Record<string, GrabberAsset[]>>({});

  // Quick add tracked URL form
  const [newSyncUrl, setNewSyncUrl] = useState("");
  const [newSyncFreq, setNewSyncFreq] = useState<SyncFrequency>("daily");
  const [syncBusyId, setSyncBusyId] = useState<string | null>(null);

  useEffect(() => {
    if (selectedProjectId) {
      setTab("projects");
      setExpandedId(selectedProjectId);
    }
  }, [selectedProjectId]);

  const lastAssetFetchRef = useRef<number>(0);

  useEffect(() => {
    if (!expandedId) return;
    let cancelled = false;
    const expandedProj = projects.find((p) => p.id === expandedId);
    const isRunning =
      expandedProj?.state === "crawling" ||
      expandedProj?.state === "downloading" ||
      expandedProj?.state === "rewriting";
    const elapsed = Date.now() - lastAssetFetchRef.current;
    const delay = isRunning && elapsed < 1000 ? 1000 - elapsed : 0;

    const timer = window.setTimeout(() => {
      if (cancelled) return;
      lastAssetFetchRef.current = Date.now();
      api
        .listGrabberAssets(expandedId)
        .then((res) => {
          if (!cancelled) {
            // Keep only the currently expanded project's assets in RAM to prevent unbounded growth.
            setAssetsByProject({ [expandedId]: res.assets });
          }
        })
        .catch(() => {});
    }, delay);

    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [expandedId, projects]);

  const handleTrackUrl = async (e: React.FormEvent) => {
    e.preventDefault();
    const trimmed = newSyncUrl.trim();
    if (!/^https?:\/\/[^/\s]+/i.test(trimmed)) return;
    await onAddSyncItem({
      id: "",
      url: trimmed,
      filename: null,
      save_dir: defaultSaveDir,
      queue_id: "sync",
      sync: {
        enabled: newSyncFreq !== "manual",
        frequency: newSyncFreq,
        last_sync_ms: null,
        next_sync_ms: null,
      },
      last_etag: null,
      last_modified: null,
      last_content_length: null,
      last_status: "never",
      last_error: null,
      last_download_id: null,
      created_at_ms: Date.now(),
    });
    setNewSyncUrl("");
  };

  const visibleProjects = selectedProjectId
    ? projects.filter((p) => p.id === selectedProjectId)
    : projects;

  const isRunning = (state: GrabberProject["state"]) =>
    state === "crawling" || state === "downloading" || state === "rewriting";

  return (
    <div className="flex min-h-0 flex-1 flex-col bg-[var(--surface-main)]">
      {/* Header bar */}
      <div className="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--border-subtle)] px-4 py-2.5">
        <div className="flex items-center gap-1 rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-card)] p-0.5">
          {(
            [
              ["projects", t("grabber.tabProjects"), projects.length],
              ["sync", t("grabber.tabPeriodicSync"), syncItems.length],
            ] as const
          ).map(([key, label, count]) => {
            const active = tab === key;
            return (
              <button
                key={key}
                type="button"
                onClick={() => setTab(key)}
                className={`relative rounded-md px-3 py-1 text-[11.5px] font-medium transition-colors ${
                  active ? "text-[var(--text-primary)]" : "text-[var(--text-secondary)]"
                }`}
              >
                {active && (
                  <motion.span
                    layoutId={reduced ? undefined : "grabber-view-tab-pill"}
                    transition={snappy}
                    className="pointer-events-none absolute inset-0 rounded-md border border-[var(--border-strong)] bg-[var(--accent-soft)]"
                  />
                )}
                <span className="relative z-10 flex items-center gap-1.5">
                  <span>{label}</span>
                  <span className="font-telemetry text-[10.5px] text-[var(--text-muted)]">
                    {count}
                  </span>
                </span>
              </button>
            );
          })}
        </div>

        <div className="flex items-center gap-2">
          <button
            type="button"
            onClick={onOpenBatch}
            className="flex items-center gap-1.5 rounded-lg border border-[var(--border-strong)] px-2.5 py-1.5 text-[11.5px] font-medium text-[var(--text-secondary)] hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)]"
          >
            <Layers className="h-3.5 w-3.5" />
            <span>{t("grabber.openBatch")}</span>
          </button>
          <button
            type="button"
            onClick={onNewProject}
            className="flex items-center gap-1.5 rounded-lg bg-[var(--accent)] px-3 py-1.5 text-[11.5px] font-semibold text-[var(--accent-contrast)] hover:opacity-90"
          >
            <Plus className="h-3.5 w-3.5" />
            <span>{t("grabber.newProject")}</span>
          </button>
        </div>
      </div>

      {/* Main Content */}
      <div className="flex-1 overflow-y-auto p-4">
        {tab === "projects" ? (
          visibleProjects.length === 0 ? (
            <div className="flex h-full flex-col items-center justify-center p-8 text-center">
              <div className="mb-3 flex h-12 w-12 items-center justify-center rounded-2xl border border-[var(--border-strong)] bg-[var(--surface-card)]">
                <Globe className="h-5 w-5 text-[var(--accent)]" strokeWidth={1.5} />
              </div>
              <h3 className="text-[15px] font-semibold text-[var(--text-primary)]">
                {t("grabber.title")}
              </h3>
              <p className="mt-1.5 max-w-md text-[12px] leading-relaxed text-[var(--text-secondary)]">
                {t("grabber.subtitle")}
              </p>
              <button
                type="button"
                onClick={onNewProject}
                className="mt-4 flex items-center gap-1.5 rounded-lg bg-[var(--accent)] px-4 py-2 text-[12px] font-semibold text-[var(--accent-contrast)] hover:opacity-90"
              >
                <Plus className="h-3.5 w-3.5" />
                <span>{t("grabber.newProject")}</span>
              </button>
            </div>
          ) : (
            <div className="space-y-3">
              {visibleProjects.map((proj) => {
                const running = isRunning(proj.state);
                const expanded = expandedId === proj.id;
                const assets = assetsByProject[proj.id] ?? [];
                return (
                  <div
                    key={proj.id}
                    className="overflow-hidden rounded-xl border border-[var(--border-subtle)] bg-[var(--surface-card)]"
                  >
                    <div className="flex flex-wrap items-center justify-between gap-3 px-4 py-3">
                      <button
                        type="button"
                        onClick={() => setExpandedId(expanded ? null : proj.id)}
                        className="min-w-0 flex-1 text-left"
                      >
                        <div className="flex items-center gap-2">
                          <span className="truncate text-[13.5px] font-semibold text-[var(--text-primary)]">
                            {proj.name}
                          </span>
                          <span
                            className={`rounded-md px-1.5 py-0.5 text-[10px] font-semibold uppercase tracking-wide ${
                              running
                                ? "bg-[var(--accent-soft)] text-[var(--accent)]"
                                : proj.state === "completed"
                                ? "bg-[var(--state-completed)]/15 text-[var(--state-completed)]"
                                : proj.state === "error"
                                ? "bg-[var(--state-error)]/15 text-[var(--state-error)]"
                                : "bg-[var(--border-subtle)] text-[var(--text-muted)]"
                            }`}
                          >
                            {proj.state}
                          </span>
                          {proj.sync.enabled && proj.sync.frequency !== "manual" && (
                            <span className="inline-flex items-center gap-1 rounded-md border border-[var(--border-subtle)] px-1.5 py-0.5 text-[10px] text-[var(--text-secondary)]">
                              <Clock className="h-2.5 w-2.5" />
                              {proj.sync.frequency}
                            </span>
                          )}
                        </div>
                        <div className="font-telemetry mt-0.5 truncate text-[11px] text-[var(--text-muted)]">
                          {proj.start_url}
                        </div>
                      </button>

                      {/* Telemetry counts */}
                      <div className="font-telemetry flex items-center gap-4 text-[11px] text-[var(--text-secondary)]">
                        <div>
                          <span className="text-[var(--text-muted)]">{t("grabber.pagesLabel")} </span>
                          <span className="text-[var(--text-primary)]">{proj.pages_crawled}</span>
                        </div>
                        <div>
                          <span className="text-[var(--text-muted)]">{t("grabber.savedLabel")} </span>
                          <span className="text-[var(--text-primary)]">
                            {proj.assets_downloaded}
                          </span>
                        </div>
                        {proj.assets_skipped_unchanged > 0 && (
                          <div>
                            <span className="text-[var(--text-muted)]">304 </span>
                            <span className="text-[var(--state-completed)]">
                              {proj.assets_skipped_unchanged}
                            </span>
                          </div>
                        )}
                      </div>

                      {/* Controls */}
                      <div className="flex items-center gap-1.5">
                        {running ? (
                          <button
                            type="button"
                            onClick={() => onCancelProject(proj.id)}
                            title={t("common.cancel")}
                            className="flex items-center gap-1 rounded-lg border border-[var(--state-error)]/40 bg-[var(--state-error)]/10 px-2.5 py-1 text-[11.5px] font-medium text-[var(--state-error)]"
                          >
                            <Square className="h-3 w-3" />
                            <span>{t("grabber.stop")}</span>
                          </button>
                        ) : (
                          <button
                            type="button"
                            onClick={() => onRunProject(proj.id)}
                            className="flex items-center gap-1 rounded-lg bg-[var(--accent)] px-2.5 py-1 text-[11.5px] font-semibold text-[var(--accent-contrast)] hover:opacity-90"
                          >
                            <Play className="h-3 w-3" />
                            <span>{t("grabber.runNow")}</span>
                          </button>
                        )}
                        <button
                          type="button"
                          onClick={() => onOpenFolder(proj.id)}
                          title={t("context.openFolder")}
                          className="rounded-lg border border-[var(--border-subtle)] p-1.5 text-[var(--text-secondary)] hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)]"
                        >
                          <FolderOpen className="h-3.5 w-3.5" />
                        </button>
                        <button
                          type="button"
                          onClick={() => onEditProject(proj)}
                          title="Edit"
                          className="rounded-lg border border-[var(--border-subtle)] p-1.5 text-[var(--text-secondary)] hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)]"
                        >
                          <Edit3 className="h-3.5 w-3.5" />
                        </button>
                        <button
                          type="button"
                          onClick={() => onDeleteProject(proj.id)}
                          title={t("common.delete")}
                          className="rounded-lg border border-[var(--border-subtle)] p-1.5 text-[var(--text-muted)] hover:border-[var(--state-error)]/40 hover:text-[var(--state-error)]"
                        >
                          <Trash2 className="h-3.5 w-3.5" />
                        </button>
                      </div>
                    </div>

                    {proj.last_error && (
                      <div className="border-t border-[var(--state-error)]/30 bg-[var(--state-error)]/10 px-4 py-1.5 text-[11px] text-[var(--state-error)]">
                        {proj.last_error}
                      </div>
                    )}

                    {expanded && (
                      <div className="border-t border-[var(--border-subtle)] bg-[var(--surface-main)] px-4 py-2.5 text-[11px]">
                        <div className="mb-2 flex flex-wrap items-center gap-3 text-[var(--text-muted)]">
                          <span>
                            Depth: <strong className="font-telemetry text-[var(--text-primary)]">{proj.max_depth}</strong>
                          </span>
                          <span>
                            {t("grabber.scopeLabel")}: <strong className="text-[var(--text-primary)]">{proj.domain_scope}</strong>
                          </span>
                          <span>
                            {t("grabber.threadsLabel")}: <strong className="font-telemetry text-[var(--text-primary)]">{proj.concurrency}</strong>
                          </span>
                          <span>
                            {t("grabber.delayLabel")}: <strong className="font-telemetry text-[var(--text-primary)]">{proj.request_delay_ms} ms</strong>
                          </span>
                          <span>
                            robots.txt:{" "}
                            <strong className="text-[var(--text-primary)]">
                              {proj.respect_robots_txt
                                ? t("grabber.robotsRespected")
                                : t("grabber.robotsIgnored")}
                            </strong>
                          </span>
                          {proj.rewrite_links_offline && (
                            <span className="text-[var(--accent)]">
                              {t("grabber.offlineRewriteBadge")}
                            </span>
                          )}
                        </div>
                        {assets.length > 0 ? (
                          <div className="max-h-[200px] overflow-y-auto rounded-lg border border-[var(--border-subtle)]">
                            <div className="divide-y divide-[var(--border-subtle)]">
                              {assets.slice(0, 150).map((a) => (
                                <div
                                  key={a.url}
                                  className="grid grid-cols-[1fr_140px_76px_96px] items-center gap-2 px-2.5 py-1"
                                >
                                  <span className="font-telemetry truncate text-[var(--text-secondary)]">
                                    {a.local_rel_path}
                                  </span>
                                  <span className="truncate text-[var(--text-muted)]">
                                    {a.content_type?.split(";")[0] ?? "--"}
                                  </span>
                                  <span className="font-telemetry text-right text-[var(--text-secondary)]">
                                    {formatBytes(a.size_bytes)}
                                  </span>
                                  <span
                                    className={`text-right font-medium ${
                                      a.status === "downloaded"
                                        ? "text-[var(--state-completed)]"
                                        : "text-[var(--text-muted)]"
                                    }`}
                                  >
                                    {a.status}
                                  </span>
                                </div>
                              ))}
                            </div>
                          </div>
                        ) : (
                          <div className="text-[var(--text-muted)]">
                            No crawled assets recorded yet. Click Run to start spidering.
                          </div>
                        )}
                      </div>
                    )}
                  </div>
                );
              })}
            </div>
          )
        ) : (
          /* Periodic URL Synchronization Tab */
          <div className="space-y-4">
            <form
              onSubmit={handleTrackUrl}
              className="flex flex-wrap items-center gap-2 rounded-xl border border-[var(--border-subtle)] bg-[var(--surface-card)] p-3"
            >
              <input
                type="url"
                value={newSyncUrl}
                onChange={(e) => setNewSyncUrl(e.target.value)}
                placeholder="https://example.com/releases/latest.zip"
                className="font-telemetry min-w-[240px] flex-1 rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-1.5 text-[12px] text-[var(--text-primary)]"
              />
              <ZingSelect
                value={newSyncFreq}
                onChange={(e) => setNewSyncFreq(e.target.value as SyncFrequency)}
                className="rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[12px] text-[var(--text-primary)]"
              >
                <option value="hourly">{t("sync.hourly")}</option>
                <option value="daily">{t("sync.daily")}</option>
                <option value="weekly">{t("sync.weekly")}</option>
                <option value="manual">{t("sync.manual")}</option>
              </ZingSelect>
              <button
                type="submit"
                className="flex items-center gap-1.5 rounded-lg bg-[var(--accent)] px-3 py-1.5 text-[12px] font-semibold text-[var(--accent-contrast)] hover:opacity-90"
              >
                <Plus className="h-3.5 w-3.5" />
                <span>{t("sync.trackUrl")}</span>
              </button>
            </form>

            {syncItems.length === 0 ? (
              <div className="rounded-xl border border-[var(--border-subtle)] bg-[var(--surface-card)] p-8 text-center text-[12px] text-[var(--text-muted)]">
                {t("sync.emptyHint")}
              </div>
            ) : (
              <div className="divide-y divide-[var(--border-subtle)] overflow-hidden rounded-xl border border-[var(--border-subtle)] bg-[var(--surface-card)]">
                {syncItems.map((item) => (
                  <div
                    key={item.id}
                    className="flex flex-wrap items-center justify-between gap-3 px-4 py-2.5 text-[12px]"
                  >
                    <div className="min-w-0 flex-1">
                      <div className="font-telemetry truncate text-[var(--text-primary)]">
                        {item.url}
                      </div>
                      <div className="mt-0.5 flex flex-wrap items-center gap-3 text-[11px] text-[var(--text-muted)]">
                        <span className="capitalize">Schedule: {item.sync.frequency}</span>
                        {item.last_etag && (
                          <span className="font-telemetry truncate max-w-[160px]">
                            ETag: {item.last_etag}
                          </span>
                        )}
                        {item.last_modified && <span>Modified: {item.last_modified}</span>}
                      </div>
                    </div>

                    <div className="flex items-center gap-2">
                      <span
                        className={`inline-flex items-center gap-1 rounded-md px-2 py-0.5 text-[11px] font-medium ${
                          item.last_status === "updated"
                            ? "bg-[var(--accent-soft)] text-[var(--accent)]"
                            : item.last_status === "unchanged"
                            ? "bg-[var(--state-completed)]/15 text-[var(--state-completed)]"
                            : item.last_status === "error"
                            ? "bg-[var(--state-error)]/15 text-[var(--state-error)]"
                            : "bg-[var(--border-subtle)] text-[var(--text-muted)]"
                        }`}
                      >
                        {item.last_status === "unchanged" && (
                          <CheckCircle2 className="h-3 w-3" />
                        )}
                        {item.last_status}
                      </span>

                      <button
                        type="button"
                        disabled={syncBusyId === item.id}
                        onClick={async () => {
                          setSyncBusyId(item.id);
                          try {
                            await onRunSyncItem(item.id);
                          } finally {
                            setSyncBusyId(null);
                          }
                        }}
                        className="flex items-center gap-1 rounded-lg border border-[var(--border-strong)] px-2.5 py-1 text-[11.5px] text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)] disabled:opacity-50"
                      >
                        <RefreshCw
                          className={`h-3 w-3 ${syncBusyId === item.id ? "animate-spin" : ""}`}
                        />
                        <span>{t("sync.syncNow")}</span>
                      </button>

                      <button
                        type="button"
                        onClick={() => onDeleteSyncItem(item.id)}
                        className="rounded-lg border border-[var(--border-subtle)] p-1.5 text-[var(--text-muted)] hover:text-[var(--state-error)]"
                      >
                        <Trash2 className="h-3.5 w-3.5" />
                      </button>
                    </div>
                  </div>
                ))}
              </div>
            )}
          </div>
        )}
      </div>
    </div>
  );
};
