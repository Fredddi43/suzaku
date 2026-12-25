# Mobile Companion & Browser Extensions

## Suzaku Mobile (iOS, iPadOS & Android)

Suzaku Mobile connects directly to your own Suzaku Desktop library over your local Wi-Fi or private VPN/Tailscale — no cloud sync service required.

- **Built-in Demo Library:** Launch the app without pairing to explore a bundled sample library (stills, looping video clips, moodboards, filters, and on-device sample assistant).
- **QR Code Pairing:** In Suzaku Desktop, open **Pair Suzaku Mobile**, choose your LAN or Tailscale address, and scan the QR code in the mobile app's **Desktop Sync** screen.
- **Offline Pinning & Sync:** Pin folders for offline access; ratings, favorites, tags, and edits queue offline and sync back once reconnected.
- **Share & Clip from Mobile:** Share images, videos, or PDFs directly from Photos/Files via the **Suzaku Share Extension** (iOS) or Android Share sheet, and clip pages from Safari on iOS/iPadOS via the bundled **Suzaku Clipper** Safari Web Extension.
- **Password-Locked Folders:** Argon2id-locked folders stay hidden until explicitly unlocked per session.

### Distribution
- **iOS / iPadOS:** App Store (`$3.99` one-time purchase supporting open-source development; includes the iOS/iPadOS Safari Web Extension) or free signed/unsigned `.ipa` via [GitHub Releases](https://github.com/Fredddi43/suzaku/releases/latest) and AltStore/SideStore (`https://fredddi43.github.io/suzaku/altstore-source.json`).
- **Android (8.0+, arm64):** Free signed `.apk` via [GitHub Releases](https://github.com/Fredddi43/suzaku/releases/latest) or Obtainium (`https://fredddi43.github.io/suzaku/obtainium-config.json`).

## Suzaku Clipper (Browser Extension)

Save images, videos, bookmarks, and screenshots directly into Suzaku from **Chrome / Brave**, **Microsoft Edge**, **Firefox**, and **Safari (macOS & iOS)**.

- **Zero-Config Local Auto-Detection:** When Suzaku Desktop is running locally (`127.0.0.1:47120`), Suzaku Clipper connects automatically with no setup or token copying required.
- **Optional Remote Mode:** Switch to Remote in Connection Settings to clip into a Suzaku Desktop instance running on another machine over LAN or Tailscale using a bearer token.
- **Capture Modes:**
  - Floating Shadow DOM **drag-and-drop collector** with instant folder selection and creation
  - **Save URL** (`Alt + 0`)
  - **Batch Save** page images & videos (`Alt + 1`)
  - **Capture Selected Area** (`Alt + 2`), **Capture Visible** (`Alt + 3`), and **Capture Full Page** (`Alt + 4`)
  - Right-click context menu for images, links, and pages

See [`extensions/browser/README.md`](../../extensions/browser/README.md) and [`extensions/safari-macos/`](../../extensions/safari-macos/) for packaging and manual sideloading instructions.
