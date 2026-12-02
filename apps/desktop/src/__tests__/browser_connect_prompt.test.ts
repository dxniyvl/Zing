import { describe, expect, it } from "vitest";
import type {
  BrowserIntegrationStatus,
  BrowserTarget,
  TorrentAssociationStatus,
} from "@zing/protocol";
import {
  BROWSER_PROMPT_OPT_OUT_KEY,
  shouldPromptBrowserConnect,
} from "../components/BrowserConnectModal";
import {
  TORRENT_ASSOC_PROMPT_OPT_OUT_KEY,
  shouldPromptTorrentAssociations,
} from "../components/TorrentAssocModal";

function makeStatus(installedBrowsers: BrowserTarget[]): BrowserIntegrationStatus {
  const all: BrowserTarget[] = ["chrome", "edge", "brave", "firefox"];
  return {
    host_name: "com.zing.nmh",
    host_binary_path: "C:\\Program Files\\Zing\\bin\\zing-nmh.exe",
    browsers: all.map((browser) => ({
      browser,
      registry_key: `HKCU\\Software\\${browser}\\NativeMessagingHosts\\com.zing.nmh`,
      manifest_path: `C:\\Users\\test\\AppData\\Local\\Zing\\native-messaging\\com.zing.nmh.${
        browser === "firefox" ? "firefox" : "chromium"
      }.json`,
      installed: installedBrowsers.includes(browser),
      manifest_exists: installedBrowsers.includes(browser),
      host_binary_exists: true,
      path_matches_current: installedBrowsers.includes(browser),
    })),
  };
}

describe("First-run Browser Integration Prompt Logic", () => {
  it("uses the canonical localStorage opt-out key", () => {
    expect(BROWSER_PROMPT_OPT_OUT_KEY).toBe("zing.browserPromptOptOut");
  });

  it("prompts when no browser is connected and user has not opted out", () => {
    const unconnected = makeStatus([]);
    expect(shouldPromptBrowserConnect(unconnected, false)).toBe(true);
  });

  it("does not prompt when any browser already has Native Messaging installed", () => {
    expect(shouldPromptBrowserConnect(makeStatus(["chrome"]), false)).toBe(false);
    expect(shouldPromptBrowserConnect(makeStatus(["firefox"]), false)).toBe(false);
    expect(
      shouldPromptBrowserConnect(makeStatus(["chrome", "edge", "brave", "firefox"]), false)
    ).toBe(false);
  });

  it("does not prompt when the user permanently opted out (No)", () => {
    const unconnected = makeStatus([]);
    expect(shouldPromptBrowserConnect(unconnected, true)).toBe(false);
  });

  it("does not prompt when status is null or undefined", () => {
    expect(shouldPromptBrowserConnect(null, false)).toBe(false);
    expect(shouldPromptBrowserConnect(undefined, false)).toBe(false);
  });

  it("models Remind Later vs No vs Yes state transitions accurately", () => {
    const unconnected = makeStatus([]);
    // Initial launch: unconnected + no opt-out => prompt shown
    let optOut = false;
    expect(shouldPromptBrowserConnect(unconnected, optOut)).toBe(true);

    // Remind Later: closes dialog in memory without setting opt-out => next startup still prompts
    expect(shouldPromptBrowserConnect(unconnected, optOut)).toBe(true);

    // Yes, Connect: installs hosts => next startup sees installed=true and does not prompt
    const connected = makeStatus(["chrome", "edge", "brave", "firefox"]);
    expect(shouldPromptBrowserConnect(connected, optOut)).toBe(false);

    // No: sets opt-out => next startup stays silent even when unconnected
    optOut = true;
    expect(shouldPromptBrowserConnect(unconnected, optOut)).toBe(false);
  });
});

function makeTorrentAssocStatus(
  torrentRegistered: boolean,
  magnetRegistered: boolean,
  isPortable = false
): TorrentAssociationStatus {
  return {
    is_portable: isPortable,
    torrent_registered: torrentRegistered,
    magnet_registered: magnetRegistered,
    registered_command:
      torrentRegistered || magnetRegistered
        ? '"C:\\Program Files\\Zing\\zing-desktop.exe" --open "%1"'
        : null,
    current_exe: "C:\\Program Files\\Zing\\zing-desktop.exe",
  };
}

describe("First-run Torrent Association Prompt Logic", () => {
  it("uses the canonical localStorage opt-out key", () => {
    expect(TORRENT_ASSOC_PROMPT_OPT_OUT_KEY).toBe("zing.torrentAssocPromptOptOut");
  });

  it("prompts when either .torrent or magnet: is unregistered and user has not opted out", () => {
    expect(shouldPromptTorrentAssociations(makeTorrentAssocStatus(false, false), false)).toBe(true);
    expect(shouldPromptTorrentAssociations(makeTorrentAssocStatus(true, false), false)).toBe(true);
    expect(shouldPromptTorrentAssociations(makeTorrentAssocStatus(false, true), false)).toBe(true);
  });

  it("does not prompt when both .torrent and magnet: are registered", () => {
    expect(shouldPromptTorrentAssociations(makeTorrentAssocStatus(true, true), false)).toBe(false);
  });

  it("does not prompt when opted out or status is missing", () => {
    expect(shouldPromptTorrentAssociations(makeTorrentAssocStatus(false, false), true)).toBe(false);
    expect(shouldPromptTorrentAssociations(null, false)).toBe(false);
    expect(shouldPromptTorrentAssociations(undefined, false)).toBe(false);
  });
});
