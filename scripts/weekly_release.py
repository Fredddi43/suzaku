#!/usr/bin/env python3
"""Weekly release planner and lockstep version bumper for Suzaku.

Stdlib-only Python 3.9+ CLI for automated weekly releases across all platforms
and extensions:
  - Skips cleanly when no shipped product, packaging, extension, or store
    metadata files changed since the latest `vMAJOR.MINOR.PATCH` release tag.
  - When releasable changes exist, bumps all app versions and build numbers in
    lockstep (`Cargo.toml`, `Cargo.lock` workspace crates, `mobile/package.json`,
    `mobile/android/app/build.gradle.kts`, `mobile/ios/NitroUI.xcodeproj/project.pbxproj`,
    `extensions/safari-macos/SuzakuSafariMac.xcodeproj/project.pbxproj`,
    `extensions/browser/manifest.json` when browser extension sources changed,
    and per-surface Fastlane release notes/changelogs), then verifies agreement
    via `scripts/release_tool.py`.

Nothing here talks to the network, pushes git refs, or handles any secret.
Callers should fetch tags (`git fetch --tags origin`) before planning.
"""

from __future__ import annotations

import argparse
import dataclasses
import fnmatch
import json
import re
import subprocess
import sys
from pathlib import Path
from typing import Sequence

try:
    import tomllib  # Python 3.11+
except ModuleNotFoundError:  # pragma: no cover - Python 3.9/3.10 fallback
    tomllib = None  # type: ignore[assignment]

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import asc_appstore_prep  # noqa: E402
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
MV3_VERSION_RE = re.compile(r"^(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){1,3}$")

# Bounds compatible with WiX MSI (major/minor <= 255), Microsoft Store MSIX
# ((major + 1, minor, patch * 10) <= 65535 -> patch <= 6553), and Google Play versionCode.
MAX_WIX_MAJOR_MINOR = 255
MAX_MSIX_PATCH = 6553
MAX_PLAY_VERSION_CODE = 2_100_000_000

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
        "mobile/biome.json",
        "mobile/.gitignore",
        "scripts/weekly_release.py",
        "extensions/browser/package.json",
        "extensions/browser/package-lock.json",
    }
)

NON_SHIPPING_PATTERNS = (
    re.compile(r"^scripts/test_.*\.(?:py|mjs)$"),
    re.compile(r"^scripts/windows/test-.*\.ps1$"),
    re.compile(r"^mobile/scripts/(?:benchmark|simulator)-.*\.mjs$"),
    re.compile(r"^mobile/Modules/[^/]+/android/src/test/"),
    re.compile(r"^crates/[^/]+/(?:tests|benches|examples)/"),
)

DESKTOP_EXACT = frozenset(
    {
        CARGO_TOML,
        CARGO_LOCK,
        "rust-toolchain.toml",
        "scripts/windows_manifests.py",
        "scripts/release_tool.py",
        "scripts/sign_desktop_update.py",
        "scripts/check_macos_dmg.sh",
        "scripts/package_macos.sh",
        "scripts/homebrew_cask.py",
        "scripts/desktop-update-public.key",
    }
)

MOBILE_EXACT = frozenset(
    {
        "scripts/build_android_release.sh",
        "scripts/sign_android_apk.sh",
        "scripts/check_android_apk.sh",
        "scripts/deploy_testflight.sh",
        "scripts/build_ios_sideload.sh",
        "scripts/lib/ios_lane_lock.sh",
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

HOUSEKEEPING_SUBJECT_RE = re.compile(
    r"^(?:chore|docs|ci|test|tests|style|build|website)(?:\([^)]*\))?!?:"
    r"|^(?:feat|fix|refactor)\(release\):",
    re.IGNORECASE,
)

FORBIDDEN_TRADEMARK_RE = re.compile(
    r"\b(?:" + "|".join(re.escape(term) for term in asc_appstore_prep.FORBIDDEN_TRADEMARKS) + r")\b",
    re.IGNORECASE,
)

EXCLUDED_RELEASE_NOTE_TERMS_RE = re.compile(
    r"(?:handy|funscript|intiface|buttplug)",
    re.IGNORECASE,
)

APPLE_FORBIDDEN_PLATFORM_RE = re.compile(
    r"\b(?:android|windows|win32|ms\s+store|microsoft|play\s+store|google\s+play|"
    r"firefox|chrome|edge|linux|flatpak|appimage|scoop|winget|chocolatey|homebrew)\b",
    re.IGNORECASE,
)

ANDROID_FORBIDDEN_PLATFORM_RE = re.compile(
    r"\b(?:ios|iphone|ipad|ipados|testflight|app\s+store|safari|macos|xcode|windows|linux)\b",
    re.IGNORECASE,
)

SURFACE_COMMIT_PATHSPECS: dict[str, tuple[str, ...]] = {
    "ios": (
        "mobile/src",
        "mobile/ios",
        "mobile/Modules",
        "mobile/patches",
        "mobile/package.json",
        ":(exclude)mobile/Modules/*/android/**",
        ":(exclude)mobile/tests/**",
    ),
    "android": (
        "mobile/src",
        "mobile/android",
        "mobile/Modules",
        "mobile/patches",
        "mobile/package.json",
        ":(exclude)mobile/Modules/*/ios/**",
        ":(exclude)mobile/tests/**",
    ),
    "macos-safari": (
        "extensions/safari-macos",
        "extensions/browser",
        ":(exclude)extensions/browser/tests/**",
        ":(exclude)extensions/browser/README.md",
        ":(exclude)extensions/browser/package.json",
        ":(exclude)extensions/browser/package-lock.json",
    ),
}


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
    surface_commits: dict[str, tuple[str, ...]] = dataclasses.field(default_factory=dict)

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
            "surface_commits": {k: list(v) for k, v in self.surface_commits.items()},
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


def validate_release_bounds(version: str, version_code: int) -> None:
    major, minor, patch = parse_semver(version)
    if major > MAX_WIX_MAJOR_MINOR or minor > MAX_WIX_MAJOR_MINOR:
        raise WeeklyReleaseError(
            f"Version {version!r} exceeds WiX MSI major/minor limit ({MAX_WIX_MAJOR_MINOR})"
        )
    if patch > MAX_MSIX_PATCH:
        raise WeeklyReleaseError(
            f"Version {version!r} exceeds Microsoft Store MSIX patch limit ({MAX_MSIX_PATCH})"
        )
    if version_code < 1 or version_code > MAX_PLAY_VERSION_CODE:
        raise WeeklyReleaseError(
            f"versionCode {version_code} is outside Google Play bounds (1..{MAX_PLAY_VERSION_CODE})"
        )


def bump_patch(version: str) -> str:
    major, minor, patch = parse_semver(version)
    return f"{major}.{minor}.{patch + 1}"


def parse_mv3_version(version: str) -> tuple[int, ...]:
    cleaned = version.strip()
    if not MV3_VERSION_RE.fullmatch(cleaned):
        raise WeeklyReleaseError(f"Expected 2-to-4-part MV3 numeric version, got {version!r}")
    return tuple(int(part) for part in cleaned.split("."))


def bump_mv3_version(version: str) -> str:
    parts = list(parse_mv3_version(version))
    parts[-1] += 1
    return ".".join(str(p) for p in parts)


def _compare_mv3_versions(left: str, right: str) -> int:
    lp = parse_mv3_version(left)
    rp = parse_mv3_version(right)
    size = max(len(lp), len(rp))
    lp_pad = lp + (0,) * (size - len(lp))
    rp_pad = rp + (0,) * (size - len(rp))
    return (lp_pad > rp_pad) - (lp_pad < rp_pad)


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


def _git_ok(repo_root: Path, *args: str) -> bool:
    proc = subprocess.run(
        ["git", *args],
        cwd=str(repo_root),
        capture_output=True,
        check=False,
    )
    return proc.returncode == 0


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
    if any(pattern.search(p) for pattern in NON_SHIPPING_PATTERNS):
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
        if p in DESKTOP_EXACT or p.startswith(("crates/", "scripts/windows/", "scripts/linux/")):
            desktop.append(p)
        elif p in SAFARI_EXT_EXACT or p.startswith(("extensions/safari-macos/", "fastlane/metadata/macos-safari/")):
            safari_ext.append(p)
        elif p in BROWSER_EXT_EXACT or p.startswith("extensions/browser/"):
            browser_ext.append(p)
        elif p in MOBILE_EXACT or p.startswith(("mobile/", "fastlane/")):
            mobile.append(p)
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


def list_commit_subjects(
    repo_root: Path,
    base_ref: str,
    head_ref: str = "HEAD",
    pathspecs: Sequence[str] = (),
) -> list[str]:
    args = ["log", "--no-merges", "--pretty=format:%s", f"{base_ref}..{head_ref}"]
    if pathspecs:
        args.append("--")
        args.extend(pathspecs)
    raw = _git(repo_root, *args)
    return [line.strip() for line in raw.splitlines() if line.strip()]


def read_extension_version_text(manifest_text: str) -> str:
    try:
        parsed = json.loads(manifest_text)
    except json.JSONDecodeError as err:
        raise WeeklyReleaseError(f"{BROWSER_MANIFEST} is not valid JSON: {err}") from None
    version = str(parsed.get("version") or "").strip() if isinstance(parsed, dict) else ""
    parse_mv3_version(version)
    return version


def read_extension_version(repo_root: Path) -> str:
    path = repo_root / BROWSER_MANIFEST
    if not path.is_file():
        raise WeeklyReleaseError(f"Missing {BROWSER_MANIFEST}")
    return read_extension_version_text(path.read_text(encoding="utf-8"))


def _read_versions_from_ref(repo_root: Path, ref: str) -> tuple[dict[str, str], str]:
    cargo_text = _git(repo_root, "show", f"{ref}:{CARGO_TOML}")
    pbxproj_text = _git(repo_root, "show", f"{ref}:{IOS_PBXPROJ}")
    gradle_text = _git(repo_root, "show", f"{ref}:{GRADLE}")
    manifest_text = _git(repo_root, "show", f"{ref}:{BROWSER_MANIFEST}")
    try:
        version = release_tool.cargo_version(cargo_text)
        marketing_version = release_tool.pbxproj_setting(pbxproj_text, "MARKETING_VERSION")
        ios_build = release_tool.pbxproj_setting(pbxproj_text, "CURRENT_PROJECT_VERSION")
        version_name = release_tool.gradle_version_name(gradle_text)
        version_code = str(release_tool.gradle_version_code(gradle_text))
        release_tool.require(
            release_tool.VERSION_RE.fullmatch(version),
            f"version {version!r} is not MAJOR.MINOR.PATCH",
        )
        release_tool.require(
            version == marketing_version == version_name,
            f"the app versions disagree at {ref}: {CARGO_TOML} {version}, "
            f"MARKETING_VERSION {marketing_version}, versionName {version_name}",
        )
    except release_tool.ReleaseError as err:
        raise WeeklyReleaseError(str(err)) from None
    found = {
        "version": version,
        "marketing_version": marketing_version,
        "ios_build": ios_build,
        "version_name": version_name,
        "version_code": version_code,
    }
    return found, read_extension_version_text(manifest_text)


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
    actual_head_commit = _git(repo_root, "rev-parse", "HEAD^{commit}").strip()

    if not _git_ok(repo_root, "merge-base", "--is-ancestor", base_commit, head_commit):
        raise WeeklyReleaseError(f"Base tag {resolved_base} is not an ancestor of {head_ref}")

    if head_ref == "HEAD" or head_commit == actual_head_commit:
        try:
            current = release_tool.check_versions(repo_root)
        except release_tool.ReleaseError as err:
            raise WeeklyReleaseError(str(err)) from None
        current_ext_version = read_extension_version(repo_root)
    else:
        current, current_ext_version = _read_versions_from_ref(repo_root, head_ref)

    current_version = current["version"]
    current_version_code = int(current["version_code"])
    current_ios_build = int(current["ios_build"])

    base_version = resolved_base[1:]
    base_gradle = _git(repo_root, "show", f"{resolved_base}:{GRADLE}")
    base_version_code = release_tool.gradle_version_code(base_gradle)
    base_manifest = _git(repo_root, "show", f"{resolved_base}:{BROWSER_MANIFEST}")
    base_ext_version = read_extension_version_text(base_manifest)

    changed_paths = list_changed_paths(repo_root, resolved_base, head_ref)
    changes = classify_changes(changed_paths)
    commits = tuple(list_commit_subjects(repo_root, resolved_base, head_ref))
    surface_commits = {
        surface: tuple(list_commit_subjects(repo_root, resolved_base, head_ref, pathspecs))
        for surface, pathspecs in SURFACE_COMMIT_PATHSPECS.items()
    }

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
            surface_commits=surface_commits,
        )

    if parse_semver(current_version) > parse_semver(base_version):
        next_version = current_version
    else:
        next_version = bump_patch(base_version)
    next_tag = f"v{next_version}"
    if tag_exists(repo_root, next_tag):
        raise WeeklyReleaseError(f"Release tag {next_tag} already exists")

    # Idempotent: preserve an existing manual build-number bump above base_tag; otherwise bump +1.
    current_max_code = max(current_version_code, current_ios_build)
    if current_max_code > base_version_code:
        next_version_code = current_max_code
    else:
        next_version_code = base_version_code + 1

    validate_release_bounds(next_version, next_version_code)

    if changes.browser_extension_changed:
        if _compare_mv3_versions(current_ext_version, base_ext_version) > 0:
            next_ext_version = current_ext_version
        else:
            next_ext_version = bump_mv3_version(base_ext_version)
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
        surface_commits=surface_commits,
    )


# ---- Store-Compliant Release Notes Formatting ---------------------------------------------


def _clean_commit_subject(subject: str, *, store: str) -> str:
    text = subject.strip()
    if not text or HOUSEKEEPING_SUBJECT_RE.match(text):
        return ""
    # Strip trailing PR reference `(#123)` and conventional/subsystem prefix `feat(scope): ` / `db,desktop: `.
    text = re.sub(r"\s*\(#\d+\)\s*$", "", text)
    text = re.sub(r"^[a-zA-Z0-9_,-]+(?:\([^)]*\))?!?:\s*", "", text)
    text = re.sub(r"\s+", " ", text).strip()
    if not text:
        return ""
    if FORBIDDEN_TRADEMARK_RE.search(text):
        return ""
    if EXCLUDED_RELEASE_NOTE_TERMS_RE.search(text):
        return ""
    if store in ("ios", "macos-safari") and APPLE_FORBIDDEN_PLATFORM_RE.search(text):
        return ""
    if store == "android" and ANDROID_FORBIDDEN_PLATFORM_RE.search(text):
        return ""
    return text[0].upper() + text[1:]


def _fit_text_with_newline(text: str, max_chars: int) -> str:
    if max_chars < 2:
        raise WeeklyReleaseError(f"max_chars must be at least 2, got {max_chars}")
    cleaned = text.strip()
    if not cleaned:
        raise WeeklyReleaseError("Release notes text cannot be empty")
    limit = max_chars - 1
    if len(cleaned) <= limit:
        return cleaned + "\n"
    if limit <= 1:
        return cleaned[:limit] + "\n"
    return cleaned[: limit - 1].rstrip() + "…\n"


def format_release_notes(
    version: str,
    commits: Sequence[str],
    *,
    store: str,
    max_chars: int,
    fallback: str,
) -> str:
    if max_chars < 2:
        raise WeeklyReleaseError(f"max_chars must be at least 2, got {max_chars}")
    header = f"Suzaku {version} update:"
    bullets: list[str] = []
    seen: set[str] = set()
    for raw in commits:
        cleaned = _clean_commit_subject(raw, store=store)
        if not cleaned:
            continue
        key = cleaned.lower()
        if key in seen:
            continue
        seen.add(key)
        bullets.append(f"- {cleaned}")

    if not bullets:
        return _fit_text_with_newline(fallback, max_chars)

    limit = max_chars - 1
    lines = [header, ""]
    for bullet in bullets:
        candidate = "\n".join(lines + [bullet])
        if len(candidate) > limit:
            break
        lines.append(bullet)

    if len(lines) <= 2:
        # Even the first bullet did not fit alongside the header; fall back cleanly within limit.
        room = limit - len(header) - 2
        if room >= 12:
            truncated = bullets[0][: room - 1].rstrip() + "…"
            return f"{header}\n\n{truncated}\n"
        return _fit_text_with_newline(fallback, max_chars)

    return "\n".join(lines) + "\n"


# ---- Surgical File Updaters ---------------------------------------------------------------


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


def _strip_toml_comments(text: str) -> str:
    out_lines: list[str] = []
    for line in text.splitlines():
        in_str = False
        escaped = False
        cut = len(line)
        for idx, ch in enumerate(line):
            if escaped:
                escaped = False
                continue
            if ch == "\\" and in_str:
                escaped = True
            elif ch == '"':
                in_str = not in_str
            elif ch == "#" and not in_str:
                cut = idx
                break
        out_lines.append(line[:cut])
    return "\n".join(out_lines)


def _expand_workspace_members(repo_root: Path, patterns: Sequence[str], excludes: Sequence[str]) -> list[str]:
    expanded: list[str] = []
    for pat in patterns:
        if any(ch in pat for ch in "*?["):
            for candidate in sorted(repo_root.glob(pat)):
                if candidate.is_dir() and (candidate / "Cargo.toml").is_file():
                    rel = candidate.relative_to(repo_root).as_posix()
                    expanded.append(rel)
        else:
            expanded.append(normalize_rel_path(pat))

    filtered: list[str] = []
    for rel in expanded:
        if any(fnmatch.fnmatch(rel, normalize_rel_path(ex)) for ex in excludes):
            continue
        if rel not in filtered:
            filtered.append(rel)
    return filtered


def read_workspace_member_names(repo_root: Path) -> set[str]:
    cargo_text = (repo_root / CARGO_TOML).read_text(encoding="utf-8")
    if tomllib is not None:
        root_data = tomllib.loads(cargo_text)
        ws = root_data.get("workspace")
        if not isinstance(ws, dict):
            raise WeeklyReleaseError(f"{CARGO_TOML} has no [workspace] section")
        raw_members = ws.get("members") or []
        raw_excludes = ws.get("exclude") or []
        if not isinstance(raw_members, list) or not raw_members:
            raise WeeklyReleaseError(f"{CARGO_TOML} workspace members list is empty")
        member_dirs = _expand_workspace_members(
            repo_root,
            [str(m) for m in raw_members],
            [str(e) for e in raw_excludes] if isinstance(raw_excludes, list) else (),
        )
    else:
        uncommented = _strip_toml_comments(cargo_text)
        ws_match = re.search(r"^\[workspace\]\s*$(.*?)(?=^\[|\Z)", uncommented, re.M | re.S)
        if not ws_match:
            raise WeeklyReleaseError(f"{CARGO_TOML} has no [workspace] section")
        members_match = re.search(r"members\s*=\s*\[(.*?)\]", ws_match.group(1), re.S)
        if not members_match:
            raise WeeklyReleaseError(f"{CARGO_TOML} has no workspace members list")
        raw_members = re.findall(r'"([^"]+)"', members_match.group(1))
        excludes_match = re.search(r"exclude\s*=\s*\[(.*?)\]", ws_match.group(1), re.S)
        raw_excludes = re.findall(r'"([^"]+)"', excludes_match.group(1)) if excludes_match else []
        member_dirs = _expand_workspace_members(repo_root, raw_members, raw_excludes)

    if not member_dirs:
        raise WeeklyReleaseError(f"{CARGO_TOML} workspace members list resolved to 0 crates")

    names: set[str] = set()
    for rel in member_dirs:
        member_toml = repo_root / rel / "Cargo.toml"
        if not member_toml.is_file():
            raise WeeklyReleaseError(f"Workspace member manifest missing: {rel}/Cargo.toml")
        pkg_text = member_toml.read_text(encoding="utf-8")
        if tomllib is not None:
            pkg_data = tomllib.loads(pkg_text)
            pkg = pkg_data.get("package")
            if not isinstance(pkg, dict) or not pkg.get("name"):
                raise WeeklyReleaseError(f"{rel}/Cargo.toml has no [package].name")
            ver = pkg.get("version")
            # Only bump crates that actually inherit `[workspace.package].version`.
            if isinstance(ver, dict) and ver.get("workspace") is True:
                names.add(str(pkg["name"]))
        else:
            uncommented_pkg = _strip_toml_comments(pkg_text)
            pkg_section = re.search(r"^\[package\]\s*$(.*?)(?=^\[|\Z)", uncommented_pkg, re.M | re.S)
            if not pkg_section:
                raise WeeklyReleaseError(f"{rel}/Cargo.toml has no [package] section")
            name_match = re.search(r'^name\s*=\s*"([^"]+)"', pkg_section.group(1), re.M)
            if not name_match:
                raise WeeklyReleaseError(f"{rel}/Cargo.toml has no package name")
            inherits = re.search(r"^version\.workspace\s*=\s*true\b", pkg_section.group(1), re.M) or re.search(
                r"^version\s*=\s*\{\s*workspace\s*=\s*true\s*\}", pkg_section.group(1), re.M
            )
            if inherits:
                names.add(name_match.group(1))
    return names


def update_cargo_lock_versions(text: str, member_names: set[str], new_version: str) -> str:
    # Split preserving exact [[package]] delimiters so formatting stays identical.
    parts = re.split(r"(?=^\[\[package\]\]\s*$)", text, flags=re.M)
    old_versions: dict[str, str] = {}
    out: list[str] = []

    for block in parts:
        if not block.startswith("[[package]]"):
            out.append(block)
            continue
        name_match = re.search(r'^name\s*=\s*"([^"]+)"', block, re.M)
        has_source = re.search(r"^source\s*=", block, re.M) is not None
        if name_match and name_match.group(1) in member_names and not has_source:
            crate_name = name_match.group(1)
            ver_matches = list(re.finditer(r'^(version\s*=\s*")([^"]+)(")', block, re.M))
            if len(ver_matches) != 1:
                raise WeeklyReleaseError(
                    f"Expected 1 version line for workspace crate {crate_name} in {CARGO_LOCK}"
                )
            vm = ver_matches[0]
            old_versions[crate_name] = vm.group(2)
            block = block[: vm.start(2)] + new_version + block[vm.end(2) :]
        out.append(block)

    missing = sorted(member_names - set(old_versions))
    if missing:
        raise WeeklyReleaseError(
            f"Workspace crate(s) missing from {CARGO_LOCK}: {', '.join(missing)}"
        )

    # Also update version-disambiguated dependency references (`"member <old_version>"`)
    # inside any package's `dependencies = [...]` block if Cargo emitted them.
    def _rewrite_deps(block: str) -> str:
        deps_match = re.search(r"(^dependencies\s*=\s*\[)(.*?)(\n\])", block, re.M | re.S)
        if not deps_match:
            return block
        deps_body = deps_match.group(2)
        for crate_name, old_ver in old_versions.items():
            if old_ver == new_version:
                continue
            deps_body = deps_body.replace(
                f'"{crate_name} {old_ver}"',
                f'"{crate_name} {new_version}"',
            )
        return block[: deps_match.start(2)] + deps_body + block[deps_match.end(2) :]

    return "".join(_rewrite_deps(block) if block.startswith("[[package]]") else block for block in out)


def update_json_version(text: str, new_version: str, label: str) -> str:
    data = json.loads(text)
    if not isinstance(data, dict) or "version" not in data:
        raise WeeklyReleaseError(f"{label} has no top-level version field")
    old_version = str(data["version"])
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
    head_commit = _git(repo_root, "rev-parse", f"{head_ref}^{{commit}}").strip()
    actual_head = _git(repo_root, "rev-parse", "HEAD^{commit}").strip()
    if head_commit != actual_head:
        raise WeeklyReleaseError(
            f"prepare only operates on the checked-out HEAD ({actual_head[:8]}), "
            f"got --head {head_ref!r} ({head_commit[:8]})"
        )

    if custom_notes is not None and not custom_notes.strip():
        raise WeeklyReleaseError("--notes cannot be empty or whitespace-only")

    plan = plan_release(repo_root, base_tag=base_tag, head_ref="HEAD")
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
    if custom_notes is not None:
        android_notes = _fit_text_with_newline(custom_notes, ANDROID_CHANGELOG_MAX_CHARS)
        ios_notes = _fit_text_with_newline(custom_notes, APPLE_RELEASE_NOTES_MAX_CHARS)
        safari_notes = _fit_text_with_newline(custom_notes, APPLE_RELEASE_NOTES_MAX_CHARS)
    else:
        android_notes = format_release_notes(
            plan.next_version,
            plan.surface_commits.get("android", ()),
            store="android",
            max_chars=ANDROID_CHANGELOG_MAX_CHARS,
            fallback=f"Keeps Suzaku for Android in sync with Suzaku Desktop {plan.next_version}.",
        )
        ios_notes = format_release_notes(
            plan.next_version,
            plan.surface_commits.get("ios", ()),
            store="ios",
            max_chars=APPLE_RELEASE_NOTES_MAX_CHARS,
            fallback=f"Bug fixes and reliability improvements for Suzaku {plan.next_version}.",
        )
        safari_notes = format_release_notes(
            plan.next_version,
            plan.surface_commits.get("macos-safari", ()),
            store="macos-safari",
            max_chars=APPLE_RELEASE_NOTES_MAX_CHARS,
            fallback=f"Bug fixes and compatibility improvements for Suzaku Clipper {plan.next_version}.",
        )

    if not keep_notes:
        stage(android_changelog_rel, android_notes)
        if (repo_root / IOS_RELEASE_NOTES).is_file():
            stage(IOS_RELEASE_NOTES, ios_notes)
        if (repo_root / MACOS_SAFARI_RELEASE_NOTES).is_file():
            stage(MACOS_SAFARI_RELEASE_NOTES, safari_notes)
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
    prep_cmd.add_argument("--head", default="HEAD", help="Target git ref (must match checked-out HEAD)")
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
