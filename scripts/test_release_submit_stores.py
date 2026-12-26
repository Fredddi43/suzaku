#!/usr/bin/env python3
"""Unit tests for scripts/release_submit_stores.py.

Run: python3 -B -m unittest -v scripts/test_release_submit_stores.py
"""

from __future__ import annotations

import contextlib
import io
import json
import os
import plistlib
import signal
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any, Mapping, Sequence
from unittest import mock

SCRIPTS = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPTS))

import release_submit_stores as mod  # noqa: E402


def completed(
    argv: Sequence[str],
    returncode: int = 0,
    stdout: str = "",
    stderr: str = "",
) -> subprocess.CompletedProcess[str]:
    return subprocess.CompletedProcess(list(argv), returncode, stdout, stderr)


def sandbox_plist_xml(enabled: bool = True) -> str:
    payload = {
        "com.apple.security.app-sandbox": enabled,
        "com.apple.security.network.client": True,
    }
    return plistlib.dumps(payload, fmt=plistlib.FMT_XML).decode("utf-8")


class TempRepoMixin(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.summary_file = self.root / "step-summary.md"
        self.runner_temp = self.root / "runner-temp"
        self.runner_temp.mkdir()

        # Minimal browser extension manifest
        manifest_dir = self.root / "extensions" / "browser"
        manifest_dir.mkdir(parents=True)
        (manifest_dir / "manifest.json").write_text(
            json.dumps({"manifest_version": 3, "name": "Suzaku Clipper", "version": "0.2.0"}),
            encoding="utf-8",
        )

        # Minimal macOS Safari project + ExportOptions.plist
        safari_dir = self.root / "extensions" / "safari-macos"
        safari_dir.mkdir(parents=True)
        (safari_dir / "SuzakuSafariMac.xcodeproj").mkdir()
        (safari_dir / "ExportOptions.plist").write_bytes(
            plistlib.dumps(
                {
                    "method": "app-store-connect",
                    "destination": "export",
                    "teamID": "C8ADLLAK57",
                    "signingStyle": "manual",
                    "signingCertificate": "Apple Distribution",
                    "installerSigningCertificate": "Mac Installer Distribution",
                    "provisioningProfiles": {
                        "com.lipphardt.suzaku.safari-mac": "Suzaku Safari macOS App Store",
                        "com.lipphardt.suzaku.safari-mac.extension": "Suzaku Safari macOS Extension App Store",
                    },
                },
                fmt=plistlib.FMT_XML,
            )
        )

        # Release notes files
        for sub, text in (
            ("ios", "iOS release notes for 0.2.0."),
            ("macos-safari", "macOS Safari release notes for 0.2.0."),
        ):
            notes_dir = self.root / "fastlane" / "metadata" / sub / "en-US"
            notes_dir.mkdir(parents=True)
            (notes_dir / "release_notes.txt").write_text(text + "\n", encoding="utf-8")

        # Installer signing key/pem stubs
        self.secrets_dir = self.root / "secrets"
        self.secrets_dir.mkdir()
        self.key_file = self.secrets_dir / "mac-installer-dist.key"
        self.pem_file = self.secrets_dir / "mac-installer-dist.pem"
        self.key_file.write_text("DUMMY-KEY-FILE", encoding="utf-8")
        self.pem_file.write_text("DUMMY-PEM-FILE", encoding="utf-8")

    def base_env(self, **extra: str) -> dict[str, str]:
        env = {
            "HOME": str(self.root),
            "PATH": "/usr/bin:/bin",
            "RUNNER_TEMP": str(self.runner_temp),
            "GITHUB_STEP_SUMMARY": str(self.summary_file),
            "MAC_INSTALLER_KEY_FILE": str(self.key_file),
            "MAC_INSTALLER_PEM_FILE": str(self.pem_file),
        }
        env.update(extra)
        return env


class ExtensionSubmissionTests(TempRepoMixin):
    def full_store_env(self, **extra: str) -> dict[str, str]:
        return self.base_env(
            CWS_PUBLISHER_ID="pub-123",
            CWS_ITEM_ID="item-456",
            CWS_SA_JSON=json.dumps(
                {"client_email": "bot@example.iam.gserviceaccount.com", "private_key": "SUPER_SECRET_PRIVATE_KEY_VALUE"}
            ),
            AMO_JWT_ISSUER="user:999:111",
            AMO_JWT_SECRET="amo-super-secret-value-12345",
            EDGE_CLIENT_ID="edge-client-id",
            EDGE_PRODUCT_ID="edge-product-guid",
            EDGE_API_KEY="edge-super-secret-api-key-9876",
            **extra,
        )

    def test_clipper_patch_preserves_the_two_reviews_and_only_submits_to_edge(self) -> None:
        manifest = self.root / "extensions" / "browser" / "manifest.json"
        original = json.loads(manifest.read_text(encoding="utf-8"))
        env = self.full_store_env(
            CHROME_SUBMITTED_VERSION="0.2.0", FIREFOX_SUBMITTED_VERSION="0.2.0",
            EDGE_SUBMITTED_VERSION="0.2.0",
        )
        calls = []

        def publish(argv, child_env, cwd):
            store = argv[argv.index("--store") + 1]
            self.assertIn("--submit", argv)
            if store == "edge":
                self.assertTrue(child_env["EDGE_API_KEY"])
                self.assertFalse(any(key.startswith(("CWS_", "AMO_")) for key in child_env))
            calls.append(store)
            return completed(argv)

        def submit(version, app_version):
            manifest.write_text(json.dumps(dict(original, version=version)), encoding="utf-8")
            calls.clear()
            with contextlib.redirect_stdout(io.StringIO()):
                code, results = mod.submit_extensions(
                    repo_root=self.root, version=app_version, env=env, runner=publish,
                )
            self.assertEqual(code, 0)
            return [result.status for result in results]

        self.assertEqual(submit("0.2.1", "0.1.0"), ["deferred", "deferred", "submitted"])
        self.assertEqual(calls, ["edge"])
        for patch in ("0.1.1", "0.1.2"):
            self.assertEqual(submit("0.2.1", patch), ["deferred"] * 3)
            self.assertEqual(calls, [])
        env["EDGE_SUBMITTED_VERSION"] = "0.2.1"
        for patch in ("0.1.1", "0.1.2"):
            self.assertEqual(submit("0.2.1", patch), ["deferred", "deferred", "already_submitted"])
            self.assertEqual(calls, [])
        self.assertEqual(submit("0.2.1", "0.1.3"), ["submitted", "submitted", "already_submitted"])
        self.assertEqual(calls, ["chrome", "firefox"])
        self.assertEqual(submit("0.2.2", "0.1.3"), ["submitted"] * 3)
        self.assertEqual(calls, ["chrome", "firefox", "edge"])

    def test_manual_submission_receipts_only_skip_an_exact_store_and_manifest_version(self) -> None:
        seen = []

        def publish(argv, env, cwd):
            seen.append(argv[argv.index("--store") + 1])
            return completed(argv, 0)

        env = self.full_store_env(
            CHROME_SUBMITTED_VERSION="0.2.0", EDGE_SUBMITTED_VERSION="0.1.0",
        )
        with contextlib.redirect_stdout(io.StringIO()):
            code, results = mod.submit_extensions(repo_root=self.root, version="0.1.0", env=env, runner=publish)
        self.assertEqual(code, 0)
        self.assertEqual(seen, ["firefox", "edge"])
        self.assertEqual([r.status for r in results], ["already_submitted", "submitted", "submitted"])

    def test_unverified_pending_or_version_conflicts_do_not_report_success(self) -> None:
        for store, message in [
            ("chrome", "ITEM_NOT_UPDATABLE PENDING_REVIEW"),
            ("firefox", "version submission failed (409): another upload is pending"),
            ("edge", "InProgress"),
            ("edge", "InProgressSubmission: version 0.2.0 already exists"),
            ("edge", "version 0.2.0.1 already exists"),
            ("firefox", "version 0.2.0 already exists (403)"),
            ("chrome", "Uploading v0.2.0\nVersion 0.1.9 already submitted"),
        ]:
            with self.subTest(store=store, message=message):
                self.assertIsNone(mod.classify_extension_already_submitted(store, message, "0.2.0"))

    def test_unconfigured_and_already_submitted_do_not_block_other_stores(self) -> None:
        calls: list[tuple[list[str], dict[str, str]]] = []

        def fake_runner(
            argv: Sequence[str],
            env: Mapping[str, str] | None,
            cwd: Path | None,
        ) -> subprocess.CompletedProcess[str]:
            calls.append((list(argv), dict(env or {})))
            store = argv[argv.index("--store") + 1]
            if store == "chrome":
                return completed(argv, 1, stderr="Chrome Web Store publish failed (400): version 0.2.0 already submitted")
            if store == "firefox":
                return completed(argv, 0, stdout='[firefox] OK: {"submitted":true}')
            raise AssertionError(f"Unexpected store invocation: {store}")

        # Edge omitted -> unconfigured; DRY_RUN present in parent env -> must be stripped
        env = self.base_env(
            CWS_PUBLISHER_ID="pub-123",
            CWS_ITEM_ID="item-456",
            CWS_SA_JSON='{"client_email":"a@b.c","private_key":"secret-key-val"}',
            AMO_JWT_ISSUER="issuer",
            AMO_JWT_SECRET="secret-amo-value",
            DRY_RUN="true",
        )
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(buf):
            code, results = mod.submit_extensions(repo_root=self.root, env=env, runner=fake_runner)

        self.assertEqual(code, 0)
        by_store = {r.store: r for r in results}
        self.assertEqual(by_store["chrome"].status, "already_submitted")
        self.assertEqual(by_store["firefox"].status, "submitted")
        self.assertEqual(by_store["edge"].status, "skipped")
        self.assertIn("EDGE_API_KEY", by_store["edge"].details)

        # Verify DRY_RUN was omitted from child env and --submit was passed
        self.assertEqual(len(calls), 2)
        for argv, child_env in calls:
            self.assertNotIn("DRY_RUN", child_env)
            self.assertIn("--publish", argv)
            self.assertIn("--submit", argv)

        summary = self.summary_file.read_text(encoding="utf-8")
        self.assertIn("| `chrome` | `0.2.0` | `already_submitted` |", summary)
        self.assertIn("| `firefox` | `0.2.0` | `submitted` |", summary)
        self.assertIn("| `edge` | `0.2.0` | `skipped` |", summary)

    def test_already_submitted_detection_for_firefox_and_edge(self) -> None:
        def fake_runner(
            argv: Sequence[str],
            env: Mapping[str, str] | None,
            cwd: Path | None,
        ) -> subprocess.CompletedProcess[str]:
            store = argv[argv.index("--store") + 1]
            if store == "chrome":
                return completed(argv, 1, stderr="Chrome Web Store upload failed (400): already published at version 0.2.0")
            if store == "firefox":
                return completed(argv, 1, stderr="Firefox AMO version submission failed (409): Version 0.2.0 already exists.")
            if store == "edge":
                return completed(argv, 1, stderr='Edge review submission failed (409): {"status":"InReview","message":"Version 0.2.0 already submitted"}')
            raise AssertionError(store)

        buf = io.StringIO()
        with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(buf):
            code, results = mod.submit_extensions(
                repo_root=self.root,
                env=self.full_store_env(),
                runner=fake_runner,
            )

        self.assertEqual(code, 0)
        self.assertEqual([r.status for r in results], ["already_submitted", "already_submitted", "already_submitted"])

    def test_hard_error_fails_cleanly_after_running_remaining_stores_and_redacts_secrets(self) -> None:
        seen_stores: list[str] = []

        def fake_runner(
            argv: Sequence[str],
            env: Mapping[str, str] | None,
            cwd: Path | None,
        ) -> subprocess.CompletedProcess[str]:
            store = argv[argv.index("--store") + 1]
            seen_stores.append(store)
            if store == "chrome":
                return completed(
                    argv,
                    1,
                    stderr="Chrome OAuth2 token exchange failed (401): invalid_grant SUPER_SECRET_PRIVATE_KEY_VALUE",
                )
            if store == "firefox":
                return completed(argv, 0, stdout="OK")
            if store == "edge":
                return completed(argv, 1, stderr="Edge submission operation did not finish (last status: InProgress)")
            raise AssertionError(store)

        buf = io.StringIO()
        with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(buf):
            code, results = mod.submit_extensions(
                repo_root=self.root,
                env=self.full_store_env(),
                runner=fake_runner,
            )

        self.assertEqual(code, 1)
        self.assertEqual(seen_stores, ["chrome", "firefox", "edge"])
        by_store = {r.store: r for r in results}
        # 401 auth failure is NOT misclassified as already_submitted
        self.assertEqual(by_store["chrome"].status, "failed")
        self.assertEqual(by_store["firefox"].status, "submitted")
        # Poll timeout "did not finish (last status: InProgress)" is NOT misclassified as already_submitted
        self.assertEqual(by_store["edge"].status, "failed")

        summary = self.summary_file.read_text(encoding="utf-8")
        self.assertNotIn("SUPER_SECRET_PRIVATE_KEY_VALUE", summary)
        self.assertNotIn("SUPER_SECRET_PRIVATE_KEY_VALUE", buf.getvalue())
        self.assertIn("[REDACTED]", summary)

    def test_dry_run_executes_zero_commands(self) -> None:
        def forbidden_runner(
            argv: Sequence[str],
            env: Mapping[str, str] | None,
            cwd: Path | None,
        ) -> subprocess.CompletedProcess[str]:
            raise AssertionError(f"Dry run must not execute external commands, got: {argv}")

        buf = io.StringIO()
        with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(buf):
            code = mod.main(
                ["--target", "extensions", "--dry-run"],
                repo_root=self.root,
                env=self.full_store_env(),
                runner=forbidden_runner,
            )

        self.assertEqual(code, 0)
        self.assertIn("[DRY-RUN] [chrome]", buf.getvalue())
        self.assertIn("[DRY-RUN] [firefox]", buf.getvalue())
        self.assertIn("[DRY-RUN] [edge]", buf.getvalue())
        self.assertIn("`dry_run`", self.summary_file.read_text(encoding="utf-8"))


class AscIosSubmissionTests(TempRepoMixin):
    def test_github_only_hotfix_only_reads_both_apple_reviews(self) -> None:
        for patch in ("0.1.1", "0.1.2"):
            for target, platform in (("ios", "IOS"), ("macos-safari", "MAC_OS")):
                for state in ("WAITING_FOR_REVIEW", "IN_REVIEW", "PREPARE_FOR_SUBMISSION", "READY_FOR_SALE", None):
                    with self.subTest(target=target, state=state, patch=patch):
                        calls = []

                        def read_only(argv, env, cwd):
                            self.assertEqual(argv[:3], ["asc", "versions", "list"])
                            self.assertEqual(argv[argv.index("--platform") + 1], platform)
                            calls.append(argv)
                            versions = [{"attributes": {
                                "platform": platform, "versionString": "0.1.0", "appStoreState": state,
                            }}] if state else []
                            return completed(argv, stdout=json.dumps({"data": versions}))

                        with contextlib.redirect_stdout(io.StringIO()):
                            code, receipt = mod.submit_asc_app(
                                target=target, version=patch, repo_root=self.root,
                                env=self.base_env(), runner=read_only,
                            )
                        self.assertEqual(len(calls), 1)
                        self.assertEqual((code, receipt.status), (0, "deferred"))
                        self.assertIn(state or "not listed", receipt.details)

    def test_new_release_attempts_submission_without_withdrawing_an_older_apple_review(self) -> None:
        for target, platform in (("ios", "IOS"), ("macos-safari", "MAC_OS")):
            for state in ("WAITING_FOR_REVIEW", "IN_REVIEW"):
                with self.subTest(target=target, state=state):
                    calls = []

                    def apple(argv, env, cwd):
                        calls.append(argv[:3])
                        if argv[:3] == ["asc", "versions", "list"]:
                            item = {"id": "older", "attributes": {
                                "platform": platform, "versionString": "0.1.0", "appVersionState": state,
                            }}
                            return completed(argv, stdout=json.dumps({"data": [item]}))
                        self.assertEqual(argv[:3], ["asc", "versions", "create"])
                        self.assertEqual(argv[argv.index("--version") + 1], "0.1.3")
                        return completed(argv, 1, stderr="409: Previous review still active")

                    with contextlib.redirect_stdout(io.StringIO()):
                        with self.assertRaisesRegex(mod.SubmissionError, "Previous review still active"):
                            mod.submit_asc_app(
                                target=target, version="0.1.3", repo_root=self.root,
                                env=self.base_env(), runner=apple,
                            )
                    self.assertEqual(calls, [["asc", "versions", "list"], ["asc", "versions", "create"]])

    def test_idempotent_skip_when_already_waiting_for_review_or_ready_for_sale(self) -> None:
        for state_field, state_val in (
            ("appStoreState", "WAITING_FOR_REVIEW"),
            ("appVersionState", "IN_REVIEW"),
            ("appStoreState", "READY_FOR_SALE"),
            ("appVersionState", "READY_FOR_DISTRIBUTION"),
        ):
            with self.subTest(state_field=state_field, state_val=state_val):
                calls: list[list[str]] = []

                def fake_runner(
                    argv: Sequence[str],
                    env: Mapping[str, str] | None,
                    cwd: Path | None,
                ) -> subprocess.CompletedProcess[str]:
                    calls.append(list(argv))
                    if argv[:3] == ["asc", "versions", "list"]:
                        payload = {
                            "data": [
                                {
                                    "id": "ver-existing-1",
                                    "attributes": {
                                        "platform": "IOS",
                                        "versionString": "0.2.0",
                                        state_field: state_val,
                                        "releaseType": "AFTER_APPROVAL",
                                    },
                                }
                            ]
                        }
                        return completed(argv, 0, stdout=json.dumps(payload))
                    raise AssertionError(f"Unexpected write command on already_submitted version: {argv}")

                buf = io.StringIO()
                with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(buf):
                    code, receipt = mod.submit_asc_app(
                        target="ios",
                        version="0.2.0",
                        repo_root=self.root,
                        env=self.base_env(),
                        runner=fake_runner,
                    )

                self.assertEqual(code, 0)
                self.assertEqual(receipt.status, "already_submitted")
                self.assertEqual(receipt.version_id, "ver-existing-1")
                self.assertEqual(len(calls), 1)
                self.assertEqual(calls[0][:3], ["asc", "versions", "list"])
                self.assertIn("already_submitted", self.summary_file.read_text(encoding="utf-8"))

    def test_creates_version_and_updates_whats_new_when_prior_live_version_exists(self) -> None:
        calls: list[list[str]] = []

        def fake_runner(
            argv: Sequence[str],
            env: Mapping[str, str] | None,
            cwd: Path | None,
        ) -> subprocess.CompletedProcess[str]:
            calls.append(list(argv))
            if argv[:3] == ["asc", "versions", "list"]:
                return completed(
                    argv,
                    0,
                    stdout=json.dumps(
                        {
                            "data": [
                                {
                                    "id": "ver-010",
                                    "attributes": {
                                        "platform": "IOS",
                                        "versionString": "0.1.0",
                                        "appStoreState": "READY_FOR_SALE",
                                    },
                                }
                            ]
                        }
                    ),
                )
            if argv[:3] == ["asc", "versions", "create"]:
                return completed(argv, 0, stdout=json.dumps({"data": {"id": "ver-020"}}))
            if argv[:3] == ["asc", "localizations", "update"]:
                return completed(argv, 0, stdout=json.dumps({"data": {"id": "loc-en"}}))
            if argv[0] == "./scripts/deploy_testflight.sh":
                return completed(argv, 0, stdout="==> Done: Suzaku 0.2.0 (12) is on TestFlight (build id build-uuid-12)\n")
            if argv[:3] == ["asc", "builds", "list"]:
                return completed(
                    argv,
                    0,
                    stdout=json.dumps(
                        {
                            "data": [
                                {
                                    "id": "build-uuid-12",
                                    "attributes": {"version": "12", "processingState": "VALID"},
                                }
                            ]
                        }
                    ),
                )
            if argv[:3] == ["asc", "versions", "attach-build"]:
                return completed(argv, 0, stdout="{}")
            if argv[:2] == ["asc", "validate"]:
                return completed(argv, 0, stdout=json.dumps({"checks": [], "summary": {"blocking": 0}}))
            if argv[:3] == ["asc", "review", "submit"]:
                return completed(argv, 0, stdout=json.dumps({"data": {"id": "sub-1"}}))
            raise AssertionError(f"Unexpected command: {argv}")

        notes_file = self.root / "custom-notes.txt"
        notes_file.write_text("Bug fixes and improvements in 0.2.0.", encoding="utf-8")

        buf = io.StringIO()
        with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(buf):
            code, receipt = mod.submit_asc_app(
                target="ios",
                version="0.2.0",
                release_notes_file=notes_file,
                repo_root=self.root,
                env=self.base_env(),
                runner=fake_runner,
            )

        self.assertEqual(code, 0)
        self.assertEqual(receipt.status, "submitted")
        self.assertEqual(receipt.version_id, "ver-020")
        self.assertEqual(receipt.build_id, "build-uuid-12")
        self.assertEqual(receipt.build_number, "12")
        self.assertTrue(receipt.whats_new_updated)

        create_cmd = next(c for c in calls if c[:3] == ["asc", "versions", "create"])
        self.assertIn("--release-type", create_cmd)
        self.assertIn("AFTER_APPROVAL", create_cmd)
        self.assertIn("6844010636", create_cmd)

        loc_cmd = next(c for c in calls if c[:3] == ["asc", "localizations", "update"])
        self.assertIn("--whats-new", loc_cmd)
        self.assertIn("Bug fixes and improvements in 0.2.0.", loc_cmd)

        deploy_cmd = next(c for c in calls if c[0] == "./scripts/deploy_testflight.sh")
        self.assertIn("--skip-js-checks", deploy_cmd)
        self.assertIn("--wait", deploy_cmd)

        submit_cmd = next(c for c in calls if c[:3] == ["asc", "review", "submit"])
        self.assertIn("--confirm", submit_cmd)
        self.assertIn("--build-id", submit_cmd)
        self.assertIn("build-uuid-12", submit_cmd)

    def test_reuses_editable_version_and_skips_whats_new_on_initial_release(self) -> None:
        calls: list[list[str]] = []

        def fake_runner(
            argv: Sequence[str],
            env: Mapping[str, str] | None,
            cwd: Path | None,
        ) -> subprocess.CompletedProcess[str]:
            calls.append(list(argv))
            if argv[:3] == ["asc", "versions", "list"]:
                return completed(
                    argv,
                    0,
                    stdout=json.dumps(
                        {
                            "data": [
                                {
                                    "id": "ver-init",
                                    "attributes": {
                                        "platform": "IOS",
                                        "versionString": "0.1.0",
                                        "appStoreState": "PREPARE_FOR_SUBMISSION",
                                        "releaseType": "MANUAL",
                                    },
                                }
                            ]
                        }
                    ),
                )
            if argv[:3] == ["asc", "versions", "update"]:
                return completed(argv, 0, stdout=json.dumps({"data": {"id": "ver-init"}}))
            if argv[0] == "./scripts/deploy_testflight.sh":
                return completed(argv, 0, stdout="==> Done: Suzaku 0.1.0 (5) is on TestFlight (build id build-5)\n")
            if argv[:3] == ["asc", "builds", "list"]:
                return completed(
                    argv,
                    0,
                    stdout=json.dumps(
                        {"data": [{"id": "build-5", "attributes": {"version": "5", "processingState": "VALID"}}]}
                    ),
                )
            if argv[:3] == ["asc", "versions", "attach-build"]:
                return completed(argv, 0, stdout="{}")
            if argv[:2] == ["asc", "validate"]:
                return completed(argv, 0, stdout=json.dumps({"checks": []}))
            if argv[:3] == ["asc", "review", "submit"]:
                return completed(argv, 0, stdout="{}")
            raise AssertionError(f"Unexpected command: {argv}")

        buf = io.StringIO()
        with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(buf):
            code, receipt = mod.submit_asc_app(
                target="ios",
                version="0.1.0",
                repo_root=self.root,
                env=self.base_env(),
                runner=fake_runner,
            )

        self.assertEqual(code, 0)
        self.assertEqual(receipt.version_id, "ver-init")
        self.assertFalse(receipt.whats_new_updated)
        self.assertFalse(any(c[:3] == ["asc", "versions", "create"] for c in calls))
        self.assertFalse(any(c[:3] == ["asc", "localizations", "update"] for c in calls))

        update_cmd = next(c for c in calls if c[:3] == ["asc", "versions", "update"])
        self.assertIn("--version-id", update_cmd)
        self.assertIn("ver-init", update_cmd)
        self.assertIn("AFTER_APPROVAL", update_cmd)

    def test_validate_blocking_error_aborts_before_submit(self) -> None:
        calls: list[list[str]] = []

        def fake_runner(
            argv: Sequence[str],
            env: Mapping[str, str] | None,
            cwd: Path | None,
        ) -> subprocess.CompletedProcess[str]:
            calls.append(list(argv))
            if argv[:3] == ["asc", "versions", "list"]:
                return completed(
                    argv,
                    0,
                    stdout=json.dumps(
                        {
                            "data": [
                                {
                                    "id": "ver-init",
                                    "attributes": {
                                        "platform": "IOS",
                                        "versionString": "0.1.0",
                                        "appStoreState": "PREPARE_FOR_SUBMISSION",
                                        "releaseType": "AFTER_APPROVAL",
                                    },
                                }
                            ]
                        }
                    ),
                )
            if argv[0] == "./scripts/deploy_testflight.sh":
                return completed(argv, 0, stdout="Done (build id b-1)")
            if argv[:3] == ["asc", "builds", "list"]:
                return completed(
                    argv,
                    0,
                    stdout=json.dumps({"data": [{"id": "b-1", "attributes": {"version": "1", "processingState": "VALID"}}]}),
                )
            if argv[:3] == ["asc", "versions", "attach-build"]:
                return completed(argv, 0, stdout="{}")
            if argv[:2] == ["asc", "validate"]:
                return completed(
                    argv,
                    1,
                    stdout=json.dumps(
                        {
                            "checks": [
                                {"severity": "error", "id": "screenshots", "message": "Missing iPad screenshots"}
                            ]
                        }
                    ),
                )
            raise AssertionError(f"Must not submit after validate failure, got: {argv}")

        buf = io.StringIO()
        with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(buf):
            with self.assertRaisesRegex(mod.SubmissionError, "Missing iPad screenshots"):
                mod.submit_asc_app(
                    target="ios",
                    version="0.1.0",
                    repo_root=self.root,
                    env=self.base_env(),
                    runner=fake_runner,
                )

        self.assertFalse(any(c[:3] == ["asc", "review", "submit"] for c in calls))

    def test_ios_uses_parsed_build_id_when_asc_list_only_shows_older_valid_build(self) -> None:
        calls: list[list[str]] = []

        def fake_runner(
            argv: Sequence[str],
            env: Mapping[str, str] | None,
            cwd: Path | None,
        ) -> subprocess.CompletedProcess[str]:
            calls.append(list(argv))
            if argv[:3] == ["asc", "versions", "list"]:
                return completed(
                    argv,
                    0,
                    stdout=json.dumps(
                        {
                            "data": [
                                {
                                    "id": "ver-020",
                                    "attributes": {
                                        "platform": "IOS",
                                        "versionString": "0.2.0",
                                        "appStoreState": "PREPARE_FOR_SUBMISSION",
                                        "releaseType": "AFTER_APPROVAL",
                                    },
                                }
                            ]
                        }
                    ),
                )
            if argv[0] == "./scripts/deploy_testflight.sh":
                return completed(
                    argv,
                    0,
                    stdout="==> Done: Suzaku 0.2.0 (42) is on TestFlight (build id build-new-42)\n",
                )
            if argv[:3] == ["asc", "builds", "list"]:
                # Eventual consistency: ASC list still only shows older build 41
                return completed(
                    argv,
                    0,
                    stdout=json.dumps(
                        {
                            "data": [
                                {
                                    "id": "build-stale-41",
                                    "attributes": {"version": "41", "processingState": "VALID"},
                                }
                            ]
                        }
                    ),
                )
            if argv[:3] == ["asc", "versions", "attach-build"]:
                return completed(argv, 0, stdout="{}")
            if argv[:2] == ["asc", "validate"]:
                return completed(argv, 0, stdout=json.dumps({"checks": []}))
            if argv[:3] == ["asc", "review", "submit"]:
                return completed(argv, 0, stdout="{}")
            raise AssertionError(f"Unexpected command: {argv}")

        buf = io.StringIO()
        with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(buf):
            code, receipt = mod.submit_asc_app(
                target="ios",
                version="0.2.0",
                repo_root=self.root,
                env=self.base_env(),
                runner=fake_runner,
            )

        self.assertEqual(code, 0)
        self.assertEqual(receipt.build_id, "build-new-42")
        self.assertEqual(receipt.build_number, "42")
        attach_cmd = next(c for c in calls if c[:3] == ["asc", "versions", "attach-build"])
        self.assertIn("build-new-42", attach_cmd)
        self.assertNotIn("build-stale-41", attach_cmd)
        submit_cmd = next(c for c in calls if c[:3] == ["asc", "review", "submit"])
        self.assertIn("build-new-42", submit_cmd)

    def test_whats_new_over_4000_chars_aborts_before_build_and_upload(self) -> None:
        calls: list[list[str]] = []

        def fake_runner(
            argv: Sequence[str],
            env: Mapping[str, str] | None,
            cwd: Path | None,
        ) -> subprocess.CompletedProcess[str]:
            calls.append(list(argv))
            if argv[:3] == ["asc", "versions", "list"]:
                return completed(
                    argv,
                    0,
                    stdout=json.dumps(
                        {
                            "data": [
                                {
                                    "id": "ver-010",
                                    "attributes": {
                                        "platform": "IOS",
                                        "versionString": "0.1.0",
                                        "appStoreState": "READY_FOR_SALE",
                                    },
                                }
                            ]
                        }
                    ),
                )
            if argv[:3] == ["asc", "versions", "create"]:
                return completed(argv, 0, stdout=json.dumps({"data": {"id": "ver-020"}}))
            raise AssertionError(f"Must abort before localizations update / build, got: {argv}")

        too_long = self.root / "long-notes.txt"
        too_long.write_text("x" * (mod.MAX_WHATS_NEW_CHARS + 1), encoding="utf-8")

        buf = io.StringIO()
        with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(buf):
            with self.assertRaisesRegex(mod.SubmissionError, "4000-character limit"):
                mod.submit_asc_app(
                    target="ios",
                    version="0.2.0",
                    release_notes_file=too_long,
                    repo_root=self.root,
                    env=self.base_env(),
                    runner=fake_runner,
                )

        self.assertFalse(any(c[0] == "./scripts/deploy_testflight.sh" for c in calls))

    def test_dry_run_ios_executes_zero_commands(self) -> None:
        def forbidden_runner(
            argv: Sequence[str],
            env: Mapping[str, str] | None,
            cwd: Path | None,
        ) -> subprocess.CompletedProcess[str]:
            raise AssertionError(f"Dry run must not run commands: {argv}")

        buf = io.StringIO()
        with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(buf):
            code = mod.main(
                ["--target", "ios", "--version", "0.2.0", "--dry-run"],
                repo_root=self.root,
                env=self.base_env(),
                runner=forbidden_runner,
            )

        self.assertEqual(code, 0)
        self.assertIn("deploy_testflight.sh", buf.getvalue())
        self.assertIn("asc review submit", buf.getvalue())


class AscMacosSafariSubmissionTests(TempRepoMixin):
    def test_compute_next_build_number(self) -> None:
        self.assertEqual(mod.compute_next_build_number({"data": []}), 1)
        self.assertEqual(
            mod.compute_next_build_number(
                {
                    "data": [
                        {"id": "1", "attributes": {"version": "2"}},
                        {"id": "2", "attributes": {"version": "9"}},
                        {"id": "3", "attributes": {"version": "4"}},
                        {"id": "4", "attributes": {"version": "not-a-number"}},
                    ]
                }
            ),
            10,
        )

    def test_full_macos_safari_pipeline_with_sandbox_check_and_keychain_cleanup(self) -> None:
        calls: list[list[str]] = []
        exported_plist_cert: list[str] = []
        login_kc = str(self.root / "Library" / "Keychains" / "login.keychain-db")

        def fake_runner(
            argv: Sequence[str],
            env: Mapping[str, str] | None,
            cwd: Path | None,
        ) -> subprocess.CompletedProcess[str]:
            calls.append(list(argv))
            if argv[:3] == ["asc", "versions", "list"]:
                return completed(
                    argv,
                    0,
                    stdout=json.dumps(
                        {
                            "data": [
                                {
                                    "id": "mac-v010",
                                    "attributes": {
                                        "platform": "MAC_OS",
                                        "versionString": "0.1.0",
                                        "appStoreState": "READY_FOR_SALE",
                                    },
                                }
                            ]
                        }
                    ),
                )
            if argv[:3] == ["asc", "versions", "create"]:
                return completed(argv, 0, stdout=json.dumps({"data": {"id": "mac-v020"}}))
            if argv[:3] == ["asc", "localizations", "update"]:
                return completed(argv, 0, stdout="{}")
            if argv[:3] == ["asc", "builds", "list"]:
                return completed(
                    argv,
                    0,
                    stdout=json.dumps(
                        {
                            "data": [
                                {"id": "old-1", "attributes": {"version": "3"}},
                                {"id": "old-2", "attributes": {"version": "7"}},
                            ]
                        }
                    ),
                )
            if argv[:2] == ["xcodebuild", "archive"]:
                archive_path = Path(argv[argv.index("-archivePath") + 1])
                ext_dir = (
                    archive_path
                    / "Products"
                    / "Applications"
                    / mod.DEFAULT_SAFARI_MAC_APP_NAME
                    / "Contents"
                    / "PlugIns"
                    / mod.DEFAULT_SAFARI_MAC_EXT_NAME
                )
                ext_dir.mkdir(parents=True, exist_ok=True)
                return completed(argv, 0, stdout="ARCHIVE SUCCEEDED")
            if argv[:3] == ["codesign", "-d", "--entitlements"]:
                return completed(argv, 0, stdout=sandbox_plist_xml(True))
            if argv[:3] == ["security", "list-keychains", "-d"] and "-s" not in argv:
                return completed(argv, 0, stdout=f'    "{login_kc}"\n')
            if Path(argv[0]).name == "openssl":
                out_p12 = Path(argv[argv.index("-out") + 1])
                out_p12.write_bytes(b"FAKE-P12")
                return completed(argv, 0)
            if argv[0] == "security":
                return completed(argv, 0)
            if argv[:2] == ["xcodebuild", "-exportArchive"]:
                plist_path = Path(argv[argv.index("-exportOptionsPlist") + 1])
                exported = plistlib.loads(plist_path.read_bytes())
                exported_plist_cert.append(str(exported.get("installerSigningCertificate")))
                export_dir = Path(argv[argv.index("-exportPath") + 1])
                export_dir.mkdir(parents=True, exist_ok=True)
                (export_dir / "Suzaku Clipper for Safari.pkg").write_bytes(b"FAKE-SIGNED-PKG")
                return completed(argv, 0, stdout="EXPORT SUCCEEDED")
            if argv[:3] == ["asc", "builds", "upload"]:
                return completed(argv, 0, stdout=json.dumps({"buildId": "mac-build-8"}))
            if argv[:3] == ["asc", "versions", "attach-build"]:
                return completed(argv, 0, stdout="{}")
            if argv[:2] == ["asc", "validate"]:
                return completed(argv, 0, stdout=json.dumps({"checks": []}))
            if argv[:3] == ["asc", "review", "submit"]:
                return completed(argv, 0, stdout="{}")
            raise AssertionError(f"Unexpected command: {argv}")

        buf = io.StringIO()
        with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(buf):
            code, receipt = mod.submit_asc_app(
                target="macos-safari",
                version="0.2.0",
                repo_root=self.root,
                env=self.base_env(),
                runner=fake_runner,
            )

        self.assertEqual(code, 0)
        self.assertEqual(receipt.app_id, "6852240733")
        self.assertEqual(receipt.platform, "MAC_OS")
        self.assertEqual(receipt.build_number, "8")
        self.assertEqual(receipt.build_id, "mac-build-8")
        self.assertTrue(receipt.whats_new_updated)

        # Verify archive build number auto-incremented above highest ASC build (7 -> 8)
        archive_cmd = next(c for c in calls if c[:2] == ["xcodebuild", "archive"])
        self.assertIn("CURRENT_PROJECT_VERSION=8", archive_cmd)
        self.assertIn("MARKETING_VERSION=0.2.0", archive_cmd)

        # Verify both .app and .appex sandbox entitlements were checked
        codesign_cmds = [c for c in calls if c[:3] == ["codesign", "-d", "--entitlements"]]
        self.assertEqual(len(codesign_cmds), 2)
        self.assertTrue(codesign_cmds[0][-1].endswith(".app"))
        self.assertTrue(codesign_cmds[1][-1].endswith(".appex"))

        # Verify installerSigningCertificate override without mutating repo plist
        self.assertEqual(exported_plist_cert, ["3rd Party Mac Developer Installer"])
        repo_plist = plistlib.loads((self.root / "extensions/safari-macos/ExportOptions.plist").read_bytes())
        self.assertEqual(repo_plist["installerSigningCertificate"], "Mac Installer Distribution")

        # Verify partition list and guaranteed keychain cleanup
        self.assertTrue(
            any(c[:4] == ["security", "set-key-partition-list", "-S", "apple-tool:,apple:,codesign:"] for c in calls)
        )
        restore_cmds = [c for c in calls if c[:5] == ["security", "list-keychains", "-d", "user", "-s"]]
        self.assertGreaterEqual(len(restore_cmds), 2)
        self.assertEqual(restore_cmds[-1], ["security", "list-keychains", "-d", "user", "-s", login_kc])
        self.assertTrue(any(c[:2] == ["security", "delete-keychain"] for c in calls))

        # Verify upload used --pkg and --build-number 8 --wait
        upload_cmd = next(c for c in calls if c[:3] == ["asc", "builds", "upload"])
        self.assertIn("--pkg", upload_cmd)
        self.assertIn("--build-number", upload_cmd)
        self.assertIn("8", upload_cmd)
        self.assertIn("--wait", upload_cmd)

    def test_macos_safari_restores_keychain_even_when_export_fails(self) -> None:
        calls: list[list[str]] = []
        login_kc = str(self.root / "Library" / "Keychains" / "login.keychain-db")

        def fake_runner(
            argv: Sequence[str],
            env: Mapping[str, str] | None,
            cwd: Path | None,
        ) -> subprocess.CompletedProcess[str]:
            calls.append(list(argv))
            if argv[:2] == ["xcodebuild", "archive"]:
                archive_path = Path(argv[argv.index("-archivePath") + 1])
                ext_dir = (
                    archive_path
                    / "Products"
                    / "Applications"
                    / mod.DEFAULT_SAFARI_MAC_APP_NAME
                    / "Contents"
                    / "PlugIns"
                    / mod.DEFAULT_SAFARI_MAC_EXT_NAME
                )
                ext_dir.mkdir(parents=True, exist_ok=True)
                return completed(argv, 0)
            if argv[:3] == ["codesign", "-d", "--entitlements"]:
                return completed(argv, 0, stdout=sandbox_plist_xml(True))
            if argv[:3] == ["security", "list-keychains", "-d"] and "-s" not in argv:
                return completed(argv, 0, stdout=f'    "{login_kc}"\n')
            if Path(argv[0]).name == "openssl":
                Path(argv[argv.index("-out") + 1]).write_bytes(b"FAKE-P12")
                return completed(argv, 0)
            if argv[0] == "security":
                return completed(argv, 0)
            if argv[:2] == ["xcodebuild", "-exportArchive"]:
                return completed(argv, 70, stderr="Export failed: signing identity expired")
            raise AssertionError(f"Unexpected command: {argv}")

        with self.assertRaisesRegex(mod.SubmissionError, "signing identity expired"):
            mod.build_and_export_macos_safari_pkg(
                repo_root=self.root,
                version="0.2.0",
                build_number=4,
                env=self.base_env(),
                runner=fake_runner,
            )

        restore_cmds = [c for c in calls if c[:5] == ["security", "list-keychains", "-d", "user", "-s"]]
        self.assertEqual(restore_cmds[-1], ["security", "list-keychains", "-d", "user", "-s", login_kc])
        self.assertTrue(any(c[:2] == ["security", "delete-keychain"] for c in calls))

    def test_macos_safari_restores_keychain_and_umask_on_sigterm_and_mkdtemp_error(self) -> None:
        calls: list[list[str]] = []
        login_kc = str(self.root / "Library" / "Keychains" / "login.keychain-db")
        initial_umask = os.umask(0o022)
        os.umask(initial_umask)
        initial_sigterm = signal.getsignal(signal.SIGTERM)

        def fake_runner(
            argv: Sequence[str],
            env: Mapping[str, str] | None,
            cwd: Path | None,
        ) -> subprocess.CompletedProcess[str]:
            calls.append(list(argv))
            if argv[:2] == ["xcodebuild", "archive"]:
                archive_path = Path(argv[argv.index("-archivePath") + 1])
                ext_dir = (
                    archive_path
                    / "Products"
                    / "Applications"
                    / mod.DEFAULT_SAFARI_MAC_APP_NAME
                    / "Contents"
                    / "PlugIns"
                    / mod.DEFAULT_SAFARI_MAC_EXT_NAME
                )
                ext_dir.mkdir(parents=True, exist_ok=True)
                return completed(argv, 0)
            if argv[:3] == ["codesign", "-d", "--entitlements"]:
                return completed(argv, 0, stdout=sandbox_plist_xml(True))
            if argv[:3] == ["security", "list-keychains", "-d"] and "-s" not in argv:
                return completed(argv, 0, stdout=f'    "{login_kc}"\n')
            if Path(argv[0]).name == "openssl":
                Path(argv[argv.index("-out") + 1]).write_bytes(b"FAKE-P12")
                return completed(argv, 0)
            if argv[0] == "security":
                return completed(argv, 0)
            if argv[:2] == ["xcodebuild", "-exportArchive"]:
                # Simulate SIGTERM arriving during exportArchive
                os.kill(os.getpid(), signal.SIGTERM)
                return completed(argv, 0)
            raise AssertionError(f"Unexpected command: {argv}")

        with self.assertRaises(SystemExit) as ctx:
            mod.build_and_export_macos_safari_pkg(
                repo_root=self.root,
                version="0.2.0",
                build_number=5,
                env=self.base_env(),
                runner=fake_runner,
            )

        self.assertEqual(ctx.exception.code, 128 + signal.SIGTERM)
        restore_cmds = [c for c in calls if c[:5] == ["security", "list-keychains", "-d", "user", "-s"]]
        self.assertEqual(restore_cmds[-1], ["security", "list-keychains", "-d", "user", "-s", login_kc])
        self.assertTrue(any(c[:2] == ["security", "delete-keychain"] for c in calls))
        current_umask = os.umask(initial_umask)
        os.umask(current_umask)
        self.assertEqual(current_umask, initial_umask)
        self.assertEqual(signal.getsignal(signal.SIGTERM), initial_sigterm)

        # Also verify mkdtemp failure still restores umask cleanly
        with mock.patch("release_submit_stores.tempfile.mkdtemp", side_effect=OSError("disk full")):
            with self.assertRaisesRegex(OSError, "disk full"):
                mod.build_and_export_macos_safari_pkg(
                    repo_root=self.root,
                    version="0.2.0",
                    build_number=6,
                    env=self.base_env(),
                    runner=fake_runner,
                )
        after_err_umask = os.umask(initial_umask)
        os.umask(after_err_umask)
        self.assertEqual(after_err_umask, initial_umask)
        self.assertEqual(signal.getsignal(signal.SIGTERM), initial_sigterm)

    def test_macos_safari_aborts_if_app_sandbox_missing(self) -> None:
        def fake_runner(
            argv: Sequence[str],
            env: Mapping[str, str] | None,
            cwd: Path | None,
        ) -> subprocess.CompletedProcess[str]:
            if argv[:2] == ["xcodebuild", "archive"]:
                archive_path = Path(argv[argv.index("-archivePath") + 1])
                ext_dir = (
                    archive_path
                    / "Products"
                    / "Applications"
                    / mod.DEFAULT_SAFARI_MAC_APP_NAME
                    / "Contents"
                    / "PlugIns"
                    / mod.DEFAULT_SAFARI_MAC_EXT_NAME
                )
                ext_dir.mkdir(parents=True, exist_ok=True)
                return completed(argv, 0)
            if argv[:3] == ["codesign", "-d", "--entitlements"]:
                # .app has sandbox, .appex does NOT
                return completed(argv, 0, stdout=sandbox_plist_xml(not argv[-1].endswith(".appex")))
            raise AssertionError(f"Must abort before keychain/export: {argv}")

        with self.assertRaisesRegex(mod.SubmissionError, "com.apple.security.app-sandbox"):
            mod.build_and_export_macos_safari_pkg(
                repo_root=self.root,
                version="0.2.0",
                build_number=1,
                env=self.base_env(),
                runner=fake_runner,
            )

    def test_dry_run_macos_safari_executes_zero_commands(self) -> None:
        def forbidden_runner(
            argv: Sequence[str],
            env: Mapping[str, str] | None,
            cwd: Path | None,
        ) -> subprocess.CompletedProcess[str]:
            raise AssertionError(f"Dry run must not run commands: {argv}")

        buf = io.StringIO()
        with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(buf):
            code = mod.main(
                ["--target", "macos-safari", "--version", "0.2.0", "--dry-run"],
                repo_root=self.root,
                env=self.base_env(),
                runner=forbidden_runner,
            )

        self.assertEqual(code, 0)
        self.assertIn("3rd Party Mac Developer Installer", buf.getvalue())
        self.assertIn("6852240733", buf.getvalue())


class CliValidationTests(unittest.TestCase):
    def test_version_required_for_ios_and_macos_safari(self) -> None:
        for target in ("ios", "macos-safari"):
            with self.subTest(target=target):
                buf = io.StringIO()
                with contextlib.redirect_stderr(buf):
                    with self.assertRaises(SystemExit) as ctx:
                        mod.parse_args(["--target", target])
                self.assertEqual(ctx.exception.code, 2)

        parsed = mod.parse_args(["--target", "extensions"])
        self.assertEqual(parsed.target, "extensions")
        self.assertEqual(parsed.version, "")


if __name__ == "__main__":
    unittest.main()
