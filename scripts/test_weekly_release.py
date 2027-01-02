"""Unit and integration tests for scripts/weekly_release.py."""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))

import release_tool  # noqa: E402
import weekly_release as wr  # noqa: E402


def _git(cwd: Path, *args: str) -> str:
    proc = subprocess.run(
        ["git", *args],
        cwd=str(cwd),
        capture_output=True,
        text=True,
        check=True,
    )
    return proc.stdout


def _make_sample_repo(
    root: Path,
    *,
    version: str = "0.1.3",
    version_code: int = 4,
    ext_version: str = "0.2.2",
) -> None:
    _git(root, "init", "-b", "main")
    _git(root, "config", "user.name", "Test Maintainer")
    _git(root, "config", "user.email", "test@example.com")

    (root / "Cargo.toml").write_text(
        '[workspace]\n'
        'resolver = "3"\n'
        'members = [\n'
        '    "crates/phoenix-core",\n'
        '    "crates/phoenix-desktop",\n'
        '    "crates/pinned-helper",\n'
        '    # "crates/commented-out",\n'
        ']\n\n'
        '[workspace.package]\n'
        f'version = "{version}"\n'
        'edition = "2024"\n',
        encoding="utf-8",
    )
    for crate in ("phoenix-core", "phoenix-desktop"):
        cdir = root / "crates" / crate
        (cdir / "src").mkdir(parents=True)
        (cdir / "Cargo.toml").write_text(
            f'[package]\nname = "{crate}"\nversion.workspace = true\n',
            encoding="utf-8",
        )
        (cdir / "src" / "lib.rs").write_text("pub fn ok() -> bool { true }\n", encoding="utf-8")

    # Pinned-version workspace member (does NOT inherit workspace version).
    pdir = root / "crates" / "pinned-helper"
    (pdir / "src").mkdir(parents=True)
    (pdir / "Cargo.toml").write_text(
        '[package]\nname = "pinned-helper"\nversion = "9.9.9"\n',
        encoding="utf-8",
    )
    (pdir / "src" / "lib.rs").write_text("pub fn pinned() {}\n", encoding="utf-8")

    # Include a third-party crate sharing the exact same version string (like lru-slab 0.1.3)
    # and a version-disambiguated workspace dependency entry.
    (root / "Cargo.lock").write_text(
        'version = 4\n\n'
        '[[package]]\n'
        'name = "lru-slab"\n'
        f'version = "{version}"\n'
        'source = "registry+https://github.com/rust-lang/crates.io-index"\n\n'
        '[[package]]\n'
        'name = "phoenix-core"\n'
        f'version = "{version}"\n\n'
        '[[package]]\n'
        'name = "phoenix-desktop"\n'
        f'version = "{version}"\n'
        'dependencies = [\n'
        f' "phoenix-core {version}",\n'
        ' "pinned-helper",\n'
        ']\n\n'
        '[[package]]\n'
        'name = "pinned-helper"\n'
        'version = "9.9.9"\n',
        encoding="utf-8",
    )

    (root / "mobile").mkdir(parents=True)
    (root / "mobile" / "package.json").write_text(
        json.dumps({"name": "phoenix-mobile", "version": version}, indent=2) + "\n",
        encoding="utf-8",
    )
    (root / "mobile" / "src").mkdir(parents=True)
    (root / "mobile" / "src" / "App.tsx").write_text("export const App = () => null;\n", encoding="utf-8")

    gradle_path = root / wr.GRADLE
    gradle_path.parent.mkdir(parents=True)
    gradle_path.write_text(
        'android {\n'
        '  defaultConfig {\n'
        f'    versionCode = {version_code}\n'
        f'    versionName = "{version}"\n'
        '  }\n'
        '}\n',
        encoding="utf-8",
    )

    ios_pbx = root / wr.IOS_PBXPROJ
    ios_pbx.parent.mkdir(parents=True)
    ios_pbx.write_text(
        f'\t\t\t\tMARKETING_VERSION = {version};\n'
        f'\t\t\t\tCURRENT_PROJECT_VERSION = {version_code};\n'
        f'\t\t\t\tMARKETING_VERSION = {version};\n'
        f'\t\t\t\tCURRENT_PROJECT_VERSION = {version_code};\n',
        encoding="utf-8",
    )

    safari_pbx = root / wr.SAFARI_MAC_PBXPROJ
    safari_pbx.parent.mkdir(parents=True)
    safari_pbx.write_text(
        '\t\t\t\tCURRENT_PROJECT_VERSION = 1;\n'
        '\t\t\t\tMARKETING_VERSION = 0.1.0;\n',
        encoding="utf-8",
    )

    manifest = root / wr.BROWSER_MANIFEST
    manifest.parent.mkdir(parents=True)
    manifest.write_text(
        json.dumps({"manifest_version": 3, "name": "Suzaku Clipper", "version": ext_version}, indent=2) + "\n",
        encoding="utf-8",
    )
    (manifest.parent / "popup.js").write_text("console.log('clipper');\n", encoding="utf-8")

    for rel, body in (
        (f"{wr.ANDROID_CHANGELOG_DIR}/{version_code}.txt", "Initial notes.\n"),
        (wr.IOS_RELEASE_NOTES, "Initial iOS notes.\n"),
        (wr.MACOS_SAFARI_RELEASE_NOTES, "Initial Safari notes.\n"),
    ):
        p = root / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(body, encoding="utf-8")

    _git(root, "add", ".")
    _git(root, "commit", "-m", f"Release {version}")
    _git(root, "tag", f"v{version}")


class ClassificationTests(unittest.TestCase):
    def test_non_shipping_and_test_paths_are_ignored(self) -> None:
        summary = wr.classify_changes(
            [
                "README.md",
                "bucket/suzaku.json",
                "Casks/suzaku.rb",
                "docs/release/APP_STORE_SUBMISSION.md",
                "website/index.html",
                "website/plugins-source.json",
                "registry/catalog.json",
                ".github/workflows/ci.yml",
                ".agents/HANDOFF.md",
                "scripts/weekly_release.py",
                "scripts/test_weekly_release.py",
                "scripts/test_publish_extensions.mjs",
                "scripts/windows/test-installer.ps1",
                "scripts/windows/test-managers.ps1",
                "mobile/tests/panel-bottom-and-glass.test.mjs",
                "mobile/biome.json",
                "mobile/.gitignore",
                "mobile/scripts/benchmark-grid.mjs",
                "mobile/scripts/simulator-smoke.mjs",
                "mobile/Modules/SuzakuNative/android/src/test/SmokeTest.kt",
                "crates/phoenix-core/tests/integration.rs",
                "crates/phoenix-index/benches/search.rs",
                "crates/phoenix-media/examples/probe.rs",
                "extensions/browser/tests/manifest.test.mjs",
                "extensions/browser/README.md",
                "extensions/browser/package.json",
            ]
        )
        self.assertFalse(summary.should_release)
        self.assertEqual(summary.desktop, ())
        self.assertEqual(summary.mobile, ())
        self.assertEqual(summary.browser_extension, ())
        self.assertEqual(summary.safari_extension, ())

    def test_shipping_surfaces_and_packaging_scripts_are_classified_cleanly(self) -> None:
        summary = wr.classify_changes(
            [
                "crates/phoenix-desktop/src/grid.rs",
                "scripts/linux/package.sh",
                "scripts/package_macos.sh",
                "scripts/homebrew_cask.py",
                "scripts/desktop-update-public.key",
                "rust-toolchain.toml",
                "mobile/src/ui/chrome/AppFrame.tsx",
                "scripts/build_ios_sideload.sh",
                "scripts/lib/ios_lane_lock.sh",
                "extensions/browser/popup.js",
                "extensions/safari-macos/Extension/SafariWebExtensionHandler.swift",
                "fastlane/metadata/macos-safari/en-US/description.txt",
                "docs/architecture.md",
            ]
        )
        self.assertTrue(summary.should_release)
        self.assertIn("scripts/linux/package.sh", summary.desktop)
        self.assertIn("scripts/package_macos.sh", summary.desktop)
        self.assertIn("rust-toolchain.toml", summary.desktop)
        self.assertIn("scripts/build_ios_sideload.sh", summary.mobile)
        self.assertIn("scripts/lib/ios_lane_lock.sh", summary.mobile)
        self.assertNotIn("fastlane/metadata/macos-safari/en-US/description.txt", summary.mobile)
        self.assertIn("fastlane/metadata/macos-safari/en-US/description.txt", summary.safari_extension)
        self.assertEqual(summary.ignored, ("docs/architecture.md",))

    def test_browser_extension_change_implies_safari_extension_change(self) -> None:
        summary = wr.classify_changes(["extensions/browser/background.js"])
        self.assertTrue(summary.should_release)
        self.assertFalse(summary.desktop_changed)
        self.assertFalse(summary.mobile_changed)
        self.assertTrue(summary.browser_extension_changed)
        self.assertTrue(summary.safari_extension_changed)


class WeeklyReleaseFlowTests(unittest.TestCase):
    def test_skips_when_no_commits_or_only_docs_changed_since_last_tag(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _make_sample_repo(repo)

            plan_same = wr.plan_release(repo)
            self.assertFalse(plan_same.should_release)
            self.assertEqual(plan_same.base_tag, "v0.1.3")

            (repo / "docs").mkdir()
            (repo / "docs" / "notes.md").write_text("docs only\n", encoding="utf-8")
            (repo / "website").mkdir()
            (repo / "website" / "index.html").write_text("<h1>Suzaku</h1>\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-m", "docs: update site and notes")

            res = wr.prepare_release(repo)
            self.assertFalse(res.plan.should_release)
            self.assertEqual(res.modified_files, ())
            self.assertEqual(release_tool.read_versions(repo)["version"], "0.1.3")

    def test_prepares_idempotently_and_protects_third_party_and_pinned_crates(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _make_sample_repo(repo)

            (repo / "crates" / "phoenix-desktop" / "src" / "lib.rs").write_text(
                "pub fn ok() -> bool { true }\npub fn improved() -> bool { true }\n",
                encoding="utf-8",
            )
            (repo / "mobile" / "src" / "App.tsx").write_text("export const App = () => 'ok';\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-m", "fix(mobile): improve bottom navigation spacing (#76)")

            # Dry run reports planned files without touching disk.
            dry = wr.prepare_release(repo, dry_run=True)
            self.assertTrue(dry.plan.should_release)
            self.assertEqual(dry.plan.next_version, "0.1.4")
            self.assertEqual(dry.plan.next_tag, "v0.1.4")
            self.assertEqual(dry.plan.next_version_code, 5)
            self.assertEqual(dry.plan.next_extension_version, "0.2.2")
            self.assertNotIn(wr.BROWSER_MANIFEST, dry.modified_files)
            self.assertEqual(release_tool.read_versions(repo)["version"], "0.1.3")

            # Live prepare writes all lockstep files and passes release_tool.check_versions.
            res = wr.prepare_release(repo)
            self.assertEqual(res.plan.next_version, "0.1.4")
            self.assertEqual(res.plan.next_version_code, 5)
            self.assertEqual(release_tool.read_versions(repo)["version"], "0.1.4")
            self.assertEqual(release_tool.read_versions(repo)["version_code"], "5")
            self.assertEqual(release_tool.read_versions(repo)["ios_build"], "5")
            self.assertEqual(wr.read_extension_version(repo), "0.2.2")

            # Third-party lru-slab stays 0.1.3, pinned-helper stays 9.9.9, workspace crates + versioned dep move to 0.1.4.
            lock = (repo / "Cargo.lock").read_text(encoding="utf-8")
            self.assertIn('name = "lru-slab"\nversion = "0.1.3"', lock)
            self.assertIn('name = "pinned-helper"\nversion = "9.9.9"', lock)
            self.assertIn('name = "phoenix-core"\nversion = "0.1.4"', lock)
            self.assertIn('name = "phoenix-desktop"\nversion = "0.1.4"', lock)
            self.assertIn('"phoenix-core 0.1.4"', lock)

            # Running prepare a second time before tagging is 100% idempotent (no 5 -> 6 double bump).
            second = wr.prepare_release(repo)
            self.assertEqual(second.plan.next_version, "0.1.4")
            self.assertEqual(second.plan.next_version_code, 5)
            self.assertEqual(second.modified_files, ())

    def test_bumps_browser_extension_manifest_including_2_and_4_part_mv3_versions(self) -> None:
        for start_ver, expected_ver in (("0.2.2", "0.2.3"), ("0.3", "0.4"), ("0.2.2.1", "0.2.2.2")):
            with self.subTest(start_ver=start_ver), tempfile.TemporaryDirectory() as tmp:
                repo = Path(tmp)
                _make_sample_repo(repo, ext_version=start_ver)

                (repo / "extensions" / "browser" / "popup.js").write_text("console.log('v2');\n", encoding="utf-8")
                _git(repo, "add", ".")
                _git(repo, "commit", "-m", "fix(clipper): improve batch capture")

                res = wr.prepare_release(repo)
                self.assertTrue(res.plan.should_release)
                self.assertTrue(res.plan.changes.browser_extension_changed)
                self.assertEqual(res.plan.next_extension_version, expected_ver)
                self.assertIn(wr.BROWSER_MANIFEST, res.modified_files)
                self.assertEqual(wr.read_extension_version(repo), expected_ver)

    def test_respects_manual_version_and_code_bump_above_last_tag(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _make_sample_repo(repo, version="0.1.3", version_code=4)

            (repo / wr.CARGO_TOML).write_text(
                wr.update_cargo_toml_version((repo / wr.CARGO_TOML).read_text(encoding="utf-8"), "0.2.0"),
                encoding="utf-8",
            )
            (repo / wr.GRADLE).write_text(
                wr.update_gradle_versions((repo / wr.GRADLE).read_text(encoding="utf-8"), "0.2.0", 5),
                encoding="utf-8",
            )
            (repo / wr.IOS_PBXPROJ).write_text(
                wr.update_pbxproj_versions((repo / wr.IOS_PBXPROJ).read_text(encoding="utf-8"), "0.2.0", 5, wr.IOS_PBXPROJ),
                encoding="utf-8",
            )
            _git(repo, "add", ".")
            _git(repo, "commit", "-m", "feat: prepare 0.2.0")

            plan = wr.plan_release(repo)
            self.assertTrue(plan.should_release)
            self.assertEqual(plan.next_version, "0.2.0")
            self.assertEqual(plan.next_tag, "v0.2.0")
            self.assertEqual(plan.next_version_code, 5)

    def test_plan_head_ref_reads_versions_from_target_ref_and_prepare_refuses_mismatched_head(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _make_sample_repo(repo, version="0.1.3", version_code=4)

            # Create a side branch with a manual bump to 0.2.0.
            _git(repo, "checkout", "-b", "release-prep")
            (repo / wr.CARGO_TOML).write_text(
                wr.update_cargo_toml_version((repo / wr.CARGO_TOML).read_text(encoding="utf-8"), "0.2.0"),
                encoding="utf-8",
            )
            (repo / wr.GRADLE).write_text(
                wr.update_gradle_versions((repo / wr.GRADLE).read_text(encoding="utf-8"), "0.2.0", 5),
                encoding="utf-8",
            )
            (repo / wr.IOS_PBXPROJ).write_text(
                wr.update_pbxproj_versions((repo / wr.IOS_PBXPROJ).read_text(encoding="utf-8"), "0.2.0", 5, wr.IOS_PBXPROJ),
                encoding="utf-8",
            )
            _git(repo, "add", ".")
            _git(repo, "commit", "-m", "feat: bump to 0.2.0 on branch")

            # Switch back to main (still at v0.1.3) and plan against release-prep.
            _git(repo, "checkout", "main")
            plan = wr.plan_release(repo, head_ref="release-prep")
            self.assertTrue(plan.should_release)
            self.assertEqual(plan.current_version, "0.2.0")
            self.assertEqual(plan.next_version, "0.2.0")
            self.assertEqual(plan.next_version_code, 5)

            # prepare refuses to mutate main using release-prep's diff.
            with self.assertRaisesRegex(wr.WeeklyReleaseError, "checked-out HEAD"):
                wr.prepare_release(repo, head_ref="release-prep")

    def test_fails_closed_on_existing_tag_non_ancestor_base_empty_notes_or_out_of_bounds_version(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _make_sample_repo(repo)
            (repo / "crates" / "phoenix-core" / "src" / "lib.rs").write_text("pub fn x() {}\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-m", "feat: change")
            _git(repo, "tag", "v0.1.4")

            with self.assertRaisesRegex(wr.WeeklyReleaseError, "already exists"):
                wr.plan_release(repo, base_tag="v0.1.3")

            # Non-ancestor base tag.
            _git(repo, "checkout", "--orphan", "unrelated")
            _git(repo, "rm", "-rf", ".")
            (repo / "README.md").write_text("other\n", encoding="utf-8")
            _git(repo, "add", "README.md")
            _git(repo, "commit", "-m", "orphan")
            _git(repo, "tag", "v9.0.0")
            _git(repo, "checkout", "main")
            with self.assertRaisesRegex(wr.WeeklyReleaseError, "not an ancestor"):
                wr.plan_release(repo, base_tag="v9.0.0")

            # Empty --notes rejected.
            with self.assertRaisesRegex(wr.WeeklyReleaseError, "empty"):
                wr.prepare_release(repo, custom_notes="   ")

            # Bounds validation rejects MSIX/WiX/Play overflows.
            with self.assertRaisesRegex(wr.WeeklyReleaseError, "WiX"):
                wr.validate_release_bounds("256.0.0", 5)
            with self.assertRaisesRegex(wr.WeeklyReleaseError, "MSIX"):
                wr.validate_release_bounds("0.1.6554", 5)
            with self.assertRaisesRegex(wr.WeeklyReleaseError, "Google Play"):
                wr.validate_release_bounds("0.1.4", 2_100_000_001)

    def test_release_notes_strip_trademarks_rival_platforms_and_enforce_exact_char_limits(self) -> None:
        commits = [
            "chore(scoop): update Suzaku to v0.1.3",
            "website: fix interactive demo WCAG contrast (#58)",
            "feat(release): add weekly Sunday release planner (#77)",
            "eagle,desktop: add native PureRef 1.x/2.x .pur scene parser (#70)",
            "fix(desktop): add build-time Handy Application ID (#80)",
            "feat(funscript): auto-import scripts and Intiface sync (#81)",
            "fix(mobile): clear Android bottom navigation bar (#76)",
            "fix(mobile): refine iOS Liquid Glass sidebar (#78)",
            "fix(mobile): improve moodboard zoom responsiveness (#79)",
            "fix(mobile): improve moodboard zoom responsiveness (#80)",
        ]

        ios_notes = wr.format_release_notes("0.1.4", commits, store="ios", max_chars=4000, fallback="iOS fallback.")
        self.assertLessEqual(len(ios_notes), 4000)
        self.assertNotIn("PureRef", ios_notes)
        self.assertNotIn("Eagle", ios_notes)
        self.assertNotIn("handy", ios_notes.lower())
        self.assertNotIn("funscript", ios_notes.lower())
        self.assertNotIn("intiface", ios_notes.lower())
        self.assertNotIn("Android", ios_notes)
        self.assertNotIn("scoop", ios_notes.lower())
        self.assertNotIn("WCAG", ios_notes)
        self.assertNotIn("weekly Sunday release", ios_notes)
        self.assertIn("Refine iOS Liquid Glass sidebar", ios_notes)
        self.assertEqual(ios_notes.count("Improve moodboard zoom responsiveness"), 1)

        android_notes = wr.format_release_notes("0.1.4", commits, store="android", max_chars=500, fallback="Android fallback.")
        self.assertLessEqual(len(android_notes), 500)
        self.assertNotIn("PureRef", android_notes)
        self.assertNotIn("handy", android_notes.lower())
        self.assertNotIn("funscript", android_notes.lower())
        self.assertNotIn("intiface", android_notes.lower())
        self.assertNotIn("iOS", android_notes)
        self.assertIn("Clear Android bottom navigation bar", android_notes)

        # Exact max_chars boundary (no max_chars + 1 off-by-one overflow).
        exact_fallback = wr.format_release_notes("0.1.4", [], store="android", max_chars=500, fallback="x" * 600)
        self.assertLessEqual(len(exact_fallback), 500)
        tiny_fallback = wr.format_release_notes("0.1.4", ["feat: " + "y" * 200], store="ios", max_chars=30, fallback="z" * 100)
        self.assertLessEqual(len(tiny_fallback), 30)

    def test_real_repo_manifests_can_be_bumped_cleanly_in_memory(self) -> None:
        versions = release_tool.check_versions(ROOT)
        next_ver = wr.bump_patch(versions["version"])
        next_code = int(versions["version_code"]) + 1

        members = wr.read_workspace_member_names(ROOT)
        self.assertGreaterEqual(len(members), 10)
        self.assertIn("phoenix-desktop", members)
        self.assertIn("phoenixd", members)

        updated_cargo = wr.update_cargo_toml_version((ROOT / wr.CARGO_TOML).read_text(encoding="utf-8"), next_ver)
        self.assertEqual(release_tool.cargo_version(updated_cargo), next_ver)

        updated_lock = wr.update_cargo_lock_versions(
            (ROOT / wr.CARGO_LOCK).read_text(encoding="utf-8"),
            members,
            next_ver,
        )
        self.assertIn(f'name = "phoenix-desktop"\nversion = "{next_ver}"', updated_lock)

        updated_gradle = wr.update_gradle_versions(
            (ROOT / wr.GRADLE).read_text(encoding="utf-8"),
            next_ver,
            next_code,
        )
        self.assertEqual(release_tool.gradle_version_name(updated_gradle), next_ver)
        self.assertEqual(release_tool.gradle_version_code(updated_gradle), next_code)

        updated_ios = wr.update_pbxproj_versions(
            (ROOT / wr.IOS_PBXPROJ).read_text(encoding="utf-8"),
            next_ver,
            next_code,
            wr.IOS_PBXPROJ,
        )
        self.assertEqual(release_tool.pbxproj_setting(updated_ios, "MARKETING_VERSION"), next_ver)
        self.assertEqual(release_tool.pbxproj_setting(updated_ios, "CURRENT_PROJECT_VERSION"), str(next_code))

        updated_safari = wr.update_pbxproj_versions(
            (ROOT / wr.SAFARI_MAC_PBXPROJ).read_text(encoding="utf-8"),
            next_ver,
            None,
            wr.SAFARI_MAC_PBXPROJ,
        )
        self.assertEqual(release_tool.pbxproj_setting(updated_safari, "MARKETING_VERSION"), next_ver)

        ext_ver = wr.read_extension_version(ROOT)
        updated_ext = wr.update_json_version(
            (ROOT / wr.BROWSER_MANIFEST).read_text(encoding="utf-8"),
            wr.bump_mv3_version(ext_ver),
            wr.BROWSER_MANIFEST,
        )
        self.assertEqual(wr.read_extension_version_text(updated_ext), wr.bump_mv3_version(ext_ver))

        # Shallow CI checkouts (`fetch-depth: 1`) have no tags; run full git plan when tags are present.
        tags_out = _git(ROOT, "tag", "--list", "v[0-9]*", "--merged", "HEAD").strip()
        if tags_out:
            plan = wr.plan_release(ROOT)
            self.assertRegex(plan.base_tag, wr.TAG_RE)
            self.assertRegex(plan.next_version, wr.SEMVER_RE)


if __name__ == "__main__":
    unittest.main()
