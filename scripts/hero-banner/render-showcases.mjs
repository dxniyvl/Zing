import { spawn, execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ASSETS_DIR = path.resolve(__dirname, '../../docs/assets');
const EDGE_PATH = 'C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe';
const PORT = 9351;
const FPS = 25;
const TOTAL_FRAMES = 75; // 3.0s seamless loop @ 25fps

const JOBS = [
  { name: 'showcase-inspector', html: 'showcase-inspector.html', width: 1080, height: 580 },
  { name: 'showcase-themes', html: 'showcase-themes.html', width: 1080, height: 560 },
  { name: 'showcase-floating-tools', html: 'showcase-floating-tools.html', width: 1080, height: 500 },
  { name: 'showcase-torrent', html: 'showcase-torrent.html', width: 1080, height: 560 },
  { name: 'showcase-power-tools', html: 'showcase-power-tools.html', width: 1080, height: 560 },
  { name: 'showcase-engine', html: 'showcase-engine.html', width: 1080, height: 560 },
];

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

async function renderJob(client, job, tmpRoot) {
  const framesDir = path.join(tmpRoot, job.name);
  fs.mkdirSync(framesDir, { recursive: true });

  await client.send('Emulation.setDeviceMetricsOverride', {
    width: job.width,
    height: job.height,
    deviceScaleFactor: 1,
    mobile: false,
  });

  const htmlPath = path.join(__dirname, job.html);
  const fileUrl = 'file:///' + htmlPath.replace(/\\/g, '/');
  await client.send('Page.navigate', { url: fileUrl });
  await sleep(500);

  await client.send('Runtime.evaluate', {
    expression: `(async () => {
      await document.fonts.ready;
      const imgs = Array.from(document.images);
      await Promise.all(imgs.map(img => img.complete ? Promise.resolve() : new Promise(r => { img.onload = r; img.onerror = r; })));
      return true;
    })()`,
    awaitPromise: true,
  });

  console.log(`Rendering ${job.name}.gif (${job.width}x${job.height}, ${TOTAL_FRAMES} frames)...`);
  for (let i = 0; i < TOTAL_FRAMES; i++) {
    const t = i / TOTAL_FRAMES;
    await client.send('Runtime.evaluate', {
      expression: `window.renderFrame(${t}); new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));`,
      awaitPromise: true,
    });
    const { data } = await client.send('Page.captureScreenshot', {
      format: 'png',
      clip: { x: 0, y: 0, width: job.width, height: job.height, scale: 1 },
    });
    fs.writeFileSync(
      path.join(framesDir, `frame_${String(i).padStart(4, '0')}.png`),
      Buffer.from(data, 'base64')
    );
  }

  // Save frame 0 preview for visual inspection
  fs.copyFileSync(
    path.join(framesDir, 'frame_0000.png'),
    path.join(__dirname, `preview-${job.name}.png`)
  );

  const palettePath = path.join(framesDir, 'palette.png');
  const inputPattern = path.join(framesDir, 'frame_%04d.png');
  const outGif = path.join(ASSETS_DIR, `${job.name}.gif`);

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
      outGif,
    ],
    { stdio: 'pipe' }
  );

  const mb = (fs.statSync(outGif).size / (1024 * 1024)).toFixed(2);
  console.log(`  -> ${outGif} (${mb} MB)`);
}

async function main() {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'zing-showcases-'));
  const profileDir = path.join(tmpRoot, 'profile');
  fs.mkdirSync(profileDir, { recursive: true });

  const edge = spawn(
    EDGE_PATH,
    [
      '--headless=new',
      `--remote-debugging-port=${PORT}`,
      `--user-data-dir=${profileDir}`,
      '--no-first-run',
      '--no-default-browser-check',
      '--disable-extensions',
      '--window-size=1080,600',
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

    const onlyArg = process.argv.find((a) => a.startsWith('--only='));
    const onlyList = onlyArg ? onlyArg.slice('--only='.length).split(',').map((s) => s.trim()) : null;
    const jobsToRun = onlyList ? JOBS.filter((j) => onlyList.includes(j.name)) : JOBS;

    for (const job of jobsToRun) {
      await renderJob(client, job, tmpRoot);
    }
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
