import { Channel, invoke } from "@tauri-apps/api/core";
import { emit, listen, type UnlistenFn } from "@tauri-apps/api/event";
import type {
  AddDownloadParams,
  AppearanceState,
  AppSettings,
  BatchPreviewItem,
  BrowserIntegrationStatus,
  BrowserTarget,
  CategoryRule,
  CreateScheduledDownloadParams,
  DownloadInspectorDetail,
  DownloadSummary,
  Ef2Entry,
  GrabberAsset,
  GrabberProject,
  GrabberRunReport,
  LinkRefreshWatcherInfo,
  MediaManifestSummary,
  MediaPlaylistSummary,
  MediaStreamKind,
  MediaToolKind,
  MediaToolsStatus,
  ProbeResult,
  ProgressTick,
  QueueConfig,
  ScheduledDownload,
  SeedingPolicy,
  ServerEvent,
  SyncCheckOutcome,
  SyncTrackedUrl,
  SystemPingResult,
  TelemetryMode,
  TorrentAssociationStatus,
  TorrentPreview,
  ZipArchivePreview,
  ZipEntryInfo,
} from "@zing/protocol";

export interface PickedTorrentFile {
  filename: string;
  base64: string;
}

export interface AutostartStatus {
  supported: boolean;
  registered: boolean;
  matches_current_exe: boolean;
  disabled_by_task_manager: boolean;
  command: string | null;
}

export interface AppUpdateInfo {
  current_version: string;
  latest_version: string;
  tag_name: string;
  release_url: string;
  installer_filename: string | null;
  installer_url: string | null;
  installer_sha256: string | null;
  is_portable: boolean;
  can_auto_install: boolean;
}

export interface AppUpdateCheckResult {
  current_version: string;
  update: AppUpdateInfo | null;
  dismissed: boolean;
  managed_by_store?: boolean;
}

export interface AppUpdateProgress {
  stage: string;
  downloaded_bytes: number;
  total_bytes: number | null;
}

export function isTauriRuntime(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

/** Direct in-process JSON-RPC call into `zing-core`. */
export async function rpcCall<T = unknown>(
  method: string,
  params?: Record<string, unknown>
): Promise<T> {
  return invoke<T>("rpc_call", { method, params: params ?? {} });
}

export const api = {
  ping: () => rpcCall<SystemPingResult>("system.ping"),

  getToolsStatus: (checkUpdates = false) =>
    rpcCall<MediaToolsStatus>(
      "tools.status",
      checkUpdates ? { check_updates: true } : {}
    ),

  installTools: (tools: MediaToolKind[]) =>
    rpcCall<MediaToolsStatus>("tools.install", { tools }),

  cancelToolsInstall: () => rpcCall<{ cancelled: boolean }>("tools.cancel"),

  listDownloads: (params?: {
    filter_state?: string;
    category?: string;
    queue_id?: string;
    search?: string;
    limit?: number;
  }) => rpcCall<{ items: DownloadSummary[]; next_cursor: string | null }>("download.list", params),

  getDownload: (id: string) => rpcCall<{ item: DownloadSummary }>("download.get", { id }),

  inspectDownload: (id: string) => rpcCall<DownloadInspectorDetail>("download.inspect", { id }),

  probeDownload: (url: string) => rpcCall<ProbeResult>("download.probe", { url }),

  probeMediaManifest: (
    url: string,
    stream_type?: MediaStreamKind,
    session_token?: string | null,
    ephemeral_session?: boolean
  ) =>
    rpcCall<MediaManifestSummary>("media.probe_manifest", {
      url,
      ...(stream_type ? { stream_type } : {}),
      ...(session_token ? { session_token } : {}),
      ...(ephemeral_session ? { ephemeral_session: true } : {}),
    }),

  probeMediaPlaylist: (url: string, ephemeral_session?: boolean) =>
    rpcCall<MediaPlaylistSummary>("media.probe_playlist", {
      url,
      ...(ephemeral_session ? { ephemeral_session: true } : {}),
    }),

  addDownload: (params: AddDownloadParams) =>
    rpcCall<{ item: DownloadSummary }>(
      "download.add",
      params as unknown as Record<string, unknown>
    ),

  addBatch: (items: AddDownloadParams[], queue_id?: string) =>
    rpcCall<{ added_ids: string[]; items: DownloadSummary[] }>("download.add_batch", {
      items,
      queue_id,
    }),

  pauseDownloads: (ids: string[]) => rpcCall<{ updated: string[] }>("download.pause", { ids }),

  resumeDownloads: (ids: string[], force = true) =>
    rpcCall<{ updated: string[] }>("download.resume", { ids, force }),

  retryDownloads: (ids: string[]) => rpcCall<{ updated: string[] }>("download.retry", { ids }),

  pauseAll: () => rpcCall<{ updated: string[] }>("download.pause_all"),

  resumeAll: () => rpcCall<{ updated: string[] }>("download.resume_all"),

  removeDownloads: (ids: string[], delete_files = false) =>
    rpcCall<{ removed: string[] }>("download.remove", { ids, delete_files }),

  moveToQueue: (ids: string[], queue_id: string) =>
    rpcCall<{ items: DownloadSummary[] }>("download.move_to_queue", { ids, queue_id }),

  refreshAddress: (id: string, new_url?: string, resume = true) =>
    rpcCall<{ item: DownloadSummary }>("download.refresh_address", { id, new_url, resume }),

  armLinkRefresh: (id: string) =>
    rpcCall<{ watcher: LinkRefreshWatcherInfo }>("download.arm_link_refresh", { id }),

  setSpeedLimit: (bps: number | null, id?: string) =>
    rpcCall<{ ok: true }>("download.set_speed_limit", id ? { id, bps } : { bps }),

  setConnections: (id: string, max_connections: number) =>
    rpcCall<{ ok: true }>("download.set_connections", { id, max_connections }),

  setTelemetryMode: (mode: TelemetryMode, inspected_id?: string | null) =>
    rpcCall<{ ok: true; mode: TelemetryMode }>("telemetry.set_mode", {
      mode,
      ...(inspected_id !== undefined ? { inspected_id } : {}),
    }),

  listQueues: () => rpcCall<{ queues: QueueConfig[] }>("queue.list"),

  upsertQueue: (queue: QueueConfig) =>
    rpcCall<{ queue: QueueConfig; ok: true }>(
      "queue.upsert",
      queue as unknown as Record<string, unknown>
    ),

  deleteQueue: (id: string) => rpcCall<{ ok: true }>("queue.delete", { id }),

  startQueue: (queue_id: string) =>
    rpcCall<{ queue: QueueConfig; started_ids: string[] }>("queue.start", { queue_id }),

  stopQueue: (queue_id: string) =>
    rpcCall<{ queue: QueueConfig | null; ok: true }>("queue.stop", { queue_id }),

  cancelPostAction: (queue_id: string) =>
    rpcCall<{ cancelled: boolean }>("queue.cancel_post_action", { queue_id }),

  listScheduledDownloads: (queue_id?: string) =>
    rpcCall<{ items: ScheduledDownload[] }>(
      "scheduler.list_downloads",
      queue_id ? { queue_id } : {}
    ),

  scheduleDownload: (params: CreateScheduledDownloadParams) =>
    rpcCall<{ item: ScheduledDownload }>(
      "scheduler.schedule_download",
      params as unknown as Record<string, unknown>
    ),

  cancelScheduledDownload: (id: string) =>
    rpcCall<{ ok: true }>("scheduler.cancel_download", { id }),

  getSettings: () => rpcCall<AppSettings>("settings.get"),

  updateSettings: (patch: Partial<AppSettings>) =>
    rpcCall<AppSettings>("settings.update", patch as Record<string, unknown>),

  listCategories: () => rpcCall<{ categories: CategoryRule[] }>("category.list"),

  upsertCategory: (rule: CategoryRule) =>
    rpcCall<{ ok: true }>("category.upsert", rule as unknown as Record<string, unknown>),

  deleteCategory: (id: string) => rpcCall<{ ok: true }>("category.delete", { id }),

  expandBatch: (pattern: string) =>
    rpcCall<{ items: BatchPreviewItem[] }>("batch.expand", { pattern }),

  parseEf2: (content: string) => rpcCall<{ entries: Ef2Entry[] }>("batch.parse_ef2", { content }),

  formatEf2: (entries: Ef2Entry[]) =>
    rpcCall<{ content: string }>("batch.format_ef2", { entries }),

  previewZip: (url: string) => rpcCall<ZipArchivePreview>("zip.preview", { url }),

  extractZipEntries: (
    url: string,
    entries: ZipEntryInfo[],
    dest_dir: string,
    preview_token?: string | null
  ) =>
    rpcCall<{ extracted_paths: string[] }>(
      "zip.extract",
      preview_token
        ? {
            preview_token,
            entry_indices: entries.map((e) => e.index),
            dest_dir,
          }
        : { url, entries, dest_dir }
    ),

  previewTorrent: (params: {
    input?: string | null;
    torrent_base64?: string | null;
    ephemeral_session?: boolean;
  }) => rpcCall<TorrentPreview>("torrent.preview", params as Record<string, unknown>),

  setTorrentFileSelection: (id: string, selected_indices: number[]) =>
    rpcCall<DownloadSummary>("torrent.set_file_selection", { id, selected_indices }),

  startSeeding: (id: string, seeding_policy?: SeedingPolicy | null) =>
    rpcCall<DownloadSummary>("torrent.start_seeding", {
      id,
      ...(seeding_policy !== undefined ? { seeding_policy } : {}),
    }),

  stopSeeding: (id: string) => rpcCall<DownloadSummary>("torrent.stop_seeding", { id }),

  setTorrentSeedingPolicy: (id: string, seeding_policy: SeedingPolicy) =>
    rpcCall<DownloadSummary>("torrent.set_seeding_policy", { id, seeding_policy }),

  listGrabberProjects: () => rpcCall<{ projects: GrabberProject[] }>("grabber.list"),

  upsertGrabberProject: (project: GrabberProject) =>
    rpcCall<{ project: GrabberProject }>(
      "grabber.upsert",
      project as unknown as Record<string, unknown>
    ),

  deleteGrabberProject: (id: string) => rpcCall<{ ok: true }>("grabber.delete", { id }),

  listGrabberAssets: (project_id: string) =>
    rpcCall<{ assets: GrabberAsset[] }>("grabber.assets", { project_id }),

  runGrabberProject: (id: string, wait = false) =>
    rpcCall<GrabberRunReport | { project: GrabberProject; started: true }>("grabber.run", {
      id,
      wait,
    }),

  cancelGrabberProject: (id: string) =>
    rpcCall<{ cancelled: boolean }>("grabber.cancel", { id }),

  listSyncItems: () => rpcCall<{ items: SyncTrackedUrl[] }>("sync.list"),

  upsertSyncItem: (item: SyncTrackedUrl) =>
    rpcCall<{ item: SyncTrackedUrl }>(
      "sync.upsert",
      item as unknown as Record<string, unknown>
    ),

  deleteSyncItem: (id: string) => rpcCall<{ ok: true }>("sync.delete", { id }),

  runSyncItemNow: (id: string) => rpcCall<SyncCheckOutcome>("sync.run_now", { id }),

  // Native desktop shell commands
  applyAppearance: (theme: string, backdropMode: string) =>
    invoke<AppearanceState>("apply_appearance", { theme, backdropMode }),

  setBasketVisible: (visible: boolean) => invoke<boolean>("set_basket_visible", { visible }),

  isBasketVisible: () => invoke<boolean>("is_basket_visible"),

  openMainWindow: (action?: string) => invoke<void>("open_main_window", { action: action ?? null }),

  notifyMainReady: () => invoke<void>("notify_main_ready"),

  pollTelemetry: (inspectedId: string | null, includeItems: boolean) =>
    invoke<ProgressTick>("poll_telemetry", { inspectedId, includeItems }),

  dispatchDroppedPayload: (rawText?: string | null, filePaths?: string[] | null) =>
    invoke<string[]>("dispatch_dropped_payload", {
      rawText: rawText ?? null,
      filePaths: filePaths ?? null,
    }),

  revealInExplorer: (downloadId: string) =>
    invoke<void>("reveal_in_explorer", { downloadId, grabberProjectId: null }),

  revealGrabberFolder: (grabberProjectId: string) =>
    invoke<void>("reveal_in_explorer", { downloadId: null, grabberProjectId }),

  openDownloadedFile: (downloadId: string) =>
    invoke<void>("open_downloaded_file", { downloadId }),

  setClipboardWatcher: (enabled: boolean) =>
    invoke<boolean>("set_clipboard_watcher", { enabled }),

  suppressClipboardUrl: (url: string) =>
    invoke<void>("suppress_clipboard_url", { url }),

  updateTrayTooltip: (tooltip: string) => invoke<void>("update_tray_tooltip", { tooltip }),

  pickAndReadBatchFile: () =>
    invoke<{ filename: string; content: string } | null>("pick_and_read_batch_file"),

  pickAndWriteEf2File: (content: string) =>
    invoke<boolean>("pick_and_write_ef2_file", { content }),

  pickAndReadTorrentFile: () =>
    invoke<PickedTorrentFile | null>("pick_and_read_torrent_file"),

  getTorrentAssociationStatus: () =>
    invoke<TorrentAssociationStatus>("get_torrent_association_status"),

  registerTorrentAssociations: () =>
    invoke<TorrentAssociationStatus>("register_torrent_associations"),

  unregisterTorrentAssociations: () =>
    invoke<TorrentAssociationStatus>("unregister_torrent_associations"),

  getAutostartStatus: () => invoke<AutostartStatus>("get_autostart_status"),

  setAutostartEnabled: (enabled: boolean) =>
    invoke<AutostartStatus>("set_autostart_enabled", { enabled }),

  getBrowserIntegrationStatus: () =>
    invoke<BrowserIntegrationStatus>("get_browser_integration_status"),

  installBrowserIntegration: (
    chromiumExtensionIds?: string[],
    browsers?: BrowserTarget[]
  ) =>
    invoke<BrowserIntegrationStatus>("install_browser_integration", {
      chromiumExtensionIds: chromiumExtensionIds ?? null,
      browsers: browsers ?? null,
    }),

  uninstallBrowserIntegration: () =>
    invoke<BrowserIntegrationStatus>("uninstall_browser_integration"),

  openExternalUrl: (url: string) => invoke<void>("open_external_url", { url }),

  checkAppUpdate: (force = false) =>
    invoke<AppUpdateCheckResult>("check_app_update", { force }),

  dismissAppUpdate: (version: string) =>
    invoke<void>("dismiss_app_update", { version }),

  installAppUpdate: (onProgress: (p: AppUpdateProgress) => void) => {
    const channel = new Channel<AppUpdateProgress>();
    channel.onmessage = onProgress;
    return invoke<void>("install_app_update", { onProgress: channel });
  },

  quitApp: () => invoke<void>("quit_app"),
};

export async function subscribeEngineEvents(
  handler: (event: ServerEvent) => void
): Promise<void> {
  const channel = new Channel<ServerEvent>();
  channel.onmessage = handler;
  await invoke("subscribe_events", { onEvent: channel });
}

export { emit, listen };
export type { UnlistenFn };
