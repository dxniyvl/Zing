import {
  formatCaptionTitle,
  isExtractorWatchUrl,
  isGenericMediaTitle,
  isInstagramHost,
  normalizeExtractorWatchUrl,
} from "../shared/media-sniffer";

export interface InstagramReelContext {
  resolvedUrl: string | null;
  captionHint: string | null;
  hasVideo: boolean;
}

const BOILERPLATE_EXACT = new Set([
  "instagram",
  "original audio",
  "follow",
  "following",
  "requested",
  "like",
  "unlike",
  "comment",
  "share",
  "save",
  "more",
  "verified",
  "sponsored",
  "paid partnership",
  "reels",
  "suggested for you",
  "audio is muted",
  "tap to unmute",
  "add a comment...",
  "add a comment…",
]);

const BOILERPLATE_PATTERN =
  /^(?:[\d.,]+\s*[kmb]?(?:\s+(?:likes?|views?|comments?|plays?|shares?))?|\d+[smhdw]|view\s+all\s+\d+\s+comments?|see\s+translation|…?\s*more)$/i;

function isUsefulCaptionCandidate(text: string): boolean {
  const collapsed = text.trim().replace(/\s+/g, " ");
  if (!collapsed || collapsed.length < 3) return false;
  if (isGenericMediaTitle(collapsed)) return false;
  const lower = collapsed.toLowerCase();
  if (BOILERPLATE_EXACT.has(lower) || BOILERPLATE_PATTERN.test(collapsed)) {
    return false;
  }
  return true;
}

function findActiveVideoElement(): HTMLVideoElement | null {
  const videos = Array.from(document.querySelectorAll("video"));
  if (videos.length === 0) return null;

  const vw = window.innerWidth || document.documentElement.clientWidth || 0;
  const vh = window.innerHeight || document.documentElement.clientHeight || 0;
  const centerY = vh / 2;

  let bestVideo: HTMLVideoElement | null = null;
  let bestScore = -Infinity;

  for (const video of videos) {
    const rect = video.getBoundingClientRect();
    if (rect.width < 50 || rect.height < 50) continue;

    const visW = Math.max(0, Math.min(rect.right, vw) - Math.max(rect.left, 0));
    const visH = Math.max(0, Math.min(rect.bottom, vh) - Math.max(rect.top, 0));
    const visibleArea = visW * visH;
    if (visibleArea <= 0) continue;

    const totalArea = Math.max(1, rect.width * rect.height);
    const visibleRatio = visibleArea / totalArea;
    const distFromCenter = Math.abs((rect.top + rect.bottom) / 2 - centerY);
    const playingBonus = !video.paused && !video.ended && video.readyState >= 2 ? 1000 : 0;
    const unmutedBonus = !video.muted ? 150 : 0;
    const score = playingBonus + unmutedBonus + visibleRatio * 500 - distFromCenter * 0.25;

    if (score > bestScore) {
      bestScore = score;
      bestVideo = video;
    }
  }

  return bestVideo;
}

function resolveAnchorUrl(anchor: HTMLAnchorElement): string | null {
  const href = anchor.getAttribute("href");
  if (!href) return null;
  try {
    const parsed = new URL(href, window.location.origin);
    if (!isInstagramHost(parsed.hostname)) return null;
    const abs = parsed.toString();
    return isExtractorWatchUrl(abs) ? normalizeExtractorWatchUrl(abs) : null;
  } catch {
    return null;
  }
}

function findContainerAndPermalink(
  video: HTMLVideoElement | null,
  pageHref: string
): { container: Element | null; resolvedUrl: string | null } {
  const pageIsWatch = isExtractorWatchUrl(pageHref);
  const pageNormalized = pageIsWatch ? normalizeExtractorWatchUrl(pageHref) : null;

  if (!video) {
    const fallbackContainer =
      document.querySelector("article") ?? document.querySelector("main") ?? document.body;
    return { container: fallbackContainer, resolvedUrl: pageNormalized };
  }

  let bestContainer: Element | null = null;
  let resolvedFromDom: string | null = null;
  let el: Element | null = video.parentElement;

  for (let depth = 0; depth < 12 && el && el !== document.body && el !== document.documentElement; depth++) {
    const anchors = Array.from(
      el.querySelectorAll<HTMLAnchorElement>(
        'a[href*="/reel/"], a[href*="/reels/"], a[href*="/p/"], a[href*="/tv/"]'
      )
    );
    const uniqueUrls = new Set<string>();
    for (const a of anchors) {
      const norm = resolveAnchorUrl(a);
      if (norm) uniqueUrls.add(norm);
    }

    if (uniqueUrls.size === 1) {
      bestContainer = el;
      resolvedFromDom = Array.from(uniqueUrls)[0] ?? null;
      if (el.tagName === "ARTICLE") {
        break;
      }
    } else if (uniqueUrls.size > 1) {
      if (!bestContainer) {
        bestContainer = el;
      }
      if (!resolvedFromDom) {
        const vRect = video.getBoundingClientRect();
        const vCenterY = (vRect.top + vRect.bottom) / 2;
        const vCenterX = (vRect.left + vRect.right) / 2;
        let bestAnchorDist = Infinity;
        for (const a of anchors) {
          const norm = resolveAnchorUrl(a);
          if (!norm) continue;
          const aRect = a.getBoundingClientRect();
          if (aRect.width === 0 && aRect.height === 0) continue;
          const aCenterY = (aRect.top + aRect.bottom) / 2;
          const aCenterX = (aRect.left + aRect.right) / 2;
          const dist = Math.hypot(aCenterX - vCenterX, aCenterY - vCenterY);
          if (dist < bestAnchorDist) {
            bestAnchorDist = dist;
            resolvedFromDom = norm;
          }
        }
      }
      break;
    }

    if (el.tagName === "ARTICLE" && !bestContainer) {
      bestContainer = el;
    }
    el = el.parentElement;
  }

  return {
    container:
      bestContainer ??
      video.closest("article") ??
      video.parentElement?.parentElement ??
      document.querySelector("main") ??
      document.body,
    resolvedUrl: pageNormalized ?? resolvedFromDom,
  };
}

function collectCaptionCandidates(root: Element): Array<{ text: string; score: number }> {
  const candidates: Array<{ text: string; score: number }> = [];
  const nodes = root.querySelectorAll("h1, [dir='auto'], span");

  for (const node of nodes) {
    if (node.closest("nav, time, svg, header")) continue;
    // Skip comment list items unless it's the main heading
    if (node.tagName !== "H1" && node.closest("ul li")) continue;
    // Skip native icon buttons (Like, Comment, Share, Save, Mute)
    const btn = node.closest("button");
    if (btn) continue;
    // For generic <span> without dir="auto", only inspect leaf/inline-text spans
    if (node.tagName === "SPAN" && !node.hasAttribute("dir")) {
      let hasBlockChild = false;
      for (const child of Array.from(node.children)) {
        if (child.tagName !== "A" && child.tagName !== "BR" && child.tagName !== "SPAN") {
          hasBlockChild = true;
          break;
        }
      }
      if (hasBlockChild) continue;
    }
    // Skip pure standalone username links; keep inline links inside captions.
    if (
      node.parentElement?.tagName === "A" &&
      node.parentElement.childElementCount <= 1 &&
      !/\s/.test((node.textContent ?? "").trim())
    ) {
      continue;
    }

    const raw = (node.textContent ?? "").trim();
    if (!isUsefulCaptionCandidate(raw)) continue;

    const formatted = formatCaptionTitle(raw, 7, 60);
    if (!formatted) continue;

    const words = raw.split(/\s+/).filter(Boolean).length;
    let score = Math.min(words, 10) * 10;
    if (node.tagName === "H1") score += 60;
    if (node.hasAttribute("dir")) score += 15;
    if (words >= 2) score += 25;
    if (/^@[a-z0-9._]+$/i.test(raw)) score -= 30;
    candidates.push({ text: formatted, score });
  }

  candidates.sort((a, b) => b.score - a.score);
  return candidates;
}

function extractCaptionFromContainer(
  container: Element | null,
  pageHref: string,
  allowMetaFallback: boolean
): string | null {
  if (container) {
    const candidates = collectCaptionCandidates(container);
    if (candidates[0]) {
      return candidates[0].text;
    }
  }

  // On dedicated /reel/<id> or /p/<id> pages, Instagram desktop renders the caption <h1> in a
  // sibling right-hand pane outside the video column wrapper.
  if (isExtractorWatchUrl(pageHref)) {
    const mainRoot = document.querySelector("article") ?? document.querySelector("main") ?? document.body;
    if (mainRoot && mainRoot !== container) {
      const pageCandidates = collectCaptionCandidates(mainRoot);
      if (pageCandidates[0]) {
        return pageCandidates[0].text;
      }
    }
  }

  if (allowMetaFallback) {
    const metaDesc =
      document.querySelector<HTMLMetaElement>('meta[property="og:description"]')?.content ??
      document.querySelector<HTMLMetaElement>('meta[name="description"]')?.content ??
      "";
    const quotedMatch = /:\s*"([\s\S]+?)"\.?\s*$/.exec(metaDesc.trim());
    if (quotedMatch?.[1]) {
      return formatCaptionTitle(quotedMatch[1], 7, 60);
    }
  }

  return null;
}

const initialDocumentUrl = typeof window !== "undefined" ? window.location.href : "";

/**
 * Extracts the active Instagram Reel/Post permalink and visible caption hint from the DOM
 * so scrolling through `/` or `/reels/` targets the exact Reel being watched.
 */
export function extractInstagramReelContext(pageHref = window.location.href): InstagramReelContext {
  if (!isInstagramHost(window.location.hostname)) {
    return { resolvedUrl: null, captionHint: null, hasVideo: false };
  }

  const video = findActiveVideoElement();
  const { container, resolvedUrl } = findContainerAndPermalink(video, pageHref);
  const allowMetaFallback =
    resolvedUrl !== null &&
    initialDocumentUrl !== "" &&
    pageHref === initialDocumentUrl;
  const captionHint = extractCaptionFromContainer(container, pageHref, allowMetaFallback);

  return { resolvedUrl, captionHint, hasVideo: video !== null };
}
