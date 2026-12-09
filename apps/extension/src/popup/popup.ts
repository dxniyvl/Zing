import browser from "webextension-polyfill";
import { formatMediaBytes, formatVariantLabel } from "../shared/media-sniffer";
import { parseExtensionList } from "../shared/rules";
import type { BypassModifier, ExtensionMessage, PageLinkItem, PopupState } from "../shared/types";

function $(id: string): HTMLElement {
  const el = document.getElementById(id);
  if (!el) throw new Error(`Missing element #${id}`);
  return el;
}

function formatSpeed(bps: number): string {
  if (!bps || bps <= 0) return "0 KB/s";
  if (bps < 1024) return `${Math.round(bps)} B/s`;
  if (bps < 1024 * 1024) return `${Math.round(bps / 1024)} KB/s`;
  return `${(bps / (1024 * 1024)).toFixed(1)} MB/s`;
}

function applySyncedAccent(hex: string, themePref: string) {
  const prefersDark = window.matchMedia("(prefers-color-scheme: dark)").matches;
  const effTheme =
    themePref === "dark" || themePref === "light"
      ? themePref
      : prefersDark
      ? "dark"
      : "light";
  document.documentElement.setAttribute("data-theme", effTheme);

  const clean = hex.trim().toUpperCase();
  if (!/^#[0-9A-F]{6}$/.test(clean)) return;

  if (clean === "#71717A") {
    document.documentElement.style.setProperty("--accent", effTheme === "dark" ? "#A1A1AA" : "#52525B");
    document.documentElement.style.setProperty(
      "--accent-contrast",
      effTheme === "dark" ? "#09090B" : "#FAFAFA"
    );
    return;
  }

  const r = parseInt(clean.slice(1, 3), 16);
  const g = parseInt(clean.slice(3, 5), 16);
  const b = parseInt(clean.slice(5, 7), 16);
  const lum = (0.299 * r + 0.587 * g + 0.114 * b) / 255;
  document.documentElement.style.setProperty("--accent", clean);
  document.documentElement.style.setProperty(
    "--accent-soft",
    `rgba(${r}, ${g}, ${b}, ${effTheme === "dark" ? 0.2 : 0.14})`
  );
  document.documentElement.style.setProperty(
    "--accent-contrast",
    lum > 0.52 ? "#09090B" : "#FAFAFA"
  );
}

function showToast(msg: string) {
  const el = $("toast");
  el.textContent = msg;
  el.classList.remove("hidden");
  setTimeout(() => el.classList.add("hidden"), 2400);
}

let state: PopupState | null = null;
let pageLinks: PageLinkItem[] = [];
let activeCategory = "all";
const selectedLinks = new Set<string>();

function renderLinks() {
  const listEl = $("links-list");
  const chipsEl = $("filter-chips");
  const filtered =
    activeCategory === "all"
      ? pageLinks
      : pageLinks.filter((l) => l.category === activeCategory);

  const categories = ["all", "archives", "video", "audio", "documents", "programs", "other"];
  chipsEl.innerHTML = "";
  for (const cat of categories) {
    const count =
      cat === "all"
        ? pageLinks.length
        : pageLinks.filter((l) => l.category === cat).length;
    if (cat !== "all" && count === 0) continue;
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = `chip ${activeCategory === cat ? "active" : ""}`;
    btn.textContent = `${cat} (${count})`;
    btn.addEventListener("click", () => {
      activeCategory = cat;
      renderLinks();
    });
    chipsEl.appendChild(btn);
  }

  listEl.innerHTML = "";
  for (const item of filtered.slice(0, 150)) {
    const row = document.createElement("label");
    row.className = "link-item";
    const cb = document.createElement("input");
    cb.type = "checkbox";
    cb.checked = selectedLinks.has(item.url);
    cb.addEventListener("change", () => {
      if (cb.checked) selectedLinks.add(item.url);
      else selectedLinks.delete(item.url);
      $("links-count").textContent = `${selectedLinks.size} selected`;
    });

    const name = document.createElement("span");
    name.className = "link-name";
    name.title = item.url;
    name.textContent = item.filename || item.url;

    const ext = document.createElement("span");
    ext.className = "link-ext font-telemetry";
    ext.textContent = item.extension || "url";

    row.append(cb, name, ext);
    listEl.appendChild(row);
  }

  $("links-count").textContent = `${selectedLinks.size} selected`;
}

async function hydrate() {
  const res = (await browser.runtime.sendMessage({
    type: "get_popup_state",
  } satisfies ExtensionMessage)) as PopupState;
  state = res;

  const dot = $("status-dot");
  const statusText = $("status-text");
  const speedPill = $("speed-pill");
  const launchBtn = $("launch-zing-btn") as HTMLButtonElement;

  if (res.connectionState === "connected" && res.desktop?.connected) {
    dot.className = "dot dot-ok";
    statusText.textContent =
      res.desktop.active_count > 0
        ? `Connected · ${res.desktop.active_count} active`
        : `Connected · v${res.desktop.version}`;
    speedPill.textContent = formatSpeed(res.desktop.global_bps);
    speedPill.classList.remove("hidden");
    launchBtn.classList.add("hidden");
    applySyncedAccent(res.desktop.accent_hex, res.desktop.theme);
  } else if (res.connectionState === "desktop_closed") {
    dot.className = "dot dot-warn";
    statusText.textContent = "Desktop closed (auto-launches on download)";
    speedPill.classList.add("hidden");
    launchBtn.classList.remove("hidden");
  } else {
    dot.className = "dot dot-off";
    statusText.textContent = "Native host not installed";
    speedPill.textContent = "OFFLINE";
    speedPill.classList.remove("hidden");
    launchBtn.classList.add("hidden");
  }

  // Check whether <all_urls> host permission is granted (Firefox MV3 treats it as opt-in)
  const permBanner = $("perm-banner");
  try {
    if (browser.permissions?.contains) {
      const hasAllSites = await browser.permissions.contains({ origins: ["<all_urls>"] });
      permBanner.classList.toggle("hidden", hasAllSites);
    } else {
      permBanner.classList.add("hidden");
    }
  } catch {
    permBanner.classList.add("hidden");
  }

  // Active link-refresh watchers banner
  const refreshBanner = $("refresh-banner");
  if (res.refreshWatchers.length > 0) {
    refreshBanner.classList.remove("hidden");
    $("refresh-detail").textContent = `Waiting for fresh download link: ${res.refreshWatchers
      .map((w) => w.filename)
      .join(", ")}`;
  } else {
    refreshBanner.classList.add("hidden");
  }

  // Detected tab media streams
  const mediaSection = $("media-section");
  const mediaList = $("media-list");
  const streams = res.mediaStreams ?? [];
  if (streams.length > 0) {
    mediaSection.classList.remove("hidden");
    $("media-count").textContent = String(streams.length);
    mediaList.innerHTML = "";
    for (const s of streams) {
      const row = document.createElement("div");
      row.className = "link-item";
      const title = document.createElement("span");
      title.className = "link-name";
      const badgeTag = s.probing
        ? "PROBING"
        : s.stream_type === "extractor"
          ? "VIDEO"
          : s.stream_type.toUpperCase();
      title.textContent = `[${badgeTag}] ${s.title}`;
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "btn-ghost";
      if (s.drm_protected) {
        btn.textContent = "[DRM Protected - Unsupported]";
        btn.disabled = true;
      } else {
        const topVar = s.video_variants[0];
        const sizeLabel =
          topVar?.estimated_bytes != null ? ` · ${formatMediaBytes(topVar.estimated_bytes)}` : "";
        const defaultLabel = topVar
          ? `${formatVariantLabel(topVar)}${sizeLabel}`
          : "Download";
        btn.textContent = defaultLabel;
        btn.addEventListener("click", async () => {
          btn.disabled = true;
          btn.textContent = "Sending…";
          try {
            const dlRes = (await browser.runtime.sendMessage({
              type: "download_media_stream",
              url: s.manifest_url,
              title: s.title,
              mediaSelection:
                s.stream_type === "progressive"
                  ? null
                  : {
                      stream_key: s.stream_key,
                      video_variant_id: topVar?.variant_id ?? null,
                      audio_track_id: s.audio_tracks[0]?.track_id ?? null,
                      subtitle_track_ids: [],
                      container: "mp4",
                    },
            } satisfies ExtensionMessage)) as { ok?: boolean; error?: string } | undefined;
            if (!dlRes?.ok) {
              btn.textContent = "Failed";
              btn.disabled = false;
              return;
            }
            btn.textContent = "Queued";
          } catch {
            btn.textContent = "Failed";
            btn.disabled = false;
          }
        });
      }
      row.append(title, btn);
      if (!s.drm_protected && s.stream_type === "extractor" && !s.is_live) {
        const clipBtn = document.createElement("button");
        clipBtn.type = "button";
        clipBtn.className = "btn-ghost";
        clipBtn.textContent = "Clip…";
        clipBtn.title = "Open in Zing to select start and end time";
        clipBtn.addEventListener("click", async () => {
          clipBtn.disabled = true;
          clipBtn.textContent = "Opening…";
          try {
            const clipRes = (await browser.runtime.sendMessage({
              type: "open_media_trim_dialog",
              url: s.manifest_url,
              stream: s,
            } satisfies ExtensionMessage)) as { ok?: boolean; error?: string } | undefined;
            if (!clipRes?.ok) {
              clipBtn.textContent = "Failed";
              clipBtn.disabled = false;
              return;
            }
            clipBtn.textContent = "Opened";
          } catch {
            clipBtn.textContent = "Failed";
            clipBtn.disabled = false;
          }
        });
        row.append(clipBtn);
      }
      mediaList.appendChild(row);
    }
  } else {
    mediaSection.classList.add("hidden");
  }

  ($("toggle-enabled") as HTMLInputElement).checked = res.config.enabled;
  ($("toggle-media-pill") as HTMLInputElement).checked = res.config.showMediaPill !== false;
  ($("toggle-torrents") as HTMLInputElement).checked = res.config.captureTorrents !== false;
  ($("toggle-magnets") as HTMLInputElement).checked = res.config.captureMagnets !== false;

  const siteRow = $("site-row");
  const siteToggle = $("toggle-site") as HTMLInputElement;
  if (res.currentHost) {
    siteRow.classList.remove("hidden");
    $("current-host").textContent = res.currentHost;
    siteToggle.checked = !res.siteBypassed;
  } else {
    siteRow.classList.add("hidden");
  }

  ($("ext-input") as HTMLTextAreaElement).value = res.config.interceptExtensions.join(", ");
  ($("bypass-select") as HTMLSelectElement).value = res.config.bypassModifier;
}

document.addEventListener("DOMContentLoaded", () => {
  hydrate().catch(() => {});

  $("grant-perm-btn").addEventListener("click", async () => {
    try {
      const granted = await browser.permissions.request({ origins: ["<all_urls>"] });
      if (granted) {
        $("perm-banner").classList.add("hidden");
        showToast("Website access granted — reloading tab");
        if (state?.currentTabId != null) {
          await browser.tabs.reload(state.currentTabId).catch(() => {});
        }
      } else {
        showToast("Permission was not granted");
      }
    } catch {
      showToast("Grant access in Firefox Add-ons -> Zing -> Permissions");
    }
  });

  $("launch-zing-btn").addEventListener("click", async () => {
    const btn = $("launch-zing-btn") as HTMLButtonElement;
    btn.disabled = true;
    btn.textContent = "Launching...";
    try {
      const res = (await browser.runtime.sendMessage({
        type: "launch_desktop",
      } satisfies ExtensionMessage)) as { ok?: boolean; error?: string } | undefined;
      if (res?.ok) {
        await hydrate();
      } else {
        showToast(res?.error || "Failed to launch Zing desktop");
      }
    } catch {
      showToast("Failed to launch Zing desktop");
    } finally {
      btn.disabled = false;
      btn.textContent = "Launch Zing";
    }
  });

  $("toggle-enabled").addEventListener("change", async (e) => {
    const enabled = (e.target as HTMLInputElement).checked;
    await browser.runtime.sendMessage({
      type: "update_config",
      patch: { enabled },
    } satisfies ExtensionMessage);
    showToast(enabled ? "Download capture enabled" : "Download capture paused");
  });

  $("toggle-site").addEventListener("change", async () => {
    if (!state?.currentHost) return;
    await browser.runtime.sendMessage({
      type: "toggle_site_bypass",
      host: state.currentHost,
    } satisfies ExtensionMessage);
    await hydrate();
  });

  $("toggle-media-pill").addEventListener("change", async (e) => {
    const showMediaPill = (e.target as HTMLInputElement).checked;
    await browser.runtime.sendMessage({
      type: "update_config",
      patch: { showMediaPill },
    } satisfies ExtensionMessage);
    showToast(showMediaPill ? "Floating video pill enabled" : "Floating video pill hidden");
  });

  $("toggle-torrents").addEventListener("change", async (e) => {
    const captureTorrents = (e.target as HTMLInputElement).checked;
    await browser.runtime.sendMessage({
      type: "update_config",
      patch: { captureTorrents },
    } satisfies ExtensionMessage);
    showToast(captureTorrents ? ".torrent capture enabled" : ".torrent capture paused");
  });

  $("toggle-magnets").addEventListener("change", async (e) => {
    const captureMagnets = (e.target as HTMLInputElement).checked;
    await browser.runtime.sendMessage({
      type: "update_config",
      patch: { captureMagnets },
    } satisfies ExtensionMessage);
    showToast(captureMagnets ? "magnet: capture enabled" : "magnet: capture paused");
  });

  $("ext-save").addEventListener("click", async () => {
    const raw = ($("ext-input") as HTMLTextAreaElement).value;
    const list = parseExtensionList(raw);
    await browser.runtime.sendMessage({
      type: "update_config",
      patch: { interceptExtensions: list },
    } satisfies ExtensionMessage);
    ($("ext-input") as HTMLTextAreaElement).value = list.join(", ");
    showToast(`Saved ${list.length} extensions`);
  });

  $("bypass-select").addEventListener("change", async (e) => {
    const bypassModifier = (e.target as HTMLSelectElement).value as BypassModifier;
    await browser.runtime.sendMessage({
      type: "update_config",
      patch: { bypassModifier },
    } satisfies ExtensionMessage);
    showToast("Updated bypass modifier");
  });

  $("quick-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    const input = $("quick-url") as HTMLInputElement;
    const url = input.value.trim();
    if (!url) return;
    const res = (await browser.runtime.sendMessage({
      type: "quick_send_url",
      url,
    } satisfies ExtensionMessage)) as { ok: boolean; error?: string };
    if (res?.ok) {
      input.value = "";
      showToast("Sent to Zing");
    } else {
      showToast(res?.error || "Failed to reach Zing desktop");
    }
  });

  $("scan-links-btn").addEventListener("click", async () => {
    const res = (await browser.runtime.sendMessage({
      type: "extract_active_tab_links",
    } satisfies ExtensionMessage)) as { links?: PageLinkItem[] };
    pageLinks = res?.links ?? [];
    selectedLinks.clear();
    for (const l of pageLinks) {
      if (l.category !== "other") selectedLinks.add(l.url);
    }
    $("links-panel").classList.remove("hidden");
    renderLinks();
  });

  $("send-batch-btn").addEventListener("click", async () => {
    const urls = Array.from(selectedLinks);
    if (urls.length === 0) return;
    const res = (await browser.runtime.sendMessage({
      type: "send_batch_links",
      urls,
      tabUrl: state?.currentTabUrl ?? null,
    } satisfies ExtensionMessage)) as { ok: boolean; count?: number; error?: string };
    if (res?.ok) {
      showToast(`Queued ${res.count ?? urls.length} links in Zing`);
    } else {
      showToast(res?.error || "Failed to queue batch");
    }
  });
});
