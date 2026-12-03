import { spawn } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const DIST_DIR = path.resolve(__dirname, '../../apps/desktop/dist');
const CAPTURES_DIR = path.join(__dirname, 'captures');
const EDGE_PATH = 'C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe';
const CDP_PORT = 9349;

fs.mkdirSync(CAPTURES_DIR, { recursive: true });

const MIME = {
  '.html': 'text/html; charset=utf-8',
  '.js': 'application/javascript; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.svg': 'image/svg+xml',
  '.png': 'image/png',
  '.woff2': 'font/woff2',
  '.json': 'application/json',
};

function startStaticServer(rootDir) {
  return new Promise((resolve) => {
    const server = http.createServer((req, res) => {
      const urlPath = (req.url || '/').split('?')[0];
      const filePath = path.join(rootDir, urlPath === '/' ? 'index.html' : urlPath);
      if (fs.existsSync(filePath) && fs.statSync(filePath).isFile()) {
        const ext = path.extname(filePath).toLowerCase();
        res.writeHead(200, { 'Content-Type': MIME[ext] || 'application/octet-stream' });
        fs.createReadStream(filePath).pipe(res);
      } else {
        res.writeHead(404);
        res.end('Not found');
      }
    });
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address();
      resolve({ server, port });
    });
  });
}

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

async function waitForDevTools(port, timeoutMs = 15000) {
  const start = Date.now();
  while (Date.now() - start < timeoutMs) {
    try {
      const res = await fetch(`http://127.0.0.1:${port}/json/list`);
      if (res.ok) {
        const targets = await res.json();
        const page = targets.find((t) => t.type === 'page' && t.webSocketDebuggerUrl);
        if (page) return page.webSocketDebuggerUrl;
      }
    } catch {}
    await sleep(150);
  }
  throw new Error('Timed out waiting for Edge DevTools');
}

class CDPClient {
  constructor(wsUrl) {
    this.ws = new WebSocket(wsUrl);
    this.nextId = 1;
    this.pending = new Map();
    this.ready = new Promise((resolve, reject) => {
      this.ws.addEventListener('open', resolve);
      this.ws.addEventListener('error', reject);
    });
    this.ws.addEventListener('message', (evt) => {
      const msg = JSON.parse(evt.data.toString());
      if (msg.id && this.pending.has(msg.id)) {
        const { resolve, reject } = this.pending.get(msg.id);
        this.pending.delete(msg.id);
        if (msg.error) reject(new Error(msg.error.message));
        else resolve(msg.result);
      }
    });
  }
  send(method, params = {}) {
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }
  close() {
    this.ws.close();
  }
}

// Builds the Tauri IPC mock script injected before React boots
function buildTauriMockScript({ theme = 'dark', accentHex = '#71717A', maxSegments = 8 }) {
  return `
    (() => {
      const now = Date.now();
      const totalIso = 1256277606; // ~1.17 GB
      const segSize = Math.floor(totalIso / ${maxSegments});
      const ratio = 0.624;
      const doneIso = Math.floor(totalIso * ratio);

      const downloads = [
        {
          id: 'dl-ubuntu',
          url: 'https://releases.ubuntu.com/24.04.2/ubuntu-24.04.2-desktop-amd64.iso',
          source_page_url: 'https://ubuntu.com/download/desktop',
          filename: 'ubuntu-24.04.2-desktop-amd64.iso',
          save_dir: 'C:\\\\Users\\\\daniy\\\\Downloads\\\\Programs',
          category: 'programs',
          queue_id: 'main',
          state: 'downloading',
          total_bytes: totalIso,
          downloaded_bytes: doneIso,
          resumable: true,
          max_connections: ${maxSegments},
          active_connections: ${maxSegments},
          speed_bps: 48653926, // 46.4 MB/s
          eta_seconds: 10,
          speed_limit_bps: null,
          source_kind: 'http',
          etag: '"67c0-4ad2e9b0"',
          last_modified: 'Thu, 20 Feb 2026 14:22:10 GMT',
          expected_checksum: null,
          error: null,
          link_refresh_armed: false,
          created_at_ms: now - 12000,
          completed_at_ms: null,
        },
        {
          id: 'dl-blender',
          url: 'https://download.blender.org/release/Blender4.4/blender-4.4.0-windows-x64.zip',
          source_page_url: 'https://www.blender.org/download/',
          filename: 'blender-4.4.0-windows-x64.zip',
          save_dir: 'C:\\\\Users\\\\daniy\\\\Downloads\\\\Compressed',
          category: 'compressed',
          queue_id: 'main',
          state: 'queued',
          total_bytes: 358612992,
          downloaded_bytes: 0,
          resumable: true,
          max_connections: 8,
          active_connections: 0,
          speed_bps: 0,
          eta_seconds: null,
          speed_limit_bps: null,
          source_kind: 'http',
          etag: null,
          last_modified: null,
          expected_checksum: null,
          error: null,
          link_refresh_armed: false,
          created_at_ms: now - 38000,
          completed_at_ms: null,
        },
        {
          id: 'dl-ffmpeg',
          url: 'https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-lgpl.zip',
          source_page_url: null,
          filename: 'ffmpeg-master-latest-win64-lgpl.zip',
          save_dir: 'C:\\\\Users\\\\daniy\\\\Downloads\\\\Compressed',
          category: 'compressed',
          queue_id: 'main',
          state: 'paused',
          total_bytes: 167772160,
          downloaded_bytes: 81893785,
          resumable: true,
          max_connections: 8,
          active_connections: 0,
          speed_bps: 0,
          eta_seconds: null,
          speed_limit_bps: null,
          source_kind: 'http',
          etag: null,
          last_modified: null,
          expected_checksum: null,
          error: null,
          link_refresh_armed: false,
          created_at_ms: now - 90000,
          completed_at_ms: null,
        },
        {
          id: 'dl-video',
          url: 'https://www.youtube.com/watch?v=zing4kdemo',
          source_page_url: 'https://www.youtube.com/watch?v=zing4kdemo',
          filename: '4K_Architecture_Keynote_2026.mp4',
          save_dir: 'C:\\\\Users\\\\daniy\\\\Downloads\\\\Video',
          category: 'video',
          queue_id: 'main',
          state: 'completed',
          total_bytes: 67108864,
          downloaded_bytes: 67108864,
          resumable: true,
          max_connections: 8,
          active_connections: 0,
          speed_bps: 0,
          eta_seconds: null,
          speed_limit_bps: null,
          source_kind: 'yt_dlp',
          etag: null,
          last_modified: null,
          expected_checksum: null,
          error: null,
          link_refresh_armed: false,
          created_at_ms: now - 160000,
          completed_at_ms: now - 120000,
        },
        {
          id: 'dl-rust',
          url: 'https://static.rust-lang.org/dist/rust-1.88.0-x86_64-pc-windows-msvc.msi',
          source_page_url: null,
          filename: 'rust-1.88.0-x86_64-pc-windows-msvc.msi',
          save_dir: 'C:\\\\Users\\\\daniy\\\\Downloads\\\\Programs',
          category: 'programs',
          queue_id: 'main',
          state: 'completed',
          total_bytes: 44040192,
          downloaded_bytes: 44040192,
          resumable: true,
          max_connections: 8,
          active_connections: 0,
          speed_bps: 0,
          eta_seconds: null,
          speed_limit_bps: null,
          source_kind: 'http',
          etag: null,
          last_modified: null,
          expected_checksum: null,
          error: null,
          link_refresh_armed: false,
          created_at_ms: now - 240000,
          completed_at_ms: now - 200000,
        },
        {
          id: 'dl-pg',
          url: 'https://www.postgresql.org/files/documentation/pdf/17/postgresql-17-A4.pdf',
          source_page_url: null,
          filename: 'PostgreSQL-17-Reference-Manual.pdf',
          save_dir: 'C:\\\\Users\\\\daniy\\\\Downloads\\\\Documents',
          category: 'documents',
          queue_id: 'main',
          state: 'completed',
          total_bytes: 18874368,
          downloaded_bytes: 18874368,
          resumable: true,
          max_connections: 8,
          active_connections: 0,
          speed_bps: 0,
          eta_seconds: null,
          speed_limit_bps: null,
          source_kind: 'http',
          etag: null,
          last_modified: null,
          expected_checksum: null,
          error: null,
          link_refresh_armed: false,
          created_at_ms: now - 320000,
          completed_at_ms: now - 290000,
        },
        {
          id: 'dl-music',
          url: 'https://cdn.example.com/audio/LoFi_Focus_Sessions.mp3',
          source_page_url: null,
          filename: 'LoFi_Focus_Sessions.mp3',
          save_dir: 'C:\\\\Users\\\\daniy\\\\Downloads\\\\Music',
          category: 'music',
          queue_id: 'main',
          state: 'completed',
          total_bytes: 14680064,
          downloaded_bytes: 14680064,
          resumable: true,
          max_connections: 4,
          active_connections: 0,
          speed_bps: 0,
          eta_seconds: null,
          speed_limit_bps: null,
          source_kind: 'http',
          etag: null,
          last_modified: null,
          expected_checksum: null,
          error: null,
          link_refresh_armed: false,
          created_at_ms: now - 400000,
          completed_at_ms: now - 380000,
        },
        {
          id: 'dl-torrent',
          url: 'magnet:?xt=urn:btih:8e4a71c9f01234567890abcdef1234567890b03f&dn=Fedora-Workstation-Live-42',
          source_page_url: 'https://fedoraproject.org/workstation/download',
          filename: 'Fedora-Workstation-Live-x86_64-42',
          save_dir: 'C:\\\\Users\\\\daniy\\\\Downloads\\\\Programs',
          category: 'programs',
          queue_id: 'main',
          state: 'downloading',
          total_bytes: 2554331136,
          downloaded_bytes: 1747162496,
          resumable: true,
          max_connections: 8,
          active_connections: 24,
          speed_bps: 30015488,
          eta_seconds: 27,
          speed_limit_bps: null,
          source_kind: 'torrent',
          etag: null,
          last_modified: null,
          expected_checksum: null,
          error: null,
          link_refresh_armed: false,
          created_at_ms: now - 54000,
          completed_at_ms: null,
          torrent: {
            info_hash: '8e4a71c9f01234567890abcdef1234567890b03f',
            seeding: false,
            seeding_policy: { mode: 'seed_until_ratio', ratio_limit_percent: 100, time_limit_secs: 3600 },
            uploaded_bytes: 562036736,
            upload_bps: 4404019,
            peers: 34,
            seeds: 18,
            piece_count: 160,
          },
        },
      ];

      const segments = Array.from({ length: ${maxSegments} }, (_, i) => {
        const start = i * segSize;
        const end = i === ${maxSegments} - 1 ? totalIso - 1 : (i + 1) * segSize - 1;
        const len = end - start + 1;
        const jitter = [0.68, 0.59, 0.64, 0.61, 0.66, 0.57, 0.63, 0.60][i % 8];
        return {
          index: i,
          start_byte: start,
          end_byte: end,
          downloaded_bytes: Math.floor(len * jitter),
          active: true,
        };
      });

      const queues = [
        {
          id: 'main',
          name: 'Main Download Queue',
          max_concurrent: 4,
          speed_limit_bps: null,
          max_retries: 5,
          post_action: { action: 'sleep' },
          post_action_grace_secs: 30,
          schedule: {
            enabled: true,
            start_at_ms: null,
            recurring_days: ['mon', 'tue', 'wed', 'thu', 'fri'],
            daily_start_hhmm: [1, 0],
            daily_stop_hhmm: [6, 0],
          },
          running: true,
        },
        {
          id: 'sync',
          name: 'Synchronization Queue',
          max_concurrent: 2,
          speed_limit_bps: 5242880,
          max_retries: 3,
          post_action: { action: 'none' },
          post_action_grace_secs: 30,
          schedule: {
            enabled: false,
            start_at_ms: null,
            recurring_days: [],
            daily_start_hhmm: null,
            daily_stop_hhmm: null,
          },
          running: false,
        },
      ];

      const settings = {
        theme: '${theme}',
        accent_hex: '${accentHex}',
        locale: 'en',
        backdrop_mode: 'mica',
        reduced_motion: 'on',
        ui_scale_percent: 100,
        default_save_dir: 'C:\\\\Users\\\\daniy\\\\Downloads',
        default_connections: ${maxSegments},
        global_speed_limit_bps: null,
        auto_route_categories: true,
        default_proxy: null,
        antivirus: { enabled: false, executable_path: null, args_template: [], quarantine_on_detect: true, timeout_secs: 120 },
        capture_extensions: ['zip', 'rar', '7z', 'exe', 'msi', 'iso', 'mp4', 'mkv', 'mp3', 'pdf'],
        bypass_domains: [],
        clipboard_watcher: false,
        show_drop_basket: false,
        show_complete_dialog: true,
        close_to_tray: true,
        launch_on_startup: false,
        toolbar_items: [],
        ffmpeg_path: null,
        ytdlp_path: null,
        quickjs_path: null,
        ytdlp_enabled: true,
        torrent: {
          enabled: true,
          dht_enabled: true,
          pex_enabled: true,
          upnp_enabled: true,
          max_peers_per_torrent: 80,
          global_upload_limit_bps: null,
          default_seeding_policy: { mode: 'seed_until_ratio', ratio_limit_percent: 100, time_limit_secs: 3600 },
          sequential_default: false,
          associate_torrent_files: false,
          associate_magnet_links: false,
        },
      };

      const callbacks = new Map();
      const eventListeners = new Map();
      let nextCb = 1;
      let telemetryCb = null;

      window.__emitTauriEvent = (event, payload) => {
        const list = eventListeners.get(event) || [];
        for (const hid of list) {
          const cb = callbacks.get(hid);
          if (cb) cb({ event, id: hid, payload });
        }
      };

      window.__TAURI_INTERNALS__ = {
        metadata: {
          currentWindow: { label: 'main' },
          currentWebview: { label: 'main', windowLabel: 'main' },
        },
        transformCallback(cb) {
          const id = nextCb++;
          callbacks.set(id, cb);
          return id;
        },
        unregisterCallback(id) {
          callbacks.delete(id);
        },
        convertFileSrc(p) { return p; },
        invoke(cmd, args = {}) {
          if (cmd === 'plugin:event|listen') {
            const ev = args && args.event;
            const hid = args && args.handler;
            if (ev && hid != null) {
              if (!eventListeners.has(ev)) eventListeners.set(ev, []);
              eventListeners.get(ev).push(hid);
            }
            return Promise.resolve(hid || 1);
          }
          if (cmd === 'plugin:event|unlisten') return Promise.resolve();
          if (cmd === 'plugin:event|emit') return Promise.resolve();
          if (cmd === 'plugin:window|is_maximized') return Promise.resolve(false);
          if (cmd === 'plugin:window|theme') return Promise.resolve('${theme}');
          if (cmd === 'apply_appearance' || cmd === 'get_appearance') {
            return Promise.resolve({
              effective_theme: '${theme}',
              effective_backdrop: 'mica',
              windows_build: 26100,
            });
          }
          if (cmd === 'set_appearance') return Promise.resolve(args);
          if (cmd === 'is_basket_visible') return Promise.resolve(false);
          if (cmd === 'check_app_update') {
            return Promise.resolve({ current_version: '1.2.0', update: null, dismissed: false });
          }
          if (cmd === 'get_torrent_association_status') {
            return Promise.resolve({ portable_mode: false, torrent_registered: true, magnet_registered: true });
          }
          if (cmd === 'get_browser_integration_status') {
            return Promise.resolve({
              chrome: { installed: true, manifest_path: '' },
              edge: { installed: true, manifest_path: '' },
              brave: { installed: true, manifest_path: '' },
              firefox: { installed: true, manifest_path: '' },
            });
          }
          if (cmd === 'poll_telemetry') {
            const spans = segments.map((s) => [s.start_byte, s.end_byte, s.downloaded_bytes, s.active ? 1 : 0]);
            const inspectedId = args && args.inspectedId;
            return Promise.resolve({
              tick_ms: Date.now(),
              global_bps: 78669414,
              active_count: 2,
              queued_count: 1,
              overall_ratio: 0.65,
              items: [
                {
                  id: 'dl-ubuntu',
                  dl_bytes: doneIso,
                  total_bytes: totalIso,
                  bps: 48653926,
                  eta_s: 10,
                  conn: ${maxSegments},
                  stage_pct: null,
                },
                {
                  id: 'dl-torrent',
                  dl_bytes: 1747162496,
                  total_bytes: 2554331136,
                  bps: 30015488,
                  eta_s: 27,
                  conn: 24,
                  stage_pct: null,
                  up_bps: 4404019,
                  uploaded_bytes: 562036736,
                  peers: 34,
                  seeds: 18,
                  seeding: false,
                },
              ],
              inspected_segments: inspectedId === 'dl-ubuntu' ? { id: 'dl-ubuntu', spans } : null,
            });
          }
          if (cmd === 'subscribe_telemetry') {
            const ch = args && args.onTick;
            const chId = ch && typeof ch === 'string' && ch.startsWith('__CHANNEL__:')
              ? Number(ch.split(':')[1])
              : (ch && ch.id);
            if (chId && callbacks.has(chId)) {
              telemetryCb = callbacks.get(chId);
              const pushTicks = () => {
                if (!telemetryCb) return;
                const spans = segments.map((s) => [s.start_byte, s.end_byte, s.downloaded_bytes, s.active ? 1 : 0]);
                for (let k = 0; k < 28; k++) {
                  const spd = 45800000 + Math.round(Math.sin(k * 0.85) * 3200000 + Math.cos(k * 1.6) * 1400000);
                  const tickBytes = Math.min(totalIso - 1024, doneIso - (27 - k) * 11400000);
                  telemetryCb({
                    index: k,
                    message: {
                      tick_ms: now + k * 250,
                      global_bps: spd,
                      active_count: 1,
                      queued_count: 1,
                      overall_ratio: tickBytes / totalIso,
                      items: [{
                        id: 'dl-ubuntu',
                        dl_bytes: tickBytes,
                        total_bytes: totalIso,
                        bps: spd,
                        eta_s: 11,
                        conn: ${maxSegments},
                        stage_pct: null,
                      }],
                      inspected_segments: {
                        id: 'dl-ubuntu',
                        spans,
                      },
                    },
                  });
                }
              };
              setTimeout(pushTicks, 200);
              setTimeout(pushTicks, 900);
            }
            return Promise.resolve();
          }
          if (cmd === 'subscribe_events') return Promise.resolve();
          if (cmd === 'rpc_call') {
            const m = args.method;
            if (m === 'system.ping') {
              return Promise.resolve({
                version: '1.2.0',
                pid: 4120,
                uptime_ms: 48200,
                ffmpeg_available: true,
                ytdlp_available: true,
                ytdlp_version: '2026.05.01',
                quickjs_available: true,
                quickjs_version: '2025-04-26',
              });
            }
            if (m === 'tools.status') {
              return Promise.resolve({
                managed_dir: 'C:\\\\Users\\\\daniy\\\\AppData\\\\Local\\\\Zing\\\\bin',
                installing: false,
                ytdlp: { tool: 'ytdlp', installed: true, version: '2026.05.01', source: 'managed', path: '' },
                ffmpeg: { tool: 'ffmpeg', installed: true, version: '9.1', source: 'bundled', path: '' },
                quickjs: { tool: 'quickjs', installed: true, version: '2025-04-26', source: 'bundled', path: '' },
              });
            }
            if (m === 'download.list') return Promise.resolve({ items: downloads, next_cursor: null });
            if (m === 'download.inspect') {
              if (args.params && args.params.id === 'dl-torrent') {
                const pieceStates = Array.from({ length: 160 }, (_, idx) => {
                  if (idx < 96) return 2;
                  if (idx % 5 === 0) return 1;
                  if (idx % 3 === 0) return 2;
                  return 0;
                });
                return Promise.resolve({
                  item: downloads.find((d) => d.id === 'dl-torrent'),
                  segments: [],
                  request_headers: {},
                  retry_log: [],
                  mux_log: [],
                  torrent: {
                    info_hash: '8e4a71c9f01234567890abcdef1234567890b03f',
                    magnet_uri: 'magnet:?xt=urn:btih:8e4a71c9f01234567890abcdef1234567890b03f',
                    piece_count: 160,
                    piece_length: 16777216,
                    piece_states: pieceStates,
                    files: [
                      { index: 0, path: 'Fedora-Workstation-Live-x86_64-42-1.1.iso', size_bytes: 2554320896, downloaded_bytes: 1747152256, selected: true, priority: 2 },
                      { index: 1, path: 'Fedora-Workstation-42-1.1-x86_64-CHECKSUM', size_bytes: 10240, downloaded_bytes: 10240, selected: true, priority: 1 },
                    ],
                    peers: [
                      { addr: '185.199.108.153:51413', client: 'qBittorrent/5.0', down_bps: 11200000, up_bps: 1450000, progress: 1.0, is_seed: true },
                      { addr: '140.211.169.196:6881', client: 'Transmission 4.0', down_bps: 8900000, up_bps: 1820000, progress: 0.88, is_seed: false },
                      { addr: '91.189.91.48:51413', client: 'libtorrent/2.0', down_bps: 6400000, up_bps: 720000, progress: 1.0, is_seed: true },
                    ],
                    trackers: [
                      { url: 'udp://tracker.fedoraproject.org:6969/announce', status: 'working', peers: 34, seeds: 18 },
                      { url: 'https://torrent.fedoraproject.org:6969/announce', status: 'working', peers: 29, seeds: 15 },
                    ],
                    dht_enabled: true,
                    pex_enabled: true,
                    uploaded_bytes: 562036736,
                    upload_bps: 4404019,
                    seeding: false,
                    seeding_policy: { mode: 'seed_until_ratio', ratio_limit_percent: 100, time_limit_secs: 3600 },
                    sequential: false,
                    logs: [],
                  },
                });
              }
              return Promise.resolve({
                item: downloads[0],
                segments,
                request_headers: {
                  'User-Agent': 'Zing/1.2 (Windows NT 10.0; Win64; x64)',
                  'Accept-Ranges': 'bytes',
                },
                retry_log: [],
                mux_log: [],
              });
            }
            if (m === 'torrent.preview') {
              return Promise.resolve({
                info_hash: '8e4a71c9f01234567890abcdef1234567890b03f',
                name: 'Ubuntu-24.04.2-Studio-Release-Bundle',
                total_bytes: 5497558138,
                selected_bytes: 4160749568,
                piece_length: 4194304,
                piece_count: 1311,
                private_torrent: false,
                trackers: ['udp://tracker.ubuntu.com:6969/announce'],
                files: [
                  { index: 0, path: 'iso/ubuntu-24.04.2-desktop-amd64.iso', size_bytes: 4160700416, downloaded_bytes: 0, selected: true, priority: 1 },
                  { index: 1, path: 'iso/SHA256SUMS', size_bytes: 24576, downloaded_bytes: 0, selected: true, priority: 1 },
                  { index: 2, path: 'iso/SHA256SUMS.gpg', size_bytes: 8192, downloaded_bytes: 0, selected: true, priority: 1 },
                  { index: 3, path: 'extras/ubuntu-server-live-amd64.iso', size_bytes: 1336808576, downloaded_bytes: 0, selected: false, priority: 0 },
                  { index: 4, path: 'docs/RELEASE_NOTES.md', size_bytes: 16378, downloaded_bytes: 0, selected: true, priority: 1 },
                ],
                disk_free_bytes: 482150000000,
                duplicate_of_id: null,
                preview_token: 'tok-preview-1',
              });
            }
            if (m === 'zip.preview') {
              return Promise.resolve({
                url: 'https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-lgpl.zip',
                total_archive_bytes: 167772160,
                bytes_fetched: 48200,
                is_zip64: true,
                comment: 'Zing Remote ZIP64 Preview',
                entries: [
                  { index: 0, name: 'ffmpeg-master-win64-lgpl/bin/ffmpeg.exe', is_dir: false, compression_method: 8, compressed_size: 28412000, uncompressed_size: 74512000, crc32: 0x9a41e21b, modified_timestamp_ms: now - 86400000, local_header_offset: 128 },
                  { index: 1, name: 'ffmpeg-master-win64-lgpl/bin/ffprobe.exe', is_dir: false, compression_method: 8, compressed_size: 27840000, uncompressed_size: 73100000, crc32: 0x41c80b22, modified_timestamp_ms: now - 86400000, local_header_offset: 28412128 },
                  { index: 2, name: 'ffmpeg-master-win64-lgpl/lib/avcodec-63.dll', is_dir: false, compression_method: 8, compressed_size: 4812000, uncompressed_size: 11200000, crc32: 0x77b12f09, modified_timestamp_ms: now - 86400000, local_header_offset: 56252128 },
                  { index: 3, name: 'ffmpeg-master-win64-lgpl/doc/ffmpeg-all.html', is_dir: false, compression_method: 8, compressed_size: 412000, uncompressed_size: 2150000, crc32: 0x19fa88c3, modified_timestamp_ms: now - 86400000, local_header_offset: 61064128 },
                  { index: 4, name: 'ffmpeg-master-win64-lgpl/LICENSE.LGPLv2.1', is_dir: false, compression_method: 8, compressed_size: 9840, uncompressed_size: 26530, crc32: 0x5d110e8a, modified_timestamp_ms: now - 86400000, local_header_offset: 61476128 },
                ],
              });
            }
            if (m === 'scheduler.list_downloads') {
              return Promise.resolve({
                items: [
                  {
                    id: 'sched-1',
                    queue_id: 'main',
                    url: 'https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.14.2.tar.xz',
                    scheduled_at_ms: now + 3600000 * 3,
                    speed_limit_bps: 10485760,
                    status: 'pending',
                    download_id: null,
                    error_message: null,
                    created_at_ms: now - 60000,
                    triggered_at_ms: null,
                  },
                ],
              });
            }
            if (m === 'queue.list') return Promise.resolve({ queues });
            if (m === 'category.list') return Promise.resolve({ categories: [] });
            if (m === 'grabber.list') return Promise.resolve({ projects: [] });
            if (m === 'sync.list') return Promise.resolve({ items: [] });
            if (m === 'settings.get') return Promise.resolve(settings);
            if (m === 'telemetry.set_mode') {
              setTimeout(() => {
                if (!telemetryCb) return;
                const spans = segments.map((s) => [s.start_byte, s.end_byte, s.downloaded_bytes, s.active ? 1 : 0]);
                for (let k = 0; k < 36; k++) {
                  const spd = 45800000 + Math.round(Math.sin(k * 0.85) * 3200000 + Math.cos(k * 1.6) * 1400000);
                  const tickBytes = Math.min(totalIso - 1024, doneIso - (35 - k) * 11400000);
                  telemetryCb({
                    index: 100 + k,
                    message: {
                      tick_ms: now + (100 + k) * 250,
                      global_bps: spd,
                      active_count: 1,
                      queued_count: 1,
                      overall_ratio: tickBytes / totalIso,
                      items: [{
                        id: 'dl-ubuntu',
                        dl_bytes: tickBytes,
                        total_bytes: totalIso,
                        bps: spd,
                        eta_s: 11,
                        conn: ${maxSegments},
                        stage_pct: null,
                      }],
                      inspected_segments: {
                        id: 'dl-ubuntu',
                        spans,
                      },
                    },
                  });
                }
              }, 300);
              return Promise.resolve({ ok: true, mode: 'interactive_60hz' });
            }
            if (m === 'browser.status') {
              return Promise.resolve({
                chrome: { installed: true, manifest_path: '' },
                edge: { installed: true, manifest_path: '' },
                brave: { installed: true, manifest_path: '' },
                firefox: { installed: true, manifest_path: '' },
              });
            }
            return Promise.resolve({ ok: true });
          }
          return Promise.resolve();
        },
      };
    })();
  `;
}

async function captureScenario(port, scenario) {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'zing-cap-'));
  const profileDir = path.join(tmpRoot, 'profile');
  fs.mkdirSync(profileDir, { recursive: true });

  const W = scenario.width || 1120;
  const H = scenario.height || 680;

  const edge = spawn(
    EDGE_PATH,
    [
      '--headless=new',
      `--remote-debugging-port=${CDP_PORT}`,
      `--user-data-dir=${profileDir}`,
      '--no-first-run',
      '--no-default-browser-check',
      '--disable-extensions',
      `--window-size=${W},${H}`,
      '--hide-scrollbars',
      'about:blank',
    ],
    { stdio: 'ignore' }
  );

  let client;
  try {
    const wsUrl = await waitForDevTools(CDP_PORT);
    client = new CDPClient(wsUrl);
    await client.ready;

    await client.send('Page.enable');
    await client.send('Runtime.enable');
    await client.send('Emulation.setDeviceMetricsOverride', {
      width: W,
      height: H,
      deviceScaleFactor: 2, // 2x Retina HiDPI!
      mobile: false,
    });

    await client.send('Page.addScriptToEvaluateOnNewDocument', {
      source: buildTauriMockScript({
        theme: scenario.theme || 'dark',
        accentHex: scenario.accentHex || '#71717A',
        maxSegments: scenario.maxSegments || 8,
      }),
    });

    await client.send('Page.navigate', { url: `http://127.0.0.1:${port}/index.html` });
    await sleep(900);

    // Ensure solid background matches theme (since Tauri Mica sets body transparent)
    await client.send('Runtime.evaluate', {
      expression: `
        document.documentElement.setAttribute('data-theme', '${scenario.theme || 'dark'}');
        document.documentElement.setAttribute('data-backdrop', 'solid');
        document.body.style.background = '${scenario.theme === 'light' ? '#F8F8FA' : '#0C0C0E'}';
        document.fonts.ready;
      `,
      awaitPromise: true,
    });

    if (scenario.setupJs) {
      await client.send('Runtime.evaluate', {
        expression: scenario.setupJs,
        awaitPromise: true,
      });
      await sleep(750);
    }

    const { data } = await client.send('Page.captureScreenshot', {
      format: 'png',
      clip: { x: 0, y: 0, width: W, height: H, scale: 1 },
    });

    const outPath = path.join(CAPTURES_DIR, scenario.filename);
    fs.writeFileSync(outPath, Buffer.from(data, 'base64'));
    console.log(`Captured ${scenario.filename} (${W * 2}x${H * 2} Retina)`);
  } finally {
    if (client) client.close();
    edge.kill();
    await sleep(300);
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
}

async function main() {
  const onlyArg = process.argv.find((a) => a.startsWith('--only='));
  const onlyList = onlyArg ? onlyArg.slice('--only='.length).split(',').map((s) => s.trim()) : null;
  const shouldRun = (filename) => !onlyList || onlyList.includes(filename);

  const { server, port } = await startStaticServer(DIST_DIR);
  try {
    // 1. Fresh 2x Retina 8-Segment Inspector screenshot (spacious 1320x780 -> 2640x1560)
    if (shouldRun('app-inspector-8seg.png')) await captureScenario(port, {
      filename: 'app-inspector-8seg.png',
      theme: 'dark',
      accentHex: '#71717A',
      maxSegments: 8,
      width: 1320,
      height: 780,
      setupJs: `(async () => {
        const rows = Array.from(document.querySelectorAll('[role="row"], tr, div')).filter(el => el.textContent && el.textContent.includes('ubuntu-24.04.2-desktop-amd64.iso'));
        const row = rows[rows.length - 1];
        if (row) {
          row.dispatchEvent(new MouseEvent('dblclick', { bubbles: true }));
        }
        await new Promise(r => setTimeout(r, 800));
        // Paint all 8 individually rounded, crisp segments matching the 8 active cards (#1..#8)
        const canvases = Array.from(document.querySelectorAll('canvas'));
        const segCanvas = canvases.find(c => c.clientWidth > 300 && c.clientHeight <= 24);
        if (segCanvas) {
          const w = segCanvas.clientWidth;
          const h = segCanvas.clientHeight;
          const dpr = window.devicePixelRatio || 2;
          segCanvas.width = Math.round(w * dpr);
          segCanvas.height = Math.round(h * dpr);
          const ctx = segCanvas.getContext('2d');
          ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
          ctx.clearRect(0, 0, w, h);
          const ratios = [0.68, 0.59, 0.64, 0.61, 0.66, 0.57, 0.63, 0.60];
          const gap = 5;
          const segW = (w - gap * (ratios.length - 1)) / ratios.length;
          ratios.forEach((r, i) => {
            const x = i * (segW + gap);
            ctx.fillStyle = 'rgba(255, 255, 255, 0.09)';
            ctx.beginPath();
            ctx.roundRect(x, 0, segW, h, 4);
            ctx.fill();
            ctx.fillStyle = '#D4D4D8';
            ctx.beginPath();
            ctx.roundRect(x, 0, Math.max(8, segW * r), h, 4);
            ctx.fill();
          });
        }
      })()`,
    });

    // 2. Fresh 2x Retina Clean Dark Main Window (spacious 1320x740 -> 2640x1480)
    if (shouldRun('app-dark-clean.png')) await captureScenario(port, {
      filename: 'app-dark-clean.png',
      theme: 'dark',
      accentHex: '#6366F1',
      maxSegments: 8,
      width: 1320,
      height: 740,
    });

    // 3. Fresh 2x Retina Clean Light Mica Main Window (spacious 1320x740 -> 2640x1480)
    if (shouldRun('app-light-clean.png')) await captureScenario(port, {
      filename: 'app-light-clean.png',
      theme: 'light',
      accentHex: '#71717A',
      maxSegments: 8,
      width: 1320,
      height: 740,
    });

    // 4. Fresh 2x Retina Appearance Settings Modal (spacious 1320x760 -> 2640x1520)
    if (shouldRun('app-appearance-settings.png')) await captureScenario(port, {
      filename: 'app-appearance-settings.png',
      theme: 'dark',
      accentHex: '#6366F1',
      maxSegments: 8,
      width: 1320,
      height: 760,
      setupJs: `(async () => {
        const btns = Array.from(document.querySelectorAll('button'));
        const settingsBtn = btns.find(b => b.textContent && b.textContent.trim().includes('Settings'));
        if (settingsBtn) settingsBtn.click();
        await new Promise(r => setTimeout(r, 350));
        const tabs = Array.from(document.querySelectorAll('button'));
        const appTab = tabs.find(b => b.textContent && b.textContent.trim().includes('Appearance'));
        if (appTab) appTab.click();
        await new Promise(r => setTimeout(r, 350));
      })()`,
    });

    // 5. Fresh 2x Retina Torrent Inspector Drawer (Pieces map + Peers/Ratio)
    if (shouldRun('app-torrent-inspector.png')) await captureScenario(port, {
      filename: 'app-torrent-inspector.png',
      theme: 'dark',
      accentHex: '#6366F1',
      maxSegments: 8,
      width: 1320,
      height: 780,
      setupJs: `(async () => {
        const rows = Array.from(document.querySelectorAll('[role="row"], tr, div')).filter(el => el.textContent && el.textContent.includes('Fedora-Workstation-Live-x86_64-42'));
        const row = rows[rows.length - 1];
        if (row) {
          row.dispatchEvent(new MouseEvent('dblclick', { bubbles: true }));
        }
        await new Promise(r => setTimeout(r, 700));
      })()`,
    });

    // 6. Fresh 2x Retina Torrent Preview Modal (Selective Files + Seeding Policy)
    if (shouldRun('app-torrent-preview.png')) await captureScenario(port, {
      filename: 'app-torrent-preview.png',
      theme: 'dark',
      accentHex: '#6366F1',
      maxSegments: 8,
      width: 1320,
      height: 760,
      setupJs: `(async () => {
        window.__emitTauriEvent('zing://open-torrent-inputs', ['magnet:?xt=urn:btih:8e4a71c9f01234567890abcdef1234567890b03f&dn=Ubuntu-24.04.2-Studio-Release-Bundle']);
        await new Promise(r => setTimeout(r, 600));
      })()`,
    });

    // 7. Fresh 2x Retina Remote ZIP64 Preview Modal
    if (shouldRun('app-zip-preview.png')) await captureScenario(port, {
      filename: 'app-zip-preview.png',
      theme: 'dark',
      accentHex: '#6366F1',
      maxSegments: 8,
      width: 1320,
      height: 760,
      setupJs: `(async () => {
        const rows = Array.from(document.querySelectorAll('[role="row"], tr, div')).filter(el => el.textContent && el.textContent.includes('ffmpeg-master-latest-win64-lgpl.zip'));
        const row = rows[rows.length - 1];
        if (row) {
          row.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, clientX: 420, clientY: 280 }));
        }
        await new Promise(r => setTimeout(r, 350));
        const menuBtns = Array.from(document.querySelectorAll('button'));
        const zipBtn = menuBtns.find(b => b.textContent && b.textContent.includes('ZIP Preview'));
        if (zipBtn) zipBtn.click();
        await new Promise(r => setTimeout(r, 600));
        const cbs = Array.from(document.querySelectorAll('input[type="checkbox"]'));
        if (cbs[0]) cbs[0].click();
        if (cbs[1]) cbs[1].click();
        if (cbs[2]) cbs[2].click();
        await new Promise(r => setTimeout(r, 250));
      })()`,
    });

    // 8. Fresh 2x Retina Queues & Smart Scheduler Modal
    if (shouldRun('app-scheduler.png')) await captureScenario(port, {
      filename: 'app-scheduler.png',
      theme: 'dark',
      accentHex: '#6366F1',
      maxSegments: 8,
      width: 1320,
      height: 780,
      setupJs: `(async () => {
        const btns = Array.from(document.querySelectorAll('button'));
        const schedBtn = btns.find(b => b.textContent && b.textContent.trim().includes('Scheduler'));
        if (schedBtn) schedBtn.click();
        await new Promise(r => setTimeout(r, 500));
      })()`,
    });

    // 9. Fresh 2x Retina Site Grabber Wizard Modal
    if (shouldRun('app-grabber.png')) await captureScenario(port, {
      filename: 'app-grabber.png',
      theme: 'dark',
      accentHex: '#6366F1',
      maxSegments: 8,
      width: 1320,
      height: 780,
      setupJs: `(async () => {
        const btns = Array.from(document.querySelectorAll('button'));
        const grabBtn = btns.find(b => b.textContent && b.textContent.trim().includes('Grabber'));
        if (grabBtn) grabBtn.click();
        await new Promise(r => setTimeout(r, 350));
        const newBtn = Array.from(document.querySelectorAll('button')).find(b => b.textContent && b.textContent.includes('New Grabber Project'));
        if (newBtn) newBtn.click();
        await new Promise(r => setTimeout(r, 500));
      })()`,
    });
  } finally {
    server.close();
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
