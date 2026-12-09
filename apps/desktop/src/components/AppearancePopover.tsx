import React, { useState, useEffect } from "react";
import { motion } from "motion/react";
import { Check, Moon, Sun, Monitor, Sparkles, Globe } from "lucide-react";
import type { BackdropMode, ThemeMode } from "@zing/protocol";
import { ACCENT_PRESETS, normalizeHex } from "../lib/accent";
import { isWindows10Build } from "../lib/appearance";
import { SUPPORTED_LOCALES, useI18n, type LocaleCode } from "../i18n";
import { useZingMotion } from "../lib/motion";

interface AppearancePopoverProps {
  theme: ThemeMode | string;
  backdropMode: BackdropMode | string;
  windowsBuild?: number;
  accentHex: string;
  locale: LocaleCode;
  reducedMotion: string;
  onChangeTheme: (theme: ThemeMode) => void;
  onChangeBackdrop: (backdrop: BackdropMode) => void;
  onChangeAccent: (hex: string) => void;
  onChangeLocale: (locale: LocaleCode) => void;
  onClose: () => void;
}

export const AppearancePopover: React.FC<AppearancePopoverProps> = ({
  theme,
  backdropMode,
  windowsBuild = 0,
  accentHex,
  locale,
  reducedMotion,
  onChangeTheme,
  onChangeBackdrop,
  onChangeAccent,
  onChangeLocale,
  onClose,
}) => {
  const { t } = useI18n();
  const { silk, exit, reduced } = useZingMotion(reducedMotion);
  const [hexDraft, setHexDraft] = useState(accentHex);
  const isWin10 = isWindows10Build(windowsBuild);

  useEffect(() => {
    setHexDraft(accentHex);
  }, [accentHex]);

  const handleHexChange = (val: string) => {
    setHexDraft(val);
    const norm = normalizeHex(val);
    if (norm) {
      onChangeAccent(norm);
    }
  };

  return (
    <>
      <div className="fixed inset-0 z-40" onClick={onClose} />
      <motion.div
        role="dialog"
        aria-label={t("titlebar.appearance")}
        initial={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.96, y: -4 }}
        animate={{ opacity: 1, scale: 1, y: 0 }}
        exit={reduced ? { opacity: 0 } : { opacity: 0, scale: 0.97, y: -3, transition: exit }}
        transition={silk}
        className="zing-popover fixed top-11 end-4 z-50 w-[308px] rounded-xl p-3.5 text-xs"
      >
        <div className="mb-3 flex items-center justify-between">
          <span className="flex items-center gap-1.5 text-[12px] font-semibold tracking-tight text-[var(--text-primary)]">
            <Sparkles className="h-3.5 w-3.5 text-[var(--accent)]" strokeWidth={1.5} />
            {t("titlebar.appearance")}
          </span>
        </div>

        {/* Theme segmented control */}
        <div className="mb-3">
          <label className="mb-1.5 block text-[11px] font-medium text-[var(--text-secondary)]">
            {t("settings.theme")}
          </label>
          <div className="grid grid-cols-3 gap-1 rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-input)] p-1">
            {(
              [
                { id: "system", label: t("settings.themeSystemShort"), Icon: Monitor },
                { id: "dark", label: t("settings.themeDark"), Icon: Moon },
                { id: "light", label: t("settings.themeLight"), Icon: Sun },
              ] as const
            ).map(({ id, label, Icon }) => {
              const active = theme === id;
              return (
                <button
                  key={id}
                  type="button"
                  onClick={() => onChangeTheme(id)}
                  className={`flex items-center justify-center gap-1 rounded-md px-2 py-1.5 text-[11px] font-medium transition-colors ${
                    active
                      ? "bg-[var(--accent)] text-[var(--accent-contrast)]"
                      : "text-[var(--text-secondary)] hover:text-[var(--text-primary)]"
                  }`}
                >
                  <Icon className="h-3 w-3" strokeWidth={1.6} />
                  <span className="truncate">{label}</span>
                </button>
              );
            })}
          </div>
        </div>

        {/* Window Backdrop Material */}
        <div className="mb-3">
          <label className="mb-1.5 block text-[11px] font-medium text-[var(--text-secondary)]">
            {t("settings.backdrop")}
          </label>
          <div className="grid grid-cols-3 gap-1 rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-input)] p-1">
            {(
              [
                { id: "auto", label: t("settings.backdropMica"), requiresWin11: true },
                { id: "acrylic", label: t("settings.backdropAcrylic"), requiresWin11: true },
                { id: "solid", label: t("settings.backdropSolidShort"), requiresWin11: false },
              ] as const
            ).map(({ id, label, requiresWin11 }) => {
              const disabled = isWin10 && requiresWin11;
              const active = isWin10
                ? id === "solid"
                : backdropMode === id || (id === "auto" && backdropMode === "mica");
              return (
                <button
                  key={id}
                  type="button"
                  disabled={disabled}
                  title={disabled ? t("settings.backdropWin10Disabled") : undefined}
                  onClick={() => {
                    if (!disabled) onChangeBackdrop(id);
                  }}
                  className={`rounded-md px-2 py-1 text-[11px] font-medium transition-colors ${
                    disabled
                      ? "cursor-not-allowed opacity-40 text-[var(--text-muted)]"
                      : active
                      ? "bg-[var(--accent)] text-[var(--accent-contrast)]"
                      : "text-[var(--text-secondary)] hover:text-[var(--text-primary)]"
                  }`}
                >
                  {label}
                </button>
              );
            })}
          </div>
          {isWin10 && (
            <p className="mt-1.5 text-[10.5px] leading-snug text-[var(--text-muted)]">
              {t("settings.backdropWin10Disabled")}
            </p>
          )}
        </div>

        {/* Accent Swatches + Custom Hex */}
        <div className="mb-3">
          <div className="mb-1.5 flex items-center justify-between">
            <label className="text-[11px] font-medium text-[var(--text-secondary)]">
              {t("settings.accentColor")}
            </label>
            <span className="font-telemetry text-[11px] text-[var(--text-muted)]">
              {accentHex.toUpperCase()}
            </span>
          </div>
          <div className="mb-2 flex items-center gap-1.5">
            {ACCENT_PRESETS.map((preset) => {
              const selected =
                normalizeHex(accentHex) === normalizeHex(preset.hex);
              return (
                <button
                  key={preset.id}
                  type="button"
                  title={`${preset.name} (${preset.hex})`}
                  onClick={() => onChangeAccent(preset.hex)}
                  className="relative flex h-6 w-6 items-center justify-center rounded-full border border-white/20 transition-transform hover:scale-110"
                  style={{ backgroundColor: preset.hex }}
                >
                  {selected && (
                    <Check className="h-3.5 w-3.5 text-white drop-shadow" strokeWidth={2.5} />
                  )}
                </button>
              );
            })}
          </div>
          <div className="flex items-center gap-2">
            <input
              type="color"
              aria-label={t("settings.customHex")}
              value={normalizeHex(accentHex) ?? "#71717A"}
              onChange={(e) => handleHexChange(e.target.value)}
              className="h-7 w-8 cursor-pointer rounded border border-[var(--border-strong)] bg-transparent p-0.5"
            />
            <input
              type="text"
              value={hexDraft}
              onChange={(e) => handleHexChange(e.target.value)}
              placeholder="#71717A"
              maxLength={7}
              className="font-telemetry flex-1 rounded-md border border-[var(--border-strong)] bg-[var(--surface-input)] px-2 py-1 text-[12px] text-[var(--text-primary)]"
            />
          </div>
        </div>

        {/* Instant Language Switcher */}
        <div>
          <label className="mb-1.5 flex items-center gap-1 text-[11px] font-medium text-[var(--text-secondary)]">
            <Globe className="h-3 w-3" strokeWidth={1.5} />
            {t("settings.language")}
          </label>
          <div className="grid grid-cols-2 gap-1">
            {SUPPORTED_LOCALES.map((loc) => {
              const active = locale === loc.code;
              return (
                <button
                  key={loc.code}
                  type="button"
                  onClick={() => onChangeLocale(loc.code)}
                  className={`rounded-md border px-2 py-1 text-start text-[11px] font-medium transition-colors ${
                    active
                      ? "border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--text-primary)]"
                      : "border-[var(--border-subtle)] text-[var(--text-secondary)] hover:border-[var(--border-strong)]"
                  }`}
                >
                  {loc.nativeLabel}
                </button>
              );
            })}
          </div>
        </div>
      </motion.div>
    </>
  );
};
