# Privacy Policy for Zing Download Manager

**Effective Date:** December 4, 2026  
**Publisher:** dxniyvl  
**Repository:** https://github.com/dxniyvl/Zing

Zing Download Manager ("Zing") — including the Windows desktop application (`Zing Download Manager`), command-line tools, and companion browser extensions for Chrome, Edge, Brave, and Firefox — is designed to operate locally on your device without collecting, selling, or transmitting personal data to the developer.

---

## 1. Data We Do Not Collect

- **No analytics, advertising, or tracking:** Zing does not contain third-party analytics SDKs, advertising frameworks, behavioral tracking, or remote telemetry/crash-reporting services.
- **No user accounts:** Zing does not require registration, sign-in, or cloud synchronization.
- **No developer-operated servers:** The developer does not receive or store your download URLs, browsing history, downloaded files, cookies, or credentials.

---

## 2. Data Stored Locally on Your Device

All application state is stored locally on your Windows machine (under `%LOCALAPPDATA%\Zing\` for standard installs, the Windows package `LocalCache` directory for Microsoft Store/MSIX installs, or `.\data\` in portable mode):

- **Download queue & history (`state.db`):** URLs, file names, destination folders, transfer progress, schedules, and Site Grabber project configurations you add to Zing.
- **Settings & credentials:** Preferences, proxy configurations, and optional site/proxy credentials. Sensitive credentials are encrypted locally using the Windows Data Protection API (DPAPI) bound to your Windows user account.
- **Logs & temporary media files:** Local diagnostic logs (`logs/`) and temporary segment/torrent state created while transfers are active.
- **Clipboard watcher (optional):** When enabled, Zing inspects clipboard text locally in memory solely to detect downloadable URLs or `magnet:` links and does not transmit clipboard contents to any external party.

You can delete your local data at any time by clearing transfers in the app, removing the Zing data directory, or uninstalling the application.

---

## 3. Private / Incognito Mode (`ephemeral_session`)

Downloads and previews initiated from a browser's Private or Incognito window are handled in ephemeral memory-only mode (`ephemeral_session: true`). Zing does not write ephemeral download URLs, file names, cookies, or BitTorrent fastresume state to SQLite or disk logs.

---

## 4. Browser Extension & Native Messaging

- The companion browser extensions request only the browser permissions needed to intercept downloads, detect media streams on the active tab, and forward user-initiated download requests (including temporary session cookies/headers required for authenticated downloads) directly to the local Zing desktop app over Windows Native Messaging (`com.zing.nmh`).
- This data stays strictly on your device between your browser and your local Zing desktop instance.
- The Firefox extension declares `data_collection_permissions.required: ["none"]`.

---

## 5. Third-Party Network Connections Initiated by Your Actions

Zing initiates network connections only to perform actions you configure or request:

- **Download sources & Site Grabber targets:** HTTP/HTTPS/FTP servers for files, media streams, or pages you choose to download.
- **BitTorrent / Magnet transfers:** Peers, trackers, and DHT/PEX/UPnP networks when you start or preview a `.torrent` file or `magnet:` link. Note that BitTorrent peers can see your IP address as part of standard BitTorrent protocol operation (unless routed through a configured proxy/VPN).
- **Optional media tool downloads (`yt-dlp`):** If you choose to install or update `yt-dlp` inside Zing, the app downloads and SHA-256-verifies the official release binary from GitHub (`github.com/yt-dlp/yt-dlp`).
- **App update checks (non-Store desktop builds only):** Standard NSIS/MSI/Portable builds may check `github.com/dxniyvl/Zing/releases/latest` for newer versions. In the Microsoft Store (MSIX) edition, in-app GitHub update checks and installer downloads are disabled; updates are delivered exclusively through Microsoft Store.

---

## 6. Children's Privacy

Zing does not knowingly collect personal information from anyone, including children under 13 (or the applicable age in your jurisdiction).

---

## 7. Changes to This Policy

Updates to this Privacy Policy will be published in this file in the repository.

---

## 8. Contact

For privacy questions or support, please open an issue at:  
https://github.com/dxniyvl/Zing/issues
