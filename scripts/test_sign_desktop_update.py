"""Exercise release manifest generation with a disposable Ed25519 key."""

import base64
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import sign_desktop_update as signer  # noqa: E402


class DesktopUpdateTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.names = [signer.WINDOWS_INSTALLER, signer.WINDOWS_ARCHIVE, signer.LINUX_ARCHIVE,
                      signer.LINUX_ARM_ARCHIVE, *signer.LINUX_APPIMAGES, signer.MACOS_ARCHIVE, signer.dmg_name("0.1.0", False)]
        for name in self.names:
            (self.root / name).write_bytes(name.encode())

    def test_signs_the_exact_version_and_all_supported_desktop_packages(self):
        payload = signer.manifest(self.root, "0.1.0")
        private = subprocess.check_output(["openssl", "genpkey", "-algorithm", "Ed25519"])
        public = subprocess.check_output(["openssl", "pkey", "-pubout", "-outform", "DER"], input=private)
        with self.assertRaisesRegex(ValueError, "public key"):
            signer.sign(payload, private, b"X" * 32, self.root)
        envelope = json.loads(signer.sign(payload, private, public[-32:], self.root))
        self.assertEqual(base64.b64decode(envelope["payload"]), payload)
        (self.root / "public.der").write_bytes(public)
        (self.root / "signature").write_bytes(base64.b64decode(envelope["signature"]))
        subprocess.run(["openssl", "pkeyutl", "-verify", "-rawin", "-pubin", "-keyform", "DER",
                        "-inkey", "public.der", "-in", "manifest.json", "-sigfile", "signature"],
                       cwd=self.root, capture_output=True, check=True)
        doc = json.loads(payload)
        self.assertEqual(doc["version"], "0.1.0")
        self.assertEqual(doc["app"], "jp.lipphardt.suzaku")
        self.assertEqual(sorted(doc["packages"]), sorted(self.names))
        for name in self.names:
            self.assertEqual(doc["packages"][name], {
                "size": len(name), "sha256": hashlib.sha256(name.encode()).hexdigest(),
            })

    def test_refuses_missing_ambiguous_or_invalid_releases(self):
        for version in ("v0.1.0", "0.1.0-rc1", "1/2/3", "1.2", "01.2.3"):
            with self.assertRaisesRegex(ValueError, "version"):
                signer.manifest(self.root, version)
        extra = self.root / signer.dmg_name("0.1.0", True)
        extra.write_bytes(b"also present")
        with self.assertRaisesRegex(ValueError, "exactly one"):
            signer.manifest(self.root, "0.1.0")
        extra.unlink()
        (self.root / signer.WINDOWS_INSTALLER).unlink()
        with self.assertRaisesRegex(ValueError, "Invalid desktop package"):
            signer.manifest(self.root, "0.1.0")
