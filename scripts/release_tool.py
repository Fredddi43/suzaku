#!/usr/bin/env python3
"""Version checks, manifests, artifact checks and checksums for .github/workflows/release.yml.

Desktop assembly needs Python 3.11+ and msitools. Apple commands also run on Python 3.9. Tested by
scripts/test_release_tool.py. Nothing here talks to the network or handles a secret.

  versions        check that every app version agrees (and equals the release tag)
  macos-plist     write Suzaku.app's Info.plist
  check-ipa       validate the sideloadable iOS .ipa
  check-pe        validate the Windows .zip and, with --signed, its Authenticode signatures
  assemble        collect the release files, SHA256SUMS.txt, notes and the AltStore entry
"""

from __future__ import annotations

import argparse
import datetime
import hashlib
import json
import plistlib
import re
import shutil
import struct
import subprocess
import sys
import zipfile
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent

CARGO_TOML = "Cargo.toml"
PBXPROJ = "mobile/ios/NitroUI.xcodeproj/project.pbxproj"
GRADLE = "mobile/android/app/build.gradle.kts"

IOS_BUNDLE_ID = "com.lipphardt.suzaku"
IOS_SHARE_BUNDLE_ID = IOS_BUNDLE_ID + ".share"
IOS_SAFARI_BUNDLE_ID = IOS_BUNDLE_ID + ".safari"
# The desktop app already identifies itself as jp.lipphardt.suzaku (tray_app.rs TRAY_ID). It must
# not reuse the iOS id: iOS apps can run on Apple Silicon Macs, and Launch Services would then
# see two different apps with one identifier.
MACOS_BUNDLE_ID = "jp.lipphardt.suzaku"
# Oldest macOS with Rune's native Metal backend and SMAppService (Start at Boot).
MACOS_MIN_VERSION = "13.0"
# Custom URL scheme declared in Suzaku.app's Info.plist (matches open_link.rs SCHEME).
MACOS_URL_SCHEME = "suzaku"

LINUX_ARCHIVE = "suzaku-linux-x86_64.tar.gz"
LINUX_ARM_ARCHIVE = "suzaku-linux-aarch64.tar.gz"
LINUX_APPIMAGES = ("suzaku-linux-x86_64.AppImage", "suzaku-linux-aarch64.AppImage")
LINUX_PACKAGES = (
    LINUX_ARCHIVE, LINUX_ARM_ARCHIVE, *LINUX_APPIMAGES,
    "suzaku-cli-linux-x86_64.tar.gz", "suzaku-cli-linux-aarch64.tar.gz",
    "suzaku-linux-amd64.deb", "suzaku-linux-arm64.deb",
    "suzaku-linux-x86_64.flatpak", "suzaku-linux-aarch64.flatpak",
    "suzaku-linux-repositories.tar.gz", "suzaku-ffmpeg-source.tar.gz",
)
WINDOWS_ARCHIVE = "suzaku-windows-x86_64.zip"
WINDOWS_INSTALLER = "suzaku-windows-x86_64.msi"
MACOS_ARCHIVE = "suzaku-macos-aarch64.tar.gz"
WINDOWS_EXES = ("suzaku.exe", "suzakud.exe", "suzaku-cli.exe")

VERSION_RE = re.compile(r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)")


class ReleaseError(Exception):
    """A release check failed; the message is shown to the maintainer."""


def require(condition: object, message: str) -> None:
    if not condition:
        raise ReleaseError(message)


# ---- Versions ------------------------------------------------------------------------------


def single_value(values: list[str], what: str) -> str:
    require(values, f"{what} not found")
    distinct = sorted(set(values))
    require(len(distinct) == 1, f"{what} differs between build configurations: {', '.join(distinct)}")
    return distinct[0]


def cargo_version(text: str) -> str:
    section = re.search(r"^\[workspace\.package\]\s*$(.*?)(?=^\[|\Z)", text, re.M | re.S)
    require(section, f"{CARGO_TOML} has no [workspace.package] section")
    return single_value(re.findall(r'^version\s*=\s*"([^"]+)"', section.group(1), re.M), f"{CARGO_TOML} version")


def pbxproj_setting(text: str, name: str) -> str:
    return single_value(re.findall(rf'^\s*{name} = "?([^";]+)"?;', text, re.M), f"{PBXPROJ} {name}")


def gradle_version_name(text: str) -> str:
    return single_value(re.findall(r'^\s*versionName\s*=\s*"([^"]+)"', text, re.M), f"{GRADLE} versionName")


def gradle_version_code(text: str) -> int:
    return int(single_value(re.findall(r"^\s*versionCode\s*=\s*([0-9]+)\s*$", text, re.M), f"{GRADLE} versionCode"))


def read_versions(root: Path) -> dict[str, str]:
    pbxproj = (root / PBXPROJ).read_text(encoding="utf-8")
    gradle = (root / GRADLE).read_text(encoding="utf-8")
    return {
        "version": cargo_version((root / CARGO_TOML).read_text(encoding="utf-8")),
        "marketing_version": pbxproj_setting(pbxproj, "MARKETING_VERSION"),
        "ios_build": pbxproj_setting(pbxproj, "CURRENT_PROJECT_VERSION"),
        "version_name": gradle_version_name(gradle),
        "version_code": str(gradle_version_code(gradle)),
    }


def check_versions(root: Path, tag: str = "", previous_gradle: str | None = None) -> dict[str, str]:
    found = read_versions(root)
    listing = (
        f"{CARGO_TOML} {found['version']}, MARKETING_VERSION {found['marketing_version']}, "
        f"versionName {found['version_name']}"
    )
    version = found["version"]
    require(VERSION_RE.fullmatch(version), f"version {version!r} is not MAJOR.MINOR.PATCH")
    require(
        version == found["marketing_version"] == found["version_name"],
        f"the app versions disagree: {listing}",
    )
    if tag:
        require(tag == f"v{version}", f"tag {tag} does not match the app versions ({listing})")
    if previous_gradle is not None:
        before = gradle_version_code(previous_gradle)
        require(
            int(found["version_code"]) > before,
            f"versionCode {found['version_code']} must be higher than the previous release's "
            f"{before}: bump it in {GRADLE}, or phones cannot tell the update is newer",
        )
    return found


# ---- macOS ---------------------------------------------------------------------------------


def macos_info_plist(version: str) -> dict[str, object]:
    require(VERSION_RE.fullmatch(version), f"version {version!r} is not MAJOR.MINOR.PATCH")
    return {
        "CFBundleDevelopmentRegion": "en",
        "CFBundleDisplayName": "Suzaku",
        "CFBundleExecutable": "suzaku",
        "CFBundleIconFile": "Suzaku",
        "CFBundleIdentifier": MACOS_BUNDLE_ID,
        "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundleName": "Suzaku",
        "CFBundlePackageType": "APPL",
        "CFBundleShortVersionString": version,
        "CFBundleURLTypes": [
            {
                "CFBundleTypeRole": "Viewer",
                "CFBundleURLName": MACOS_BUNDLE_ID,
                "CFBundleURLSchemes": [MACOS_URL_SCHEME],
            }
        ],
        "CFBundleVersion": version,
        "LSApplicationCategoryType": "public.app-category.photography",
        # Apps opened from Finder get launchd's PATH, which has no Homebrew, so ffmpeg, ffprobe
        # and git (all looked up on PATH) would go missing.
        "LSEnvironment": {"PATH": "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"},
        "LSMinimumSystemVersion": MACOS_MIN_VERSION,
        "NSBonjourServices": ["_suzaku._tcp"],
        "NSHighResolutionCapable": True,
        "NSLocalNetworkUsageDescription": (
            "Suzaku lets the phones you pair find and open this library over your local network."
        ),
    }


# ---- iOS -----------------------------------------------------------------------------------


def require_arm64_macho(data: bytes, what: str) -> None:
    require(len(data) >= 8, f"{what} is not a Mach-O binary")
    magic, cpu = struct.unpack("<II", data[:8])
    require(magic == 0xFEEDFACF and cpu == 0x0100000C, f"{what} is not a thin arm64 Mach-O binary")


def check_ipa(path: Path, version: str, build: str) -> dict[str, str]:
    with zipfile.ZipFile(path) as ipa:
        require(ipa.testzip() is None, f"{path.name} is corrupt")
        names = ipa.namelist()
        stray = [n for n in names if not n.startswith("Payload/")]
        require(not stray, f"{path.name} has files outside Payload/: {stray[:3]}")
        apps = {n.split("/")[1] for n in names if n.count("/") >= 2}
        require(len(apps) == 1 and next(iter(apps)).endswith(".app"), f"{path.name} must hold exactly one app, has {sorted(apps)}")
        app = f"Payload/{apps.pop()}"
        profiles = [n for n in names if n.endswith("embedded.mobileprovision")]
        require(not profiles, f"{path.name} contains a provisioning profile: {profiles}")
        require(f"{app}/PrivacyInfo.xcprivacy" in names, f"{path.name} has no PrivacyInfo.xcprivacy")
        require(
            f"{app}/PlugIns/SuzakuShare.appex/PrivacyInfo.xcprivacy" in names,
            f"{path.name} has no SuzakuShare.appex/PrivacyInfo.xcprivacy",
        )
        require(
            f"{app}/PlugIns/SuzakuSafari.appex/PrivacyInfo.xcprivacy" in names,
            f"{path.name} has no SuzakuSafari.appex/PrivacyInfo.xcprivacy",
        )
        require(
            f"{app}/PlugIns/SuzakuSafari.appex/manifest.json" in names,
            f"{path.name} has no SuzakuSafari.appex/manifest.json",
        )
        minimum = ""
        for bundle, identifier in (
            (app, IOS_BUNDLE_ID),
            (f"{app}/PlugIns/SuzakuShare.appex", IOS_SHARE_BUNDLE_ID),
            (f"{app}/PlugIns/SuzakuSafari.appex", IOS_SAFARI_BUNDLE_ID),
        ):
            require(f"{bundle}/Info.plist" in names, f"{path.name} has no {bundle}/Info.plist")
            info = plistlib.loads(ipa.read(f"{bundle}/Info.plist"))
            for key, expected in (
                ("CFBundleIdentifier", identifier),
                ("CFBundleShortVersionString", version),
                ("CFBundleVersion", build),
            ):
                require(info.get(key) == expected, f"{bundle}: {key} is {info.get(key)!r}, expected {expected!r}")
            executable = f"{bundle}/{info.get('CFBundleExecutable')}"
            require(executable in names, f"{path.name} has no {executable}")
            require_arm64_macho(ipa.read(executable), executable)
            minimum = minimum or str(info.get("MinimumOSVersion", ""))
        require(minimum, f"{path.name}: the app has no MinimumOSVersion")
    return {"version": version, "build": build, "minimum_os": minimum}


def ipa_versions(path: Path) -> tuple[str, str]:
    with zipfile.ZipFile(path) as ipa:
        plists = [n for n in ipa.namelist() if re.fullmatch(r"Payload/[^/]+\.app/Info\.plist", n)]
        require(len(plists) == 1, f"{path.name} must hold exactly one app")
        info = plistlib.loads(ipa.read(plists[0]))
    return str(info.get("CFBundleShortVersionString")), str(info.get("CFBundleVersion"))


def altstore_entry(ipa: Path, repository: str, tag: str, version: str, date: str) -> dict[str, object]:
    actual, build = ipa_versions(ipa)
    require(actual == version, f"{ipa.name} is version {actual}, expected {version}")
    details = check_ipa(ipa, version, build)
    return {
        "version": version,
        "buildVersion": build,
        "date": date,
        "localizedDescription": f"Suzaku {version}.",
        "downloadURL": f"https://github.com/{repository}/releases/download/{tag}/{ipa.name}",
        "size": ipa.stat().st_size,
        "sha256": sha256(ipa),
        "minOSVersion": details["minimum_os"],
    }


# ---- Windows -------------------------------------------------------------------------------


def pe_has_signature(data: bytes) -> bool:
    """True when a PE file carries an Authenticode certificate table. Does not verify trust."""
    require(data[:2] == b"MZ" and len(data) >= 0x40, "not a PE file")
    pe = struct.unpack_from("<I", data, 0x3C)[0]
    require(data[pe : pe + 4] == b"PE\0\0", "not a PE file")
    optional = pe + 24
    magic = struct.unpack_from("<H", data, optional)[0]
    require(magic in (0x10B, 0x20B), "unknown PE optional header")
    directories = optional + (96 if magic == 0x10B else 112)
    count = struct.unpack_from("<I", data, directories - 4)[0]
    if count < 5:
        return False
    offset, size = struct.unpack_from("<II", data, directories + 4 * 8)
    return size > 8 and 0 < offset and offset + size <= len(data)


def check_pe(path: Path, signed: bool, reference: Path | None = None) -> None:
    folder = WINDOWS_ARCHIVE[: -len(".zip")]
    with zipfile.ZipFile(path) as archive:
        require(archive.testzip() is None, f"{path.name} is corrupt")
        names = sorted(n for n in archive.namelist() if not n.endswith("/"))
        for exe in WINDOWS_EXES:
            member = f"{folder}/{exe}"
            require(member in names, f"{path.name} has no {member}")
            has = pe_has_signature(archive.read(member))
            require(has or not signed, f"{member} came back without an Authenticode signature")
    if reference is not None:
        with zipfile.ZipFile(reference) as archive:
            before = sorted(n for n in archive.namelist() if not n.endswith("/"))
        require(names == before, f"{path.name} does not hold the same files as the unsigned archive")


# ---- Assembly ------------------------------------------------------------------------------


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def dmg_name(version: str, notarized: bool) -> str:
    return f"Suzaku-{version}-macos-arm64{'' if notarized else '-unnotarized'}.dmg"


def expected_files(version: str, targets: set[str], notarized: bool, android_signed: bool) -> list[str]:
    files: list[str] = []
    if "desktop" in targets:
        files += [dmg_name(version, notarized), MACOS_ARCHIVE, WINDOWS_INSTALLER, WINDOWS_ARCHIVE, f"suzaku.{version}.nupkg",
                  *LINUX_PACKAGES]
    if "ios" in targets:
        files.append(f"Suzaku-{version}.ipa")
    if "android" in targets and android_signed:
        files.append(f"Suzaku-{version}.apk")
    if "extensions" in targets:
        files += ["suzaku-clipper-chrome.zip", "suzaku-clipper-firefox.zip"]
    return files


def release_notes(version: str, targets: set[str], notarized: bool, windows_signed: bool, android_signed: bool,
                  download_url: str = "") -> str:
    lines = ["## Downloads", ""]
    if "desktop" in targets:
        lines += [
            "**[Windows · Signed Store installer](https://get.microsoft.com/installer/download/9NDL6WX7CZ6B)** · "
            "[Microsoft Store](https://apps.microsoft.com/detail/9NDL6WX7CZ6B) manages MSIX updates. "
            "Store versions can differ from the GitHub files below.", "",
        ]
    if download_url:
        links = []
        if "desktop" in targets:
            links += [
                ("Windows MSI", WINDOWS_INSTALLER),
                ("Portable ZIP", WINDOWS_ARCHIVE),
                ("macOS · Apple Silicon DMG", dmg_name(version, notarized)),
                ("Linux x64", LINUX_APPIMAGES[0]),
                ("Linux ARM64", LINUX_APPIMAGES[1]),
            ]
        if "ios" in targets:
            links.append(("iPhone & iPad · IPA", f"Suzaku-{version}.ipa"))
        if "android" in targets and android_signed:
            links.append(("Android · APK", f"Suzaku-{version}.apk"))
        if links:
            lines += [" · ".join(f"**[{label}]({download_url}/{name})**" for label, name in links), ""]
    if version == "0.1.3" and targets == {"desktop", "ios", "android", "extensions"}:
        lines += [
            "## What’s new", "",
            "- Search for text inside images with on-device OCR on supported desktops.",
            "- Edit items in batches and select, arrange and undo changes to multiple moodboard cards.",
            "- Opt in to camera backup on iOS or Android. Suzaku checks the paired desktop library before uploading.",
            "- Play and preview videos with bundled FFmpeg tools in Linux AppImages and portable archives.",
            "- Clipper 0.2.2 fixes local connections in Chrome and Edge when LAN sharing is enabled.",
            "", "## Installation", "",
        ]
    if "desktop" in targets and version in {"0.1.1", "0.1.2"}:
        lines += [
            "**Upgrading from desktop 0.1.0?** Install this update manually once. "
            "Automatic installation on quit works from 0.1.1 onward. If you installed through a package manager, "
            "use its usual upgrade command.",
            "",
        ]
    if "desktop" in targets:
        dmg = dmg_name(version, notarized)
        if notarized:
            lines.append(f"- **macOS** (Apple Silicon, {MACOS_MIN_VERSION} or newer) · Open `{dmg}` and drag "
                         "**Suzaku.app** to Applications. Both carry a Developer ID signature and Apple notarization.")
        else:
            lines.append(
                f"- **macOS** (Apple Silicon, {MACOS_MIN_VERSION} or newer): `{dmg}`. This build is **not notarized "
                "by Apple**, so macOS blocks the first launch. After trying to open it once, allow it under System "
                "Settings → Privacy & Security → Open Anyway."
            )
        lines.append(f"  The separate `{MACOS_ARCHIVE}` is for portable installations. "
                     "The app already includes the server and command-line tool.")
        lines.append(
            f"- **Windows MSI** (x64) · `{WINDOWS_INSTALLER}`. Choose **Everyone on this PC** "
            "(administrator access required) or **Just me**. Open Suzaku from the Start menu."
        )
        lines.append(f"- **Windows portable** (x64) · Extract `{WINDOWS_ARCHIVE}` and run `suzaku.exe`.")
        if download_url:
            lines.append("- **WinGet** · `winget install --id 9NDL6WX7CZ6B --source msstore --exact` installs the Store edition. "
                         f"For the MSI, [download the manifests]({download_url}/suzaku-winget.zip) "
                         "and [choose an installation scope](https://github.com/Fredddi43/suzaku/blob/main/docs/guides/getting-started.md#winget).")
            lines.append(f"- **Scoop** · [Download the manifest]({download_url}/suzaku.json) "
                         "or [add the Suzaku bucket](https://github.com/Fredddi43/suzaku/blob/main/docs/guides/getting-started.md#scoop) for updates.")
        lines.append(f"- **Chocolatey** (x64) · Download `suzaku.{version}.nupkg` to an empty folder. "
                     "Open an administrator terminal there and run `choco install suzaku --source .`.")
        if windows_signed:
            lines.append("  SignPath Foundation signed the MSI and all three executables in the installer and portable ZIP. "
                         "Chocolatey uses the same signed MSI.")
        lines.append("  [Code signing policy](https://github.com/Fredddi43/suzaku/blob/main/docs/release/code-signing-policy.md)")
        lines.append(
            "- **Linux** (x64 and ARM64) · [Install via Flatpak](https://fredddi43.github.io/suzaku/suzaku.flatpakref) "
            "or [set up APT](https://github.com/Fredddi43/suzaku/blob/main/docs/guides/getting-started.md#linux). "
            "The AppImage, Debian packages, desktop archives and CLI downloads require glibc 2.35 or newer. "
            "Choose x86_64 / amd64 for Intel and AMD, or aarch64 / arm64 for ARM. "
            "Sources and build instructions for the bundled FFmpeg tools are in `suzaku-ffmpeg-source.tar.gz`."
        )
    if "ios" in targets:
        lines.append(
            f"- **iPhone and iPad:** `Suzaku-{version}.ipa`, for Feather, SideStore or AltStore Classic. Sign it in your installer. "
            "Sharing files into Suzaku from other apps may not work in a sideloaded copy."
        )
    if "android" in targets and android_signed:
        lines.append(f"- **Android** (arm64, 8.0 or newer): `Suzaku-{version}.apk`. Obtainium can keep it up to date.")
    if "extensions" in targets:
        lines.append("- **Suzaku Clipper** · [Chrome Web Store](https://chromewebstore.google.com/detail/suzaku-clipper/fllbbkeecmpkjfdpfjkbaklhfclpebhn), "
                     "[Microsoft Edge Add-ons](https://microsoftedge.microsoft.com/addons/detail/clmdefoepemipoogookdoacbpbpbcjid), "
                     "or [Firefox Add-ons](https://addons.mozilla.org/en-US/firefox/addon/suzaku-clipper/). "
                     "For manual installation, use `suzaku-clipper-chrome.zip` for Chrome and Edge or "
                     "`suzaku-clipper-firefox.zip` for Firefox. The Firefox archive is unsigned.")
    if "desktop" in targets:
        lines += ["", "GitHub desktop downloads check for updates daily and install verified updates on quit. APT and Flatpak manage their own updates. "
                  "Turn this off or check manually in **Settings → General → Software updates**."]
    lines += ["", "`SHA256SUMS.txt` has the checksum of every file.", ""]
    return "\n".join(lines)


def assemble(args: argparse.Namespace) -> None:
    targets = {t for t in args.targets.split(",") if t}
    require(targets and targets <= {"desktop", "ios", "android", "extensions"}, f"unknown targets: {args.targets!r}")
    notarized = args.macos_signing == "notarized"
    android_signed = args.android_signing == "signed"
    if args.release and "desktop" in targets:
        require(notarized, "Public desktop releases require a notarized macOS app and disk image")
    if args.release and "android" in targets:
        require(android_signed, "Public Android releases require a signed APK")
    source, output = Path(args.input), Path(args.output)
    require(source.is_dir(), f"{source} does not exist")
    require(not output.exists(), f"{output} already exists")

    expected = expected_files(args.version, targets, notarized, android_signed)
    present = sorted(str(p.relative_to(source)) for p in source.rglob("*") if not p.is_dir())
    missing = sorted(set(expected) - set(present))
    unexpected = sorted(set(present) - set(expected))
    require(not missing, f"release files are missing: {', '.join(missing)}")
    require(not unexpected, f"unexpected release files: {', '.join(unexpected)}")
    require(expected, "nothing to release")

    files = output / "files"
    files.mkdir(parents=True)
    sums = []
    for name in sorted(expected):
        require((source / name).stat().st_size > 0, f"{name} is empty")
        shutil.copyfile(source / name, files / name)
        sums.append(f"{sha256(files / name)}  {name}\n")
    if "ios" in targets:
        date = args.date or datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        entry = altstore_entry(files / f"Suzaku-{args.version}.ipa", args.repository, args.tag, args.version, date)
        text = json.dumps(entry, indent=2, ensure_ascii=False)
        metadata = files / "altstore-version.json"
        metadata.write_text(text + "\n", encoding="utf-8")
        sums.append(f"{sha256(metadata)}  {metadata.name}\n")

    if "desktop" in targets:
        check_pe(files / WINDOWS_ARCHIVE, signed=args.windows_signing == "signed")
        with (files / WINDOWS_INSTALLER).open("rb") as installer:
            require(installer.read(8) == bytes.fromhex("d0cf11e0a1b11ae1"), "Invalid MSI file header")
        package = files / f"suzaku.{args.version}.nupkg"
        require(zipfile.is_zipfile(package), "Invalid Chocolatey package")
        with zipfile.ZipFile(package) as archive:
            msi = f"tools/{WINDOWS_INSTALLER}"
            require(msi in archive.namelist() and archive.read(msi) == (files / WINDOWS_INSTALLER).read_bytes(),
                    "Chocolatey must contain the verified MSI")
            require("tools/chocolateyinstall.ps1" in archive.namelist() and
                    sha256(files / WINDOWS_INSTALLER).upper().encode() in archive.read("tools/chocolateyinstall.ps1"),
                    "Chocolatey must check the MSI checksum")
        # These are generated after Authenticode signing, so both managers pin the
        # very same bytes that the other Windows installation methods use.
        import windows_manifests
        try:
            manifests = windows_manifests.build(args.version, files / WINDOWS_INSTALLER, files / WINDOWS_ARCHIVE, files)
        except (ValueError, subprocess.CalledProcessError) as error:
            raise ReleaseError(f"Cannot generate Windows manifests: {error}") from error
        sums.extend(f"{sha256(path)}  {path.name}\n" for path in manifests)
    sums.sort(key=lambda line: line[66:])
    (files / "SHA256SUMS.txt").write_text("".join(sums), encoding="utf-8")
    download_url = f"https://github.com/{args.repository}/releases/download/{args.tag}" if args.release else ""
    notes = release_notes(args.version, targets, notarized, args.windows_signing == "signed", android_signed, download_url)
    (output / "notes.md").write_text(notes, encoding="utf-8")

    summary = [
        f"## Suzaku {args.version} release files",
        "",
        "" if args.release else "**Dry run · Nothing is published. Linux repositories use a disposable test key.**\n",
        "| File | Bytes | SHA-256 |",
        "| --- | ---: | --- |",
    ]
    summary += [f"| `{line[66:-1]}` | {(files / line[66:-1]).stat().st_size} | `{line[:64]}` |" for line in sums]
    if "android" in targets and not android_signed:
        summary += ["", "No Android `.apk` is attached: there is no release keystore, and an unsigned APK cannot be installed."]
    if "ios" in targets:
        summary += [
            "",
            "### Feather, SideStore and AltStore Classic",
            "",
            "GitHub Pages verifies the version entry against the published IPA before updating the source."
            if args.release else "Preview only. A dry run leaves the public source unchanged.",
            "",
            "```json",
            text,
            "```",
        ]
    (output / "summary.md").write_text("\n".join(summary) + "\n", encoding="utf-8")


# ---- Command line --------------------------------------------------------------------------


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)

    versions = commands.add_parser("versions")
    versions.add_argument("--root", default=str(REPO_ROOT))
    versions.add_argument("--tag", default="", help="release tag that every version must equal")
    versions.add_argument("--previous-gradle", help=f"the previous release's {GRADLE}; versionCode must be higher")

    plist = commands.add_parser("macos-plist")
    plist.add_argument("--version", required=True)
    plist.add_argument("--output", required=True)

    ipa = commands.add_parser("check-ipa")
    ipa.add_argument("ipa")
    ipa.add_argument("--version", required=True)
    ipa.add_argument("--build", required=True)

    pe = commands.add_parser("check-pe")
    pe.add_argument("archive")
    pe.add_argument("--signed", action="store_true")
    pe.add_argument("--reference", help="unsigned archive that must hold the same files")

    build = commands.add_parser("assemble")
    build.add_argument("--input", required=True)
    build.add_argument("--output", required=True)
    build.add_argument("--version", required=True)
    build.add_argument("--tag", required=True)
    build.add_argument("--repository", required=True)
    build.add_argument("--targets", required=True, help="comma-separated: desktop,ios,android")
    build.add_argument("--macos-signing", choices=("notarized", "adhoc"), default="adhoc")
    build.add_argument("--windows-signing", choices=("signed", "unsigned"), default="unsigned")
    build.add_argument("--android-signing", choices=("signed", "unsigned"), default="unsigned")
    build.add_argument("--date", default="")
    build.add_argument("--release", action="store_true", help="a real tag run, not a dry run")

    args = parser.parse_args(argv)
    try:
        if args.command == "versions":
            previous = Path(args.previous_gradle).read_text(encoding="utf-8") if args.previous_gradle else None
            for key, value in check_versions(Path(args.root), args.tag, previous).items():
                print(f"{key}={value}")
        elif args.command == "macos-plist":
            Path(args.output).write_bytes(plistlib.dumps(macos_info_plist(args.version)))
        elif args.command == "check-ipa":
            print(json.dumps(check_ipa(Path(args.ipa), args.version, args.build)))
        elif args.command == "check-pe":
            check_pe(Path(args.archive), args.signed, Path(args.reference) if args.reference else None)
        else:
            assemble(args)
    except (ReleaseError, OSError, zipfile.BadZipFile) as error:
        print(f"::error::{error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
