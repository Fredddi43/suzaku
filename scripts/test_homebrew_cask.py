import hashlib
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import homebrew_cask as brew  # noqa: E402


class CaskTest(unittest.TestCase):
    def test_both_dmg_names_pin_the_exact_release_and_describe_the_native_app(self):
        with tempfile.TemporaryDirectory() as tmp:
            for suffix in ("", "-unnotarized"):
                image = Path(tmp) / f"Suzaku-0.1.0-macos-arm64{suffix}.dmg"
                image.write_bytes(b"release")
                cask = brew.cask(image, "0.1.0")
                self.assertIn('version "0.1.0"', cask)
                self.assertIn(hashlib.sha256(b"release").hexdigest(), cask)
                self.assertIn("/download/v0.1.0/" + image.name, cask.replace("#{version}", "0.1.0"))
                self.assertIn("depends_on arch: :arm64", cask)
                self.assertIn('app "Suzaku.app"', cask)
                self.assertNotIn(":no_check", cask)
                self.assertIn("auto_updates true", cask)
                self.assertNotIn("zap", cask)

    def test_rejects_missing_mismatched_and_prerelease_packages(self):
        with tempfile.TemporaryDirectory() as tmp:
            image = Path(tmp) / "Suzaku-0.1.0-macos-arm64.dmg"
            with self.assertRaises(ValueError):
                brew.cask(image, "0.1.0")
            image.write_bytes(b"release")
            for version in ["0.1.1", "0.1.0-beta", "0.1.0/.."]:
                with self.assertRaises(ValueError):
                    brew.cask(image, version)
