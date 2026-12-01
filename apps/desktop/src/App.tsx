import React, { Suspense, useCallback, useDeferredValue, useEffect, useMemo, useRef, useState } from "react";
import { AnimatePresence } from "motion/react";
import { readText, writeText } from "@tauri-apps/plugin-clipboard-manager";
import { enable as enableAutostart, disable as disableAutostart } from "@tauri-apps/plugin-autostart";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import type {
  AddDownloadParams,
  AppSettings,
  BackdropMode,
  CategoryKind,
  CategoryRule,
  DownloadSummary,
  GrabberProject,
  MediaToolKind,
  MediaToolsStatus,
  PostQueueAction,
  QueueConfig,
  ServerEvent,
  SyncTrackedUrl,
  ThemeMode,
  ToolsInstallProgressEvent,
} from "@zing/protocol";
import { applyAccentToDocument, DEFAULT_ACCENT_HEX } from "./lib/accent";
import {
  api,
  isTauriRuntime,
  listen,
  subscribeEngineEvents,
  type AppUpdateInfo,
  type AppUpdateProgress,
  type UnlistenFn,
} from "./lib/ipc";
import { resolveReducedMotion } from "./lib/motion";
import { telemetryStore } from "./lib/telemetryStore";
import { I18nProvider, normalizeLocale, SUPPORTED_LOCALES, type LocaleCode } from "./i18n";
import { Titlebar } from "./components/Titlebar";
import { Sidebar, type SidebarFilter } from "./components/Sidebar";
import {
  DEFAULT_TOOLBAR_ORDER,
  Toolbar,
  type StatusFilter,
  type ToolbarButtonId,
} from "./components/Toolbar";
import { DownloadTable, type SortColumn, type SortDir } from "./components/DownloadTable";
import {
  DownloadCompleteToast,
  MissingToolsBanner,
  PostActionBanner,
  UpdateAvailableBanner,
} from "./components/Overlays";

const InspectorDrawer = React.lazy(() =>
  import("./components/InspectorDrawer").then((m) => ({ default: m.InspectorDrawer }))
);
const AddDownloadModal = React.lazy(() =>
  import("./components/AddDownloadModal").then((m) => ({ default: m.AddDownloadModal }))
);
const ZipPreviewModal = React.lazy(() =>
  import("./components/ZipPreviewModal").then((m) => ({ default: m.ZipPreviewModal }))
);
const RefreshAddressModal = React.lazy(() =>
  import("./components/RefreshAddressModal").then((m) => ({ default: m.RefreshAddressModal }))
);
const BatchModal = React.lazy(() =>
  import("./components/BatchModal").then((m) => ({ default: m.BatchModal }))
);
const SchedulerModal = React.lazy(() =>
  import("./components/SchedulerModal").then((m) => ({ default: m.SchedulerModal }))
);
const SettingsModal = React.lazy(() =>
  import("./components/SettingsModal").then((m) => ({ default: m.SettingsModal }))
);
const GrabberWizardModal = React.lazy(() =>
  import("./components/GrabberWizardModal").then((m) => ({ default: m.GrabberWizardModal }))
);
const GrabberProjectsView = React.lazy(() =>
  import("./components/GrabberProjectsView").then((m) => ({ default: m.GrabberProjectsView }))
);

const DEFAULT_SETTINGS: AppSettings = {
  theme: "system",
  accent_hex: DEFAULT_ACCENT_HEX,
  locale: "en",
  backdrop_mode: "auto",
  reduced_motion: "system",
  default_save_dir: "",
  default_connections: 8,
  global_speed_limit_bps: null,
  auto_route_categories: true,
  default_proxy: null,
  antivirus: {
    enabled: false,
    executable_path: null,
    args_template: ["-Scan", "-ScanType", "3", "-File", "{file}"],
    quarantine_on_detect: true,
    timeout_secs: 120,
  },
  capture_extensions: [],
  bypass_domains: [],
  clipboard_watcher: false,
  show_drop_basket: false,
  show_complete_dialog: true,
  close_to_tray: true,
  launch_on_startup: false,
  toolbar_items: [...DEFAULT_TOOLBAR_ORDER],
  ffmpeg_path: null,
  ytdlp_path: null,
  quickjs_path: null,
  ytdlp_enabled: true,
};

function sanitizeToolbarOrder(raw: string[] | undefined): ToolbarButtonId[] {
  if (!raw || raw.length === 0) return [...DEFAULT_TOOLBAR_ORDER];
  const valid = new Set<string>(DEFAULT_TOOLBAR_ORDER);
  const filtered = raw.filter((x): x is ToolbarButtonId => valid.has(x));
  return filtered.length > 0 ? filtered : [...DEFAULT_TOOLBAR_ORDER];
}

const UI_STATE_STORAGE_KEY = "zing.uiState.v1";

interface PersistedUiState {
  sidebarCollapsed: boolean;
  sidebarFilter: SidebarFilter;
  statusFilter: StatusFilter;
  sortCol: SortColumn;
  sortDir: SortDir;
  inspectedId: string | null;
}

const VALID_STATUS_FILTERS = new Set<string>([
  "all",
  "queued",
  "probing",
  "downloading",
  "paused",
  "error",
  "merging",
  "scanning",
  "completed",
]);
const VALID_SORT_COLS = new Set<string>([
  "filename",
  "size",
  "status",
  "speed",
  "eta",
  "queue",
  "created",
]);

function loadSavedUiState(): PersistedUiState {
  const defaults: PersistedUiState = {
    sidebarCollapsed: false,
    sidebarFilter: { kind: "view", value: "all" },
    statusFilter: "all",
    sortCol: "created",
    sortDir: "desc",
    inspectedId: null,
  };
  try {
    const raw = localStorage.getItem(UI_STATE_STORAGE_KEY);
    if (!raw) return defaults;
    const parsed = JSON.parse(raw) as Partial<PersistedUiState> | null;
    if (!parsed || typeof parsed !== "object") return defaults;

    const sf = parsed.sidebarFilter;
    let sidebarFilter: SidebarFilter = defaults.sidebarFilter;
    if (sf && typeof sf === "object") {
      if (
        sf.kind === "view" &&
        (sf.value === "all" || sf.value === "unfinished" || sf.value === "finished")
      ) {
        sidebarFilter = { kind: "view", value: sf.value };
      } else if (
        sf.kind === "category" &&
        typeof sf.value === "string" &&
        ["compressed", "documents", "music", "programs", "video", "general"].includes(sf.value)
      ) {
        sidebarFilter = { kind: "category", value: sf.value as CategoryKind };
      } else if (sf.kind === "queue" && typeof sf.value === "string" && sf.value.length > 0) {
        sidebarFilter = { kind: "queue", value: sf.value };
      } else if (sf.kind === "grabber") {
        sidebarFilter = {
          kind: "grabber",
          projectId: typeof sf.projectId === "string" ? sf.projectId : null,
        };
      }
    }

    return {
      sidebarCollapsed:
        typeof parsed.sidebarCollapsed === "boolean"
          ? parsed.sidebarCollapsed
          : defaults.sidebarCollapsed,
      sidebarFilter,
      statusFilter:
        typeof parsed.statusFilter === "string" && VALID_STATUS_FILTERS.has(parsed.statusFilter)
          ? (parsed.statusFilter as StatusFilter)
          : defaults.statusFilter,
      sortCol:
        typeof parsed.sortCol === "string" && VALID_SORT_COLS.has(parsed.sortCol)
          ? (parsed.sortCol as SortColumn)
          : defaults.sortCol,
      sortDir: parsed.sortDir === "asc" || parsed.sortDir === "desc" ? parsed.sortDir : "desc",
      inspectedId: typeof parsed.inspectedId === "string" ? parsed.inspectedId : null,
    };
  } catch {
    return defaults;
  }
}

export const App: React.FC = () => {
  const initialUi = useMemo(() => loadSavedUiState(), []);
  const [downloads, setDownloads] = useState<DownloadSummary[]>([]);
  const [queues, setQueues] = useState<QueueConfig[]>([]);
  const [categories, setCategories] = useState<CategoryRule[]>([]);
  const [grabberProjects, setGrabberProjects] = useState<GrabberProject[]>([]);
  const [syncItems, setSyncItems] = useState<SyncTrackedUrl[]>([]);
  const [settings, setSettings] = useState<AppSettings>(DEFAULT_SETTINGS);
  const [effectiveTheme, setEffectiveTheme] = useState<"dark" | "light">("dark");
  const [basketVisible, setBasketVisible] = useState(false);

  // Navigation & table UI state (rehydrated seamlessly across close-to-tray destroy/reopen)
  const [sidebarCollapsed, setSidebarCollapsed] = useState(initialUi.sidebarCollapsed);
  const [sidebarFilter, setSidebarFilter] = useState<SidebarFilter>(initialUi.sidebarFilter);
  const [statusFilter, setStatusFilter] = useState<StatusFilter>(initialUi.statusFilter);
  const [search, setSearch] = useState("");
  const [sortCol, setSortCol] = useState<SortColumn>(initialUi.sortCol);
  const [sortDir, setSortDir] = useState<SortDir>(initialUi.sortDir);
  const [selectedIds, setSelectedIds] = useState<Set<string>>(new Set());
  const [inspectedId, setInspectedId] = useState<string | null>(initialUi.inspectedId);

  useEffect(() => {
    try {
      const stateToSave: PersistedUiState = {
        sidebarCollapsed,
        sidebarFilter,
        statusFilter,
        sortCol,
        sortDir,
        inspectedId,
      };
      localStorage.setItem(UI_STATE_STORAGE_KEY, JSON.stringify(stateToSave));
    } catch {}
  }, [sidebarCollapsed, sidebarFilter, statusFilter, sortCol, sortDir, inspectedId]);

  // Modals & Overlays
  const [addModalUrl, setAddModalUrl] = useState<string | null>(null);
  const [zipPreviewUrl, setZipPreviewUrl] = useState<string | null>(null);
  const [refreshItem, setRefreshItem] = useState<DownloadSummary | null>(null);
  const [showBatch, setShowBatch] = useState(false);
  const [showScheduler, setShowScheduler] = useState(false);
  const [showSettings, setShowSettings] = useState(false);
  const [showGrabberWizard, setShowGrabberWizard] = useState(false);
  const [editingGrabberProject, setEditingGrabberProject] = useState<GrabberProject | null>(null);
  const [completedToast, setCompletedToast] = useState<DownloadSummary | null>(null);
  const [postActionAlert, setPostActionAlert] = useState<{
    queueId: string;
    action: PostQueueAction;
    graceSecs: number;
  } | null>(null);
  const [toolsStatus, setToolsStatus] = useState<MediaToolsStatus | null>(null);
  const [toolsInstalling, setToolsInstalling] = useState(false);
  const [toolsInstallProgress, setToolsInstallProgress] =
    useState<ToolsInstallProgressEvent | null>(null);
  const [toolsInstallError, setToolsInstallError] = useState<string | null>(null);
  const [toolsBannerDismissed, setToolsBannerDismissed] = useState<boolean>(() => {
    try {
      return localStorage.getItem("zing.toolsBannerDismissed") === "1";
    } catch {
      return false;
    }
  });
  const [availableUpdate, setAvailableUpdate] = useState<AppUpdateInfo | null>(null);
  const [updateInstalling, setUpdateInstalling] = useState(false);
  const [updateProgress, setUpdateProgress] = useState<AppUpdateProgress | null>(null);
  const [updateError, setUpdateError] = useState<string | null>(null);

  const searchInputRef = useRef<HTMLInputElement | null>(null);
  const settingsRef = useRef(settings);
  settingsRef.current = settings;

  const locale: LocaleCode = normalizeLocale(settings.locale);

  // Apply theme, native DWM Mica/Acrylic/Solid, accent tokens, RTL dir, and reduced-motion attribute
  const syncVisualTokens = useCallback(
    async (nextSettings: AppSettings, invokeNative = true) => {
      const prefersDark =
        typeof window !== "undefined" &&
        window.matchMedia("(prefers-color-scheme: dark)").matches;
      let effTheme: "dark" | "light" =
        nextSettings.theme === "dark" || nextSettings.theme === "light"
          ? nextSettings.theme
          : prefersDark
          ? "dark"
          : "light";
      let effBackdrop: string =
        nextSettings.backdrop_mode === "solid"
          ? "solid"
          : nextSettings.backdrop_mode === "acrylic"
          ? "acrylic"
          : "mica";

      if (invokeNative && isTauriRuntime()) {
        try {
          const res = await api.applyAppearance(
            nextSettings.theme,
            nextSettings.backdrop_mode
          );
          effTheme = res.effective_theme;
          effBackdrop = res.effective_backdrop;
        } catch {}
      }

      setEffectiveTheme(effTheme);
      document.documentElement.setAttribute("data-theme", effTheme);
      document.documentElement.setAttribute("data-backdrop", effBackdrop);
      applyAccentToDocument(nextSettings.accent_hex || DEFAULT_ACCENT_HEX, effTheme);

      const osReduced = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
      const isReduced = resolveReducedMotion(nextSettings.reduced_motion, osReduced);
      document.documentElement.setAttribute("data-reduced-motion", String(isReduced));

      const locInfo =
        SUPPORTED_LOCALES.find((l) => l.code === normalizeLocale(nextSettings.locale)) ??
        SUPPORTED_LOCALES[0];
      document.documentElement.lang = locInfo.code;
      document.documentElement.dir = locInfo.dir;

      try {
        localStorage.setItem("zing.theme", nextSettings.theme);
        localStorage.setItem("zing.backdrop", effBackdrop);
      } catch {}
    },
    []
  );

  // Hydrate initial state from zing-core + subscribe to reliable events & coalesced telemetry
  useEffect(() => {
    if (!isTauriRuntime()) {
      syncVisualTokens(DEFAULT_SETTINGS, false);
      return;
    }

    let cancelled = false;
    const unlisteners: Array<() => void> = [];

    const boot = async () => {
      try {
        const [dlRes, qRes, catRes, setRes, basketVis, grabRes, syncRes, tStatus] =
          await Promise.all([
            api.listDownloads(),
            api.listQueues(),
            api.listCategories(),
            api.getSettings(),
            api.isBasketVisible(),
            api.listGrabberProjects().catch(() => ({ projects: [] })),
            api.listSyncItems().catch(() => ({ items: [] })),
            api.getToolsStatus().catch(() => null),
          ]);
        if (cancelled) return;
        setDownloads(dlRes.items);
        setQueues(qRes.queues);
        setCategories(catRes.categories);
        setSettings(setRes);
        setBasketVisible(basketVis);
        setGrabberProjects(grabRes.projects);
        setSyncItems(syncRes.items);
        if (tStatus) setToolsStatus(tStatus);
        await syncVisualTokens(setRes, true);
      } catch (err) {
        console.error("Failed to hydrate Zing desktop state:", err);
      }

      // Non-blocking, one-time-per-launch GitHub Releases check (cached across tray reopen).
      api
        .checkAppUpdate(false)
        .then((res) => {
          if (!cancelled && res.update && !res.dismissed) {
            setAvailableUpdate(res.update);
          }
        })
        .catch(() => {});

      // Reliable discrete engine events
      await subscribeEngineEvents((evt: ServerEvent) => {
        switch (evt.topic) {
          case "evt.item_added":
            setDownloads((prev) => [
              evt.payload.item,
              ...prev.filter((d) => d.id !== evt.payload.item.id),
            ]);
            telemetryStore.wakePoll();
            break;
          case "evt.state_changed": {
            const updated = evt.payload.item;
            setDownloads((prev) => {
              const exists = prev.some((d) => d.id === updated.id);
              if (!exists) return [updated, ...prev];
              return prev.map((d) => (d.id === updated.id ? updated : d));
            });
            telemetryStore.wakePoll();
            if (updated.state === "completed") {
              telemetryStore.snapItem(
                updated.id,
                1,
                updated.total_bytes ?? updated.downloaded_bytes,
                updated.total_bytes,
                0
              );
              if (settingsRef.current.show_complete_dialog) {
                setCompletedToast(updated);
              }
            } else if (updated.state === "paused" || updated.state === "error") {
              const ratio =
                updated.total_bytes && updated.total_bytes > 0
                  ? updated.downloaded_bytes / updated.total_bytes
                  : 0;
              telemetryStore.snapItem(
                updated.id,
                ratio,
                updated.downloaded_bytes,
                updated.total_bytes,
                0
              );
            }
            break;
          }
          case "evt.item_removed": {
            const removedSet = new Set(evt.payload.ids);
            for (const id of evt.payload.ids) telemetryStore.clearItem(id);
            setDownloads((prev) => prev.filter((d) => !removedSet.has(d.id)));
            setSelectedIds((prev) => {
              const next = new Set(prev);
              for (const id of evt.payload.ids) next.delete(id);
              return next;
            });
            setInspectedId((prev) => (prev && removedSet.has(prev) ? null : prev));
            break;
          }
          case "evt.queue_updated":
            setQueues((prev) => {
              const exists = prev.some((q) => q.id === evt.payload.queue.id);
              return exists
                ? prev.map((q) => (q.id === evt.payload.queue.id ? evt.payload.queue : q))
                : [...prev, evt.payload.queue];
            });
            break;
          case "evt.post_queue_action_pending":
            setPostActionAlert({
              queueId: evt.payload.queue_id,
              action: evt.payload.action,
              graceSecs: evt.payload.grace_secs,
            });
            break;
          case "evt.grabber_updated":
            setGrabberProjects((prev) => {
              const p = evt.payload.project;
              const exists = prev.some((x) => x.id === p.id);
              return exists ? prev.map((x) => (x.id === p.id ? p : x)) : [p, ...prev];
            });
            break;
          case "evt.sync_updated":
            setSyncItems((prev) => {
              const s = evt.payload.item;
              const exists = prev.some((x) => x.id === s.id);
              return exists ? prev.map((x) => (x.id === s.id ? s : x)) : [s, ...prev];
            });
            break;
          case "evt.tools_install_progress":
            setToolsInstallProgress(evt.payload);
            if (evt.payload.stage === "error" && evt.payload.error) {
              setToolsInstallError(evt.payload.error);
            }
            break;
          default:
            break;
        }
      });

      if (cancelled) return;

      // Visibility-gated pull-polling telemetry (10 Hz default, 16.7 Hz when inspected, 0 Hz idle/hidden)
      const stopTelemetryPoll = telemetryStore.startPolling((inspected) =>
        api.pollTelemetry(inspected, true)
      );
      unlisteners.push(stopTelemetryPoll);

      const register = async (promise: Promise<UnlistenFn>) => {
        const unlisten = await promise;
        if (cancelled) {
          unlisten();
        } else {
          unlisteners.push(unlisten);
        }
      };

      // Native shell events (Drop Basket, Clipboard Watcher, Tray toggles)
      await register(
        listen<boolean>("zing://basket-visibility", (ev) => {
          setBasketVisible(ev.payload);
          setSettings((s) => ({ ...s, show_drop_basket: ev.payload }));
        })
      );
      await register(
        listen<boolean>("zing://clipboard-watcher-changed", (ev) => {
          setSettings((s) => ({ ...s, clipboard_watcher: ev.payload }));
        })
      );
      await register(
        listen<string[]>("zing://clipboard-urls", (ev) => {
          if (ev.payload.length === 1) {
            setAddModalUrl(ev.payload[0]);
          } else if (ev.payload.length > 1) {
            api
              .addBatch(
                ev.payload.map((u) => ({ url: u, start_mode: "queue" })),
                "main"
              )
              .catch(() => {});
          }
        })
      );
      await register(
        listen<string[]>("zing://dropped-urls", (ev) => {
          if (ev.payload.length === 1) {
            setAddModalUrl(ev.payload[0]);
          } else if (ev.payload.length > 1) {
            // Multiple dropped URLs -> enqueue batch cleanly
            api
              .addBatch(
                ev.payload.map((u) => ({ url: u, start_mode: "queue" })),
                "main"
              )
              .catch(() => {});
          }
        })
      );
      await register(
        listen<string>("zing://ui-action", (ev) => {
          if (ev.payload === "add_url") setAddModalUrl("");
        })
      );
      await register(
        listen<void>("zing://resync", async () => {
          try {
            const [dlRes, qRes, grabRes, syncRes] = await Promise.all([
              api.listDownloads(),
              api.listQueues(),
              api.listGrabberProjects().catch(() => ({ projects: [] })),
              api.listSyncItems().catch(() => ({ items: [] })),
            ]);
            if (cancelled) return;
            setDownloads(dlRes.items);
            setQueues(qRes.queues);
            setGrabberProjects(grabRes.projects);
            setSyncItems(syncRes.items);
            telemetryStore.wakePoll();
          } catch {}
        })
      );
      await register(
        getCurrentWebview().onDragDropEvent((ev) => {
          if (ev.payload.type === "drop" && ev.payload.paths.length > 0) {
            api.dispatchDroppedPayload(null, ev.payload.paths).catch(() => {});
          }
        })
      );

      if (!cancelled) {
        await api.notifyMainReady().catch(() => {});
      }
    };

    boot();

    // Track OS dark/light theme switches live when in "system" mode
    const mq = window.matchMedia("(prefers-color-scheme: dark)");
    const onMqChange = () => {
      if (settingsRef.current.theme === "system") {
        syncVisualTokens(settingsRef.current, true);
      }
    };
    mq.addEventListener("change", onMqChange);

    return () => {
      cancelled = true;
      mq.removeEventListener("change", onMqChange);
      for (const u of unlisteners) u();
    };
  }, [syncVisualTokens]);

  // Persist & live-apply settings patch
  const handleUpdateSettings = useCallback(
    async (patch: Partial<AppSettings>) => {
      const prev = settingsRef.current;
      const merged: AppSettings = { ...prev, ...patch };
      const visualChanged =
        patch.theme !== undefined ||
        patch.backdrop_mode !== undefined ||
        patch.accent_hex !== undefined ||
        patch.reduced_motion !== undefined ||
        patch.locale !== undefined;
      const nativeBackdropChanged =
        patch.theme !== undefined || patch.backdrop_mode !== undefined;

      if (isTauriRuntime()) {
        try {
          const persisted = await api.updateSettings(patch);
          setSettings(persisted);

          if (visualChanged) {
            await syncVisualTokens(persisted, nativeBackdropChanged);
          }

          if (patch.show_drop_basket !== undefined) {
            await api.setBasketVisible(persisted.show_drop_basket).catch(() => {});
            setBasketVisible(persisted.show_drop_basket);
          }

          if (patch.launch_on_startup !== undefined) {
            try {
              if (persisted.launch_on_startup) await enableAutostart();
              else await disableAutostart();
            } catch {}
          }
          return;
        } catch (err) {
          console.error("Failed to save settings:", err);
          setSettings(prev);
          if (visualChanged) {
            await syncVisualTokens(prev, nativeBackdropChanged);
          }
          throw err;
        }
      }

      setSettings(merged);
      if (visualChanged) {
        await syncVisualTokens(merged, nativeBackdropChanged);
      }
    },
    [syncVisualTokens]
  );

  const hasActiveDownloads = useMemo(
    () =>
      downloads.some(
        (d) =>
          d.state === "downloading" ||
          d.state === "probing" ||
          d.state === "merging" ||
          d.state === "scanning"
      ),
    [downloads]
  );

  // Sync active download presence & inspected ID cleanly with pull-polling telemetry
  useEffect(() => {
    telemetryStore.setPollingContext(hasActiveDownloads, inspectedId);
    if (!isTauriRuntime()) return;
    api
      .setTelemetryMode(inspectedId ? "interactive_60hz" : "balanced_30hz", inspectedId)
      .catch(() => {});
  }, [hasActiveDownloads, inspectedId]);

  // Pause CSS shimmer/indeterminate animations when window is hidden/occluded
  useEffect(() => {
    const syncVisibilityAttr = () => {
      document.documentElement.setAttribute("data-window-inactive", String(document.hidden));
    };
    syncVisibilityAttr();
    document.addEventListener("visibilitychange", syncVisibilityAttr);
    return () => document.removeEventListener("visibilitychange", syncVisibilityAttr);
  }, []);

  const handleToggleInspect = useCallback((id: string) => {
    setInspectedId((prev) => (prev === id ? null : id));
  }, []);

  const handleInstallAppUpdate = useCallback(async () => {
    if (!availableUpdate || updateInstalling) return;
    if (!availableUpdate.can_auto_install) {
      await api.openExternalUrl(availableUpdate.release_url).catch(() => {});
      return;
    }
    setUpdateInstalling(true);
    setUpdateError(null);
    setUpdateProgress({ stage: "downloading", downloaded_bytes: 0, total_bytes: null });
    try {
      await api.installAppUpdate((prog) => {
        setUpdateProgress(prog);
      });
    } catch (err) {
      setUpdateError(String(err));
      setUpdateInstalling(false);
    }
  }, [availableUpdate, updateInstalling]);

  const handleDismissAppUpdate = useCallback(() => {
    if (!availableUpdate || updateInstalling) return;
    api.dismissAppUpdate(availableUpdate.latest_version).catch(() => {});
    setAvailableUpdate(null);
    setUpdateError(null);
  }, [availableUpdate, updateInstalling]);

  const deferredSearch = useDeferredValue(search);

  // Filtered + sorted download items
  const counts = useMemo(() => {
    const byCategory: Record<CategoryKind, number> = {
      compressed: 0,
      documents: 0,
      music: 0,
      programs: 0,
      video: 0,
      general: 0,
    };
    const byQueue: Record<string, number> = {};
    let unfinished = 0;
    let finished = 0;
    for (const d of downloads) {
      if (d.state === "completed") finished++;
      else unfinished++;
      byCategory[d.category] = (byCategory[d.category] ?? 0) + 1;
      byQueue[d.queue_id] = (byQueue[d.queue_id] ?? 0) + 1;
    }
    return { all: downloads.length, unfinished, finished, byCategory, byQueue };
  }, [downloads]);

  const filteredDownloads = useMemo(() => {
    const q = deferredSearch.trim().toLowerCase();
    const list = downloads.filter((d) => {
      if (sidebarFilter.kind === "view") {
        if (sidebarFilter.value === "unfinished" && d.state === "completed") return false;
        if (sidebarFilter.value === "finished" && d.state !== "completed") return false;
      } else if (sidebarFilter.kind === "category") {
        if (d.category !== sidebarFilter.value) return false;
      } else if (sidebarFilter.kind === "queue") {
        if (d.queue_id !== sidebarFilter.value) return false;
      }
      if (statusFilter !== "all" && d.state !== statusFilter) return false;
      if (q) {
        const hay = `${d.filename} ${d.url} ${d.category} ${d.queue_id}`.toLowerCase();
        if (!hay.includes(q)) return false;
      }
      return true;
    });

    const mult = sortDir === "asc" ? 1 : -1;
    list.sort((a, b) => {
      switch (sortCol) {
        case "filename":
          return a.filename.localeCompare(b.filename) * mult;
        case "size":
          return ((a.total_bytes ?? a.downloaded_bytes) - (b.total_bytes ?? b.downloaded_bytes)) * mult;
        case "status":
          return a.state.localeCompare(b.state) * mult;
        case "speed": {
          const aBps = telemetryStore.getItem(a.id)?.displayBps ?? a.speed_bps;
          const bBps = telemetryStore.getItem(b.id)?.displayBps ?? b.speed_bps;
          return (aBps - bBps) * mult;
        }
        case "eta": {
          const aEta = telemetryStore.getItem(a.id)?.displayEtaS ?? a.eta_seconds ?? Number.MAX_SAFE_INTEGER;
          const bEta = telemetryStore.getItem(b.id)?.displayEtaS ?? b.eta_seconds ?? Number.MAX_SAFE_INTEGER;
          return (aEta - bEta) * mult;
        }
        case "queue":
          return a.queue_id.localeCompare(b.queue_id) * mult;
        case "created":
        default:
          return (a.created_at_ms - b.created_at_ms) * mult;
      }
    });
    return list;
  }, [downloads, sidebarFilter, statusFilter, deferredSearch, sortCol, sortDir]);

  const handleOpenAddModal = useCallback(async (prefill?: string) => {
    if (prefill !== undefined) {
      setAddModalUrl(prefill);
      return;
    }
    let clipUrl = "";
    if (isTauriRuntime()) {
      try {
        const clip = (await readText())?.trim() ?? "";
        if (/^(https?|ftps?):\/\//i.test(clip)) {
          clipUrl = clip.split(/\s+/)[0];
        }
      } catch {}
    }
    setAddModalUrl(clipUrl);
  }, []);

  const hasOpenModal =
    addModalUrl !== null ||
    zipPreviewUrl !== null ||
    refreshItem !== null ||
    showBatch ||
    showScheduler ||
    showSettings ||
    showGrabberWizard;

  // Global keyboard shortcuts (Ctrl+N, Ctrl+F, Ctrl+A, Space, Delete, Escape)
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setAddModalUrl(null);
        setZipPreviewUrl(null);
        setRefreshItem(null);
        setShowBatch(false);
        setShowScheduler(false);
        setShowSettings(false);
        setShowGrabberWizard(false);
        setEditingGrabberProject(null);
        return;
      }

      if (hasOpenModal) return;

      const target = e.target as HTMLElement | null;
      const inInput = Boolean(
        target &&
          (target.tagName === "INPUT" ||
            target.tagName === "TEXTAREA" ||
            target.tagName === "SELECT" ||
            target.isContentEditable)
      );
      const onInteractiveControl = Boolean(target?.closest("button, a, [role='button']"));
      const inDownloadsTable = sidebarFilter.kind !== "grabber";

      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "n") {
        e.preventDefault();
        handleOpenAddModal();
      } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "f") {
        e.preventDefault();
        searchInputRef.current?.focus();
        searchInputRef.current?.select();
      } else if (
        inDownloadsTable &&
        !inInput &&
        (e.ctrlKey || e.metaKey) &&
        e.key.toLowerCase() === "a"
      ) {
        e.preventDefault();
        setSelectedIds(new Set(filteredDownloads.map((d) => d.id)));
      } else if (
        inDownloadsTable &&
        !inInput &&
        (e.key === "ArrowDown" || e.key === "ArrowUp") &&
        filteredDownloads.length > 0
      ) {
        e.preventDefault();
        const currentId = Array.from(selectedIds)[0];
        const idx = currentId ? filteredDownloads.findIndex((d) => d.id === currentId) : -1;
        const nextIdx =
          e.key === "ArrowDown"
            ? Math.min(filteredDownloads.length - 1, idx + 1)
            : Math.max(0, idx <= 0 ? 0 : idx - 1);
        setSelectedIds(new Set([filteredDownloads[nextIdx].id]));
      } else if (
        inDownloadsTable &&
        !inInput &&
        !onInteractiveControl &&
        e.key === " " &&
        selectedIds.size === 1
      ) {
        e.preventDefault();
        const only = Array.from(selectedIds)[0];
        setInspectedId((prev) => (prev === only ? null : only));
      } else if (inDownloadsTable && !inInput && e.key === "Delete" && selectedIds.size > 0) {
        e.preventDefault();
        api.removeDownloads(Array.from(selectedIds), false).catch(() => {});
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [filteredDownloads, selectedIds, handleOpenAddModal, hasOpenModal, sidebarFilter.kind]);

  const handleToolbarAction = (id: ToolbarButtonId) => {
    const ids = Array.from(selectedIds);
    switch (id) {
      case "add_url":
        handleOpenAddModal();
        break;
      case "resume":
        if (ids.length > 0) api.resumeDownloads(ids, true).catch(() => {});
        break;
      case "pause":
        if (ids.length > 0) api.pauseDownloads(ids).catch(() => {});
        break;
      case "stop_all":
        api.pauseAll().catch(() => {});
        break;
      case "delete":
        if (ids.length > 0) api.removeDownloads(ids, false).catch(() => {});
        break;
      case "batch":
        setShowBatch(true);
        break;
      case "scheduler":
        setShowScheduler(true);
        break;
      case "grabber":
        setSidebarFilter({ kind: "grabber", projectId: null });
        if (grabberProjects.length === 0) {
          setEditingGrabberProject(null);
          setShowGrabberWizard(true);
        }
        break;
      case "settings":
        setShowSettings(true);
        break;
    }
  };

  const handleResumeDownloads = useCallback((ids: string[]) => {
    api.resumeDownloads(ids, true).catch(() => {});
  }, []);

  const handlePauseDownloads = useCallback((ids: string[]) => {
    api.pauseDownloads(ids).catch(() => {});
  }, []);

  const handleRetryDownloads = useCallback((ids: string[]) => {
    api.retryDownloads(ids).catch(() => {});
  }, []);

  const handleOpenFolder = useCallback((item: DownloadSummary) => {
    api.revealInExplorer(item.id).catch(() => {});
  }, []);

  const inspectedItem = useMemo(
    () => (inspectedId ? downloads.find((d) => d.id === inspectedId) ?? null : null),
    [downloads, inspectedId]
  );

  const handleMainDrop = (e: React.DragEvent) => {
    e.preventDefault();
    const payload = [
      e.dataTransfer.getData("text/uri-list"),
      e.dataTransfer.getData("text/plain"),
    ]
      .filter(Boolean)
      .join("\n");
    if (payload.trim()) {
      const m = payload.match(/https?:\/\/[^\s"'<>]+|ftps?:\/\/[^\s"'<>]+/i);
      if (m) setAddModalUrl(m[0]);
    }
  };

  const handleRefreshToolsStatus = useCallback(async (checkUpdates = false) => {
    if (!isTauriRuntime()) return;
    const status = await api.getToolsStatus(checkUpdates).catch(() => null);
    if (status) setToolsStatus(status);
  }, []);

  const handleInstallTools = useCallback(async (tools: MediaToolKind[]) => {
    if (!isTauriRuntime() || tools.length === 0) return;
    setToolsInstalling(true);
    setToolsInstallError(null);
    setToolsInstallProgress({
      tool: tools[0],
      stage: "resolving",
      downloaded_bytes: 0,
      total_bytes: null,
      error: null,
    });
    try {
      const nextStatus = await api.installTools(tools);
      setToolsStatus(nextStatus);
      setToolsInstallProgress(null);
    } catch (err) {
      const msg =
        typeof err === "object" && err && "message" in err
          ? String((err as { message: string }).message)
          : String(err);
      if (!msg.toLowerCase().includes("cancel")) {
        setToolsInstallError(msg);
      }
      const nextStatus = await api.getToolsStatus().catch(() => null);
      if (nextStatus) setToolsStatus(nextStatus);
    } finally {
      setToolsInstalling(false);
    }
  }, []);

  const handleCancelToolsInstall = useCallback(async () => {
    if (!isTauriRuntime()) return;
    await api.cancelToolsInstall().catch(() => {});
  }, []);

  const handleDismissToolsBanner = useCallback(() => {
    setToolsBannerDismissed(true);
    setToolsInstallError(null);
    try {
      localStorage.setItem("zing.toolsBannerDismissed", "1");
    } catch {}
  }, []);

  return (
    <I18nProvider locale={locale}>
      <div
        onDragOver={(e) => e.preventDefault()}
        onDrop={handleMainDrop}
        className="flex h-full w-full flex-col overflow-hidden border border-[var(--border-window)] bg-[var(--bg-canvas)] text-[var(--text-primary)]"
      >
        <Titlebar
          search={search}
          onSearchChange={setSearch}
          searchInputRef={searchInputRef}
          theme={settings.theme}
          backdropMode={settings.backdrop_mode}
          accentHex={settings.accent_hex}
          locale={locale}
          reducedMotion={settings.reduced_motion}
          globalSpeedLimitBps={settings.global_speed_limit_bps}
          basketVisible={basketVisible}
          onChangeTheme={(theme: ThemeMode) => {
            handleUpdateSettings({ theme }).catch(() => {});
          }}
          onChangeBackdrop={(backdrop_mode: BackdropMode) => {
            handleUpdateSettings({ backdrop_mode }).catch(() => {});
          }}
          onChangeAccent={(accent_hex: string) => {
            handleUpdateSettings({ accent_hex }).catch(() => {});
          }}
          onChangeLocale={(loc: LocaleCode) => {
            handleUpdateSettings({ locale: loc }).catch(() => {});
          }}
          onSetGlobalSpeedLimit={async (bps) => {
            await api.setSpeedLimit(bps);
            await handleUpdateSettings({ global_speed_limit_bps: bps }).catch(() => {});
          }}
          onToggleBasket={async () => {
            const next = !basketVisible;
            if (isTauriRuntime()) {
              await api.setBasketVisible(next).catch(() => {});
            }
            setBasketVisible(next);
            await handleUpdateSettings({ show_drop_basket: next }).catch(() => {});
          }}
        />

        {availableUpdate && (
          <UpdateAvailableBanner
            update={availableUpdate}
            installing={updateInstalling}
            progress={updateProgress}
            error={updateError}
            onInstall={() => {
              handleInstallAppUpdate().catch(() => {});
            }}
            onOpenRelease={() => {
              api.openExternalUrl(availableUpdate.release_url).catch(() => {});
            }}
            onDismiss={handleDismissAppUpdate}
          />
        )}

        {postActionAlert && (
          <PostActionBanner
            queueId={postActionAlert.queueId}
            action={postActionAlert.action}
            graceSecs={postActionAlert.graceSecs}
            onCancel={async () => {
              await api.cancelPostAction(postActionAlert.queueId).catch(() => {});
              setPostActionAlert(null);
            }}
          />
        )}

        {toolsStatus && (!toolsBannerDismissed || toolsInstalling) && (
          <MissingToolsBanner
            status={toolsStatus}
            installing={toolsInstalling}
            progress={toolsInstallProgress}
            error={toolsInstallError}
            onInstallMissing={handleInstallTools}
            onCancel={handleCancelToolsInstall}
            onDismiss={handleDismissToolsBanner}
          />
        )}

        <div className="flex min-h-0 flex-1">
          <Sidebar
            collapsed={sidebarCollapsed}
            onToggleCollapse={() => setSidebarCollapsed((c) => !c)}
            activeFilter={sidebarFilter}
            onSelectFilter={setSidebarFilter}
            queues={queues}
            grabberProjects={grabberProjects}
            counts={counts}
            reducedMotion={settings.reduced_motion}
            onNewQueue={() => setShowScheduler(true)}
            onNewGrabberProject={() => {
              setEditingGrabberProject(null);
              setShowGrabberWizard(true);
            }}
          />

          <main className="flex min-w-0 flex-1 flex-col">
            <Toolbar
              visibleItems={sanitizeToolbarOrder(settings.toolbar_items)}
              onChangeVisibleItems={(items) => {
                handleUpdateSettings({ toolbar_items: items }).catch(() => {});
              }}
              hasSelection={selectedIds.size > 0}
              statusFilter={statusFilter}
              onChangeStatusFilter={setStatusFilter}
              reducedMotion={settings.reduced_motion}
              onAction={handleToolbarAction}
            />

            {sidebarFilter.kind === "grabber" ? (
              <Suspense fallback={null}>
              <GrabberProjectsView
                projects={grabberProjects}
                syncItems={syncItems}
                selectedProjectId={sidebarFilter.projectId ?? null}
                defaultSaveDir={settings.default_save_dir}
                reducedMotion={settings.reduced_motion}
                onNewProject={() => {
                  setEditingGrabberProject(null);
                  setShowGrabberWizard(true);
                }}
                onEditProject={(proj) => {
                  setEditingGrabberProject(proj);
                  setShowGrabberWizard(true);
                }}
                onRunProject={(id) => {
                  api.runGrabberProject(id, false).catch(() => {});
                }}
                onCancelProject={(id) => {
                  api.cancelGrabberProject(id).catch(() => {});
                }}
                onDeleteProject={async (id) => {
                  await api.deleteGrabberProject(id).catch(() => {});
                  setGrabberProjects((prev) => prev.filter((p) => p.id !== id));
                  if (sidebarFilter.projectId === id) {
                    setSidebarFilter({ kind: "grabber", projectId: null });
                  }
                }}
                onOpenFolder={(projectId) => {
                  api.revealGrabberFolder(projectId).catch(() => {});
                }}
                onAddSyncItem={async (item) => {
                  const res = await api.upsertSyncItem(item);
                  setSyncItems((prev) => [
                    res.item,
                    ...prev.filter((s) => s.id !== res.item.id),
                  ]);
                }}
                onRunSyncItem={async (id) => {
                  await api.runSyncItemNow(id);
                  const res = await api.listSyncItems().catch(() => null);
                  if (res) setSyncItems(res.items);
                }}
                onDeleteSyncItem={async (id) => {
                  await api.deleteSyncItem(id);
                  setSyncItems((prev) => prev.filter((s) => s.id !== id));
                }}
                onOpenBatch={() => setShowBatch(true)}
              />
              </Suspense>
            ) : (
              <DownloadTable
                items={filteredDownloads}
                queues={queues}
                selectedIds={selectedIds}
                inspectedId={inspectedId}
                sortCol={sortCol}
                sortDir={sortDir}
                reducedMotion={settings.reduced_motion}
                onChangeSort={(col) => {
                  if (sortCol === col) {
                    setSortDir((d) => (d === "asc" ? "desc" : "asc"));
                  } else {
                    setSortCol(col);
                    setSortDir(col === "filename" ? "asc" : "desc");
                  }
                }}
                onSelectionChange={setSelectedIds}
                onInspect={handleToggleInspect}
                onResume={handleResumeDownloads}
                onPause={handlePauseDownloads}
                onRetry={handleRetryDownloads}
                onRefreshAddress={(item) => setRefreshItem(item)}
                onOpenFile={(item) => api.openDownloadedFile(item.id).catch(() => {})}
                onOpenFolder={handleOpenFolder}
                onZipPreview={(item) => setZipPreviewUrl(item.url)}
                onTrackSync={async (item) => {
                  try {
                    const res = await api.upsertSyncItem({
                      id: "",
                      url: item.url,
                      filename: item.filename,
                      save_dir: item.save_dir,
                      queue_id: "sync",
                      sync: {
                        enabled: true,
                        frequency: "daily",
                        last_sync_ms: item.completed_at_ms ?? Date.now(),
                        next_sync_ms: null,
                      },
                      last_etag: item.etag,
                      last_modified: item.last_modified,
                      last_content_length: item.total_bytes,
                      last_status: item.state === "completed" ? "unchanged" : "never",
                      last_error: null,
                      last_download_id: item.id,
                      created_at_ms: Date.now(),
                    });
                    setSyncItems((prev) => [
                      res.item,
                      ...prev.filter((s) => s.id !== res.item.id),
                    ]);
                    setSidebarFilter({ kind: "grabber", projectId: null });
                  } catch {}
                }}
                onMoveToQueue={(ids, qid) => api.moveToQueue(ids, qid).catch(() => {})}
                onCopyUrl={(item) => {
                  if (isTauriRuntime()) {
                    api
                      .suppressClipboardUrl(item.url)
                      .catch(() => {})
                      .finally(() => {
                        writeText(item.url).catch(() => {});
                      });
                  } else {
                    navigator.clipboard?.writeText(item.url).catch(() => {});
                  }
                }}
                onRemove={(ids, deleteFiles) =>
                  api.removeDownloads(ids, deleteFiles).catch(() => {})
                }
                onOpenAddModal={() => handleOpenAddModal()}
              />
            )}

            <Suspense fallback={null}>
              <AnimatePresence>
                {inspectedItem && (
                  <InspectorDrawer
                    key={inspectedItem.id}
                    item={inspectedItem}
                    queue={queues.find((q) => q.id === inspectedItem.queue_id)}
                    reducedMotion={settings.reduced_motion}
                    onClose={() => setInspectedId(null)}
                    onPause={() => api.pauseDownloads([inspectedItem.id]).catch(() => {})}
                    onResume={() => api.resumeDownloads([inspectedItem.id], true).catch(() => {})}
                    onOpenFile={() =>
                      api.openDownloadedFile(inspectedItem.id).catch(() => {})
                    }
                    onOpenFolder={() =>
                      api.revealInExplorer(inspectedItem.id).catch(() => {})
                    }
                    onUpdateQueuePostAction={async (q, action) => {
                      await api.upsertQueue({ ...q, post_action: action }).catch(() => {});
                      const updated = await api.listQueues().catch(() => null);
                      if (updated) setQueues(updated.queues);
                    }}
                  />
                )}
              </AnimatePresence>
            </Suspense>
          </main>
        </div>

        {/* Modals */}
        <Suspense fallback={null}>
          <AnimatePresence>
          {addModalUrl !== null && (
            <AddDownloadModal
              key="add-download-modal"
              initialUrl={addModalUrl}
              defaultSaveDir={settings.default_save_dir}
              defaultConnections={settings.default_connections}
              queues={queues}
              reducedMotion={settings.reduced_motion}
              onClose={() => setAddModalUrl(null)}
              onSubmitted={async (params: AddDownloadParams) => {
                await api.addDownload(params);
              }}
              onSubmittedBatch={async (
                items: AddDownloadParams[],
                queueId?: string,
                startImmediately?: boolean
              ) => {
                await api.addBatch(items, queueId);
                if (startImmediately) {
                  await api.startQueue(queueId ?? "main");
                }
              }}
              onOpenZipPreview={(u) => setZipPreviewUrl(u)}
            />
          )}

          {zipPreviewUrl && (
            <ZipPreviewModal
              key="zip-preview-modal"
              url={zipPreviewUrl}
              defaultSaveDir={settings.default_save_dir}
              reducedMotion={settings.reduced_motion}
              onClose={() => setZipPreviewUrl(null)}
            />
          )}

          {refreshItem && (
            <RefreshAddressModal
              key={`refresh-modal-${refreshItem.id}`}
              item={refreshItem}
              reducedMotion={settings.reduced_motion}
              onClose={() => setRefreshItem(null)}
              onRefreshed={(updated) => {
                setDownloads((prev) =>
                  prev.map((d) => (d.id === updated.id ? updated : d))
                );
              }}
            />
          )}

          {showBatch && (
            <BatchModal
              key="batch-modal"
              queues={queues}
              existingDownloads={downloads}
              reducedMotion={settings.reduced_motion}
              onClose={() => setShowBatch(false)}
              onBatchAdded={async () => {
                const res = await api.listDownloads().catch(() => null);
                if (res) setDownloads(res.items);
              }}
            />
          )}

          {showScheduler && (
            <SchedulerModal
              key="scheduler-modal"
              queues={queues}
              reducedMotion={settings.reduced_motion}
              onClose={() => setShowScheduler(false)}
              onRefreshQueues={async () => {
                const res = await api.listQueues().catch(() => null);
                if (res) setQueues(res.queues);
              }}
            />
          )}

          {showGrabberWizard && (
            <GrabberWizardModal
              key={editingGrabberProject?.id ?? "new-grabber-wizard"}
              initialProject={editingGrabberProject}
              defaultSaveDir={settings.default_save_dir}
              reducedMotion={settings.reduced_motion}
              onClose={() => {
                setShowGrabberWizard(false);
                setEditingGrabberProject(null);
              }}
              onSaveProject={async (project, runImmediately) => {
                const res = await api.upsertGrabberProject(project);
                setGrabberProjects((prev) => [
                  res.project,
                  ...prev.filter((p) => p.id !== res.project.id),
                ]);
                setSidebarFilter({ kind: "grabber", projectId: res.project.id });
                if (runImmediately) {
                  await api.runGrabberProject(res.project.id, false);
                }
              }}
            />
          )}

          {showSettings && (
            <SettingsModal
              key="settings-modal"
              settings={settings}
              effectiveTheme={effectiveTheme}
              categories={categories}
              toolsStatus={toolsStatus}
              toolsInstalling={toolsInstalling}
              toolsInstallProgress={toolsInstallProgress}
              toolsInstallError={toolsInstallError}
              onInstallTools={handleInstallTools}
              onCancelToolsInstall={handleCancelToolsInstall}
              onRefreshToolsStatus={handleRefreshToolsStatus}
              onUpdateFound={(info) => {
                setUpdateError(null);
                setAvailableUpdate(info);
              }}
              onClose={() => setShowSettings(false)}
              onUpdateSettings={async (patch) => {
                await handleUpdateSettings(patch);
                if (
                  patch.ffmpeg_path !== undefined ||
                  patch.ytdlp_path !== undefined ||
                  patch.quickjs_path !== undefined ||
                  patch.ytdlp_enabled !== undefined
                ) {
                  await handleRefreshToolsStatus();
                }
              }}
              onRefreshCategories={async () => {
                const res = await api.listCategories().catch(() => null);
                if (res) setCategories(res.categories);
              }}
            />
          )}

          {completedToast && (
            <DownloadCompleteToast
              key={`completed-toast-${completedToast.id}`}
              item={completedToast}
              reducedMotion={settings.reduced_motion}
              onOpenFile={() =>
                api.openDownloadedFile(completedToast.id).catch(() => {})
              }
              onOpenFolder={() =>
                api.revealInExplorer(completedToast.id).catch(() => {})
              }
              onDismiss={() => setCompletedToast(null)}
            />
          )}
        </AnimatePresence>
        </Suspense>
      </div>
    </I18nProvider>
  );
};
