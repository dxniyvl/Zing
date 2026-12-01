import { describe, expect, it } from "vitest";
import type { MediaToolsStatus } from "@zing/protocol";
import { getMissingTools, TOOL_META } from "../components/Overlays";

describe("Media Tools Metadata & Missing Banner Helpers", () => {
  it("exposes QuickJS-NG and stripped LGPL FFmpeg metadata sizes", () => {
    expect(TOOL_META.ytdlp).toEqual({ label: "yt-dlp", approxMb: 23 });
    expect(TOOL_META.ffmpeg).toEqual({ label: "FFmpeg (LGPL)", approxMb: 5 });
    expect(TOOL_META.quickjs).toEqual({ label: "QuickJS", approxMb: 2 });
  });

  it("reports only yt-dlp (~23 MB) as missing when FFmpeg and QuickJS are bundled", () => {
    const status: MediaToolsStatus = {
      managed_dir: "C:\\Users\\test\\AppData\\Local\\Zing\\bin",
      installing: false,
      ytdlp: {
        tool: "ytdlp",
        installed: false,
        source: "missing",
      },
      ffmpeg: {
        tool: "ffmpeg",
        installed: true,
        source: "bundled",
        path: "C:\\Program Files\\Zing\\bin\\ffmpeg\\ffmpeg.exe",
        version: "9.1",
      },
      quickjs: {
        tool: "quickjs",
        installed: true,
        source: "bundled",
        path: "C:\\Program Files\\Zing\\bin\\qjs.exe",
        version: "0.18.0",
      },
    };

    const missing = getMissingTools(status);
    expect(missing).toEqual(["ytdlp"]);
    const approxMb = missing.reduce((sum, k) => sum + TOOL_META[k].approxMb, 0);
    expect(approxMb).toBe(23);
  });

  it("returns no missing tools once all tools resolve", () => {
    const status: MediaToolsStatus = {
      managed_dir: "C:\\Users\\test\\AppData\\Local\\Zing\\bin",
      installing: false,
      ytdlp: { tool: "ytdlp", installed: true, source: "managed" },
      ffmpeg: { tool: "ffmpeg", installed: true, source: "bundled" },
      quickjs: { tool: "quickjs", installed: true, source: "bundled" },
    };

    expect(getMissingTools(status)).toEqual([]);
    expect(getMissingTools(null)).toEqual([]);
  });
});
