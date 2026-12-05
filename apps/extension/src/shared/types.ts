import type {
  ExtStatusResult,
  LinkRefreshWatcherInfo,
  MediaManifestSummary,
  MediaSelection,
} from "@zing/protocol";

export type BypassModifier = "alt" | "ctrl_alt" | "shift" | "none";

export interface ExtensionConfig {
  enabled: boolean;
  showMediaPill: boolean;
  captureTorrents: boolean;
  captureMagnets: boolean;
  bypassModifier: BypassModifier;
  minFileSizeBytes: number;
  interceptExtensions: string[];
  bypassDomains: string[];
}

export interface PageLinkItem {
  url: string;
  filename: string;
  extension: string;
  text: string;
  category: "archives" | "video" | "audio" | "documents" | "programs" | "other";
}

export type DesktopConnectionState = "connected" | "desktop_closed" | "host_missing";

export type ExtensionMediaSummary = MediaManifestSummary & {
  probing?: boolean;
};

export interface PopupState {
  config: ExtensionConfig;
  currentHost: string | null;
  currentTabId: number | null;
  currentTabUrl: string | null;
  siteBypassed: boolean;
  connectionState: DesktopConnectionState;
  desktop: ExtStatusResult | null;
  refreshWatchers: LinkRefreshWatcherInfo[];
  mediaStreams?: ExtensionMediaSummary[];
}

export type ExtensionMessage =
  | { type: "modifier_state"; held: boolean; modifier: BypassModifier }
  | { type: "extract_page_links" }
  | { type: "get_popup_state" }
  | { type: "launch_desktop" }
  | { type: "update_config"; patch: Partial<ExtensionConfig> }
  | { type: "toggle_site_bypass"; host: string }
  | { type: "quick_send_url"; url: string }
  | { type: "capture_magnet"; url: string; pageUrl?: string | null }
  | { type: "extract_active_tab_links" }
  | { type: "send_batch_links"; urls: string[]; tabUrl?: string | null }
  | {
      type: "media_streams_updated";
      streams: ExtensionMediaSummary[];
      accentHex?: string;
      theme?: string;
    }
  | {
      type: "get_tab_media_streams";
      resolvedUrl?: string;
      title?: string;
      hasVideo?: boolean;
    }
  | {
      type: "download_media_stream";
      url: string;
      title: string;
      mediaSelection?: MediaSelection | null;
      filename?: string;
    }
  | {
      type: "open_media_trim_dialog";
      url: string;
      stream?: ExtensionMediaSummary | null;
    }
  | { type: "dismiss_media_pill_site"; host: string }
  | {
      type: "page_url_changed";
      url: string;
      title?: string;
      resolvedUrl?: string;
      hasVideo?: boolean;
    };
