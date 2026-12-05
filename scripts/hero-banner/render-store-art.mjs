import { spawn } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const OUT_DIR = path.resolve(__dirname, '../../docs/assets/store');
const EDGE_PATH = 'C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe';
const PORT = 9353;

const JOBS = [
  {
    name: 'zing-store-poster-9x16-1440x2160.png',
    html: 'store-poster.html',
    width: 720,
    height: 1080,
    scale: 2,
  },
  {
    name: 'zing-store-superhero-16x9-3840x2160.png',
    html: 'store-superhero.html',
    width: 1920,
    height: 1080,
    scale: 2,
  },
  {
    name: 'zing-store-box-1x1-2160x2160.png',
    html: 'store-box.html',
    width: 1080,
    height: 1080,
    scale: 2,
  },
  {
    name: 'zing-tile-300x300.png',
    html: 'store-tile.html',
    width: 300,
    height: 300,
    scale: 1,
  },
  {
    name: 'zing-tile-150x150.png',
    html: 'store-tile.html',
    width: 150,
    height: 150,
    scale: 1,
  },
  {
    name: 'zing-tile-71x71.png',
    html: 'store-tile.html',
    width: 71,
    height: 71,
    scale: 1,
  },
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

async function renderArt(client, job) {
  await client.send('Emulation.setDeviceMetricsOverride', {
    width: job.width,
    height: job.height,
    deviceScaleFactor: job.scale,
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
      return new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));
    })()`,
    awaitPromise: true,
  });

  const { data } = await client.send('Page.captureScreenshot', {
    format: 'png',
    clip: { x: 0, y: 0, width: job.width, height: job.height, scale: 1 },
  });

  const outPath = path.join(OUT_DIR, job.name);
  fs.writeFileSync(outPath, Buffer.from(data, 'base64'));
  const mb = (fs.statSync(outPath).size / (1024 * 1024)).toFixed(2);
  console.log(`Rendered ${job.name} (${job.width * job.scale}x${job.height * job.scale}, ${mb} MB)`);
}

async function main() {
  fs.mkdirSync(OUT_DIR, { recursive: true });
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'zing-store-art-'));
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
      '--window-size=1920,1080',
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
      await renderArt(client, job);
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
