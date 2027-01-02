import hashlib
import io
import tarfile
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from scripts import site_releases as site


def fixture(version="0.1.0"):
    ipa = f"Suzaku-{version}.ipa"
    entry = {
        "version": version, "buildVersion": "1", "date": "2026-12-26T09:00:00Z",
        "downloadURL": f"{site.RELEASES}/download/v{version}/{ipa}",
        "size": 4096, "sha256": "a" * 64, "minOSVersion": "16.0",
        "localizedDescription": "Suzaku " + version,
    }
    names = [
        ipa, "altstore-version.json", f"Suzaku-{version}.apk",
        f"Suzaku-{version}-macos-arm64-unnotarized.dmg", "suzaku-windows-x86_64.zip",
        "suzaku-linux-x86_64.tar.gz", "suzaku-windows-x86_64.msi",
    ]
    assets = [
        {"name": name, "size": 4096, "state": "uploaded", "digest": "sha256:" + "a" * 64, "id": i}
        for i, name in enumerate(names)
    ]
    return {"draft": False, "prerelease": False, "tag_name": "v" + version, "assets": assets}, entry


class PublicDownloads(unittest.TestCase):
    def test_readme_keeps_both_button_rows_and_table_on_the_published_assets(self):
        release, entry = fixture("1.2.3")
        release["assets"][3]["name"] = "Suzaku-1.2.3-macos-arm64.dmg"
        release["assets"].append({"name": "suzaku.1.2.3.nupkg", "state": "uploaded", "size": 4096})
        with patch.object(site, "read_metadata", return_value=entry):
            _, links = site.collect([release], "v1.2.3")
        old = (Path(__file__).resolve().parents[1] / "README.md").read_text()
        updated = site.render_readme(old, links)
        for platform in ("macos", "ios", "android"):
            self.assertEqual(updated.count(links[platform]), 3)
        self.assertEqual(updated.count(links["chocolatey"]), 1)
        self.assertNotIn("-unnotarized.dmg", updated)
        self.assertIn("/latest/download/suzaku-windows-x86_64.msi", updated)
        self.assertIn("https://apps.apple.com/app/id6844010636", updated)
        self.assertEqual(site.render_readme(updated, links), updated)

    def test_partial_release_only_replaces_exact_readme_links(self):
        old = site.RELEASES + "/download/v0.1.0/Suzaku-0.1.0.apk"
        new = site.RELEASES + "/download/v0.1.2/Suzaku-0.1.2.apk"
        other = old + ".sig"
        past = f"Previous release {old}. [Signature]({other}) [IPA]({old[:-3]}ipa)"
        text = f'<a href="{old}">Android</a> [APK]({old}) {past}'
        expected = f'<a href="{new}">Android</a> [APK]({new}) {past}'
        self.assertEqual(site.render_readme(text, {"android": new}), expected)
        self.assertEqual(site.render_readme(text, {}), text)
        with self.assertRaisesRegex(ValueError, "Missing README"):
            site.render_readme(past, {"android": new})
        for bad in [new.replace("github.com", "example.org"), new.replace("v0.1.2", "v1.0.0"),
                    new + "?other", new[:-3] + "ipa"]:
            with self.subTest(bad=bad), self.assertRaisesRegex(ValueError, "Unexpected"):
                site.render_readme(text, {"android": bad})

    def test_package_repositories_do_not_replace_site_content_or_follow_links(self):
        with tempfile.TemporaryDirectory() as work:
            output = Path(work) / "site"
            output.mkdir()
            path = Path(work) / "packages.tar.gz"
            for name in ("apt/Packages", "flatpak/summary", "suzaku.sources", "index.html",
                         "../a", "flatpak/../index.html", "apt/link"):
                with self.subTest(name=name):
                    with tarfile.open(path, "w:gz") as tar:
                        member = tarfile.TarInfo(name)
                        if name == "apt/link":
                            member.type = tarfile.SYMTYPE
                            member.linkname = "../index.html"
                        else:
                            member.size = 4
                        tar.addfile(member, io.BytesIO(b"test"))
                    if name in ("apt/Packages", "flatpak/summary", "suzaku.sources"):
                        site.unpack_repositories(path, output)
                        self.assertEqual((output / name).read_bytes(), b"test")
                    else:
                        with self.assertRaises(ValueError):
                            site.unpack_repositories(path, output)
                    self.assertFalse((output / "index.html").exists())
            site.repositories(output, [])
            with self.assertRaisesRegex(ValueError, "Missing or invalid"):
                site.repositories(output, [fixture()[0]])

    def test_release_links_keep_linux_formats_and_architectures_distinct(self):
        release, entry = fixture()
        extra = {
            "linux-arm": "suzaku-linux-aarch64.tar.gz",
            "linux-appimage": "suzaku-linux-x86_64.AppImage",
            "linux-arm-appimage": "suzaku-linux-aarch64.AppImage",
            "linux-deb": "suzaku-linux-amd64.deb",
            "linux-arm-deb": "suzaku-linux-arm64.deb",
            "linux-flatpak": "suzaku-linux-x86_64.flatpak",
            "linux-arm-flatpak": "suzaku-linux-aarch64.flatpak",
            "linux-cli": "suzaku-cli-linux-x86_64.tar.gz",
            "linux-arm-cli": "suzaku-cli-linux-aarch64.tar.gz",
            "chocolatey": "suzaku.0.1.0.nupkg",
            "winget": "suzaku-winget.zip",
            "scoop": "suzaku.json",
        }
        for name in extra.values():
            release["assets"].append({"name": name, "state": "uploaded", "size": 1024})
        with patch.object(site, "read_metadata", return_value=entry):
            _, links = site.collect([release])
        html = (Path(__file__).resolve().parents[1] / "website/index.html").read_text()
        for platform, name in extra.items():
            self.assertEqual(links[platform], f"{site.RELEASES}/download/v0.1.0/{name}")
            self.assertIn(f'data-release="{platform}" href="{site.RELEASES}"', html)

    def test_only_stable_uploaded_assets_newest_version_first(self):
        older, old_entry = fixture("0.9.0")
        newer, new_entry = fixture("0.10.0")
        unpublished, _ = fixture("1.0.0")
        newer["assets"][2]["state"] = "starter"
        with patch.object(site, "read_metadata", side_effect=[new_entry, old_entry]):
            versions, links = site.collect([
                dict(unpublished, draft=True), older, dict(unpublished, prerelease=True),
                dict(unpublished, tag_name="v1.0.0-beta"), newer,
            ], "v0.10.0")
        self.assertEqual(versions, [new_entry, old_entry])
        self.assertEqual(links["ios"], new_entry["downloadURL"])
        self.assertTrue(links["android"].endswith("/v0.9.0/Suzaku-0.9.0.apk"))
        self.assertEqual(set(links), {"windows", "windows-portable", "macos", "linux", "ios", "android"})
        self.assertTrue(links["windows"].endswith("/v0.10.0/suzaku-windows-x86_64.msi"))
        self.assertTrue(links["windows-portable"].endswith("/v0.10.0/suzaku-windows-x86_64.zip"))
        with tempfile.TemporaryDirectory() as temp:
            output = Path(temp)
            (output / "altstore").mkdir()
            root = Path(__file__).resolve().parents[1]
            source = output / "altstore-source.json"
            source.write_bytes((root / "docs/altstore/altstore-source.json").read_bytes())
            page = output / "index.html"
            page.write_bytes((root / "website/index.html").read_bytes())
            site.render(output, versions, links)
            self.assertEqual(json.loads(source.read_text())["apps"][0]["versions"], versions)
            self.assertEqual(source.read_bytes(), (output / "altstore/altstore-source.json").read_bytes())
            html = page.read_text()
            for platform, value in links.items():
                self.assertIn(f'href="{value}"', html)
                self.assertNotIn(f'data-release="{platform}" href="{site.RELEASES}"', html)
            self.assertEqual(html.count(f'href="{links["windows"]}"'), 3)
            for platform in ("macos", "ios", "android"):
                self.assertEqual(html.count(f'href="{links[platform]}"'), 2)
            app_store = 'href="https://apps.apple.com/app/id6844010636"'
            downloads, _, clipper = html.partition('<section id="clipper"')
            self.assertEqual(downloads.count(app_store), 2)
            self.assertIn(app_store, clipper.split("</section>", 1)[0])
            self.assertIn("<span>Unnotarized DMG for Apple Silicon</span>", html)

    def test_refuses_broken_or_untrusted_source_entries(self):
        release, entry = fixture()
        for field, value in [
            ("sha256", "b" * 64), ("size", 1), ("version", "0.1.1"),
            ("downloadURL", "https://example.org/fake.ipa"), ("minOSVersion", ""),
            ("buildVersion", "build"),
        ]:
            with self.subTest(field=field), patch.object(site, "read_metadata", return_value={**entry, field: value}):
                with self.assertRaises(ValueError):
                    site.collect([release])
        release["assets"].pop(0)
        with self.assertRaisesRegex(ValueError, "Incomplete"):
            site.collect([release])
        with self.assertRaisesRegex(ValueError, "Expected a public"):
            site.collect([], "v0.1.0")
        self.assertEqual(site.collect([]), ([], {}))

    @patch.object(site.subprocess, "check_output")
    def test_source_entry_bytes_are_verified_before_parsing(self, run):
        blob = json.dumps(fixture()[1]).encode()
        run.return_value = blob
        asset = {"id": 105, "size": len(blob), "digest": "sha256:" + hashlib.sha256(blob).hexdigest()}
        self.assertEqual(site.read_metadata(asset), fixture()[1])
        self.assertEqual(run.call_args.args[0][-1], "repos/Fredddi43/suzaku/releases/assets/105")
        run.return_value = blob[:-1] + b"!"
        with self.assertRaisesRegex(ValueError, "checksum"):
            site.read_metadata(asset)
