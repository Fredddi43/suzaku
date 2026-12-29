"""Select CI jobs from the PR merge diff. Other events always run every check."""
from __future__ import annotations

import os
from pathlib import Path
import subprocess
import sys

from ci_rust_scope import compute_rust_scope, load_cargo_metadata


def select(paths: list[str] | None) -> dict[str, str | bool]:
    full = not paths or any(p.startswith((".github/", "scripts/ci_scope.py", "scripts/test_ci_scope.py")) for p in paths)
    if full:
        return dict(rust=True, cargo_args="--workspace", mobile=True, android=True, web=True, tooling=True)

    try:
        scope = compute_rust_scope(paths, load_cargo_metadata(Path.cwd()))
        cargo_args = scope.cargo_args
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError) as err:
        print(f"Cannot narrow Rust checks ({err}), running the workspace", file=sys.stderr)
        cargo_args = "--workspace"

    return dict(
        rust=bool(cargo_args),
        cargo_args=cargo_args,
        mobile=any(p.startswith(("mobile/", "fastlane/")) for p in paths),
        android=any(p.startswith(("mobile/android/", "mobile/Modules/", "mobile/patches/", "mobile/scripts/",
                                  "mobile/ios/NitroUI/study-", "scripts/ci_gradle_prefetch.gradle",
                                  "scripts/build_android_release.sh")) or
                    p in {"mobile/package.json", "mobile/bun.lock", "mobile/app.json"} for p in paths),
        web=any(p.startswith(("website/", "registry/", "extensions/", "mobile/ios/SuzakuSafari/")) or
                p == "scripts/contact/projects.json" or
                p.startswith("scripts/") and p.endswith(".mjs") for p in paths),
        tooling=any(p.startswith(("scripts/", ".githooks/", "fastlane/", "mobile/ios/", "extensions/safari-macos/"))
                    or p.endswith(".sh") or p in {"Cargo.toml", "mobile/android/app/build.gradle.kts",
                        "crates/phoenix-desktop/src/tray_app.rs", "crates/phoenixd/src/main.rs"} for p in paths),
    )


def changed_files() -> list[str] | None:
    if os.getenv("GITHUB_EVENT_NAME") != "pull_request":
        return None
    try:
        subprocess.run(["git", "rev-parse", "--verify", "--quiet", "HEAD^2"], check=True, stdout=subprocess.DEVNULL)
        diff = subprocess.check_output(["git", "diff", "--no-renames", "--name-only", "-z", "HEAD^1", "HEAD"])
        return [os.fsdecode(name) for name in diff.split(b"\0") if name]
    except subprocess.CalledProcessError:
        return None


if __name__ == "__main__":
    for key, value in select(changed_files()).items():
        print(f"{key}={str(value).lower() if isinstance(value, bool) else value}")
