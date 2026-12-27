"""Checks for the optional local Linux sandbox and the nextest bootstrap script."""

from pathlib import Path
import hashlib
import os
import re
import shutil
import socket
import subprocess
import tarfile
import tempfile
import time
import unittest
import zipfile


WRAPPER = Path(__file__).with_name("ci_sandbox.sh").resolve()
REPO_ROOT = Path(__file__).resolve().parents[1]
REQUIRE_SANDBOX = os.environ.get("CI_REQUIRE_SANDBOX") == "1"


class NextestTests(unittest.TestCase):
    def test_ensure_nextest_verifies_sha256_and_isolates_pr_tools(self):
        script = REPO_ROOT / "scripts/ci_ensure_nextest.sh"
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            stub_bin = home / "stub-bin"
            stub_bin.mkdir()
            curl_log = home / "curl.log"
            curl_stub = stub_bin / "curl"
            curl_stub.write_text(
                f"#!/bin/sh\necho \"$@\" >> '{curl_log}'\nexit 42\n"
            )
            curl_stub.chmod(0o755)
            path_env = f"{stub_bin}:/usr/bin:/bin"

            for trust, expected_root in [
                ("pr", home / ".cache/phoenix-ci-pr/tools/nextest-0.9.154"),
                ("trusted", home / ".cache/phoenix-ci/tools/nextest-0.9.154"),
            ]:
                curl_log.unlink(missing_ok=True)
                expected_root.mkdir(parents=True, exist_ok=True)
                tampered = expected_root / "cargo-nextest"
                tampered.write_text("#!/bin/sh\necho tampered\n")
                tampered.chmod(0o755)
                res = subprocess.run(
                    ["bash", str(script)],
                    env={"HOME": str(home), "PATH": path_env, "CI_TRUST": trust},
                    text=True,
                    capture_output=True,
                    timeout=10,
                )
                self.assertEqual(
                    res.returncode,
                    42,
                    f"tampered binary under CI_TRUST={trust} must fail sha256 check and re-fetch: {res.stdout}{res.stderr}",
                )
                self.assertNotIn(str(expected_root), res.stdout)
                logged = curl_log.read_text()
                self.assertRegex(
                    logged,
                    r"-o\s+" + re.escape(str(expected_root)) + r"/\.install\.[^/\s]+/nextest\.tar\.gz",
                    f"CI_TRUST={trust} must download into {expected_root}, got: {logged}",
                )

            # A symlink in place of the cached binary is also rejected.
            symlink_dir = home / ".cache/phoenix-ci-pr/tools/nextest-0.9.154"
            bin_path = symlink_dir / "cargo-nextest"
            bin_path.unlink()
            bin_path.symlink_to("/bin/true")
            curl_log.unlink(missing_ok=True)
            res = subprocess.run(
                ["bash", str(script)],
                env={"HOME": str(home), "PATH": path_env, "CI_TRUST": "pr"},
                text=True,
                capture_output=True,
                timeout=10,
            )
            self.assertEqual(res.returncode, 42, res.stdout + res.stderr)
            self.assertIn(f"-o {symlink_dir}/.install.", curl_log.read_text())

            # Build a synthetic verified tarball + patched copy of ci_ensure_nextest.sh so we can
            # test symlinked parent dirs (even with a valid sha256 binary) and non-regular `$bin`
            # recovery (directory and symlink-to-directory) completely offline.
            fixture_src = home / "fixture-src"
            fixture_src.mkdir()
            fixture_bin = fixture_src / "cargo-nextest"
            fixture_bin.write_text("#!/bin/sh\necho verified-nextest\n")
            fixture_bin.chmod(0o755)
            fixture_tar = home / "fixture-nextest.tar.gz"
            with tarfile.open(fixture_tar, "w:gz") as tf:
                tf.add(fixture_bin, arcname="cargo-nextest")
            bin_sha = hashlib.sha256(fixture_bin.read_bytes()).hexdigest()
            tar_sha = hashlib.sha256(fixture_tar.read_bytes()).hexdigest()

            patched_script = home / "ci_ensure_nextest_test.sh"
            patched_src = re.sub(
                r"(?m)^(\s*tar_sha256)=[0-9a-f]{64}$",
                rf"\1={tar_sha}",
                script.read_text(),
            )
            patched_src = re.sub(
                r"(?m)^(\s*bin_sha256)=[0-9a-f]{64}$",
                rf"\1={bin_sha}",
                patched_src,
            )
            patched_script.write_text(patched_src)
            patched_script.chmod(0o755)

            serve_stub_bin = home / "serve-stub-bin"
            serve_stub_bin.mkdir()
            serve_curl = serve_stub_bin / "curl"
            serve_curl.write_text(
                f"""#!/bin/sh
set -eu
out=""
while [ $# -gt 0 ]; do
  if [ "$1" = "-o" ]; then
    out="$2"
    shift 2
  else
    shift
  fi
done
cp '{fixture_tar}' "$out"
"""
            )
            serve_curl.chmod(0o755)
            serve_path_env = f"{serve_stub_bin}:/usr/bin:/bin"

            # 1) Symlinked parent `$dir` containing a valid-sha256 binary + rogue tool must be
            # rejected unconditionally BEFORE verify_bin returns a cache hit.
            symlink_home = home / "symlink-parent-home"
            symlink_home.mkdir()
            rogue_dir = home / "rogue-tools"
            rogue_dir.mkdir()
            shutil.copy2(fixture_bin, rogue_dir / "cargo-nextest")
            (rogue_dir / "cargo").write_text("#!/bin/sh\necho hijacked\n")
            (rogue_dir / "cargo").chmod(0o755)
            tools_parent = symlink_home / ".cache/phoenix-ci-pr/tools"
            tools_parent.mkdir(parents=True)
            linked_dir = tools_parent / "nextest-0.9.154"
            linked_dir.symlink_to(rogue_dir)
            res = subprocess.run(
                ["bash", str(patched_script)],
                env={"HOME": str(symlink_home), "PATH": serve_path_env, "CI_TRUST": "pr"},
                text=True,
                capture_output=True,
                timeout=10,
            )
            self.assertNotEqual(res.returncode, 0, "symlinked $dir must be rejected even on sha256 hit")
            self.assertIn("refusing symlinked cache path", res.stderr)
            self.assertEqual(res.stdout.strip(), "")

            # 2) Real directory at `$bin` must be cleared and replaced cleanly with the verified binary.
            recover_home = home / "recover-home"
            recover_dir = recover_home / ".cache/phoenix-ci-pr/tools/nextest-0.9.154"
            dir_at_bin = recover_dir / "cargo-nextest"
            dir_at_bin.mkdir(parents=True)
            (dir_at_bin / "stale").write_text("blocker")
            res = subprocess.run(
                ["bash", str(patched_script)],
                env={"HOME": str(recover_home), "PATH": serve_path_env, "CI_TRUST": "pr"},
                text=True,
                capture_output=True,
                timeout=10,
            )
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertEqual(res.stdout.strip(), str(recover_dir))
            self.assertTrue(dir_at_bin.is_file() and not dir_at_bin.is_symlink())
            self.assertEqual(dir_at_bin.read_bytes(), fixture_bin.read_bytes())

            # 3) Symlink-to-directory at `$bin` must be unlinked (without deleting the target dir)
            # and replaced cleanly with the verified binary.
            target_dir = home / "unrelated-target-dir"
            target_dir.mkdir()
            sentinel = target_dir / "keep"
            sentinel.write_text("intact")
            dir_at_bin.unlink()
            dir_at_bin.symlink_to(target_dir)
            res = subprocess.run(
                ["bash", str(patched_script)],
                env={"HOME": str(recover_home), "PATH": serve_path_env, "CI_TRUST": "pr"},
                text=True,
                capture_output=True,
                timeout=10,
            )
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertEqual(res.stdout.strip(), str(recover_dir))
            self.assertTrue(dir_at_bin.is_file() and not dir_at_bin.is_symlink())
            self.assertEqual(dir_at_bin.read_bytes(), fixture_bin.read_bytes())
            self.assertEqual(sentinel.read_text(), "intact")

    def test_ensure_nextest_supports_windows_zip_and_portable_sha256(self):
        script = REPO_ROOT / "scripts/ci_ensure_nextest.sh"
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            fixture_src = home / "fixture-src"
            fixture_src.mkdir()
            fixture_bin = fixture_src / "cargo-nextest.exe"
            fixture_bin.write_bytes(b"MZ\x90\x00\x03\x00\r\nverified-windows-nextest\r\n")
            fixture_bin.chmod(0o755)
            fixture_zip = home / "fixture-nextest.zip"
            with zipfile.ZipFile(fixture_zip, "w", compression=zipfile.ZIP_DEFLATED) as zf:
                zf.write(fixture_bin, arcname="cargo-nextest.exe")
            bin_sha = hashlib.sha256(fixture_bin.read_bytes()).hexdigest()
            zip_sha = hashlib.sha256(fixture_zip.read_bytes()).hexdigest()

            patched_script = home / "ci_ensure_nextest_win.sh"
            patched_src = re.sub(
                r"(?m)^(\s*tar_sha256)=[0-9a-f]{64}$",
                rf"\1={zip_sha}",
                script.read_text(),
            )
            patched_src = re.sub(
                r"(?m)^(\s*bin_sha256)=[0-9a-f]{64}$",
                rf"\1={bin_sha}",
                patched_src,
            )
            patched_script.write_text(patched_src)
            patched_script.chmod(0o755)

            stub_bin = home / "stub-bin"
            stub_bin.mkdir()
            uname_stub = stub_bin / "uname"
            uname_stub.write_text(
                """#!/bin/sh
case "${1:-}" in
  -s) echo MINGW64_NT-10.0-20348 ;;
  -m) echo x86_64 ;;
  -sm) echo "MINGW64_NT-10.0-20348 x86_64" ;;
  *) echo MINGW64_NT-10.0-20348 ;;
esac
"""
            )
            uname_stub.chmod(0o755)

            curl_log = home / "curl.log"
            curl_stub = stub_bin / "curl"
            curl_stub.write_text(
                f"""#!/bin/sh
set -eu
echo "$@" >> '{curl_log}'
out=""
while [ $# -gt 0 ]; do
  if [ "$1" = "-o" ]; then
    out="$2"
    shift 2
  else
    shift
  fi
done
cp '{fixture_zip}' "$out"
"""
            )
            curl_stub.chmod(0o755)

            win_home = home / "win-home"
            win_home.mkdir()
            expected_dir = win_home / ".cache/phoenix-ci-pr/tools/nextest-0.9.154"
            expected_bin = expected_dir / "cargo-nextest.exe"
            path_env = f"{stub_bin}:/usr/bin:/bin"

            res = subprocess.run(
                ["bash", str(patched_script)],
                env={"HOME": str(win_home), "PATH": path_env, "CI_TRUST": "pr"},
                text=True,
                capture_output=True,
                timeout=10,
            )
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertEqual(res.stdout.strip(), str(expected_dir))
            self.assertTrue(expected_bin.is_file() and not expected_bin.is_symlink())
            self.assertEqual(expected_bin.read_bytes(), fixture_bin.read_bytes())
            logged = curl_log.read_text()
            self.assertIn("cargo-nextest-0.9.154-x86_64-pc-windows-msvc.zip", logged)
            self.assertRegex(
                logged,
                r"-o\s+" + re.escape(str(expected_dir)) + r"/\.install\.[^/\s]+/nextest\.zip",
            )

            # Second invocation hits the verified cache without calling curl.
            curl_log.unlink()
            res = subprocess.run(
                ["bash", str(patched_script)],
                env={"HOME": str(win_home), "PATH": path_env, "CI_TRUST": "pr"},
                text=True,
                capture_output=True,
                timeout=10,
            )
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertEqual(res.stdout.strip(), str(expected_dir))
            self.assertFalse(curl_log.exists(), "verified cache hit must not invoke curl")

            # Fallback to shasum when sha256sum is unavailable on PATH.
            shasum_path = shutil.which("shasum")
            bash_path = shutil.which("bash")
            if shasum_path and bash_path:
                no_sha256sum_bin = home / "no-sha256sum-bin"
                no_sha256sum_bin.mkdir()
                for tool in ("uname", "curl"):
                    (no_sha256sum_bin / tool).symlink_to(stub_bin / tool)
                for tool in ("cp", "dirname", "mkdir", "mktemp", "rm", "python3", "chmod", "mv", "shasum"):
                    resolved = shutil.which(tool)
                    if resolved:
                        (no_sha256sum_bin / tool).symlink_to(resolved)
                fallback_home = home / "fallback-home"
                fallback_home.mkdir()
                res = subprocess.run(
                    [bash_path, str(patched_script)],
                    env={
                        "HOME": str(fallback_home),
                        "PATH": str(no_sha256sum_bin),
                        "CI_TRUST": "pr",
                    },
                    text=True,
                    capture_output=True,
                    timeout=10,
                )
                self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
                fallback_bin = (
                    fallback_home / ".cache/phoenix-ci-pr/tools/nextest-0.9.154/cargo-nextest.exe"
                )
                self.assertEqual(fallback_bin.read_bytes(), fixture_bin.read_bytes())


@unittest.skipUnless(shutil.which("bwrap") or REQUIRE_SANDBOX, "requires Linux with bubblewrap")
class SandboxTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not shutil.which("bwrap"):
            raise AssertionError("bubblewrap is missing on the CI runner")
        if REQUIRE_SANDBOX and not shutil.which("pasta"):
            raise AssertionError("pasta (passt) is missing on the CI runner")

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name)
        self.workspace = self.home / "checkout"
        self.workspace.mkdir()
        self.pr = self.home / ".cache/phoenix-ci-linux-pr"
        self.trusted = self.home / ".cache/phoenix-ci-linux-trusted"
        self.script = self.home / "ci_sandbox.sh"
        source = WRAPPER.read_text()
        budget = "budget=$((20 * 1024 * 1024 * 1024))"
        self.assertIn(budget, source)
        self.script.write_text(source.replace(budget, "budget=65536"))
        self.script.chmod(0o755)
        self.env = {
            "HOME": str(self.home),
            "GITHUB_WORKSPACE": str(self.workspace),
            "CI_SANDBOX_CACHE": str(self.pr),
            "PATH": "/usr/bin:/bin",
            "CARGO_INCREMENTAL": "1",
            "UNRELATED_SECRET": "fixture",
        }

    def invoke(self, *args, ok=True):
        result = subprocess.run(
            [self.script, *args],
            env=self.env,
            cwd=self.workspace,
            text=True,
            capture_output=True,
            timeout=20,
        )
        self.assertEqual(result.returncode == 0, ok, result.stdout + result.stderr)
        return result.stdout

    def test_both_roots_reset_only_the_oversized_one(self):
        sentinel = self.workspace / "keep"
        sentinel.write_text("live")
        for root, other in [(self.pr, self.trusted), (self.trusted, self.pr)]:
            self.env["CI_SANDBOX_CACHE"] = str(root)
            root.mkdir(parents=True, exist_ok=True)
            other.mkdir(exist_ok=True)
            (other / "keep").touch()
            entry = root / ".hidden"
            entry.touch()
            self.invoke("--maintain-cache")
            self.assertTrue(entry.exists())
            inode = root.stat().st_ino
            (root / "target-clippy").mkdir()
            (root / "target-clippy/link").symlink_to(self.workspace)
            (root / "link").symlink_to(other)
            entry.write_bytes(b"x" * 131072)
            self.invoke("--maintain-cache")
            self.assertEqual(root.stat().st_ino, inode)
            expected = [".created-at"] if root == self.pr else []
            self.assertEqual([p.name for p in root.iterdir()], expected)
            self.assertEqual(sentinel.read_text(), "live")
            self.assertTrue((other / "keep").exists())

    def test_pr_cache_auto_resets_when_expired_and_supports_explicit_reset(self):
        self.pr.mkdir(parents=True)
        (self.pr / "stale-artifact").write_text("old")
        (self.pr / ".created-at").write_text(f"{int(time.time()) - 8 * 86400}\n")
        out = self.invoke("--check-cache")
        self.assertIn("auto-resetting", out)
        self.assertFalse((self.pr / "stale-artifact").exists())
        self.assertTrue((self.pr / ".created-at").is_file())

        (self.pr / "fresh-artifact").write_text("new")
        out = self.invoke("--reset-cache")
        self.assertIn("Explicit reset", out)
        self.assertFalse((self.pr / "fresh-artifact").exists())
        self.assertTrue((self.pr / ".created-at").is_file())

    def test_refuses_unrelated_or_symlinked_roots_and_workspace_overlap(self):
        for bad in [self.home, self.workspace, self.home / ".cache/phoenix-ci"]:
            self.env["CI_SANDBOX_CACHE"] = str(bad)
            self.invoke("--maintain-cache", ok=False)
        self.env["CI_SANDBOX_CACHE"] = str(self.pr)
        self.pr.parent.symlink_to(self.workspace)
        self.invoke("--maintain-cache", ok=False)
        self.pr.parent.unlink()
        self.pr.parent.mkdir()
        self.pr.symlink_to(self.workspace)
        self.invoke("--maintain-cache", ok=False)
        self.pr.unlink()
        self.pr.mkdir()
        self.env["GITHUB_WORKSPACE"] = str(self.pr)
        self.invoke("--maintain-cache", ok=False)

    def test_unreadable_or_read_only_dirs_never_wedge_maintenance(self):
        self.pr.mkdir(parents=True)
        locked = self.pr / "locked"
        (locked / "inner").mkdir(parents=True)
        (locked / "inner/file").write_bytes(b"x" * 4096)
        read_only = self.pr / "read-only"
        read_only.mkdir()
        (read_only / "file").touch()
        try:
            read_only.chmod(0o555)
            (locked / "inner").chmod(0)
            locked.chmod(0)
            self.invoke("--maintain-cache")
            self.assertTrue((locked / "inner/file").exists())
            (read_only / "file").chmod(0o644)
            read_only.chmod(0o555)
            (locked / "inner").chmod(0)
            locked.chmod(0)
            (self.pr / "large").write_bytes(b"x" * 131072)
            self.invoke("--maintain-cache")
            self.assertEqual([p.name for p in self.pr.iterdir()], [".created-at"])
        finally:
            for path in (locked, locked / "inner", read_only):
                if path.exists():
                    path.chmod(0o700)

    def test_rejects_symlink_in_place_of_a_build_directory(self):
        self.pr.mkdir(parents=True)
        (self.pr / "gradle").symlink_to(self.workspace)
        self.invoke("--", "true", ok=False)

    def test_check_never_measures_or_trims_a_well_formed_root(self):
        self.invoke("--", "true")
        large = self.pr / "target-clippy/large"
        large.write_bytes(b"x" * 131072)
        out = self.invoke("--check-cache")
        self.assertNotIn("bytes", out)
        self.assertTrue(large.exists())
        self.assertIn("Resetting", self.invoke("--maintain-cache"))
        self.assertFalse(large.exists())

    def test_maintenance_recovers_replaced_cache_dirs(self):
        sentinel = self.workspace / "keep"
        sentinel.write_text("live")
        self.invoke("--", "true")
        for sub, plant in [
            ("gradle", lambda p: p.symlink_to(self.workspace)),
            ("cargo-home", lambda p: p.write_text("not a dir")),
            ("xdg-cache/cargo-xwin/xwin", lambda p: p.symlink_to("/")),
        ]:
            path = self.pr / sub
            if path.is_dir() and not path.is_symlink():
                shutil.rmtree(path)
            path.parent.mkdir(parents=True, exist_ok=True)
            plant(path)
            (self.pr / "target-clippy/kept-until-reset").touch()
            if "/" not in sub:
                self.invoke("--", "true", ok=False)
            out = self.invoke("--check-cache")
            self.assertIn(f"{sub} is not a directory", out)
            self.assertFalse(os.path.lexists(path))
            self.assertFalse((self.pr / "target-clippy/kept-until-reset").exists())
            self.invoke("--", "true")
            self.assertTrue((self.pr / "gradle").is_dir())
            self.assertEqual(sentinel.read_text(), "live")

    def test_live_lane_holds_shared_lock_until_exit(self):
        self.pr.mkdir(parents=True)
        large = self.pr / "large"
        large.write_bytes(b"x" * 131072)
        with subprocess.Popen(
            [
                self.script,
                "--",
                "sh",
                "-ec",
                "test ! -e /proc/self/fd/8; echo ready; read -r line",
            ],
            env=self.env,
            cwd=self.workspace,
            text=True,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
        ) as lane:
            try:
                self.assertEqual(lane.stdout.readline(), "ready\n")
                self.invoke("--", "true")
                self.assertIn("deferring", self.invoke("--maintain-cache"))
                self.assertTrue(large.exists())
            finally:
                lane.communicate("\n", timeout=10)
        self.invoke("--maintain-cache")
        self.assertFalse(large.exists())

    def test_lint_only_sees_two_read_only_tool_files(self):
        tools = self.home / ".local/bin"
        tools.mkdir(parents=True)
        (tools / "private").touch()
        (tools / "uvx").write_text(
            """#!/bin/sh
set -eu
test "$0" = /run/ci-tools/uvx
test -x /run/ci-tools/uv
test ! -w /run/ci-tools/uv
test ! -w /run/ci-tools/uvx
test ! -e "$HOME/.local/bin"
test ! -e /run/ci-tools/private
test -z "${UNRELATED_SECRET:-}"
test "$CARGO_INCREMENTAL" = 1
test "$UV_CACHE_DIR" = "$XDG_CACHE_HOME/uv"
"""
        )
        (tools / "uvx").chmod(0o755)
        self.invoke("--", "uvx", ok=False)
        (tools / "uv").touch(mode=0o755)
        self.invoke("--", "uvx")
        self.invoke("--", "test", "!", "-e", "/run/ci-tools")

    def test_read_only_tool_caches_cannot_be_modified(self):
        nextest_dir = self.home / ".cache/phoenix-ci/tools/nextest-0.9.154"
        nextest_dir.mkdir(parents=True)
        (nextest_dir / "cargo-nextest").write_text("#!/bin/sh\necho nextest-ok\n")
        (nextest_dir / "cargo-nextest").chmod(0o755)
        bun_bin = self.home / ".bun/bin"
        bun_bin.mkdir(parents=True)
        (bun_bin / "bun").write_text("#!/bin/sh\necho bun-ok\n")
        (bun_bin / "bun").chmod(0o755)
        self.env["CI_NEXTEST_DIR"] = str(nextest_dir)

        out = self.invoke(
            "--",
            "sh",
            "-ec",
            f"""
            cargo-nextest
            bun
            ! touch {nextest_dir}/planted 2>/dev/null
            ! touch {bun_bin}/planted 2>/dev/null
            """,
        )
        self.assertIn("nextest-ok", out)
        self.assertIn("bun-ok", out)
        self.assertFalse((nextest_dir / "planted").exists())
        self.assertFalse((bun_bin / "planted").exists())

    def test_git_metadata_is_read_only(self):
        subprocess.run(
            ["git", "init", "-q", str(self.workspace)],
            check=True,
            env={"PATH": "/usr/bin:/bin", "HOME": str(self.home)},
        )
        self.invoke(
            "--",
            "sh",
            "-ec",
            """
            touch built
            ! touch .git/hooks/post-checkout 2>/dev/null
            ! sh -c 'echo "[core] hooksPath = /tmp" >> .git/config' 2>/dev/null
            """,
        )
        self.assertTrue((self.workspace / "built").exists())
        self.assertFalse((self.workspace / ".git/hooks/post-checkout").exists())
        self.assertNotIn("hooksPath", (self.workspace / ".git/config").read_text())

    def test_toolchain_overlay_writes_are_discarded(self):
        rustup = self.home / ".rustup"
        rustup.mkdir()
        (rustup / "settings.toml").write_text("original\n")
        node = self.home / "dev/node/bin"
        node.mkdir(parents=True)
        self.invoke(
            "--",
            "sh",
            "-ec",
            f"""
            echo planted > {rustup}/settings.toml
            touch {rustup}/new-file
            test "$(cat {rustup}/settings.toml)" = planted
            ! touch {node}/planted 2>/dev/null
            """,
        )
        self.assertEqual((rustup / "settings.toml").read_text(), "original\n")
        self.assertFalse((rustup / "new-file").exists())
        self.assertFalse((node / "planted").exists())

    def test_var_crash_and_var_tmp_are_isolated(self):
        # Plant real host sentinel files in /var/tmp (and /var/crash when writable)
        # and verify the sandbox cannot see them and its writes never escape.
        host_sentinels = []
        escaped_candidates = []
        for directory in (Path("/var/tmp"), Path("/var/crash")):
            if not directory.is_dir():
                continue
            marker = directory / f"phoenix-sbx-host-{os.getpid()}-{time.time_ns()}"
            sandbox_out = directory / f"phoenix-sbx-inner-{os.getpid()}-{time.time_ns()}"
            try:
                marker.write_text("host-secret\n")
            except PermissionError:
                continue
            self.addCleanup(lambda p=marker: p.unlink(missing_ok=True))
            self.addCleanup(lambda p=sandbox_out: p.unlink(missing_ok=True))
            host_sentinels.append(marker)
            escaped_candidates.append(sandbox_out)

        self.assertTrue(
            any(p.parent == Path("/var/tmp") for p in host_sentinels),
            "expected /var/tmp to be writable for isolation test",
        )
        if REQUIRE_SANDBOX and Path("/var/crash").is_dir():
            self.assertTrue(
                any(p.parent == Path("/var/crash") for p in host_sentinels),
                "expected /var/crash to be writable on CI for isolation test",
            )

        checks = "\n".join(f'test ! -e "{p}"' for p in host_sentinels)
        writes = "\n".join(f'echo inner > "{p}"' for p in escaped_candidates)
        self.invoke("--", "sh", "-ec", f"{checks}\n{writes}\n")

        for p in escaped_candidates:
            self.assertFalse(p.exists(), f"sandbox write escaped into {p}")

    def test_run_and_host_sockets_are_hidden(self):
        uid = os.getuid()
        self.invoke(
            "--",
            "sh",
            "-ec",
            f"""
            for sock in /run/docker.sock /var/run/docker.sock /run/dbus/system_bus_socket \\
                        /run/user/{uid}/bus /run/tailscale; do
              test ! -e "$sock"
            done
            test -z "$(ls -A /run/user/{uid})"
            for entry in $(ls -A /run); do
              case "$entry" in user|systemd) ;; *) echo "unexpected /run/$entry"; exit 1 ;; esac
            done
            if [ -d /var/snap/hwctl ]; then test -z "$(ls -A /var/snap/hwctl)"; fi
            if [ -d /var/crash ]; then test -z "$(ls -A /var/crash)"; fi
            if [ -d /var/tmp ]; then test -z "$(ls -A /var/tmp)"; fi
            """,
        )

    def test_credentials_are_scrubbed(self):
        self.env.update(
            {
                "GITHUB_TOKEN": "ghs_fixture",
                "GH_TOKEN": "gho_fixture",
                "SSH_AUTH_SOCK": str(self.home / "agent.sock"),
                "DBUS_SESSION_BUS_ADDRESS": "unix:path=/run/user/1/bus",
                "CI_REQUIRE_SANDBOX": "1",
            }
        )
        self.invoke(
            "--",
            "sh",
            "-ec",
            """
            test -z "${GITHUB_TOKEN:-}${GH_TOKEN:-}${SSH_AUTH_SOCK:-}${DBUS_SESSION_BUS_ADDRESS:-}"
            test -z "${UNRELATED_SECRET:-}"
            test "${CI_REQUIRE_SANDBOX:-}" = "1"
            """,
        )

    def test_offline_lanes_have_no_network(self):
        listener = socket.socket()
        self.addCleanup(listener.close)
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        port = listener.getsockname()[1]
        probe = f"""
import socket
s = socket.socket()
s.settimeout(2)
print("reached" if s.connect_ex(("127.0.0.1", {port})) == 0 else "refused")
"""
        out = self.invoke(
            "--",
            "sh",
            "-ec",
            """
            test "$CARGO_NET_OFFLINE" = true
            test "$UV_OFFLINE" = 1
            test "$(tail -n +3 /proc/net/dev | cut -d: -f1 | tr -d ' ')" = lo
            python3 -I -c "$1"
            """,
            "_",
            probe,
        )
        self.assertEqual(out.strip(), "refused")

    @unittest.skipUnless(shutil.which("pasta") or REQUIRE_SANDBOX, "requires pasta (passt)")
    def test_net_lanes_block_host_loopback_tailnet_and_rfc1918(self):
        # When running nested inside an offline sandbox (lo-only netns), pasta cannot
        # attach to an outer default-route interface; skip only when no non-loopback
        # interface exists in the current namespace.
        ifaces = [
            line.split(":", 1)[0].strip()
            for line in Path("/proc/net/dev").read_text().splitlines()[2:]
            if ":" in line
        ]
        if ifaces == ["lo"]:
            if os.environ.get("CI_REQUIRE_PASTA_TEST") == "1":
                self.fail("CI_REQUIRE_PASTA_TEST=1 set inside lo-only netns; pasta test must run on host netns")
            self.skipTest("nested inside offline lo-only netns; pasta tested on host/net lane")

        listener = socket.socket()
        self.addCleanup(listener.close)
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        port = listener.getsockname()[1]
        probe = f"""
import socket
for label, host, p in [
    ("loopback", "127.0.0.1", {port}),
    ("rfc1918-10", "10.0.0.1", 80),
    ("rfc1918-172", "172.16.0.1", 80),
    ("rfc1918-192", "192.168.100.1", 80),
    ("tailnet", "100.64.0.1", 80),
    ("link-local", "169.254.169.254", 80),
]:
    s = socket.socket()
    s.settimeout(2)
    rc = s.connect_ex((host, p))
    s.close()
    print(f"{{label}}:{{'reached' if rc == 0 else 'blocked'}}")
"""
        out = self.invoke(
            "--net",
            "--",
            "sh",
            "-ec",
            """
            test -z "${CARGO_NET_OFFLINE:-}${UV_OFFLINE:-}"
            test -z "${GITHUB_TOKEN:-}${GH_TOKEN:-}${SSH_AUTH_SOCK:-}"
            ! grep -q "127.0.0.53" /etc/resolv.conf
            ip route
            python3 -I -c "$1"
            """,
            "_",
            probe,
        )
        for cidr in ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "100.64.0.0/10", "169.254.0.0/16"):
            self.assertIn(f"blackhole {cidr}", out)
        for label in ("loopback", "rfc1918-10", "rfc1918-172", "rfc1918-192", "tailnet", "link-local"):
            self.assertIn(f"{label}:blocked", out)

    def test_missing_bubblewrap_never_runs_command(self):
        tools = self.home / "tools"
        tools.mkdir()
        (tools / "uname").symlink_to("/usr/bin/uname")
        self.env["PATH"] = str(tools)
        self.invoke("--", "/usr/bin/touch", "ran", ok=False)
        self.assertFalse((self.workspace / "ran").exists())


if __name__ == "__main__":
    unittest.main()
