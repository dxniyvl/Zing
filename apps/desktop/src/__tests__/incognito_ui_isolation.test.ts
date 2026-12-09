import { describe, expect, it } from "vitest";
import type { DownloadSummary } from "@zing/protocol";
import { filterExportableDownloads } from "../components/BatchModal";
import { resolvePersistedInspectedId } from "../App";

function makeSummary(id: string, ephemeral: boolean): DownloadSummary {
  return {
    id,
    url: `https://example.com/${id}.bin`,
    source_page_url: null,
    filename: `${id}.bin`,
    save_dir: "C:\\Downloads",
    category: "general",
    queue_id: "main",
    state: "completed",
    source_kind: "http",
    resumable: true,
    total_bytes: 1024,
    downloaded_bytes: 1024,
    speed_bps: 0,
    eta_seconds: null,
    active_connections: 0,
    max_connections: 8,
    speed_limit_bps: null,
    etag: null,
    last_modified: null,
    error: null,
    expected_checksum: null,
    created_at_ms: 0,
    completed_at_ms: 0,
    ephemeral_session: ephemeral,
    link_refresh_armed: false,
  };
}

describe("AUD-058 incognito UI isolation", () => {
  it("filterExportableDownloads omits ephemeral_session downloads from .ef2 export", () => {
    const items = [makeSummary("normal-1", false), makeSummary("secret-2", true)];
    const exported = filterExportableDownloads(items);
    expect(exported.map((d) => d.id)).toEqual(["normal-1"]);
  });

  it("resolvePersistedInspectedId returns null when inspected item is ephemeral", () => {
    const items = [makeSummary("normal-1", false), makeSummary("secret-2", true)];
    expect(resolvePersistedInspectedId("secret-2", items)).toBeNull();
    expect(resolvePersistedInspectedId("normal-1", items)).toBe("normal-1");
  });

  it("api.probeMediaManifest forwards ephemeral_session and session_token", async () => {
    const { api } = await import("../lib/ipc");
    const calls: Array<{ cmd: string; args: Record<string, unknown> }> = [];
    (globalThis as unknown as { window?: Record<string, unknown> }).window = {
      __TAURI_INTERNALS__: {
        invoke: async (cmd: string, args: Record<string, unknown>) => {
          calls.push({ cmd, args });
          return { stream_key: "k", video_variants: [], audio_tracks: [], subtitle_tracks: [] };
        },
      },
    };
    await api.probeMediaManifest("https://example.com/watch?v=1", "extractor", "tok-123", true);
    expect(calls[0]?.args?.method).toBe("media.probe_manifest");
    expect(calls[0]?.args?.params).toMatchObject({
      url: "https://example.com/watch?v=1",
      stream_type: "extractor",
      session_token: "tok-123",
      ephemeral_session: true,
    });
  });
});
