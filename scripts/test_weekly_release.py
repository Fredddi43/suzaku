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

    # Include a third-party crate sharing the exact same version string (like lru-slab 0.1.3).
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
        ' "phoenix-core",\n'
        ']\n',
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
    def test_non_shipping_paths_are_ignored(self) -> None:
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
                "mobile/tests/panel-bottom-and-glass.test.mjs",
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

    def test_shipping_surfaces_are_classified_cleanly(self) -> None:
        summary = wr.classify_changes(
            [
                "crates/phoenix-desktop/src/grid.rs",
                "mobile/src/ui/chrome/AppFrame.tsx",
                "extensions/browser/popup.js",
                "extensions/safari-macos/Extension/SafariWebExtensionHandler.swift",
                "docs/architecture.md",
            ]
        )
        self.assertTrue(summary.should_release)
        self.assertTrue(summary.desktop_changed)
        self.assertTrue(summary.mobile_changed)
        self.assertTrue(summary.browser_extension_changed)
        self.assertTrue(summary.safari_extension_changed)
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

            # Exactly on v0.1.3 -> skip.
            plan_same = wr.plan_release(repo)
            self.assertFalse(plan_same.should_release)
            self.assertEqual(plan_same.base_tag, "v0.1.3")

            # Docs, website, CI, and test-only commit -> still skip.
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

    def test_prepares_desktop_and_mobile_bump_without_touching_third_party_lock_or_unchanged_ext(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _make_sample_repo(repo)

            (repo / "crates" / "phoenix-desktop" / "src" / "lib.rs").write_text(
                "pub fn ok() -> bool { true }\npub fn improved() -> bool { true }\n",
                encoding="utf-8",
            )
            (repo / "mobile" / "src" / "App.tsx").write_text("export const App = () => 'ok';\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-m", "fix(mobile): clear Android bottom nav bar (#76)")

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

            # Third-party lru-slab in Cargo.lock MUST remain at 0.1.3 while workspace crates move to 0.1.4.
            lock = (repo / "Cargo.lock").read_text(encoding="utf-8")
            self.assertIn('name = "lru-slab"\nversion = "0.1.3"', lock)
            self.assertIn('name = "phoenix-core"\nversion = "0.1.4"', lock)
            self.assertIn('name = "phoenix-desktop"\nversion = "0.1.4"', lock)

            # Android changelog created and within 500-char Play limit.
            changelog = (repo / wr.ANDROID_CHANGELOG_DIR / "5.txt").read_text(encoding="utf-8")
            self.assertIn("Clear Android bottom nav bar", changelog)
            self.assertLessEqual(len(changelog), wr.ANDROID_CHANGELOG_MAX_CHARS)

    def test_bumps_browser_extension_manifest_when_clipper_changes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _make_sample_repo(repo)

            (repo / "extensions" / "browser" / "popup.js").write_text("console.log('v2');\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-m", "fix(clipper): improve batch capture")

            res = wr.prepare_release(repo)
            self.assertTrue(res.plan.should_release)
            self.assertTrue(res.plan.changes.browser_extension_changed)
            self.assertEqual(res.plan.next_version, "0.1.4")
            self.assertEqual(res.plan.next_extension_version, "0.2.3")
            self.assertIn(wr.BROWSER_MANIFEST, res.modified_files)
            self.assertEqual(wr.read_extension_version(repo), "0.2.3")

    def test_respects_manual_version_bump_above_last_tag(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _make_sample_repo(repo, version="0.1.3", version_code=4)

            # Manually bump to 0.2.0 on main without tagging yet.
            (repo / wr.CARGO_TOML).write_text(
                wr.update_cargo_toml_version((repo / wr.CARGO_TOML).read_text(encoding="utf-8"), "0.2.0"),
                encoding="utf-8",
            )
            (repo / wr.GRADLE).write_text(
                wr.update_gradle_versions((repo / wr.GRADLE).read_text(encoding="utf-8"), "0.2.0", 4),
                encoding="utf-8",
            )
            (repo / wr.IOS_PBXPROJ).write_text(
                wr.update_pbxproj_versions((repo / wr.IOS_PBXPROJ).read_text(encoding="utf-8"), "0.2.0", 4, wr.IOS_PBXPROJ),
                encoding="utf-8",
            )
            _git(repo, "add", ".")
            _git(repo, "commit", "-m", "feat: prepare 0.2.0")

            plan = wr.plan_release(repo)
            self.assertTrue(plan.should_release)
            self.assertEqual(plan.next_version, "0.2.0")
            self.assertEqual(plan.next_tag, "v0.2.0")
            self.assertEqual(plan.next_version_code, 5)

    def test_fails_closed_if_next_tag_already_exists(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _make_sample_repo(repo)
            (repo / "crates" / "phoenix-core" / "src" / "lib.rs").write_text("pub fn x() {}\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-m", "feat: change")
            _git(repo, "tag", "v0.1.4")

            with self.assertRaisesRegex(wr.WeeklyReleaseError, "already exists"):
                wr.plan_release(repo, base_tag="v0.1.3")

    def test_release_notes_respect_char_limits_and_deduplicate(self) -> None:
        notes = wr.format_release_notes(
            "0.1.4",
            [
                "chore(scoop): update Suzaku to v0.1.3",
                "chore(homebrew): update Suzaku to v0.1.3",
                "docs(downloads): refresh installers for v0.1.3",
                "db,daemon,desktop,cli: add scheduled SQLite library backups (#71)",
                "fix(mobile): clear Android bottom nav (#76)",
                "fix(mobile): clear Android bottom nav (#77)",
                "feat(desktop): " + ("x" * 600),
            ],
            max_chars=500,
            fallback="Fallback.",
        )
        self.assertLessEqual(len(notes), 500)
        self.assertNotIn("scoop", notes.lower())
        self.assertNotIn("homebrew", notes.lower())
        self.assertIn("Add scheduled SQLite library backups", notes)
        self.assertEqual(notes.count("Clear Android bottom nav"), 1)

    def test_real_repo_plan_succeeds_cleanly(self) -> None:
        plan = wr.plan_release(ROOT)
        self.assertRegex(plan.base_tag, wr.TAG_RE)
        self.assertRegex(plan.next_version, wr.SEMVER_RE)


if __name__ == "__main__":
    unittest.main()
