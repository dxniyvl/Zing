import React, { Suspense, useCallback, useDeferredValue, useEffect, useMemo, useRef, useState } from "react";
import { AnimatePresence } from "motion/react";
import { readText, writeText } from "@tauri-apps/plugin-clipboard-manager";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import type {
  AddDownloadParams,
  AddDownloadPromptPayload,
  AppSettings,
  BackdropMode,
  BrowserIntegrationStatus,
  CategoryKind,
  CategoryRule,
  DownloadSummary,
  GrabberProject,
  MediaToolKind,
  MediaToolsStatus,
  PostQueueAction,
  QueueConfig,
  SeedingPolicy,
  ServerEvent,
  SyncTrackedUrl,
  ThemeMode,
  ToolsInstallProgressEvent,
  TorrentAssociationStatus,
} from "@zing/protocol";
import { applyAccentToDocument, DEFAULT_ACCENT_HEX } from "./lib/accent";
import {
  applyUiScaleToDocument,
  DEFAULT_UI_SCALE_PERCENT,
  effectiveBackdropForOs,
} from "./lib/appearance";
import {
  api,
  isTauriRuntime,
  listen,
  subscribeEngineEvents,
  type AppUpdateInfo,
  type AppUpdateProgress,
  type PickedTorrentFile,
  type UnlistenFn,
} from "./lib/ipc";
import { isMagnetUri, isTorrentUrlOrMagnet } from "./lib/format";
import { resolveReducedMotion } from "./lib/motion";
import { telemetryStore } from "./lib/telemetryStore";
import {
  hasActiveOrSeedingDownloads,
  mergeInitialDownloads,
  subscribeThenHydrate,
} from "./lib/bootSync";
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
  ActionErrorToast,
  DownloadCompleteToast,
  MissingToolsBanner,
  PostActionBanner,
  UpdateAvailableBanner,
} from "./components/Overlays";
import {
  BROWSER_PROMPT_OPT_OUT_KEY,
  BrowserConnectModal,
  shouldPromptBrowserConnect,
} from "./components/BrowserConnectModal";
import {
  TORRENT_ASSOC_PROMPT_OPT_OUT_KEY,
  TorrentAssocModal,
  shouldPromptTorrentAssociations,
} from "./components/TorrentAssocModal";

import type { TorrentPromptRequest } from "./components/TorrentPreviewModal";

const InspectorDrawer = React.lazy(() =>
  import("./components/InspectorDrawer").then((m) => ({ default: m.InspectorDrawer }))
);
const AddDownloadModal = React.lazy(() =>
  import("./components/AddDownloadModal").then((m) => ({ default: m.AddDownloadModal }))
);
const TorrentPreviewModal = React.lazy(() =>
  import("./components/TorrentPreviewModal").then((m) => ({ default: m.TorrentPreviewModal }))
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
  ui_scale_percent: DEFAULT_UI_SCALE_PERCENT,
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
  torrent: {
    default_seeding_policy: {
      mode: "seed_until_ratio",
      ratio_limit_percent: 100,
      time_limit_secs: 3600,
    },
    global_upload_limit_bps: null,
    listen_port: null,
    enable_dht: true,
    enable_pex: true,
    enable_upnp: true,
    max_peers_per_torrent: 50,
    clipboard_capture_magnets: true,
    sequential_default: false,
  },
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

export function enqueueTorrentPromptRequests(
  queue: TorrentPromptRequest[],
  incoming: TorrentPromptRequest[]
): TorrentPromptRequest[] {
  if (incoming.length === 0) return queue;
  return [...queue, ...incoming];
}

export function advanceTorrentPromptQueue(
  queue: TorrentPromptRequest[]
): TorrentPromptRequest[] {
  return queue.length <= 1 ? [] : queue.slice(1);
}

export function resolvePersistedInspectedId(
  inspectedId: string | null,
  downloads: DownloadSummary[]
): string | null {
  if (!inspectedId) return null;
  const target = downloads.find((d) => d.id === inspectedId);
  if (target?.ephemeral_session) return null;
  return inspectedId;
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
  const [windowsBuild, setWindowsBuild] = useState<number>(0);
  const windowsBuildRef = useRef<number>(0);
  const lastAppliedUiScaleRef = useRef<number>(DEFAULT_UI_SCALE_PERCENT);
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
        inspectedId: resolvePersistedInspectedId(inspectedId, downloads),
      };
      localStorage.setItem(UI_STATE_STORAGE_KEY, JSON.stringify(stateToSave));
    } catch {}
  }, [sidebarCollapsed, sidebarFilter, statusFilter, sortCol, sortDir, inspectedId, downloads]);

  // Modals & Overlays
  const [addModalPrompt, setAddModalPrompt] = useState<AddDownloadPromptPayload | null>(null);
  const [torrentPromptQueue, setTorrentPromptQueue] = useState<TorrentPromptRequest[]>([]);
  const torrentPrompt = torrentPromptQueue[0] ?? null;
  const enqueueTorrentPrompts = useCallback((reqs: TorrentPromptRequest[]) => {
    setTorrentPromptQueue((prev) => enqueueTorrentPromptRequests(prev, reqs));
  }, []);
  const [zipPreviewUrl, setZipPreviewUrl] = useState<string | null>(null);
  const [refreshItem, setRefreshItem] = useState<DownloadSummary | null>(null);
  const [showBatch, setShowBatch] = useState(false);
  const [showScheduler, setShowScheduler] = useState(false);
  const [scheduledDownloadsTick, setScheduledDownloadsTick] = useState(0);
  const [showSettings, setShowSettings] = useState(false);
  const [showGrabberWizard, setShowGrabberWizard] = useState(false);
  const [editingGrabberProject, setEditingGrabberProject] = useState<GrabberProject | null>(null);
  const [completedToast, setCompletedToast] = useState<DownloadSummary | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const actionErrorTimerRef = useRef<number | null>(null);
  const reportActionError = useCallback((err: unknown) => {
    const msg =
      err instanceof Error
        ? err.message
        : typeof err === "string"
        ? err
        : err && typeof err === "object" && "message" in err
        ? String((err as { message?: unknown }).message ?? "Operation failed")
        : "Operation failed";
    setActionError(msg);
    if (actionErrorTimerRef.current !== null) {
      window.clearTimeout(actionErrorTimerRef.current);
    }
    actionErrorTimerRef.current = window.setTimeout(() => {
      setActionError(null);
      actionErrorTimerRef.current = null;
    }, 6000);
  }, []);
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
  const [showBrowserPrompt, setShowBrowserPrompt] = useState(false);
  const [browserPromptStatus, setBrowserPromptStatus] =
    useState<BrowserIntegrationStatus | null>(null);
  const [browserPromptInstalling, setBrowserPromptInstalling] = useState(false);
  const [browserPromptError, setBrowserPromptError] = useState<string | null>(null);
  const [showTorrentAssocPrompt, setShowTorrentAssocPrompt] = useState(false);
  const [torrentAssocPromptStatus, setTorrentAssocPromptStatus] =
    useState<TorrentAssociationStatus | null>(null);
  const [torrentAssocInstalling, setTorrentAssocInstalling] = useState(false);
  const [torrentAssocError, setTorrentAssocError] = useState<string | null>(null);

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
      let effBackdrop: string = effectiveBackdropForOs(
        nextSettings.backdrop_mode,
        windowsBuildRef.current
      );

      if (invokeNative && isTauriRuntime()) {
        try {
          const res = await api.applyAppearance(
            nextSettings.theme,
            nextSettings.backdrop_mode
          );
          effTheme = res.effective_theme;
          effBackdrop = res.effective_backdrop;
          windowsBuildRef.current = res.windows_build;
          setWindowsBuild(res.windows_build);
        } catch {}
      }

      setEffectiveTheme(effTheme);
      document.documentElement.setAttribute("data-theme", effTheme);
      document.documentElement.setAttribute("data-backdrop", effBackdrop);
      applyAccentToDocument(nextSettings.accent_hex || DEFAULT_ACCENT_HEX, effTheme);
      applyUiScaleToDocument(nextSettings.ui_scale_percent, lastAppliedUiScaleRef);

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
      const eventTouchedDownloads = new Set<string>();
      const eventRemovedDownloads = new Set<string>();
      const handleEngineEvent = (evt: ServerEvent) => {
        if (cancelled) return;
        switch (evt.topic) {
          case "evt.item_added":
            eventRemovedDownloads.delete(evt.payload.item.id);
            eventTouchedDownloads.add(evt.payload.item.id);
            setDownloads((prev) => [
              evt.payload.item,
              ...prev.filter((d) => d.id !== evt.payload.item.id),
            ]);
            telemetryStore.wakePoll();
            break;
          case "evt.state_changed": {
            const updated = evt.payload.item;
            eventRemovedDownloads.delete(updated.id);
            eventTouchedDownloads.add(updated.id);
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
              if (settingsRef.current.show_complete_dialog && !updated.ephemeral_session) {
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
            for (const id of evt.payload.ids) {
              eventTouchedDownloads.delete(id);
              eventRemovedDownloads.add(id);
              telemetryStore.clearItem(id);
            }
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
          case "evt.scheduled_downloads_updated":
            setScheduledDownloadsTick((t) => t + 1);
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
      };

      let visualSyncPromise: Promise<void> | null = null;
      try {
        const stopEvents = await subscribeThenHydrate({
          subscribeEvents: subscribeEngineEvents,
          fetchSnapshot: async () => {
            const [dlRes, qRes, catRes, setRes, basketVis, grabRes, syncRes] =
              await Promise.all([
                api.listDownloads(),
                api.listQueues(),
                api.listCategories(),
                api.getSettings(),
                api.isBasketVisible(),
                api.listGrabberProjects().catch(() => ({ projects: [] })),
                api.listSyncItems().catch(() => ({ items: [] })),
              ]);
            return { dlRes, qRes, catRes, setRes, basketVis, grabRes, syncRes };
          },
          onEvent: handleEngineEvent,
          onSnapshot: ({ dlRes, qRes, catRes, setRes, basketVis, grabRes, syncRes }) => {
            setDownloads((prev) =>
              mergeInitialDownloads(
                dlRes.items,
                prev,
                eventTouchedDownloads,
                eventRemovedDownloads
              )
            );
            setQueues(qRes.queues);
            setCategories(catRes.categories);
            setSettings(setRes);
            setBasketVisible(basketVis);
            setGrabberProjects(grabRes.projects);
            setSyncItems(syncRes.items);
            visualSyncPromise = syncVisualTokens(setRes, true);
          },
          isCancelled: () => cancelled,
        });
        if (stopEvents) unlisteners.push(stopEvents);
      } catch (err) {
        console.error("Failed to hydrate Zing desktop state:", err);
      }

      // Non-blocking external tool probe (`yt-dlp` / `ffmpeg` / `qjs`) so subprocess checks
      // never stall initial window hydration or downloads list rendering.
      api
        .getToolsStatus()
        .then((tStatus) => {
          if (!cancelled && tStatus) {
            setToolsStatus(tStatus);
          }
        })
        .catch(() => {});

      // Non-blocking, one-time-per-launch GitHub Releases check (cached across tray reopen).
      api
        .checkAppUpdate(false)
        .then((res) => {
          if (!cancelled && res.update && !res.dismissed) {
            setAvailableUpdate(res.update);
          }
        })
        .catch(() => {});

      // Non-blocking first-run onboarding checks (Browser Integration first, then .torrent / magnet: associations).
      let browserPromptOptedOut = false;
      let torrentAssocOptedOut = false;
      try {
        browserPromptOptedOut = localStorage.getItem(BROWSER_PROMPT_OPT_OUT_KEY) === "1";
        torrentAssocOptedOut = localStorage.getItem(TORRENT_ASSOC_PROMPT_OPT_OUT_KEY) === "1";
      } catch {}
      if (!browserPromptOptedOut || !torrentAssocOptedOut) {
        Promise.all([
          browserPromptOptedOut
            ? Promise.resolve(null)
            : api.getBrowserIntegrationStatus().catch(() => null),
          torrentAssocOptedOut
            ? Promise.resolve(null)
            : api.getTorrentAssociationStatus().catch(() => null),
        ])
          .then(([browserStatus, assocStatus]) => {
            if (cancelled) return;
            if (shouldPromptBrowserConnect(browserStatus, browserPromptOptedOut)) {
              setBrowserPromptStatus(browserStatus);
              setShowBrowserPrompt(true);
            }
            if (shouldPromptTorrentAssociations(assocStatus, torrentAssocOptedOut)) {
              setTorrentAssocPromptStatus(assocStatus);
              setShowTorrentAssocPrompt(true);
            }
          })
          .catch(() => {});
      }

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
        listen<{ inputs: string[]; ephemeral_session?: boolean } | string[]>(
          "zing://open-torrent-inputs",
          (ev) => {
            const inputs = Array.isArray(ev.payload) ? ev.payload : ev.payload.inputs;
            const ephemeral_session = Array.isArray(ev.payload)
              ? false
              : Boolean(ev.payload.ephemeral_session);
            if (inputs.length > 0) {
              enqueueTorrentPrompts(inputs.map((input) => ({ input, ephemeral_session })));
            }
          }
        )
      );
      await register(
        listen<{ files: PickedTorrentFile[]; ephemeral_session?: boolean } | PickedTorrentFile[]>(
          "zing://open-torrent-files",
          (ev) => {
            const files = Array.isArray(ev.payload) ? ev.payload : ev.payload.files;
            const ephemeral_session = Array.isArray(ev.payload)
              ? false
              : Boolean(ev.payload.ephemeral_session);
            if (files.length > 0) {
              enqueueTorrentPrompts(
                files.map((f) => ({
                  torrent_base64: f.base64,
                  filename: f.filename,
                  ephemeral_session,
                }))
              );
            }
          }
        )
      );
      await register(
        listen<AddDownloadPromptPayload>("zing://open-add-download-prompt", (ev) => {
          if (ev.payload?.url) {
            setAddModalPrompt(ev.payload);
          }
        })
      );
      await register(
        listen<string[]>("zing://clipboard-urls", (ev) => {
          const torrents = ev.payload.filter(isTorrentUrlOrMagnet);
          const regular = ev.payload.filter((u) => !isTorrentUrlOrMagnet(u));
          if (torrents.length > 0) {
            enqueueTorrentPrompts(torrents.map((input) => ({ input })));
          }
          if (regular.length === 1 && torrents.length === 0) {
            setAddModalPrompt({ url: regular[0] });
          } else if (regular.length > (torrents.length > 0 ? 0 : 1)) {
            api
              .addBatch(
                regular.map((u) => ({ url: u, start_mode: "queue" })),
                "main"
              )
              .catch(() => {});
          }
        })
      );
      await register(
        listen<string[]>("zing://dropped-urls", (ev) => {
          const torrents = ev.payload.filter(isTorrentUrlOrMagnet);
          const regular = ev.payload.filter((u) => !isTorrentUrlOrMagnet(u));
          if (torrents.length > 0) {
            enqueueTorrentPrompts(torrents.map((input) => ({ input })));
          }
          if (regular.length === 1 && torrents.length === 0) {
            setAddModalPrompt({ url: regular[0] });
          } else if (regular.length > (torrents.length > 0 ? 0 : 1)) {
            // Multiple dropped URLs -> enqueue batch cleanly
            api
              .addBatch(
                regular.map((u) => ({ url: u, start_mode: "queue" })),
                "main"
              )
              .catch(() => {});
          }
        })
      );
      await register(
        listen<string>("zing://ui-action", (ev) => {
          if (ev.payload === "add_url") setAddModalPrompt({ url: "" });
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
            const liveIds = new Set(dlRes.items.map((d) => d.id));
            telemetryStore.reconcileItems(dlRes.items);
            setDownloads(dlRes.items);
            setSelectedIds((prev) => {
              const next = new Set<string>();
              for (const id of prev) {
                if (liveIds.has(id)) next.add(id);
              }
              return next.size === prev.size ? prev : next;
            });
            setInspectedId((prev) => (prev && !liveIds.has(prev) ? null : prev));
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

      if (!cancelled && visualSyncPromise) {
        await visualSyncPromise;
      }
      if (!cancelled) {
        await new Promise<void>((resolve) => window.setTimeout(resolve, 0));
      }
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
        patch.ui_scale_percent !== undefined ||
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
    () => hasActiveOrSeedingDownloads(downloads),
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

  const handleInstallAppUpdate = useCallback(async (overrideInfo?: AppUpdateInfo) => {
    const targetUpdate = overrideInfo ?? availableUpdate;
    if (!targetUpdate || updateInstalling) return;
    if (!targetUpdate.can_auto_install) {
      await api.openExternalUrl(targetUpdate.release_url).catch(() => {});
      return;
    }
    setUpdateInstalling(true);
    setUpdateError(null);
    setUpdateProgress({ stage: "downloading", downloaded_bytes: 0, total_bytes: null });
    try {
      await api.installAppUpdate((prog) => {
        setUpdateProgress(prog);
      });
      if (targetUpdate.is_portable) {
        setUpdateInstalling(false);
        setUpdateProgress(null);
        setAvailableUpdate(null);
      }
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
      if (isTorrentUrlOrMagnet(prefill)) {
        enqueueTorrentPrompts([{ input: prefill }]);
      } else {
        setAddModalPrompt({ url: prefill });
      }
      return;
    }
    let clipUrl = "";
    if (isTauriRuntime()) {
      try {
        const clip = (await readText())?.trim() ?? "";
        if (/^magnet:\?/i.test(clip)) {
          enqueueTorrentPrompts([{ input: clip.split(/\s+/)[0] }]);
          return;
        }
        if (/^(https?|ftps?):\/\//i.test(clip)) {
          const candidate = clip.split(/\s+/)[0];
          if (isTorrentUrlOrMagnet(candidate)) {
            enqueueTorrentPrompts([{ input: candidate }]);
            return;
          }
          clipUrl = candidate;
        }
      } catch {}
    }
    setAddModalPrompt({ url: clipUrl });
  }, [enqueueTorrentPrompts]);

  const hasOpenModal =
    addModalPrompt !== null ||
    torrentPrompt !== null ||
    zipPreviewUrl !== null ||
    refreshItem !== null ||
    showBatch ||
    showScheduler ||
    showSettings ||
    showGrabberWizard ||
    showBrowserPrompt ||
    showTorrentAssocPrompt;

  // Global keyboard shortcuts (Ctrl+N, Ctrl+F, Ctrl+A, Space, Delete, Escape)
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        if (showBrowserPrompt) {
          if (!browserPromptInstalling) {
            setShowBrowserPrompt(false);
            setBrowserPromptError(null);
          }
          return;
        }
        if (showTorrentAssocPrompt) {
          if (!torrentAssocInstalling) {
            setShowTorrentAssocPrompt(false);
            setTorrentAssocError(null);
          }
          return;
        }
        setAddModalPrompt(null);
        setTorrentPromptQueue((prev) => advanceTorrentPromptQueue(prev));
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
        api.removeDownloads(Array.from(selectedIds), false).catch(reportActionError);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [
    filteredDownloads,
    selectedIds,
    handleOpenAddModal,
    hasOpenModal,
    sidebarFilter.kind,
    showBrowserPrompt,
    browserPromptInstalling,
    showTorrentAssocPrompt,
    torrentAssocInstalling,
  ]);

  const handleToolbarAction = (id: ToolbarButtonId) => {
    const ids = Array.from(selectedIds);
    switch (id) {
      case "add_url":
        handleOpenAddModal();
        break;
      case "resume":
        if (ids.length > 0) api.resumeDownloads(ids, true).catch(reportActionError);
        break;
      case "pause":
        if (ids.length > 0) api.pauseDownloads(ids).catch(reportActionError);
        break;
      case "stop_all":
        api.pauseAll().catch(reportActionError);
        break;
      case "delete":
        if (ids.length > 0) api.removeDownloads(ids, false).catch(reportActionError);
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

  const handleResumeDownloads = useCallback(
    (ids: string[]) => {
      api.resumeDownloads(ids, true).catch(reportActionError);
    },
    [reportActionError]
  );

  const handlePauseDownloads = useCallback(
    (ids: string[]) => {
      api.pauseDownloads(ids).catch(reportActionError);
    },
    [reportActionError]
  );

  const handleRetryDownloads = useCallback(
    (ids: string[]) => {
      api.retryDownloads(ids).catch(reportActionError);
    },
    [reportActionError]
  );

  const handleStartSeeding = useCallback(
    async (id: string, policy?: SeedingPolicy) => {
      try {
        const updated = await api.startSeeding(id, policy);
        setDownloads((prev) => prev.map((d) => (d.id === updated.id ? updated : d)));
      } catch (err) {
        reportActionError(err);
      }
    },
    [reportActionError]
  );

  const handleStopSeeding = useCallback(
    async (id: string) => {
      try {
        const updated = await api.stopSeeding(id);
        setDownloads((prev) => prev.map((d) => (d.id === updated.id ? updated : d)));
      } catch (err) {
        reportActionError(err);
      }
    },
    [reportActionError]
  );

  const handleOpenFolder = useCallback(
    (item: DownloadSummary) => {
      api.revealInExplorer(item.id).catch(reportActionError);
    },
    [reportActionError]
  );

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
      const m = payload.match(/magnet:\?[^\s"'<>]+|https?:\/\/[^\s"'<>]+|ftps?:\/\/[^\s"'<>]+/i);
      if (m) {
        if (isTorrentUrlOrMagnet(m[0])) {
          enqueueTorrentPrompts([{ input: m[0] }]);
        } else {
          setAddModalPrompt({ url: m[0] });
        }
      }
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

  const formatPromptError = (err: unknown): string =>
    typeof err === "object" && err && "message" in err
      ? String((err as { message: string }).message)
      : String(err);

  const handleConfirmBrowserConnect = useCallback(async () => {
    if (!isTauriRuntime()) return;
    setBrowserPromptInstalling(true);
    setBrowserPromptError(null);
    try {
      const nextStatus = await api.installBrowserIntegration();
      setBrowserPromptStatus(nextStatus);
      setShowBrowserPrompt(false);
    } catch (err) {
      setBrowserPromptError(formatPromptError(err));
    } finally {
      setBrowserPromptInstalling(false);
    }
  }, []);

  const handleRemindLaterBrowserConnect = useCallback(() => {
    if (browserPromptInstalling) return;
    setBrowserPromptError(null);
    setShowBrowserPrompt(false);
  }, [browserPromptInstalling]);

  const handleOptOutBrowserConnect = useCallback(() => {
    if (browserPromptInstalling) return;
    try {
      localStorage.setItem(BROWSER_PROMPT_OPT_OUT_KEY, "1");
    } catch {}
    setBrowserPromptError(null);
    setShowBrowserPrompt(false);
  }, [browserPromptInstalling]);

  const handleConfirmTorrentAssoc = useCallback(async () => {
    if (!isTauriRuntime()) return;
    setTorrentAssocInstalling(true);
    setTorrentAssocError(null);
    try {
      const nextStatus = await api.registerTorrentAssociations();
      setTorrentAssocPromptStatus(nextStatus);
      setShowTorrentAssocPrompt(false);
    } catch (err) {
      setTorrentAssocError(formatPromptError(err));
    } finally {
      setTorrentAssocInstalling(false);
    }
  }, []);

  const handleRemindLaterTorrentAssoc = useCallback(() => {
    if (torrentAssocInstalling) return;
    setTorrentAssocError(null);
    setShowTorrentAssocPrompt(false);
  }, [torrentAssocInstalling]);

  const handleOptOutTorrentAssoc = useCallback(() => {
    if (torrentAssocInstalling) return;
    try {
      localStorage.setItem(TORRENT_ASSOC_PROMPT_OPT_OUT_KEY, "1");
    } catch {}
    setTorrentAssocError(null);
    setShowTorrentAssocPrompt(false);
  }, [torrentAssocInstalling]);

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
          windowsBuild={windowsBuild}
          accentHex={settings.accent_hex}
          locale={locale}
          reducedMotion={settings.reduced_motion}
          globalSpeedLimitBps={settings.global_speed_limit_bps}
          basketVisible={basketVisible}
          onChangeTheme={(theme: ThemeMode) => {
            handleUpdateSettings({ theme }).catch(reportActionError);
          }}
          onChangeBackdrop={(backdrop_mode: BackdropMode) => {
            handleUpdateSettings({ backdrop_mode }).catch(reportActionError);
          }}
          onChangeAccent={(accent_hex: string) => {
            handleUpdateSettings({ accent_hex }).catch(reportActionError);
          }}
          onChangeLocale={(loc: LocaleCode) => {
            handleUpdateSettings({ locale: loc }).catch(reportActionError);
          }}
          onSetGlobalSpeedLimit={async (bps) => {
            try {
              await api.setSpeedLimit(bps);
              await handleUpdateSettings({ global_speed_limit_bps: bps });
            } catch (err) {
              reportActionError(err);
            }
          }}
          onToggleBasket={async () => {
            const next = !basketVisible;
            if (isTauriRuntime()) {
              await api.setBasketVisible(next).catch(reportActionError);
            }
            setBasketVisible(next);
            await handleUpdateSettings({ show_drop_basket: next }).catch(reportActionError);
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
                  api.runGrabberProject(id, false).catch(reportActionError);
                }}
                onCancelProject={(id) => {
                  api.cancelGrabberProject(id).catch(reportActionError);
                }}
                onDeleteProject={async (id) => {
                  try {
                    await api.deleteGrabberProject(id);
                    setGrabberProjects((prev) => prev.filter((p) => p.id !== id));
                    if (sidebarFilter.projectId === id) {
                      setSidebarFilter({ kind: "grabber", projectId: null });
                    }
                  } catch (err) {
                    reportActionError(err);
                  }
                }}
                onOpenFolder={(projectId) => {
                  api.revealGrabberFolder(projectId).catch(reportActionError);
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
                onStartSeeding={handleStartSeeding}
                onStopSeeding={handleStopSeeding}
                onRefreshAddress={(item) => setRefreshItem(item)}
                onOpenFile={(item) => api.openDownloadedFile(item.id).catch(reportActionError)}
                onOpenFolder={handleOpenFolder}
                onZipPreview={(item) => setZipPreviewUrl(item.url)}
                onTrackSync={async (item) => {
                  if (item.ephemeral_session) return;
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
                  } catch (err) {
                    reportActionError(err);
                  }
                }}
                onMoveToQueue={(ids, qid) => api.moveToQueue(ids, qid).catch(reportActionError)}
                onCopyUrl={(item) => {
                  const textToCopy =
                    item.source_kind === "torrent" &&
                    !isMagnetUri(item.url) &&
                    item.torrent?.info_hash &&
                    item.torrent.info_hash !== "ephemeral"
                      ? `magnet:?xt=urn:btih:${item.torrent.info_hash}`
                      : item.url;
                  if (isTauriRuntime()) {
                    api
                      .suppressClipboardUrl(textToCopy)
                      .catch(() => {})
                      .finally(() => {
                        writeText(textToCopy).catch(reportActionError);
                      });
                  } else {
                    navigator.clipboard?.writeText(textToCopy).catch(reportActionError);
                  }
                }}
                onRemove={(ids, deleteFiles) =>
                  api.removeDownloads(ids, deleteFiles).catch(reportActionError)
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
                    queues={queues}
                    globalUploadLimitBps={settings.torrent.global_upload_limit_bps}
                    reducedMotion={settings.reduced_motion}
                    onClose={() => setInspectedId(null)}
                    onPause={() =>
                      api.pauseDownloads([inspectedItem.id]).catch(reportActionError)
                    }
                    onResume={() =>
                      api.resumeDownloads([inspectedItem.id], true).catch(reportActionError)
                    }
                    onOpenFile={() =>
                      api.openDownloadedFile(inspectedItem.id).catch(reportActionError)
                    }
                    onOpenFolder={() =>
                      api.revealInExplorer(inspectedItem.id).catch(reportActionError)
                    }
                    onUpdateQueuePostAction={async (q, action) => {
                      try {
                        await api.upsertQueue({ ...q, post_action: action });
                        const updated = await api.listQueues();
                        setQueues(updated.queues);
                      } catch (err) {
                        reportActionError(err);
                      }
                    }}
                    onMoveToQueue={(qid) =>
                      api.moveToQueue([inspectedItem.id], qid).catch(reportActionError)
                    }
                    onStartSeeding={(policy) => handleStartSeeding(inspectedItem.id, policy)}
                    onStopSeeding={() => handleStopSeeding(inspectedItem.id)}
                  />
                )}
              </AnimatePresence>
            </Suspense>
          </main>
        </div>

        {/* Modals */}
        <Suspense fallback={null}>
          <AnimatePresence>
          {addModalPrompt !== null && (
            <AddDownloadModal
              key="add-download-modal"
              initialUrl={addModalPrompt.url}
              initialPrompt={addModalPrompt}
              defaultSaveDir={settings.default_save_dir}
              defaultConnections={settings.default_connections}
              queues={queues}
              reducedMotion={settings.reduced_motion}
              onClose={() => setAddModalPrompt(null)}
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
              onOpenTorrentPreview={(req) => enqueueTorrentPrompts([req])}
            />
          )}

          {torrentPrompt && (
            <TorrentPreviewModal
              key={`torrent-preview-modal-${torrentPrompt.input ?? torrentPrompt.filename ?? "file"}-${torrentPromptQueue.length}`}
              target={torrentPrompt}
              defaultSaveDir={settings.default_save_dir}
              defaultTorrentSettings={settings.torrent}
              queues={queues}
              reducedMotion={settings.reduced_motion}
              onClose={() => setTorrentPromptQueue((prev) => advanceTorrentPromptQueue(prev))}
              onSubmitted={async (params: AddDownloadParams) => {
                await api.addDownload(params);
              }}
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
              refreshToken={scheduledDownloadsTick}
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
              windowsBuild={windowsBuild}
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
              updateInstalling={updateInstalling}
              onInstallUpdate={(info) => {
                setUpdateError(null);
                setAvailableUpdate(info);
                setShowSettings(false);
                handleInstallAppUpdate(info).catch(() => {});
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

          {showBrowserPrompt && (
            <BrowserConnectModal
              key="browser-connect-modal"
              status={browserPromptStatus}
              reducedMotion={settings.reduced_motion}
              installing={browserPromptInstalling}
              error={browserPromptError}
              onConfirm={() => {
                handleConfirmBrowserConnect().catch(() => {});
              }}
              onRemindLater={handleRemindLaterBrowserConnect}
              onOptOut={handleOptOutBrowserConnect}
            />
          )}

          {!showBrowserPrompt && showTorrentAssocPrompt && (
            <TorrentAssocModal
              key="torrent-assoc-modal"
              status={torrentAssocPromptStatus}
              reducedMotion={settings.reduced_motion}
              installing={torrentAssocInstalling}
              error={torrentAssocError}
              onConfirm={() => {
                handleConfirmTorrentAssoc().catch(() => {});
              }}
              onRemindLater={handleRemindLaterTorrentAssoc}
              onOptOut={handleOptOutTorrentAssoc}
            />
          )}

          {completedToast && (
            <DownloadCompleteToast
              key={`completed-toast-${completedToast.id}`}
              item={completedToast}
              reducedMotion={settings.reduced_motion}
              onOpenFile={() =>
                api.openDownloadedFile(completedToast.id).catch(reportActionError)
              }
              onOpenFolder={() =>
                api.revealInExplorer(completedToast.id).catch(reportActionError)
              }
              onDismiss={() => setCompletedToast(null)}
            />
          )}

          {actionError && (
            <ActionErrorToast
              key="action-error-toast"
              message={actionError}
              reducedMotion={settings.reduced_motion}
              onDismiss={() => setActionError(null)}
            />
          )}
        </AnimatePresence>
        </Suspense>
      </div>
    </I18nProvider>
  );
};
