"""Tests for release_tool.py and the parts of the release scripts that run on Linux.

Run: python3 -B -m unittest scripts/test_release_tool.py
"""

import contextlib
import hashlib
import io
import json
import os
import plistlib
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
import xml.etree.ElementTree as ET
import zipfile
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPTS))

import release_tool as tool  # noqa: E402
import windows_manifests as managers  # noqa: E402

ARM64 = struct.pack("<II", 0xFEEDFACF, 0x0100000C) + b"\0" * 64


def pe_file(signed):
    data = bytearray(0x400)
    data[:2] = b"MZ"
    struct.pack_into("<I", data, 0x3C, 0x80)
    data[0x80:0x84] = b"PE\0\0"
    optional = 0x80 + 24
    struct.pack_into("<H", data, optional, 0x20B)
    struct.pack_into("<I", data, optional + 108, 16)
    if signed:
        struct.pack_into("<II", data, optional + 112 + 32, 0x300, 0x100)
    return bytes(data)


def write_windows_zip(path, signed=False, exes=tool.WINDOWS_EXES):
    with zipfile.ZipFile(path, "w") as archive:
        for exe in exes:
            archive.writestr(f"suzaku-windows-x86_64/{exe}", pe_file(signed))


def write_ipa(
    path,
    version="0.1.0",
    build="1",
    extra=(),
    share=True,
    safari=True,
    safari_manifest=True,
    safari_privacy=True,
    code=ARM64,
    share_build=None,
    safari_build=None,
):
    app = "Payload/NitroUI.app"
    with zipfile.ZipFile(path, "w") as ipa:
        def bundle(folder, identifier, executable, number):
            info = {
                "CFBundleIdentifier": identifier,
                "CFBundleShortVersionString": version,
                "CFBundleVersion": number,
                "CFBundleExecutable": executable,
                "MinimumOSVersion": "16.0",
            }
            ipa.writestr(f"{folder}/Info.plist", plistlib.dumps(info, fmt=plistlib.FMT_BINARY))
            ipa.writestr(f"{folder}/{executable}", code)

        bundle(app, "com.lipphardt.suzaku", "NitroUI", build)
        ipa.writestr(f"{app}/PrivacyInfo.xcprivacy", "x")
        if share:
            bundle(f"{app}/PlugIns/SuzakuShare.appex", "com.lipphardt.suzaku.share", "SuzakuShare", share_build or build)
            ipa.writestr(f"{app}/PlugIns/SuzakuShare.appex/PrivacyInfo.xcprivacy", "x")
        if safari:
            bundle(f"{app}/PlugIns/SuzakuSafari.appex", "com.lipphardt.suzaku.safari", "SuzakuSafari", safari_build or build)
            if safari_privacy:
                ipa.writestr(f"{app}/PlugIns/SuzakuSafari.appex/PrivacyInfo.xcprivacy", "x")
            if safari_manifest:
                ipa.writestr(f"{app}/PlugIns/SuzakuSafari.appex/manifest.json", "{}")
        for name in extra:
            ipa.writestr(name, "x")


class TempCase(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.dir = Path(directory.name)

    def fails(self, pattern, function, *args, **kwargs):
        with self.assertRaisesRegex(tool.ReleaseError, pattern):
            function(*args, **kwargs)


class VersionTests(TempCase):
    def tree(self, cargo="1.2.3", marketing=("1.2.3", "1.2.3"), name="1.2.3", code=7):
        settings = "".join(f"\t\tMARKETING_VERSION = {m};\n\t\tCURRENT_PROJECT_VERSION = 4;\n" for m in marketing)
        for path, text in {
            tool.CARGO_TOML: f'[workspace.package]\nversion = "{cargo}"\nrust-version = "1.89"\n\n[workspace.dependencies]\nversion = "9"\n',
            tool.PBXPROJ: settings,
            tool.GRADLE: f'    versionCode = {code}\n    versionName = "{name}"\n',
        }.items():
            target = self.dir / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(text)
        return self.dir

    def test_the_repository_agrees_with_itself(self):
        found = tool.check_versions(tool.REPO_ROOT)
        self.assertEqual(tool.check_versions(tool.REPO_ROOT, f"v{found['version']}"), found)

    def test_reads_every_version(self):
        self.assertEqual(
            tool.check_versions(self.tree(), "v1.2.3"),
            {"version": "1.2.3", "marketing_version": "1.2.3", "ios_build": "4", "version_name": "1.2.3", "version_code": "7"},
        )

    def test_mismatches_fail(self):
        self.fails("disagree", tool.check_versions, self.tree(cargo="1.2.4"))
        self.fails("disagree", tool.check_versions, self.tree(name="1.2.4"))
        self.fails("differs between build configurations", tool.check_versions, self.tree(marketing=("1.2.3", "1.2.4")))
        for tag in ("v1.2.4", "1.2.3", "v1.2.3-rc1"):
            self.fails("does not match", tool.check_versions, self.tree(), tag)
        self.fails("MAJOR", tool.check_versions, self.tree("1.2", ("1.2",), "1.2"))

    def test_version_code_must_grow(self):
        self.fails("must be higher", tool.check_versions, self.tree(), "v1.2.3", "  versionCode = 7\n")
        tool.check_versions(self.tree(), "v1.2.3", "  versionCode = 6\n")


class MacTests(TempCase):
    def test_packager_stops_before_building_with_missing_or_incomplete_release_credentials(self):
        archive = self.dir / "placeholder.tar.gz"
        archive.touch()
        for settings in [{"REQUIRE_NOTARIZATION": "true"}, {"IS_RELEASE": "true"},
                         {"APPLE_NOTARY_KEY_ID": "missing-other-credentials"}]:
            with self.subTest(settings=settings):
                result = subprocess.run(
                    ["bash", str(SCRIPTS / "package_macos.sh"), "--archive", str(archive),
                     "--version", "1.2.3", "--out", str(self.dir / "dist")],
                    env={"PATH": os.environ["PATH"], **settings}, text=True, capture_output=True,
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("requires all credentials", result.stderr)
                self.assertNotIn("missing-other-credentials", result.stderr)
                self.assertFalse((self.dir / "dist").exists())

    def test_info_plist(self):
        target = self.dir / "Info.plist"
        self.assertEqual(tool.main(["macos-plist", "--version", "1.2.3", "--output", str(target)]), 0)
        info = plistlib.loads(target.read_bytes())
        self.assertEqual(info["CFBundleIdentifier"], "jp.lipphardt.suzaku")
        self.assertEqual((info["CFBundleShortVersionString"], info["CFBundleVersion"]), ("1.2.3", "1.2.3"))
        self.assertEqual(info["CFBundleExecutable"], "suzaku")
        self.assertEqual(
            info["CFBundleURLTypes"],
            [
                {
                    "CFBundleTypeRole": "Viewer",
                    "CFBundleURLName": "jp.lipphardt.suzaku",
                    "CFBundleURLSchemes": ["suzaku"],
                }
            ],
        )

    def test_shared_constants_match_their_sources(self):
        script = (SCRIPTS / "package_macos.sh").read_text()
        self.assertIn(f'BUNDLE_ID="{tool.MACOS_BUNDLE_ID}"', script)
        self.assertIn(f'MIN_MACOS="{tool.MACOS_MIN_VERSION}"', script)
        workflow = (tool.REPO_ROOT / ".github/workflows/release.yml").read_text()
        self.assertIn(f"MACOSX_DEPLOYMENT_TARGET: '{tool.MACOS_MIN_VERSION}'", workflow)
        tray = (tool.REPO_ROOT / "crates/phoenix-desktop/src/tray_app.rs").read_text()
        self.assertIn(f'TRAY_ID: &str = "{tool.MACOS_BUNDLE_ID}"', tray)
        open_link = (tool.REPO_ROOT / "crates/phoenix-desktop/src/open_link.rs").read_text()
        self.assertIn(f'SCHEME: &str = "{tool.MACOS_URL_SCHEME}"', open_link)
        server = (tool.REPO_ROOT / "crates/phoenixd/src/main.rs").read_text()
        self.assertIn(tool.macos_info_plist("1.2.3")["NSBonjourServices"][0] + ".local.", server)


class IpaTests(TempCase):
    def check(self, **kwargs):
        path = self.dir / "Suzaku-0.1.0.ipa"
        write_ipa(path, **kwargs)
        return tool.check_ipa(path, "0.1.0", "1")

    def test_valid(self):
        self.assertEqual(self.check()["minimum_os"], "16.0")

    def test_invalid(self):
        self.fails("provisioning profile", self.check, extra=["Payload/NitroUI.app/embedded.mobileprovision"])
        self.fails("outside Payload", self.check, extra=["Symbols/a.symbols"])
        self.fails("exactly one app", self.check, extra=["Payload/Other.app/Info.plist"])
        self.fails("SuzakuShare", self.check, share=False)
        self.fails("SuzakuSafari", self.check, safari=False)
        self.fails("SuzakuSafari.appex/manifest.json", self.check, safari_manifest=False)
        self.fails("SuzakuSafari.appex/PrivacyInfo.xcprivacy", self.check, safari_privacy=False)
        self.fails("CFBundleVersion", self.check, share_build="2")
        self.fails("CFBundleVersion", self.check, safari_build="2")
        self.fails("CFBundleShortVersionString", self.check, version="0.2.0")
        self.fails("arm64", self.check, code=struct.pack("<II", 0xFEEDFACF, 0x01000007) + b"\0" * 8)


class PeTests(TempCase):
    def test_signature_detection(self):
        self.assertTrue(tool.pe_has_signature(pe_file(True)))
        self.assertFalse(tool.pe_has_signature(pe_file(False)))
        self.fails("not a PE", tool.pe_has_signature, b"ELF")

    def test_archives(self):
        unsigned, signed, short = (self.dir / n for n in ("unsigned.zip", "signed.zip", "short.zip"))
        write_windows_zip(unsigned)
        write_windows_zip(signed, signed=True)
        write_windows_zip(short, exes=("suzaku.exe",))
        tool.check_pe(signed, True, unsigned)
        tool.check_pe(unsigned, False)
        self.fails("without an Authenticode", tool.check_pe, unsigned, True)
        self.fails("has no", tool.check_pe, short, False)
        with zipfile.ZipFile(signed, "a") as archive:
            archive.writestr("suzaku-windows-x86_64/extra.dll", "x")
        self.fails("same files", tool.check_pe, signed, True, unsigned)


class WindowsInstallerTests(unittest.TestCase):
    @unittest.skipUnless(shutil.which("pwsh"), "PowerShell is required to exercise Chocolatey scripts")
    def test_chocolatey_checks_the_msi_even_without_get_file_hash(self):
        script = SCRIPTS / "windows/chocolatey/tools/chocolateyinstall.ps1"
        with tempfile.TemporaryDirectory() as tmp:
            installer = Path(tmp) / tool.WINDOWS_INSTALLER
            installer.write_bytes(b"verified installer")
            (Path(tmp) / script.name).write_text(
                script.read_text().replace("@SHA256@", tool.sha256(installer).upper())
            )
            command = """
                $ErrorActionPreference = 'Stop'
                function Get-FileHash { throw 'Unavailable in the Chocolatey host' }
                function Install-ChocolateyInstallPackage {
                    param($PackageName, $FileType, $File, $SilentArgs, $ValidExitCodes)
                    if ($FileType -ne 'msi' -or $SilentArgs -notmatch 'ALLUSERS=1') { throw 'Unexpected scope' }
                    'MSI accepted'
                }
                & ./chocolateyinstall.ps1
            """
            args = ["pwsh", "-NoProfile", "-NonInteractive", "-Command", command]
            good = subprocess.run(args, cwd=tmp, capture_output=True, text=True)
            self.assertEqual(good.returncode, 0, good.stderr)
            self.assertIn("MSI accepted", good.stdout)
            installer.write_bytes(b"modified installer")
            bad = subprocess.run(args, cwd=tmp, capture_output=True, text=True)
            self.assertNotEqual(bad.returncode, 0)
            self.assertNotIn("MSI accepted", bad.stdout)
            self.assertIn("does not match the release checksum", bad.stderr)

    def test_interactive_setup_offers_both_scopes_and_a_real_opt_out(self):
        ns = {"w": "http://schemas.microsoft.com/wix/2006/wi"}
        product = ET.parse(SCRIPTS / "windows/Suzaku.wxs").find("w:Product", ns)
        props = {p.get("Id"): p.get("Value") for p in product.findall("w:Property", ns)}
        self.assertEqual((props["ALLUSERS"], props["ScopeChoice"]), ("2", "everyone"))
        self.assertIsNone(props["MSIINSTALLPERUSER"])
        self.assertEqual(props["SUZAKUAUTOUPDATE"], "1")
        dialog = product.find("w:UI/w:Dialog[@Id='SuzakuScopeDlg']", ns)
        check = dialog.find("w:Control[@Type='CheckBox']", ns)
        self.assertEqual(check.get("CheckBoxValue"), props[check.get("Property")])
        events = dialog.findall("w:Control[@Id='Install']/w:Publish", ns)
        settings = {(e.get("Property"), e.get("Value")): e.text for e in events}
        self.assertEqual(settings["MSIINSTALLPERUSER", "1"], 'ScopeChoice = "me"')
        self.assertEqual(settings["MSIINSTALLPERUSER", "{}"], 'ScopeChoice = "everyone"')
        self.assertEqual(settings["SUZAKUAUTOUPDATE", "0"], "NOT " + check.get("Property"))
        self.assertEqual(settings["SUZAKUAUTOUPDATE", "1"], check.get("Property"))
        self.assertEqual(max(events, key=lambda e: int(e.get("Order"))).get("Event"), "EndDialog")


class AssembleTests(TempCase):
    def test_release_buttons_only_link_to_this_tags_files_and_scope_the_manual_upgrade_note(self):
        targets = {"desktop", "ios", "android"}
        for version, signed in [("0.1.1", True), ("0.1.2", True), ("0.1.3", False)]:
            url = f"https://github.com/Fredddi43/suzaku/releases/download/v{version}"
            notarized = version != "0.1.1"
            notes = tool.release_notes(version, targets, notarized, False, signed, url)
            downloads = re.findall(r"\]\(" + re.escape(url) + r"/([^)]+)\)", notes)
            self.assertEqual(len(downloads), 9 if signed else 8)
            generated = {managers.WINGET, managers.SCOOP}
            self.assertTrue(generated <= set(downloads))
            self.assertTrue(set(downloads) - generated <= set(tool.expected_files(version, targets, notarized, signed)))
            self.assertEqual("Install this update manually once" in notes, version in {"0.1.1", "0.1.2"})
            self.assertEqual("Apple notarization" in notes, notarized)
            self.assertNotIn(tool.MACOS_ARCHIVE, downloads)
            self.assertIn(tool.dmg_name(version, notarized), downloads)
            self.assertLess(notes.index("**[Windows MSI]"), notes.index("- **macOS**"))
        self.assertNotIn("releases/download/", tool.release_notes("0.1.1", targets, False, False, False))

    def inputs(self, dmg="Suzaku-0.1.0-macos-arm64-unnotarized.dmg", apk=False, signed=False):
        source = self.dir / "in"
        source.mkdir()
        for name in (dmg, tool.MACOS_ARCHIVE, *tool.LINUX_PACKAGES):
            (source / name).write_bytes(name.encode())
        write_windows_zip(source / tool.WINDOWS_ARCHIVE, signed)
        (source / tool.WINDOWS_INSTALLER).write_bytes(bytes.fromhex("d0cf11e0a1b11ae1"))
        with zipfile.ZipFile(source / "suzaku.0.1.0.nupkg", "w") as package:
            package.write(source / tool.WINDOWS_INSTALLER, "tools/" + tool.WINDOWS_INSTALLER)
            package.writestr("tools/chocolateyinstall.ps1", tool.sha256(source / tool.WINDOWS_INSTALLER).upper())
        write_ipa(source / "Suzaku-0.1.0.ipa")
        if apk:
            (source / "Suzaku-0.1.0.apk").write_bytes(b"apk")
        return source

    def run_tool(self, *extra, targets="desktop,ios,android"):
        errors = io.StringIO()
        with contextlib.redirect_stderr(errors), patch.object(
            managers, "product_code", return_value="{0A48C8E9-46BC-4DA2-8F26-7261B38C7723}"
        ):
            code = tool.main([
                "assemble", "--input", str(self.dir / "in"), "--output", str(self.dir / "out"),
                "--version", "0.1.0", "--tag", "v0.1.0", "--repository", "Fredddi43/suzaku",
                "--targets", targets, "--date", "2026-12-24T00:00:00Z", *extra,
            ])
        return code, errors.getvalue()

    def test_public_desktop_release_cannot_fall_back_to_an_adhoc_image(self):
        self.inputs()
        self.assertIn("require a notarized macOS", self.run_tool("--release")[1])
        self.assertIn("require a signed APK", self.run_tool("--release", "--macos-signing", "notarized")[1])
        self.assertFalse((self.dir / "out").exists())

    def test_tagged_release_with_notarization_and_unsigned_windows(self):
        self.inputs(dmg=tool.dmg_name("0.1.0", True), apk=True)
        result = self.run_tool("--release", "--macos-signing", "notarized", "--android-signing", "signed")
        self.assertEqual(result, (0, ""))
        notes = (self.dir / "out/notes.md").read_text()
        self.assertNotIn("unknown publisher", notes)
        self.assertIn("https://get.microsoft.com/installer/download/9NDL6WX7CZ6B", notes)
        self.assertIn("winget install --id 9NDL6WX7CZ6B --source msstore --exact", notes)
        self.assertNotIn("-unnotarized.dmg", notes)
        self.assertIn("drag **Suzaku.app** to Applications", notes)

    def test_clipper_downloads_include_live_store_listings(self):
        notes = tool.release_notes("0.1.3", {"extensions"}, False, False, False)
        self.assertIn("https://chromewebstore.google.com/detail/suzaku-clipper/fllbbkeecmpkjfdpfjkbaklhfclpebhn", notes)
        self.assertIn("https://microsoftedge.microsoft.com/addons/detail/clmdefoepemipoogookdoacbpbpbcjid", notes)
        self.assertIn("https://addons.mozilla.org/en-US/firefox/addon/suzaku-clipper/", notes)
        self.assertNotIn("get.microsoft.com/installer", notes)

    def test_windows_managers_pin_final_release_packages_and_both_msi_scopes(self):
        self.inputs(signed=True)
        self.assertEqual(self.run_tool("--windows-signing", "signed"), (0, ""))
        files = self.dir / "out/files"
        base = "https://github.com/Fredddi43/suzaku/releases/download/v0.1.0/"
        manifest = json.loads((files / managers.SCOOP).read_text())
        self.assertEqual(manifest["architecture"], {"64bit": {
            "url": base + tool.WINDOWS_ARCHIVE, "hash": tool.sha256(files / tool.WINDOWS_ARCHIVE),
        }})
        self.assertEqual(manifest["extract_dir"], tool.WINDOWS_ARCHIVE[:-4])
        self.assertEqual(set(manifest["bin"]), set(tool.WINDOWS_EXES))
        self.assertEqual(manifest["shortcuts"], [["suzaku.exe", "Suzaku"]])
        with zipfile.ZipFile(files / managers.WINGET) as archive:
            self.assertCountEqual(archive.namelist(), [
                "Suzaku.Suzaku.yaml", "Suzaku.Suzaku.installer.yaml", "Suzaku.Suzaku.locale.en-US.yaml",
            ])
            installer = archive.read("Suzaku.Suzaku.installer.yaml").decode()
            self.assertEqual(installer.count(base + tool.WINDOWS_INSTALLER), 2)
            self.assertEqual(installer.count(tool.sha256(files / tool.WINDOWS_INSTALLER).upper()), 2)
            self.assertIn(managers.UPGRADE, installer)
            machine, user = installer.split("Scope: user")
            self.assertIn("Scope: machine", machine)
            self.assertNotIn("MSIINSTALLPERUSER", machine)
            self.assertIn("ALLUSERS=2 MSIINSTALLPERUSER=1", user)

    def test_msi_identity_must_match_the_release(self):
        code = "{0A48C8E9-46BC-4DA2-8F26-7261B38C7723}"
        properties = {"Manufacturer": "Suzaku", "ProductName": "Suzaku", "ProductVersion": "1.2.3",
                      "UpgradeCode": managers.UPGRADE, "ALLUSERS": "2", "ProductCode": code}
        with patch.object(managers.subprocess, "run") as run:
            def product(values):
                run.return_value.stdout = "\n\n\n" + "\n".join(f"{k}\t{v}" for k, v in values.items())
                return managers.product_code(self.dir / "package.msi", "1.2.3")
            self.assertEqual(product(properties), code)
            for key in properties:
                with self.subTest(key=key), self.assertRaises(ValueError):
                    product({**properties, key: "other"})
            with self.assertRaises(ValueError):
                product(dict(properties, ProductCode=managers.UPGRADE))

    def test_dry_run_without_any_account(self):
        self.inputs()
        self.assertEqual(self.run_tool(), (0, ""))
        files = self.dir / "out/files"
        names = sorted(p.name for p in files.iterdir() if p.name != "SHA256SUMS.txt")
        sums = [line.split("  ") for line in (files / "SHA256SUMS.txt").read_text().splitlines()]
        self.assertEqual([name for _, name in sums], names)
        for digest, name in sums:
            self.assertEqual(digest, hashlib.sha256((files / name).read_bytes()).hexdigest())
        notes = (self.dir / "out/notes.md").read_text()
        self.assertIn("not notarized", notes)
        self.assertNotIn("unknown publisher", notes)
        self.assertIn("https://get.microsoft.com/installer/download/9NDL6WX7CZ6B", notes)
        self.assertIn(tool.WINDOWS_INSTALLER, notes)
        self.assertIn("Everyone on this PC", notes)
        self.assertIn("Just me", notes)
        self.assertIn("Code signing policy", notes)
        self.assertIn("Settings → General → Software updates", notes)
        self.assertNotIn(".apk", notes)
        self.assertIn("No Android `.apk`", (self.dir / "out/summary.md").read_text())

        ipa = files / "Suzaku-0.1.0.ipa"
        entry = json.loads((files / "altstore-version.json").read_text())
        self.assertEqual(entry["downloadURL"], "https://github.com/Fredddi43/suzaku/releases/download/v0.1.0/Suzaku-0.1.0.ipa")
        self.assertEqual((entry["version"], entry["buildVersion"], entry["minOSVersion"]), ("0.1.0", "1", "16.0"))
        self.assertEqual((entry["size"], entry["sha256"]), (ipa.stat().st_size, tool.sha256(ipa)))
        self.assertEqual(entry["date"], "2026-12-24T00:00:00Z")
        for line in notes.splitlines():
            for name in re.findall(r"`(Suzaku-[^`]+|suzaku-[^`]+\.(?:zip|gz))`", line):
                self.assertTrue((files / name).is_file(), name)

    def test_extension_archives_are_required_and_checksummed(self):
        source = self.dir / "in"
        source.mkdir()
        names = ["suzaku-clipper-chrome.zip", "suzaku-clipper-firefox.zip"]
        self.assertRegex(self.run_tool(targets="extensions")[1], "missing: suzaku-clipper-chrome")
        for name in names:
            (source / name).write_bytes(name.encode())
        self.assertEqual(self.run_tool(targets="extensions"), (0, ""))
        sums = (self.dir / "out/files/SHA256SUMS.txt").read_text()
        for name in names:
            self.assertIn(f"{hashlib.sha256(name.encode()).hexdigest()}  {name}", sums)

    def test_fully_signed(self):
        self.inputs(dmg="Suzaku-0.1.0-macos-arm64.dmg", apk=True, signed=True)
        code, errors = self.run_tool("--macos-signing", "notarized", "--windows-signing", "signed", "--android-signing", "signed")
        self.assertEqual((code, errors), (0, ""))
        self.assertTrue((self.dir / "out/files/Suzaku-0.1.0.apk").is_file())
        self.assertIn("Dry run", (self.dir / "out/summary.md").read_text())

    def test_missing_and_unexpected_files_fail(self):
        source = self.inputs()
        self.assertRegex(self.run_tool("--android-signing", "signed")[1], r"missing: Suzaku-0\.1\.0\.apk")
        (source / "Suzaku-0.1.0.apk").write_bytes(b"apk")
        self.assertRegex(self.run_tool()[1], r"unexpected release files: Suzaku-0\.1\.0\.apk")
        (source / "Suzaku-0.1.0.apk").unlink()
        self.assertRegex(self.run_tool("--windows-signing", "signed")[1], "without an Authenticode")
        self.assertEqual(self.run_tool("--windows-signing", "signed")[0], 1)

    def test_linux_downloads_for_both_architectures_and_signed_feeds_are_required(self):
        source = self.inputs()
        for name in ("suzaku-linux-x86_64.AppImage", "suzaku-linux-aarch64.AppImage",
                     "suzaku-cli-linux-x86_64.tar.gz", "suzaku-cli-linux-aarch64.tar.gz",
                     "suzaku-linux-amd64.deb", "suzaku-linux-arm64.deb",
                     "suzaku-linux-x86_64.flatpak", "suzaku-linux-aarch64.flatpak",
                     "suzaku-linux-repositories.tar.gz", "suzaku-ffmpeg-source.tar.gz"):
            with self.subTest(name=name):
                (source / name).unlink()
                self.assertIn("missing: " + name, self.run_tool()[1])
                (source / name).write_bytes(name.encode())

    def test_windows_installer_is_required_and_must_be_an_msi(self):
        source = self.inputs()
        installer = source / tool.WINDOWS_INSTALLER
        installer.unlink()
        self.assertIn("missing: " + tool.WINDOWS_INSTALLER, self.run_tool()[1])
        installer.write_bytes(b"invalid installer")
        self.assertIn("Invalid MSI file header", self.run_tool()[1])

    def test_chocolatey_must_bundle_the_exact_verified_msi(self):
        source = self.inputs()
        (source / "suzaku.0.1.0.nupkg").write_bytes(b"not a package")
        self.assertIn("Invalid Chocolatey package", self.run_tool()[1])
        (self.dir / "out").rename(self.dir / "invalid-output")
        with zipfile.ZipFile(source / "suzaku.0.1.0.nupkg", "w") as package:
            package.writestr("tools/" + tool.WINDOWS_INSTALLER, b"another installer")
        self.assertIn("Chocolatey must contain the verified MSI", self.run_tool()[1])

    def test_only_ios(self):
        source = self.inputs()
        for path in source.iterdir():
            if path.suffix != ".ipa":
                path.unlink()
        self.assertEqual(self.run_tool(targets="ios"), (0, ""))
        self.assertEqual(len((self.dir / "out/files/SHA256SUMS.txt").read_text().splitlines()), 2)


class AndroidScriptTests(TempCase):
    """The shell scripts against fake SDK tools."""

    KEYS = {
        "ANDROID_KEYSTORE_BASE64": "a2V5", "ANDROID_KEYSTORE_PASSWORD": "store-pw",
        "ANDROID_KEY_ALIAS": "suzaku", "ANDROID_KEY_PASSWORD": "key-pw",
    }

    def setUp(self):
        super().setUp()
        self.temp = self.dir / "temp"
        self.temp.mkdir()
        (self.dir / "sdk/build-tools/9.0.0").mkdir(parents=True)  # older than 36 despite sorting last as text
        (self.dir / "sdk/build-tools/36.0.0").mkdir()
        (self.dir / "in.apk").write_bytes(b"unsigned")

    def fake(self, name, body):
        path = self.dir / "sdk/build-tools/36.0.0" / name
        path.write_text("#!/bin/bash\n" + body)
        path.chmod(0o755)

    def run_script(self, name, *args, **env):
        base = {"PATH": os.environ["PATH"], "HOME": str(self.dir), "ANDROID_HOME": str(self.dir / "sdk"), "RUNNER_TEMP": str(self.temp)}
        return subprocess.run([str(SCRIPTS / name), *map(str, args)], env={**base, **env}, capture_output=True, text=True)

    def signer(self, subject):
        self.fake("apksigner", f"""
if [ "$1" = sign ]; then
  echo "$*" > "{self.dir}/args"
  while [ $# -gt 0 ]; do case "$1" in --out) cp "$3" "$2"; shift ;; --ks) cp "$2" "{self.dir}/seen-key"; shift ;; esac; shift; done
else echo "Signer #1 certificate DN: {subject}"; fi
""")

    def test_signing(self):
        self.signer("CN=Suzaku")
        result = self.run_script("sign_android_apk.sh", self.dir / "in.apk", self.dir / "out.apk", **self.KEYS)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.dir / "seen-key").read_bytes(), b"key")
        self.assertEqual(list(self.temp.iterdir()), [], "the keystore must be deleted")
        self.assertNotIn("-pw", (self.dir / "args").read_text() + result.stdout, "passwords stay off the command line")

    def test_debug_key_and_partial_configuration_fail(self):
        self.signer("C=US, O=Android, CN=Android Debug")
        result = self.run_script("sign_android_apk.sh", self.dir / "in.apk", self.dir / "out.apk", **self.KEYS)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse((self.dir / "out.apk").exists())
        for missing in self.KEYS:
            keys = {k: v for k, v in self.KEYS.items() if k != missing}
            result = self.run_script("sign_android_apk.sh", self.dir / "in.apk", self.dir / "out.apk", **keys)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(missing, result.stderr)

    def badging(self, version="0.1.0", abi="'arm64-v8a'", extra="true"):
        self.fake("zipalign", "exit 0\n")
        self.fake("aapt2", f"""echo "package: name='com.lipphardt.suzaku' versionCode='1' versionName='{version}' compileSdkVersion='36'"
echo "native-code: {abi}"
{extra}
""")
        return self.run_script("check_android_apk.sh", self.dir / "in.apk", "0.1.0", "1")

    def test_apk_check(self):
        self.assertEqual(self.badging().returncode, 0)
        self.assertIn("identity", self.badging(version="0.1.1").stderr)
        self.assertIn("ABIs", self.badging(abi="'arm64-v8a' 'x86_64'").stderr)
        self.assertIn("debuggable", self.badging(extra="echo application-debuggable").stderr)


if __name__ == "__main__":
    unittest.main()
