#!/usr/bin/env python3
"""Compute the affected Cargo workspace scope for pull-request CI.

Given a list of repo-relative changed file paths (e.g. from `git diff --name-only`)
and `cargo metadata --no-deps --format-version 1`, determines whether Rust CI can:
  - skip Rust checks (`mode=none`),
  - run against only the changed crates plus all transitive reverse workspace
    dependents (`mode=scoped`, emitting `-p <crate> ...`), or
  - fall back safely to the full workspace (`mode=workspace`, emitting `--workspace`).

Any workspace-wide configuration change (`Cargo.toml`, `Cargo.lock`, `rust-toolchain*`,
`.cargo/*`, `clippy.toml`, `rustfmt.toml`, `.github/workflows/ci.yml`, `.config/nextest.toml`,
`scripts/ci_ensure_nextest.sh`, this script, or
any non-crate Rust workspace file) forces a safe `--workspace` fallback.
"""

from __future__ import annotations

import argparse
from collections import deque
from dataclasses import dataclass
import json
from pathlib import Path, PurePosixPath
import subprocess
import sys
from typing import Iterable, Mapping, Sequence


# Exact repo-relative files that always trigger a full `--workspace` run.
WORKSPACE_FALLBACK_FILES: frozenset[str] = frozenset(
    {
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain",
        "rust-toolchain.toml",
        "rustfmt.toml",
        ".rustfmt.toml",
        "clippy.toml",
        ".clippy.toml",
        ".github/workflows/ci.yml",
        "scripts/ci_rust_scope.py",
        "scripts/test_ci_rust_scope.py",
        # How CI runs the tests: nextest profile and the pinned nextest install.
        ".config/nextest.toml",
        "scripts/ci_ensure_nextest.sh",
    }
)

# Repo-relative directory prefixes that always trigger a full `--workspace` run.
WORKSPACE_FALLBACK_PREFIXES: tuple[str, ...] = (
    ".cargo/",
    "src/",
)

# Cross-crate non-Cargo file dependencies (e.g. build.rs `rerun-if-changed` across crates).
EXTRA_PATH_AFFECTS: Mapping[str, tuple[str, ...]] = {
    # All three executables use the desktop icon and version template.
    "crates/phoenix-desktop/assets/suzaku.ico": ("phoenix-cli", "phoenixd"),
    "crates/phoenix-desktop/assets/suzaku.rc": ("phoenix-cli", "phoenixd"),
}


@dataclass(frozen=True)
class ScopeResult:
    mode: str  # "none" | "scoped" | "workspace"
    packages: tuple[str, ...]
    direct: tuple[str, ...]
    cargo_args: str
    reason: str

    @property
    def run_rust(self) -> bool:
        return self.mode != "none"

    def to_dict(self) -> dict[str, object]:
        return {
            "run_rust": self.run_rust,
            "mode": self.mode,
            "packages": list(self.packages),
            "direct": list(self.direct),
            "cargo_args": self.cargo_args,
            "reason": self.reason,
        }


def normalize_rel_path(path: str) -> str:
    """Normalize a repo-relative path to POSIX form without leading `./`."""
    cleaned = path.strip().replace("\\", "/")
    while cleaned.startswith("./"):
        cleaned = cleaned[2:]
    return cleaned.lstrip("/")


def _rel_dir_from_manifest(workspace_root: str, manifest_path: str) -> str:
    ws_root = Path(workspace_root).resolve()
    manifest_dir = Path(manifest_path).resolve().parent
    try:
        rel = manifest_dir.relative_to(ws_root)
    except ValueError:
        # Fallback for synthetic metadata paths in tests on any OS.
        ws_posix = PurePosixPath(workspace_root.replace("\\", "/"))
        man_posix = PurePosixPath(manifest_path.replace("\\", "/")).parent
        rel_posix = man_posix.relative_to(ws_posix)
        return "" if str(rel_posix) == "." else rel_posix.as_posix()
    return "" if str(rel) == "." else rel.as_posix()


def parse_workspace_graph(
    metadata: Mapping[str, object],
) -> tuple[dict[str, str], dict[str, set[str]], set[str]]:
    """Extract `(dir_to_pkg, reverse_deps, all_packages)` from `cargo metadata`."""
    workspace_root = str(metadata["workspace_root"])
    member_ids = set(metadata["workspace_members"])  # type: ignore[arg-type]

    packages_list = metadata["packages"]  # type: ignore[index]
    member_pkgs = [p for p in packages_list if p["id"] in member_ids]
    if not member_pkgs:
        raise ValueError("cargo metadata returned no workspace members")

    dir_to_pkg: dict[str, str] = {}
    all_packages: set[str] = set()
    for pkg in member_pkgs:
        name = str(pkg["name"])
        rel_dir = _rel_dir_from_manifest(workspace_root, str(pkg["manifest_path"]))
        dir_to_pkg[rel_dir] = name
        all_packages.add(name)

    reverse_deps: dict[str, set[str]] = {name: set() for name in all_packages}
    for pkg in member_pkgs:
        pkg_name = str(pkg["name"])
        for dep in pkg.get("dependencies", []):
            dep_name = str(dep["name"])
            if dep_name in all_packages and dep_name != pkg_name:
                # Include normal, dev, and build dependencies so `clippy --all-targets`
                # and `cargo test` always re-verify every dependent crate.
                reverse_deps[dep_name].add(pkg_name)

    return dir_to_pkg, reverse_deps, all_packages


def _is_root_rust_toolchain(path: str) -> bool:
    return "/" not in path and path.startswith("rust-toolchain")


def _fallback_reason(path: str) -> str | None:
    if path in WORKSPACE_FALLBACK_FILES or _is_root_rust_toolchain(path):
        return f"workspace-wide file changed: {path}"
    for prefix in WORKSPACE_FALLBACK_PREFIXES:
        if path.startswith(prefix):
            return f"workspace-wide path changed: {path}"
    return None


def compute_rust_scope(
    changed_files: Iterable[str],
    metadata: Mapping[str, object],
) -> ScopeResult:
    """Determine Rust CI scope from changed repo-relative paths and cargo metadata."""
    dir_to_pkg, reverse_deps, all_packages = parse_workspace_graph(metadata)
    all_sorted = tuple(sorted(all_packages))

    # Longest directory prefix first so nested crates (if ever added) match the most specific crate.
    crate_dirs = sorted(
        ((d, pkg) for d, pkg in dir_to_pkg.items() if d),
        key=lambda item: len(item[0]),
        reverse=True,
    )

    direct_crates: set[str] = set()

    for raw in changed_files:
        path = normalize_rel_path(raw)
        if not path:
            continue

        fallback = _fallback_reason(path)
        if fallback is not None:
            return ScopeResult(
                mode="workspace",
                packages=all_sorted,
                direct=(),
                cargo_args="--workspace",
                reason=fallback,
            )

        matched_crate: str | None = None
        for rel_dir, pkg_name in crate_dirs:
            if path == rel_dir or path.startswith(rel_dir + "/"):
                matched_crate = pkg_name
                break

        extra_hits = [extra for extra in EXTRA_PATH_AFFECTS.get(path, ()) if extra in all_packages]
        if extra_hits:
            direct_crates.update(extra_hits)

        if matched_crate is not None:
            direct_crates.add(matched_crate)
            continue

        if extra_hits:
            continue

        # Any file under `crates/` that does not match a known workspace member (e.g. a deleted
        # crate or shared file under `crates/`), or any stray Rust/Cargo file outside known crates,
        # triggers a safe full-workspace fallback.
        if (
            path.startswith("crates/")
            or path.endswith(".rs")
            or path.endswith("/Cargo.toml")
            or path.endswith("/Cargo.lock")
        ):
            return ScopeResult(
                mode="workspace",
                packages=all_sorted,
                direct=(),
                cargo_args="--workspace",
                reason=f"non-crate Rust workspace file changed: {path}",
            )

    if not direct_crates:
        return ScopeResult(
            mode="none",
            packages=(),
            direct=(),
            cargo_args="",
            reason="no Rust workspace paths changed",
        )

    # Transitive reverse-dependency closure (BFS).
    affected: set[str] = set(direct_crates)
    queue: deque[str] = deque(sorted(direct_crates))
    while queue:
        current = queue.popleft()
        for dependent in sorted(reverse_deps.get(current, ())):
            if dependent not in affected:
                affected.add(dependent)
                queue.append(dependent)

    affected_sorted = tuple(sorted(affected))
    direct_sorted = tuple(sorted(direct_crates))

    if affected == all_packages:
        return ScopeResult(
            mode="workspace",
            packages=affected_sorted,
            direct=direct_sorted,
            cargo_args="--workspace",
            reason=f"all {len(affected_sorted)} workspace crates affected (changed: {', '.join(direct_sorted)})",
        )

    cargo_args = " ".join(f"-p {pkg}" for pkg in affected_sorted)
    return ScopeResult(
        mode="scoped",
        packages=affected_sorted,
        direct=direct_sorted,
        cargo_args=cargo_args,
        reason=(
            f"scoped to {len(affected_sorted)}/{len(all_packages)} crates "
            f"(changed: {', '.join(direct_sorted)})"
        ),
    )


def load_cargo_metadata(repo_root: Path) -> dict[str, object]:
    proc = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=str(repo_root),
        check=True,
        capture_output=True,
        text=True,
    )
    return json.loads(proc.stdout)


def _sanitize_single_line(value: str) -> str:
    return value.replace("\r", " ").replace("\n", " ").strip()


def format_github_output(result: ScopeResult) -> str:
    lines = [
        f"run_rust={'true' if result.run_rust else 'false'}",
        f"rust_scope_mode={result.mode}",
        f"rust_packages={' '.join(result.packages)}",
        f"rust_cargo_args={result.cargo_args}",
        f"rust_scope_reason={_sanitize_single_line(result.reason)}",
    ]
    return "\n".join(lines) + "\n"


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Compute affected Cargo workspace crates and transitive reverse dependents."
    )
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=Path("."),
        help="Workspace root directory (used when invoking cargo metadata).",
    )
    parser.add_argument(
        "--metadata-file",
        type=Path,
        default=None,
        help="Read cargo metadata JSON from a file instead of invoking cargo.",
    )
    parser.add_argument(
        "--files-file",
        type=Path,
        default=None,
        help="Read newline-separated changed repo-relative paths from a file.",
    )
    parser.add_argument(
        "--files",
        nargs="*",
        default=None,
        help="Changed repo-relative paths passed directly on the command line.",
    )
    parser.add_argument(
        "--format",
        choices=("json", "github-output"),
        default="json",
        help="Output format (default: json).",
    )
    args = parser.parse_args(argv)

    if args.files is not None:
        changed = list(args.files)
    elif args.files_file is not None:
        changed = args.files_file.read_text(encoding="utf-8").splitlines()
    else:
        changed = sys.stdin.read().splitlines()

    if args.metadata_file is not None:
        metadata = json.loads(args.metadata_file.read_text(encoding="utf-8"))
    else:
        metadata = load_cargo_metadata(args.repo_root)

    result = compute_rust_scope(changed, metadata)

    if args.format == "github-output":
        sys.stdout.write(format_github_output(result))
    else:
        sys.stdout.write(json.dumps(result.to_dict(), indent=2) + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
