"""Regression tests for hosted CI, release isolation and signing configuration."""

from pathlib import Path
import plistlib
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import ci_apple_signing as signing
import ci_scope


class ScopeTests(unittest.TestCase):
    def test_missing_diff_and_workflow_changes_run_everything(self):
        for paths in [None, [], [".github/workflows/release.yml"], [".github/actions/mobile-tools/action.yml"]]:
            checks = ci_scope.select(paths)
            self.assertTrue(all(checks.values()))
            self.assertEqual(checks["cargo_args"], "--workspace")

    @patch.object(ci_scope, "load_cargo_metadata", side_effect=subprocess.CalledProcessError(1, "cargo"))
    def test_metadata_failure_runs_full_rust_and_preserves_other_checks(self, _):
        checks = ci_scope.select(["scripts/lib/mv3_manifest.mjs", "mobile/Modules/Mod/src.ts"])
        self.assertTrue(all(checks.values()))
        self.assertEqual(checks["cargo_args"], "--workspace")

    @patch.object(ci_scope, "compute_rust_scope")
    @patch.object(ci_scope, "load_cargo_metadata", return_value={})
    def test_non_rust_paths(self, _, compute):
        compute.return_value.cargo_args = ""
        for path, expected in [
            ("website/index.html", {"web"}),
            ("scripts/release_submit_stores.py", {"tooling"}),
            ("scripts/windows/store/AppxManifest.xml", {"tooling"}),
            ("scripts/lib/mv3_manifest.mjs", {"tooling", "web"}),
            ("scripts/contact/projects.json", {"tooling", "web"}),
            ("mobile/src/App.tsx", {"mobile"}),
            ("fastlane/metadata/android/en-US/full_description.txt", {"mobile", "tooling"}),
            ("fastlane/metadata/ios/en-US/release_notes.txt", {"mobile", "tooling"}),
            ("mobile/bun.lock", {"mobile", "android"}),
            ("mobile/android/app/build.gradle.kts", {"mobile", "android", "tooling"}),
            ("README.md", set()),
        ]:
            with self.subTest(path=path):
                result = ci_scope.select([path])
                self.assertEqual({k for k, v in result.items() if v}, expected)

    def test_push_and_release_gates_are_never_path_filtered(self):
        for name in ("push", "workflow_dispatch", "workflow_call"):
            with patch.dict("os.environ", GITHUB_EVENT_NAME=name), patch("subprocess.run") as run:
                self.assertIsNone(ci_scope.changed_files())
                run.assert_not_called()


class HostedWorkflows(unittest.TestCase):
    def test_public_windows_install_smoke_test_cannot_publish_or_execute_with_write_access(self):
        release = (ROOT / ".github/workflows/release.yml").read_text()
        earlier, rest = release.split("\n  prepare-managers:\n")
        checks, rest = rest.split("\n  update-scoop:\n")
        writer = rest.split("\n  update-homebrew:\n")[0]
        self.assertIn("needs.gate.outputs.targets != 'verify-managers'", earlier)
        self.assertIn("needs.gate.outputs.targets == 'verify-managers'", checks)
        self.assertIn("test-managers.ps1", checks)
        self.assertNotIn("contents: write", checks)
        self.assertNotIn("secrets.", checks)
        self.assertNotIn("actions/checkout", writer)
        for guard in ("needs.publish-release.result == 'success'", "needs.test-managers.result == 'success'",
                      "github.event_name == 'push'", "startsWith(github.ref, 'refs/tags/v')",
                      "sha256sum --check", "releases/latest", "contents/bucket/suzaku.json"):
            self.assertIn(guard, writer)

    def test_readme_update_is_limited_to_the_current_release_on_main(self):
        pages = (ROOT / ".github/workflows/pages.yml").read_text()
        before, writer = pages.split("\n  update-readme:\n")
        self.assertNotIn("contents: write", before)
        self.assertIn("--readme README.md", before)
        self.assertIn("needs: build", writer)
        self.assertIn("github.event_name == 'workflow_dispatch' && github.ref == 'refs/heads/main'", writer)
        self.assertIn("inputs.release_tag != ''", writer)
        self.assertIn("contents: write", writer)
        self.assertNotIn("actions/checkout", writer)
        self.assertIn('releases/latest" --jq .tag_name)" = "$RELEASE_TAG"', writer)
        self.assertIn('contents/README.md?ref=$GITHUB_SHA', writer)
        self.assertIn('-f "sha=$previous"', writer)

    def test_desktop_update_key_is_isolated_and_required_for_publication(self):
        release = (ROOT / ".github/workflows/release.yml").read_text()
        before, rest = release.split("  sign-desktop-updates:\n", 1)
        signing, publish = rest.split("  publish-release:\n", 1)
        self.assertNotIn("secrets.DESKTOP_UPDATE_PRIVATE_KEY", before + publish)
        self.assertEqual(signing.count("secrets.DESKTOP_UPDATE_PRIVATE_KEY"), 1)
        self.assertIn("environment: desktop-updates", signing)
        self.assertIn("github.event_name == 'push'", signing)
        self.assertIn("startsWith(github.ref, 'refs/tags/v')", signing)
        self.assertIn("needs.sign-desktop-updates.result == 'success'", publish)
        self.assertLess(publish.index("sha256sum suzaku-update.json"), publish.index("gh release upload"))
        self.assertIn("grep -vi 'handy' \"$RUNNER_TEMP/changes.md\"", publish)

    def test_only_standard_github_runners(self):
        workflows = ROOT / ".github/workflows"
        ci_labels = {"ubuntu-latest", "windows-latest", "macos-latest"}
        hosted = ci_labels | {"xcode-27", "ubuntu-24.04", "ubuntu-24.04-arm"}
        for path in workflows.glob("*.y*ml"):
            text = path.read_text()
            for label in re.findall(r"^\s*runs-on:\s*(.+)$", text, re.M):
                if label == "${{ matrix.os }}":
                    matrix = re.search(r"^\s*os: \[([^\]]+)\]$", text, re.M)
                    self.assertIsNotNone(matrix)
                    self.assertEqual(set(matrix.group(1).split(", ")), ci_labels)
                elif label == "${{ matrix.runner }}":
                    self.assertEqual(path.name, "release.yml")
                    self.assertEqual(re.findall(r"\brunner:\s*([^\s,}]+)", text),
                                     ["ubuntu-24.04", "ubuntu-24.04-arm"])
                else:
                    self.assertIn(label, hosted, path.name)
            self.assertNotIn("self-hosted", text, path.name)
            self.assertNotIn("launchctl", text, path.name)
        self.assertFalse((workflows / "ci-cache-maintenance.yml").exists())

    def test_linux_signing_uses_a_dedicated_tag_environment(self):
        release = (ROOT / ".github/workflows/release.yml").read_text()
        before, signing = release.split("\n  linux-repositories:\n")
        signing, after = signing.split("\n  build-windows:\n")
        self.assertNotIn("secrets.LINUX_REPOSITORY_SIGNING_KEY", before + after)
        self.assertEqual(signing.count("secrets.LINUX_REPOSITORY_SIGNING_KEY"), 1)
        self.assertIn("github.event_name == 'push' && 'linux-packages' || 'package-rehearsal'", signing)
        self.assertIn("startsWith(github.ref, 'refs/tags/v') && secrets.LINUX_REPOSITORY_SIGNING_KEY", signing)
        self.assertIn("needs.linux-repositories.result == 'success'", after)

    def test_windows_signing_uses_a_dedicated_tag_environment(self):
        release = (ROOT / ".github/workflows/release.yml").read_text()
        before, signing = release.split("\n  sign-windows:\n")
        signing, after = signing.split("\n  verify-windows:\n")
        self.assertNotIn("SIGNPATH_API_TOKEN", before + after)
        self.assertEqual(signing.count("secrets.SIGNPATH_API_TOKEN"), 2)
        self.assertIn("environment: ${{ github.event_name == 'push' && 'windows-signing' || 'package-rehearsal' }}", signing)
        self.assertEqual(
            signing.count("github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v') && secrets.SIGNPATH_API_TOKEN"),
            2,
        )
        self.assertIn("needs.sign-windows.result == 'success'", after)

    def test_android_signing_uses_a_dedicated_tag_environment(self):
        release = (ROOT / ".github/workflows/release.yml").read_text()
        before, signing = release.split("\n  sign-android:\n")
        signing, after = signing.split("\n  assemble:\n")
        self.assertIn("environment: ${{ github.event_name == 'push' && 'android-signing' || 'package-rehearsal' }}", signing)
        for name in (
            "ANDROID_KEYSTORE_BASE64",
            "ANDROID_KEYSTORE_PASSWORD",
            "ANDROID_KEY_ALIAS",
            "ANDROID_KEY_PASSWORD",
        ):
            self.assertNotIn(name, before + after)
            self.assertEqual(signing.count("secrets." + name), 1)
            self.assertEqual(
                signing.count("github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v') && secrets." + name),
                1,
            )
        self.assertIn("needs.sign-android.result == 'success'", after)

    def test_macos_verification_is_main_only_and_cannot_publish(self):
        release = (ROOT / ".github/workflows/release.yml").read_text()
        before, rest = release.split("\n  package-macos:\n")
        package, after = rest.split("\n  build-ios:\n")
        self.assertIn('[[ "$GITHUB_EVENT_NAME" == workflow_dispatch && "$GITHUB_REF" == refs/heads/main ]]', before)
        self.assertIn("needs.gate.outputs.targets != 'verify-macos'", after)
        self.assertIn("name: unsigned-macos", before)
        self.assertNotIn("name: release-macos-archive", before)
        self.assertIn("name: release-macos-archive", package)
        self.assertIn("&& 'apple-signing' || 'package-rehearsal'", package)
        self.assertIn("github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')", package)
        self.assertIn("github.ref == 'refs/heads/main' && needs.gate.outputs.targets == 'verify-macos'", package)
        for name in ("MACOS_DEVELOPER_ID_PEM_BASE64", "MACOS_DEVELOPER_ID_KEY_BASE64"):
            self.assertNotIn(name, before + after)
        for name in ("MACOS_DEVELOPER_ID_PEM_BASE64", "MACOS_DEVELOPER_ID_KEY_BASE64",
                     "ASC_PRIVATE_KEY_BASE64", "ASC_ISSUER_ID", "ASC_KEY_ID"):
            self.assertEqual(package.count("env.REQUIRE_NOTARIZATION == 'true' && secrets." + name), 1)
        self.assertIn('test "$SIGNING" = notarized', package)
        self.assertLess(package.index("Delete the signing keychain"), package.index("check_macos_dmg.sh"))

    def test_pull_requests_cannot_receive_store_keys(self):
        workflows = ROOT / ".github/workflows"
        ci = (workflows / "ci.yml").read_text()
        self.assertNotIn("secrets.", ci)
        self.assertNotIn("pull_request_target", ci)
        self.assertNotIn("contents: write", ci)
        apple = (workflows / "ios-testflight.yml").read_text()
        self.assertIn("environment: apple-signing", apple)
        self.assertIn("github.ref == 'refs/heads/main'", apple)
        self.assertIn("if: always()", apple)
        self.assertIn("ci_apple_signing.py cleanup", apple)
        release = (workflows / "release.yml").read_text()
        self.assertIn("submit_stores: ${{ github.ref != 'refs/tags/v0.1.3' }}", release)
        for store in ("browser-extensions", "apple-appstore", "microsoft-store"):
            job = release.split(f"  submit-{store}:\n", 1)[1].split("\n  submit-", 1)[0]
            self.assertIn("needs.gate.outputs.submit_stores == 'true'", job.split("runs-on:", 1)[0])
            self.assertIn("needs.publish-release.result == 'success'", job)
            self.assertIn("github.event_name == 'push'", job)
            self.assertIn("startsWith(github.ref, 'refs/tags/v')", job)

    def test_apple_release_jobs_use_environment_secrets_directly(self):
        workflows = ROOT / ".github/workflows"
        release = (workflows / "release.yml").read_text()
        before, store = release.split("\n  submit-apple-appstore:\n")
        self.assertNotIn("APPLE_DISTRIBUTION_P12_BASE64", before)
        self.assertNotIn("secrets: inherit", store)
        self.assertNotIn("uses: ./.github/workflows/", store)
        self.assertIn("target: [ios, macos-safari]", store)
        self.assertIn("fail-fast: false", store)
        self.assertIn("environment: apple-signing", store)
        self.assertIn("secrets.APPLE_DISTRIBUTION_P12_BASE64", store)
        self.assertIn("secrets.ASC_PRIVATE_KEY_BASE64", store)
        self.assertIn("if: always()", store)
        self.assertIn("ci_apple_signing.py cleanup", store)
        self.assertNotIn("workflow_call:", (workflows / "ios-testflight.yml").read_text())
        setup = (ROOT / ".github/actions/prepare-apple/action.yml").read_text()
        self.assertNotIn("secrets.", setup)

    def test_handy_application_id_is_tag_release_desktop_build_only(self):
        workflows = ROOT / ".github/workflows"
        for path in workflows.glob("*.y*ml"):
            if path.name != "release.yml":
                self.assertNotIn("SUZAKU_HANDY_APPLICATION_ID", path.read_text(), path.name)
        release = (workflows / "release.yml").read_text()
        header, jobs_body = release.split("\njobs:\n", 1)
        self.assertNotIn("SUZAKU_HANDY_APPLICATION_ID", header)
        allowed_jobs = {"build-linux", "build-windows", "build-macos", "build-microsoft-store"}
        job_matches = list(re.finditer(r"^  ([a-z0-9-]+):\n", jobs_body, re.M))
        seen_allowed = set()
        for idx, match in enumerate(job_matches):
            job_name = match.group(1)
            start = match.end()
            end = job_matches[idx + 1].start() if idx + 1 < len(job_matches) else len(jobs_body)
            block = jobs_body[start:end]
            if job_name in allowed_jobs:
                seen_allowed.add(job_name)
                self.assertEqual(
                    block.count(
                        "github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v') && secrets.SUZAKU_HANDY_APPLICATION_ID"
                    ),
                    1,
                    job_name,
                )
                self.assertEqual(block.count("secrets.SUZAKU_HANDY_APPLICATION_ID"), 1, job_name)
                if job_name == "build-linux":
                    self.assertIn("--env SUZAKU_HANDY_APPLICATION_ID", block)
            else:
                self.assertNotIn("SUZAKU_HANDY_APPLICATION_ID", block, job_name)
        self.assertEqual(seen_allowed, allowed_jobs)

    def test_rust_ci_runs_tests_on_windows(self):
        ci = (ROOT / ".github/workflows/ci.yml").read_text()
        rust_job = ci.split("\n  rust:\n", 1)[1].split("\n  mobile:\n", 1)[0]
        self.assertIn("windows-latest", rust_job)
        test_step = rust_job.split("- name: Unit, integration and documentation tests\n", 1)[1]
        self.assertNotIn("runner.os != 'Windows'", rust_job)
        self.assertIn("scripts/ci_ensure_nextest.sh", test_step)
        self.assertIn("cargo nextest run", test_step)
        self.assertIn("--doc", test_step)
        eol = subprocess.check_output(
            ["git", "check-attr", "eol", "--", "scripts/ci_ensure_nextest.sh"],
            cwd=ROOT,
            text=True,
        )
        self.assertIn("eol: lf", eol)

    def test_rust_ci_checks_microsoft_store_feature_on_windows(self):
        ci = (ROOT / ".github/workflows/ci.yml").read_text()
        rust_job = ci.split("\n  rust:\n", 1)[1].split("\n  mobile:\n", 1)[0]
        self.assertIn("- name: Microsoft Store Clippy and tests\n", rust_job)
        store_step = rust_job.split("- name: Microsoft Store Clippy and tests\n", 1)[1]
        self.assertIn("runner.os == 'Windows'", store_step)
        self.assertIn("needs.scope.outputs.cargo_args == ''", store_step)
        self.assertIn("needs.scope.outputs.cargo_args == '--workspace'", store_step)
        self.assertIn("contains(needs.scope.outputs.cargo_args, 'phoenix-desktop')", store_step)
        self.assertIn(
            "cargo clippy -p phoenix-desktop --features microsoft-store --all-targets --no-deps --locked -- -D warnings",
            store_step,
        )
        self.assertIn("scripts/ci_ensure_nextest.sh", store_step)
        self.assertIn(
            "cargo nextest run -p phoenix-desktop --features microsoft-store --locked --profile ci",
            store_step,
        )


class SigningProfiles(unittest.TestCase):
    def test_ci_settings_and_export_select_the_same_profiles(self):
        for target, subdir, project in [
            ("ios", "mobile/ios", "NitroUI"),
            ("macos-safari", "extensions/safari-macos", "SuzakuSafariMac"),
        ]:
            with self.subTest(target=target), tempfile.TemporaryDirectory() as temp:
                root = Path(temp)
                settings = Path(subdir) / f"{project}.xcodeproj/project.pbxproj"
                options = Path(subdir) / "ExportOptions.plist"
                (root / settings).parent.mkdir(parents=True)
                for filename in (settings, options):
                    shutil.copy(ROOT / filename, root / filename)
                local = plistlib.loads((root / options).read_bytes())["provisioningProfiles"]
                profiles = {k: v + " CI" for k, v in local.items()}
                with self.assertRaises(ValueError):
                    signing.select_profiles(target, root, {})
                with self.assertRaises(ValueError):
                    signing.select_profiles(target, root, local)
                signing.select_profiles(target, root, profiles)
                self.assertEqual(plistlib.loads((root / options).read_bytes())["provisioningProfiles"], profiles)
                for profile in profiles.values():
                    self.assertIn(f'= "{profile}";', (root / settings).read_text())

    def test_cleanup_is_idempotent_and_only_removes_installed_profiles(self):
        with tempfile.TemporaryDirectory() as temp:
            work = Path(temp) / "signing"
            work.mkdir()
            name = "00000000-0000-0000-0000-000000000000.mobileprovision"
            (work / "profiles").write_text(f"{name}\n../do-not-delete\n")
            (Path(temp) / name).touch()
            (Path(temp) / "unrelated.mobileprovision").touch()
            for _ in range(2):
                signing.cleanup(work, Path(temp))
            self.assertFalse((Path(temp) / name).exists())
            self.assertTrue((Path(temp) / "unrelated.mobileprovision").exists())
            self.assertFalse(work.exists())
