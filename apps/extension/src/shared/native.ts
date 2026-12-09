import browser, { type Runtime } from "webextension-polyfill";
import type {
  AddDownloadParams,
  CookieSpec,
  ExtInterceptParams,
  ExtInterceptResult,
  ExtOpenAddDialogParams,
  ExtReportMediaStreamParams,
  ExtStatusResult,
  LinkRefreshWatcherInfo,
  MediaManifestSummary,
} from "@zing/protocol";

export const NATIVE_HOST_NAME = "com.zing.nmh";

export type NativeErrorKind = "host_missing" | "desktop_closed" | "rpc_error" | "timeout";

export class NativeHostError extends Error {
  readonly kind: NativeErrorKind;
  readonly code?: string;
  readonly retryable?: boolean;

  constructor(
    message: string,
    kind: NativeErrorKind,
    code?: string,
    retryable?: boolean
  ) {
    super(message);
    this.name = "NativeHostError";
    this.kind = kind;
    this.code = code;
    this.retryable = retryable;
  }
}

interface NativeResponseEnvelope {
  v: number;
  kind: "res";
  id: string;
  ok: boolean;
  result?: unknown;
  error?: { code: string; message: string; retryable: boolean };
}

interface PendingCall {
  port: Runtime.Port;
  resolve: (value: unknown) => void;
  reject: (err: Error) => void;
  timer: ReturnType<typeof setTimeout>;
}

function getLastRuntimeErrorMessage(): string | undefined {
  const chromeLastErr = (
    globalThis as { chrome?: { runtime?: { lastError?: { message?: string } } } }
  ).chrome?.runtime?.lastError?.message;
  return browser.runtime.lastError?.message ?? chromeLastErr;
}

function classifyDisconnectReason(reason: string, hadMessage: boolean): NativeErrorKind {
  if (
    /not found|no such native application|forbidden|failed to start|cannot find|access.*denied/i.test(
      reason
    )
  ) {
    return "host_missing";
  }
  if (!hadMessage && /native host has exited/i.test(reason)) {
    return "host_missing";
  }
  return "desktop_closed";
}

function classifyRpcError(message: string): NativeErrorKind {
  if (
    /not reachable|failed to connect to Zing engine|Named Pipe relay is only supported|failed to launch Zing desktop|timed out before cold-start|timed out after cold-start|cold-start/i.test(
      message
    )
  ) {
    return "desktop_closed";
  }
  return "rpc_error";
}

function detectClientKind(): "nmh_firefox" | "nmh_chrome" {
  const ua = typeof navigator !== "undefined" ? navigator.userAgent : "";
  return /firefox/i.test(ua) ? "nmh_firefox" : "nmh_chrome";
}

function nextReqId(): string {
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return `ext-${crypto.randomUUID()}`;
  }
  return `ext-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
}

/**
 * Persistent Native Messaging port client to `zing-nmh.exe` (`com.zing.nmh`).
 * Fails open cleanly on disconnect or timeout so browser downloads are never lost.
 */
class NativeHostClient {
  private port: Runtime.Port | null = null;
  private portReceivedMessage = false;
  private consecutiveTimeouts = 0;
  private pending = new Map<string, PendingCall>();
  private onReachableHook?: () => void;
  private onDesktopClosedHook?: () => void;

  setStatusHooks(hooks: { onReachable?: () => void; onDesktopClosed?: () => void }): void {
    this.onReachableHook = hooks.onReachable;
    this.onDesktopClosedHook = hooks.onDesktopClosed;
  }

  hasPending(): boolean {
    return this.pending.size > 0;
  }

  private resetPort(port: Runtime.Port, rejectError?: NativeHostError): void {
    if (this.port === port) {
      this.port = null;
      this.portReceivedMessage = false;
      this.consecutiveTimeouts = 0;
    }
    try {
      port.disconnect();
    } catch {
      // Ignore disconnect errors on already-closed ports
    }
    if (rejectError) {
      for (const [id, waiter] of this.pending.entries()) {
        if (waiter.port !== port) continue;
        clearTimeout(waiter.timer);
        this.pending.delete(id);
        waiter.reject(rejectError);
      }
    }
  }

  private ensurePort(): Runtime.Port {
    if (this.port) return this.port;
    const port = browser.runtime.connectNative(NATIVE_HOST_NAME);
    this.port = port;
    this.portReceivedMessage = false;
    this.consecutiveTimeouts = 0;

    port.onMessage.addListener((msg: unknown) => {
      if (this.port !== port) return;
      const env = msg as NativeResponseEnvelope;
      if (!env || typeof env !== "object" || !env.id) return;
      this.portReceivedMessage = true;
      this.consecutiveTimeouts = 0;
      const waiter = this.pending.get(env.id);
      if (!waiter) return;
      clearTimeout(waiter.timer);
      this.pending.delete(env.id);
      if (env.ok) {
        this.onReachableHook?.();
        waiter.resolve(env.result);
      } else {
        const errMsg = env.error?.message ?? "Native host RPC error";
        const kind = classifyRpcError(errMsg);
        if (kind === "desktop_closed") {
          this.onDesktopClosedHook?.();
        } else {
          this.onReachableHook?.();
        }
        waiter.reject(
          new NativeHostError(errMsg, kind, env.error?.code, env.error?.retryable)
        );
      }
    });

    port.onDisconnect.addListener((disconnectedPort) => {
      if (this.port !== disconnectedPort) return;
      const portErr = (disconnectedPort as Runtime.Port & { error?: { message?: string } })?.error
        ?.message;
      const reason = portErr ?? getLastRuntimeErrorMessage() ?? "Native host disconnected";
      const kind = classifyDisconnectReason(reason, this.portReceivedMessage);
      if (kind === "desktop_closed") {
        this.onDesktopClosedHook?.();
      }
      this.port = null;
      this.portReceivedMessage = false;
      this.consecutiveTimeouts = 0;
      for (const [id, waiter] of this.pending.entries()) {
        if (waiter.port !== disconnectedPort) continue;
        clearTimeout(waiter.timer);
        this.pending.delete(id);
        waiter.reject(new NativeHostError(reason, kind));
      }
    });

    return port;
  }

  call<T = unknown>(
    method: string,
    params: Record<string, unknown> = {},
    timeoutMs = 5000
  ): Promise<T> {
    return new Promise<T>((resolve, reject) => {
      let port: Runtime.Port;
      try {
        port = this.ensurePort();
      } catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        reject(new NativeHostError(msg, classifyDisconnectReason(msg, false)));
        return;
      }

      const id = nextReqId();
      const timer = setTimeout(() => {
        if (!this.pending.has(id)) return;
        this.pending.delete(id);
        this.consecutiveTimeouts += 1;

        const hasOtherPendingOnPort = Array.from(this.pending.values()).some(
          (w) => w.port === port
        );
        if (!hasOtherPendingOnPort || this.consecutiveTimeouts >= 2) {
          this.resetPort(
            port,
            new NativeHostError(
              `Native host port recycled after timeout on '${method}'`,
              "timeout",
              undefined,
              true
            )
          );
        }

        reject(
          new NativeHostError(
            `Native Messaging RPC '${method}' timed out after ${timeoutMs}ms`,
            "timeout",
            undefined,
            true
          )
        );
      }, timeoutMs);

      this.pending.set(id, {
        port,
        resolve: resolve as (v: unknown) => void,
        reject,
        timer,
      });

      try {
        port.postMessage({
          v: 1,
          kind: "req",
          id,
          client: detectClientKind(),
          method,
          params,
        });
      } catch (err) {
        clearTimeout(timer);
        this.pending.delete(id);
        const msg = err instanceof Error ? err.message : String(err);
        const kind = classifyDisconnectReason(msg, this.portReceivedMessage);
        this.resetPort(port);
        reject(new NativeHostError(msg, kind));
      }
    });
  }

  getStatus(): Promise<ExtStatusResult> {
    return this.call<ExtStatusResult>("ext.get_status", {}, 2500);
  }

  getRefreshWatchers(): Promise<{ watchers: LinkRefreshWatcherInfo[] }> {
    return this.call<{ watchers: LinkRefreshWatcherInfo[] }>("ext.get_refresh_watchers", {}, 2500);
  }

  focusUi(window: "main" | "basket" = "main"): Promise<{ ok?: boolean }> {
    return this.call<{ ok?: boolean }>("system.focus_ui", { window }, 15000);
  }

  interceptDownload(params: ExtInterceptParams): Promise<ExtInterceptResult> {
    return this.call<ExtInterceptResult>(
      "ext.intercept_download",
      params as unknown as Record<string, unknown>,
      15000
    );
  }

  refreshAddress(
    id: string,
    newUrl: string,
    headers: Record<string, string>,
    cookies: CookieSpec[],
    ephemeralSession = false
  ): Promise<{ item: unknown }> {
    return this.call<{ item: unknown }>(
      "download.refresh_address",
      { id, new_url: newUrl, headers, cookies, resume: true, ephemeral_session: ephemeralSession },
      15000
    );
  }

  addBatch(items: AddDownloadParams[]): Promise<{ added_ids: string[] }> {
    return this.call<{ added_ids: string[] }>(
      "download.add_batch",
      { items, queue_id: "main" },
      15000
    );
  }

  addDownload(params: AddDownloadParams): Promise<{ item: unknown }> {
    return this.call<{ item: unknown }>(
      "download.add",
      params as unknown as Record<string, unknown>,
      15000
    );
  }

  openAddDialog(params: ExtOpenAddDialogParams): Promise<{ ok?: boolean }> {
    return this.call<{ ok?: boolean }>(
      "ext.open_add_dialog",
      params as unknown as Record<string, unknown>,
      15000
    );
  }

  reportMediaStream(params: ExtReportMediaStreamParams): Promise<MediaManifestSummary> {
    return this.call<MediaManifestSummary>(
      "ext.report_media_stream",
      params as unknown as Record<string, unknown>,
      45000
    );
  }
}

export const nativeMediaHost = new NativeHostClient();

export class IsolatedNativeHostClient extends NativeHostClient {
  override setStatusHooks(hooks: {
    onReachable?: () => void;
    onDesktopClosed?: () => void;
  }): void {
    super.setStatusHooks(hooks);
    nativeMediaHost.setStatusHooks(hooks);
  }

  override reportMediaStream(params: ExtReportMediaStreamParams): Promise<MediaManifestSummary> {
    return nativeMediaHost.call<MediaManifestSummary>(
      "ext.report_media_stream",
      params as unknown as Record<string, unknown>,
      45000
    );
  }
}

export const nativeHost = new IsolatedNativeHostClient();
