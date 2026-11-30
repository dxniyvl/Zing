/**
 * Minimal cross-browser WebExtension runtime helper for content scripts (Chrome MV3 + Firefox).
 * Replaces `webextension-polyfill` (~22 KB) in per-tab `content.js` injected at `document_start`.
 */

interface RuntimeLike {
  sendMessage?: (msg: unknown) => Promise<unknown> | void;
  onMessage?: {
    addListener: (
      cb: (
        msg: unknown,
        sender: unknown,
        sendResponse: (res?: unknown) => void
      ) => unknown
    ) => void;
  };
}

interface StorageLike {
  local?: {
    get: (key: string) => Promise<Record<string, unknown>> | void;
  };
  onChanged?: {
    addListener: (
      cb: (changes: Record<string, { newValue?: unknown }>, areaName: string) => void
    ) => void;
  };
}

function getExtNamespace(): { runtime?: RuntimeLike; storage?: StorageLike } | null {
  const g = globalThis as unknown as {
    browser?: { runtime?: RuntimeLike; storage?: StorageLike };
    chrome?: { runtime?: RuntimeLike; storage?: StorageLike };
  };
  return g.browser ?? g.chrome ?? null;
}

export function sendRuntimeMessage(msg: unknown): Promise<unknown> {
  try {
    const rt = getExtNamespace()?.runtime;
    if (!rt?.sendMessage) return Promise.resolve(undefined);
    const res = rt.sendMessage(msg);
    if (res && typeof (res as Promise<unknown>).then === "function") {
      return (res as Promise<unknown>).catch(() => undefined);
    }
    return Promise.resolve(res);
  } catch {
    return Promise.resolve(undefined);
  }
}

export function addRuntimeMessageListener(
  handler: (msg: unknown) => Promise<unknown> | unknown
): void {
  const onMsg = getExtNamespace()?.runtime?.onMessage;
  if (!onMsg) return;
  onMsg.addListener((raw, _sender, sendResponse) => {
    const out = handler(raw);
    if (out && typeof (out as Promise<unknown>).then === "function") {
      (out as Promise<unknown>)
        .then((val) => {
          try {
            sendResponse(val);
          } catch {}
        })
        .catch(() => {});
      return true;
    }
    return undefined;
  });
}

export function getLocalStorageKey(key: string): Promise<unknown> {
  try {
    const storage = getExtNamespace()?.storage?.local;
    if (!storage?.get) return Promise.resolve(undefined);
    const res = storage.get(key);
    if (res && typeof (res as Promise<Record<string, unknown>>).then === "function") {
      return (res as Promise<Record<string, unknown>>)
        .then((obj) => obj?.[key])
        .catch(() => undefined);
    }
    return Promise.resolve(undefined);
  } catch {
    return Promise.resolve(undefined);
  }
}

export function onLocalStorageChanged(
  key: string,
  cb: (newValue: unknown) => void
): void {
  try {
    const onChanged = getExtNamespace()?.storage?.onChanged;
    if (!onChanged) return;
    onChanged.addListener((changes, areaName) => {
      if (areaName === "local" && key in changes) {
        cb(changes[key]?.newValue);
      }
    });
  } catch {}
}
