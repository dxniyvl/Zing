import { beforeEach, describe, expect, it, vi } from "vitest";

type Listener<T> = (arg: T) => void;

interface MockPort {
  onMessage: { addListener: (fn: Listener<unknown>) => void };
  onDisconnect: { addListener: (fn: Listener<MockPort>) => void };
  postMessage: ReturnType<typeof vi.fn>;
  disconnect: ReturnType<typeof vi.fn>;
  emitMessage: (msg: unknown) => void;
  emitDisconnect: (errorMsg?: string) => void;
  error?: { message?: string };
}

const createdPorts: MockPort[] = [];

function makeMockPort(): MockPort {
  const msgListeners: Array<Listener<unknown>> = [];
  const discListeners: Array<Listener<MockPort>> = [];
  const port: MockPort = {
    onMessage: {
      addListener: (fn) => msgListeners.push(fn),
    },
    onDisconnect: {
      addListener: (fn) => discListeners.push(fn),
    },
    postMessage: vi.fn(),
    disconnect: vi.fn(),
    emitMessage: (msg) => {
      for (const fn of msgListeners) fn(msg);
    },
    emitDisconnect: (errorMsg) => {
      if (errorMsg) port.error = { message: errorMsg };
      for (const fn of discListeners) fn(port);
    },
  };
  createdPorts.push(port);
  return port;
}

const connectNativeMock = vi.fn(() => makeMockPort());

vi.mock("webextension-polyfill", () => ({
  default: {
    runtime: {
      connectNative: connectNativeMock,
      lastError: undefined,
    },
  },
}));

describe("@zing/extension NativeHostClient lifecycle & error classification", () => {
  beforeEach(() => {
    createdPorts.length = 0;
    connectNativeMock.mockClear();
  });

  it("ignores stale port onDisconnect events and recycles port on timeout", async () => {
    const { nativeHost, NativeHostError } = await import("../shared/native");
    const onReachable = vi.fn();
    const onDesktopClosed = vi.fn();
    nativeHost.setStatusHooks({ onReachable, onDesktopClosed });

    // 1. Trigger a timeout on port #1 -> port should be disconnected/recycled
    const p1Promise = nativeHost.call("ext.get_status", {}, 25);
    const port1 = createdPorts[0];
    await expect(p1Promise).rejects.toMatchObject({ kind: "timeout" });
    expect(port1.disconnect).toHaveBeenCalledTimes(1);

    // 2. Open port #2 with a live request
    const p2Promise = nativeHost.call<{ connected: boolean }>("ext.get_status", {}, 1000);
    const port2 = createdPorts[1];
    expect(port2).toBeDefined();

    // Fire a late/stale onDisconnect from port1 -> MUST NOT reject p2 or clobber port2
    port1.emitDisconnect("Specified native messaging host not found.");

    const req2 = port2.postMessage.mock.calls[0][0] as { id: string };
    port2.emitMessage({
      v: 1,
      kind: "res",
      id: req2.id,
      ok: true,
      result: { connected: true },
    });
    await expect(p2Promise).resolves.toEqual({ connected: true });
    expect(onReachable).toHaveBeenCalledTimes(1);

    // 3. RPC error saying desktop is unreachable -> classified as desktop_closed + hook fired
    const p3Promise = nativeHost.call("ext.get_status", {}, 1000);
    const req3 = port2.postMessage.mock.calls[1][0] as { id: string };
    port2.emitMessage({
      v: 1,
      kind: "res",
      id: req3.id,
      ok: false,
      error: {
        code: "INTERNAL_ERROR",
        message: "Zing desktop app is not reachable: file not found",
        retryable: true,
      },
    });
    await expect(p3Promise).rejects.toBeInstanceOf(NativeHostError);
    expect(onDesktopClosed).toHaveBeenCalledTimes(1);

    // 3b. Cold-start timeout RPC errors are classified as desktop_closed (not generic rpc_error)
    const p3bPromise = nativeHost.call("ext.intercept_download", {}, 1000);
    const req3b = port2.postMessage.mock.calls[2][0] as { id: string };
    port2.emitMessage({
      v: 1,
      kind: "res",
      id: req3b.id,
      ok: false,
      error: {
        code: "INTERNAL_ERROR",
        message: "Zing desktop app RPC timed out after cold-start",
        retryable: true,
      },
    });
    await expect(p3bPromise).rejects.toMatchObject({ kind: "desktop_closed" });
    expect(onDesktopClosed).toHaveBeenCalledTimes(2);

    // 4. Missing native host reported via chrome.runtime.lastError -> classified as host_missing
    (globalThis as unknown as { chrome?: unknown }).chrome = {
      runtime: { lastError: { message: "Specified native messaging host not found." } },
    };
    const p4Promise = nativeHost.call("ext.get_status", {}, 1000);
    port2.emitDisconnect();
    await expect(p4Promise).rejects.toMatchObject({ kind: "host_missing" });
    delete (globalThis as unknown as { chrome?: unknown }).chrome;
  });

  it("isolates background reportMediaStream timeouts so active interceptDownload is never disconnected", async () => {
    const { nativeHost } = await import("../shared/native");

    // Kick off an active interceptDownload on nativeHost's port
    const interceptPromise = nativeHost.interceptDownload({
      url: "https://example.com/big.iso",
      method: "GET",
      request_headers: {},
      cookies: [],
      ephemeral_session: false,
      ui_behavior: "auto_start",
    });
    const interactivePort = createdPorts[0];
    expect(interactivePort).toBeDefined();
    const interceptReq = interactivePort.postMessage.mock.calls[0][0] as { id: string };

    // Trigger 2 consecutive timeouts on reportMediaStream (which uses the isolated media port)
    const mediaClientModule = await import("../shared/native");
    const m1 = mediaClientModule.nativeMediaHost.call("ext.report_media_stream", {}, 15);
    const mediaPort = createdPorts[1];
    expect(mediaPort).toBeDefined();
    expect(mediaPort).not.toBe(interactivePort);
    await expect(m1).rejects.toMatchObject({ kind: "timeout" });

    const m2 = mediaClientModule.nativeMediaHost.call("ext.report_media_stream", {}, 15);
    await expect(m2).rejects.toMatchObject({ kind: "timeout" });

    // Interactive port MUST still be connected and unaffected!
    expect(interactivePort.disconnect).not.toHaveBeenCalled();

    interactivePort.emitMessage({
      v: 1,
      kind: "res",
      id: interceptReq.id,
      ok: true,
      result: { action: "take_over", download_id: "dl-ok" },
    });
    await expect(interceptPromise).resolves.toMatchObject({ action: "take_over" });
  });
});
