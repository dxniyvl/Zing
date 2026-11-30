import browser, { type Runtime } from "webextension-polyfill";
import type {
  AddDownloadParams,
  CookieSpec,
  ExtInterceptParams,
  ExtInterceptResult,
  ExtReportMediaStreamParams,
  ExtStatusResult,
  LinkRefreshWatcherInfo,
  MediaManifestSummary,
} from "@zing/protocol";

export const NATIVE_HOST_NAME = "com.zing.nmh";

interface NativeResponseEnvelope {
  v: number;
  kind: "res";
  id: string;
  ok: boolean;
  result?: unknown;
  error?: { code: string; message: string; retryable: boolean };
}

interface PendingCall {
  resolve: (value: unknown) => void;
  reject: (err: Error) => void;
  timer: ReturnType<typeof setTimeout>;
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
  private pending = new Map<string, PendingCall>();

  private ensurePort(): Runtime.Port {
    if (this.port) return this.port;
    const port = browser.runtime.connectNative(NATIVE_HOST_NAME);
    port.onMessage.addListener((msg: unknown) => {
      const env = msg as NativeResponseEnvelope;
      if (!env || typeof env !== "object" || !env.id) return;
      const waiter = this.pending.get(env.id);
      if (!waiter) return;
      clearTimeout(waiter.timer);
      this.pending.delete(env.id);
      if (env.ok) {
        waiter.resolve(env.result);
      } else {
        const errMsg = env.error?.message ?? "Native host RPC error";
        const err = new Error(errMsg);
        (err as Error & { code?: string }).code = env.error?.code;
        waiter.reject(err);
      }
    });
    port.onDisconnect.addListener((disconnectedPort) => {
      const portErr = (disconnectedPort as Runtime.Port & { error?: { message?: string } })?.error
        ?.message;
      const reason = portErr ?? browser.runtime.lastError?.message ?? "Native host disconnected";
      this.port = null;
      for (const [id, waiter] of this.pending.entries()) {
        clearTimeout(waiter.timer);
        waiter.reject(new Error(reason));
        this.pending.delete(id);
      }
    });
    this.port = port;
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
        reject(err instanceof Error ? err : new Error(String(err)));
        return;
      }

      const id = nextReqId();
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`Native Messaging RPC '${method}' timed out after ${timeoutMs}ms`));
      }, timeoutMs);

      this.pending.set(id, {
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
        this.port = null;
        reject(err instanceof Error ? err : new Error(String(err)));
      }
    });
  }

  getStatus(): Promise<ExtStatusResult> {
    return this.call<ExtStatusResult>("ext.get_status", {}, 2500);
  }

  getRefreshWatchers(): Promise<{ watchers: LinkRefreshWatcherInfo[] }> {
    return this.call<{ watchers: LinkRefreshWatcherInfo[] }>("ext.get_refresh_watchers", {}, 2500);
  }

  interceptDownload(params: ExtInterceptParams): Promise<ExtInterceptResult> {
    return this.call<ExtInterceptResult>(
      "ext.intercept_download",
      params as unknown as Record<string, unknown>,
      6000
    );
  }

  refreshAddress(
    id: string,
    newUrl: string,
    headers: Record<string, string>,
    cookies: CookieSpec[]
  ): Promise<{ item: unknown }> {
    return this.call<{ item: unknown }>(
      "download.refresh_address",
      { id, new_url: newUrl, headers, cookies, resume: true },
      6000
    );
  }

  addBatch(items: AddDownloadParams[]): Promise<{ added_ids: string[] }> {
    return this.call<{ added_ids: string[] }>(
      "download.add_batch",
      { items, queue_id: "main" },
      6000
    );
  }

  addDownload(params: AddDownloadParams): Promise<{ item: unknown }> {
    return this.call<{ item: unknown }>(
      "download.add",
      params as unknown as Record<string, unknown>,
      6000
    );
  }

  reportMediaStream(params: ExtReportMediaStreamParams): Promise<MediaManifestSummary> {
    return this.call<MediaManifestSummary>(
      "ext.report_media_stream",
      params as unknown as Record<string, unknown>,
      10000
    );
  }
}

export const nativeHost = new NativeHostClient();
