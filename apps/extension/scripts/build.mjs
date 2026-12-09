import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { build as viteBuild } from "vite";
import { buildExtensionManifest } from "../src/shared/manifest-factory.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const rootDir = path.resolve(__dirname, "..");
const repoRoot = path.resolve(rootDir, "..", "..");
const icon32Src = path.join(repoRoot, "apps", "desktop", "src-tauri", "icons", "32x32.png");
const icon128Src = path.join(repoRoot, "apps", "desktop", "src-tauri", "icons", "128x128.png");

async function buildTarget(target) {
  const outDir = path.join(rootDir, "dist", target);
  fs.rmSync(outDir, { recursive: true, force: true });
  fs.mkdirSync(path.join(outDir, "icons"), { recursive: true });

  const entries = [
    { name: "background", entry: path.join(rootDir, "src", "background", "index.ts"), format: "es" },
    { name: "content", entry: path.join(rootDir, "src", "content", "index.ts"), format: "iife" },
    { name: "popup", entry: path.join(rootDir, "src", "popup", "popup.ts"), format: "es" },
  ];

  for (const item of entries) {
    await viteBuild({
      configFile: false,
      root: rootDir,
      logLevel: "warn",
      build: {
        outDir,
        emptyOutDir: false,
        target: "es2022",
        minify: "esbuild",
        sourcemap: false,
        lib: {
          entry: item.entry,
          name: `Zing_${item.name}`,
          formats: [item.format],
          fileName: () => `${item.name}.js`,
        },
        rollupOptions: {
          output: {
            inlineDynamicImports: true,
          },
        },
      },
    });
  }

  // Copy popup HTML & CSS and crisp Zing icons
  fs.copyFileSync(
    path.join(rootDir, "src", "popup", "popup.html"),
    path.join(outDir, "popup.html")
  );
  fs.copyFileSync(
    path.join(rootDir, "src", "popup", "popup.css"),
    path.join(outDir, "popup.css")
  );
  if (!fs.existsSync(icon32Src)) {
    throw new Error(`Missing required extension icon: ${icon32Src}`);
  }
  fs.copyFileSync(icon32Src, path.join(outDir, "icons", "32.png"));

  if (!fs.existsSync(icon128Src)) {
    throw new Error(`Missing required extension icon: ${icon128Src}`);
  }
  fs.copyFileSync(icon128Src, path.join(outDir, "icons", "128.png"));

  fs.writeFileSync(
    path.join(outDir, "manifest.json"),
    JSON.stringify(buildExtensionManifest(target), null, 2)
  );
  console.log(`Built @zing/extension (${target}) -> ${outDir}`);
}

const arg = process.argv[2] ?? "all";
if (arg === "chrome" || arg === "firefox") {
  await buildTarget(arg);
} else {
  await buildTarget("chrome");
  await buildTarget("firefox");
}
