import React, { useEffect, useRef, useState } from "react";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { readText } from "@tauri-apps/plugin-clipboard-manager";
import { AnimatePresence, motion } from "motion/react";
import { ArrowDownToLine, EyeOff, FolderOpen, Pause, ClipboardPaste } from "lucide-react";
import type { AppearanceState, ProgressTick } from "@zing/protocol";
import { applyAccentToDocument, DEFAULT_ACCENT_HEX } from "../lib/accent";
import { formatSpeed } from "../lib/format";
import { api, isTauriRuntime, listen, subscribeEngineTelemetry } from "../lib/ipc";
import { SpeedAverager } from "../lib/telemetryStore";
import { I18nProvider, normalizeLocale, useI18n, type LocaleCode } from "../i18n";
import { useZingMotion } from "../lib/motion";
import zingIconUrl from "../assets/zing-icon.png";

const DropBasketInner: React.FC<{ reducedMotion: string }> = ({ reducedMotion }) => {
  const { t } = useI18n();
  const { drop, exit, reduced } = useZingMotion(reducedMotion);
  const [globalBps, setGlobalBps] = useState(0);
  const [activeCount, setActiveCount] = useState(0);
  const [dragging, setDragging] = useState(false);
  const [acceptedPulse, setAcceptedPulse] = useState(false);
  const [showMenu, setShowMenu] = useState(false);
  const fillRef = useRef<HTMLDivElement | null>(null);
  const speedAvgRef = useRef<SpeedAverager>(new SpeedAverager());
  const pulseTimerRef = useRef<number | null>(null);

  useEffect(() => {
    if (!isTauriRuntime()) return;
    let cancelled = false;

    subscribeEngineTelemetry(null, (tick: ProgressTick) => {
      if (cancelled) return;
      const avgBps =
        tick.active_count === 0 && tick.global_bps === 0
          ? (speedAvgRef.current.reset(0), 0)
          : speedAvgRef.current.sample(tick.global_bps, tick.tick_ms);
      setGlobalBps(avgBps);
      setActiveCount(tick.active_count);
      const ratio = tick.overall_ratio ?? (tick.active_count > 0 ? 0.35 : 0);
      if (fillRef.current) {
        fillRef.current.style.transform = `scaleX(${Math.max(0, Math.min(1, ratio)).toFixed(4)})`;
      }
    }).catch(() => {});

    // Listen for native Tauri drag-drop (e.g. .ef2 / .txt files dropped from Explorer)
    let unlistenDrop: (() => void) | null = null;
    getCurrentWebview()
      .onDragDropEvent((event) => {
        if (event.payload.type === "over" || event.payload.type === "enter") {
          setDragging(true);
        } else if (event.payload.type === "leave") {
          setDragging(false);
        } else if (event.payload.type === "drop") {
          setDragging(false);
          triggerPulse();
          api.dispatchDroppedPayload(null, event.payload.paths).catch(() => {});
        }
      })
      .then((fn) => {
        if (cancelled) {
          fn();
        } else {
          unlistenDrop = fn;
        }
      })
      .catch(() => {});

    return () => {
      cancelled = true;
      unlistenDrop?.();
      if (pulseTimerRef.current !== null) {
        window.clearTimeout(pulseTimerRef.current);
        pulseTimerRef.current = null;
      }
    };
  }, []);

  const triggerPulse = () => {
    setAcceptedPulse(true);
    if (pulseTimerRef.current !== null) {
      window.clearTimeout(pulseTimerRef.current);
    }
    pulseTimerRef.current = window.setTimeout(() => {
      pulseTimerRef.current = null;
      setAcceptedPulse(false);
    }, 550);
  };

  const handleHtmlDragOver = (e: React.DragEvent) => {
    e.preventDefault();
    e.dataTransfer.dropEffect = "copy";
    if (!dragging) setDragging(true);
  };

  const handleHtmlDragLeave = () => {
    setDragging(false);
  };

  const handleHtmlDrop = (e: React.DragEvent) => {
    e.preventDefault();
    setDragging(false);
    const uriList = e.dataTransfer.getData("text/uri-list");
    const plain = e.dataTransfer.getData("text/plain");
    const html = e.dataTransfer.getData("text/html");
    const payload = [uriList, plain, html].filter(Boolean).join("\n");
    if (payload.trim()) {
      triggerPulse();
      api.dispatchDroppedPayload(payload, null).catch(() => {});
    }
  };

  const handlePasteClipboard = async () => {
    setShowMenu(false);
    try {
      const text = await readText();
      if (text?.trim()) {
        triggerPulse();
        await api.dispatchDroppedPayload(text, null);
      }
    } catch {
      await api.openMainWindow("add_url");
    }
  };

  return (
    <div
      onDragOver={handleHtmlDragOver}
      onDragLeave={handleHtmlDragLeave}
      onDrop={handleHtmlDrop}
      onDoubleClick={() => api.openMainWindow().catch(() => {})}
      onContextMenu={(e) => {
        e.preventDefault();
        setShowMenu((s) => !s);
      }}
      className="relative flex h-full w-full items-center justify-center p-[3px]"
    >
      <motion.div
        data-tauri-drag-region
        animate={
          reduced
            ? undefined
            : dragging
            ? { scale: 1.04 }
            : acceptedPulse
            ? { scale: [1, 1.06, 1] }
            : { scale: 1 }
        }
        transition={drop}
        className={`relative flex h-full w-full cursor-grab items-center justify-between overflow-hidden rounded-xl border px-3 active:cursor-grabbing ${
          dragging || acceptedPulse
            ? "border-[var(--accent)] bg-[var(--surface-elevated)]"
            : "border-[var(--border-strong)] bg-[var(--surface-sidebar)]"
        }`}
        style={{
          boxShadow:
            dragging || acceptedPulse ? "0 0 0 2px var(--accent-glow)" : "none",
        }}
      >
        {/* Subtle liquid ring pulse when dragging URL over basket */}
        {dragging && !reduced && (
          <motion.span
            initial={{ opacity: 0.55, scale: 0.85 }}
            animate={{ opacity: 0, scale: 1.35 }}
            transition={{ duration: 0.9, repeat: Infinity, ease: "easeOut" }}
            className="pointer-events-none absolute inset-0 rounded-xl border-2 border-[var(--accent)]"
          />
        )}

        {/* Zing Glyph */}
        <div
          data-tauri-drag-region
          className="flex h-6 w-6 shrink-0 items-center justify-center overflow-hidden rounded-md"
        >
          {dragging ? (
            <div className="flex h-full w-full items-center justify-center bg-[var(--accent)] text-[var(--accent-contrast)]">
              <ArrowDownToLine className="h-3.5 w-3.5" strokeWidth={2} />
            </div>
          ) : (
            <img
              src={zingIconUrl}
              alt="Zing"
              draggable={false}
              data-tauri-drag-region
              className="h-6 w-6 rounded-md object-contain"
            />
          )}
        </div>

        {/* Live Telemetry Readout */}
        <div data-tauri-drag-region className="min-w-0 flex-1 pl-2 text-right">
          <div className="font-telemetry truncate text-[12px] font-semibold leading-none text-[var(--text-primary)]">
            {dragging
              ? t("basket.dropHint")
              : activeCount > 0 || globalBps > 0
              ? formatSpeed(globalBps)
              : t("basket.idle")}
          </div>
          {activeCount > 0 && !dragging && (
            <div className="font-telemetry mt-0.5 text-[9.5px] leading-none text-[var(--text-muted)]">
              {activeCount} {t("common.active").toLowerCase()}
            </div>
          )}
        </div>

        {/* Bottom 2px GPU scaleX accent progress hairline */}
        <div className="pointer-events-none absolute inset-x-0 bottom-0 h-[2px] bg-[var(--border-subtle)]">
          <div
            ref={fillRef}
            className="h-full w-full bg-[var(--accent)]"
            style={{
              transformOrigin: "0 50%",
              transform: "scaleX(0)",
              willChange: "transform",
            }}
          />
        </div>
      </motion.div>

      {/* Compact inline quick menu on right-click */}
      <AnimatePresence>
        {showMenu && (
          <motion.div
            key="basket-menu"
            initial={{ opacity: 0 }}
            animate={{ opacity: 1 }}
            exit={{ opacity: 0, transition: exit }}
            className="absolute inset-0 z-20 flex items-center justify-around rounded-xl border border-[var(--border-strong)] bg-[var(--surface-elevated)] px-1"
          >
            <button
              type="button"
              title={t("basket.openZing")}
              onClick={() => {
                setShowMenu(false);
                api.openMainWindow().catch(() => {});
              }}
              className="rounded p-1.5 text-[var(--text-primary)] hover:bg-[var(--accent-soft)]"
            >
              <FolderOpen className="h-3.5 w-3.5" />
            </button>
            <button
              type="button"
              title={t("basket.pasteUrl")}
              onClick={handlePasteClipboard}
              className="rounded p-1.5 text-[var(--text-primary)] hover:bg-[var(--accent-soft)]"
            >
              <ClipboardPaste className="h-3.5 w-3.5" />
            </button>
            <button
              type="button"
              title={t("basket.pauseAll")}
              onClick={() => {
                setShowMenu(false);
                api.pauseAll().catch(() => {});
              }}
              className="rounded p-1.5 text-[var(--text-primary)] hover:bg-[var(--accent-soft)]"
            >
              <Pause className="h-3.5 w-3.5" />
            </button>
            <button
              type="button"
              title={t("basket.hide")}
              onClick={() => {
                setShowMenu(false);
                api.setBasketVisible(false).catch(() => {});
              }}
              className="rounded p-1.5 text-[var(--text-muted)] hover:bg-[var(--state-error)]/15 hover:text-[var(--state-error)]"
            >
              <EyeOff className="h-3.5 w-3.5" />
            </button>
          </motion.div>
        )}
      </AnimatePresence>
    </div>
  );
};

export const DropBasketApp: React.FC = () => {
  const [locale, setLocale] = useState<LocaleCode>("en");
  const [reducedMotion, setReducedMotion] = useState("system");

  useEffect(() => {
    const syncSettings = async () => {
      try {
        const s = await api.getSettings();
        setLocale(normalizeLocale(s.locale));
        setReducedMotion(s.reduced_motion);
        const effTheme =
          s.theme === "dark" || s.theme === "light"
            ? s.theme
            : window.matchMedia("(prefers-color-scheme: dark)").matches
            ? "dark"
            : "light";
        document.documentElement.setAttribute("data-theme", effTheme);
        applyAccentToDocument(s.accent_hex || DEFAULT_ACCENT_HEX, effTheme);
      } catch {}
    };
    syncSettings();

    if (!isTauriRuntime()) return;
    let cancelled = false;
    let unlistenAppearance: (() => void) | null = null;
    listen<AppearanceState>("zing://appearance-changed", (ev) => {
      document.documentElement.setAttribute("data-theme", ev.payload.effective_theme);
      document.documentElement.setAttribute("data-backdrop", ev.payload.effective_backdrop);
      syncSettings();
    })
      .then((fn) => {
        if (cancelled) {
          fn();
        } else {
          unlistenAppearance = fn;
        }
      })
      .catch(() => {});

    return () => {
      cancelled = true;
      unlistenAppearance?.();
    };
  }, []);

  return (
    <I18nProvider locale={locale}>
      <DropBasketInner reducedMotion={reducedMotion} />
    </I18nProvider>
  );
};
