# Mobile Companion & Browser Extensions

## Suzaku Mobile (iOS, iPadOS & Android)

Suzaku Mobile connects directly to your own Suzaku Desktop library over your local Wi-Fi or private VPN/Tailscale — no cloud sync service required.

- **Built-in Demo Library:** Launch the app without pairing to explore a bundled sample library (stills, looping video clips, moodboards, filters, and on-device sample assistant).
- **QR Code Pairing:** In Suzaku Desktop, open **Pair Suzaku Mobile**, choose your LAN or Tailscale address, and scan the QR code in the mobile app's **Desktop Sync** screen.
- **Offline Pinning & Sync:** Pin folders for offline access; ratings, favorites, tags, and edits queue offline and sync back once reconnected.
- **Automatic Camera Backup (opt-in):** Back up chosen device photo albums directly to your verified paired desktop library, with optional Wi-Fi-only and charging-only gates, destination folder and default tags, per-item failure diagnostics, and automatic safety pauses when offline or when the paired library identity changes.
- **Share & Clip from Mobile:** Share images, videos, or PDFs directly from Photos/Files via the **Suzaku Share Extension** (iOS) or Android Share sheet, and clip pages from Safari on iOS/iPadOS via the bundled **Suzaku Clipper** Safari Web Extension.
- **Password-Locked Folders:** Argon2id-locked folders stay hidden until explicitly unlocked per session.

### Install on iPhone or iPad

[Get Suzaku on the App Store](https://apps.apple.com/app/id6844010636) for iPhone and iPad. The $3.99 one-time US purchase includes Safari Clipper.

#### Sideload the free IPA

1. Open the [install options](https://fredddi43.github.io/suzaku/#installers) on the device with your preferred installer.
2. Choose [Feather](https://fredddi43.github.io/suzaku/#feather), [SideStore](https://fredddi43.github.io/suzaku/#sidestore) or [AltStore Classic](https://fredddi43.github.io/suzaku/#altstore). Confirm the new source in that app, then install Suzaku. You need a working signing setup in your installer.
3. If the app doesn’t open, paste `https://fredddi43.github.io/suzaku/altstore-source.json` into its source list. You can also [download the IPA](https://fredddi43.github.io/suzaku/#ios-downloads) to sign it yourself.

The free sideloaded build may lose access to shared storage when an installer renames the app group. See the [app group limitation](../release/open-source-services.md#release-ipa) if importing through the Share extension fails.

### Install on Android

For Android 8.0 or later on ARM64 devices, [download the signed APK](https://fredddi43.github.io/suzaku/#android-downloads). To follow updates, open [Add to Obtainium](https://fredddi43.github.io/suzaku/#obtainium) on your device and confirm the repository. Alternatively, import the [Obtainium configuration](https://fredddi43.github.io/suzaku/obtainium-config.json) or add `https://github.com/Fredddi43/suzaku` manually.

## Suzaku Clipper (Browser Extension)

Save images, videos, bookmarks, and screenshots directly into Suzaku from **Chrome / Brave**, **Microsoft Edge**, **Firefox**, and **Safari (macOS & iOS)**.

In Chrome or Brave, [install Suzaku Clipper from the Chrome Web Store](https://chromewebstore.google.com/detail/suzaku-clipper/fllbbkeecmpkjfdpfjkbaklhfclpebhn). In Microsoft Edge, [get Suzaku Clipper from Edge Add-ons](https://microsoftedge.microsoft.com/addons/detail/clmdefoepemipoogookdoacbpbpbcjid). In Firefox, [install Suzaku Clipper from Firefox Add-ons](https://addons.mozilla.org/en-US/firefox/addon/suzaku-clipper/). Open Suzaku Desktop, then select the extension in your browser toolbar.

- **Zero-Config Local Auto-Detection:** When Suzaku Desktop is running locally (`127.0.0.1:47120`), Suzaku Clipper connects automatically with no setup or token copying required.
- **Optional Remote Mode:** Switch to Remote in Connection Settings to clip into a Suzaku Desktop instance running on another machine over LAN or Tailscale using a bearer token.
- **Capture Modes:**
  - Floating Shadow DOM **drag-and-drop collector** with instant folder selection and creation
  - **Save URL** (`Alt + 0`)
  - **Batch Save** page images & videos (`Alt + 1`)
  - **Capture Selected Area** (`Alt + 2`), **Capture Visible** (`Alt + 3`), and **Capture Full Page** (`Alt + 4`)
  - Right-click context menu for images, links, and pages

See [`extensions/browser/README.md`](../../extensions/browser/README.md) and [`extensions/safari-macos/`](../../extensions/safari-macos/) for packaging and manual sideloading instructions.
