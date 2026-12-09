import React, { useEffect, useRef, useState } from "react";
import { motion } from "motion/react";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import {
  AlertTriangle,
  ArrowDownUp,
  Check,
  CheckCircle2,
  Download,
  ExternalLink,
  FolderOpen,
  FolderTree,
  Globe,
  Info,
  Magnet,
  Palette,
  Puzzle,
  RefreshCw,
  Settings,
  Shield,
  X,
} from "lucide-react";
import zingLogo from "../assets/zing-icon.png";
import {
  clampListenPortOnBlur,
  clampRatioLimitOnBlur,
  clampTimeLimitOnBlur,
  formatRatioPercentDraft,
  parseListenPortDraft,
  parseRatioLimitDraft,
  parseTimeLimitDraft,
} from "../lib/numericDraft";
import type {
  AppSettings,
  BackdropMode,
  BrowserIntegrationStatus,
  CategoryRule,
  MediaToolKind,
  MediaToolSource,
  MediaToolsStatus,
  ProxyKind,
  ReducedMotionMode,
  SeedingMode,
  SystemPingResult,
  ThemeMode,
  ToolsInstallProgressEvent,
  TorrentAssociationStatus,
} from "@zing/protocol";
import { ACCENT_PRESETS, applyAccentToDocument, computeAccentTokens, normalizeHex } from "../lib/accent";
import {
  applyUiScaleToDocument,
  clampUiScalePercent,
  DEFAULT_UI_SCALE_PERCENT,
  isWindows10Build,
  MAX_UI_SCALE_PERCENT,
  MIN_UI_SCALE_PERCENT,
  UI_SCALE_STEP_PERCENT,
} from "../lib/appearance";
import { formatBytes } from "../lib/format";
import { SUPPORTED_LOCALES, useI18n, type LocaleCode } from "../i18n";
import { api, isTauriRuntime, type AppUpdateInfo, type AutostartStatus } from "../lib/ipc";
import { useZingMotion } from "../lib/motion";
import { getMissingTools, TOOL_META } from "./Overlays";
import { ZingSelect } from "./ZingSelect";

type SettingsTab = "appearance" | "general" | "categories" | "torrents" | "network" | "about";

interface SettingsModalProps {
  settings: AppSettings;
  effectiveTheme: "dark" | "light";
  windowsBuild?: number;
  categories: CategoryRule[];
  toolsStatus?: MediaToolsStatus | null;
  toolsInstalling?: boolean;
  toolsInstallProgress?: ToolsInstallProgressEvent | null;
  toolsInstallError?: string | null;
  onInstallTools?: (tools: MediaToolKind[]) => Promise<void>;
  onCancelToolsInstall?: () => Promise<void>;
  onRefreshToolsStatus?: (checkUpdates?: boolean) => Promise<void>;
  onUpdateFound?: (info: AppUpdateInfo) => void;
  updateInstalling?: boolean;
  onInstallUpdate?: (info: AppUpdateInfo) => void;
  onClose: () => void;
  onUpdateSettings: (patch: Partial<AppSettings>) => Promise<void>;
  onRefreshCategories: () => Promise<void>;
}

export const SettingsModal: React.FC<SettingsModalProps> = ({
  settings,
  effectiveTheme,
  windowsBuild = 0,
  categories,
  toolsStatus: externalToolsStatus,
  toolsInstalling = false,
  toolsInstallProgress = null,
  toolsInstallError = null,
  onInstallTools,
  onCancelToolsInstall,
  onRefreshToolsStatus,
  onUpdateFound,
  updateInstalling = false,
  onInstallUpdate,
  onClose,
  onUpdateSettings,
  onRefreshCategories,
}) => {
  const { t } = useI18n();
  const { snappy, silk, exit, reduced } = useZingMotion(settings.reduced_motion);
  const [tab, setTab] = useState<SettingsTab>("appearance");
  const initialSettingsRef = useRef<AppSettings>(structuredClone(settings));
  const [draft, setDraft] = useState<AppSettings>(() => structuredClone(settings));
  const [hexInput, setHexInput] = useState(settings.accent_hex);
  const accentTimerRef = useRef<number | null>(null);
  const uiScaleTimerRef = useRef<number | null>(null);
  const uiScaleRafRef = useRef<number | null>(null);
  const savedRef = useRef(false);
  const effectiveThemeRef = useRef(effectiveTheme);
  effectiveThemeRef.current = effectiveTheme;
  const isWin10 = isWindows10Build(windowsBuild);
  const [saving, setSaving] = useState(false);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [systemPing, setSystemPing] = useState<SystemPingResult | null>(null);
  const [browserStatus, setBrowserStatus] = useState<BrowserIntegrationStatus | null>(null);
  const [chromiumExtId, setChromiumExtId] = useState("");
  const [browserBusy, setBrowserBusy] = useState(false);
  const [browserMsg, setBrowserMsg] = useState<string | null>(null);
  const [torrentAssoc, setTorrentAssoc] = useState<TorrentAssociationStatus | null>(null);
  const [autostartStatus, setAutostartStatus] = useState<AutostartStatus | null>(null);
  const [assocBusy, setAssocBusy] = useState(false);
  const [assocError, setAssocError] = useState<string | null>(null);
  const [maxPeersInput, setMaxPeersInput] = useState<string>(() =>
    String(settings.torrent.max_peers_per_torrent)
  );
  const [listenPortInput, setListenPortInput] = useState<string>(() =>
    String(settings.torrent.listen_port ?? 0)
  );
  const [ratioLimitInput, setRatioLimitInput] = useState<string>(() =>
    formatRatioPercentDraft(settings.torrent.default_seeding_policy.ratio_limit_percent)
  );
  const [timeLimitInput, setTimeLimitInput] = useState<string>(() =>
    String(settings.torrent.default_seeding_policy.time_limit_secs)
  );

  const [localToolsStatus, setLocalToolsStatus] = useState<MediaToolsStatus | null>(
    externalToolsStatus ?? null
  );
  const [checkingToolsUpdates, setCheckingToolsUpdates] = useState(false);
  const effectiveToolsStatus = externalToolsStatus ?? localToolsStatus;
  const [updateChecking, setUpdateChecking] = useState(false);
  const [updateCheckStatus, setUpdateCheckStatus] = useState<{
    kind: "uptodate" | "available" | "error";
    text: string;
    updateInfo?: AppUpdateInfo;
  } | null>(null);

  useEffect(() => {
    if (!isTauriRuntime()) return;
    let cancelled = false;
    api
      .getBrowserIntegrationStatus()
      .then((s) => {
        if (!cancelled) setBrowserStatus(s);
      })
      .catch(() => {});
    api
      .getTorrentAssociationStatus()
      .then((s) => {
        if (!cancelled) setTorrentAssoc(s);
      })
      .catch(() => {});
    api
      .getAutostartStatus()
      .then((s) => {
        if (!cancelled) setAutostartStatus(s);
      })
      .catch(() => {});
    api
      .ping()
      .then((p) => {
        if (!cancelled) setSystemPing(p);
      })
      .catch(() => {});
    setCheckingToolsUpdates(true);
    const checkPromise = onRefreshToolsStatus
      ? onRefreshToolsStatus(true)
      : api.getToolsStatus(true).then((s) => {
          if (!cancelled) setLocalToolsStatus(s);
        });
    checkPromise
      .catch(() => {})
      .finally(() => {
        if (!cancelled) setCheckingToolsUpdates(false);
      });
    return () => {
      cancelled = true;
      if (accentTimerRef.current !== null) {
        window.clearTimeout(accentTimerRef.current);
        accentTimerRef.current = null;
      }
      if (uiScaleTimerRef.current !== null) {
        window.clearTimeout(uiScaleTimerRef.current);
        uiScaleTimerRef.current = null;
      }
      if (uiScaleRafRef.current !== null) {
        window.cancelAnimationFrame(uiScaleRafRef.current);
        uiScaleRafRef.current = null;
      }
      if (!savedRef.current) {
        applyAccentToDocument(initialSettingsRef.current.accent_hex, effectiveThemeRef.current);
      }
    };
  }, [onRefreshToolsStatus]);

  const handleInstallBrowsers = async () => {
    if (!isTauriRuntime()) return;
    setBrowserBusy(true);
    setBrowserMsg(null);
    try {
      const ids = chromiumExtId
        .split(",")
        .map((s) => s.trim())
        .filter(Boolean);
      const status = await api.installBrowserIntegration(ids.length > 0 ? ids : undefined);
      setBrowserStatus(status);
      setBrowserMsg(t("settings.browserInstalledMsg"));
    } catch (err) {
      setBrowserMsg(String(err));
    } finally {
      setBrowserBusy(false);
    }
  };

  const handleUninstallBrowsers = async () => {
    if (!isTauriRuntime()) return;
    setBrowserBusy(true);
    setBrowserMsg(null);
    try {
      const status = await api.uninstallBrowserIntegration();
      setBrowserStatus(status);
      setBrowserMsg(t("settings.browserUninstalledMsg"));
    } catch (err) {
      setBrowserMsg(String(err));
    } finally {
      setBrowserBusy(false);
    }
  };

  const previewTokens = computeAccentTokens(draft.accent_hex, effectiveTheme);

  const applyImmediateAppearance = async (patch: Partial<AppSettings>) => {
    setDraft((d) => ({ ...d, ...patch }));
    initialSettingsRef.current = { ...initialSettingsRef.current, ...patch };
    await onUpdateSettings(patch);
  };

  const handleHexChange = (raw: string) => {
    setHexInput(raw);
    const norm = normalizeHex(raw);
    if (norm) {
      setDraft((d) => ({ ...d, accent_hex: norm }));
      // Live preview in CSS at 60fps; persisted on Save (and reverted on Cancel).
      applyAccentToDocument(norm, effectiveTheme);
    }
  };

  const handleUiScaleChange = (rawPercent: number, immediateCommit = false) => {
    const pct = clampUiScalePercent(rawPercent);
    setDraft((d) => ({ ...d, ui_scale_percent: pct }));
    initialSettingsRef.current = { ...initialSettingsRef.current, ui_scale_percent: pct };

    if (uiScaleRafRef.current !== null) {
      window.cancelAnimationFrame(uiScaleRafRef.current);
    }
    uiScaleRafRef.current = window.requestAnimationFrame(() => {
      uiScaleRafRef.current = null;
      applyUiScaleToDocument(pct);
    });

    if (uiScaleTimerRef.current !== null) {
      window.clearTimeout(uiScaleTimerRef.current);
      uiScaleTimerRef.current = null;
    }

    if (immediateCommit) {
      void onUpdateSettings({ ui_scale_percent: pct }).catch(() => {});
    } else {
      uiScaleTimerRef.current = window.setTimeout(() => {
        uiScaleTimerRef.current = null;
        void onUpdateSettings({ ui_scale_percent: pct }).catch(() => {});
      }, 140);
    }
  };

  const browseSaveDir = async () => {
    if (!isTauriRuntime()) return;
    const picked = await openDialog({
      directory: true,
      multiple: false,
      defaultPath: draft.default_save_dir || undefined,
    });
    if (typeof picked === "string" && picked.trim()) {
      setDraft((d) => ({ ...d, default_save_dir: picked }));
    }
  };

  const browseExecutable = async (field: "ffmpeg_path" | "ytdlp_path" | "quickjs_path") => {
    if (!isTauriRuntime()) return;
    const picked = await openDialog({
      directory: false,
      multiple: false,
      defaultPath: draft[field] || undefined,
      filters: [{ name: "Executable", extensions: ["exe"] }],
    });
    if (typeof picked === "string" && picked.trim()) {
      setDraft((d) => ({ ...d, [field]: picked }));
    }
  };

  const saveAll = async () => {
    setSaving(true);
    setSaveError(null);
    try {
      // Diff draft against the modal's initial snapshot so external edits to untouched keys
      // are never clobbered on Save.
      const patch: Partial<AppSettings> = {};
      const baseline = initialSettingsRef.current;
      for (const key of Object.keys(draft) as (keyof AppSettings)[]) {
        if (JSON.stringify(draft[key]) !== JSON.stringify(baseline[key])) {
          (patch as Record<string, unknown>)[key] = draft[key];
        }
      }
      if (Object.keys(patch).length > 0) {
        await onUpdateSettings(patch);
      }
      savedRef.current = true;
      onClose();
    } catch (err) {
      setSaveError(
        typeof err === "object" && err && "message" in err
          ? String((err as { message: string }).message)
          : String(err)
      );
    } finally {
      setSaving(false);
    }
  };

  const proxyKind: ProxyKind = draft.default_proxy?.kind ?? "system";

  return (
    <div className="zing-modal-overlay fixed inset-0 z-50 flex items-center justify-center p-4">
      <motion.div
        role="dialog"
        aria-modal="true"
        aria-label={t("settings.title")}
        initial={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.96, y: 8 }}
        animate={{ opacity: 1, scale: 1, y: 0 }}
        exit={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.97, y: 6, transition: exit }}
        transition={silk}
        className="zing-modal flex max-h-[85vh] w-full max-w-[740px] flex-col overflow-hidden rounded-2xl"
      >
        <div className="flex items-center justify-between border-b border-[var(--border-subtle)] px-5 py-3.5">
          <h2 className="flex items-center gap-2 text-[15px] font-semibold text-[var(--text-primary)]">
            <Settings className="h-4 w-4 text-[var(--accent)]" strokeWidth={1.5} />
            {t("settings.title")}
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
          {/* Left Nav */}
          <nav className="w-[172px] shrink-0 space-y-1 border-e border-[var(--border-subtle)] p-3 text-[12px]">
            {(
              [
                { id: "appearance", label: t("settings.tabAppearance"), Icon: Palette },
                { id: "general", label: t("settings.tabGeneral"), Icon: Settings },
                { id: "categories", label: t("settings.tabCategories"), Icon: FolderTree },
                { id: "torrents", label: t("settings.tabTorrents"), Icon: ArrowDownUp },
                { id: "network", label: t("settings.tabNetwork"), Icon: Shield },
                { id: "about", label: t("settings.tabAbout"), Icon: Info },
              ] as const
            ).map(({ id, label, Icon }) => {
              const active = tab === id;
              return (
                <button
                  key={id}
                  type="button"
                  onClick={() => setTab(id)}
                  className={`relative flex w-full items-center gap-2 rounded-lg px-2.5 py-2 text-start font-medium transition-colors ${
                    active
                      ? "text-[var(--text-primary)]"
                      : "text-[var(--text-secondary)] hover:bg-[var(--surface-row-hover)]"
                  }`}
                >
                  {active && (
                    <motion.span
                      layoutId={reduced ? undefined : "settings-tab-pill"}
                      transition={snappy}
                      className="pointer-events-none absolute inset-0 rounded-lg bg-[var(--accent-soft)]"
                    />
                  )}
                  <Icon
                    className={`relative z-10 h-4 w-4 ${active ? "text-[var(--accent)]" : "text-[var(--text-muted)]"}`}
                    strokeWidth={1.5}
                  />
                  <span className="relative z-10">{label}</span>
                </button>
              );
            })}
          </nav>

          {/* Content */}
          <div className="flex-1 space-y-4 overflow-y-auto p-5 text-[12px]">
            {tab === "appearance" && (
              <>
                <div className="grid grid-cols-2 gap-4">
                  <div>
                    <label className="mb-1.5 block font-medium text-[var(--text-secondary)]">
                      {t("settings.theme")}
                    </label>
                    <ZingSelect
                      value={draft.theme}
                      onChange={(e) =>
                        applyImmediateAppearance({ theme: e.target.value as ThemeMode })
                      }
                      className="w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-1.5 text-[var(--text-primary)]"
                    >
                      <option value="system">{t("settings.themeSystem")}</option>
                      <option value="dark">{t("settings.themeDark")}</option>
                      <option value="light">{t("settings.themeLight")}</option>
                    </ZingSelect>
                  </div>

                  <div>
                    <label className="mb-1.5 block font-medium text-[var(--text-secondary)]">
                      {t("settings.backdrop")}
                    </label>
                    <ZingSelect
                      value={
                        isWin10 &&
                        (draft.backdrop_mode === "mica" || draft.backdrop_mode === "acrylic")
                          ? "solid"
                          : draft.backdrop_mode
                      }
                      onChange={(e) => {
                        const chosen = e.target.value as BackdropMode;
                        if (isWin10 && (chosen === "mica" || chosen === "acrylic")) {
                          return;
                        }
                        applyImmediateAppearance({ backdrop_mode: chosen });
                      }}
                      className="w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-1.5 text-[var(--text-primary)]"
                    >
                      <option value="auto">{t("settings.backdropAuto")}</option>
                      <option
                        value="mica"
                        disabled={isWin10}
                        className={isWin10 ? "text-[var(--text-muted)] opacity-50" : undefined}
                      >
                        {t("settings.backdropMica")}
                      </option>
                      <option
                        value="acrylic"
                        disabled={isWin10}
                        className={isWin10 ? "text-[var(--text-muted)] opacity-50" : undefined}
                      >
                        {t("settings.backdropAcrylic")}
                      </option>
                      <option value="solid">{t("settings.backdropSolid")}</option>
                    </ZingSelect>
                    {isWin10 && (
                      <p className="mt-1.5 text-[11px] text-[var(--text-muted)]">
                        {t("settings.backdropWin10Disabled")}
                      </p>
                    )}
                  </div>
                </div>

                {/* Accent Color Picker Card */}
                <div className="rounded-xl border border-[var(--border-subtle)] bg-[var(--surface-card)] p-4">
                  <div className="mb-2.5 flex items-center justify-between">
                    <span className="font-semibold text-[var(--text-primary)]">
                      {t("settings.accentColor")}
                    </span>
                    <span
                      className="font-telemetry rounded-full px-2.5 py-0.5 text-[11px] font-semibold"
                      style={{
                        backgroundColor: previewTokens.accent,
                        color: previewTokens.accentContrast,
                      }}
                    >
                      {previewTokens.accent}
                    </span>
                  </div>
                  <div className="mb-3 flex flex-wrap items-center gap-2">
                    {ACCENT_PRESETS.map((p) => {
                      const active = normalizeHex(draft.accent_hex) === normalizeHex(p.hex);
                      return (
                        <button
                          key={p.id}
                          type="button"
                          onClick={() => {
                            setHexInput(p.hex);
                            applyImmediateAppearance({ accent_hex: p.hex });
                          }}
                          className={`flex items-center gap-1.5 rounded-full border px-2.5 py-1 text-[11.5px] transition-colors ${
                            active
                              ? "border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--text-primary)]"
                              : "border-[var(--border-subtle)] text-[var(--text-secondary)] hover:border-[var(--border-strong)]"
                          }`}
                        >
                          <span
                            className="flex h-3.5 w-3.5 items-center justify-center rounded-full"
                            style={{ backgroundColor: p.hex }}
                          >
                            {active && <Check className="h-2.5 w-2.5 text-white" strokeWidth={3} />}
                          </span>
                          <span>{p.name}</span>
                        </button>
                      );
                    })}
                  </div>

                  <div className="flex items-center gap-2.5">
                    <span className="text-[11.5px] text-[var(--text-secondary)]">
                      {t("settings.customHex")}:
                    </span>
                    <input
                      type="color"
                      value={normalizeHex(draft.accent_hex) ?? "#71717A"}
                      onChange={(e) => handleHexChange(e.target.value)}
                      className="h-7 w-9 cursor-pointer rounded border border-[var(--border-strong)] bg-transparent p-0.5"
                    />
                    <input
                      type="text"
                      value={hexInput}
                      maxLength={7}
                      onChange={(e) => handleHexChange(e.target.value)}
                      className="font-telemetry w-28 rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1 text-[12px] text-[var(--text-primary)]"
                    />
                  </div>
                </div>

                {/* Motion & Language */}
                <div className="grid grid-cols-2 gap-4">
                  <div>
                    <label className="mb-1.5 block font-medium text-[var(--text-secondary)]">
                      {t("settings.motion")}
                    </label>
                    <ZingSelect
                      value={draft.reduced_motion}
                      onChange={(e) =>
                        applyImmediateAppearance({
                          reduced_motion: e.target.value as ReducedMotionMode,
                        })
                      }
                      className="w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-1.5 text-[var(--text-primary)]"
                    >
                      <option value="system">{t("settings.motionSystem")}</option>
                      <option value="never">{t("settings.motionNever")}</option>
                      <option value="always">{t("settings.motionAlways")}</option>
                    </ZingSelect>
                  </div>

                  <div>
                    <label className="mb-1.5 flex items-center gap-1 font-medium text-[var(--text-secondary)]">
                      <Globe className="h-3.5 w-3.5" />
                      {t("settings.language")}
                    </label>
                    <ZingSelect
                      value={draft.locale}
                      onChange={(e) =>
                        applyImmediateAppearance({ locale: e.target.value as LocaleCode })
                      }
                      className="w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-1.5 text-[var(--text-primary)]"
                    >
                      {SUPPORTED_LOCALES.map((loc) => (
                        <option key={loc.code} value={loc.code}>
                          {loc.nativeLabel} ({loc.label})
                        </option>
                      ))}
                    </ZingSelect>
                  </div>
                </div>

                {/* UI Scaling Slider */}
                <div className="rounded-xl border border-[var(--border-subtle)] bg-[var(--surface-card)] p-4">
                  <div className="mb-2 flex items-center justify-between gap-3">
                    <div>
                      <label
                        htmlFor="zing-ui-scale-slider"
                        className="block font-semibold text-[var(--text-primary)]"
                      >
                        {t("settings.uiScale")}
                      </label>
                      <p className="mt-0.5 text-[11px] text-[var(--text-muted)]">
                        {t("settings.uiScaleHint")}
                      </p>
                    </div>
                    <div className="flex items-center gap-2">
                      <span className="font-telemetry rounded-md border border-[var(--border-subtle)] bg-[var(--surface-input)] px-2.5 py-0.5 text-[11.5px] font-semibold text-[var(--text-primary)]">
                        {clampUiScalePercent(draft.ui_scale_percent)}%
                      </span>
                      {clampUiScalePercent(draft.ui_scale_percent) !== DEFAULT_UI_SCALE_PERCENT && (
                        <button
                          type="button"
                          onClick={() => handleUiScaleChange(DEFAULT_UI_SCALE_PERCENT, true)}
                          className="rounded-md border border-[var(--border-subtle)] px-2 py-0.5 text-[11px] text-[var(--text-secondary)] hover:border-[var(--border-strong)] hover:text-[var(--text-primary)]"
                        >
                          {t("settings.uiScaleReset")}
                        </button>
                      )}
                    </div>
                  </div>
                  <div className="mt-3 flex items-center gap-3">
                    <span className="font-telemetry text-[10.5px] text-[var(--text-muted)]">
                      {MIN_UI_SCALE_PERCENT}%
                    </span>
                    <input
                      id="zing-ui-scale-slider"
                      type="range"
                      min={MIN_UI_SCALE_PERCENT}
                      max={MAX_UI_SCALE_PERCENT}
                      step={UI_SCALE_STEP_PERCENT}
                      value={clampUiScalePercent(draft.ui_scale_percent)}
                      onChange={(e) => handleUiScaleChange(Number(e.target.value), false)}
                      onPointerUp={(e) =>
                        handleUiScaleChange(Number((e.target as HTMLInputElement).value), true)
                      }
                      onKeyUp={(e) =>
                        handleUiScaleChange(Number((e.target as HTMLInputElement).value), true)
                      }
                      className="h-1.5 w-full cursor-pointer accent-[var(--accent)]"
                    />
                    <span className="font-telemetry text-[10.5px] text-[var(--text-muted)]">
                      {MAX_UI_SCALE_PERCENT}%
                    </span>
                  </div>
                </div>
              </>
            )}

            {tab === "general" && (
              <>
                <div>
                  <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                    {t("settings.defaultSaveDir")}
                  </label>
                  <div className="flex items-center gap-2">
                    <input
                      type="text"
                      value={draft.default_save_dir}
                      onChange={(e) => setDraft({ ...draft, default_save_dir: e.target.value })}
                      className="font-telemetry flex-1 rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-1.5 text-[var(--text-primary)]"
                    />
                    <button
                      type="button"
                      onClick={browseSaveDir}
                      className="flex items-center gap-1.5 rounded-lg border border-[var(--border-strong)] px-3 py-1.5 hover:bg-[var(--surface-row-hover)]"
                    >
                      <FolderOpen className="h-3.5 w-3.5" />
                      {t("addModal.browse")}
                    </button>
                  </div>
                </div>

                {/* Managed Media Tools (yt-dlp, FFmpeg LGPL, QuickJS-NG) */}
                <div className="space-y-3 rounded-xl border border-[var(--border-subtle)] bg-[var(--surface-card)] p-3.5">
                  {(() => {
                    const missingList = getMissingTools(effectiveToolsStatus);
                    const allTools: MediaToolKind[] = ["ytdlp", "ffmpeg", "quickjs"];
                    const allUpToDate =
                      missingList.length === 0 &&
                      effectiveToolsStatus != null &&
                      allTools.every((k) => effectiveToolsStatus[k].up_to_date === true);
                    const outdatedOrUnknown = allTools.filter(
                      (k) => effectiveToolsStatus?.[k]?.up_to_date !== true
                    );
                    const sourceLabel = (src: MediaToolSource): string => {
                      switch (src) {
                        case "managed":
                          return t("tools.sourceManaged");
                        case "bundled":
                          return t("tools.sourceBundled");
                        case "custom":
                          return t("tools.sourceCustom");
                        case "path":
                          return t("tools.sourcePath");
                        case "missing":
                          return t("tools.missing");
                      }
                    };
                    const stageLabel = (stage: ToolsInstallProgressEvent["stage"]): string => {
                      switch (stage) {
                        case "resolving":
                          return t("tools.stageResolving");
                        case "downloading":
                          return t("tools.stageDownloading");
                        case "verifying":
                          return t("tools.stageVerifying");
                        case "extracting":
                          return t("tools.stageExtracting");
                        case "completed":
                          return t("tools.stageCompleted");
                        case "error":
                          return t("tools.stageError");
                      }
                    };
                    const progressRatio =
                      toolsInstallProgress &&
                      toolsInstallProgress.total_bytes &&
                      toolsInstallProgress.total_bytes > 0
                        ? Math.max(
                            0,
                            Math.min(
                              1,
                              toolsInstallProgress.downloaded_bytes /
                                toolsInstallProgress.total_bytes
                            )
                          )
                        : null;

                    return (
                      <>
                        <div className="flex items-start justify-between gap-3">
                          <div>
                            <div className="font-semibold text-[var(--text-primary)]">
                              {t("tools.title")}
                            </div>
                            <p className="mt-0.5 text-[11px] text-[var(--text-muted)]">
                              {t("tools.subtitle")}
                            </p>
                          </div>
                          <div className="flex shrink-0 items-center gap-1.5">
                            {toolsInstalling ? (
                              <button
                                type="button"
                                onClick={() => onCancelToolsInstall?.()}
                                className="rounded-lg border border-[var(--border-strong)] px-2.5 py-1 text-[11.5px] font-medium text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)]"
                              >
                                {t("common.cancel")}
                              </button>
                            ) : missingList.length > 0 ? (
                              <button
                                type="button"
                                disabled={!onInstallTools}
                                onClick={() => onInstallTools?.(missingList)}
                                className="flex items-center gap-1.5 rounded-lg bg-[var(--accent)] px-3 py-1.5 text-[11.5px] font-semibold text-[var(--accent-contrast)] hover:opacity-90 disabled:opacity-50"
                              >
                                <Download className="h-3 w-3" />
                                <span>{t("tools.installMissing")}</span>
                              </button>
                            ) : allUpToDate ? (
                              <button
                                type="button"
                                disabled
                                className="flex items-center gap-1.5 rounded-lg border border-[var(--state-completed)]/30 bg-[var(--state-completed)]/10 px-3 py-1.5 text-[11.5px] font-medium text-[var(--state-completed)]"
                              >
                                <Check className="h-3 w-3" />
                                <span>{t("tools.upToDate")}</span>
                              </button>
                            ) : (
                              <button
                                type="button"
                                disabled={!onInstallTools || checkingToolsUpdates}
                                onClick={() =>
                                  onInstallTools?.(
                                    outdatedOrUnknown.length > 0 ? outdatedOrUnknown : allTools
                                  )
                                }
                                className="flex items-center gap-1.5 rounded-lg bg-[var(--accent)] px-3 py-1.5 text-[11.5px] font-semibold text-[var(--accent-contrast)] hover:opacity-90 disabled:opacity-50"
                              >
                                <RefreshCw
                                  className={`h-3 w-3 ${checkingToolsUpdates ? "animate-spin" : ""}`}
                                />
                                <span>
                                  {checkingToolsUpdates ? t("tools.checking") : t("tools.updateAll")}
                                </span>
                              </button>
                            )}
                          </div>
                        </div>

                        {toolsInstalling && toolsInstallProgress && (
                          <div className="space-y-1.5 rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-input)] px-3 py-2">
                            <div className="flex items-center justify-between gap-2 text-[11.5px]">
                              <span className="font-medium text-[var(--text-primary)]">
                                {TOOL_META[toolsInstallProgress.tool].label}{" "}
                                <span className="font-normal text-[var(--text-secondary)]">
                                  — {stageLabel(toolsInstallProgress.stage)}
                                </span>
                              </span>
                              {toolsInstallProgress.stage === "downloading" && (
                                <span className="font-telemetry text-[11px] text-[var(--text-muted)]">
                                  {toolsInstallProgress.total_bytes
                                    ? `${formatBytes(
                                        toolsInstallProgress.downloaded_bytes
                                      )} / ${formatBytes(toolsInstallProgress.total_bytes)} (${(
                                        (progressRatio ?? 0) * 100
                                      ).toFixed(1)}%)`
                                    : formatBytes(toolsInstallProgress.downloaded_bytes)}
                                </span>
                              )}
                            </div>
                            <div className="relative h-[3px] w-full overflow-hidden rounded-full bg-[var(--border-subtle)]">
                              {progressRatio !== null &&
                              toolsInstallProgress.stage === "downloading" ? (
                                <div
                                  className="h-full w-full origin-left rtl:origin-right rounded-full bg-[var(--accent)] transition-transform duration-100"
                                  style={{
                                    transform: `scaleX(${progressRatio})`,
                                    willChange: "transform",
                                  }}
                                />
                              ) : (
                                <div
                                  className="zing-indeterminate-bar h-full w-full rounded-full"
                                  style={{ backgroundColor: "var(--state-stage)" }}
                                />
                              )}
                            </div>
                          </div>
                        )}

                        {toolsInstallError && !toolsInstalling && (
                          <div className="rounded-lg border border-[var(--state-error)]/40 bg-[var(--state-error)]/10 px-3 py-1.5 text-[11.5px] text-[var(--state-error)]">
                            {toolsInstallError}
                          </div>
                        )}

                        <div className="space-y-1.5">
                          {allTools.map((toolKey) => {
                            const entry = effectiveToolsStatus?.[toolKey];
                            const installed =
                              entry?.installed ??
                              (toolKey === "ffmpeg"
                                ? Boolean(systemPing?.ffmpeg_available)
                                : toolKey === "ytdlp"
                                ? Boolean(systemPing?.ytdlp_available)
                                : Boolean(systemPing?.quickjs_available));
                            const version =
                              entry?.version ??
                              (toolKey === "ytdlp"
                                ? systemPing?.ytdlp_version
                                : toolKey === "quickjs"
                                ? systemPing?.quickjs_version
                                : null);
                            const source: MediaToolSource =
                              entry?.source ?? (installed ? "path" : "missing");

                            return (
                              <div
                                key={toolKey}
                                className="flex items-center justify-between gap-2 rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-input)] px-3 py-2"
                              >
                                <div className="min-w-0">
                                  <div className="flex items-center gap-2">
                                    <span className="font-medium text-[var(--text-primary)]">
                                      {toolKey === "quickjs"
                                        ? "QuickJS (JS Runtime)"
                                        : TOOL_META[toolKey].label}
                                    </span>
                                    <span
                                      className={`rounded-full px-2 py-0.5 text-[10px] font-medium ${
                                        installed
                                          ? "bg-[var(--state-completed)]/15 text-[var(--state-completed)]"
                                          : "bg-[var(--state-warning)]/15 text-[var(--state-warning)]"
                                      }`}
                                    >
                                      {installed ? t("tools.installed") : t("tools.missing")}
                                    </span>
                                    {installed && (
                                      <span className="rounded-full bg-[var(--border-subtle)] px-2 py-0.5 text-[10px] text-[var(--text-secondary)]">
                                        {sourceLabel(source)}
                                      </span>
                                    )}
                                    {version && (
                                      <span className="font-telemetry text-[10.5px] text-[var(--text-muted)]">
                                        v{version}
                                      </span>
                                    )}
                                  </div>
                                  {entry?.path && (
                                    <div
                                      title={entry.path}
                                      className="font-telemetry mt-0.5 truncate text-[10.5px] text-[var(--text-muted)]"
                                    >
                                      {entry.path}
                                    </div>
                                  )}
                                </div>
                                {installed && entry?.up_to_date === true ? (
                                  <button
                                    type="button"
                                    disabled
                                    className="flex shrink-0 items-center gap-1 rounded-md border border-[var(--state-completed)]/30 bg-[var(--state-completed)]/10 px-2.5 py-1 text-[11px] font-medium text-[var(--state-completed)]"
                                  >
                                    <Check className="h-3 w-3" />
                                    <span>{t("tools.upToDate")}</span>
                                  </button>
                                ) : (
                                  <button
                                    type="button"
                                    title={
                                      installed && entry?.latest_version
                                        ? `${t("tools.update")} -> v${entry.latest_version}`
                                        : undefined
                                    }
                                    disabled={
                                      toolsInstalling ||
                                      !onInstallTools ||
                                      (installed && checkingToolsUpdates && entry?.up_to_date == null)
                                    }
                                    onClick={() => onInstallTools?.([toolKey])}
                                    className="shrink-0 rounded-md border border-[var(--border-strong)] px-2.5 py-1 text-[11px] font-medium text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)] disabled:opacity-45"
                                  >
                                    {!installed
                                      ? t("tools.install")
                                      : checkingToolsUpdates && entry?.up_to_date == null
                                      ? t("tools.checking")
                                      : t("tools.update")}
                                  </button>
                                )}
                              </div>
                            );
                          })}
                        </div>

                        <label className="flex cursor-pointer items-center gap-2 pt-1 font-medium text-[var(--text-primary)]">
                          <input
                            type="checkbox"
                            checked={draft.ytdlp_enabled !== false}
                            onChange={(e) =>
                              setDraft({ ...draft, ytdlp_enabled: e.target.checked })
                            }
                            className="h-4 w-4 accent-[var(--accent)]"
                          />
                          <span>{t("settings.ytdlpEnabled")}</span>
                        </label>

                        {/* Manual Custom-Path Overrides */}
                        <div className="space-y-2 border-t border-[var(--border-subtle)] pt-2.5">
                          <div className="text-[11px] font-medium text-[var(--text-secondary)]">
                            {t("tools.customPaths")}
                          </div>
                          {(
                            [
                              {
                                field: "ytdlp_path" as const,
                                label: t("settings.ytdlpPath"),
                                placeholder: "yt-dlp.exe",
                              },
                              {
                                field: "ffmpeg_path" as const,
                                label: t("settings.ffmpegPath"),
                                placeholder: "ffmpeg.exe",
                              },
                              {
                                field: "quickjs_path" as const,
                                label: t("tools.quickjsPath"),
                                placeholder: "qjs.exe",
                              },
                            ] as const
                          ).map(({ field, label, placeholder }) => (
                            <div key={field}>
                              <label className="mb-1 block text-[11px] text-[var(--text-muted)]">
                                {label}
                              </label>
                              <div className="flex items-center gap-2">
                                <input
                                  type="text"
                                  value={draft[field] ?? ""}
                                  placeholder={placeholder}
                                  onChange={(e) =>
                                    setDraft({
                                      ...draft,
                                      [field]: e.target.value.trim() ? e.target.value : null,
                                    })
                                  }
                                  className="font-telemetry flex-1 rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-1.5 text-[11.5px] text-[var(--text-primary)]"
                                />
                                <button
                                  type="button"
                                  onClick={() => browseExecutable(field)}
                                  className="flex h-[30px] items-center gap-1 rounded-lg border border-[var(--border-strong)] px-2.5 text-[11.5px] text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)]"
                                >
                                  <FolderOpen className="h-3.5 w-3.5" />
                                  <span>{t("addModal.browse")}</span>
                                </button>
                              </div>
                            </div>
                          ))}
                        </div>

                        <div className="border-t border-[var(--border-subtle)] pt-2 text-[11px] text-[var(--text-muted)]">
                          <button
                            type="button"
                            onClick={() => {
                              const url = "https://github.com/dxniyvl/Zing/releases/latest";
                              if (isTauriRuntime()) {
                                api.openExternalUrl(url).catch(() => {});
                              } else {
                                window.open(url, "_blank", "noopener,noreferrer");
                              }
                            }}
                            className="inline-flex items-center gap-1 text-left transition-colors hover:text-[var(--text-primary)]"
                          >
                            <span>This software uses FFmpeg (LGPL v2.1) and QuickJS-NG (MIT)</span>
                            <ExternalLink className="h-3 w-3 shrink-0" />
                          </button>
                        </div>
                      </>
                    );
                  })()}
                </div>

                <div className="grid grid-cols-2 gap-4">
                  <div>
                    <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                      {t("settings.defaultConnections")}:{" "}
                      <span className="font-telemetry">{draft.default_connections}</span>
                    </label>
                    <input
                      type="range"
                      min={1}
                      max={32}
                      value={draft.default_connections}
                      onChange={(e) =>
                        setDraft({ ...draft, default_connections: Number(e.target.value) })
                      }
                      className="w-full accent-[var(--accent)]"
                    />
                  </div>
                  <div>
                    <label className="mb-1 block font-medium text-[var(--text-secondary)]">
                      {t("settings.globalSpeedLimit")}
                    </label>
                    <input
                      type="number"
                      min={0}
                      value={
                        draft.global_speed_limit_bps
                          ? Math.round(draft.global_speed_limit_bps / 1024)
                          : ""
                      }
                      onChange={(e) => {
                        const n = Number(e.target.value);
                        setDraft({
                          ...draft,
                          global_speed_limit_bps:
                            !e.target.value || n <= 0 ? null : Math.round(n * 1024),
                        });
                      }}
                      placeholder={t("titlebar.unlimited")}
                      className="font-telemetry w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-1.5 text-[var(--text-primary)]"
                    />
                  </div>
                </div>

                <div className="space-y-2.5 rounded-xl border border-[var(--border-subtle)] bg-[var(--surface-card)] p-3.5">
                  {(
                    [
                      ["auto_route_categories", t("settings.autoRoute")],
                      ["close_to_tray", t("settings.closeToTray")],
                      ["launch_on_startup", t("settings.launchStartup")],
                      ["clipboard_watcher", t("settings.clipboardWatcher")],
                      ["show_drop_basket", t("settings.dropBasket")],
                      ["show_complete_dialog", t("settings.completeDialog")],
                    ] as const
                  ).map(([field, label]) => (
                    <label
                      key={field}
                      className="flex cursor-pointer items-center justify-between text-[var(--text-primary)]"
                    >
                      <span>{label}</span>
                      <input
                        type="checkbox"
                        checked={Boolean(draft[field])}
                        onChange={(e) => setDraft({ ...draft, [field]: e.target.checked })}
                        className="h-4 w-4 accent-[var(--accent)]"
                      />
                    </label>
                  ))}
                  {draft.launch_on_startup && autostartStatus?.disabled_by_task_manager && (
                    <div className="flex items-center justify-between gap-2 rounded-lg border border-[var(--state-warning)]/40 bg-[var(--state-warning)]/10 px-2.5 py-1.5 text-[11px] text-[var(--state-warning)]">
                      <span className="flex items-center gap-1.5">
                        <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
                        <span>Startup is currently disabled in Windows Task Manager.</span>
                      </span>
                      <button
                        type="button"
                        onClick={async () => {
                          try {
                            const updated = await api.setAutostartEnabled(true);
                            setAutostartStatus(updated);
                          } catch (err) {
                            setSaveError(String(err));
                          }
                        }}
                        className="shrink-0 rounded-md border border-[var(--state-warning)]/50 px-2 py-0.5 font-semibold hover:bg-[var(--state-warning)]/15"
                      >
                        Re-enable
                      </button>
                    </div>
                  )}
                </div>

                {/* Browser Integration (Windows Native Messaging Host Registry Installer) */}
                <div className="space-y-3 rounded-xl border border-[var(--border-subtle)] bg-[var(--surface-card)] p-3.5">
                  <div className="flex items-center justify-between">
                    <span className="flex items-center gap-1.5 font-semibold text-[var(--text-primary)]">
                      <Puzzle className="h-4 w-4 text-[var(--accent)]" strokeWidth={1.5} />
                      {t("settings.browserIntegration")}
                    </span>
                    <div className="flex items-center gap-1.5">
                      <button
                        type="button"
                        disabled={browserBusy}
                        onClick={handleInstallBrowsers}
                        className="rounded-md bg-[var(--accent)] px-2.5 py-1 text-[11px] font-semibold text-[var(--accent-contrast)] hover:opacity-90 disabled:opacity-45"
                      >
                        {t("settings.browserInstall")}
                      </button>
                      <button
                        type="button"
                        disabled={browserBusy}
                        onClick={handleUninstallBrowsers}
                        className="rounded-md border border-[var(--border-strong)] px-2.5 py-1 text-[11px] font-medium text-[var(--text-secondary)] hover:text-[var(--text-primary)] disabled:opacity-45"
                      >
                        {t("settings.browserUninstall")}
                      </button>
                    </div>
                  </div>

                  <p className="text-[11px] text-[var(--text-secondary)]">
                    {t("settings.browserDesc")}
                  </p>

                  <div>
                    <label className="mb-1 block text-[11px] text-[var(--text-muted)]">
                      {t("settings.browserExtIdLabel")}
                    </label>
                    <input
                      type="text"
                      value={chromiumExtId}
                      onChange={(e) => setChromiumExtId(e.target.value)}
                      placeholder="Optional unpacked Chrome/Edge/Brave Extension ID..."
                      className="font-telemetry w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1 text-[11px] text-[var(--text-primary)]"
                    />
                  </div>

                  {browserStatus && (
                    <div className="space-y-1.5">
                      <div className="grid grid-cols-2 gap-1.5 sm:grid-cols-4">
                        {browserStatus.browsers.map((b) => (
                          <div
                            key={b.browser}
                            title={b.issue ?? b.registered_host_path ?? undefined}
                            className="flex items-center justify-between rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[11px]"
                          >
                            <span className="capitalize font-medium text-[var(--text-primary)]">
                              {b.browser}
                            </span>
                            {b.installed ? (
                              <CheckCircle2 className="h-3.5 w-3.5 text-[var(--state-completed)]" />
                            ) : (
                              <span className="h-2 w-2 rounded-full bg-[var(--text-muted)]" />
                            )}
                          </div>
                        ))}
                      </div>
                      {browserStatus.browsers.some((b) => !b.installed && b.issue) && (
                        <div className="text-[11px] text-[var(--text-muted)]">
                          {browserStatus.browsers.find((b) => !b.installed && b.issue)?.issue}
                        </div>
                      )}
                    </div>
                  )}

                  {browserMsg && (
                    <div className="text-[11px] text-[var(--accent)]">{browserMsg}</div>
                  )}
                </div>
              </>
            )}

            {tab === "categories" && (
              <div className="space-y-2">
                {categories.map((cat) => (
                  <div
                    key={cat.id}
                    className="rounded-xl border border-[var(--border-subtle)] bg-[var(--surface-card)] p-3"
                  >
                    <div className="flex items-center justify-between">
                      <span className="font-semibold text-[var(--text-primary)]">{cat.name}</span>
                      <span className="font-telemetry text-[11px] text-[var(--text-muted)]">
                        {cat.extensions.join(", ")}
                      </span>
                    </div>
                    <div className="mt-1.5 flex items-center gap-2">
                      <input
                        type="text"
                        defaultValue={cat.save_dir}
                        onBlur={async (e) => {
                          if (e.target.value !== cat.save_dir) {
                            await api.upsertCategory({ ...cat, save_dir: e.target.value });
                            await onRefreshCategories();
                          }
                        }}
                        className="font-telemetry flex-1 rounded-md border border-[var(--border-subtle)] bg-[var(--surface-input)] px-2.5 py-1 text-[11px] text-[var(--text-secondary)]"
                      />
                    </div>
                  </div>
                ))}
              </div>
            )}

            {tab === "network" && (
              <div className="space-y-4">
                <div className="rounded-xl border border-[var(--border-subtle)] bg-[var(--surface-card)] p-3.5 space-y-3">
                  <div className="font-semibold text-[var(--text-primary)]">
                    {t("settings.proxyMode")}
                  </div>
                  <div className="grid grid-cols-3 gap-2">
                    <ZingSelect
                      value={proxyKind}
                      onChange={(e) => {
                        const kind = e.target.value as ProxyKind;
                        setDraft({
                          ...draft,
                          default_proxy:
                            kind === "none" || kind === "system"
                              ? { kind, host: "", port: 0, no_proxy: [] }
                              : {
                                  kind,
                                  host: draft.default_proxy?.host ?? "127.0.0.1",
                                  port: draft.default_proxy?.port || 8080,
                                  username: draft.default_proxy?.username ?? null,
                                  password: draft.default_proxy?.password ?? null,
                                  no_proxy: draft.default_proxy?.no_proxy ?? [],
                                },
                        });
                      }}
                      className="rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[var(--text-primary)]"
                    >
                      <option value="system">Windows System Proxy</option>
                      <option value="none">Direct (No Proxy)</option>
                      <option value="http">HTTP</option>
                      <option value="https">HTTPS</option>
                      <option value="socks4">SOCKS4</option>
                      <option value="socks5">SOCKS5</option>
                    </ZingSelect>

                    {proxyKind !== "system" && proxyKind !== "none" && (
                      <>
                        <input
                          type="text"
                          placeholder={t("settings.proxyHost")}
                          value={draft.default_proxy?.host ?? ""}
                          onChange={(e) =>
                            setDraft({
                              ...draft,
                              default_proxy: {
                                ...(draft.default_proxy ?? {
                                  kind: proxyKind,
                                  host: "",
                                  port: 8080,
                                  no_proxy: [],
                                }),
                                host: e.target.value,
                              },
                            })
                          }
                          className="font-telemetry rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[var(--text-primary)]"
                        />
                        <input
                          type="number"
                          placeholder={t("settings.proxyPort")}
                          value={draft.default_proxy?.port ?? 8080}
                          onChange={(e) =>
                            setDraft({
                              ...draft,
                              default_proxy: {
                                ...(draft.default_proxy ?? {
                                  kind: proxyKind,
                                  host: "",
                                  port: 8080,
                                  no_proxy: [],
                                }),
                                port: Number(e.target.value) || 0,
                              },
                            })
                          }
                          className="font-telemetry rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[var(--text-primary)]"
                        />
                      </>
                    )}
                  </div>
                </div>

                {/* Antivirus Scanning */}
                <div className="space-y-2.5 rounded-xl border border-[var(--border-subtle)] bg-[var(--surface-card)] p-3.5">
                  <label className="flex cursor-pointer items-center justify-between font-semibold text-[var(--text-primary)]">
                    <span>{t("settings.avEnabled")}</span>
                    <input
                      type="checkbox"
                      checked={draft.antivirus.enabled}
                      onChange={(e) =>
                        setDraft({
                          ...draft,
                          antivirus: { ...draft.antivirus, enabled: e.target.checked },
                        })
                      }
                      className="h-4 w-4 accent-[var(--accent)]"
                    />
                  </label>
                  <div>
                    <label className="mb-1 block text-[11px] text-[var(--text-secondary)]">
                      {t("settings.avPath")}
                    </label>
                    <input
                      type="text"
                      value={draft.antivirus.executable_path ?? ""}
                      onChange={(e) =>
                        setDraft({
                          ...draft,
                          antivirus: {
                            ...draft.antivirus,
                            executable_path: e.target.value.trim() || null,
                          },
                        })
                      }
                      placeholder="Auto-discover Windows Defender MpCmdRun.exe"
                      className="font-telemetry w-full rounded-lg border border-[var(--border-strong)] bg-[var(--surface-input)] px-3 py-1.5 text-[11.5px] text-[var(--text-primary)]"
                    />
                  </div>
                  <label className="flex cursor-pointer items-center justify-between text-[var(--text-secondary)]">
                    <span>{t("settings.avQuarantine")}</span>
                    <input
                      type="checkbox"
                      checked={draft.antivirus.quarantine_on_detect}
                      onChange={(e) =>
                        setDraft({
                          ...draft,
                          antivirus: {
                            ...draft.antivirus,
                            quarantine_on_detect: e.target.checked,
                          },
                        })
                      }
                      className="h-4 w-4 accent-[var(--accent)]"
                    />
                  </label>
                </div>
              </div>
            )}

            {tab === "torrents" && (
              <div className="space-y-4">
                <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                  <label className="block space-y-1">
                    <span className="text-[12px] font-medium text-[var(--text-secondary)]">
                      {t("settings.torrentDefaultSeeding")}
                    </span>
                    <ZingSelect
                      value={draft.torrent.default_seeding_policy.mode}
                      onChange={(e) =>
                        setDraft((d) => ({
                          ...d,
                          torrent: {
                            ...d.torrent,
                            default_seeding_policy: {
                              ...d.torrent.default_seeding_policy,
                              mode: e.target.value as SeedingMode,
                            },
                          },
                        }))
                      }
                      className="w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[12px] text-[var(--text-primary)]"
                    >
                      <option value="stop_at100">{t("torrent.seedingStopAt100")}</option>
                      <option value="seed_until_ratio">{t("torrent.seedingUntilRatio")}</option>
                      <option value="seed_until_time">{t("torrent.seedingUntilTime")}</option>
                      <option value="unlimited">{t("torrent.seedingUnlimited")}</option>
                    </ZingSelect>
                  </label>

                  {draft.torrent.default_seeding_policy.mode === "seed_until_ratio" && (
                    <label className="block space-y-1">
                      <span className="text-[12px] font-medium text-[var(--text-secondary)]">
                        {t("torrent.ratioLimit")} (x)
                      </span>
                      <input
                        type="number"
                        min={0.1}
                        max={100}
                        step={0.1}
                        value={ratioLimitInput}
                        onChange={(e) => {
                          const raw = e.target.value;
                          setRatioLimitInput(raw);
                          const pct = parseRatioLimitDraft(raw);
                          if (pct !== undefined) {
                            setDraft((d) => ({
                              ...d,
                              torrent: {
                                ...d.torrent,
                                default_seeding_policy: {
                                  ...d.torrent.default_seeding_policy,
                                  ratio_limit_percent: pct,
                                },
                              },
                            }));
                          }
                        }}
                        onBlur={() => {
                          const { percent, text } = clampRatioLimitOnBlur(
                            ratioLimitInput,
                            draft.torrent.default_seeding_policy.ratio_limit_percent
                          );
                          setRatioLimitInput(text);
                          setDraft((d) => ({
                            ...d,
                            torrent: {
                              ...d.torrent,
                              default_seeding_policy: {
                                ...d.torrent.default_seeding_policy,
                                ratio_limit_percent: percent,
                              },
                            },
                          }));
                        }}
                        className="font-telemetry w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[12px] text-[var(--text-primary)]"
                      />
                    </label>
                  )}

                  {draft.torrent.default_seeding_policy.mode === "seed_until_time" && (
                    <label className="block space-y-1">
                      <span className="text-[12px] font-medium text-[var(--text-secondary)]">
                        {t("torrent.timeLimitSecs")}
                      </span>
                      <input
                        type="number"
                        min={60}
                        step={60}
                        value={timeLimitInput}
                        onChange={(e) => {
                          const raw = e.target.value;
                          setTimeLimitInput(raw);
                          const secs = parseTimeLimitDraft(raw);
                          if (secs !== undefined) {
                            setDraft((d) => ({
                              ...d,
                              torrent: {
                                ...d.torrent,
                                default_seeding_policy: {
                                  ...d.torrent.default_seeding_policy,
                                  time_limit_secs: secs,
                                },
                              },
                            }));
                          }
                        }}
                        onBlur={() => {
                          const { secs, text } = clampTimeLimitOnBlur(
                            timeLimitInput,
                            draft.torrent.default_seeding_policy.time_limit_secs
                          );
                          setTimeLimitInput(text);
                          setDraft((d) => ({
                            ...d,
                            torrent: {
                              ...d.torrent,
                              default_seeding_policy: {
                                ...d.torrent.default_seeding_policy,
                                time_limit_secs: secs,
                              },
                            },
                          }));
                        }}
                        className="font-telemetry w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[12px] text-[var(--text-primary)]"
                      />
                    </label>
                  )}
                </div>

                <div className="grid grid-cols-1 gap-3 sm:grid-cols-3">
                  <label className="block space-y-1">
                    <span className="block text-[12px] font-medium text-[var(--text-secondary)]">
                      {t("settings.torrentUploadLimit")}
                    </span>
                    <input
                      type="number"
                      min={0}
                      value={
                        draft.torrent.global_upload_limit_bps
                          ? Math.round(draft.torrent.global_upload_limit_bps / 1024)
                          : ""
                      }
                      onChange={(e) => {
                        const raw = e.target.value.trim();
                        const num = Number(raw);
                        setDraft((d) => ({
                          ...d,
                          torrent: {
                            ...d.torrent,
                            global_upload_limit_bps:
                              !raw || !Number.isFinite(num) || num <= 0 ? null : Math.round(num * 1024),
                          },
                        }));
                      }}
                      placeholder={t("titlebar.unlimited")}
                      className="font-telemetry w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[12px] text-[var(--text-primary)] placeholder:text-[var(--text-muted)]"
                    />
                  </label>

                  <label className="block space-y-1">
                    <span className="block text-[12px] font-medium text-[var(--text-secondary)]">
                      {t("settings.torrentListenPort")}
                    </span>
                    <input
                      type="number"
                      min={0}
                      max={65535}
                      value={listenPortInput}
                      onChange={(e) => {
                        const raw = e.target.value;
                        setListenPortInput(raw);
                        const port = parseListenPortDraft(raw);
                        if (port !== undefined) {
                          setDraft((d) => ({
                            ...d,
                            torrent: { ...d.torrent, listen_port: port },
                          }));
                        }
                      }}
                      onBlur={() => {
                        const { value, text } = clampListenPortOnBlur(listenPortInput);
                        setListenPortInput(text);
                        setDraft((d) => ({
                          ...d,
                          torrent: { ...d.torrent, listen_port: value },
                        }));
                      }}
                      className="font-telemetry w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[12px] text-[var(--text-primary)]"
                    />
                    <span className="block text-[10.5px] text-[var(--text-muted)]">
                      {t("settings.torrentListenPortHint")}
                    </span>
                  </label>

                  <label className="block space-y-1">
                    <span className="block text-[12px] font-medium text-[var(--text-secondary)]">
                      {t("settings.torrentMaxPeers")}
                    </span>
                    <input
                      type="number"
                      min={5}
                      max={200}
                      value={maxPeersInput}
                      onChange={(e) => {
                        const raw = e.target.value;
                        setMaxPeersInput(raw);
                        if (raw.trim() !== "") {
                          const v = Number(raw);
                          if (Number.isFinite(v)) {
                            const clamped = Math.min(200, Math.max(5, Math.round(v)));
                            setDraft((d) => ({
                              ...d,
                              torrent: { ...d.torrent, max_peers_per_torrent: clamped },
                            }));
                          }
                        }
                      }}
                      onBlur={() => {
                        if (maxPeersInput.trim() !== "") {
                          const v = Number(maxPeersInput);
                          const clamped = Number.isFinite(v)
                            ? Math.min(200, Math.max(5, Math.round(v)))
                            : draft.torrent.max_peers_per_torrent;
                          setMaxPeersInput(String(clamped));
                          setDraft((d) => ({
                            ...d,
                            torrent: { ...d.torrent, max_peers_per_torrent: clamped },
                          }));
                        }
                      }}
                      placeholder="5–200"
                      className="font-telemetry w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2.5 py-1.5 text-[12px] text-[var(--text-primary)] placeholder:text-[var(--text-muted)]"
                    />
                  </label>
                </div>

                <div className="grid grid-cols-1 gap-2 rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-card)] p-3 sm:grid-cols-2">
                  <label className="flex items-center gap-2 text-[12px] text-[var(--text-primary)]">
                    <input
                      type="checkbox"
                      checked={draft.torrent.enable_dht}
                      onChange={(e) =>
                        setDraft((d) => ({
                          ...d,
                          torrent: { ...d.torrent, enable_dht: e.target.checked },
                        }))
                      }
                      className="accent-[var(--accent)]"
                    />
                    <span>{t("settings.torrentEnableDht")}</span>
                  </label>
                  <label
                    className="flex cursor-not-allowed items-center gap-2 text-[12px] text-[var(--text-muted)] opacity-60"
                    title={t("torrent.unsupportedSettingHint")}
                  >
                    <input
                      type="checkbox"
                      checked={draft.torrent.enable_pex}
                      disabled
                      className="accent-[var(--accent)]"
                    />
                    <span>
                      {t("settings.torrentEnablePex")} ({t("torrent.unsupportedSettingShort")})
                    </span>
                  </label>
                  <label className="flex items-center gap-2 text-[12px] text-[var(--text-primary)]">
                    <input
                      type="checkbox"
                      checked={draft.torrent.enable_upnp}
                      onChange={(e) =>
                        setDraft((d) => ({
                          ...d,
                          torrent: { ...d.torrent, enable_upnp: e.target.checked },
                        }))
                      }
                      className="accent-[var(--accent)]"
                    />
                    <span>{t("settings.torrentEnableUpnp")}</span>
                  </label>
                  <label className="flex items-center gap-2 text-[12px] text-[var(--text-primary)]">
                    <input
                      type="checkbox"
                      checked={draft.torrent.clipboard_capture_magnets}
                      onChange={(e) =>
                        setDraft((d) => ({
                          ...d,
                          torrent: { ...d.torrent, clipboard_capture_magnets: e.target.checked },
                        }))
                      }
                      className="accent-[var(--accent)]"
                    />
                    <span>{t("settings.torrentCaptureMagnets")}</span>
                  </label>
                  <label
                    className="flex cursor-not-allowed items-center gap-2 text-[12px] text-[var(--text-muted)] opacity-60 sm:col-span-2"
                    title={t("torrent.unsupportedSettingHint")}
                  >
                    <input
                      type="checkbox"
                      checked={draft.torrent.sequential_default}
                      disabled
                      className="accent-[var(--accent)]"
                    />
                    <span>
                      {t("settings.torrentSequentialDefault")} ({t("torrent.unsupportedSettingShort")})
                    </span>
                  </label>
                </div>

                {/* Opt-in Windows HKCU File & Protocol Associations */}
                <div className="space-y-2.5 rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-card)] p-3">
                  <div className="flex items-start justify-between gap-3">
                    <div>
                      <div className="flex items-center gap-1.5 text-[12.5px] font-semibold text-[var(--text-primary)]">
                        <Magnet className="h-3.5 w-3.5 text-[var(--accent)]" />
                        <span>{t("settings.torrentAssociationsTitle")}</span>
                      </div>
                      <p className="mt-0.5 text-[11px] text-[var(--text-muted)]">
                        {t("settings.torrentAssociationsDesc")}
                      </p>
                    </div>
                  </div>

                  {torrentAssoc?.is_portable && (
                    <div className="flex items-start gap-2 rounded-md border border-[var(--state-warning)]/40 bg-[var(--state-warning)]/10 px-2.5 py-1.5 text-[11px] text-[var(--state-warning)]">
                      <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
                      <span>{t("settings.torrentPortableWarning")}</span>
                    </div>
                  )}

                  {assocError && (
                    <div className="rounded-md border border-[var(--state-error)]/40 bg-[var(--state-error)]/10 px-2.5 py-1 text-[11px] text-[var(--state-error)]">
                      {assocError}
                    </div>
                  )}

                  <div className="grid grid-cols-2 gap-2 text-[11.5px]">
                    <div className="flex items-center justify-between rounded-md border border-[var(--border-subtle)] px-2.5 py-1.5">
                      <span className="text-[var(--text-secondary)]">
                        {t("settings.torrentExtStatus")}
                      </span>
                      <span
                        className={`font-medium ${
                          torrentAssoc?.torrent_registered
                            ? "text-[var(--state-completed)]"
                            : "text-[var(--text-muted)]"
                        }`}
                      >
                        {torrentAssoc?.torrent_registered
                          ? t("settings.torrentAssocRegistered")
                          : t("settings.torrentAssocNotRegistered")}
                      </span>
                    </div>
                    <div className="flex items-center justify-between rounded-md border border-[var(--border-subtle)] px-2.5 py-1.5">
                      <span className="text-[var(--text-secondary)]">
                        {t("settings.torrentMagnetStatus")}
                      </span>
                      <span
                        className={`font-medium ${
                          torrentAssoc?.magnet_registered
                            ? "text-[var(--state-completed)]"
                            : "text-[var(--text-muted)]"
                        }`}
                      >
                        {torrentAssoc?.magnet_registered
                          ? t("settings.torrentAssocRegistered")
                          : t("settings.torrentAssocNotRegistered")}
                      </span>
                    </div>
                  </div>

                  <div className="flex flex-wrap items-center gap-2">
                    <button
                      type="button"
                      disabled={!isTauriRuntime() || assocBusy}
                      onClick={async () => {
                        setAssocBusy(true);
                        setAssocError(null);
                        try {
                          const next = await api.registerTorrentAssociations();
                          setTorrentAssoc(next);
                        } catch (err) {
                          setAssocError(err instanceof Error ? err.message : String(err));
                        } finally {
                          setAssocBusy(false);
                        }
                      }}
                      className="rounded-md bg-[var(--accent)] px-3 py-1.5 text-[11.5px] font-medium text-[var(--accent-contrast)] disabled:opacity-50"
                    >
                      {t("settings.torrentRegisterAssoc")}
                    </button>
                    <button
                      type="button"
                      disabled={!isTauriRuntime() || assocBusy}
                      onClick={async () => {
                        setAssocBusy(true);
                        setAssocError(null);
                        try {
                          const next = await api.unregisterTorrentAssociations();
                          setTorrentAssoc(next);
                        } catch (err) {
                          setAssocError(err instanceof Error ? err.message : String(err));
                        } finally {
                          setAssocBusy(false);
                        }
                      }}
                      className="rounded-md border border-[var(--border-strong)] px-3 py-1.5 text-[11.5px] font-medium text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)] disabled:opacity-50"
                    >
                      {t("settings.torrentUnregisterAssoc")}
                    </button>
                  </div>
                </div>
              </div>
            )}

            {tab === "about" && (
              <div className="space-y-4">
                <div className="flex items-center gap-4 rounded-xl border border-[var(--border-subtle)] bg-[var(--surface-card)] p-4">
                  <img
                    src={zingLogo}
                    alt="Zing"
                    className="h-14 w-14 shrink-0 rounded-xl shadow-sm"
                  />
                  <div className="min-w-0 flex-1">
                    <div className="flex items-center gap-2">
                      <span className="text-[16px] font-semibold tracking-[-0.015em] text-[var(--text-primary)]">
                        Zing
                      </span>
                      <span className="font-telemetry rounded-full bg-[var(--accent-soft)] px-2 py-0.5 text-[11px] font-semibold text-[var(--accent)]">
                        v{systemPing?.version ?? "1.2.21"}
                      </span>
                    </div>
                    <p className="mt-0.5 text-[12px] text-[var(--text-secondary)]">
                      {t("about.tagline")}
                    </p>
                  </div>
                </div>

                <div className="divide-y divide-[var(--border-subtle)] rounded-xl border border-[var(--border-subtle)] bg-[var(--surface-card)] text-[12px]">
                  <div className="flex items-center justify-between px-4 py-2.5">
                    <span className="text-[var(--text-secondary)]">{t("about.version")}</span>
                    <span className="font-telemetry font-medium text-[var(--text-primary)]">
                      v{systemPing?.version ?? "1.2.21"}
                    </span>
                  </div>
                  <div className="flex items-center justify-between px-4 py-2.5">
                    <span className="text-[var(--text-secondary)]">{t("about.author")}</span>
                    <button
                      type="button"
                      onClick={() => {
                        if (isTauriRuntime()) {
                          api.openExternalUrl("https://github.com/dxniyvl").catch(() => {});
                        } else {
                          window.open("https://github.com/dxniyvl", "_blank", "noopener,noreferrer");
                        }
                      }}
                      className="font-telemetry inline-flex items-center gap-1.5 font-medium text-[var(--text-primary)] transition-colors hover:text-[var(--accent)]"
                    >
                      <span>@dxniyvl</span>
                      <ExternalLink className="h-3 w-3 text-[var(--text-muted)]" />
                    </button>
                  </div>
                  <div className="flex items-center justify-between px-4 py-2.5">
                    <span className="text-[var(--text-secondary)]">{t("about.github")}</span>
                    <button
                      type="button"
                      onClick={() => {
                        if (isTauriRuntime()) {
                          api.openExternalUrl("https://github.com/dxniyvl/Zing").catch(() => {});
                        } else {
                          window.open(
                            "https://github.com/dxniyvl/Zing",
                            "_blank",
                            "noopener,noreferrer"
                          );
                        }
                      }}
                      className="font-telemetry inline-flex items-center gap-1.5 text-[11.5px] text-[var(--text-secondary)] transition-colors hover:text-[var(--text-primary)]"
                    >
                      <span>github.com/dxniyvl/Zing</span>
                      <ExternalLink className="h-3 w-3 text-[var(--text-muted)]" />
                    </button>
                  </div>
                  <div className="flex items-center justify-between px-4 py-2.5">
                    <span className="text-[var(--text-secondary)]">{t("about.license")}</span>
                    <span className="font-telemetry text-[var(--text-primary)]">MIT</span>
                  </div>
                  <div className="flex items-center justify-between gap-3 px-4 py-2.5">
                    <span className="text-[var(--text-secondary)]">{t("about.updates")}</span>
                    <div className="flex items-center gap-2.5">
                      {updateCheckStatus && (
                        <span
                          className={`text-[11px] ${
                            updateCheckStatus.kind === "error"
                              ? "max-w-[200px] truncate text-[var(--state-error)]"
                              : updateCheckStatus.kind === "available"
                              ? "font-medium text-[var(--accent)]"
                              : "text-[var(--text-muted)]"
                          }`}
                          title={updateCheckStatus.text}
                        >
                          {updateCheckStatus.text}
                        </span>
                      )}
                      {updateCheckStatus?.kind === "available" &&
                        updateCheckStatus.updateInfo &&
                        onInstallUpdate && (
                          <button
                            type="button"
                            disabled={updateInstalling}
                            onClick={() => onInstallUpdate(updateCheckStatus.updateInfo!)}
                            className="rounded-md bg-[var(--accent)] px-2.5 py-1 text-[11px] font-semibold text-[var(--accent-contrast)] hover:opacity-90 disabled:opacity-50"
                          >
                            {updateCheckStatus.updateInfo.is_portable
                              ? t("update.download")
                              : updateCheckStatus.updateInfo.can_auto_install
                              ? t("update.updateNow")
                              : t("update.download")}
                          </button>
                        )}
                      <button
                        type="button"
                        disabled={updateChecking}
                        onClick={async () => {
                          if (!isTauriRuntime()) return;
                          setUpdateChecking(true);
                          setUpdateCheckStatus(null);
                          try {
                            const res = await api.checkAppUpdate(true);
                            if (res.managed_by_store) {
                              setUpdateCheckStatus({
                                kind: "uptodate",
                                text: t("about.managedByStore"),
                              });
                            } else if (res.update) {
                              setUpdateCheckStatus({
                                kind: "available",
                                text: t("about.updateAvailable", {
                                  latest: res.update.latest_version,
                                }),
                                updateInfo: res.update,
                              });
                              onUpdateFound?.(res.update);
                            } else {
                              setUpdateCheckStatus({
                                kind: "uptodate",
                                text: t("about.upToDate"),
                              });
                            }
                          } catch (err) {
                            setUpdateCheckStatus({
                              kind: "error",
                              text: String(err),
                            });
                          } finally {
                            setUpdateChecking(false);
                          }
                        }}
                        className="inline-flex items-center gap-1.5 rounded-md border border-[var(--border-strong)] px-2.5 py-1 text-[11px] font-medium text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)] disabled:opacity-50"
                      >
                        <RefreshCw
                          className={`h-3 w-3 ${updateChecking ? "animate-spin" : ""}`}
                        />
                        <span>
                          {updateChecking ? t("tools.checking") : t("about.checkForUpdates")}
                        </span>
                      </button>
                    </div>
                  </div>
                </div>

                <p className="text-center text-[11px] text-[var(--text-muted)]">
                  Copyright © 2026 dxniyvl
                </p>
              </div>
            )}
          </div>
        </div>

        <div className="flex items-center justify-between gap-3 border-t border-[var(--border-subtle)] px-5 py-3">
          <div className="min-w-0 flex-1">
            {saveError && (
              <p className="truncate text-[11.5px] text-[var(--state-error)]" title={saveError}>
                {saveError}
              </p>
            )}
          </div>
          <div className="flex shrink-0 items-center gap-2">
            <button
              type="button"
              onClick={onClose}
              className="rounded-lg px-3 py-1.5 text-[12px] text-[var(--text-secondary)] hover:bg-[var(--surface-row-hover)]"
            >
              {t("common.cancel")}
            </button>
            <button
              type="button"
              disabled={saving}
              onClick={saveAll}
              className="rounded-lg bg-[var(--accent)] px-4 py-1.5 text-[12px] font-semibold text-[var(--accent-contrast)] hover:opacity-90"
            >
              {t("settings.save")}
            </button>
          </div>
        </div>
      </motion.div>
    </div>
  );
};
