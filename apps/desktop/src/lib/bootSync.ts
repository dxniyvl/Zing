import type { DownloadSummary, ServerEvent } from "@zing/protocol";

/**
 * Merges live `evt.item_added` / `evt.state_changed` updates that arrived after `subscribeEngineEvents`
 * was attached with the initial `download.list` snapshot so neither pre-boot items nor mid-boot events
 * are lost or overwritten with stale state.
 */
export function mergeInitialDownloads(
  snapshot: DownloadSummary[],
  livePrev: DownloadSummary[],
  touchedIds: ReadonlySet<string>,
  removedIds?: ReadonlySet<string>
): DownloadSummary[] {
  const filteredSnap = removedIds && removedIds.size > 0
    ? snapshot.filter((item) => !removedIds.has(item.id))
    : snapshot;
  if (touchedIds.size === 0) return filteredSnap;
  const liveById = new Map<string, DownloadSummary>();
  for (const item of livePrev) {
    if (touchedIds.has(item.id) && !(removedIds && removedIds.has(item.id))) {
      liveById.set(item.id, item);
    }
  }
  const merged = filteredSnap.map((item) => liveById.get(item.id) ?? item);
  const seen = new Set(filteredSnap.map((item) => item.id));
  const prepended: DownloadSummary[] = [];
  for (const item of livePrev) {
    if (touchedIds.has(item.id) && !seen.has(item.id) && !(removedIds && removedIds.has(item.id))) {
      prepended.push(item);
    }
  }
  return [...prepended, ...merged];
}

/**
 * Returns true while any transfer is actively downloading, probing, merging, scanning,
 * or actively seeding a completed BitTorrent swarm.
 */
export function hasActiveOrSeedingDownloads(downloads: ReadonlyArray<DownloadSummary>): boolean {
  return downloads.some(
    (d) =>
      d.state === "downloading" ||
      d.state === "probing" ||
      d.state === "merging" ||
      d.state === "scanning" ||
      (d.state === "completed" && Boolean(d.torrent?.seeding))
  );
}

export interface BootSequenceDeps<THydrated> {
  subscribeEvents: (onEvent: (evt: ServerEvent) => void) => Promise<(() => void) | void>;
  fetchSnapshot: () => Promise<THydrated>;
  onEvent: (evt: ServerEvent) => void;
  onSnapshot: (data: THydrated) => void;
  isCancelled: () => boolean;
}

/**
 * Attaches discrete engine event listeners BEFORE fetching the initial state snapshot so no
 * `evt.item_added` or `evt.state_changed` notification can slip through between RPCs.
 */
export async function subscribeThenHydrate<THydrated>(
  deps: BootSequenceDeps<THydrated>
): Promise<(() => void) | undefined> {
  const unlisten = await deps.subscribeEvents(deps.onEvent);
  if (deps.isCancelled()) {
    unlisten?.();
    return undefined;
  }
  const snapshot = await deps.fetchSnapshot();
  if (deps.isCancelled()) {
    unlisten?.();
    return undefined;
  }
  deps.onSnapshot(snapshot);
  return unlisten ?? undefined;
}
