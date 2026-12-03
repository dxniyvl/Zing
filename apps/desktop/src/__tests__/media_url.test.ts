import { describe, expect, it } from "vitest";
import { looksLikeMediaManifestUrl, looksLikePlaylistUrl } from "../lib/mediaUrl";

describe("desktop media & playlist URL classification parity", () => {
  it("recognizes aligned extractor domains and direct HLS/DASH manifests", () => {
    const positive = [
      "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
      "https://music.youtube.com/watch?v=abc123",
      "https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ",
      "https://youtu.be/dQw4w9WgXcQ",
      "https://www.youtu.be/dQw4w9WgXcQ",
      "https://vimeo.com/123456789",
      "https://player.vimeo.com/video/123456789",
      "https://soundcloud.com/artist/track-name",
      "https://www.bilibili.com/video/BV1xx411c7mD",
      "https://www.bilibili.com/bangumi/play/ep12345",
      "https://b23.tv/abc123",
      "https://dai.ly/x8abcde",
      "https://www.dailymotion.com/video/x8abcde",
      "https://www.tiktok.com/@creator/video/7123456789",
      "https://x.com/user/status/1234567890",
      "https://twitter.com/user/status/1234567890",
      "https://rumble.com/v1abcde-title.html",
      "https://odysee.com/@channel/video-slug",
      "https://www.instagram.com/reel/Cx9AbCdEfGh/?igsh=abc",
      "https://www.instagram.com/reels/Cx9AbCdEfGh/",
      "https://www.instagram.com/p/Cx9AbCdEfGh/",
      "https://www.instagram.com/tv/Cx9AbCdEfGh/",
      "https://www.instagram.com/stories/natgeo/34567890123/",
      "https://instagr.am/p/Cx9AbCdEfGh/",
      "https://clips.twitch.tv/FunClipSlug",
      "https://drive.google.com/file/d/1AbCdEfGhIjKlMnOpQrStUvWxYz/view?usp=sharing",
      "https://drive.google.com/open?id=1AbCdEfGhIjKlMnOpQrStUvWxYz",
      "https://cdn.example.com/live/master.m3u8",
      "https://cdn.example.com/vod/manifest.mpd",
    ];
    for (const u of positive) {
      expect(looksLikeMediaManifestUrl(u), u).toBe(true);
    }

    const negative = [
      "https://rr1---sn.googlevideo.com/videoplayback?id=1",
      "https://cdn.example.com/archive.zip",
      "https://cdn.example.com/video.mp4",
      "https://soundcloud.com/discover/sets",
      "https://clips.twitch.tv/",
      "https://www.youtube.com/results?search_query=rust",
      "https://drive.google.com/drive/folders/1AbCdEfGhIjKlMnOp",
      "https://drive.google.com/uc?export=download&id=1AbCdEfGhIjKlMnOp",
      "https://www.instagram.com/",
      "https://www.instagram.com/reels/",
      "https://www.instagram.com/reels/audio/123456789/",
      "https://www.instagram.com/explore/",
    ];
    for (const u of negative) {
      expect(looksLikeMediaManifestUrl(u), u).toBe(false);
    }
  });

  it("recognizes YouTube and SoundCloud playlist & channel listing URLs", () => {
    expect(looksLikePlaylistUrl("https://www.youtube.com/playlist?list=PL123")).toBe(true);
    expect(looksLikePlaylistUrl("https://www.youtube.com/@ZingDev/videos")).toBe(true);
    expect(looksLikePlaylistUrl("https://www.youtube.com/@ZingDev/shorts")).toBe(true);
    expect(looksLikePlaylistUrl("https://www.youtube.com/@ZingDev/streams")).toBe(true);
    expect(looksLikePlaylistUrl("https://www.youtube.com/@ZingDev/playlists")).toBe(true);
    expect(looksLikePlaylistUrl("https://soundcloud.com/artist/sets/album")).toBe(true);
    expect(looksLikePlaylistUrl("https://www.youtube.com/watch?v=abc&list=PL123")).toBe(false);
  });
});
