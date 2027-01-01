#!/usr/bin/env python3
"""Weekly release planner and lockstep version bumper for Suzaku.

Stdlib-only Python 3.9+ CLI modeled after Krawl's Sunday release gate:
  - Skips cleanly when no shipped product, extension, or store-metadata files
    changed since the latest `vMAJOR.MINOR.PATCH` release tag on `main`.
  - When releasable changes exist, bumps all app versions and build numbers in
    lockstep (`Cargo.toml`, `Cargo.lock` workspace crates, `mobile/package.json`,
    `mobile/android/app/build.gradle.kts`, `mobile/ios/NitroUI.xcodeproj/project.pbxproj`,
    `extensions/safari-macos/SuzakuSafariMac.xcodeproj/project.pbxproj`,
    `extensions/browser/manifest.json` when browser extension sources changed,
    and Fastlane release notes/changelogs), then verifies agreement via
    `scripts/release_tool.py`.

Nothing here talks to the network, pushes git refs, or handles any secret.
"""

from __future__ import annotations

import argparse
import dataclasses
import json
import re
import subprocess
import sys
from pathlib import Path
from typing import Sequence

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import release_tool  # noqa: E402

REPO_ROOT = SCRIPTS_DIR.parent

CARGO_TOML = release_tool.CARGO_TOML
CARGO_LOCK = "Cargo.lock"
MOBILE_PACKAGE_JSON = "mobile/package.json"
GRADLE = release_tool.GRADLE
IOS_PBXPROJ = release_tool.PBXPROJ
SAFARI_MAC_PBXPROJ = "extensions/safari-macos/SuzakuSafariMac.xcodeproj/project.pbxproj"
BROWSER_MANIFEST = "extensions/browser/manifest.json"
ANDROID_CHANGELOG_DIR = "fastlane/metadata/android/en-US/changelogs"
IOS_RELEASE_NOTES = "fastlane/metadata/ios/en-US/release_notes.txt"
MACOS_SAFARI_RELEASE_NOTES = "fastlane/metadata/macos-safari/en-US/release_notes.txt"

SEMVER_RE = re.compile(r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$")
TAG_RE = re.compile(r"^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$")

ANDROID_CHANGELOG_MAX_CHARS = 500
APPLE_RELEASE_NOTES_MAX_CHARS = 4000

NON_SHIPPING_PREFIXES = (
    "docs/",
    "website/",
    "registry/",
    ".github/",
    ".agents/",
    ".trail/",
    ".githooks/",
    "mobile/tests/",
    "extensions/browser/tests/",
)

NON_SHIPPING_EXACT = frozenset(
    {
        "LICENSE",
        "LICENSE.txt",
        "NOTICE",
        ".gitignore",
        ".gitattributes",
        ".editorconfig",
        "scripts/weekly_release.py",
        "extensions/browser/package.json",
        "extensions/browser/package-lock.json",
    }
)

DESKTOP_EXACT = frozenset(
    {
        CARGO_TOML,
        CARGO_LOCK,
        "scripts/windows_manifests.py",
        "scripts/release_tool.py",
        "scripts/sign_desktop_update.py",
        "scripts/check_macos_dmg.sh",
    }
)

MOBILE_EXACT = frozenset(
    {
        "scripts/build_android_release.sh",
        "scripts/sign_android_apk.sh",
        "scripts/check_android_apk.sh",
        "scripts/deploy_testflight.sh",
    }
)

BROWSER_EXT_EXACT = frozenset(
    {
        "scripts/lib/mv3_manifest.mjs",
        "scripts/publish_extensions.mjs",
    }
)

SAFARI_EXT_EXACT = frozenset(
    {
        "scripts/sync_safari_extension_resources.mjs",
        "scripts/package_safari_macos.sh",
    }
)


class WeeklyReleaseError(RuntimeError):
    """Raised when weekly release planning or version preparation cannot proceed safely."""


@dataclasses.dataclass(frozen=True)
class ChangeSummary:
    desktop: tuple[str, ...]
    mobile: tuple[str, ...]
    browser_extension: tuple[str, ...]
    safari_extension: tuple[str, ...]
    ignored: tuple[str, ...]

    @property
    def desktop_changed(self) -> bool:
        return bool(self.desktop)

    @property
    def mobile_changed(self) -> bool:
        return bool(self.mobile)

    @property
    def browser_extension_changed(self) -> bool:
        return bool(self.browser_extension)

    @property
    def safari_extension_changed(self) -> bool:
        return bool(self.safari_extension or self.browser_extension)

    @property
    def should_release(self) -> bool:
        return bool(
            self.desktop or self.mobile or self.browser_extension or self.safari_extension
        )


@dataclasses.dataclass(frozen=True)
class ReleasePlan:
    base_tag: str
    base_commit: str
    head_commit: str
    should_release: bool
    reason: str
    current_version: str
    next_version: str
    next_tag: str
    current_version_code: int
    next_version_code: int
    current_extension_version: str
    next_extension_version: str
    changes: ChangeSummary
    commits: tuple[str, ...]

    def to_dict(self) -> dict[str, object]:
        return {
            "base_tag": self.base_tag,
            "base_commit": self.base_commit,
            "head_commit": self.head_commit,
            "should_release": self.should_release,
            "reason": self.reason,
            "current_version": self.current_version,
            "next_version": self.next_version,
            "next_tag": self.next_tag,
            "current_version_code": self.current_version_code,
            "next_version_code": self.next_version_code,
            "current_extension_version": self.current_extension_version,
            "next_extension_version": self.next_extension_version,
            "surfaces": {
                "desktop": self.changes.desktop_changed,
                "mobile": self.changes.mobile_changed,
                "browser_extension": self.changes.browser_extension_changed,
                "safari_extension": self.changes.safari_extension_changed,
            },
            "changed_counts": {
                "desktop": len(self.changes.desktop),
                "mobile": len(self.changes.mobile),
                "browser_extension": len(self.changes.browser_extension),
                "safari_extension": len(self.changes.safari_extension),
                "ignored": len(self.changes.ignored),
            },
            "commits": list(self.commits),
        }


@dataclasses.dataclass(frozen=True)
class PrepareResult:
    plan: ReleasePlan
    dry_run: bool
    modified_files: tuple[str, ...]

    def to_dict(self) -> dict[str, object]:
        return {
            **self.plan.to_dict(),
            "dry_run": self.dry_run,
            "modified_files": list(self.modified_files),
        }


def parse_semver(version: str) -> tuple[int, int, int]:
    match = SEMVER_RE.fullmatch(version.strip())
    if not match:
        raise WeeklyReleaseError(f"Expected MAJOR.MINOR.PATCH version, got {version!r}")
    return int(match.group(1)), int(match.group(2)), int(match.group(3))


def bump_patch(version: str) -> str:
    major, minor, patch = parse_semver(version)
    return f"{major}.{minor}.{patch + 1}"


def _git(repo_root: Path, *args: str) -> str:
    proc = subprocess.run(
        ["git", *args],
        cwd=str(repo_root),
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        detail = proc.stderr.strip() or proc.stdout.strip() or f"exit {proc.returncode}"
        raise WeeklyReleaseError(f"git {' '.join(args)} failed: {detail}")
    return proc.stdout


def _git_bytes(repo_root: Path, *args: str) -> bytes:
    proc = subprocess.run(
        ["git", *args],
        cwd=str(repo_root),
        capture_output=True,
        check=False,
    )
    if proc.returncode != 0:
        detail = proc.stderr.decode("utf-8", errors="replace").strip() or f"exit {proc.returncode}"
        raise WeeklyReleaseError(f"git {' '.join(args)} failed: {detail}")
    return proc.stdout


def normalize_rel_path(path: str) -> str:
    cleaned = path.replace("\\", "/")
    while cleaned.startswith("./"):
        cleaned = cleaned[2:]
    return cleaned


def is_ignored_path(path: str) -> bool:
    p = normalize_rel_path(path)
    if not p:
        return True
    if p in NON_SHIPPING_EXACT:
        return True
    if p.lower().endswith(".md"):
        return True
    if p.startswith(NON_SHIPPING_PREFIXES):
        return True
    if p.startswith("scripts/test_") and (p.endswith(".py") or p.endswith(".mjs")):
        return True
    return False


def classify_changes(paths: Sequence[str]) -> ChangeSummary:
    desktop: list[str] = []
    mobile: list[str] = []
    browser_ext: list[str] = []
    safari_ext: list[str] = []
    ignored: list[str] = []

    for raw in paths:
        p = normalize_rel_path(raw)
        if not p:
            continue
        if is_ignored_path(p):
            ignored.append(p)
            continue
        if p in DESKTOP_EXACT or p.startswith(("crates/", "scripts/windows/")):
            desktop.append(p)
        elif p in MOBILE_EXACT or p.startswith(("mobile/", "fastlane/")):
            mobile.append(p)
        elif p in BROWSER_EXT_EXACT or p.startswith("extensions/browser/"):
            browser_ext.append(p)
        elif p in SAFARI_EXT_EXACT or p.startswith("extensions/safari-macos/"):
            safari_ext.append(p)
        else:
            ignored.append(p)

    return ChangeSummary(
        desktop=tuple(sorted(set(desktop))),
        mobile=tuple(sorted(set(mobile))),
        browser_extension=tuple(sorted(set(browser_ext))),
        safari_extension=tuple(sorted(set(safari_ext))),
        ignored=tuple(sorted(set(ignored))),
    )


def find_latest_release_tag(repo_root: Path, ref: str = "HEAD") -> str:
    raw = _git(repo_root, "tag", "--list", "v[0-9]*", "--merged", ref)
    candidates: list[tuple[tuple[int, int, int], str]] = []
    for line in raw.splitlines():
        tag = line.strip()
        match = TAG_RE.fullmatch(tag)
        if match:
            semver = (int(match.group(1)), int(match.group(2)), int(match.group(3)))
            candidates.append((semver, tag))
    if not candidates:
        raise WeeklyReleaseError(f"No prior vMAJOR.MINOR.PATCH release tag found merged into {ref}")
    candidates.sort(key=lambda item: item[0])
    return candidates[-1][1]


def list_changed_paths(repo_root: Path, base_ref: str, head_ref: str = "HEAD") -> list[str]:
    raw = _git_bytes(repo_root, "diff", "--name-only", "--no-renames", "-z", base_ref, head_ref)
    return [entry.decode("utf-8", errors="surrogateescape") for entry in raw.split(b"\0") if entry]


def list_commit_subjects(repo_root: Path, base_ref: str, head_ref: str = "HEAD") -> list[str]:
    raw = _git(repo_root, "log", "--no-merges", "--pretty=format:%s", f"{base_ref}..{head_ref}")
    return [line.strip() for line in raw.splitlines() if line.strip()]


def read_extension_version_text(manifest_text: str) -> str:
    try:
        parsed = json.loads(manifest_text)
    except json.JSONDecodeError as err:
        raise WeeklyReleaseError(f"{BROWSER_MANIFEST} is not valid JSON: {err}") from None
    version = str(parsed.get("version") or "").strip() if isinstance(parsed, dict) else ""
    parse_semver(version)
    return version


def read_extension_version(repo_root: Path) -> str:
    path = repo_root / BROWSER_MANIFEST
    if not path.is_file():
        raise WeeklyReleaseError(f"Missing {BROWSER_MANIFEST}")
    return read_extension_version_text(path.read_text(encoding="utf-8"))


def tag_exists(repo_root: Path, tag: str) -> bool:
    raw = _git(repo_root, "tag", "--list", tag)
    return any(line.strip() == tag for line in raw.splitlines())


def plan_release(
    repo_root: Path = REPO_ROOT,
    *,
    base_tag: str | None = None,
    head_ref: str = "HEAD",
) -> ReleasePlan:
    resolved_base = base_tag.strip() if base_tag else find_latest_release_tag(repo_root, head_ref)
    if not TAG_RE.fullmatch(resolved_base):
        raise WeeklyReleaseError(f"Base tag must match vMAJOR.MINOR.PATCH, got {resolved_base!r}")

    base_commit = _git(repo_root, "rev-parse", f"{resolved_base}^{{commit}}").strip()
    head_commit = _git(repo_root, "rev-parse", f"{head_ref}^{{commit}}").strip()

    try:
        current = release_tool.check_versions(repo_root)
    except release_tool.ReleaseError as err:
        raise WeeklyReleaseError(str(err)) from None

    current_version = current["version"]
    current_version_code = int(current["version_code"])
    current_ios_build = int(current["ios_build"])
    current_ext_version = read_extension_version(repo_root)

    base_version = resolved_base[1:]
    base_gradle = _git(repo_root, "show", f"{resolved_base}:{GRADLE}")
    base_version_code = release_tool.gradle_version_code(base_gradle)
    base_manifest = _git(repo_root, "show", f"{resolved_base}:{BROWSER_MANIFEST}")
    base_ext_version = read_extension_version_text(base_manifest)

    changed_paths = list_changed_paths(repo_root, resolved_base, head_ref)
    changes = classify_changes(changed_paths)
    commits = tuple(list_commit_subjects(repo_root, resolved_base, head_ref))

    if not changes.should_release:
        return ReleasePlan(
            base_tag=resolved_base,
            base_commit=base_commit,
            head_commit=head_commit,
            should_release=False,
            reason=f"Skipped: no releasable changes since {resolved_base}.",
            current_version=current_version,
            next_version=current_version,
            next_tag=resolved_base,
            current_version_code=current_version_code,
            next_version_code=current_version_code,
            current_extension_version=current_ext_version,
            next_extension_version=current_ext_version,
            changes=changes,
            commits=commits,
        )

    if parse_semver(current_version) > parse_semver(base_version):
        next_version = current_version
    else:
        next_version = bump_patch(base_version)
    next_tag = f"v{next_version}"
    if tag_exists(repo_root, next_tag):
        raise WeeklyReleaseError(f"Release tag {next_tag} already exists")

    next_version_code = max(base_version_code, current_version_code, current_ios_build) + 1

    if changes.browser_extension_changed:
        if parse_semver(current_ext_version) > parse_semver(base_ext_version):
            next_ext_version = current_ext_version
        else:
            next_ext_version = bump_patch(base_ext_version)
    else:
        next_ext_version = current_ext_version

    active_surfaces = [
        name
        for name, flag in (
            ("desktop", changes.desktop_changed),
            ("mobile", changes.mobile_changed),
            ("browser-extension", changes.browser_extension_changed),
            ("safari-extension", changes.safari_extension_changed),
        )
        if flag
    ]
    reason = (
        f"Releasable changes since {resolved_base} ({', '.join(active_surfaces)}); "
        f"next release {next_tag} (build {next_version_code}, clipper {next_ext_version})."
    )
    return ReleasePlan(
        base_tag=resolved_base,
        base_commit=base_commit,
        head_commit=head_commit,
        should_release=True,
        reason=reason,
        current_version=current_version,
        next_version=next_version,
        next_tag=next_tag,
        current_version_code=current_version_code,
        next_version_code=next_version_code,
        current_extension_version=current_ext_version,
        next_extension_version=next_ext_version,
        changes=changes,
        commits=commits,
    )


# ---- Surgical File Updaters ---------------------------------------------------------------


HOUSEKEEPING_SUBJECT_RE = re.compile(
    r"^(?:chore|docs|ci|test|tests|style|build)(?:\([^)]*\))?!?:",
    re.IGNORECASE,
)


def _clean_commit_subject(subject: str) -> str:
    text = subject.strip()
    if HOUSEKEEPING_SUBJECT_RE.match(text):
        return ""
    # Strip trailing PR reference `(#123)` and conventional/subsystem prefix `feat(scope): ` / `db,desktop: `.
    text = re.sub(r"\s*\(#\d+\)\s*$", "", text)
    text = re.sub(r"^[a-zA-Z0-9_,-]+(?:\([^)]*\))?!?:\s*", "", text)
    text = re.sub(r"\s+", " ", text).strip()
    if not text:
        return ""
    return text[0].upper() + text[1:]


def format_release_notes(
    version: str,
    commits: Sequence[str],
    *,
    max_chars: int,
    fallback: str,
) -> str:
    header = f"Suzaku {version} weekly update:"
    bullets: list[str] = []
    seen: set[str] = set()
    for raw in commits:
        cleaned = _clean_commit_subject(raw)
        if not cleaned:
            continue
        key = cleaned.lower()
        if key in seen:
            continue
        seen.add(key)
        bullets.append(f"• {cleaned}")

    if not bullets:
        return fallback.strip()[:max_chars] + "\n"

    lines = [header, ""]
    for bullet in bullets:
        candidate = "\n".join(lines + [bullet])
        if len(candidate) > max_chars - 1:
            break
        lines.append(bullet)

    if len(lines) <= 2:
        # Even the first bullet was too long; truncate gracefully.
        room = max(20, max_chars - len(header) - 4)
        lines.append(bullets[0][:room].rstrip() + "…")

    return "\n".join(lines) + "\n"


def update_cargo_toml_version(text: str, new_version: str) -> str:
    section_re = re.compile(r"(^\[workspace\.package\]\s*$)(.*?)(?=^\[|\Z)", re.M | re.S)
    match = section_re.search(text)
    if not match:
        raise WeeklyReleaseError(f"{CARGO_TOML} has no [workspace.package] section")
    body = match.group(2)
    matches = list(re.finditer(r'^(version\s*=\s*")([^"]+)(")', body, re.M))
    if len(matches) != 1:
        raise WeeklyReleaseError(f"Expected exactly 1 version field in [workspace.package], found {len(matches)}")
    m = matches[0]
    new_body = body[: m.start(2)] + new_version + body[m.end(2) :]
    return text[: match.start(2)] + new_body + text[match.end(2) :]


def read_workspace_member_names(repo_root: Path) -> set[str]:
    cargo_text = (repo_root / CARGO_TOML).read_text(encoding="utf-8")
    ws_match = re.search(r"^\[workspace\]\s*$(.*?)(?=^\[|\Z)", cargo_text, re.M | re.S)
    if not ws_match:
        raise WeeklyReleaseError(f"{CARGO_TOML} has no [workspace] section")
    members_match = re.search(r"members\s*=\s*\[(.*?)\]", ws_match.group(1), re.S)
    if not members_match:
        raise WeeklyReleaseError(f"{CARGO_TOML} has no workspace members list")
    member_dirs = re.findall(r'"([^"]+)"', members_match.group(1))
    if not member_dirs:
        raise WeeklyReleaseError(f"{CARGO_TOML} workspace members list is empty")

    names: set[str] = set()
    for rel in member_dirs:
        member_toml = repo_root / rel / "Cargo.toml"
        if not member_toml.is_file():
            raise WeeklyReleaseError(f"Workspace member manifest missing: {rel}/Cargo.toml")
        pkg_text = member_toml.read_text(encoding="utf-8")
        pkg_section = re.search(r"^\[package\]\s*$(.*?)(?=^\[|\Z)", pkg_text, re.M | re.S)
        if not pkg_section:
            raise WeeklyReleaseError(f"{rel}/Cargo.toml has no [package] section")
        name_match = re.search(r'^name\s*=\s*"([^"]+)"', pkg_section.group(1), re.M)
        if not name_match:
            raise WeeklyReleaseError(f"{rel}/Cargo.toml has no package name")
        names.add(name_match.group(1))
    return names


def update_cargo_lock_versions(text: str, member_names: set[str], new_version: str) -> str:
    # Split preserving exact [[package]] delimiters so formatting stays identical.
    parts = re.split(r"(?=^\[\[package\]\]\s*$)", text, flags=re.M)
    updated: set[str] = set()
    out: list[str] = []

    for block in parts:
        if not block.startswith("[[package]]"):
            out.append(block)
            continue
        name_match = re.search(r'^name\s*=\s*"([^"]+)"', block, re.M)
        has_source = re.search(r"^source\s*=", block, re.M) is not None
        if name_match and name_match.group(1) in member_names and not has_source:
            ver_matches = list(re.finditer(r'^(version\s*=\s*")([^"]+)(")', block, re.M))
            if len(ver_matches) != 1:
                raise WeeklyReleaseError(
                    f"Expected 1 version line for workspace crate {name_match.group(1)} in {CARGO_LOCK}"
                )
            vm = ver_matches[0]
            block = block[: vm.start(2)] + new_version + block[vm.end(2) :]
            updated.add(name_match.group(1))
        out.append(block)

    missing = sorted(member_names - updated)
    if missing:
        raise WeeklyReleaseError(
            f"Workspace crate(s) missing from {CARGO_LOCK}: {', '.join(missing)}"
        )
    return "".join(out)


def update_json_version(text: str, new_version: str, label: str) -> str:
    data = json.loads(text)
    if not isinstance(data, dict) or "version" not in data:
        raise WeeklyReleaseError(f"{label} has no top-level version field")
    old_version = str(data["version"])
    # Surgical replacement preserves key order and formatting; fall back to dump if needed.
    pattern = re.compile(r'^(\s*"version"\s*:\s*")' + re.escape(old_version) + r'(")', re.M)
    matches = list(pattern.finditer(text))
    if len(matches) == 1:
        m = matches[0]
        return text[: m.start()] + m.group(1) + new_version + m.group(2) + text[m.end() :]
    data["version"] = new_version
    return json.dumps(data, indent=2) + "\n"


def update_gradle_versions(text: str, new_version: str, new_version_code: int) -> str:
    code_matches = list(re.finditer(r"^(\s*versionCode\s*=\s*)([0-9]+)(\s*)$", text, re.M))
    if len(code_matches) != 1:
        raise WeeklyReleaseError(f"Expected 1 versionCode in {GRADLE}, found {len(code_matches)}")
    cm = code_matches[0]
    text = text[: cm.start(2)] + str(new_version_code) + text[cm.end(2) :]

    name_matches = list(re.finditer(r'^(\s*versionName\s*=\s*")([^"]+)(")', text, re.M))
    if len(name_matches) != 1:
        raise WeeklyReleaseError(f"Expected 1 versionName in {GRADLE}, found {len(name_matches)}")
    nm = name_matches[0]
    return text[: nm.start(2)] + new_version + text[nm.end(2) :]


def update_pbxproj_versions(
    text: str,
    new_version: str,
    new_build_number: int | None,
    label: str,
) -> str:
    mv_re = re.compile(r'^(\s*MARKETING_VERSION\s*=\s*"?)([^";]+)("?;)', re.M)
    mv_count = len(mv_re.findall(text))
    if mv_count == 0:
        raise WeeklyReleaseError(f"No MARKETING_VERSION entries found in {label}")
    text = mv_re.sub(lambda m: f"{m.group(1)}{new_version}{m.group(3)}", text)

    if new_build_number is not None:
        bv_re = re.compile(r'^(\s*CURRENT_PROJECT_VERSION\s*=\s*"?)([^";]+)("?;)', re.M)
        bv_count = len(bv_re.findall(text))
        if bv_count == 0:
            raise WeeklyReleaseError(f"No CURRENT_PROJECT_VERSION entries found in {label}")
        text = bv_re.sub(lambda m: f"{m.group(1)}{new_build_number}{m.group(3)}", text)

    return text


def prepare_release(
    repo_root: Path = REPO_ROOT,
    *,
    base_tag: str | None = None,
    head_ref: str = "HEAD",
    dry_run: bool = False,
    custom_notes: str | None = None,
    keep_notes: bool = False,
) -> PrepareResult:
    plan = plan_release(repo_root, base_tag=base_tag, head_ref=head_ref)
    if not plan.should_release:
        return PrepareResult(plan=plan, dry_run=dry_run, modified_files=())

    member_names = read_workspace_member_names(repo_root)
    previous_gradle = _git(repo_root, "show", f"{plan.base_tag}:{GRADLE}")

    updates: list[tuple[str, str]] = []

    def stage(rel: str, next_text: str) -> None:
        path = repo_root / rel
        prev_text = path.read_text(encoding="utf-8") if path.is_file() else None
        if prev_text != next_text:
            updates.append((rel, next_text))

    stage(
        CARGO_TOML,
        update_cargo_toml_version((repo_root / CARGO_TOML).read_text(encoding="utf-8"), plan.next_version),
    )
    stage(
        CARGO_LOCK,
        update_cargo_lock_versions(
            (repo_root / CARGO_LOCK).read_text(encoding="utf-8"),
            member_names,
            plan.next_version,
        ),
    )
    if (repo_root / MOBILE_PACKAGE_JSON).is_file():
        stage(
            MOBILE_PACKAGE_JSON,
            update_json_version(
                (repo_root / MOBILE_PACKAGE_JSON).read_text(encoding="utf-8"),
                plan.next_version,
                MOBILE_PACKAGE_JSON,
            ),
        )
    stage(
        GRADLE,
        update_gradle_versions(
            (repo_root / GRADLE).read_text(encoding="utf-8"),
            plan.next_version,
            plan.next_version_code,
        ),
    )
    stage(
        IOS_PBXPROJ,
        update_pbxproj_versions(
            (repo_root / IOS_PBXPROJ).read_text(encoding="utf-8"),
            plan.next_version,
            plan.next_version_code,
            IOS_PBXPROJ,
        ),
    )
    if (repo_root / SAFARI_MAC_PBXPROJ).is_file():
        stage(
            SAFARI_MAC_PBXPROJ,
            update_pbxproj_versions(
                (repo_root / SAFARI_MAC_PBXPROJ).read_text(encoding="utf-8"),
                plan.next_version,
                None,
                SAFARI_MAC_PBXPROJ,
            ),
        )
    if plan.next_extension_version != plan.current_extension_version:
        stage(
            BROWSER_MANIFEST,
            update_json_version(
                (repo_root / BROWSER_MANIFEST).read_text(encoding="utf-8"),
                plan.next_extension_version,
                BROWSER_MANIFEST,
            ),
        )

    android_changelog_rel = f"{ANDROID_CHANGELOG_DIR}/{plan.next_version_code}.txt"
    android_fallback = f"Bug fixes and reliability improvements for Suzaku {plan.next_version}."
    if custom_notes is not None:
        android_notes = custom_notes.strip()[:ANDROID_CHANGELOG_MAX_CHARS] + "\n"
        apple_notes = custom_notes.strip()[:APPLE_RELEASE_NOTES_MAX_CHARS] + "\n"
    else:
        android_notes = format_release_notes(
            plan.next_version,
            plan.commits,
            max_chars=ANDROID_CHANGELOG_MAX_CHARS,
            fallback=android_fallback,
        )
        apple_notes = format_release_notes(
            plan.next_version,
            plan.commits,
            max_chars=APPLE_RELEASE_NOTES_MAX_CHARS,
            fallback=android_fallback,
        )

    if not keep_notes:
        stage(android_changelog_rel, android_notes)
        if (repo_root / IOS_RELEASE_NOTES).is_file():
            stage(IOS_RELEASE_NOTES, apple_notes)
        if (repo_root / MACOS_SAFARI_RELEASE_NOTES).is_file():
            stage(MACOS_SAFARI_RELEASE_NOTES, apple_notes)
    elif not (repo_root / android_changelog_rel).is_file():
        stage(android_changelog_rel, android_notes)

    if not dry_run:
        for rel, content in updates:
            target = repo_root / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(content, encoding="utf-8")
        try:
            release_tool.check_versions(repo_root, plan.next_tag, previous_gradle)
        except release_tool.ReleaseError as err:
            raise WeeklyReleaseError(f"Post-prepare version check failed: {err}") from None

    return PrepareResult(
        plan=plan,
        dry_run=dry_run,
        modified_files=tuple(rel for rel, _ in updates),
    )


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    plan_cmd = sub.add_parser("plan", help="Check whether releasable changes exist since the last tag")
    plan_cmd.add_argument("--repo-root", default=str(REPO_ROOT), help="Path to repository root")
    plan_cmd.add_argument("--base-tag", default=None, help="Override previous vMAJOR.MINOR.PATCH tag")
    plan_cmd.add_argument("--head", default="HEAD", help="Target git ref to compare against base tag")
    plan_cmd.add_argument("--json", action="store_true", help="Print machine-readable JSON")

    prep_cmd = sub.add_parser("prepare", help="Bump versions and changelogs when releasable changes exist")
    prep_cmd.add_argument("--repo-root", default=str(REPO_ROOT), help="Path to repository root")
    prep_cmd.add_argument("--base-tag", default=None, help="Override previous vMAJOR.MINOR.PATCH tag")
    prep_cmd.add_argument("--head", default="HEAD", help="Target git ref to compare against base tag")
    prep_cmd.add_argument("--dry-run", action="store_true", help="Plan updates without writing files")
    prep_cmd.add_argument("--notes", default=None, help="Override generated release notes text")
    prep_cmd.add_argument("--keep-notes", action="store_true", help="Keep existing iOS/macOS release notes untouched")
    prep_cmd.add_argument("--json", action="store_true", help="Print machine-readable JSON")

    args = parser.parse_args(argv)
    root = Path(args.repo_root).resolve()

    try:
        if args.command == "plan":
            plan = plan_release(root, base_tag=args.base_tag, head_ref=args.head)
            if args.json:
                print(json.dumps(plan.to_dict(), indent=2))
            else:
                print(plan.reason)
                print(f"should_release={str(plan.should_release).lower()}")
                print(f"base_tag={plan.base_tag}")
                print(f"next_tag={plan.next_tag}")
                print(f"next_version={plan.next_version}")
                print(f"next_version_code={plan.next_version_code}")
                print(f"next_extension_version={plan.next_extension_version}")
            return 0

        result = prepare_release(
            root,
            base_tag=args.base_tag,
            head_ref=args.head,
            dry_run=args.dry_run,
            custom_notes=args.notes,
            keep_notes=args.keep_notes,
        )
        if args.json:
            print(json.dumps(result.to_dict(), indent=2))
        else:
            print(result.plan.reason)
            if result.modified_files:
                verb = "Would update" if result.dry_run else "Updated"
                print(f"{verb} {len(result.modified_files)} file(s):")
                for rel in result.modified_files:
                    print(f"  - {rel}")
        return 0
    except WeeklyReleaseError as err:
        print(f"error: {err}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
