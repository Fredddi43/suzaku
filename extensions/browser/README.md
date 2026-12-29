# Suzaku Browser Extension (Manifest V3)

Zero-dependency Manifest V3 WebExtension for capturing images, videos, screenshots, and page bookmarks directly into a running **Suzaku** (`suzakud` / `phoenixd`) library from Chrome, Edge, Brave, Firefox, and Safari — with **zero-config local auto-detection** out of the box.

<p align="center">
  <a href="https://chromewebstore.google.com/detail/suzaku-clipper/fllbbkeecmpkjfdpfjkbaklhfclpebhn"><img src="../../website/assets/install/chrome-web-store.png" width="212" alt="Suzaku Clipper on the Chrome Web Store"></a>
  <a href="https://microsoftedge.microsoft.com/addons/detail/clmdefoepemipoogookdoacbpbpbcjid"><img src="../../website/assets/install/edge-add-ons.png" width="226" alt="Get Suzaku Clipper from Microsoft Edge"></a>
  <a href="https://addons.mozilla.org/en-US/firefox/addon/suzaku-clipper/"><img src="../../website/assets/install/firefox-add-ons.png" width="172" alt="Get Suzaku Clipper for Firefox"></a>
  <a href="https://apps.apple.com/app/id6844010636"><img src="../../website/assets/install/download-app-store.svg" width="180" alt="Safari Clipper for iPhone and iPad on the App Store"></a>
</p>

<p align="center">Safari for iPhone and iPad is included with Suzaku. <a href="https://github.com/Fredddi43/suzaku/tree/main/extensions/safari-macos">Set up Safari for Mac manually</a></p>

## Features

- **Zero-config Local Auto-Detection + Optional Remote / LAN Mode**:
  - Automatically detects a local Suzaku Desktop / `suzakud` daemon on `http://127.0.0.1:47120` (with `http://localhost:47120` fallback) with **no access code setup required**.
  - Optional **Remote / LAN Server** mode in **Preferences → Connection Settings** for connecting over LAN or Tailscale using a custom Server URL + Access code (`mobile.token`) with per-origin host permission prompts.
- **In-Page Drag & Drop Floating Collector Overlay** (isolated closed Shadow DOM):
  - Automatically appears when dragging any `<img>`, `<picture>`, `<video>`, media link, or image file on supported pages.
  - **Popup mode (default):** Centered translucent two-pane card with a dashed drop zone + scrollable quick-drop folder list (filterable, recent/default prioritized) + **`+ Create or select folder`** (creates new folders via `POST /api/folder/create`).
  - **Bottom mode:** Compact horizontal drop dock anchored across the bottom of the viewport with quick folder pills + `+ Folder`.
  - **Disabled mode:** Turns off the drag overlay completely.
- **Alt+Right-Click Quick Save** (Option+Right-Click on macOS):
  - Hold `Alt` and right-click any webpage image, video, or media link to save it in one step — even when covered by transparent overlays (via `elementsFromPoint` hit-testing).
  - Honors **Ask where to save** and **Download through the browser**, and falls back to the native browser context menu on non-media targets, editable fields, or modifier chords.
- **Action-First Toolbar Popup & Keyboard Shortcuts**:
  - **Save URL** (`Alt+0`) — saves the active page as a `.url` bookmark with a visible-tab thumbnail, Open Graph / `<meta name="description">` metadata (title, description, site name, and `article:tag` tags), and any highlighted text on the page, stored strictly locally in your Suzaku library.
  - **Batch Save** (`Alt+1`) — scans all images & videos on the active tab with thumbnails, dimensions, type/size filters, select all/none, folder + inline `+ New` folder + tags picker, and chunked saving with per-item result badges.
  - **Capture Area** (`Alt+2`) — drag to capture immediately, or choose two corners in Two-click mode and press Capture. Arrow keys move the selection, Shift+Arrow keys resize it, and Esc cancels.
  - **Capture Visible** (`Alt+3`) — captures the visible viewport honoring Retina 2x and PNG/JPEG settings.
  - **Capture Page** (`Alt+4`) — full-page scroll-and-stitch capture with configurable scroll delay, automatic fixed/sticky header hiding on subsequent frames, safe max-height cap, and scroll-position restoration.
- **Eagle-Class Collect & Screenshot Preferences**:
  - **Theme:** Light / Dark / System (live preview cards updating popup & in-page overlays).
  - **Language:** Browser Language, English, 日本語, 中文, Deutsch.
  - **Alt+Right-Click quick save:** toggles one-step `Alt+Right-Click` (Option+Right-Click on macOS) saving on images and videos (enabled by default).
  - **Ask where to save when saving images:** opens an in-page modal to pick/create a folder, add tags, set a 1–5 star rating, and add a note before saving.
  - **Download through the browser:** fetches image bytes directly inside the active tab with browser credentials (`credentials: "include"` + canvas fallback) and uploads a `data:` URL so login-gated sites save reliably.
  - **Screenshot Format** (`PNG` / `JPEG`), **Retina 2x** toggle, and **Scroll delay** (`0.1s`–`5.0s`).
  - **Shortcuts:** `Save Bookmark` (`Alt+0`) and `Batch Save` (`Alt+1`) can be customized in Preferences; screenshot shortcuts use native browser commands for MV3 `activeTab`. Edit them in Preferences on Firefox or open Browser Shortcuts on Chromium. Safari shows manual setup guidance.
  - **Download Debug Report:** exports a strictly sanitized JSON diagnostic bundle (never includes access codes or `Authorization` headers).
- **Right-Click Context Menus**:
  - **Save Image to Suzaku**, **Save Video to Suzaku**, and **Save Page Bookmark to Suzaku** — honoring **Download through the browser** and **Ask where to save**.

Install from the [Chrome Web Store](https://chromewebstore.google.com/detail/suzaku-clipper/fllbbkeecmpkjfdpfjkbaklhfclpebhn) or [Microsoft Edge Add-ons](https://microsoftedge.microsoft.com/addons/detail/clmdefoepemipoogookdoacbpbpbcjid). For an unpacked copy, follow the steps below.

## Loading in Chrome, Edge, or Brave (121+)

1. Open `chrome://extensions` (or `edge://extensions` / `brave://extensions`).
2. Enable **Developer mode** (top right).
3. Click **Load unpacked** and select this `extensions/browser` directory.
4. Pin **Suzaku Clipper** to your toolbar — it connects to your local Suzaku Desktop automatically!

On HTTPS pages, drag-and-drop and Alt+right-click work automatically. On a plain HTTP page, open the Clipper toolbar popup once after loading the page to enable these controls for that tab. This lets Chromium send the extension origin when reading the local library, including when LAN sharing is on.

(Chromium may display a harmless manifest warning about `background.scripts`; that key is kept alongside `background.service_worker` for Firefox and Safari compatibility and is ignored by Chrome/Edge/Brave 121+.)

## Loading in Firefox (128+)

[Install Suzaku Clipper from Firefox Add-ons](https://addons.mozilla.org/en-US/firefox/addon/suzaku-clipper/). To test an unpacked copy temporarily, follow these steps.

1. Open `about:debugging#/runtime/this-firefox`.
2. Click **Load Temporary Add-on…** and choose `extensions/browser/manifest.json`.
3. Open **Suzaku Clipper** — it connects to local Suzaku Desktop automatically.

## Safari (macOS & iOS / iPadOS)

Suzaku ships ready-to-build Safari Web Extension projects that reuse `extensions/browser/` via [`scripts/sync_safari_extension_resources.mjs`](../../scripts/sync_safari_extension_resources.mjs) (which automatically strips Chrome/Firefox-only manifest keys and keeps `background: { "service_worker": "background.js", "type": "module" }`):

- **macOS (free standalone Mac App Store app):** [`extensions/safari-macos/SuzakuSafariMac.xcodeproj`](../safari-macos/SuzakuSafariMac.xcodeproj) (`com.lipphardt.suzaku.safari-mac` + `com.lipphardt.suzaku.safari-mac.extension`). Archive and validate on macOS with `./scripts/package_safari_macos.sh --skip-export`, or open in Xcode, run **Suzaku Clipper for Safari**, and enable **Suzaku Clipper** under **Safari → Settings → Extensions**.
- **iOS & iPadOS (embedded in Suzaku iOS):** `SuzakuSafari` target (`com.lipphardt.suzaku.safari`) inside `mobile/ios/NitroUI.xcodeproj`. Enable **Suzaku Clipper** under **Settings → Apps → Safari → Extensions**.

## Security Model

- `suzakud` accepts browser extension origins (`chrome-extension://*`, `moz-extension://*`, `safari-web-extension://*`) **only** on seven narrow routes: `/health`, `/api/library/info`, `/api/folder/list`, `/api/folder/create`, `/api/item/addFromURL`, `/api/item/addFromURLs`, and `/api/item/addBookmark`.
- **Local loopback zero-config:** when both the TCP peer and `Host` header are loopback (`127.0.0.1`, `localhost`, `[::1]`) and no `Authorization` header is sent, `suzakud` accepts requests with a browser extension `Origin` on those seven routes without a manually pasted access code (browsers forbid web pages from spoofing extension `Origin` headers). If an `Authorization` header IS sent, it is validated and invalid credentials return `401`.
- **Remote / LAN security:** non-loopback peers or non-loopback `Host` headers **always** require a valid access code (`Authorization: Bearer` header; `401` otherwise).
- **Strict isolation:** extension requests always run untrusted (`trusted = false`) with `session_id = 0`, so password-protected folders remain hidden and inaccessible (`403`) even when unlocked in Suzaku Desktop or Mobile. Read-Only Mode (`423 Locked`) applies to all writes.
- Regular web origins (`http://*`, `https://*`, `null`, `file://`) and requests carrying multiple `Origin` headers never receive CORS headers or preflight approval and are rejected on capture and folder-create routes.
- Sensitive routes (`/rpc`, `/rpc/bin`, `/mcp`, `/api/server/pairing`, `/api/item/addFromPath`, `/api/item/deletePermanently`, `/api/folder/delete`, `/api/folder/rename`) always reject extension origins with `403`.
- To disable browser extension support completely on the daemon, set `"disable_browser_extensions": true` in `<data_dir>/server.json`.

## Store Distribution & Packaging

- [Install Suzaku Clipper from the Chrome Web Store](https://chromewebstore.google.com/detail/suzaku-clipper/fllbbkeecmpkjfdpfjkbaklhfclpebhn)
- [Install Suzaku Clipper from Microsoft Edge Add-ons](https://microsoftedge.microsoft.com/addons/detail/clmdefoepemipoogookdoacbpbpbcjid). Its CRX ID is `clmdefoepemipoogookdoacbpbpbcjid` and its Store ID is `0RDCKBSHDXNV`. For automated publishing via `scripts/publish_extensions.mjs`, set `EDGE_PRODUCT_ID` to the Partner Center Product ID (a GUID).
- **[Firefox Add-ons](https://addons.mozilla.org/en-US/firefox/addon/suzaku-clipper/)** · Add-on ID `suzaku-clipper@suzaku.local`

Build clean store-specific `.zip` packages (stripping Firefox-only keys for Chrome/Edge and Chrome-only keys for Firefox, and omitting tests/docs/dotfiles) with [`scripts/publish_extensions.mjs`](../../scripts/publish_extensions.mjs):

```bash
# Package Chrome/Edge and Firefox zips locally (zero network calls)
node scripts/publish_extensions.mjs --package-only --out ./dist-extensions

# Validate manifests, required env vars, and target store API endpoints without uploading
node scripts/publish_extensions.mjs --dry-run --store all

# Upload draft package (add --submit to submit for store review)
node scripts/publish_extensions.mjs --publish --store chrome
```

Manual CI publishing is available via **Actions → Publish Browser Extensions** (`.github/workflows/publish-extensions.yml`).

## Running Unit Tests

Requires Node.js 20+ (no `npm install` needed):

```bash
node --test extensions/browser/tests/*.test.mjs
node --test scripts/test_publish_extensions.mjs
```
