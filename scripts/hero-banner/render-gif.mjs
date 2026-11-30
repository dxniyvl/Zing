import { spawn, execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const HTML_PATH = path.join(__dirname, 'hero.html');
const OUTPUT_GIF = path.resolve(__dirname, '../../docs/assets/hero-banner.gif');
const EDGE_PATH = 'C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe';

const WIDTH = 1280;
const HEIGHT = 600;
const FPS = 25;
const TOTAL_FRAMES = 90; // 3.6s seamless loop @ 25fps
const PORT = 9347;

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
    } catch {
      // retry
    }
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

async function main() {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'zing-hero-'));
  const framesDir = path.join(tmpRoot, 'frames');
  const profileDir = path.join(tmpRoot, 'edge-profile');
  fs.mkdirSync(framesDir, { recursive: true });
  fs.mkdirSync(profileDir, { recursive: true });

  console.log(`Launching headless Edge on port ${PORT}...`);
  const edge = spawn(
    EDGE_PATH,
    [
      '--headless=new',
      `--remote-debugging-port=${PORT}`,
      `--user-data-dir=${profileDir}`,
      '--no-first-run',
      '--no-default-browser-check',
      '--disable-extensions',
      '--disable-background-networking',
      `--window-size=${WIDTH},${HEIGHT}`,
      '--hide-scrollbars',
      'about:blank',
    ],
    { stdio: 'ignore' }
  );

  let client;
  try {
    const wsUrl = await waitForDevTools(PORT);
    client = new CDPClient(wsUrl);
    await client.ready;

    await client.send('Page.enable');
    await client.send('Runtime.enable');
    await client.send('Emulation.setDeviceMetricsOverride', {
      width: WIDTH,
      height: HEIGHT,
      deviceScaleFactor: 1,
      mobile: false,
    });

    const fileUrl = 'file:///' + HTML_PATH.replace(/\\/g, '/');
    console.log(`Navigating to ${fileUrl}...`);
    await client.send('Page.navigate', { url: fileUrl });
    await sleep(600);

    // Wait for fonts & images to finish loading
    await client.send('Runtime.evaluate', {
      expression: `(async () => {
        await document.fonts.ready;
        const imgs = Array.from(document.images);
        await Promise.all(imgs.map(img => img.complete ? Promise.resolve() : new Promise(r => { img.onload = r; img.onerror = r; })));
        return true;
      })()`,
      awaitPromise: true,
    });

    console.log(`Capturing ${TOTAL_FRAMES} frames (${WIDTH}x${HEIGHT} @ ${FPS}fps)...`);
    for (let i = 0; i < TOTAL_FRAMES; i++) {
      const t = i / TOTAL_FRAMES;
      await client.send('Runtime.evaluate', {
        expression: `window.renderFrame(${t}); new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));`,
        awaitPromise: true,
      });

      const { data } = await client.send('Page.captureScreenshot', {
        format: 'png',
        clip: { x: 0, y: 0, width: WIDTH, height: HEIGHT, scale: 1 },
      });

      const framePath = path.join(framesDir, `frame_${String(i).padStart(4, '0')}.png`);
      fs.writeFileSync(framePath, Buffer.from(data, 'base64'));
      if ((i + 1) % 15 === 0 || i === TOTAL_FRAMES - 1) {
        process.stdout.write(`  Captured ${i + 1}/${TOTAL_FRAMES}\n`);
      }
    }

    // Save start, mid, and end preview PNGs for visual inspection
    fs.copyFileSync(
      path.join(framesDir, 'frame_0000.png'),
      path.join(__dirname, 'preview-frame-0.png')
    );
    fs.copyFileSync(
      path.join(framesDir, `frame_${String(Math.floor(TOTAL_FRAMES / 2)).padStart(4, '0')}.png`),
      path.join(__dirname, 'preview-frame-mid.png')
    );
    fs.copyFileSync(
      path.join(framesDir, `frame_${String(TOTAL_FRAMES - 1).padStart(4, '0')}.png`),
      path.join(__dirname, 'preview-frame-end.png')
    );

    console.log('Encoding optimized non-looping GIF with FFmpeg (2-pass palette)...');
    const palettePath = path.join(tmpRoot, 'palette.png');
    const inputPattern = path.join(framesDir, 'frame_%04d.png');

    execFileSync(
      'ffmpeg',
      [
        '-y',
        '-framerate', String(FPS),
        '-i', inputPattern,
        '-vf', 'palettegen=max_colors=256:stats_mode=diff',
        palettePath,
      ],
      { stdio: 'pipe' }
    );

    execFileSync(
      'ffmpeg',
      [
        '-y',
        '-framerate', String(FPS),
        '-i', inputPattern,
        '-i', palettePath,
        '-lavfi', 'paletteuse=dither=bayer:bayer_scale=3:diff_mode=rectangle',
        '-loop', '0',
        OUTPUT_GIF,
      ],
      { stdio: 'pipe' }
    );

    const stats = fs.statSync(OUTPUT_GIF);
    console.log(`Done! Generated ${OUTPUT_GIF} (${(stats.size / (1024 * 1024)).toFixed(2)} MB)`);
  } finally {
    if (client) client.close();
    edge.kill();
    await sleep(300);
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
