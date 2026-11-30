import { describe, expect, it } from "vitest";
import {
  buildFallbackManifestSummary,
  classifyMediaRequest,
  formatMediaBytes,
  formatVariantLabel,
  inferProgressiveExtension,
  isExtractorWatchUrl,
  normalizeExtractorWatchUrl,
  parseContentRangeTotalBytes,
} from "../shared/media-sniffer";

describe("media stream sniffer", () => {
  it("detects HLS, DASH, and progressive streams while ignoring raw segments", () => {
    expect(classifyMediaRequest("https://cdn.example.com/live/master.m3u8?tok=1")).toBe("hls");
    expect(
      classifyMediaRequest("https://cdn.example.com/stream", "application/vnd.apple.mpegurl")
    ).toBe("hls");
    expect(classifyMediaRequest("https://cdn.example.com/vod/manifest.mpd")).toBe("dash");
    expect(classifyMediaRequest("https://cdn.example.com/vod/stream", "application/dash+xml")).toBe(
      "dash"
    );
    expect(
      classifyMediaRequest("https://cdn.example.com/clip.mp4", "video/mp4", "xmlhttprequest")
    ).toBe("progressive");
    expect(classifyMediaRequest("https://cdn.example.com/seg_001.ts", "video/mp2t", "xmlhttprequest")).toBeNull();
    expect(classifyMediaRequest("https://cdn.example.com/chunk.m4s", "video/iso.segment", "xmlhttprequest")).toBeNull();
  });

  it("formats quality labels and byte sizes cleanly", () => {
    expect(
      formatVariantLabel({
        variant_id: "v1",
        width: 1920,
        height: 1080,
        fps: 60,
        vcodec: "avc1",
        acodec: null,
        bandwidth_bps: 4_000_000,
        estimated_bytes: 120_000_000,
      })
    ).toBe("1080p60 MP4");
    expect(
      formatVariantLabel({
        variant_id: "v1_30",
        width: 1920,
        height: 1080,
        fps: 30,
        vcodec: "avc1",
        acodec: null,
        bandwidth_bps: 3_000_000,
        estimated_bytes: 90_000_000,
      })
    ).toBe("1080p MP4");
    expect(
      formatVariantLabel({
        variant_id: "v2",
        width: 3840,
        height: 2160,
        fps: 30,
        vcodec: "av01",
        acodec: null,
        bandwidth_bps: 12_000_000,
        estimated_bytes: null,
      })
    ).toBe("4K MP4");
    expect(formatMediaBytes(142 * 1024 * 1024)).toBe("142.0 MB");
    expect(formatMediaBytes(null)).toBe("--");
  });

  it("ignores googlevideo.com MSE videoplayback chunks so YouTube never produces broken entries", () => {
    expect(
      classifyMediaRequest(
        "https://rr2---sn-ab5l6nzy.googlevideo.com/videoplayback?expire=1700000000&mime=video%2Fmp4&range=0-1048575",
        "video/mp4",
        "xmlhttprequest"
      )
    ).toBeNull();
    expect(
      classifyMediaRequest(
        "https://r1---sn-example.googlevideo.com/videoplayback?itag=251&mime=audio%2Fwebm&range=500000-999999",
        "audio/webm",
        "xmlhttprequest"
      )
    ).toBeNull();
    expect(
      classifyMediaRequest(
        "https://edge.example.com/videoplayback?id=abc&range=0-65535",
        "video/mp4",
        "xmlhttprequest"
      )
    ).toBeNull();
  });

  it("detects and normalizes SPA watch pages on YouTube and extractor-supported sites", () => {
    expect(isExtractorWatchUrl("https://www.youtube.com/watch?v=dQw4w9WgXcQ")).toBe(true);
    expect(isExtractorWatchUrl("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=42s&pp=ygU")).toBe(
      true
    );
    expect(isExtractorWatchUrl("https://music.youtube.com/watch?v=abc123XYZ")).toBe(true);
    expect(isExtractorWatchUrl("https://www.youtube.com/shorts/abc123XYZ")).toBe(true);
    expect(isExtractorWatchUrl("https://youtu.be/dQw4w9WgXcQ?si=sharetoken")).toBe(true);
    expect(isExtractorWatchUrl("https://soundcloud.com/artist-name/track-title")).toBe(true);
    expect(isExtractorWatchUrl("https://www.bilibili.com/video/BV1xx411c7mD")).toBe(true);
    expect(isExtractorWatchUrl("https://www.bilibili.com/bangumi/play/ep12345")).toBe(true);
    expect(isExtractorWatchUrl("https://vimeo.com/123456789")).toBe(true);
    expect(isExtractorWatchUrl("https://player.vimeo.com/video/123456789")).toBe(true);
    expect(isExtractorWatchUrl("https://dai.ly/x8abcde")).toBe(true);
    expect(isExtractorWatchUrl("https://odysee.com/@creator/video-slug")).toBe(true);
    expect(isExtractorWatchUrl("https://x.com/user/status/1234567890")).toBe(true);
    expect(isExtractorWatchUrl("https://twitter.com/user/status/1234567890")).toBe(true);
    expect(isExtractorWatchUrl("https://clips.twitch.tv/ClipSlug123")).toBe(true);
    expect(isExtractorWatchUrl("https://clips.twitch.tv/")).toBe(false);
    expect(isExtractorWatchUrl("https://soundcloud.com/discover/sets")).toBe(false);

    // Non-watch pages and direct media files must NOT trigger extractor probing
    expect(isExtractorWatchUrl("https://www.youtube.com/")).toBe(false);
    expect(isExtractorWatchUrl("https://www.youtube.com/results?search_query=rust")).toBe(false);
    expect(isExtractorWatchUrl("https://www.youtube.com/playlist?list=PL123")).toBe(false);
    expect(isExtractorWatchUrl("https://rr1---sn.googlevideo.com/videoplayback?range=0-99")).toBe(
      false
    );
    expect(isExtractorWatchUrl("https://cdn.example.com/movie.mp4")).toBe(false);
    expect(isExtractorWatchUrl("https://cdn.example.com/live/master.m3u8")).toBe(false);

    // Normalization collapses transient seek/tracking query params on YouTube SPA transitions
    expect(
      normalizeExtractorWatchUrl("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=85s&feature=youtu.be")
    ).toBe("https://www.youtube.com/watch?v=dQw4w9WgXcQ");
    expect(
      normalizeExtractorWatchUrl("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=RD123&index=2")
    ).toBe("https://www.youtube.com/watch?v=dQw4w9WgXcQ");
  });

  it("builds fallback manifest summaries cleanly", () => {
    const summary = buildFallbackManifestSummary(
      "https://example.com/keynote/master.m3u8",
      "hls",
      "Keynote Video",
      null
    );
    expect(summary.stream_type).toBe("hls");
    expect(summary.title).toBe("Keynote Video");
    expect(summary.drm_protected).toBe(false);
    expect(summary.video_variants.length).toBe(1);
  });

  it("parses Content-Range total bytes on 206 Partial Content responses", () => {
    expect(parseContentRangeTotalBytes("bytes 0-65535/150000000")).toBe(150_000_000);
    expect(parseContentRangeTotalBytes("bytes 1000-2000/4096")).toBe(4096);
    expect(parseContentRangeTotalBytes("bytes 0-65535/*")).toBeNull();
    expect(parseContentRangeTotalBytes(null)).toBeNull();
  });

  it("infers progressive stream extensions from URL pathname or MIME type", () => {
    expect(inferProgressiveExtension("https://cdn.example.com/podcast/ep1.mp3?sig=1")).toBe("mp3");
    expect(inferProgressiveExtension("https://cdn.example.com/audio/track.m4a")).toBe("m4a");
    expect(inferProgressiveExtension("https://cdn.example.com/vid/demo.webm")).toBe("webm");
    expect(inferProgressiveExtension("https://cdn.example.com/stream?id=7", "audio/mpeg")).toBe(
      "mp3"
    );
    expect(inferProgressiveExtension("https://cdn.example.com/stream?id=8", "audio/mp4; codecs=mp4a")).toBe(
      "m4a"
    );
    expect(inferProgressiveExtension("https://cdn.example.com/stream?id=9", "video/webm")).toBe(
      "webm"
    );
    expect(inferProgressiveExtension("https://cdn.example.com/stream?id=10")).toBe("mp4");
  });
});
