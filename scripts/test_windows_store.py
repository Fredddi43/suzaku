"""Offline tests for the Microsoft Store package and release path."""

from io import BytesIO
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
from xml.etree import ElementTree
from zipfile import ZipFile

from scripts.windows.store import build, submit


class StoreTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.path = Path(folder.name) / "Suzaku-0.1.3-x64.msix"
        with ZipFile(self.path, "w") as package:
            package.writestr("AppxManifest.xml", build.manifest("0.1.3"))
            for program in build.PROGRAMS:
                package.writestr(program, b"program")
        self.app = {"packageIdentityName": build.NAME, "lastPublishedApplicationSubmission": {"id": "1"}}
        self.live = {"applicationPackages": [
            {"fileStatus": "Uploaded", "version": "1.1.20.0", "architecture": "X64"},
            {"fileStatus": "Uploaded", "version": "1.1.20.0", "architecture": "ARM64"},
        ]}
        self.upload = "https://unit.blob.core.windows.net/ingestion/package"
        self.draft = {
            "id": "2", "status": "PendingCommit", "fileUploadUrl": self.upload,
            "listings": {"en-us": {"title": "Suzaku"}}, "pricing": {"priceId": "Unknown"},
            **self.live,
        }

    def test_identity_and_channel(self):
        submit.validate(self.path, "0.1.3")
        with self.assertRaises(ValueError):
            submit.validate(self.path, "0.1.4")
        manifest = ElementTree.fromstring(build.manifest("0.1.2"))
        identity = manifest.find("{*}Identity")
        self.assertEqual(identity.get("Version"), "1.1.20.0")
        self.assertEqual(identity.get("ProcessorArchitecture"), "x64")
        self.assertEqual(manifest.find(".//{*}Application").get("Executable"), "suzaku.exe")
        self.assertEqual(manifest.find(".//{*}StartupTask").get("Enabled"), "false")
        self.assertEqual(manifest.find(".//{*}Protocol").get("Name"), "suzaku")
        self.assertEqual([x.get("Name") for x in manifest.find("{*}Capabilities")], ["runFullTrust"])
        self.assertEqual(build.package_version("1.0.0"), "2.0.0.0")
        for bad in ("1.2.3-beta", "0.0.6554", "65535.0.0", "1.2", "a.b.c"):
            with self.assertRaises(ValueError):
                build.package_version(bad)

    def test_app_execution_aliases_and_start_menu_visibility(self):
        uap = "http://schemas.microsoft.com/appx/manifest/uap/windows10"
        uap5 = "http://schemas.microsoft.com/appx/manifest/uap/windows10/5"
        desktop4 = "http://schemas.microsoft.com/appx/manifest/desktop/windows10/4"
        manifest = ElementTree.fromstring(build.manifest("0.1.3"))
        apps = manifest.findall(".//{*}Application")
        self.assertEqual([a.get("Executable") for a in apps], list(build.PROGRAMS))

        visible = []
        aliases = {}
        for app in apps:
            exe = app.get("Executable")
            visual = app.find(f"{{{uap}}}VisualElements")
            self.assertIsNotNone(visual)
            if visual.get("AppListEntry") != "none":
                visible.append(exe)
            alias_exts = [
                ext
                for ext in app.findall(f".//{{{uap5}}}Extension")
                if ext.get("Category") == "windows.appExecutionAlias"
            ]
            # Windows 11 24H2+ rejects more than one windows.appExecutionAlias per Application.
            self.assertLessEqual(len(alias_exts), 1, exe)
            for ext in alias_exts:
                self.assertEqual(ext.get("Executable"), exe)
                self.assertEqual(ext.get("EntryPoint"), "Windows.FullTrustApplication")
                self.assertEqual(app.get(f"{{{desktop4}}}SupportsMultipleInstances"), "true")
                container = ext.find(f"{{{uap5}}}AppExecutionAlias")
                self.assertIsNotNone(container)
                subsystem = container.get(f"{{{desktop4}}}Subsystem")
                for entry in container.findall(f"{{{uap5}}}ExecutionAlias"):
                    aliases[entry.get("Alias")] = (exe, subsystem)

        self.assertEqual(visible, ["suzaku.exe"])
        self.assertEqual(
            aliases,
            {
                "suzakud.exe": ("suzakud.exe", "windows"),
                "suzaku-cli.exe": ("suzaku-cli.exe", "console"),
            },
        )

    @patch.object(submit, "request")
    def test_update_replaces_only_x64_and_commits_after_upload(self, http):
        http.side_effect = [self.app, self.live, self.draft, {}, {}, {}, {"status": "Certification"}]
        self.assertEqual(submit.submit(self.path, "0.1.3", "test"), "Certification")
        calls = [c.args for c in http.call_args_list]
        self.assertEqual([c[0] for c in calls], ["GET", "GET", "POST", "PUT", "PUT", "POST", "GET"])
        draft = json.loads(calls[3][2])
        self.assertEqual(draft["pricing"], self.draft["pricing"])
        self.assertEqual(draft["listings"], self.draft["listings"])
        self.assertEqual([p["fileStatus"] for p in draft["applicationPackages"]],
                         ["PendingDelete", "Uploaded", "PendingUpload"])
        self.assertEqual(calls[4][1], self.upload)
        self.assertNotIn("Authorization", calls[4][3])
        with ZipFile(BytesIO(calls[4][2])) as z:
            self.assertEqual(z.namelist(), [self.path.name])
            self.assertEqual(z.read(self.path.name), self.path.read_bytes())
        self.assertTrue(calls[5][1].endswith("/2/commit"))

    @patch.object(submit, "request")
    def test_no_overwrite_or_duplicate(self, http):
        http.side_effect = [self.app, self.live]
        self.assertEqual(submit.submit(self.path, "0.1.2", "test"), "Already published")
        self.app["pendingApplicationSubmission"] = {"id": "2"}
        http.side_effect = [self.app, self.draft]
        with self.assertRaisesRegex(RuntimeError, "pending"):
            submit.submit(self.path, "0.1.3", "test")
        self.draft["status"] = "Certification"
        http.side_effect = [self.app, self.draft]
        self.assertEqual(submit.submit(self.path, "0.1.2", "test"), "Already submitted")
        self.assertTrue(all(c.args[0] == "GET" for c in http.call_args_list))

    @patch.object(submit, "request")
    def test_rejected_commit_fails_job(self, http):
        http.side_effect = [self.app, self.live, self.draft, {}, {}, {}, {"status": "CommitFailed"}]
        with self.assertRaisesRegex(RuntimeError, "did not accept"):
            submit.submit(self.path, "0.1.3", "test")

    @patch.object(submit, "request")
    def test_dry_runs_and_hotfixes_do_not_contact_store(self, http):
        with patch.dict(os.environ, GITHUB_EVENT_NAME="workflow_dispatch", GITHUB_REF="refs/tags/v0.1.3"):
            with self.assertRaises(ValueError):
                submit.main("0.1.3")
        with patch.dict(os.environ, GITHUB_EVENT_NAME="push", GITHUB_REF="refs/tags/v0.1.2"):
            submit.main("0.1.2")
        http.assert_not_called()
        workflow = (build.ROOT / ".github/workflows/release.yml").read_text()
        package, publish = workflow.split("  build-microsoft-store:")[1].split("  submit-microsoft-store:")
        self.assertNotIn("id-token: write", package)
        self.assertIn('SUZAKU_OFFICIAL_DESKTOP_BUILD: "0"', package)
        for required in ("needs.publish-release.result == 'success'", "github.event_name == 'push'",
                         "startsWith(github.ref, 'refs/tags/v')", "environment: microsoft-store", "id-token: write"):
            self.assertIn(required, publish)
