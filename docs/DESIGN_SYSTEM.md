# Zing — UI & Motion Design System

Zing pairs native Windows 11 DWM material integration with precision monochrome typography and 60–144 Hz GPU-composited motion. Every visual decision serves two non-negotiable goals: **instantaneous readability of dense live telemetry** and **near-zero WebView2 GPU/CPU overhead**.

---

## 1. Theme & Native Window Material

### 1.1 Theme Modes (`dark` | `light` | `system`)
- **Default**: `system` (tracks `prefers-color-scheme` and synchronizes Win32 `DWMWA_USE_IMMERSIVE_DARK_MODE` (`20`) **before** first window show so there is never a white startup flash).
- Root `<html>` carries `data-theme="dark"` or `data-theme="light"` and `data-backdrop="mica" | "acrylic" | "solid"`.

### 1.2 Hardware-Composited Backdrop Hierarchy
| OS / Environment | Primary Window Backdrop | Corner Geometry | Fallback Trigger |
| :--- | :--- | :--- | :--- |
| **Windows 11 (`Build >= 22000`)** | Native DWM **`Mica`** (`DWMSBT_MAINWINDOW` via `window-vibrancy::apply_mica`) | Native `DWMWCP_ROUND` (`8 px` DWM hardware anti-aliased corners + native shadow) | Falls back to `solid` automatically when Windows *Transparency effects* are off or user selects *Solid Performance Mode*. |
| **Windows 11 Popout / Drop Basket** | `DWMSBT_TRANSIENTWINDOW` (Desktop Acrylic) or `Mica Alt` | `DWMWCP_ROUND` (`DWMWCP_ROUNDSMALL` on compact dialogs) | Falls back to `solid` surface token on Battery Saver. |
| **Windows 10 (`Build < 22000`)** | Fast DWM Acrylic (`apply_acrylic` with low-noise tint) or crisp **Solid** (`#09090B` / `#FAFAFA`) | Custom border (`1px solid var(--border-window)`) | Defaults to **Solid** if GPU compositing / DWM transparency is disabled, avoiding Windows 10's buggy legacy `SetWindowCompositionAttribute` drag lag. |

### 1.3 Strict CSS Performance Budget
1. **NO full-window or panel-wide CSS `backdrop-filter`.** Because DWM composites `Mica` directly in the desktop window manager at zero WebView2 cost, `<html>` and `<body>` are `background: transparent` while structural panes use semi-translucent solid RGBA fills (`var(--surface-panel)`).
2. **Scoped `backdrop-filter: blur(12px)` budget**: Allowed **only** on transient floating overlays (`ContextMenu`, `DropdownPopover`, `Toast`, `CommandPalette`) whose bounding box is `<= 380 px × 480 px` and max 1 active instance at a time.
3. **`contain: strict` / `contain: layout paint`**: Applied to the virtualized download table viewport and individual `44 px` rows so live progress ticks never trigger full-document layout recalculation.

---

## 2. Color Tokens & Neutral Graphite Accent System

### 2.1 Surface & Neutral Palette (Zinc Monochrome Base)

| Semantic Token | Dark Mode (`data-theme="dark"`) | Light Mode (`data-theme="light"`) | Usage |
| :--- | :--- | :--- | :--- |
| `--bg-canvas` | `transparent` (Mica) / `#09090B` (Solid) | `transparent` (Mica) / `#FAFAFA` (Solid) | Root window background |
| `--surface-sidebar` | `rgba(18, 18, 21, 0.52)` | `rgba(244, 244, 246, 0.58)` | Left navigation & queues rail |
| `--surface-main` | `rgba(12, 12, 14, 0.72)` | `rgba(255, 255, 255, 0.76)` | Primary table & content well |
| `--surface-elevated` | `rgba(24, 24, 28, 0.92)` | `rgba(255, 255, 255, 0.94)` | Popovers, modals, inspector cards |
| `--surface-row-hover` | `rgba(255, 255, 255, 0.04)` | `rgba(9, 9, 11, 0.035)` | Table row hover |
| `--surface-row-selected` | `var(--accent-soft)` | `var(--accent-soft)` | Selected download row(s) |
| `--border-subtle` | `rgba(255, 255, 255, 0.07)` | `rgba(9, 9, 11, 0.08)` | Hairline row/section dividers |
| `--border-strong` | `rgba(255, 255, 255, 0.14)` | `rgba(9, 9, 11, 0.16)` | Inputs, active cards, modal frame |
| `--text-primary` | `#FAFAFA` (Zinc 50) | `#09090B` (Zinc 950) | Filenames, primary values |
| `--text-secondary` | `#A1A1AA` (Zinc 400) | `#52525B` (Zinc 600) | Metadata, domains, inactive labels |
| `--text-muted` | `#71717A` (Zinc 500) | `#71717A` (Zinc 500) | Timestamps, placeholders, disabled |

### 2.2 Accent System (Default: Neutral Graphite Grey `#71717A`)

Zing ships with an understated, industrial **Neutral Graphite Grey (`#71717A`)** default accent rather than loud consumer neon—giving the app the calm precision of a pro engineering instrument while allowing instant personalization via **Settings -> Appearance -> Accent Color**.

#### Semantic Accent Custom Properties
Every interactive highlight, active indicator, primary CTA, and progress bar reads **exclusively** from four runtime-computed CSS custom properties:

```css
:root {
  /* Default: Neutral Graphite (#71717A base with optical contrast adaptation) */
  --accent: #A1A1AA;                        /* Dark mode optically lifted from #71717A for >= 7:1 contrast on dark Mica; #52525B / #71717A in Light mode */
  --accent-raw: #71717A;                    /* Canonical user-selected swatch hex */
  --accent-soft: rgba(113, 113, 122, 0.18); /* Selected row tint, active badge background */
  --accent-contrast: #09090B;               /* Foreground icon/text atop solid `--accent` buttons (auto-computed via WCAG APCA/YIQ luminance) */
  --accent-glow: rgba(161, 161, 170, 0.24); /* Subtle 1px focus ring & active transfer shimmer */
}

[data-theme="light"] {
  --accent: #52525B;                        /* Crisp Graphite step in Light mode so fills & text hit >= 6.8:1 contrast against white Mica */
  --accent-raw: #71717A;
  --accent-soft: rgba(113, 113, 122, 0.13);
  --accent-contrast: #FAFAFA;
  --accent-glow: rgba(113, 113, 122, 0.20);
}
```

#### Curated Swatches + Custom `#RRGGBB` Picker
Users can pick from 7 calibrated presets or enter any custom `#RRGGBB` hex value:
1. **Graphite (Default)**: `#71717A`
2. **Cobalt**: `#3B82F6`
3. **Iris Violet**: `#8B5CF6`
4. **Emerald**: `#10B981`
5. **Amber**: `#F59E0B`
6. **Rose**: `#F43F5E`
7. **Cyan**: `#06B6D4`

**Dynamic Luminance Derivation Formula (Custom Hex Input)**:
When a user enters custom hex `(R, G, B)`:
- Compute relative sRGB luminance $L = 0.2126 R_{lin} + 0.7152 G_{lin} + 0.0722 B_{lin}$.
- Clamp lightness in OKLCH (`L_oklch` into `[0.58, 0.82]` in Dark mode, `[0.38, 0.62]` in Light mode) to derive `--accent` so ultra-dark `#050505` or ultra-pale `#FFFFEE` inputs remain legible against surfaces.
- Set `--accent-contrast` to `#09090B` if adjusted $L > 0.42$, else `#FAFAFA`.
- Set `--accent-soft` to `color-mix(in oklch, var(--accent) 16%, transparent)`.
- Set `--accent-glow` to `color-mix(in oklch, var(--accent) 28%, transparent)`.

### 2.3 Semantic State Colors (Orthogonal to Accent)
- **Downloading**: `var(--accent)` (primary transfer bar & active badge)
- **Probing / Merging / Scanning**: `#38BDF8` (Sky 400Dark / `#0284C7` Sky 600Light — indeterminate/stage shimmer)
- **Completed**: `#22C55E` (Green 500Dark / `#16A34A` Green 600Light — subtle dot/icon only, rows stay calm monochrome)
- **Paused / Queued**: `#71717A` (Zinc 500 muted fill)
- **Warning / Link Refresh Armed**: `#F59E0B` (Amber 500)
- **Error**: `#EF4444` (Red 500Dark / `#DC2626` Red 600Light)

---

## 3. Typography & Zero-Jitter Telemetry Formatting

### 3.1 Self-Hosted Variable Fonts (100% Offline, Identical Win10/Win11 Metrics)
- **Primary UI Sans**: **`Inter Variable`** (`@fontsource-variable/inter`, bundled `.woff2` `wght 400..700`, optical size enabled).
- **Telemetry & Numeric Mono**: **`JetBrains Mono Variable`** (`@fontsource-variable/jetbrains-mono`, bundled `.woff2` `wght 400..600`, ligatures disabled via `font-variant-ligatures: none`).
- Zero external font requests; `@font-face` uses `font-display: block` on local `asset://` / bundled Vite chunks so layout never reflows after boot.

### 3.2 Mandatory `tabular-nums` Rule
Every live numeric surface **must** apply the `.font-telemetry` utility:
```css
.font-telemetry {
  font-family: "JetBrains Mono Variable", monospace;
  font-variant-numeric: tabular-nums lining-nums slashed-zero;
  font-feature-settings: "tnum" 1, "lnum" 1, "zero" 1, "calt" 0;
  letter-spacing: -0.02em;
}
```
Required on:
- Transfer speeds (`118.4 MB/s`, `0.0 KB/s`)
- Byte counters & totals (`2.14 GB / 4.50 GB`)
- Percentages (`64.8%`)
- ETAs & durations (`00:04:19`, `--:--`)
- Connection counts (`8/8`, `16/32`)
- Checksums, HTTP status codes, and byte-range offsets (`0x00000000–0x23FF0000`)

**Fixed-Width Formatting Convention**:
- Speeds always format with `1` decimal place for `MB/s` and `GB/s` (`14.2 MB/s`), `0` decimals for `KB/s` (`842 KB/s`).
- Progress percentages always format to `1` decimal place (`04.2%` or right-aligned fixed `5ch` container `64.2%`) so column alignment never shifts during 60 Hz updates.

### 3.3 Type Scale

| Token | Font | Size / Line-Height | Weight | Tracking | Usage |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `title-md` | Inter | `15px / 20px` | `600` | `-0.015em` | Dialog titles, view headers |
| `body-md` | Inter | `13px / 18px` | `500` | `-0.008em` | Download filenames, primary controls |
| `body-sm` | Inter | `12px / 16px` | `400` | `0em` | Secondary labels, sidebar items, menus |
| `caption` | Inter | `11px / 14px` | `500` | `+0.02em` | Column headers, section caps, shortcuts |
| `mono-lg` | JetBrains Mono | `16px / 20px` | `600` | `-0.03em` | Global header speed readout, Drop Basket readout |
| `mono-sm` | JetBrains Mono | `12px / 16px` | `500` | `-0.02em` | Row speed, size, ETA, percentage |
| `mono-xs` | JetBrains Mono | `11px / 14px` | `400` | `-0.01em` | Segment byte ranges, SHA-256 hashes, headers |

---

## 4. Liquid Motion & GPU Animation Rules

All interactive motion is powered by `motion` (`motion/react`) under strict compositor-only constraints.

### 4.1 Canonical Physics Curves

| Curve Name | Config | Duration Eq. | Applied To |
| :--- | :--- | :--- | :--- |
| **`springSnappy`** | `{ type: "spring", stiffness: 520, damping: 38, mass: 0.8 }` | `~180 ms` | Shared `layoutId` pills (sidebar category, filter tabs), button press feedback, toggle switches |
| **`springSilk`** | `{ type: "spring", stiffness: 360, damping: 34, mass: 1.0 }` | `~260 ms` | Inspector bottom/right drawer slide, modal entrance (`scale: 0.96 -> 1, opacity: 0 -> 1`), queue sheet |
| **`springDrop`** | `{ type: "spring", stiffness: 440, damping: 26, mass: 0.7 }` | `~220 ms` | Floating Drop Basket hover expansion (`scale: 1.04`) & URL drop-accept pulse |
| **`easeExit`** | `{ duration: 0.12, ease: [0.32, 0, 0.67, 0] }` | `120 ms` | Menu/popover dismissal (exits are always fast & crisp, never bouncy) |

### 4.2 Compositor-Only Property Enforcement
1. **ONLY animate `transform` (`translate3d`, `scale`, `scaleX`, `scaleY`) and `opacity`.**
2. **NEVER animate `width`, `height`, `left`, `top`, `padding`, `border-radius` (without FLIP `layout`), or `box-shadow` spread** on repeating list rows or progress indicators.
3. **Shared-Element Indicators (`layoutId`)**:
   - Sidebar active category background pill (`layoutId="sidebar-active-pill"`).
   - Status filter bar indicator (`All`, `Downloading`, `Queued`, `Completed`, `Unfinished` — `layoutId="status-filter-pill"`).
   - Inspector Drawer tab indicator (`Segments`, `Headers & Log`, `Options` — `layoutId="inspector-tab-indicator"`).

### 4.3 Smooth Interpolated Progress & Multi-Segment Bars
Even though IPC delivers snapshots at `30 Hz` (`33.3 ms`), Zing renders progress bars smoothly at native monitor refresh rate (`60 Hz` / `120 Hz` / `144 Hz`) **without triggering React state re-renders on every animation frame**:
- **Row Progress Bar (`1 DOM node`)**: A full-width track containing a child fill layer with `width: 100%; transform-origin: 0 50%; will-change: transform`. A lightweight `requestAnimationFrame` controller updates `element.style.transform = \`scaleX(\${lerpedRatio})\`` using frame-rate-independent exponential smoothing:
  $$\alpha = 1 - e^{-18 \cdot \Delta t}$$
  snapping immediately on state transitions (`Completed` -> `scaleX(1)`).
- **Inspector 32-Segment Strip (`<canvas>` 2D crisp HiDPI strip)**: Rather than mounting 32–64 rapidly mutating DOM nodes when inspecting a high-connection download, the Inspector's detailed segment map renders to a single `devicePixelRatio`-scaled `<canvas>` (`height: 14px`, crisp `1px` gaps, rounded outer clip), interpolating each active segment's `downloaded_bytes` edge smoothly between ticks.

### 4.4 `prefers-reduced-motion: reduce` Support
Checked automatically via `useReducedMotion()` and overridable in `Settings -> Appearance -> Motion`:
- Replaces all spring `translate`/`scale` transitions with instant `opacity` crossfades (`duration: 0.08s`).
- Disables `layoutId` sliding physics (instant indicator jump).
- Disables indeterminate shimmer sweeps and Drop Basket hover bounce while keeping progress `scaleX` accurate.

---

## 5. Core Surface Layouts & Density Specs

### 5.1 Main Window (`min: 860×540`, default: `1080×680`)
- **Custom Titlebar (`38 px`)**: Drag region (`data-tauri-drag-region`), Zing wordmark, compact Quick-URL Paste input (`Ctrl+N`), Global Speed Pill (`mono-sm`, click to toggle Speed Limiter popover), native-styled Minimize / Maximize / Close (`46×38 px` hit targets matching Windows 11 caption geometry; Close turns `#E81123` on hover).
- **Left Sidebar (`200 px`, collapsible to `56 px`)**:
  - Status views (`All`, `Active`, `Unfinished`, `Completed`)
  - Categories (`Compressed`, `Documents`, `Music`, `Programs`, `Video`)
  - Named Queues (`Main Queue`, `Scheduled`, `+ New Queue`) with live running dot.
- **Action Toolbar (`44 px`)**: `+ Add URL`, `Resume`, `Pause`, `Stop All`, `Delete`, `Scheduler`, `Grabber`, search filter (`Ctrl+F`), and Theme/Settings button.
- **Virtualized Download List (`48 px` compact row height)**:
  - File-type vector badge (`28×28 px` monochrome Lucide icon tinted subtle category neutral)
  - Filename (`body-md`, middle-ellipsis truncation preserving file extension `.iso` / `.mp4`!) + subtle inline `scaleX` progress bar (`3 px` height)
  - Columns: `Size` (`mono-sm`), `Status / %` (`mono-sm`), `Speed` (`mono-sm`), `ETA` (`mono-sm`), `Queue` (`caption`).
- **Collapsible Bottom Inspector Drawer (`220 px` default height)**: Opens on double-click or `Space` to display the live 32-segment `<canvas>` map, individual worker speeds, sanitized HTTP request/response trace, and per-download speed/connection sliders.

### 5.2 Floating Drop Basket (`128×44 px` pill)
- Borderless DWM-rounded `alwaysOnTop` tool window (`WS_EX_TOOLWINDOW`), position persisted across monitors.
- Displays Zing glyph + live `global_bps` (`mono-sm`, e.g. `94.2 MB/s` or `IDLE` when `0`) + bottom `2 px` accent progress hairline.
- Dragging any browser link, selected text containing URLs, or `.ef2`/`.txt` file onto the pill expands it slightly (`springDrop`), highlights `--accent-glow`, and dispatches directly to `download.add` (or opens *Add Download* according to user preference).
- Right-click opens a compact native/overlay menu (`Open Zing`, `Paste URL`, `Speed Limit`, `Pause All`, `Hide Basket`).
