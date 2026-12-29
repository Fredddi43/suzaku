<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="crates/phoenix-desktop/assets/suzaku-icon-dark-256.png">
  <source media="(prefers-color-scheme: light)" srcset="crates/phoenix-desktop/assets/suzaku-icon-256.png">
  <img alt="Suzaku" src="crates/phoenix-desktop/assets/suzaku-icon-256.png" width="76" height="76">
</picture>

# Suzaku

**A fast, local-first media organizer and viewer for libraries of 1M+ files.**<br>
Built in Rust with local AI search, in-place Eagle library support and native mobile apps.

## Download Suzaku

<p align="center">
  <a href="https://get.microsoft.com/installer/download/9NDL6WX7CZ6B"><img src="website/assets/install/download-microsoft-store.svg" width="294" alt="Get Suzaku from Microsoft Store"></a>
  <a href="https://apps.apple.com/app/id6844010636"><img src="website/assets/install/download-app-store.svg" width="240" alt="Download on the App Store for iPhone and iPad"></a>
</p>

<p align="center">
  <a href="https://github.com/Fredddi43/suzaku/releases/latest/download/suzaku-windows-x86_64.msi"><img src="website/assets/install/download-windows.svg" width="164" alt="Download for Windows (x64 MSI)"></a>
  <a href="https://github.com/Fredddi43/suzaku/releases/download/v0.1.3/Suzaku-0.1.3-macos-arm64.dmg"><img src="website/assets/install/download-macos.svg" width="164" alt="Download for macOS (Apple Silicon DMG)"></a>
  <a href="https://github.com/Fredddi43/suzaku/releases/latest/download/suzaku-linux-x86_64.AppImage"><img src="website/assets/install/download-linux.svg" width="164" alt="Download for Linux (x64 AppImage)"></a><br>
  <a href="https://github.com/Fredddi43/suzaku/releases/download/v0.1.3/Suzaku-0.1.3.ipa"><img src="website/assets/install/download-ios.svg" width="164" alt="Download for iPhone and iPad (IPA)"></a>
  <a href="https://github.com/Fredddi43/suzaku/releases/download/v0.1.3/Suzaku-0.1.3.apk"><img src="website/assets/install/download-android.svg" width="164" alt="Download for Android (ARM64 APK)"></a>
</p>

**[All downloads & checksums](https://github.com/Fredddi43/suzaku/releases/latest)** · [Windows portable ZIP](https://github.com/Fredddi43/suzaku/releases/latest/download/suzaku-windows-x86_64.zip) · [Linux ARM64 AppImage](https://github.com/Fredddi43/suzaku/releases/latest/download/suzaku-linux-aarch64.AppImage) · [More installers](#downloads)

**Windows** · [Microsoft Store](https://apps.microsoft.com/detail/9NDL6WX7CZ6B) · [Download the signed Store installer](https://get.microsoft.com/installer/download/9NDL6WX7CZ6B) · `winget install --id 9NDL6WX7CZ6B --source msstore --exact`

**Suzaku Clipper**

<p align="center">
  <a href="https://chromewebstore.google.com/detail/suzaku-clipper/fllbbkeecmpkjfdpfjkbaklhfclpebhn"><img src="website/assets/install/chrome-web-store.png" width="212" alt="Suzaku Clipper on the Chrome Web Store"></a>
  <a href="https://microsoftedge.microsoft.com/addons/detail/clmdefoepemipoogookdoacbpbpbcjid"><img src="website/assets/install/edge-add-ons.png" width="226" alt="Get Suzaku Clipper from Microsoft Edge"></a>
  <a href="https://addons.mozilla.org/en-US/firefox/addon/suzaku-clipper/"><img src="website/assets/install/firefox-add-ons.png" width="172" alt="Get Suzaku Clipper for Firefox"></a>
  <a href="https://apps.apple.com/app/id6844010636"><img src="website/assets/install/download-app-store.svg" width="180" alt="Safari Clipper for iPhone and iPad on the App Store"></a>
</p>

<p align="center">Safari for iPhone and iPad is included with Suzaku. <a href="https://github.com/Fredddi43/suzaku/tree/main/extensions/safari-macos">Set up Safari for Mac manually</a></p>

**[Official plugins ↗](https://github.com/Fredddi43/suzaku-plugins)** · [Source code](https://github.com/Fredddi43/suzaku) · [Website](https://fredddi43.github.io/suzaku/) · [Docs & Guides](#documentation) · [Features](#feature-highlights) · [Build from Source](#build-from-source) · [Contributing](CONTRIBUTING.md)

[![CI](https://github.com/Fredddi43/suzaku/actions/workflows/ci.yml/badge.svg)](https://github.com/Fredddi43/suzaku/actions/workflows/ci.yml)
[![License: AGPL-3.0-only](https://img.shields.io/badge/license-AGPL--3.0--only-blue.svg)](LICENSE)
[![Latest Release](https://img.shields.io/github/v/release/Fredddi43/suzaku?label=release)](https://github.com/Fredddi43/suzaku/releases)
[![GitHub downloads](https://img.shields.io/github/downloads/Fredddi43/suzaku/total?label=downloads&color=15966e)](https://github.com/Fredddi43/suzaku/releases/latest)
[![Website](https://img.shields.io/badge/website-suzaku-E04A2A.svg)](https://fredddi43.github.io/suzaku/)
[![GitHub Stars](https://img.shields.io/github/stars/Fredddi43/suzaku?style=flat)](https://github.com/Fredddi43/suzaku/stargazers)
[![Rust Edition 2024](https://img.shields.io/badge/rust-edition%202024-DEA584.svg)](Cargo.toml)

</div>

---

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/suzaku-desktop-dark.webp">
    <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/suzaku-desktop-light.webp">
    <img alt="Suzaku Desktop browsing a large media library" src="docs/screenshots/suzaku-desktop-dark.webp" width="100%">
  </picture>
</p>

<details>
<summary><strong>More Screenshots: Full-Bleed Media Viewer & Mobile Companion (iOS & Android)</strong></summary>
<p align="center">
  <img alt="Suzaku Desktop full-bleed media viewer and inspector" src="docs/screenshots/suzaku-desktop-viewer.webp" width="100%">
</p>
<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/suzaku-mobile-dark.webp">
    <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/suzaku-mobile-light.webp">
    <img alt="Suzaku Mobile companion browsing library grid" src="docs/screenshots/suzaku-mobile-dark.webp" width="300">
  </picture>
</p>
</details>

---

## Downloads

<p align="center">
  <a href="https://get.microsoft.com/installer/download/9NDL6WX7CZ6B"><img src="website/assets/install/download-microsoft-store.svg" width="294" alt="Get Suzaku from Microsoft Store"></a>
  <a href="https://apps.apple.com/app/id6844010636"><img src="website/assets/install/download-app-store.svg" width="240" alt="Download on the App Store for iPhone and iPad"></a>
</p>

<p align="center">
  <a href="https://github.com/Fredddi43/suzaku/releases/latest/download/suzaku-windows-x86_64.msi"><img src="website/assets/install/download-windows.svg" width="164" alt="Download for Windows (x64 MSI)"></a>
  <a href="https://github.com/Fredddi43/suzaku/releases/download/v0.1.3/Suzaku-0.1.3-macos-arm64.dmg"><img src="website/assets/install/download-macos.svg" width="164" alt="Download for macOS (Apple Silicon DMG)"></a>
  <a href="https://github.com/Fredddi43/suzaku/releases/latest/download/suzaku-linux-x86_64.AppImage"><img src="website/assets/install/download-linux.svg" width="164" alt="Download for Linux (x64 AppImage)"></a><br>
  <a href="https://github.com/Fredddi43/suzaku/releases/download/v0.1.3/Suzaku-0.1.3.ipa"><img src="website/assets/install/download-ios.svg" width="164" alt="Download for iPhone and iPad (IPA)"></a>
  <a href="https://github.com/Fredddi43/suzaku/releases/download/v0.1.3/Suzaku-0.1.3.apk"><img src="website/assets/install/download-android.svg" width="164" alt="Download for Android (ARM64 APK)"></a>
</p>

<p align="center">
  <a href="https://fredddi43.github.io/suzaku/#feather"><img src="website/assets/install/feather.svg" alt="Add to Feather" width="164"></a>
  <a href="https://fredddi43.github.io/suzaku/#sidestore"><img src="website/assets/install/sidestore.svg" alt="Add to SideStore" width="164"></a>
  <a href="https://fredddi43.github.io/suzaku/#altstore"><img src="website/assets/install/altstore.svg" alt="Add to AltStore" width="164"></a>
  <a href="https://fredddi43.github.io/suzaku/#obtainium"><img src="website/assets/install/obtainium.svg" alt="Add to Obtainium" width="164"></a>
</p>

<p align="center">
  <a href="docs/guides/getting-started.md#linux"><img src="website/assets/install/linux.svg" width="158" alt="Linux downloads"></a>
  <a href="https://fredddi43.github.io/suzaku/suzaku.flatpakref"><img src="website/assets/install/flatpak.svg" width="158" alt="Install with Flatpak"></a>
  <a href="https://fredddi43.github.io/suzaku/suzaku.sources"><img src="website/assets/install/apt.svg" width="158" alt="Install with APT"></a>
  <a href="docs/guides/getting-started.md#homebrew"><img src="website/assets/install/homebrew.svg" width="158" alt="Install with Homebrew"></a>
</p>

<p align="center">
  <a href="https://github.com/Fredddi43/suzaku/releases/latest/download/suzaku-winget.zip"><img src="website/assets/install/winget.svg" width="158" alt="Download the WinGet manifests"></a>
  <a href="https://github.com/Fredddi43/suzaku/releases/latest/download/suzaku.json"><img src="website/assets/install/scoop.svg" width="158" alt="Download the Scoop manifest"></a>
  <a href="https://github.com/Fredddi43/suzaku/releases/download/v0.1.3/suzaku.0.1.3.nupkg"><img src="website/assets/install/chocolatey.svg" width="158" alt="Install with Chocolatey"></a>
</p>

**Windows package managers** · [WinGet setup](docs/guides/getting-started.md#winget) · [Install with Scoop](docs/guides/getting-started.md#scoop) · [Chocolatey setup](docs/guides/getting-started.md#chocolatey)

[Installation instructions](docs/guides/getting-started.md#1-install) cover each package manager. On iPhone or iPad, you can also copy the [source URL](https://fredddi43.github.io/suzaku/altstore-source.json) into Feather, SideStore or AltStore Classic. On Android, add this repository to Obtainium or import the [configuration file](https://fredddi43.github.io/suzaku/obtainium-config.json).

| Platform | Package / Distribution | Link |
| --- | --- | --- |
| **macOS** (Apple Silicon, 13+) | Open the disk image and drag **Suzaku.app** to Applications. | [Download DMG](https://github.com/Fredddi43/suzaku/releases/download/v0.1.3/Suzaku-0.1.3-macos-arm64.dmg) |
| **Windows** (x64) | Microsoft signs and updates the Store MSIX. The standalone MSI supports all users or just you. | [Microsoft Store](https://apps.microsoft.com/detail/9NDL6WX7CZ6B) · [Signed Store installer](https://get.microsoft.com/installer/download/9NDL6WX7CZ6B) · [Windows MSI](https://github.com/Fredddi43/suzaku/releases/latest/download/suzaku-windows-x86_64.msi) · [Portable ZIP](https://github.com/Fredddi43/suzaku/releases/latest/download/suzaku-windows-x86_64.zip) |
| **Linux** (x64 and ARM64) | AppImage, Flatpak, Debian, desktop archives and CLI-only archives | [x64 AppImage](https://github.com/Fredddi43/suzaku/releases/latest/download/suzaku-linux-x86_64.AppImage) · [ARM64 AppImage](https://github.com/Fredddi43/suzaku/releases/latest/download/suzaku-linux-aarch64.AppImage) · [Flatpak installer](https://fredddi43.github.io/suzaku/suzaku.flatpakref) · [APT setup](docs/guides/getting-started.md#linux) |
| **iOS** (iPhone & iPad) | App Store ($3.99 one-time in the US, includes Safari Clipper) · Free Feather / SideStore / AltStore Classic & source builds | [View on the App Store](https://apps.apple.com/app/id6844010636) · [Download IPA](https://github.com/Fredddi43/suzaku/releases/download/v0.1.3/Suzaku-0.1.3.ipa) · [AltStore Source JSON](https://fredddi43.github.io/suzaku/altstore-source.json) |
| **Android** (8.0+, arm64) | Free signed `.apk` via GitHub Releases / Obtainium | [Download APK](https://github.com/Fredddi43/suzaku/releases/download/v0.1.3/Suzaku-0.1.3.apk) · [Obtainium Config](https://fredddi43.github.io/suzaku/obtainium-config.json) |
| **Safari (macOS 13+)** | Free **Suzaku Clipper for Safari** (Mac App Store review pending) | [`extensions/safari-macos/`](extensions/safari-macos/) |
| **Chrome / Brave / Chromium** | Free **Suzaku Clipper** (Manifest V3) | [Chrome Web Store](https://chromewebstore.google.com/detail/suzaku-clipper/fllbbkeecmpkjfdpfjkbaklhfclpebhn) · [Manual setup](extensions/browser/README.md) |
| **Microsoft Edge** | Free **Suzaku Clipper** | [Get it from Microsoft Edge Add-ons](https://microsoftedge.microsoft.com/addons/detail/clmdefoepemipoogookdoacbpbpbcjid) |
| **Firefox** (128+) | Free **Suzaku Clipper** (AMO) | [Firefox Add-ons](https://addons.mozilla.org/en-US/firefox/addon/suzaku-clipper/) · [Manual setup](extensions/browser/README.md#loading-in-firefox-128) |

> **Pricing & open-source note:** Suzaku Desktop (Windows, macOS, Linux), Android, Chrome/Firefox/Edge extensions, **macOS Safari Clipper**, Feather/SideStore/AltStore Classic sideloads, and building from source are **100% free**. The iOS App Store build is a **$3.99 USD one-time purchase** (no subscription, no IAP, includes the iOS/iPadOS Safari Web Extension) that directly supports ongoing open-source development.

**Desktop updates** are on by default for the MSI, macOS app, AppImages and direct portable downloads. Microsoft Store, Scoop, APT and Flatpak manage their own updates. Suzaku checks GitHub daily, verifies the signed release information and package checksum, and installs the update when you quit. Use **Settings → General → Software updates** to turn this off or check manually. [How updates work](docs/guides/getting-started.md#desktop-updates)

> **Mobile companion note:** Suzaku Mobile pairs with Suzaku Desktop over your local network or private VPN/Tailscale via QR code and also includes a built-in demo library so you can explore the app before pairing.

---

## Why Suzaku?

Suzaku (朱雀, Japanese for phoenix) was built primarily as a **daily media organizer and high-speed viewer** to solve two problems that hit existing media managers:

1. **Performance on large libraries:** Electron-based managers slow down, burn gigabytes of RAM, and stall on folder switches once a library grows past tens of thousands of files. Suzaku is written in native **Rust** with a GPU-accelerated UI (Metal / DirectX 12 / Vulkan), **SQLite WAL with covering indexes**, and **in-RAM Roaring bitmaps**, keeping 1M+ file collections responsive from launch to scrolling and filtering.
2. **Better local-first AI capabilities:** Run local **WD v3 ONNX auto-tagging** (via plugin), **local vision image descriptions**, and a tool-calling **AI Library Assistant** with reviewable ChangeSets and one-click Undo — backed by local `llama.cpp` / Ollama / LM Studio or 20+ bring-your-own providers, with API keys kept in your OS keychain and zero cloud lock-in.

### Comparison

| Capability | Suzaku | Eagle | PureRef | Cloud DAMs |
| --- | :---: | :---: | :---: | :---: |
| **Open source (`AGPL-3.0-only`)** | Yes | No | No | Rarely |
| **Native Rust + GPU desktop engine (Metal / DX12 / Vulkan)** | Yes | Electron | Qt | Web |
| **Windows, macOS & Linux desktop** | Yes | Win / macOS | Yes | Web |
| **1.5M+ item library scale (SQLite WAL + Roaring bitmaps)** | Yes | Slows at scale | Board-only | Subscription |
| **Non-destructive Eagle `.library` adopt & previewed sync** | Yes | Native | No | No |
| **PureRef-style moodboards + full library DAM** | Yes | No | Boards only | Rare |
| **Native iOS & Android companion (LAN / offline pinning)** | Yes | No | No | Cloud-only |
| **Local ONNX auto-tagging + bring-your-own AI provider** | Yes | Plugin | No | Vendor cloud |
| **Sandboxed WebAssembly plugins** | Yes | JS plugins | No | Varies |
| **Zero account / zero telemetry** | Yes | License check | License check | No |

---

## Feature Highlights

- **Built for massive libraries (1.5M+ files):** Pure Rust core (`phoenix-index` + SQLite WAL + Roaring bitmaps) paired with the GPU-accelerated Rune desktop UI (Metal on macOS, DX12 on Windows, Vulkan on Linux) keeps scrolling, filtering, and search responsive on huge collections — including **hierarchical parent-child tags** (`tag:` recursive matching and `exact_tag:`), **on-device OCR** (Apple Vision on macOS, Windows OCR on Windows, Tesseract on Linux), and **GPS EXIF indexing** (`has:gps`, `bbox:`).
- **Non-destructive Eagle `.library` adoption & outgoing sync:** Adopt existing Eagle libraries in place without copying gigabytes of originals (`<library>/suzaku/` holds Suzaku's own index and data; keep the working database on a local SSD with portable snapshots for external drives). Preview and write edits back with `Sync to Another App… → Eagle` and automatic backups.
- **Moodboards & visual reference workflows:** Arrange spatial moodboards (`Boards`) with standalone sticky notes, per-card opacity, PNG & single-page PDF export, and Always-on-Top / window-opacity / click-through overlay mode (not supported on Linux Wayland) — alongside justified/masonry/grid views, smart folders, color-palette search, perceptual similarity & BLAKE3 exact deduplication, and side-by-side comparison.
- **Precision video study:** Variable playback speed, A–B repeat loops, frame-by-frame stepping, picture-in-picture on mobile, and optional Funscript playback (`docs/design/funscript.md`).
- **Creative formats out of the box:** Standard & animated images (PNG, JPEG, WebP, GIF, BMP, TIFF, ICO, SVG), pure-Rust HEIC/HEIF/AVIF decoding, Camera RAW previews (`DNG`, `CR2`, `CR3`, `NEF`, `ARW`, `PEF`, `SRW`, `ORF`, `RW2`, `RAF`), PSD v1 composites, 3D models (`GLB`/glTF 2.0, `OBJ`, `FBX` Binary 7.x & ASCII, `STL`), fonts (`TTF`, `OTF`, `TTC`, `WOFF`, `WOFF2`), PDFs, video (`ffmpeg`/`ffprobe`), and `.url` web bookmarks.
- **Non-destructive edits & undoable history:** Rotate, flip, and crop items without touching originals; export edited copies with preserved ICC profiles and orientation-normalized EXIF.
- **Password-locked folders:** Salted Argon2id folder locks enforced consistently across desktop, daemon, mobile companion, and browser extension boundaries.
- **Local-first AI & WD v3 ONNX auto-tagging** · Tag images on your device with the [WD v3 plugin](https://github.com/Fredddi43/suzaku-plugins). Connect to a local model through `llama.cpp`, Ollama or LM Studio, or choose a remote provider. API keys stay in the OS keychain.
- **Sandboxed WASM plugin ecosystem:** Extend Suzaku with sandboxed WebAssembly modules (`wasmi`), themes, actions, and managed background jobs via the in-app Plugin Store and [Community Plugin Registry](registry/README.md).
- **Zero-config browser clipper ([`Suzaku Clipper`](extensions/browser/README.md)):** Floating Shadow DOM drag-and-drop collector, batch page image/video saver, area/viewport/full-page screenshots, and one-click bookmarks with automatic local daemon detection (`127.0.0.1:47120`) for Chrome, Edge, Firefox, free macOS Safari ([`extensions/safari-macos/`](extensions/safari-macos/)), and iOS/iPadOS Safari.
- **Native iOS & Android companion:** NitroUI native views with Liquid Glass styling, QR code LAN/Tailscale pairing, offline folder pinning, opt-in automatic Camera Backup (per-album selection, Wi-Fi/charging gates, paired-library verification, and failure diagnostics), iOS Share Extension, iOS/iPadOS Safari Web Extension (`SuzakuSafari`), Android share imports, and offline edit sync.

---

## Plugins

Browse the **[official Suzaku plugins repository](https://github.com/Fredddi43/suzaku-plugins)** for source code, installation instructions, and examples you can adapt or contribute to. It includes the WD v3 auto-tagger, batch tag cleanup, themes, and more.

To install a plugin, open **Settings → Plugins → Plugin Store** in Suzaku Desktop. You can also [browse the directory online](https://fredddi43.github.io/suzaku/plugins.html) or [submit a community plugin](registry/README.md).

## Quick Start

### Using a Desktop Build

On Mac, open the DMG and drag **Suzaku.app** to Applications. The background server and command-line tool are bundled inside the app.

On Windows, run the MSI and open **Suzaku** from the Start menu. In the portable ZIP, keep `suzaku.exe`, `suzakud.exe` and `suzaku-cli.exe` together.

1. **Adopt an existing Eagle library:** Choose **Import from Another App… → Eagle**. Suzaku keeps originals in place and stores its own data under `<library>/suzaku/`. On slow or removable drives, keep the working SQLite database on a local SSD with a portable snapshot inside the library.
2. **Import folders:** Open a destination folder and drag-and-drop directories onto the grid — nested hierarchy and empty folders are preserved, and matching sibling folders are reused.
3. **Inspect & manage originals:** Right-click any item for **Open In…**, **Show in Finder / Explorer / Folder**, or undoable **Move to Trash**.
4. **Sync edits back to Eagle (optional):** Close Eagle first, choose **Sync to Another App… → Eagle**, and review the diff before confirming. See [library storage and Eagle sync](docs/design/library-storage-and-eagle-sync.md).
5. **Pair Suzaku Mobile:** Open **Pair Suzaku Mobile** in Suzaku Desktop, pick a reachable LAN or Tailscale address, and scan the QR code in the mobile app's **Desktop Sync** screen.

---

## Build from Source

### Prerequisites

- **Rust 1.89+** (edition 2024; exact CI toolchain pinned in [`rust-toolchain.toml`](rust-toolchain.toml)) with `rustfmt` and `clippy`.
- **Linux system libraries:** `libxkbcommon-dev`, `libwayland-dev`, `libfontconfig1-dev`, and `mesa-vulkan-drivers` (for software Vulkan headless rendering).
- **Media tools (recommended):** `ffmpeg` and `ffprobe` on `PATH` for video metadata and frame extraction.
- **Mobile (optional):** [Bun](https://bun.sh/), Node.js 22+, Xcode (iOS), Android SDK + JDK (Android).

### Compile & Run

```bash
# Build the entire Rust workspace
cargo build --workspace

# Launch the interactive desktop app
cargo run -p phoenix-desktop

# Render a headless demo scene snapshot (debug build or `rune/tooling` feature)
cargo run -p phoenix-desktop -- --snap desktop.png --scene viewer --size 1100x800 --scale 1
```

### Run Local Checks

```bash
# Rust formatting, lints, and tests
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Browser extension & store packager tests
node --test extensions/browser/tests/*.test.mjs
node --test scripts/test_publish_extensions.mjs
node --test scripts/test_sync_safari_extension_resources.mjs

# Plugin registry validation & tests
node scripts/build_plugin_registry.mjs --validate
node --test scripts/test_plugin_registry.mjs
```

See [`CONTRIBUTING.md`](CONTRIBUTING.md) for mobile, Android, website, and workflow lint commands, and [the CI guide](docs/ci.md) for GitHub-hosted checks and releases.

---

## CLI (`suzaku-cli`) & Background Server (`suzakud`)

### `suzaku-cli`

```bash
suzaku-cli --db /path/to/suzaku.db status
suzaku-cli --db /path/to/suzaku.db storage status
suzaku-cli --db /path/to/suzaku.db --json audit --limit 100
suzaku-cli --db /path/to/suzaku.db query 'ext:png' --limit 10
suzaku-cli --db /path/to/suzaku.db dedupe --max-hamming 6
suzaku-cli --db /path/to/suzaku.db sync-to-eagle --dry-run
suzaku-cli --daemon-url http://127.0.0.1:47120 status
```

Key subcommands: `adopt` (`--link`, `--cache`), `audit`, `storage` (`status`, `migrate`, `set-db-location`, `snapshot`, `restore-snapshot`), `query`, `dedupe`, `sync-to-eagle` (`--dry-run`), `export` (`--mode in-place|copy|hardlink`), and `pair`.

### `suzakud`

```bash
cargo run -p phoenixd -- --db suzaku.db --listen 127.0.0.1:47120
```

- Listens on loopback by default. `/health` is open; RPC (`/rpc`, `/rpc/bin`), MCP (`/mcp`), pairing, and mutating `/api/*` routes require a per-run bearer token (`rpc.token`) even on loopback.
- Enabling LAN access (`--lan` or `server.json`) enforces authentication on all library routes while keeping RPC, MCP, desktop bridge, local-path capture, and permanent trash deletion strictly loopback-only.
- Exposes Eagle-compatible capture and library management endpoints (`/api/item/addFromURL`, `addFromURLs`, `addFromPath`, `addBookmark`, `moveToTrash`, `/api/folder/*`, `/api/tag/*`, `/api/smartFolder/*`) with SSRF protection (public HTTP/HTTPS IPs only, header allowlist, size/timeout caps, credential stripping) and strict extension origin isolation. See [`docs/design/library-api.md`](docs/design/library-api.md).

---

## Architecture Overview

The Rust crates retain their internal `phoenix-*` package names while shipping user-facing `suzaku`, `suzakud`, and `suzaku-cli` binaries.

| Component | Path | Responsibility |
| --- | --- | --- |
| **`suzaku`** | `crates/phoenix-desktop` | GPU-accelerated Rune desktop app (grid, viewer, moodboards, inspector, plugin store) |
| **`suzakud`** | `crates/phoenixd` | Background HTTP/RPC/MCP server and mobile/extension API |
| **`suzaku-cli`** | `crates/phoenix-cli` | CLI for adoption, storage migration, auditing, querying, dedupe, sync, and pairing |
| **`phoenix-core`** | `crates/phoenix-core` | Core domain types, query parser, error model, password lock primitives |
| **`phoenix-db`** | `crates/phoenix-db` | SQLite WAL storage: items, folders, tags, smart folders, boards, op-log & undo |
| **`phoenix-index`** | `crates/phoenix-index` | Bulk index build, incremental updates, Roaring bitmap filtering & ordering |
| **`phoenix-eagle`** | `crates/phoenix-eagle` | Eagle `.library` scanner, parser, exporter, and incremental outgoing sync |
| **`phoenix-media`** | `crates/phoenix-media` | Decoders (RAW, HEIC/AVIF, PSD, 3D, Fonts, SVG, video), thumbnails, palettes, pHash |
| **`phoenix-ai`** | `crates/phoenix-ai` | AI provider registry, streaming chat, vision requests, verified local model downloads |
| **`phoenix-remote`** | `crates/phoenix-remote` | Remote access, QR pairing tickets, and device allowlist |
| **`phoenix-protocol`** | `crates/phoenix-protocol` | Shared RPC protocol types across daemon, desktop, CLI, and mobile |
| **`phoenix-watch`** | `crates/phoenix-watch` | Debounced filesystem watching for watched inbox folders |
| **`phoenix-wasm`** | `crates/phoenix-wasm` | Sandboxed WebAssembly plugin runtime (`wasmi`) |
| **`phoenix-proc`** | `crates/phoenix-proc` | Managed process-tree runner for long-running plugin jobs |
| **`phoenix-crash`** | `crates/phoenix-crash` | Opt-in, allowlist-filtered crash reporting (off by default) |
| **Mobile App** | `mobile/` | Native iOS & Android companion built with NitroUI + React (includes `SuzakuShare` & `SuzakuSafari` iOS extensions) |
| **Browser Extension** | `extensions/browser/` | Zero-dependency Manifest V3 **Suzaku Clipper** for Chrome, Edge, Firefox, and Safari |
| **macOS Safari Extension** | `extensions/safari-macos/` | Free standalone Mac App Store **Suzaku Clipper for Safari** wrapper + extension |

## Documentation

### User Guides

- [**Getting Started**](docs/guides/getting-started.md) — Installing Suzaku, creating or adopting Eagle libraries, importing folders, media viewer, and editing
- [**Large Libraries, Performance & Storage**](docs/guides/large-libraries-and-storage.md) — Scaling to 1M+ files, SSD working databases with portable snapshots, and Eagle outgoing sync
- [**AI Capabilities, Auto-Tagging & Search**](docs/guides/ai-and-search.md) — Local `llama.cpp`/Ollama/LM Studio & BYOK models, reviewable AI Assistant with Undo, vision descriptions, WD v3 ONNX auto-tagging plugin, and multi-facet search
- [**Mobile Companion & Browser Extensions**](docs/guides/mobile-and-extensions.md) — iOS/Android QR pairing over LAN/Tailscale, offline pinning, and Chrome/Edge/Firefox/Safari clippers

### Architecture & Technical Specs

- [Library storage, folder imports, and Eagle sync](docs/design/library-storage-and-eagle-sync.md)
- [Library HTTP & MCP API](docs/design/library-api.md)
- [AI providers and local models](docs/architecture/ai-providers.md)
- [Plugin runner & WASM host](docs/architecture/plugin-runner.md)
- [Video player controls](docs/design/video-player.md) & [Funscript playback](docs/design/funscript.md)
- [Settings file format](docs/architecture/settings-file.md)
- [Continuous integration and releases](docs/ci.md)
- [Code signing policy](docs/release/code-signing-policy.md)

---

## Contributing & Security

- **Contributing:** Read [`CONTRIBUTING.md`](CONTRIBUTING.md) for development setup, test suites, clean-room guidelines, and the Contributor License Agreement (CLA).
- **Security:** Please report vulnerabilities privately via [GitHub Private Security Advisories](https://github.com/Fredddi43/suzaku/security/advisories/new). See [`SECURITY.md`](SECURITY.md) for our security boundaries and disclosure process.
- **Release verification:** Every GitHub release publishes `SHA256SUMS.txt`. See our [Code signing policy](docs/release/code-signing-policy.md) for verification instructions and signing status.

---

## Clean-Room & Trademark Notice

Suzaku is an independent, clean-room open-source project. All interoperability with Eagle `.library` directories operates exclusively on user-owned data files and publicly documented JSON/filesystem layouts, without inspecting or reusing proprietary code, assets, or binaries.

Eagle, PureRef, Apple, App Store, TestFlight, Chrome, Firefox, Microsoft Edge, Android, and other product names are trademarks of their respective owners and are referenced solely for compatibility and distribution clarity.

---

## License

Suzaku's full source code and sideloadable desktop, iOS (`.ipa`), and Android (`.apk`) builds are licensed under the **GNU Affero General Public License v3.0 only** ([`LICENSE`](LICENSE)).

Official storefront builds (such as the Apple App Store, whose terms are incompatible with `AGPL-3.0-only`) may be distributed by the maintainer under commercial/storefront terms to fund ongoing development, as detailed in the lightweight CLA in [`CONTRIBUTING.md`](CONTRIBUTING.md#contributor-license-agreement-cla).
