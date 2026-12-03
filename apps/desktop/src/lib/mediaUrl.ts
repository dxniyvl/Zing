const DIRECT_FILE_EXT_RE =
  /\.(?:mp4|mkv|webm|mp3|m4a|zip|7z|rar|exe|msi|pdf|iso|tar|gz|png|jpe?g|gif|webp|css|js|json|xml|svg|ts|m4s)$/i;

const SOUNDCLOUD_RESERVED_FIRST = new Set([
  "discover",
  "stream",
  "search",
  "you",
  "charts",
  "upload",
]);

const SOUNDCLOUD_RESERVED_SECOND = new Set([
  "likes",
  "reposts",
  "following",
  "followers",
  "tracks",
  "albums",
  "popular-tracks",
]);

/**
 * Returns `true` when `raw` looks like a playlist or channel video listing URL
 * supported by `yt-dlp` flat-playlist probing.
 */
export function looksLikePlaylistUrl(raw: string): boolean {
  try {
    const u = new URL(raw.trim());
    if (u.protocol !== "http:" && u.protocol !== "https:") return false;
    const host = u.hostname.toLowerCase();
    const path = u.pathname.toLowerCase();
    const hasList = Boolean(u.searchParams.get("list")?.trim());

    if (host === "youtube.com" || host.endsWith(".youtube.com")) {
      if (path.startsWith("/playlist") && hasList) return true;
      if (hasList && !path.startsWith("/watch")) return true;
      if (
        (path.startsWith("/@") || path.startsWith("/channel/") || path.startsWith("/c/")) &&
        (path.endsWith("/videos") ||
          path.endsWith("/shorts") ||
          path.endsWith("/streams") ||
          path.endsWith("/playlists"))
      ) {
        return true;
      }
    }
    if (
      (host === "soundcloud.com" || host.endsWith(".soundcloud.com")) &&
      path.includes("/sets/")
    ) {
      return true;
    }
    return false;
  } catch {
    return false;
  }
}

/**
 * Returns `true` when `raw` is a direct HLS/DASH manifest URL or a known custom-MSE /
 * video platform watch URL routed through Zing's media/yt-dlp probe flow.
 */
export function looksLikeMediaManifestUrl(raw: string): boolean {
  try {
    const u = new URL(raw.trim());
    if (u.protocol !== "http:" && u.protocol !== "https:") return false;
    const host = u.hostname.toLowerCase();
    const path = u.pathname.toLowerCase();
    if (host === "googlevideo.com" || host.endsWith(".googlevideo.com")) return false;
    if (path.endsWith(".m3u8") || path.endsWith(".mpd")) return true;
    if (DIRECT_FILE_EXT_RE.test(path)) return false;

    if (
      host === "youtube.com" ||
      host.endsWith(".youtube.com") ||
      host === "youtube-nocookie.com" ||
      host.endsWith(".youtube-nocookie.com")
    ) {
      return (
        (path === "/watch" && Boolean(u.searchParams.get("v"))) ||
        (path.startsWith("/shorts/") && path.length > "/shorts/".length) ||
        (path.startsWith("/live/") && path.length > "/live/".length) ||
        (path.startsWith("/embed/") && path.length > "/embed/".length)
      );
    }
    if (host === "youtu.be" || host === "www.youtu.be") {
      return path.replace(/^\/+|\/+$/g, "").length > 0;
    }
    if (host === "vimeo.com" || host.endsWith(".vimeo.com")) {
      return /^\/(?:video\/)?\d+(?:\/|$)/.test(path);
    }
    if (host === "soundcloud.com" || host.endsWith(".soundcloud.com")) {
      const segs = path.split("/").filter(Boolean);
      if (segs.length !== 2) return false;
      return !SOUNDCLOUD_RESERVED_FIRST.has(segs[0]) && !SOUNDCLOUD_RESERVED_SECOND.has(segs[1]);
    }
    if (host === "bilibili.com" || host.endsWith(".bilibili.com")) {
      return (
        (path.startsWith("/video/") && path.length > "/video/".length) ||
        (path.startsWith("/bangumi/play/") && path.length > "/bangumi/play/".length)
      );
    }
    if (host === "b23.tv" || host === "dai.ly") {
      return path.replace(/^\/+|\/+$/g, "").length > 0;
    }
    if (host === "clips.twitch.tv") {
      return path.replace(/^\/+|\/+$/g, "").length > 0;
    }
    if (host === "twitch.tv" || host.endsWith(".twitch.tv")) {
      return path.startsWith("/videos/") || path.includes("/clip/");
    }
    if (host === "dailymotion.com" || host.endsWith(".dailymotion.com")) {
      return path.startsWith("/video/");
    }
    if (host === "tiktok.com" || host.endsWith(".tiktok.com")) {
      return path.includes("/video/");
    }
    if (
      host === "x.com" ||
      host.endsWith(".x.com") ||
      host === "twitter.com" ||
      host.endsWith(".twitter.com")
    ) {
      return path.includes("/status/");
    }
    if (host === "rumble.com" || host.endsWith(".rumble.com")) {
      return path.startsWith("/v");
    }
    if (host === "odysee.com" || host.endsWith(".odysee.com")) {
      return path.split("/").filter(Boolean).length >= 2;
    }
    if (host === "instagram.com" || host.endsWith(".instagram.com") || host === "instagr.am") {
      const segs = path.split("/").filter(Boolean);
      if (segs.length < 2) return false;
      const first = segs[0];
      if (first === "reel" || first === "p" || first === "tv") return true;
      if (first === "reels" && segs[1] !== "audio") return true;
      if (first === "stories" && segs.length >= 3) return true;
      if (
        segs.length >= 3 &&
        (segs[1] === "reel" ||
          (segs[1] === "reels" && segs[2] !== "audio") ||
          segs[1] === "p" ||
          segs[1] === "tv")
      ) {
        return true;
      }
      return false;
    }
    if (host === "drive.google.com" || host === "docs.google.com") {
      const segs = u.pathname.split("/").filter(Boolean);
      let offset = 0;
      if (segs.length >= 2 && segs[0].toLowerCase() === "u" && /^\d+$/.test(segs[1])) {
        offset = 2;
      } else if (segs.length >= 2 && segs[0].toLowerCase() === "a" && segs[1].length > 0) {
        offset = 2;
      }
      const tail = segs.slice(offset);
      if (
        tail.length >= 3 &&
        tail[0].toLowerCase() === "file" &&
        tail[1].toLowerCase() === "d" &&
        /^[a-zA-Z0-9_-]{10,}$/.test(tail[2]) &&
        (tail.length === 3 || /^(?:view|preview|edit)$/i.test(tail[3]))
      ) {
        return true;
      }
      if (host === "drive.google.com" && tail.length === 1 && tail[0].toLowerCase() === "open") {
        return /^[a-zA-Z0-9_-]{10,}$/.test((u.searchParams.get("id") ?? "").trim());
      }
    }
    return false;
  } catch {
    return false;
  }
}
