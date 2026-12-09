import React from "react";
import { normalizeLocale, translate, type TranslationKey } from "../i18n";

function tSafe(key: TranslationKey, fallback: string): string {
  try {
    const lang = typeof document !== "undefined" ? document.documentElement.lang : "en";
    return translate(normalizeLocale(lang), key);
  } catch {
    return fallback;
  }
}

interface ErrorBoundaryState {
  hasError: boolean;
  message: string;
}

export class ErrorBoundary extends React.Component<
  { children: React.ReactNode; compact?: boolean },
  ErrorBoundaryState
> {
  constructor(props: { children: React.ReactNode; compact?: boolean }) {
    super(props);
    this.state = { hasError: false, message: "" };
  }

  static getDerivedStateFromError(error: unknown): ErrorBoundaryState {
    const message =
      error instanceof Error
        ? error.message
        : typeof error === "string"
        ? error
        : "Unexpected rendering error";
    return { hasError: true, message };
  }

  override componentDidCatch(error: unknown, info: React.ErrorInfo): void {
    console.error("[Zing UI ErrorBoundary]", error, info.componentStack);
  }

  private handleReload = () => {
    window.location.reload();
  };

  override render(): React.ReactNode {
    if (!this.state.hasError) {
      return this.props.children;
    }

    if (this.props.compact) {
      return (
        <div className="zing-popover flex h-full w-full items-center justify-between rounded-xl px-2.5 text-[11px] text-[var(--text-primary)]">
          <span className="truncate">{tSafe("errorBoundary.compactTitle", "UI Error")}</span>
          <button
            type="button"
            onClick={this.handleReload}
            className="ml-2 shrink-0 rounded bg-[var(--accent)] px-2 py-0.5 text-[10px] font-medium text-[var(--accent-contrast)]"
          >
            {tSafe("errorBoundary.reloadShort", "Reload")}
          </button>
        </div>
      );
    }

    return (
      <div className="relative flex h-screen w-screen flex-col items-center justify-center bg-[var(--surface-main)] p-6 text-center text-[var(--text-primary)]">
        <div
          data-tauri-drag-region
          className="fixed inset-x-0 top-0 flex h-9 items-center justify-end px-2"
        >
          <button
            type="button"
            onClick={() => {
              import("@tauri-apps/api/window")
                .then(({ getCurrentWindow }) => getCurrentWindow().close())
                .catch(() => window.close());
            }}
            className="rounded px-2.5 py-1 text-xs text-[var(--text-secondary)] hover:bg-[var(--state-error)] hover:text-white"
            title={tSafe("common.close", "Close")}
          >
            ✕
          </button>
        </div>
        <div className="zing-modal max-w-md rounded-2xl p-6">
          <h2 className="text-base font-semibold">
            {tSafe("errorBoundary.title", "Zing encountered an interface error")}
          </h2>
          <p className="mt-2 break-words font-mono text-xs text-[var(--text-secondary)]">
            {this.state.message}
          </p>
          <div className="mt-4 flex items-center justify-center gap-2">
            <button
              type="button"
              onClick={() => this.setState({ hasError: false, message: "" })}
              className="rounded-lg border border-[var(--border-strong)] px-3.5 py-2 text-xs font-medium text-[var(--text-primary)] hover:bg-[var(--surface-row-hover)]"
            >
              {tSafe("errorBoundary.tryRecover", "Try Recovering")}
            </button>
            <button
              type="button"
              onClick={this.handleReload}
              className="rounded-lg bg-[var(--accent)] px-4 py-2 text-xs font-medium text-[var(--accent-contrast)] transition-opacity hover:opacity-90"
            >
              {tSafe("errorBoundary.reloadInterface", "Reload Interface")}
            </button>
          </div>
        </div>
      </div>
    );
  }
}
