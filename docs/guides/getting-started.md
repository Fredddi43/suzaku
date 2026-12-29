# Getting Started with Suzaku

Suzaku (朱雀, Japanese for phoenix) is a local-first media organizer, high-speed viewer, and visual library written in Rust. Everything stays on your drives with zero accounts and zero telemetry.

## 1. Install

Choose your platform below or browse [GitHub Releases](https://github.com/Fredddi43/suzaku/releases/latest).

- **macOS (Apple Silicon, 13+):** Open the `.dmg` and drag **Suzaku.app** into Applications.
- **Windows 10 or 11 (x64)** · [Download the signed Store installer](https://get.microsoft.com/installer/download/9NDL6WX7CZ6B) or [open Microsoft Store](https://apps.microsoft.com/detail/9NDL6WX7CZ6B). Microsoft installs the signed MSIX, handles dependencies and updates the app. Store versions can differ from GitHub releases. The MSIX also registers `suzakud.exe` and `suzaku-cli.exe` as Windows app execution aliases on `PATH` (`%LOCALAPPDATA%\Microsoft\WindowsApps`) so CLI and MCP clients keep working across Store updates (manageable under **Settings → Apps → Advanced app settings → App execution aliases**).
- **Standalone Windows MSI** · Open [suzaku-windows-x86_64.msi](https://github.com/Fredddi43/suzaku/releases/latest/download/suzaku-windows-x86_64.msi). **Everyone on this PC** is the default and needs administrator access. Choose **Just me** to install without administrator access. Open Suzaku from the Start menu.
  - Clear the update checkbox during setup to start with automatic updates off. The choice applies to new profiles. Existing users keep their saved preferences.
  - To update manually, close Suzaku and its server, then run the new MSI with the same scope. To remove Suzaku, use **Settings → Apps → Installed apps → Suzaku → Uninstall**.
  - For a portable copy, extract `suzaku-windows-x86_64.zip` and run `suzaku.exe`. Keep `suzakud.exe` and `suzaku-cli.exe` alongside it. To remove the portable version, close both programs and delete the extracted program folder. Keep your library in a separate folder.
- On Linux, choose a package below. Video thumbnails and metadata use FFmpeg and FFprobe. See the [Linux package notes](#linux) for older builds.

### Homebrew

For macOS 13 or newer on Apple Silicon, add the main GitHub repository as a tap once. Homebrew verifies the release DMG checksum and links `suzaku-cli` and `suzakud` into your path.

```sh
brew tap fredddi43/suzaku https://github.com/Fredddi43/suzaku.git
brew install --cask fredddi43/suzaku/suzaku
```

Homebrew may ask you to trust the Suzaku cask. Check that the source is `github.com/Fredddi43/suzaku`. The original 0.1.0 and 0.1.1 disk images were unnotarized. Use the latest release and check the signing information in its release notes.

The cask declares built-in updates. For a manual Homebrew upgrade, run `brew upgrade --cask --greedy fredddi43/suzaku/suzaku`. Remove it with `brew uninstall --cask fredddi43/suzaku/suzaku`.

### WinGet

Install the signed Microsoft Store edition on Windows with one command.

```powershell
winget install --id 9NDL6WX7CZ6B --source msstore --exact
```

For an offline copy, [WinGet download](https://learn.microsoft.com/windows/package-manager/winget/download) requires a Microsoft Entra sign-in. This command requests the x64 MSIX and dependencies without an offline license file.

```powershell
winget download --id 9NDL6WX7CZ6B --source msstore --exact --architecture x64 --skip-license
```

#### Standalone MSI with local manifests

Download the [WinGet ZIP](https://github.com/Fredddi43/suzaku/releases/latest/download/suzaku-winget.zip) into an empty folder. It contains the three manifests for `Suzaku.Suzaku`. WinGet 1.28 or newer verifies the x64 installer against the SHA-256 checksum in the manifest. This uses local manifests and works independently of the Microsoft community catalog.

Local manifests require an administrator to enable `winget settings --enable LocalManifestFiles` once. If you prefer to keep that setting off, use the [MSI](https://github.com/Fredddi43/suzaku/releases/latest/download/suzaku-windows-x86_64.msi). In PowerShell, open the folder with the ZIP and run these commands for an all-users installation.

```powershell
Expand-Archive .\suzaku-winget.zip -DestinationPath .\suzaku-winget
winget install --manifest .\suzaku-winget --scope machine --silent
```

For a personal installation, replace `--scope machine` with `--scope user`. You can restore the original WinGet setting with `winget settings --disable LocalManifestFiles` in an administrator terminal. The installed app uses the same automatic updates and uninstall steps as the MSI.

### Scoop

In PowerShell, install the x64 portable build for your account. Scoop adds a Start menu shortcut and the `suzaku`, `suzaku-cli` and `suzakud` commands.

```powershell
scoop install https://raw.githubusercontent.com/Fredddi43/suzaku/main/bucket/suzaku.json
```

Scoop remembers this URL for updates. Close Suzaku before running `scoop update suzaku` or `scoop uninstall suzaku`.

If you prefer to add the full repository as a Scoop bucket, use these commands instead.

```powershell
scoop bucket add suzaku https://github.com/Fredddi43/suzaku.git
scoop install suzaku/suzaku
```

Both methods follow verified GitHub releases. For a one-time install, save the [Scoop manifest](https://github.com/Fredddi43/suzaku/releases/latest/download/suzaku.json) and run `scoop install .\suzaku.json` in its folder.

### Chocolatey

Download the [Chocolatey package](https://fredddi43.github.io/suzaku/#chocolatey) to an empty folder. Open an administrator terminal in that folder. The package contains the same x64 MSI as the direct download and installs for everyone.

```powershell
choco install suzaku --source .
```

Use `choco upgrade suzaku --source .` from the folder containing a newer package. Remove it with `choco uninstall suzaku`. The package comes directly from GitHub Releases. The [signing policy](../release/code-signing-policy.md) applies to the embedded MSI too.

### Linux

Choose **x86_64 / amd64** for Intel or AMD PCs and **aarch64 / arm64** for 64-bit ARM devices. Run `uname -m` if you’re unsure. Native downloads require glibc 2.35 or newer. Flatpak uses its own runtime.

**Video tools.** Linux releases with `suzaku-ffmpeg-source.tar.gz` include FFmpeg and FFprobe in the AppImage, Flatpak and portable desktop archive. APT installs them as a dependency. When extracting a portable archive, keep all the files together. If you used an older portable updater and previews are missing, extract the complete desktop archive again. For older builds such as 0.1.2, install your distribution’s `ffmpeg` package.

**Flatpak** installs the desktop app from Suzaku’s signed repository. [Open the Flatpak installer](https://fredddi43.github.io/suzaku/suzaku.flatpakref) or run the following commands. Flatpak may offer to add Flathub to install the Freedesktop runtime.

```sh
flatpak install --user https://fredddi43.github.io/suzaku/suzaku.flatpakref
flatpak run jp.lipphardt.suzaku
```

Use `flatpak update --user jp.lipphardt.suzaku` for updates. The app can read and write libraries in your home folder and on drives mounted under `/media`, `/run/media` or `/mnt`. It uses the network for pairing, plugins and optional online features. A standalone `.flatpak` bundle is also available on each release.

**Debian and Ubuntu** users with APT 2.4 or newer can add the [Suzaku source](https://fredddi43.github.io/suzaku/suzaku.sources). It embeds a signing key scoped to this repository. Its [public key](../../scripts/linux/repository-key.asc) has fingerprint `705A 72F8 CE34 3812 0DE6  A030 BE52 7548 0B8B DA1A`.

```sh
curl -fsSLO https://fredddi43.github.io/suzaku/suzaku.sources
sudo install -m 644 suzaku.sources /etc/apt/sources.list.d/suzaku.sources
sudo apt update
sudo apt install suzaku
```

Subsequent upgrades arrive through APT. For a one-time installation, download the matching `.deb` and run `sudo apt install ./suzaku-linux-amd64.deb` (or `./suzaku-linux-arm64.deb`).

**AppImage** needs no installation. Download the matching file, make it executable in its file properties, then open it. For example, run `chmod +x suzaku-linux-x86_64.AppImage` and `./suzaku-linux-x86_64.AppImage`. Keep it in a writable folder for in-app updates.

**Portable archive** users can extract `suzaku-linux-*.tar.gz` and run `./suzaku`. Keep `suzakud` and `suzaku-cli` in the same folder. If an X11 session reports that `libxkbcommon-x11.so.0` is missing, install `libxkbcommon-x11-0` on Debian or Ubuntu. The smaller `suzaku-cli-linux-*.tar.gz` contains the command-line tool alone.

### Desktop updates

Microsoft Store manages updates for the Store edition. The Windows MSI, macOS, Linux AppImage and portable desktop downloads check GitHub for a stable release once a day while Suzaku is running. In **Settings → General → Software updates**, switch off **Automatic updates** to stop background checks and cancel any pending installation. **Check for updates** still works. When an update is available, select **Download update** to install it on quit or **View release notes** to read about the changes.

Suzaku verifies the release signature and checks the package against its signed size and SHA-256 digest. It installs only a newer version. Choose **Quit** to finish the update. Closing the window to the tray leaves Suzaku running. You can cancel a queued update before quitting.

- The Windows installer keeps the same scope. Windows may ask for administrator approval for **Everyone on this PC**.
- Portable installs need a writable folder with all three programs together. On macOS, move the app out of the disk image first.
- Scoop, APT, Flatpak and source builds offer manual checks. Update them with the same method you used to install them.

## 2. Create a Library or Adopt an Existing Eagle `.library`

- **New library:** A fresh desktop installation opens the default local library. Drag files or folders into the window to import them. If an older build starts in **Demo library (not saved)**, quit Suzaku and reopen it after its background server starts.
- **Adopt an Eagle library (non-destructive):** Choose **Import from Another App… → Eagle** and select your `.library` directory. Suzaku leaves all existing originals and Eagle files untouched and writes its own data under `<library>/suzaku/`.
- **Import folders:** Open any destination folder and drag directories onto the grid. Nested folder hierarchies and empty folders are preserved, and matching sibling folders are reused. Batch imports up to 20,000 files can be undone in one step.

## 3. Organizing & Viewing Media

Suzaku is built for daily media browsing and fast triage:

- **Layouts:** Switch between **Justified**, **Grid**, **Masonry**, and **List** views, and resize thumbnails smoothly with the header zoom slider.
- **Full-bleed Viewer:** Press `Space` or double-click any item to inspect images, animated GIF/WebP, HEIC/AVIF, Camera RAW previews, PSD composites, SVG, PDF, 3D models (`GLB`/glTF 2.0, `OBJ`, `FBX` Binary 7.x & ASCII, `STL`), fonts, audio, and video.
- **Video Study:** Adjust playback speed, loop A–B segments, step frame by frame, and take timestamped notes. See [Video player controls](../design/video-player.md).
- **Non-destructive Edits:** Crop, rotate, and flip without modifying originals; export edited copies with preserved ICC profiles and orientation-normalized EXIF.
- **Compare & Moodboards:** Select two items for side-by-side comparison, or open **Boards** to arrange spatial reference moodboards with standalone sticky notes, per-card opacity, PNG and single-page PDF export, and Always-on-Top / window-opacity / click-through overlay mode (`Alt+Shift+T`) alongside your main library.
- **Originals & Trash:** Right-click any item for **Open in Default App**, **Open In…**, **Show in Finder / Explorer / Folder**, or undoable **Move to Trash**.

### Search for text in images

In builds with **Settings → AI Models → Local → Image Text (OCR)**, Suzaku indexes still images locally by default. It uses Apple Vision on macOS, Windows OCR on Windows, and Tesseract when available on Linux. For a native Ubuntu or Debian installation, run `sudo apt install tesseract-ocr tesseract-ocr-eng` along with any additional language packs you need (for example `tesseract-ocr-jpn`, `tesseract-ocr-chi-sim`, or `tesseract-ocr-deu`). Suzaku detects newly installed Tesseract binaries and language packs automatically without a restart, and lets Linux users choose between **Auto** detection and specific installed packs in **OCR languages (Tesseract)**. A Flatpak may lack access to tools installed on the host.

Search for a phrase in a screenshot or open the inspector to copy the recognized text. Use **Re-run OCR** to scan one image again, or use **Retry failed** and **Re-index library** in Settings to recover failed items or rescan after changing language packs. Turning off **Automatic OCR indexing** stops background scans. Existing indexed text stays in the library. Uncheck **Image text (OCR)** in the search menu to leave it out of results.

## Next Steps

- [Large Libraries, Storage & Eagle Sync](large-libraries-and-storage.md)
- [AI Capabilities, Auto-Tagging & Search](ai-and-search.md)
- [Mobile Companion & Browser Extensions](mobile-and-extensions.md)
