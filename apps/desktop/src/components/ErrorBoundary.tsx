import React from "react";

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
        <div className="flex h-full w-full items-center justify-between rounded-xl border border-[var(--border-strong)] bg-[var(--surface-elevated)] px-2.5 text-[11px] text-[var(--text-primary)]">
          <span className="truncate">UI Error</span>
          <button
            type="button"
            onClick={this.handleReload}
            className="ml-2 shrink-0 rounded bg-[var(--accent)] px-2 py-0.5 text-[10px] font-medium text-[var(--accent-contrast)]"
          >
            Reload
          </button>
        </div>
      );
    }

    return (
      <div className="flex h-screen w-screen flex-col items-center justify-center bg-[var(--surface-base)] p-6 text-center text-[var(--text-primary)]">
        <div className="max-w-md rounded-2xl border border-[var(--border-strong)] bg-[var(--surface-elevated)] p-6 shadow-xl">
          <h2 className="text-base font-semibold">Zing encountered an interface error</h2>
          <p className="mt-2 break-words font-mono text-xs text-[var(--text-secondary)]">
            {this.state.message}
          </p>
          <button
            type="button"
            onClick={this.handleReload}
            className="mt-4 rounded-lg bg-[var(--accent)] px-4 py-2 text-xs font-medium text-[var(--accent-contrast)] transition-opacity hover:opacity-90"
          >
            Reload Interface
          </button>
        </div>
      </div>
    );
  }
}
