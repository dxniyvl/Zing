import { describe, expect, it, vi } from "vitest";
import type { DownloadSummary, ServerEvent } from "@zing/protocol";
import {
  hasActiveOrSeedingDownloads,
  mergeInitialDownloads,
  subscribeThenHydrate,
} from "../lib/bootSync";
import { telemetryStore } from "../lib/telemetryStore";

function makeSummary(overrides: Partial<DownloadSummary> = {}): DownloadSummary {
  return {
    id: "dl-1",
    url: "https://example.com/file.bin",
    source_page_url: null,
    filename: "file.bin",
    save_dir: "C:\\Downloads",
    category: "programs",
    queue_id: "main",
    state: "completed",
    total_bytes: 1024,
    downloaded_bytes: 1024,
    resumable: true,
    max_connections: 8,
    active_connections: 0,
    speed_bps: 0,
    eta_seconds: null,
    speed_limit_bps: null,
    source_kind: "torrent",
    etag: null,
    last_modified: null,
    expected_checksum: null,
    error: null,
    link_refresh_armed: false,
    created_at_ms: 1_700_000_000_000,
    completed_at_ms: null,
    ephemeral_session: false,
    torrent: null,
    ...overrides,
  };
}

describe("P1.2 App boot sequence & idempotent download merge", () => {
  it("subscribes to engine events strictly BEFORE invoking download.list snapshot", async () => {
    const order: string[] = [];
    let emitLive: ((evt: ServerEvent) => void) | null = null;
    let downloadsState: DownloadSummary[] = [];
    const touched = new Set<string>();

    const existing = makeSummary({ id: "dl-existing", state: "paused", downloaded_bytes: 512 });
    const midBootAdded = makeSummary({ id: "dl-midboot", state: "downloading", downloaded_bytes: 100 });

    const unlisten = await subscribeThenHydrate({
      subscribeEvents: async (cb) => {
        order.push("subscribe_events");
        emitLive = cb;
        return () => {
          order.push("unlisten");
        };
      },
      fetchSnapshot: async () => {
        order.push("download.list:start");
        // Simulate an evt.item_added firing while download.list is in flight!
        emitLive?.({
          topic: "evt.item_added",
          payload: { item: midBootAdded },
        });
        order.push("download.list:end");
        return [existing];
      },
      onEvent: (evt) => {
        if (evt.topic === "evt.item_added") {
          touched.add(evt.payload.item.id);
          downloadsState = [
            evt.payload.item,
            ...downloadsState.filter((d) => d.id !== evt.payload.item.id),
          ];
        }
      },
      onSnapshot: (snap) => {
        downloadsState = mergeInitialDownloads(snap, downloadsState, touched);
      },
      isCancelled: () => false,
    });

    expect(order[0]).toBe("subscribe_events");
    expect(order[1]).toBe("download.list:start");
    expect(downloadsState.map((d) => d.id)).toEqual(["dl-midboot", "dl-existing"]);
    unlisten?.();
  });
});

describe("P1.4 Seeding telemetry polling activation", () => {
  it("keeps telemetryStore.setPollingContext active when only a seeding torrent is present", () => {
    const seedingTorrent = makeSummary({
      id: "seed-only",
      state: "completed",
      torrent: {
        info_hash: "0123456789abcdef0123456789abcdef01234567",
        seeding: true,
        uploaded_bytes: 2048,
        upload_bps: 512,
        ratio_percent: 200,
        peers: 2,
        seeds: 1,
        piece_count: 10,
        pieces_completed: 10,
        seeding_policy: {
          mode: "unlimited",
          ratio_limit_percent: 100,
          time_limit_secs: 0,
        },
        private_torrent: false,
      },
    });

    const active = hasActiveOrSeedingDownloads([seedingTorrent]);
    expect(active).toBe(true);

    const pollFn = vi.fn().mockResolvedValue(null);
    telemetryStore.setPollingContext(active, null);
    const stop = telemetryStore.startPolling(pollFn);
    expect(pollFn).toHaveBeenCalledTimes(1);
    stop();
    telemetryStore.setPollingContext(false, null);
  });
});
