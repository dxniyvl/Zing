import { describe, expect, it } from "vitest";
import {
  formatInfoHashShort,
  formatRatio,
  isMagnetUri,
  isTorrentUrlOrMagnet,
} from "../lib/format";
import { telemetryStore } from "../lib/telemetryStore";
import { advanceTorrentPromptQueue, enqueueTorrentPromptRequests } from "../App";

describe("Torrent UI Helpers", () => {
  it("formats share ratios cleanly without float drift", () => {
    expect(formatRatio(null)).toBe("0.0x");
    expect(formatRatio(undefined)).toBe("0.0x");
    expect(formatRatio(-5)).toBe("0.0x");
    expect(formatRatio(0)).toBe("0.0x");
    expect(formatRatio(100)).toBe("1.0x");
    expect(formatRatio(150)).toBe("1.5x");
    expect(formatRatio(125)).toBe("1.25x");
    expect(formatRatio(203)).toBe("2.03x");
  });

  it("formats short infohashes and preserves ephemeral label", () => {
    expect(formatInfoHashShort("")).toBe("--");
    expect(formatInfoHashShort(null)).toBe("--");
    expect(formatInfoHashShort("ephemeral")).toBe("ephemeral");
    expect(formatInfoHashShort("0123456789abcdef")).toBe("01234567…cdef");
    expect(formatInfoHashShort("short")).toBe("short");
  });

  it("detects magnet URIs and torrent URLs accurately", () => {
    expect(isMagnetUri("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567")).toBe(true);
    expect(isMagnetUri("  MAGNET:?xt=urn:btih:ABCDEF  ")).toBe(true);
    expect(isMagnetUri("https://example.com/file.torrent")).toBe(false);

    expect(isTorrentUrlOrMagnet("magnet:?xt=urn:btih:0123456789abcdef")).toBe(true);
    expect(isTorrentUrlOrMagnet("https://example.com/releases/ubuntu.torrent")).toBe(true);
    expect(isTorrentUrlOrMagnet("http://example.com/path/archive.TORRENT?token=abc")).toBe(true);
    expect(isTorrentUrlOrMagnet("https://example.com/releases/ubuntu.iso")).toBe(false);
    expect(isTorrentUrlOrMagnet("not a url")).toBe(false);
  });

  it("ingests torrent upload speed, peers, seeds, and seeding status into telemetryStore", () => {
    telemetryStore.ingestTick({
      tick_ms: 1000,
      global_bps: 2048,
      active_count: 1,
      queued_count: 0,
      overall_ratio: 0.75,
      items: [
        {
          id: "tor-1",
          dl_bytes: 750,
          total_bytes: 1000,
          bps: 2048,
          eta_s: 1,
          conn: 12,
          stage_pct: null,
          up_bps: 4096,
          uploaded_bytes: 1500,
          peers: 12,
          seeds: 4,
          seeding: true,
        },
      ],
    });

    const m = telemetryStore.getItem("tor-1");
    expect(m).toBeDefined();
    expect(m?.dlBytes).toBe(750);
    expect(m?.totalBytes).toBe(1000);
    expect(m?.upBps).toBe(4096);
    expect(m?.uploadedBytes).toBe(1500);
    expect(m?.peers).toBe(12);
    expect(m?.seeds).toBe(4);
    expect(m?.seeding).toBe(true);
  });

  it("enqueues and advances multiple dropped torrent prompts in strict FIFO order (AUD-062)", () => {
    const q1 = enqueueTorrentPromptRequests([], [
      { filename: "first.torrent", torrent_base64: "AAA=" },
      { filename: "second.torrent", torrent_base64: "BBB=" },
      { filename: "third.torrent", torrent_base64: "CCC=" },
    ]);
    expect(q1.map((x) => x.filename)).toEqual(["first.torrent", "second.torrent", "third.torrent"]);
    const q2 = advanceTorrentPromptQueue(q1);
    expect(q2.map((x) => x.filename)).toEqual(["second.torrent", "third.torrent"]);
    const q3 = advanceTorrentPromptQueue(q2);
    expect(q3.map((x) => x.filename)).toEqual(["third.torrent"]);
    expect(advanceTorrentPromptQueue(q3)).toEqual([]);
  });
});
