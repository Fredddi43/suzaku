#!/usr/bin/env python3
"""Unit tests for scripts/ci_rust_scope.py."""

from __future__ import annotations

import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ci_rust_scope as scope  # noqa: E402


def make_synthetic_metadata() -> dict[str, object]:
    """Synthetic workspace mirroring Phoenix's crate topology."""
    ws = "/repo"
    crates = {
        "phoenix-core": [],
        "phoenix-protocol": ["phoenix-core"],
        "phoenix-db": ["phoenix-core"],
        "phoenix-index": ["phoenix-core"],
        "phoenix-remote": ["phoenix-core", "phoenix-protocol"],
        "phoenixd": ["phoenix-core", "phoenix-db", "phoenix-index", "phoenix-protocol", "phoenix-remote"],
        "phoenix-cli": ["phoenix-core", "phoenix-db", "phoenix-index", "phoenix-protocol", "phoenix-remote"],
        "phoenix-wasm": [],
        "phoenix-proc": [],
        # Includes phoenixd as a dev-dependency (just like real phoenix-desktop).
        "phoenix-desktop": [
            "phoenix-core",
            "phoenix-db",
            "phoenix-protocol",
            "phoenix-wasm",
            "phoenix-proc",
            "phoenixd",
        ],
    }
    packages = []
    members = []
    for name, deps in crates.items():
        pkg_id = f"path+file://{ws}/crates/{name}#{name}@0.1.0"
        members.append(pkg_id)
        packages.append(
            {
                "id": pkg_id,
                "name": name,
                "manifest_path": f"{ws}/crates/{name}/Cargo.toml",
                "dependencies": [{"name": dep} for dep in deps],
            }
        )
    return {
        "workspace_root": ws,
        "workspace_members": members,
        "packages": packages,
    }


class CiRustScopeTests(unittest.TestCase):
    def setUp(self) -> None:
        self.meta = make_synthetic_metadata()

    def test_empty_diff_skips_rust(self) -> None:
        res = scope.compute_rust_scope([], self.meta)
        self.assertEqual(res.mode, "none")
        self.assertFalse(res.run_rust)
        self.assertEqual(res.packages, ())
        self.assertEqual(res.cargo_args, "")

    def test_non_rust_only_diff_skips_rust(self) -> None:
        res = scope.compute_rust_scope(
            ["README.md", "mobile/src/App.tsx", "docs/perf.md"],
            self.meta,
        )
        self.assertEqual(res.mode, "none")
        self.assertFalse(res.run_rust)

    def test_leaf_crate_scopes_to_only_itself(self) -> None:
        res = scope.compute_rust_scope(
            ["crates/phoenix-cli/src/main.rs"],
            self.meta,
        )
        self.assertEqual(res.mode, "scoped")
        self.assertTrue(res.run_rust)
        self.assertEqual(res.direct, ("phoenix-cli",))
        self.assertEqual(res.packages, ("phoenix-cli",))
        self.assertEqual(res.cargo_args, "-p phoenix-cli")

    def test_desktop_leaf_crate_scopes_to_only_desktop(self) -> None:
        res = scope.compute_rust_scope(
            ["crates/phoenix-desktop/src/viewer.rs", "mobile/src/App.tsx"],
            self.meta,
        )
        self.assertEqual(res.mode, "scoped")
        self.assertEqual(res.packages, ("phoenix-desktop",))
        self.assertEqual(res.cargo_args, "-p phoenix-desktop")

    def test_shared_core_crate_includes_all_transitive_reverse_deps(self) -> None:
        # phoenix-index -> phoenix-cli, phoenixd -> phoenix-desktop (via phoenixd dev-dep)
        res = scope.compute_rust_scope(
            ["crates/phoenix-index/src/lib.rs"],
            self.meta,
        )
        self.assertEqual(res.mode, "scoped")
        self.assertEqual(res.direct, ("phoenix-index",))
        self.assertEqual(
            res.packages,
            ("phoenix-cli", "phoenix-desktop", "phoenix-index", "phoenixd"),
        )
        self.assertEqual(
            res.cargo_args,
            "-p phoenix-cli -p phoenix-desktop -p phoenix-index -p phoenixd",
        )

    def test_core_crate_excludes_unrelated_independent_crates(self) -> None:
        # phoenix-wasm and phoenix-proc do not depend on phoenix-core
        res = scope.compute_rust_scope(
            ["crates/phoenix-core/src/lib.rs"],
            self.meta,
        )
        self.assertEqual(res.mode, "scoped")
        self.assertNotIn("phoenix-wasm", res.packages)
        self.assertNotIn("phoenix-proc", res.packages)
        self.assertIn("phoenix-desktop", res.packages)
        self.assertIn("phoenixd", res.packages)
        self.assertIn("phoenix-remote", res.packages)

    def test_all_crates_affected_collapses_to_workspace_mode(self) -> None:
        res = scope.compute_rust_scope(
            [
                "crates/phoenix-core/src/lib.rs",
                "crates/phoenix-wasm/src/lib.rs",
                "crates/phoenix-proc/src/lib.rs",
            ],
            self.meta,
        )
        self.assertEqual(res.mode, "workspace")
        self.assertEqual(res.cargo_args, "--workspace")

    def test_root_cargo_toml_and_workspace_files_force_full_fallback(self) -> None:
        for path in [
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            "rust-toolchain",
            ".cargo/config.toml",
            "clippy.toml",
            ".clippy.toml",
            "rustfmt.toml",
            ".github/workflows/ci.yml",
            "scripts/ci_rust_scope.py",
            "scripts/test_ci_rust_scope.py",
            ".config/nextest.toml",
            "scripts/ci_ensure_nextest.sh",
            "src/lib.rs",
            "extra_helper.rs",
        ]:
            with self.subTest(path=path):
                res = scope.compute_rust_scope(
                    ["crates/phoenix-cli/src/main.rs", path],
                    self.meta,
                )
                self.assertEqual(res.mode, "workspace")
                self.assertEqual(res.cargo_args, "--workspace")

    def test_deleted_file_inside_existing_crate_maps_by_path_prefix(self) -> None:
        # File does not exist on disk; matching must be purely path-based.
        res = scope.compute_rust_scope(
            ["crates/phoenix-wasm/src/deleted_module_that_does_not_exist.rs"],
            self.meta,
        )
        self.assertEqual(res.mode, "scoped")
        self.assertEqual(res.packages, ("phoenix-desktop", "phoenix-wasm"))

    def test_deleted_crate_directory_forces_full_fallback(self) -> None:
        res = scope.compute_rust_scope(
            ["crates/phoenix-removed/src/lib.rs"],
            self.meta,
        )
        self.assertEqual(res.mode, "workspace")
        self.assertEqual(res.cargo_args, "--workspace")

    def test_shared_windows_resources_include_all_three_binaries(self) -> None:
        for extension in ("ico", "rc"):
            with self.subTest(extension=extension):
                res = scope.compute_rust_scope([f"crates/phoenix-desktop/assets/suzaku.{extension}"], self.meta)
                self.assertEqual(res.mode, "scoped")
                self.assertEqual(res.packages, ("phoenix-cli", "phoenix-desktop", "phoenixd"))

    def test_github_output_format_and_cli(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            meta_file = Path(tmp) / "meta.json"
            files_file = Path(tmp) / "files.txt"
            meta_file.write_text(json.dumps(self.meta), encoding="utf-8")
            files_file.write_text("crates/phoenix-cli/src/main.rs\n", encoding="utf-8")

            from io import StringIO
            from contextlib import redirect_stdout

            buf = StringIO()
            with redirect_stdout(buf):
                rc = scope.main(
                    [
                        "--metadata-file",
                        str(meta_file),
                        "--files-file",
                        str(files_file),
                        "--format",
                        "github-output",
                    ]
                )
            self.assertEqual(rc, 0)
            lines = dict(line.split("=", 1) for line in buf.getvalue().strip().splitlines())
            self.assertEqual(lines["run_rust"], "true")
            self.assertEqual(lines["rust_scope_mode"], "scoped")
            self.assertEqual(lines["rust_packages"], "phoenix-cli")
            self.assertEqual(lines["rust_cargo_args"], "-p phoenix-cli")

    def test_real_workspace_metadata_smoke(self) -> None:
        repo_root = Path(__file__).resolve().parent.parent
        meta = scope.load_cargo_metadata(repo_root)
        res = scope.compute_rust_scope(["crates/phoenix-cli/src/main.rs"], meta)
        self.assertEqual(res.mode, "scoped")
        self.assertEqual(res.packages, ("phoenix-cli",))


if __name__ == "__main__":
    unittest.main()
