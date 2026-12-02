import React, { useEffect, useRef, useState } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { AnimatePresence, motion } from "motion/react";
import {
  Gauge,
  Minus,
  Moon,
  Monitor,
  Palette,
  PictureInPicture2,
  Search,
  Square,
  Sun,
  X,
  Copy,
} from "lucide-react";
import type { BackdropMode, ThemeMode } from "@zing/protocol";
import { formatSpeed } from "../lib/format";
import { isTauriRuntime } from "../lib/ipc";
import { telemetryStore } from "../lib/telemetryStore";
import { useI18n, type LocaleCode } from "../i18n";
import { useZingMotion } from "../lib/motion";
import { AppearancePopover } from "./AppearancePopover";
import zingIconUrl from "../assets/zing-icon.png";

interface TitlebarProps {
  search: string;
  onSearchChange: (val: string) => void;
  searchInputRef: React.RefObject<HTMLInputElement | null>;
  theme: ThemeMode | string;
  backdropMode: BackdropMode | string;
  windowsBuild?: number;
  accentHex: string;
  locale: LocaleCode;
  reducedMotion: string;
  globalSpeedLimitBps: number | null;
  basketVisible: boolean;
  onChangeTheme: (theme: ThemeMode) => void;
  onChangeBackdrop: (backdrop: BackdropMode) => void;
  onChangeAccent: (hex: string) => void;
  onChangeLocale: (locale: LocaleCode) => void;
  onSetGlobalSpeedLimit: (bps: number | null) => void;
  onToggleBasket: () => void;
}

const SPEED_PRESETS: Array<{ label: string; bps: number | null }> = [
  { label: "Unlimited", bps: null },
  { label: "512 KB/s", bps: 512 * 1024 },
  { label: "2 MB/s", bps: 2 * 1024 * 1024 },
  { label: "10 MB/s", bps: 10 * 1024 * 1024 },
  { label: "50 MB/s", bps: 50 * 1024 * 1024 },
];

export const Titlebar: React.FC<TitlebarProps> = ({
  search,
  onSearchChange,
  searchInputRef,
  theme,
  backdropMode,
  windowsBuild = 0,
  accentHex,
  locale,
  reducedMotion,
  globalSpeedLimitBps,
  basketVisible,
  onChangeTheme,
  onChangeBackdrop,
  onChangeAccent,
  onChangeLocale,
  onSetGlobalSpeedLimit,
  onToggleBasket,
}) => {
  const { t } = useI18n();
  const { silk, exit, reduced } = useZingMotion(reducedMotion);
  const [globalBps, setGlobalBps] = useState(0);
  const [activeCount, setActiveCount] = useState(0);
  const [isMaximized, setIsMaximized] = useState(false);
  const [showSpeedPop, setShowSpeedPop] = useState(false);
  const [showAppearancePop, setShowAppearancePop] = useState(false);
  const [customKbps, setCustomKbps] = useState(
    globalSpeedLimitBps ? String(Math.round(globalSpeedLimitBps / 1024)) : ""
  );
  const unlistenRef = useRef<(() => void) | null>(null);

  useEffect(() => {
    setCustomKbps(
      globalSpeedLimitBps ? String(Math.round(globalSpeedLimitBps / 1024)) : ""
    );
  }, [globalSpeedLimitBps]);

  useEffect(() => {
    const sync = () => {
      const snap = telemetryStore.getGlobal();
      setGlobalBps(snap.displayGlobalBps);
      setActiveCount(snap.activeCount);
    };
    sync();
    return telemetryStore.subscribeGlobal(sync);
  }, []);

  useEffect(() => {
    if (!isTauriRuntime()) return;
    let cancelled = false;
    const win = getCurrentWindow();
    win
      .isMaximized()
      .then((max) => {
        if (!cancelled) setIsMaximized(max);
      })
      .catch(() => {});
    let resizeTimer: number | null = null;
    win
      .onResized(() => {
        if (resizeTimer !== null) window.clearTimeout(resizeTimer);
        resizeTimer = window.setTimeout(() => {
          resizeTimer = null;
          win
            .isMaximized()
            .then((max) => {
              if (!cancelled) setIsMaximized(max);
            })
            .catch(() => {});
        }, 100);
      })
      .then((unlisten) => {
        if (cancelled) {
          unlisten();
        } else {
          unlistenRef.current = unlisten;
        }
      })
      .catch(() => {});
    return () => {
      cancelled = true;
      if (resizeTimer !== null) window.clearTimeout(resizeTimer);
      unlistenRef.current?.();
      unlistenRef.current = null;
    };
  }, []);

  const cycleTheme = () => {
    const next: ThemeMode =
      theme === "system" ? "dark" : theme === "dark" ? "light" : "system";
    onChangeTheme(next);
  };

  const handleMinimize = () => {
    if (isTauriRuntime()) getCurrentWindow().minimize().catch(() => {});
  };

  const handleToggleMaximize = () => {
    if (isTauriRuntime()) getCurrentWindow().toggleMaximize().catch(() => {});
  };

  const handleClose = () => {
    if (isTauriRuntime()) getCurrentWindow().close().catch(() => {});
  };

  const ThemeIcon = theme === "dark" ? Moon : theme === "light" ? Sun : Monitor;

  return (
    <header
      className="flex h-[38px] shrink-0 items-center justify-between border-b border-[var(--border-subtle)] bg-[var(--surface-titlebar)] pl-3"
      data-tauri-drag-region
    >
      {/* Left: Brand mark + drag region */}
      <div className="flex items-center gap-2.5" data-tauri-drag-region>
        <img
          src={zingIconUrl}
          alt="Zing"
          draggable={false}
          data-tauri-drag-region
          className="h-5 w-5 rounded-[5px] object-contain"
        />
        <span
          className="text-[13px] font-semibold tracking-tight text-[var(--text-primary)]"
          data-tauri-drag-region
        >
          {t("app.name")}
        </span>
      </div>

      {/* Center: Quick search */}
      <div className="mx-4 flex max-w-[340px] flex-1 items-center">
        <div className="relative flex w-full items-center">
          <Search
            className="pointer-events-none absolute left-2.5 h-3.5 w-3.5 text-[var(--text-muted)]"
            strokeWidth={1.5}
          />
          <input
            ref={searchInputRef}
            type="text"
            value={search}
            onChange={(e) => onSearchChange(e.target.value)}
            placeholder={t("titlebar.searchPlaceholder")}
            className="h-[26px] w-full rounded-md border border-[var(--border-subtle)] bg-[var(--surface-input)] pl-8 pr-7 text-[12px] text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:border-[var(--accent)] focus:outline-none"
          />
          {search && (
            <button
              type="button"
              onClick={() => onSearchChange("")}
              aria-label="Clear search"
              className="absolute right-1.5 rounded p-0.5 text-[var(--text-muted)] hover:text-[var(--text-primary)]"
            >
              <X className="h-3 w-3" />
            </button>
          )}
        </div>
      </div>

      {/* Right: Global speed pill, quick controls, native Windows 11 caption buttons */}
      <div className="flex h-full items-center gap-1">
        {/* Speed Pill */}
        <div className="relative">
          <button
            type="button"
            onClick={() => {
              setShowSpeedPop((s) => !s);
              setShowAppearancePop(false);
            }}
            title={t("titlebar.speedLimit")}
            className={`font-telemetry flex h-[26px] items-center gap-1.5 rounded-md border px-2 text-[11.5px] font-medium transition-colors ${
              globalSpeedLimitBps
                ? "border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--text-primary)]"
                : "border-[var(--border-subtle)] bg-[var(--surface-input)] text-[var(--text-secondary)] hover:border-[var(--border-strong)] hover:text-[var(--text-primary)]"
            }`}
          >
            <Gauge className="h-3.5 w-3.5 text-[var(--accent)]" strokeWidth={1.5} />
            <span className="min-w-[68px] text-right">{formatSpeed(globalBps)}</span>
            {activeCount > 0 && (
              <span className="h-1.5 w-1.5 rounded-full bg-[var(--accent)]" />
            )}
          </button>

          <AnimatePresence>
            {showSpeedPop && (
              <React.Fragment key="speed-popover">
                <div
                  className="fixed inset-0 z-40"
                  onClick={() => setShowSpeedPop(false)}
                />
                <motion.div
                  initial={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.96, y: -4 }}
                  animate={{ opacity: 1, scale: 1, y: 0 }}
                  exit={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.97, y: -3, transition: exit }}
                  transition={silk}
                  className="zing-popover absolute end-0 top-8 z-50 w-[232px] rounded-xl p-3 text-xs"
                >
                  <div className="mb-2 flex items-center justify-between">
                    <span className="font-semibold text-[var(--text-primary)]">
                      {t("titlebar.speedLimit")}
                    </span>
                    <span className="font-telemetry text-[11px] text-[var(--text-muted)]">
                      {globalSpeedLimitBps
                        ? formatSpeed(globalSpeedLimitBps)
                        : t("titlebar.unlimited")}
                    </span>
                  </div>
                  <div className="mb-2.5 grid grid-cols-2 gap-1">
                    {SPEED_PRESETS.map((p) => {
                      const active = globalSpeedLimitBps === p.bps;
                      return (
                        <button
                          key={p.label}
                          type="button"
                          onClick={() => {
                            onSetGlobalSpeedLimit(p.bps);
                            setShowSpeedPop(false);
                          }}
                          className={`font-telemetry rounded-md border px-2 py-1 text-[11px] transition-colors ${
                            active
                              ? "border-[var(--accent)] bg-[var(--accent)] text-[var(--accent-contrast)]"
                              : "border-[var(--border-subtle)] text-[var(--text-secondary)] hover:border-[var(--border-strong)] hover:text-[var(--text-primary)]"
                          }`}
                        >
                          {p.bps === null ? t("titlebar.unlimited") : p.label}
                        </button>
                      );
                    })}
                  </div>
                  <form
                    className="flex items-center gap-1.5"
                    onSubmit={(e) => {
                      e.preventDefault();
                      const val = Number(customKbps);
                      if (!customKbps.trim() || !Number.isFinite(val) || val <= 0) {
                        onSetGlobalSpeedLimit(null);
                      } else {
                        onSetGlobalSpeedLimit(Math.round(val * 1024));
                      }
                      setShowSpeedPop(false);
                    }}
                  >
                    <input
                      type="number"
                      min={0}
                      placeholder="KB/s"
                      value={customKbps}
                      onChange={(e) => setCustomKbps(e.target.value)}
                      className="font-telemetry w-full rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2 py-1 text-[11px] text-[var(--text-primary)]"
                    />
                    <button
                      type="submit"
                      className="rounded-md bg-[var(--accent)] px-2.5 py-1 text-[11px] font-medium text-[var(--accent-contrast)]"
                    >
                      {t("inspector.apply")}
                    </button>
                  </form>
                </motion.div>
              </React.Fragment>
            )}
          </AnimatePresence>
        </div>

        {/* Floating Drop Basket toggle */}
        <button
          type="button"
          onClick={onToggleBasket}
          title={t("titlebar.dropBasket")}
          className={`flex h-[26px] w-[28px] items-center justify-center rounded-md transition-colors ${
            basketVisible
              ? "bg-[var(--accent-soft)] text-[var(--accent)]"
              : "text-[var(--text-secondary)] hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)]"
          }`}
        >
          <PictureInPicture2 className="h-3.5 w-3.5" strokeWidth={1.5} />
        </button>

        {/* Quick Appearance/Accent Popover trigger */}
        <button
          type="button"
          onClick={() => {
            setShowAppearancePop((s) => !s);
            setShowSpeedPop(false);
          }}
          title={t("titlebar.appearance")}
          className="flex h-[26px] w-[28px] items-center justify-center rounded-md text-[var(--text-secondary)] transition-colors hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)]"
        >
          <Palette className="h-3.5 w-3.5" strokeWidth={1.5} />
        </button>

        {/* Theme Cycle Toggle */}
        <button
          type="button"
          onClick={cycleTheme}
          title={t("titlebar.themeToggle")}
          className="mr-1 flex h-[26px] w-[28px] items-center justify-center rounded-md text-[var(--text-secondary)] transition-colors hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)]"
        >
          <ThemeIcon className="h-3.5 w-3.5" strokeWidth={1.5} />
        </button>

        {/* Native Windows 11 caption button geometry (46x38px) */}
        <div className="flex h-full items-stretch">
          <button
            type="button"
            onClick={handleMinimize}
            aria-label={t("titlebar.minimize")}
            className="flex h-full w-[46px] items-center justify-center text-[var(--text-secondary)] transition-colors hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)]"
          >
            <Minus className="h-3.5 w-3.5" strokeWidth={1.5} />
          </button>
          <button
            type="button"
            onClick={handleToggleMaximize}
            aria-label={t("titlebar.maximize")}
            className="flex h-full w-[46px] items-center justify-center text-[var(--text-secondary)] transition-colors hover:bg-[var(--surface-row-hover)] hover:text-[var(--text-primary)]"
          >
            {isMaximized ? (
              <Copy className="h-3 w-3" strokeWidth={1.5} />
            ) : (
              <Square className="h-3 w-3" strokeWidth={1.5} />
            )}
          </button>
          <button
            type="button"
            onClick={handleClose}
            aria-label={t("titlebar.close")}
            className="flex h-full w-[46px] items-center justify-center text-[var(--text-secondary)] transition-colors hover:bg-[#E81123] hover:text-white"
          >
            <X className="h-3.5 w-3.5" strokeWidth={1.6} />
          </button>
        </div>
      </div>

      <AnimatePresence>
        {showAppearancePop && (
          <AppearancePopover
            key="appearance-popover"
            theme={theme}
            backdropMode={backdropMode}
            windowsBuild={windowsBuild}
            accentHex={accentHex}
            locale={locale}
            reducedMotion={reducedMotion}
            onChangeTheme={onChangeTheme}
            onChangeBackdrop={onChangeBackdrop}
            onChangeAccent={onChangeAccent}
            onChangeLocale={onChangeLocale}
            onClose={() => setShowAppearancePop(false)}
          />
        )}
      </AnimatePresence>
    </header>
  );
};
