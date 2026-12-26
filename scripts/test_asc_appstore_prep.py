"""Offline unit tests for scripts/asc_appstore_prep.py, iOS metadata, and PrivacyInfo.xcprivacy.

Run: python3 -B -m unittest scripts/test_asc_appstore_prep.py
"""

from __future__ import annotations

import contextlib
import io
import json
import struct
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPTS_DIR))

import asc_appstore_prep as prep  # noqa: E402

MOBILE_VERSION = json.loads((SCRIPTS_DIR.parent / "mobile/package.json").read_text(encoding="utf-8"))["version"]


def make_png(width: int, height: int, color_type: int = 2, *, include_trns: bool = False) -> bytes:
    """Create a minimal valid PNG header (color_type=2 RGB opaque, 6 RGBA, optional tRNS chunk)."""
    ihdr = struct.pack(">IIBBBBB", width, height, 8, color_type, 0, 0, 0)
    chunks = [b"\x89PNG\r\n\x1a\n", struct.pack(">I", len(ihdr)), b"IHDR", ihdr, b"\x00\x00\x00\x00"]
    if include_trns:
        trns = b"\x00\x00\x00\x00\x00\x00"
        chunks.extend([struct.pack(">I", len(trns)), b"tRNS", trns, b"\x00\x00\x00\x00"])
    chunks.extend([struct.pack(">I", 0), b"IEND", b"\x00\x00\x00\x00"])
    return b"".join(chunks)


def make_jpeg(width: int, height: int) -> bytes:
    """Create a minimal JPEG with a valid SOF0 frame header."""
    sof0_body = struct.pack(">BHHB", 8, height, width, 3)
    return b"\xff\xd8\xff\xc0" + struct.pack(">H", len(sof0_body) + 2) + sof0_body + b"\xff\xd9"


def make_valid_version_payload(
    *,
    version_string: str = MOBILE_VERSION,
    release_type: str = "MANUAL",
    state: str = "PREPARE_FOR_SUBMISSION",
    build_id: str | None = "build-123",
    processing_state: str = "VALID",
) -> dict[str, object]:
    payload: dict[str, object] = {
        "data": {
            "id": prep.DEFAULT_VERSION_ID,
            "type": "appStoreVersions",
            "attributes": {
                "versionString": version_string,
                "releaseType": release_type,
                "appStoreState": state,
            },
            "relationships": {
                "build": {
                    "data": {"type": "builds", "id": build_id} if build_id else None,
                }
            },
        },
        "included": (
            [
                {
                    "type": "builds",
                    "id": build_id,
                    "attributes": {"processingState": processing_state, "version": "42"},
                }
            ]
            if build_id
            else []
        ),
    }
    return payload


class RepoMetadataAndManifestTests(unittest.TestCase):
    def test_repo_ios_metadata_meets_all_apple_limits_and_rules(self) -> None:
        meta = prep.load_ios_metadata(prep.DEFAULT_METADATA_DIR, prep.DEFAULT_LOCALE)
        issues = prep.validate_ios_metadata(meta)
        self.assertEqual(issues, (), f"Unexpected metadata issues: {issues}")
        self.assertLessEqual(len(meta.name), 30)
        self.assertLessEqual(len(meta.subtitle), 30)
        self.assertLessEqual(len(meta.promotional_text), 170)
        self.assertLessEqual(len(meta.keywords), 100)
        self.assertLessEqual(len(meta.description), 4000)
        self.assertLessEqual(len(meta.release_notes), 4000)
        self.assertLessEqual(len(meta.review_notes), 4000)
        self.assertEqual(meta.name, "Suzaku")
        self.assertEqual(meta.copyright, "2026 Friedemann Lipphardt")
        self.assertEqual(meta.support_url, "https://github.com/Fredddi43/suzaku/issues")
        self.assertEqual(meta.marketing_url, "https://fredddi43.github.io/suzaku/")
        self.assertEqual(meta.privacy_url, "https://fredddi43.github.io/suzaku/privacy.html")
        self.assertNotIn(", ", meta.keywords)
        for brand in prep.FORBIDDEN_TRADEMARKS:
            self.assertNotIn(brand, meta.keywords.lower())
            self.assertNotIn(brand, meta.description.lower())

    def test_all_three_ios_privacy_manifests_are_valid_and_accurate(self) -> None:
        app_issues = prep.validate_privacy_manifest(
            prep.DEFAULT_APP_PRIVACY_MANIFEST,
            required_categories=(
                "NSPrivacyAccessedAPICategoryDiskSpace",
                "NSPrivacyAccessedAPICategoryFileTimestamp",
                "NSPrivacyAccessedAPICategorySystemBootTime",
                "NSPrivacyAccessedAPICategoryUserDefaults",
            ),
        )
        self.assertEqual(app_issues, ())

        share_issues = prep.validate_privacy_manifest(
            prep.DEFAULT_SHARE_PRIVACY_MANIFEST,
            required_categories=("NSPrivacyAccessedAPICategoryFileTimestamp",),
        )
        self.assertEqual(share_issues, ())

        safari_issues = prep.validate_privacy_manifest(
            prep.DEFAULT_SAFARI_PRIVACY_MANIFEST,
            required_categories=(),
        )
        self.assertEqual(safari_issues, ())

    def test_xcode_pbxproj_integrity_and_extension_privacy_wiring(self) -> None:
        info = prep.read_xcode_project_info(prep.DEFAULT_PBXPROJ)
        self.assertEqual(info.issues, ())
        self.assertEqual(info.marketing_version, MOBILE_VERSION)
        self.assertEqual(info.targeted_device_families, ("1", "2"))
        self.assertTrue(info.suzaku_share_privacy_wired)
        self.assertTrue(info.suzaku_safari_privacy_wired)

    def test_macos_safari_project_manifests_and_metadata_are_valid(self) -> None:
        mac_root = prep.REPO_ROOT / "extensions" / "safari-macos"
        mac_pbx = mac_root / "SuzakuSafariMac.xcodeproj" / "project.pbxproj"
        pbx_text = mac_pbx.read_text(encoding="utf-8")
        self.assertTrue(prep._check_pbxproj_balanced(pbx_text))
        obj_ids = prep.re.findall(r"^\t\t([0-9A-F]{24})\b[^=\n]*=", pbx_text, flags=prep.re.MULTILINE)
        self.assertGreater(len(obj_ids), 20)
        self.assertEqual(len(obj_ids), len(set(obj_ids)), "Duplicate object IDs in SuzakuSafariMac pbxproj")

        for manifest_path in (
            mac_root / "App" / "PrivacyInfo.xcprivacy",
            mac_root / "Extension" / "PrivacyInfo.xcprivacy",
        ):
            self.assertEqual(prep.validate_privacy_manifest(manifest_path, required_categories=()), ())

        mac_meta_dir = prep.REPO_ROOT / "fastlane" / "metadata" / "macos-safari" / "en-US"
        name = (mac_meta_dir / "name.txt").read_text(encoding="utf-8").strip()
        subtitle = (mac_meta_dir / "subtitle.txt").read_text(encoding="utf-8").strip()
        description = (mac_meta_dir / "description.txt").read_text(encoding="utf-8").strip()
        keywords = (mac_meta_dir / "keywords.txt").read_text(encoding="utf-8").strip()
        review_notes = (
            prep.REPO_ROOT / "fastlane" / "metadata" / "macos-safari" / "review_information" / "notes.txt"
        ).read_text(encoding="utf-8").strip()
        self.assertLessEqual(len(name), 30)
        self.assertLessEqual(len(subtitle), 30)
        self.assertLessEqual(len(keywords), 100)
        self.assertLessEqual(len(description), 4000)
        self.assertLessEqual(len(review_notes), 4000)
        self.assertNotIn(", ", keywords)
        for brand in prep.FORBIDDEN_TRADEMARKS:
            self.assertNotIn(brand, keywords.lower())
            self.assertNotIn(brand, description.lower())

    def test_offline_preflight_passes_on_repo(self) -> None:
        res = prep.run_preflight(offline=True, skip_url_check=True)
        self.assertTrue(res.ok, f"Expected offline preflight to pass, got: {res.blocking}")

    def test_preflight_catches_missing_safari_privacy_manifest(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            missing = Path(tmp) / "PrivacyInfo.xcprivacy"
            res = prep.run_preflight(
                safari_privacy_manifest=missing,
                offline=True,
                skip_url_check=True,
            )
            self.assertFalse(res.ok)
            self.assertIn("Privacy manifest missing", "\n".join(res.blocking))


class MetadataValidationNegativeTests(unittest.TestCase):
    def _base_meta(self, **overrides: str) -> prep.IOSMetadata:
        base = prep.load_ios_metadata(prep.DEFAULT_METADATA_DIR, prep.DEFAULT_LOCALE)
        return prep.IOSMetadata(**{**base.__dict__, **overrides})

    def test_rejects_overlong_fields(self) -> None:
        issues = prep.validate_ios_metadata(
            self._base_meta(
                name="x" * 31,
                subtitle="y" * 31,
                keywords="a" * 101,
                promotional_text="z" * 171,
                description="d" * 4001,
            )
        )
        joined = "\n".join(issues)
        self.assertIn("'name'", joined)
        self.assertIn("'subtitle'", joined)
        self.assertIn("'keywords'", joined)
        self.assertIn("'promotional_text'", joined)
        self.assertIn("'description'", joined)

    def test_rejects_spaces_after_commas_and_competitor_trademarks(self) -> None:
        issues = prep.validate_ios_metadata(
            self._base_meta(
                keywords="photo, eagle, pureref, lightroom",
                description="Better than PureRef and Eagle for designers.",
            )
        )
        joined = "\n".join(issues)
        self.assertIn("spaces around commas", joined)
        self.assertIn("eagle", joined)
        self.assertIn("pureref", joined)
        self.assertIn("lightroom", joined)


class ScreenshotValidationTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.dir = Path(self._tmp.name)

    def test_validates_iphone_69_and_ipad_13_screenshots(self) -> None:
        (self.dir / "iphone").mkdir()
        (self.dir / "ipad").mkdir()
        (self.dir / "iphone" / "01.png").write_bytes(make_png(1290, 2796))
        (self.dir / "iphone" / "02.jpg").write_bytes(make_jpeg(1320, 2868))
        (self.dir / "ipad" / "01.png").write_bytes(make_png(2064, 2752))

        ss = prep.collect_and_validate_screenshots(self.dir, require_ipad=True)
        self.assertEqual(ss.issues, ())
        self.assertEqual(len(ss.iphone_69), 2)
        self.assertEqual(len(ss.ipad_13), 1)

        cmds = prep.build_push_screenshots_plan(ss)
        self.assertEqual(len(cmds), 2)
        self.assertIn("IPHONE_69", cmds[0].argv)
        self.assertIn("IPAD_PRO_3GEN_129", cmds[1].argv)

    def test_rejects_missing_ipad_wrong_size_alpha_and_trns_png(self) -> None:
        (self.dir / "alpha.png").write_bytes(make_png(1290, 2796, color_type=6))
        (self.dir / "trns.png").write_bytes(make_png(1290, 2796, color_type=2, include_trns=True))
        (self.dir / "bad.png").write_bytes(make_png(800, 600))

        ss = prep.collect_and_validate_screenshots(self.dir, require_ipad=True)
        joined = "\n".join(ss.issues)
        self.assertIn("alpha.png: PNG has transparency/alpha channel", joined)
        self.assertIn("trns.png: PNG has transparency/alpha channel", joined)
        self.assertIn("unsupported dimensions 800x600", joined)
        self.assertIn('Missing required iPad 13"', joined)


class DryRunAndSafetyTests(unittest.TestCase):
    def test_push_metadata_omits_whats_new_by_default_and_uses_if_exists_update(self) -> None:
        meta = prep.load_ios_metadata(prep.DEFAULT_METADATA_DIR, prep.DEFAULT_LOCALE)
        cmds = prep.build_push_metadata_plan(
            meta=meta,
            sync_version="0.1.0",
            contact_first_name="Friedemann",
            contact_last_name="Lipphardt",
            contact_email="support@example.com",
            contact_phone="+1 408 555 0100",
        )
        shell_lines = "\n".join(c.format_shell() for c in cmds)
        self.assertIn("asc versions update --version-id f663a953-b63f-460f-8bbd-a3ff0495be13 --release-type MANUAL", shell_lines)
        self.assertIn("--version 0.1.0", shell_lines)
        self.assertIn("asc localizations update --id 1622d8ad-d4c1-4a80-bd24-26b6f43ad994", shell_lines)
        self.assertNotIn("--whats-new", shell_lines)
        self.assertIn("asc localizations update --type app-info --id 2c8c2bc3-7a18-4ca1-8e23-4bb17ccc47ec", shell_lines)
        self.assertIn("asc categories set --app 6844010636 --app-info 551c6b7c-5a8b-42b5-bc19-33765256229b --primary GRAPHICS_AND_DESIGN --secondary PRODUCTIVITY", shell_lines)
        self.assertIn("asc apps update --id 6844010636 --content-rights DOES_NOT_USE_THIRD_PARTY_CONTENT", shell_lines)
        self.assertIn("asc pricing schedule create --app 6844010636 --price 3.99 --base-territory US", shell_lines)
        self.assertNotIn("pricing schedule create --app 6844010636 --free", shell_lines)
        self.assertIn("asc pricing availability create --app 6844010636 --all-territories --available true --available-in-new-territories true --if-exists update", shell_lines)
        self.assertIn("asc pricing availability edit --app 6844010636 --territory CHN --available false", shell_lines)
        self.assertIn("asc age-rating edit --app 6844010636 --all-none", shell_lines)
        self.assertIn("asc review details-create --version-id f663a953-b63f-460f-8bbd-a3ff0495be13 --if-exists update --demo-account-required=false", shell_lines)
        self.assertNotIn("review submit", shell_lines)

    def test_push_metadata_supports_explicit_price_free_and_release_type_after_approval(self) -> None:
        buf_paid = io.StringIO()
        with contextlib.redirect_stdout(buf_paid):
            rc = prep.main(
                [
                    "--push-metadata",
                    "--price",
                    "3.99",
                    "--release-type",
                    "AFTER_APPROVAL",
                    "--dry-run",
                    "--json",
                ]
            )
        self.assertEqual(rc, 0)
        paid_cmds = json.loads(buf_paid.getvalue())
        ver_argv = next(c["argv"] for c in paid_cmds if c["argv"][:3] == ["asc", "versions", "update"])
        price_argv = next(
            c["argv"] for c in paid_cmds if c["argv"][:4] == ["asc", "pricing", "schedule", "create"]
        )
        self.assertEqual(ver_argv[ver_argv.index("--release-type") + 1], "AFTER_APPROVAL")
        self.assertEqual(
            price_argv,
            ["asc", "pricing", "schedule", "create", "--app", "6844010636", "--price", "3.99", "--base-territory", "US"],
        )

        buf_free = io.StringIO()
        with contextlib.redirect_stdout(buf_free):
            rc = prep.main(["--push-metadata", "--free", "--dry-run", "--json"])
        self.assertEqual(rc, 0)
        free_cmds = json.loads(buf_free.getvalue())
        free_price_argv = next(
            c["argv"] for c in free_cmds if c["argv"][:4] == ["asc", "pricing", "schedule", "create"]
        )
        self.assertEqual(
            free_price_argv,
            ["asc", "pricing", "schedule", "create", "--app", "6844010636", "--free", "--base-territory", "US"],
        )

    def test_price_and_free_are_mutually_exclusive_and_invalid_price_fails(self) -> None:
        with contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit) as ctx:
                prep.parse_args(["--push-metadata", "--price", "3.99", "--free"])
            self.assertNotEqual(ctx.exception.code, 0)

        for bad in ("0", "0.00", "-1.99", "free", "3.999"):
            with self.assertRaises(prep.PrepError):
                prep.validate_price_usd(bad)

    def test_live_preflight_allows_after_approval_when_explicitly_requested(self) -> None:
        def fake_runner(argv: list[str] | tuple[str, ...]) -> subprocess.CompletedProcess[str]:
            if argv[1] == "versions":
                return subprocess.CompletedProcess(
                    argv,
                    0,
                    stdout=json.dumps(make_valid_version_payload(release_type="AFTER_APPROVAL")),
                    stderr="",
                )
            if argv[1] == "review" and argv[2] == "submissions-list":
                return subprocess.CompletedProcess(argv, 0, stdout=json.dumps({"data": []}), stderr="")
            return subprocess.CompletedProcess(
                argv, 0, stdout=json.dumps({"summary": {"blocking": 0}, "checks": []}), stderr=""
            )

        res_default = prep.run_preflight(
            offline=False,
            skip_url_check=False,
            runner=fake_runner,
            url_checker=lambda _url: (True, "HTTP 200"),
        )
        self.assertFalse(res_default.ok)
        self.assertIn("releaseType must be MANUAL", "\n".join(res_default.blocking))

        res_explicit = prep.run_preflight(
            expected_release_type="AFTER_APPROVAL",
            offline=False,
            skip_url_check=False,
            runner=fake_runner,
            url_checker=lambda _url: (True, "HTTP 200"),
        )
        self.assertTrue(res_explicit.ok, f"Unexpected blocking issues: {res_explicit.blocking}")

    def test_push_metadata_includes_whats_new_when_opted_in(self) -> None:
        meta = prep.load_ios_metadata(prep.DEFAULT_METADATA_DIR, prep.DEFAULT_LOCALE)
        cmds = prep.build_push_metadata_plan(meta=meta, include_whats_new=True)
        loc_cmd = next(c for c in cmds if "localizations" in c.argv and "--type" not in c.argv)
        self.assertIn("--whats-new", loc_cmd.argv)

    def test_cli_push_metadata_dry_run_json(self) -> None:
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            rc = prep.main(["--push-metadata", "--sync-version", "--dry-run", "--json"])
        self.assertEqual(rc, 0)
        parsed = json.loads(buf.getvalue())
        self.assertGreaterEqual(len(parsed), 9)

    def test_attach_build_plan_and_validation(self) -> None:
        cmds = prep.build_attach_build_plan(build_number="42", marketing_version="0.1.0")
        self.assertEqual(len(cmds), 2)
        self.assertIn("builds", cmds[0].argv)
        self.assertIn("wait", cmds[0].argv)
        self.assertIn("attach-build", cmds[1].argv)
        with self.assertRaises(prep.PrepError):
            prep.build_attach_build_plan(build_number="abc", marketing_version="0.1.0")

    def test_submit_plan_requires_build_selector(self) -> None:
        with self.assertRaisesRegex(prep.PrepError, "build selector"):
            prep.build_submit_plan()

        by_id = prep.build_submit_plan(build_id="build-123")
        self.assertIn("--build-id", by_id[0].argv)
        self.assertIn("build-123", by_id[0].argv)
        self.assertIn("--confirm", by_id[0].argv)

        by_num = prep.build_submit_plan(build_number="42")
        self.assertIn("--build-number", by_num[0].argv)
        self.assertIn("42", by_num[0].argv)

    def test_submit_refuses_without_confirm(self) -> None:
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            rc = prep.main(["--submit"])
        self.assertEqual(rc, 1)
        self.assertIn("--confirm", err.getvalue())

    def test_submit_refuses_offline_or_skip_url_check(self) -> None:
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            rc = prep.main(["--submit", "--confirm", "--offline"])
        self.assertEqual(rc, 1)
        self.assertIn("live preflight is mandatory", err.getvalue())

    def test_submit_uses_attached_valid_build_id_after_passing_preflight(self) -> None:
        seen_cmds: list[tuple[str, ...]] = []

        def fake_runner(argv: list[str] | tuple[str, ...]) -> subprocess.CompletedProcess[str]:
            cmd = tuple(argv)
            seen_cmds.append(cmd)
            if cmd[1] == "versions":
                return subprocess.CompletedProcess(
                    cmd, 0, stdout=json.dumps(make_valid_version_payload(build_id="build-999")), stderr=""
                )
            if cmd[1] == "review" and cmd[2] == "submissions-list":
                return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps({"data": []}), stderr="")
            if cmd[1] == "validate":
                return subprocess.CompletedProcess(
                    cmd, 0, stdout=json.dumps({"summary": {"blocking": 0}, "checks": []}), stderr=""
                )
            if cmd[1] == "review" and cmd[2] == "submit":
                return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps({"submitted": True}), stderr="")
            raise AssertionError(f"Unexpected command: {cmd}")

        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            rc = prep.main(
                ["--submit", "--confirm"],
                runner=fake_runner,
                url_checker=lambda _url: (True, "HTTP 200"),
            )
        self.assertEqual(rc, 0)
        submit_cmd = [c for c in seen_cmds if c[1:3] == ("review", "submit")]
        self.assertEqual(len(submit_cmd), 1)
        self.assertIn("--build-id", submit_cmd[0])
        self.assertIn("build-999", submit_cmd[0])

    def test_submit_fails_when_no_build_attached(self) -> None:
        def fake_runner(argv: list[str] | tuple[str, ...]) -> subprocess.CompletedProcess[str]:
            cmd = tuple(argv)
            if cmd[1] == "versions":
                return subprocess.CompletedProcess(
                    cmd, 0, stdout=json.dumps(make_valid_version_payload(build_id=None)), stderr=""
                )
            if cmd[1] == "review" and cmd[2] == "submissions-list":
                return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps({"data": []}), stderr="")
            if cmd[1] == "validate":
                return subprocess.CompletedProcess(
                    cmd, 0, stdout=json.dumps({"summary": {"blocking": 0}, "checks": []}), stderr=""
                )
            raise AssertionError(f"Should not execute submit when no build attached: {cmd}")

        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            rc = prep.main(
                ["--submit", "--confirm"],
                runner=fake_runner,
                url_checker=lambda _url: (True, "HTTP 200"),
            )
        self.assertEqual(rc, 1)
        self.assertIn("No build is attached", out.getvalue())

    def test_live_preflight_catches_version_release_type_open_submission_and_validate_errors(self) -> None:
        def fake_runner(argv: list[str] | tuple[str, ...]) -> subprocess.CompletedProcess[str]:
            if argv[1] == "versions":
                return subprocess.CompletedProcess(
                    argv,
                    0,
                    stdout=json.dumps(
                        make_valid_version_payload(
                            version_string="1.0",
                            release_type="AFTER_APPROVAL",
                            build_id=None,
                        )
                    ),
                    stderr="",
                )
            if argv[1] == "review" and argv[2] == "submissions-list":
                return subprocess.CompletedProcess(
                    argv,
                    0,
                    stdout=json.dumps(
                        {
                            "data": [
                                {"id": "sub-1", "attributes": {"state": "WAITING_FOR_REVIEW"}},
                                {"id": "sub-2", "attributes": {"state": "READY_FOR_REVIEW"}},
                            ]
                        }
                    ),
                    stderr="",
                )
            return subprocess.CompletedProcess(
                argv,
                1,
                stdout=json.dumps(
                    {
                        "checks": [
                            {"id": "age-rating", "field": "gambling", "severity": "error", "message": "Missing value"},
                            {"id": "age-rating", "field": "violence", "severity": "error", "message": "Missing value"},
                            {"id": "subtitle", "severity": "warning", "message": "Missing subtitle"},
                        ]
                    }
                ),
                stderr="",
            )

        res = prep.run_preflight(
            offline=False,
            skip_url_check=False,
            runner=fake_runner,
            url_checker=lambda _url: (True, "HTTP 200"),
        )
        self.assertFalse(res.ok)
        joined = "\n".join(res.blocking)
        self.assertIn("Version string mismatch", joined)
        self.assertIn("releaseType must be MANUAL", joined)
        self.assertIn("No build is attached", joined)
        self.assertIn("Open blocking review submission sub-1 in state WAITING_FOR_REVIEW", joined)
        self.assertNotIn("sub-2", joined)
        self.assertIn("gambling", joined)
        self.assertIn("violence", joined)
        self.assertEqual(len(res.warnings), 1)

    def test_live_preflight_fails_when_asc_validate_exits_nonzero_with_zero_parsed_checks(self) -> None:
        def fake_runner(argv: list[str] | tuple[str, ...]) -> subprocess.CompletedProcess[str]:
            if argv[1] == "versions":
                return subprocess.CompletedProcess(
                    argv, 0, stdout=json.dumps(make_valid_version_payload()), stderr=""
                )
            if argv[1] == "review" and argv[2] == "submissions-list":
                return subprocess.CompletedProcess(argv, 0, stdout=json.dumps({"data": []}), stderr="")
            return subprocess.CompletedProcess(
                argv,
                1,
                stdout=json.dumps({"summary": {"blocking": 2}, "checks": []}),
                stderr="",
            )

        res = prep.run_preflight(
            offline=False,
            skip_url_check=False,
            runner=fake_runner,
            url_checker=lambda _url: (True, "HTTP 200"),
        )
        self.assertFalse(res.ok)
        self.assertIn("summary reported 2 blocking issue(s)", "\n".join(res.blocking))

    def test_live_preflight_fails_when_asc_validate_exits_nonzero_with_empty_json_object(self) -> None:
        def fake_runner(argv: list[str] | tuple[str, ...]) -> subprocess.CompletedProcess[str]:
            if argv[1] == "versions":
                return subprocess.CompletedProcess(
                    argv, 0, stdout=json.dumps(make_valid_version_payload()), stderr=""
                )
            if argv[1] == "review" and argv[2] == "submissions-list":
                return subprocess.CompletedProcess(argv, 0, stdout=json.dumps({"data": []}), stderr="")
            return subprocess.CompletedProcess(argv, 1, stdout="{}", stderr="auth expired")

        res = prep.run_preflight(
            offline=False,
            skip_url_check=False,
            runner=fake_runner,
            url_checker=lambda _url: (True, "HTTP 200"),
        )
        self.assertFalse(res.ok)
        self.assertIn("exited 1 without parsed blocking checks", "\n".join(res.blocking))

    def test_extract_associated_errors_from_409_payload(self) -> None:
        payload = json.dumps(
            {
                "errors": [
                    {
                        "status": "409",
                        "code": "STATE_ERROR",
                        "meta": {
                            "associatedErrors": {
                                "/v1/appStoreVersions/123": [
                                    {"code": "ENTITY_ERROR", "detail": "data usages not published"}
                                ]
                            }
                        },
                    }
                ]
            }
        )
        extracted = prep.extract_associated_errors(payload)
        self.assertEqual(len(extracted), 1)
        self.assertIn("data usages not published", extracted[0])


if __name__ == "__main__":
    unittest.main()
