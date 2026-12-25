#!/usr/bin/env python3
"""Repeatable iOS App Store Connect preparation, preflight, and submission CLI.

Wraps the Homebrew `asc` CLI (7.1.0+) using only the Python 3 standard library.
Run on the authenticated macOS host (`PATH=/opt/homebrew/bin:$PATH`) or run
offline checks (`--preflight --offline --skip-url-check`, `--dry-run`) anywhere.

Examples:
  python3 scripts/asc_appstore_prep.py --preflight --offline --skip-url-check
  python3 scripts/asc_appstore_prep.py --push-metadata --sync-version --dry-run
  python3 scripts/asc_appstore_prep.py --push-screenshots --dir ./screenshots --dry-run
  python3 scripts/asc_appstore_prep.py --attach-build 42 --dry-run
  python3 scripts/asc_appstore_prep.py --submit --confirm
"""

from __future__ import annotations

import argparse
import dataclasses
from decimal import Decimal, InvalidOperation
import json
import os
import plistlib
import re
import shlex
import struct
import subprocess
import sys
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any, Callable, Mapping, Sequence

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_METADATA_DIR = REPO_ROOT / "fastlane" / "metadata" / "ios"
DEFAULT_PBXPROJ = REPO_ROOT / "mobile" / "ios" / "NitroUI.xcodeproj" / "project.pbxproj"
DEFAULT_APP_PRIVACY_MANIFEST = REPO_ROOT / "mobile" / "ios" / "NitroUI" / "PrivacyInfo.xcprivacy"
DEFAULT_SHARE_PRIVACY_MANIFEST = REPO_ROOT / "mobile" / "ios" / "SuzakuShare" / "PrivacyInfo.xcprivacy"
DEFAULT_SAFARI_PRIVACY_MANIFEST = REPO_ROOT / "mobile" / "ios" / "SuzakuSafari" / "PrivacyInfo.xcprivacy"

# Live App Store Connect identifiers verified 2026-12-26 via `asc 7.1.0`.
DEFAULT_APP_ID = "6844010636"
DEFAULT_BUNDLE_ID = "com.lipphardt.suzaku"
DEFAULT_SHARE_BUNDLE_ID = "com.lipphardt.suzaku.share"
DEFAULT_SAFARI_BUNDLE_ID = "com.lipphardt.suzaku.safari"
DEFAULT_VERSION_ID = "f663a953-b63f-460f-8bbd-a3ff0495be13"
DEFAULT_APP_INFO_ID = "551c6b7c-5a8b-42b5-bc19-33765256229b"
DEFAULT_APP_INFO_LOC_ID = "2c8c2bc3-7a18-4ca1-8e23-4bb17ccc47ec"
DEFAULT_VERSION_LOC_ID = "1622d8ad-d4c1-4a80-bd24-26b6f43ad994"
DEFAULT_LOCALE = "en-US"
DEFAULT_PRIMARY_CATEGORY = "GRAPHICS_AND_DESIGN"
DEFAULT_SECONDARY_CATEGORY = "PRODUCTIVITY"
DEFAULT_CONTENT_RIGHTS = "DOES_NOT_USE_THIRD_PARTY_CONTENT"
DEFAULT_BASE_TERRITORY = "US"
DEFAULT_PRICE_USD = "3.99"
DEFAULT_RELEASE_TYPE = "MANUAL"
VALID_RELEASE_TYPES = ("MANUAL", "AFTER_APPROVAL")
DEFAULT_EXCLUDED_TERRITORIES = ("CHN",)

EDITABLE_VERSION_STATES = frozenset(
    {
        "PREPARE_FOR_SUBMISSION",
        "DEVELOPER_REJECTED",
        "REJECTED",
        "METADATA_REJECTED",
        "INVALID_BINARY",
    }
)

BLOCKING_SUBMISSION_STATES = frozenset(
    {
        "WAITING_FOR_REVIEW",
        "IN_REVIEW",
        "UNRESOLVED_ISSUES",
        "COMPLETING",
        "CANCELING",
    }
)

METADATA_LIMITS: dict[str, int] = {
    "name": 30,
    "subtitle": 30,
    "promotional_text": 170,
    "description": 4000,
    "keywords": 100,
    "release_notes": 4000,
    "copyright": 200,
    "review_notes": 4000,
}

# Competitor trademarks must never appear in App Store listing copy or keywords.
FORBIDDEN_TRADEMARKS = (
    "eagle",
    "pureref",
    "lightroom",
    "pinterest",
    "adobe",
    "photoshop",
    "billfish",
    "allusion",
    "hydrus",
)

# Exact pixel sizes accepted by App Store Connect (`asc screenshots sizes --all`).
IPHONE_69_SIZES: frozenset[tuple[int, int]] = frozenset(
    {
        (1290, 2796),
        (2796, 1290),
        (1320, 2868),
        (2868, 1320),
        (1260, 2736),
        (2736, 1260),
    }
)
IPAD_13_SIZES: frozenset[tuple[int, int]] = frozenset(
    {
        (2064, 2752),
        (2752, 2064),
        (2048, 2732),
        (2732, 2048),
    }
)
MAX_SCREENSHOTS_PER_SET = 10

SUPPORTED_IMAGE_SUFFIXES = frozenset({".png", ".jpg", ".jpeg"})


class PrepError(RuntimeError):
    """Raised when validation or an `asc` command fails."""


@dataclasses.dataclass(frozen=True)
class CommandSpec:
    """One deterministic `asc` invocation."""

    label: str
    argv: tuple[str, ...]

    def format_shell(self) -> str:
        return " ".join(shlex.quote(arg) for arg in self.argv)


@dataclasses.dataclass(frozen=True)
class XcodeProjectInfo:
    marketing_version: str
    targeted_device_families: tuple[str, ...]
    suzaku_share_privacy_wired: bool
    suzaku_safari_privacy_wired: bool = False
    issues: tuple[str, ...] = ()


@dataclasses.dataclass(frozen=True)
class IOSMetadata:
    locale: str
    name: str
    subtitle: str
    promotional_text: str
    description: str
    keywords: str
    release_notes: str
    support_url: str
    marketing_url: str
    privacy_url: str
    copyright: str
    review_notes: str


@dataclasses.dataclass(frozen=True)
class ImageInfo:
    path: Path
    fmt: str
    width: int
    height: int
    has_alpha: bool


@dataclasses.dataclass(frozen=True)
class ScreenshotPlan:
    iphone_69: tuple[ImageInfo, ...]
    ipad_13: tuple[ImageInfo, ...]
    issues: tuple[str, ...]


@dataclasses.dataclass(frozen=True)
class PreflightResult:
    blocking: tuple[str, ...]
    warnings: tuple[str, ...]
    info: tuple[str, ...]
    attached_build_id: str | None = None
    attached_build_state: str | None = None

    @property
    def ok(self) -> bool:
        return not self.blocking


# ---------------------------------------------------------------------------
# Xcode & Privacy Manifest Validation
# ---------------------------------------------------------------------------


def read_xcode_project_info(pbxproj_path: Path = DEFAULT_PBXPROJ) -> XcodeProjectInfo:
    """Parse `project.pbxproj` for MARKETING_VERSION, device families, and extension privacy wiring."""
    issues: list[str] = []
    if not pbxproj_path.is_file():
        return XcodeProjectInfo(
            marketing_version="",
            targeted_device_families=(),
            suzaku_share_privacy_wired=False,
            suzaku_safari_privacy_wired=False,
            issues=(f"Xcode project file not found: {pbxproj_path}",),
        )

    text = pbxproj_path.read_text(encoding="utf-8")

    if not _check_pbxproj_balanced(text):
        issues.append("project.pbxproj has unbalanced braces or parentheses")

    obj_ids = re.findall(r"^\t\t([0-9A-F]{24})\b[^=\n]*=", text, flags=re.MULTILINE)
    seen: set[str] = set()
    dupes: set[str] = set()
    for oid in obj_ids:
        if oid in seen:
            dupes.add(oid)
        seen.add(oid)
    if dupes:
        issues.append(f"project.pbxproj has duplicate object IDs: {', '.join(sorted(dupes))}")

    versions = [
        m.group(1).strip().strip('"')
        for m in re.finditer(r"^\s*MARKETING_VERSION\s*=\s*([^;\n]+);", text, flags=re.MULTILINE)
    ]
    unique_versions = sorted(set(versions))
    if not unique_versions:
        issues.append("No MARKETING_VERSION found in project.pbxproj")
        marketing_version = ""
    elif len(unique_versions) > 1:
        issues.append(
            f"MARKETING_VERSION differs across build configurations: {', '.join(unique_versions)}"
        )
        marketing_version = unique_versions[0]
    else:
        marketing_version = unique_versions[0]

    families: set[str] = set()
    for match in re.finditer(
        r"^\s*TARGETED_DEVICE_FAMILY\s*=\s*\"?([0-9,\s]+)\"?\s*;", text, flags=re.MULTILINE
    ):
        for token in match.group(1).split(","):
            tok = token.strip()
            if tok:
                families.add(tok)

    share_wired = _verify_target_privacy_wiring(
        text, "SuzakuShare", "SuzakuShare/PrivacyInfo.xcprivacy", issues
    )
    safari_wired = _verify_target_privacy_wiring(
        text, "SuzakuSafari", "SuzakuSafari/PrivacyInfo.xcprivacy", issues
    )

    return XcodeProjectInfo(
        marketing_version=marketing_version,
        targeted_device_families=tuple(sorted(families)),
        suzaku_share_privacy_wired=share_wired,
        suzaku_safari_privacy_wired=safari_wired,
        issues=tuple(issues),
    )


def _check_pbxproj_balanced(text: str) -> bool:
    """Verify `{}` and `()` balance in an OpenStep pbxproj while skipping comments and quotes."""
    stack: list[str] = []
    i = 0
    n = len(text)
    in_string = False
    in_line_comment = False
    in_block_comment = False
    while i < n:
        ch = text[i]
        nxt = text[i + 1] if i + 1 < n else ""
        if in_line_comment:
            if ch == "\n":
                in_line_comment = False
            i += 1
            continue
        if in_block_comment:
            if ch == "*" and nxt == "/":
                in_block_comment = False
                i += 2
                continue
            i += 1
            continue
        if in_string:
            if ch == "\\" and i + 1 < n:
                i += 2
                continue
            if ch == '"':
                in_string = False
            i += 1
            continue
        if ch == "/" and nxt == "/":
            in_line_comment = True
            i += 2
            continue
        if ch == "/" and nxt == "*":
            in_block_comment = True
            i += 2
            continue
        if ch == '"':
            in_string = True
            i += 1
            continue
        if ch in "{(":
            stack.append(ch)
        elif ch == "}":
            if not stack or stack.pop() != "{":
                return False
        elif ch == ")":
            if not stack or stack.pop() != "(":
                return False
        i += 1
    return not stack and not in_string and not in_block_comment


def _verify_target_privacy_wiring(
    text: str,
    target_name: str,
    manifest_rel_path: str,
    issues: list[str],
) -> bool:
    escaped_path = re.escape(manifest_rel_path)
    file_ref_match = re.search(
        rf"([0-9A-F]{{24}})(?:\s*/\*[^*]*\*/)?\s*=\s*\{{[^}}]*isa\s*=\s*PBXFileReference;[^}}]*path\s*=\s*\"?{escaped_path}\"?;[^}}]*\}};",
        text,
        flags=re.DOTALL,
    )
    if not file_ref_match:
        issues.append(f"{manifest_rel_path} is missing a PBXFileReference in project.pbxproj")
        return False
    file_ref_id = file_ref_match.group(1)

    build_file_match = re.search(
        rf"([0-9A-F]{{24}})(?:\s*/\*[^*]*\*/)?\s*=\s*\{{[^}}]*isa\s*=\s*PBXBuildFile;[^}}]*fileRef\s*=\s*{file_ref_id}\b[^}}]*\}};",
        text,
        flags=re.DOTALL,
    )
    if not build_file_match:
        issues.append(f"{manifest_rel_path} is missing a PBXBuildFile in project.pbxproj")
        return False
    build_file_id = build_file_match.group(1)

    resources_phase_match = re.search(
        rf"([0-9A-F]{{24}})(?:\s*/\*[^*]*\*/)?\s*=\s*\{{[^}}]*isa\s*=\s*PBXResourcesBuildPhase;[^}}]*files\s*=\s*\([^)]*\b{build_file_id}\b[^)]*\);[^}}]*\}};",
        text,
        flags=re.DOTALL,
    )
    if not resources_phase_match:
        issues.append(
            f"{manifest_rel_path} is not listed in a PBXResourcesBuildPhase in project.pbxproj"
        )
        return False
    resources_phase_id = resources_phase_match.group(1)

    escaped_target = re.escape(target_name)
    target_match = re.search(
        rf"([0-9A-F]{{24}})(?:\s*/\*[^*]*\*/)?\s*=\s*\{{[^}}]*isa\s*=\s*PBXNativeTarget;[^}}]*buildPhases\s*=\s*\(([^)]*)\);[^}}]*name\s*=\s*\"?{escaped_target}\"?;[^}}]*\}};",
        text,
        flags=re.DOTALL,
    )
    if not target_match:
        issues.append(f"{target_name} PBXNativeTarget not found in project.pbxproj")
        return False
    if resources_phase_id not in target_match.group(2):
        issues.append(
            f"{target_name} target buildPhases does not include Resources phase {resources_phase_id}"
        )
        return False
    return True


def validate_privacy_manifest(
    path: Path,
    *,
    required_categories: Sequence[str] = (),
) -> tuple[str, ...]:
    """Validate an Apple `PrivacyInfo.xcprivacy` XML property list."""
    issues: list[str] = []
    if not path.is_file():
        return (f"Privacy manifest missing: {path}",)
    try:
        data = plistlib.loads(path.read_bytes())
    except Exception as exc:
        return (f"Privacy manifest {path} is not valid plist XML: {exc}",)

    if not isinstance(data, dict):
        return (f"Privacy manifest {path} root must be a <dict>",)

    if data.get("NSPrivacyTracking") is not False:
        issues.append(f"{path}: NSPrivacyTracking must be false")
    if data.get("NSPrivacyTrackingDomains") != []:
        issues.append(f"{path}: NSPrivacyTrackingDomains must be an empty array")
    if data.get("NSPrivacyCollectedDataTypes") != []:
        issues.append(f"{path}: NSPrivacyCollectedDataTypes must be an empty array")

    api_types = data.get("NSPrivacyAccessedAPITypes")
    if not isinstance(api_types, list):
        issues.append(f"{path}: NSPrivacyAccessedAPITypes must be an array")
        return tuple(issues)

    found_categories: set[str] = set()
    for idx, entry in enumerate(api_types):
        if not isinstance(entry, dict):
            issues.append(f"{path}: NSPrivacyAccessedAPITypes[{idx}] must be a dict")
            continue
        category = entry.get("NSPrivacyAccessedAPIType")
        reasons = entry.get("NSPrivacyAccessedAPITypeReasons")
        if not isinstance(category, str) or not category.startswith("NSPrivacyAccessedAPICategory"):
            issues.append(f"{path}: invalid NSPrivacyAccessedAPIType at index {idx}: {category!r}")
        else:
            found_categories.add(category)
        if not isinstance(reasons, list) or not reasons or not all(
            isinstance(r, str) and r.strip() for r in reasons
        ):
            issues.append(f"{path}: invalid NSPrivacyAccessedAPITypeReasons at index {idx}")

    for expected in required_categories:
        if expected not in found_categories:
            issues.append(f"{path}: missing expected Required Reason API category {expected}")

    return tuple(issues)


# ---------------------------------------------------------------------------
# Metadata Loading & Validation
# ---------------------------------------------------------------------------


def _read_text_file(path: Path) -> str:
    if not path.is_file():
        return ""
    return path.read_text(encoding="utf-8").strip()


def load_ios_metadata(
    metadata_dir: Path = DEFAULT_METADATA_DIR,
    locale: str = DEFAULT_LOCALE,
) -> IOSMetadata:
    loc_dir = metadata_dir / locale
    return IOSMetadata(
        locale=locale,
        name=_read_text_file(loc_dir / "name.txt"),
        subtitle=_read_text_file(loc_dir / "subtitle.txt"),
        promotional_text=_read_text_file(loc_dir / "promotional_text.txt"),
        description=_read_text_file(loc_dir / "description.txt"),
        keywords=_read_text_file(loc_dir / "keywords.txt"),
        release_notes=_read_text_file(loc_dir / "release_notes.txt"),
        support_url=_read_text_file(loc_dir / "support_url.txt"),
        marketing_url=_read_text_file(loc_dir / "marketing_url.txt"),
        privacy_url=_read_text_file(loc_dir / "privacy_url.txt"),
        copyright=_read_text_file(metadata_dir / "copyright.txt"),
        review_notes=_read_text_file(metadata_dir / "review_information" / "notes.txt"),
    )


def _find_forbidden_trademarks(text: str) -> list[str]:
    lowered = text.lower()
    hits: list[str] = []
    for brand in FORBIDDEN_TRADEMARKS:
        if re.search(rf"(?<![a-z0-9]){re.escape(brand)}(?![a-z0-9])", lowered):
            hits.append(brand)
    return hits


def validate_ios_metadata(meta: IOSMetadata) -> tuple[str, ...]:
    """Check presence, Apple character limits, formatting, URLs, and trademark hygiene."""
    issues: list[str] = []

    required_fields = (
        ("name", meta.name),
        ("subtitle", meta.subtitle),
        ("promotional_text", meta.promotional_text),
        ("description", meta.description),
        ("keywords", meta.keywords),
        ("release_notes", meta.release_notes),
        ("support_url", meta.support_url),
        ("marketing_url", meta.marketing_url),
        ("privacy_url", meta.privacy_url),
        ("copyright", meta.copyright),
        ("review_notes", meta.review_notes),
    )
    for field_name, value in required_fields:
        if not value:
            issues.append(f"Metadata field '{field_name}' is missing or empty")

    for field_name, limit in METADATA_LIMITS.items():
        value = getattr(meta, field_name)
        if len(value) > limit:
            issues.append(
                f"Metadata field '{field_name}' is {len(value)} chars (limit {limit})"
            )

    for single_line in ("name", "subtitle", "keywords", "copyright", "support_url", "marketing_url", "privacy_url"):
        value = getattr(meta, single_line)
        if "\n" in value or "\r" in value:
            issues.append(f"Metadata field '{single_line}' must be a single line")

    if meta.keywords:
        if ", " in meta.keywords or " ," in meta.keywords:
            issues.append("Metadata field 'keywords' must not contain spaces around commas")
        tokens = meta.keywords.split(",")
        if any(not tok.strip() for tok in tokens):
            issues.append("Metadata field 'keywords' contains an empty comma-separated entry")
        lowered_tokens = [tok.strip().lower() for tok in tokens if tok.strip()]
        if len(lowered_tokens) != len(set(lowered_tokens)):
            issues.append("Metadata field 'keywords' contains duplicate keywords")

    for url_field in ("support_url", "marketing_url", "privacy_url"):
        url = getattr(meta, url_field)
        if url and not url.startswith("https://"):
            issues.append(f"Metadata field '{url_field}' must use https:// (got {url!r})")

    for field_name in ("name", "subtitle", "promotional_text", "keywords", "description"):
        hits = _find_forbidden_trademarks(getattr(meta, field_name))
        if hits:
            issues.append(
                f"Metadata field '{field_name}' contains forbidden competitor trademark(s): {', '.join(hits)}"
            )

    return tuple(issues)


# ---------------------------------------------------------------------------
# Pure-Stdlib Screenshot Dimension & Alpha Validation
# ---------------------------------------------------------------------------


def read_image_info(path: Path) -> ImageInfo:
    """Read dimensions and transparency status of a PNG or JPEG without third-party libraries."""
    data = path.read_bytes()
    if data[:8] == b"\x89PNG\r\n\x1a\n":
        if len(data) < 26 or data[12:16] != b"IHDR":
            raise PrepError(f"Corrupt PNG header: {path}")
        width, height = struct.unpack(">II", data[16:24])
        color_type = data[25]
        # PNG color types 4 (grayscale+alpha) and 6 (RGBA) carry an alpha channel;
        # a `tRNS` chunk adds transparency to indexed, grayscale, or RGB PNGs.
        has_trns = False
        offset = 8
        n = len(data)
        while offset + 12 <= n:
            chunk_len = struct.unpack(">I", data[offset : offset + 4])[0]
            chunk_type = data[offset + 4 : offset + 8]
            if chunk_type == b"tRNS":
                has_trns = True
                break
            offset += 12 + chunk_len
            if chunk_type == b"IEND":
                break
        has_alpha = color_type in (4, 6) or has_trns
        return ImageInfo(path=path, fmt="PNG", width=width, height=height, has_alpha=has_alpha)

    if data[:2] == b"\xff\xd8":
        i = 2
        n = len(data)
        while i + 1 < n:
            if data[i] != 0xFF:
                i += 1
                continue
            while i < n and data[i] == 0xFF:
                i += 1
            if i >= n:
                break
            marker = data[i]
            i += 1
            if marker in (0xD8, 0xD9) or (0xD0 <= marker <= 0xD7) or marker == 0x01:
                continue
            if i + 2 > n:
                break
            seg_len = struct.unpack(">H", data[i : i + 2])[0]
            if seg_len < 2 or i + seg_len > n:
                break
            # SOF0..SOF15 excluding DHT (0xC4), JPG (0xC8), DAC (0xCC).
            if 0xC0 <= marker <= 0xCF and marker not in (0xC4, 0xC8, 0xCC):
                if seg_len < 7:
                    break
                height, width = struct.unpack(">HH", data[i + 3 : i + 7])
                return ImageInfo(path=path, fmt="JPEG", width=width, height=height, has_alpha=False)
            i += seg_len
        raise PrepError(f"Could not read JPEG SOF dimensions: {path}")

    raise PrepError(f"Unsupported screenshot format (expected PNG or JPEG): {path}")


def collect_and_validate_screenshots(
    directory: Path,
    *,
    require_ipad: bool = True,
) -> ScreenshotPlan:
    """Scan a directory and validate screenshots against iPhone 6.9" and iPad 13" specs."""
    issues: list[str] = []
    iphone: list[ImageInfo] = []
    ipad: list[ImageInfo] = []

    if not directory.is_dir():
        return ScreenshotPlan((), (), (f"Screenshots directory does not exist: {directory}",))

    files = sorted(
        p for p in directory.rglob("*") if p.is_file() and p.suffix.lower() in SUPPORTED_IMAGE_SUFFIXES
    )
    if not files:
        return ScreenshotPlan((), (), (f"No PNG/JPEG screenshots found in {directory}",))

    for file_path in files:
        try:
            info = read_image_info(file_path)
        except PrepError as exc:
            issues.append(str(exc))
            continue

        if info.has_alpha:
            issues.append(
                f"{file_path.name}: PNG has transparency/alpha channel (App Store Connect requires opaque RGB screenshots)"
            )

        dims = (info.width, info.height)
        if dims in IPHONE_69_SIZES:
            iphone.append(info)
        elif dims in IPAD_13_SIZES:
            ipad.append(info)
        else:
            issues.append(
                f"{file_path.name}: unsupported dimensions {info.width}x{info.height} "
                f"(expected iPhone 6.9\" 1290x2796/1320x2868/1260x2736 or iPad 13\" 2064x2752/2048x2732)"
            )

    if not iphone:
        issues.append('Missing required iPhone 6.9" screenshots (1290x2796 or 1320x2868)')
    elif len(iphone) > MAX_SCREENSHOTS_PER_SET:
        issues.append(
            f'Too many iPhone 6.9" screenshots: {len(iphone)} (limit {MAX_SCREENSHOTS_PER_SET})'
        )

    if require_ipad and not ipad:
        issues.append(
            'Missing required iPad 13" screenshots (2064x2752 or 2048x2732; required for TARGETED_DEVICE_FAMILY="1,2")'
        )
    elif len(ipad) > MAX_SCREENSHOTS_PER_SET:
        issues.append(
            f'Too many iPad 13" screenshots: {len(ipad)} (limit {MAX_SCREENSHOTS_PER_SET})'
        )

    return ScreenshotPlan(tuple(iphone), tuple(ipad), tuple(issues))


# ---------------------------------------------------------------------------
# Live URL Reachability Check
# ---------------------------------------------------------------------------


def check_url_http_200(url: str, timeout: float = 10.0) -> tuple[bool, str]:
    """Check that `url` returns HTTP 200 (HEAD, falling back to GET on 405/501)."""
    headers = {"User-Agent": "Suzaku-AppStore-Preflight/1.0"}
    for method in ("HEAD", "GET"):
        req = urllib.request.Request(url, method=method, headers=headers)
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                status = getattr(resp, "status", resp.getcode())
                if status == 200:
                    return True, f"HTTP {status}"
                return False, f"HTTP {status}"
        except urllib.error.HTTPError as exc:
            if method == "HEAD" and exc.code in (405, 501):
                continue
            return False, f"HTTP {exc.code}"
        except Exception as exc:
            return False, str(exc)
    return False, "No response"


# ---------------------------------------------------------------------------
# `asc` Command Builders & Subprocess Helpers
# ---------------------------------------------------------------------------


def validate_price_usd(raw: str) -> str:
    """Validate a positive USD price string (e.g. '3.99')."""
    cleaned = raw.strip()
    if not re.fullmatch(r"\d+(?:\.\d{1,2})?", cleaned):
        raise PrepError(f"--price must be a positive USD amount like 3.99 (got {raw!r})")
    try:
        amount = Decimal(cleaned)
    except InvalidOperation as exc:
        raise PrepError(f"--price is not a valid decimal: {raw!r}") from exc
    if amount <= 0:
        raise PrepError(f"--price must be greater than 0 (use --free for $0, got {raw!r})")
    return cleaned


def build_push_metadata_plan(
    *,
    meta: IOSMetadata,
    app_id: str = DEFAULT_APP_ID,
    version_id: str = DEFAULT_VERSION_ID,
    app_info_id: str = DEFAULT_APP_INFO_ID,
    app_info_loc_id: str = DEFAULT_APP_INFO_LOC_ID,
    version_loc_id: str = DEFAULT_VERSION_LOC_ID,
    sync_version: str | None = None,
    include_whats_new: bool = False,
    release_type: str = DEFAULT_RELEASE_TYPE,
    price: str | None = DEFAULT_PRICE_USD,
    free: bool = False,
    primary_category: str = DEFAULT_PRIMARY_CATEGORY,
    secondary_category: str = DEFAULT_SECONDARY_CATEGORY,
    content_rights: str = DEFAULT_CONTENT_RIGHTS,
    base_territory: str = DEFAULT_BASE_TERRITORY,
    excluded_territories: Sequence[str] = DEFAULT_EXCLUDED_TERRITORIES,
    contact_first_name: str = "",
    contact_last_name: str = "",
    contact_email: str = "",
    contact_phone: str = "",
) -> list[CommandSpec]:
    """Build the ordered list of `asc` commands to populate App Store listing metadata."""
    if release_type not in VALID_RELEASE_TYPES:
        raise PrepError(
            f"Invalid --release-type {release_type!r} (expected one of {', '.join(VALID_RELEASE_TYPES)})"
        )

    commands: list[CommandSpec] = []

    version_cmd = [
        "asc",
        "versions",
        "update",
        "--version-id",
        version_id,
        "--release-type",
        release_type,
        "--copyright",
        meta.copyright,
    ]
    if sync_version:
        version_cmd.extend(["--version", sync_version])
    commands.append(
        CommandSpec(
            f"Update App Store version ({release_type} release & copyright)",
            tuple(version_cmd),
        )
    )

    # Apple rejects `whatsNew` (HTTP 409) on the initial App Store version when no prior
    # version is live; only include `--whats-new` when explicitly requested for updates.
    loc_cmd = [
        "asc",
        "localizations",
        "update",
        "--id",
        version_loc_id,
        "--description",
        meta.description,
        "--keywords",
        meta.keywords,
        "--promotional-text",
        meta.promotional_text,
        "--support-url",
        meta.support_url,
        "--marketing-url",
        meta.marketing_url,
    ]
    if include_whats_new:
        loc_cmd.extend(["--whats-new", meta.release_notes])
    commands.append(CommandSpec(f"Update {meta.locale} version localization", tuple(loc_cmd)))

    commands.append(
        CommandSpec(
            f"Update {meta.locale} app-info localization (name, subtitle, privacy URL)",
            (
                "asc",
                "localizations",
                "update",
                "--type",
                "app-info",
                "--id",
                app_info_loc_id,
                "--name",
                meta.name,
                "--subtitle",
                meta.subtitle,
                "--privacy-policy-url",
                meta.privacy_url,
            ),
        )
    )

    cat_cmd = [
        "asc",
        "categories",
        "set",
        "--app",
        app_id,
        "--app-info",
        app_info_id,
        "--primary",
        primary_category,
    ]
    if secondary_category:
        cat_cmd.extend(["--secondary", secondary_category])
    commands.append(CommandSpec("Set primary and secondary categories", tuple(cat_cmd)))

    commands.append(
        CommandSpec(
            "Set content rights declaration",
            (
                "asc",
                "apps",
                "update",
                "--id",
                app_id,
                "--content-rights",
                content_rights,
            ),
        )
    )

    if free:
        commands.append(
            CommandSpec(
                "Set Free ($0) price schedule",
                (
                    "asc",
                    "pricing",
                    "schedule",
                    "create",
                    "--app",
                    app_id,
                    "--free",
                    "--base-territory",
                    base_territory,
                ),
            )
        )
    else:
        validated_price = validate_price_usd(price if price is not None else DEFAULT_PRICE_USD)
        commands.append(
            CommandSpec(
                f"Set ${validated_price} {base_territory} price schedule",
                (
                    "asc",
                    "pricing",
                    "schedule",
                    "create",
                    "--app",
                    app_id,
                    "--price",
                    validated_price,
                    "--base-territory",
                    base_territory,
                ),
            )
        )

    commands.append(
        CommandSpec(
            "Enable availability in all territories (upsert via --if-exists update)",
            (
                "asc",
                "pricing",
                "availability",
                "create",
                "--app",
                app_id,
                "--all-territories",
                "--available",
                "true",
                "--available-in-new-territories",
                "true",
                "--if-exists",
                "update",
            ),
        )
    )

    if excluded_territories:
        excluded_csv = ",".join(t.strip().upper() for t in excluded_territories if t.strip())
        if excluded_csv:
            commands.append(
                CommandSpec(
                    f"Exclude territories ({excluded_csv}) from availability",
                    (
                        "asc",
                        "pricing",
                        "availability",
                        "edit",
                        "--app",
                        app_id,
                        "--territory",
                        excluded_csv,
                        "--available",
                        "false",
                    ),
                )
            )

    commands.append(
        CommandSpec(
            "Set all 24 age rating fields to 4+ (NONE / false)",
            (
                "asc",
                "age-rating",
                "edit",
                "--app",
                app_id,
                "--all-none",
            ),
        )
    )

    review_cmd = [
        "asc",
        "review",
        "details-create",
        "--version-id",
        version_id,
        "--if-exists",
        "update",
        "--demo-account-required=false",
        "--notes",
        meta.review_notes,
    ]
    if contact_first_name:
        review_cmd.extend(["--contact-first-name", contact_first_name])
    if contact_last_name:
        review_cmd.extend(["--contact-last-name", contact_last_name])
    if contact_email:
        review_cmd.extend(["--contact-email", contact_email])
    if contact_phone:
        review_cmd.extend(["--contact-phone", contact_phone])
    commands.append(CommandSpec("Upsert App Store review details", tuple(review_cmd)))

    return commands


def build_push_screenshots_plan(
    plan: ScreenshotPlan,
    *,
    version_loc_id: str = DEFAULT_VERSION_LOC_ID,
    replace: bool = False,
) -> list[CommandSpec]:
    """Build `asc screenshots upload` commands for validated iPhone 6.9" and iPad 13" sets."""
    commands: list[CommandSpec] = []

    def add_device_uploads(label: str, device_type: str, images: Sequence[ImageInfo]) -> None:
        if not images:
            return
        parents = {img.path.parent for img in images}
        dedicated_dir: Path | None = None
        if len(parents) == 1:
            parent = next(iter(parents))
            siblings = [
                p for p in parent.iterdir() if p.is_file() and p.suffix.lower() in SUPPORTED_IMAGE_SUFFIXES
            ]
            if len(siblings) == len(images):
                dedicated_dir = parent

        if dedicated_dir is not None:
            argv = [
                "asc",
                "screenshots",
                "upload",
                "--version-localization",
                version_loc_id,
                "--path",
                str(dedicated_dir),
                "--device-type",
                device_type,
            ]
            if replace:
                argv.extend(["--replace", "--confirm"])
            else:
                argv.append("--skip-existing")
            commands.append(CommandSpec(f"Upload {label} screenshots ({len(images)} files)", tuple(argv)))
            return

        for idx, img in enumerate(images):
            argv = [
                "asc",
                "screenshots",
                "upload",
                "--version-localization",
                version_loc_id,
                "--path",
                str(img.path),
                "--device-type",
                device_type,
            ]
            if replace and idx == 0:
                argv.extend(["--replace", "--confirm"])
            else:
                argv.append("--skip-existing")
            commands.append(CommandSpec(f"Upload {label} screenshot {img.path.name}", tuple(argv)))

    add_device_uploads('iPhone 6.9"', "IPHONE_69", plan.iphone_69)
    add_device_uploads('iPad 13"', "IPAD_PRO_3GEN_129", plan.ipad_13)
    return commands


def build_attach_build_plan(
    *,
    build_number: str,
    marketing_version: str,
    app_id: str = DEFAULT_APP_ID,
    version_id: str = DEFAULT_VERSION_ID,
    timeout: str = "30m",
) -> list[CommandSpec]:
    if not re.fullmatch(r"[1-9][0-9]*", build_number):
        raise PrepError(f"--attach-build requires a positive integer build number (got {build_number!r})")
    return [
        CommandSpec(
            f"Wait for build {build_number} ({marketing_version}) to reach VALID state",
            (
                "asc",
                "builds",
                "wait",
                "--app",
                app_id,
                "--build-number",
                build_number,
                "--version",
                marketing_version,
                "--platform",
                "IOS",
                "--timeout",
                timeout,
                "--fail-on-invalid",
            ),
        ),
        CommandSpec(
            f"Attach build {build_number} to App Store version {version_id}",
            (
                "asc",
                "versions",
                "attach-build",
                "--version-id",
                version_id,
                "--build-number",
                build_number,
                "--wait",
                "--timeout",
                timeout,
            ),
        ),
    ]


def build_submit_plan(
    *,
    app_id: str = DEFAULT_APP_ID,
    version_id: str = DEFAULT_VERSION_ID,
    build_id: str | None = None,
    build_number: str | None = None,
) -> list[CommandSpec]:
    """Build `asc review submit` with the required build selector (`--build-id` or `--build-number`)."""
    if build_id and build_number:
        raise PrepError("Pass only one of --build-id or --build-number to --submit")
    if not build_id and not build_number:
        raise PrepError(
            "Cannot submit without a build selector: attach a VALID build first (or pass --build-number / --build-id)"
        )
    argv = [
        "asc",
        "review",
        "submit",
        "--app",
        app_id,
        "--version-id",
        version_id,
    ]
    if build_id:
        argv.extend(["--build-id", build_id])
    elif build_number:
        if not re.fullmatch(r"[1-9][0-9]*", build_number):
            raise PrepError(f"--build-number must be a positive integer (got {build_number!r})")
        argv.extend(["--build-number", build_number])
    argv.append("--confirm")
    return [CommandSpec(f"Submit App Store version {version_id} for review", tuple(argv))]


def extract_associated_errors(raw_output: str) -> list[str]:
    """Extract `errors[].meta.associatedErrors` from ASC 409 / UNRESOLVED_ISSUES JSON payloads."""
    found: list[str] = []
    start = raw_output.find("{")
    if start < 0:
        return found
    try:
        payload = json.loads(raw_output[start:])
    except json.JSONDecodeError:
        return found

    errors = payload.get("errors") if isinstance(payload, dict) else None
    if not isinstance(errors, list):
        return found

    for err in errors:
        if not isinstance(err, dict):
            continue
        meta = err.get("meta")
        if not isinstance(meta, dict):
            continue
        associated = meta.get("associatedErrors")
        if isinstance(associated, dict):
            for path_key, sub_list in associated.items():
                if isinstance(sub_list, list):
                    for sub in sub_list:
                        if isinstance(sub, dict):
                            detail = sub.get("detail") or sub.get("title") or json.dumps(sub)
                            code = sub.get("code", "")
                            prefix = f"{path_key} [{code}]" if code else path_key
                            found.append(f"{prefix}: {detail}")
    return found


def run_command(
    argv: Sequence[str],
    *,
    read_only: bool = False,
) -> subprocess.CompletedProcess[str]:
    env = os.environ.copy()
    if read_only:
        env["ASC_READ_ONLY"] = "1"
    return subprocess.run(
        list(argv),
        capture_output=True,
        text=True,
        env=env,
        check=False,
    )


def execute_plan(
    commands: Sequence[CommandSpec],
    *,
    dry_run: bool = False,
    json_output: bool = False,
    runner: Callable[[Sequence[str]], subprocess.CompletedProcess[str]] | None = None,
) -> None:
    if dry_run:
        if json_output:
            print(
                json.dumps(
                    [
                        {
                            "label": cmd.label,
                            "argv": list(cmd.argv),
                        }
                        for cmd in commands
                    ],
                    indent=2,
                )
            )
            return
        print(f"[DRY-RUN] {len(commands)} asc command(s) planned (no changes made):")
        for idx, cmd in enumerate(commands, 1):
            print(f"  {idx}. {cmd.label}")
            print(f"     $ {cmd.format_shell()}")
        return

    exec_fn = runner or (lambda argv: run_command(argv, read_only=False))
    for idx, cmd in enumerate(commands, 1):
        print(f"[{idx}/{len(commands)}] {cmd.label}...")
        res = exec_fn(cmd.argv)
        if res.returncode != 0:
            combined = f"{res.stdout}\n{res.stderr}".strip()
            associated = extract_associated_errors(combined)
            detail = combined
            if associated:
                detail += "\nAssociated ASC errors:\n" + "\n".join(f"  - {item}" for item in associated)
            raise PrepError(f"Step failed ({cmd.label}):\n{detail}")


# ---------------------------------------------------------------------------
# Preflight Audit (Read-Only)
# ---------------------------------------------------------------------------


def parse_asc_validate_json(payload: Mapping[str, Any]) -> tuple[list[str], list[str], list[str]]:
    """Extract blocking errors, warnings, and info messages from `asc validate --output json`."""
    blocking: list[str] = []
    warnings: list[str] = []
    info: list[str] = []

    checks = payload.get("checks") or payload.get("issues") or []
    if isinstance(checks, list):
        for entry in checks:
            if not isinstance(entry, dict):
                continue
            sev = str(entry.get("severity") or entry.get("level") or "").lower()
            msg = str(entry.get("message") or entry.get("detail") or entry.get("id") or entry)
            field = str(entry.get("field") or "").strip()
            check_id = str(entry.get("id") or "").strip()
            qualifier_parts = [p for p in (check_id, field) if p and p != msg]
            qualifier = " / ".join(qualifier_parts)
            formatted = f"asc validate ({qualifier}): {msg}" if qualifier else f"asc validate: {msg}"
            if sev in ("error", "blocking", "fail"):
                blocking.append(formatted)
            elif sev in ("warning", "warn"):
                warnings.append(formatted)
            elif sev in ("info", "notice"):
                info.append(formatted)
    else:
        for key, target in (("errors", blocking), ("warnings", warnings), ("info", info)):
            items = payload.get(key)
            if isinstance(items, list):
                for item in items:
                    if isinstance(item, dict):
                        msg = str(item.get("message") or item.get("detail") or item)
                        field = str(item.get("field") or "").strip()
                        check_id = str(item.get("id") or "").strip()
                        qualifier = " / ".join(p for p in (check_id, field) if p and p != msg)
                        text = f"({qualifier}): {msg}" if qualifier else msg
                    else:
                        text = str(item)
                    target.append(f"asc validate {text}" if text.startswith("(") else f"asc validate: {text}")

    summary = payload.get("summary")
    if isinstance(summary, Mapping):
        summary_blocking = summary.get("blocking")
        if isinstance(summary_blocking, int) and summary_blocking > 0 and not blocking:
            blocking.append(f"asc validate summary reported {summary_blocking} blocking issue(s)")
        summary_errors = summary.get("errors")
        if isinstance(summary_errors, int) and summary_errors > 0 and not blocking:
            blocking.append(f"asc validate summary reported {summary_errors} error(s)")

    return blocking, warnings, info


def extract_attached_build(ver_payload: Mapping[str, Any]) -> tuple[str | None, str | None]:
    """Read attached build ID and processingState from `asc versions view --include-build --output json`."""
    data = ver_payload.get("data")
    if not isinstance(data, Mapping):
        return None, None
    relationships = data.get("relationships")
    build_id: str | None = None
    if isinstance(relationships, Mapping):
        build_rel = relationships.get("build")
        if isinstance(build_rel, Mapping):
            build_data = build_rel.get("data")
            if isinstance(build_data, Mapping) and build_data.get("id"):
                build_id = str(build_data["id"])

    processing_state: str | None = None
    included = ver_payload.get("included")
    if build_id and isinstance(included, list):
        for item in included:
            if (
                isinstance(item, Mapping)
                and item.get("type") == "builds"
                and str(item.get("id", "")) == build_id
            ):
                attrs = item.get("attributes")
                if isinstance(attrs, Mapping) and attrs.get("processingState"):
                    processing_state = str(attrs["processingState"])
                break
    return build_id, processing_state


def run_preflight(
    *,
    metadata_dir: Path = DEFAULT_METADATA_DIR,
    locale: str = DEFAULT_LOCALE,
    pbxproj_path: Path = DEFAULT_PBXPROJ,
    app_privacy_manifest: Path = DEFAULT_APP_PRIVACY_MANIFEST,
    share_privacy_manifest: Path = DEFAULT_SHARE_PRIVACY_MANIFEST,
    safari_privacy_manifest: Path = DEFAULT_SAFARI_PRIVACY_MANIFEST,
    screenshots_dir: Path | None = None,
    app_id: str = DEFAULT_APP_ID,
    version_id: str = DEFAULT_VERSION_ID,
    expected_release_type: str = DEFAULT_RELEASE_TYPE,
    offline: bool = False,
    skip_url_check: bool = False,
    runner: Callable[[Sequence[str]], subprocess.CompletedProcess[str]] | None = None,
    url_checker: Callable[[str], tuple[bool, str]] = check_url_http_200,
) -> PreflightResult:
    blocking: list[str] = []
    warnings: list[str] = []
    info: list[str] = []
    attached_build_id: str | None = None
    attached_build_state: str | None = None

    # 1. Xcode project check
    xcode_info = read_xcode_project_info(pbxproj_path)
    blocking.extend(xcode_info.issues)
    require_ipad = "2" in xcode_info.targeted_device_families
    if xcode_info.marketing_version:
        info.append(
            f"Xcode MARKETING_VERSION={xcode_info.marketing_version}, "
            f"TARGETED_DEVICE_FAMILY={','.join(xcode_info.targeted_device_families)}"
        )

    # 2. Privacy manifests check (NitroUI, SuzakuShare, and SuzakuSafari)
    blocking.extend(
        validate_privacy_manifest(
            app_privacy_manifest,
            required_categories=(
                "NSPrivacyAccessedAPICategoryDiskSpace",
                "NSPrivacyAccessedAPICategoryFileTimestamp",
                "NSPrivacyAccessedAPICategorySystemBootTime",
                "NSPrivacyAccessedAPICategoryUserDefaults",
            ),
        )
    )
    blocking.extend(
        validate_privacy_manifest(
            share_privacy_manifest,
            required_categories=("NSPrivacyAccessedAPICategoryFileTimestamp",),
        )
    )
    blocking.extend(
        validate_privacy_manifest(
            safari_privacy_manifest,
            required_categories=(),
        )
    )

    # 3. Metadata check
    meta = load_ios_metadata(metadata_dir, locale)
    blocking.extend(validate_ios_metadata(meta))

    # 4. Screenshots check (when directory supplied)
    if screenshots_dir is not None:
        ss = collect_and_validate_screenshots(screenshots_dir, require_ipad=require_ipad)
        blocking.extend(ss.issues)
        if not ss.issues:
            info.append(
                f'Screenshots valid: {len(ss.iphone_69)} iPhone 6.9", {len(ss.ipad_13)} iPad 13"'
            )

    # 5. Live URL HTTP 200 checks
    if not skip_url_check:
        for label, url in (
            ("support_url", meta.support_url),
            ("marketing_url", meta.marketing_url),
            ("privacy_url", meta.privacy_url),
        ):
            if not url:
                continue
            ok, status = url_checker(url)
            if ok:
                info.append(f"URL OK ({label}): {url} ({status})")
            else:
                blocking.append(f"URL unreachable ({label}): {url} ({status})")
    else:
        info.append("Skipped live URL HTTP 200 checks (--skip-url-check)")

    # 6. Live ASC read-only checks
    if offline:
        info.append("Skipped live App Store Connect API checks (--offline)")
        return PreflightResult(tuple(blocking), tuple(warnings), tuple(info))

    exec_fn = runner or (lambda argv: run_command(argv, read_only=True))

    # 6a. App Store version + attached build check
    ver_res = exec_fn(
        [
            "asc",
            "versions",
            "view",
            "--version-id",
            version_id,
            "--include-build",
            "--output",
            "json",
        ]
    )
    if ver_res.returncode != 0:
        blocking.append(f"asc versions view failed: {ver_res.stderr.strip() or ver_res.stdout.strip()}")
    else:
        try:
            ver_payload = json.loads(ver_res.stdout)
            attrs = ver_payload.get("data", {}).get("attributes", {})
            asc_version = str(attrs.get("versionString", ""))
            release_type = str(attrs.get("releaseType", ""))
            state = str(attrs.get("appStoreState", ""))
            if xcode_info.marketing_version and asc_version != xcode_info.marketing_version:
                blocking.append(
                    f"Version string mismatch: ASC={asc_version!r} vs Xcode MARKETING_VERSION={xcode_info.marketing_version!r}"
                )
            if release_type != expected_release_type:
                blocking.append(
                    f"releaseType must be {expected_release_type} (currently {release_type!r})"
                )
            if state and state not in EDITABLE_VERSION_STATES:
                blocking.append(f"App Store version state {state!r} is not editable")
            attached_build_id, attached_build_state = extract_attached_build(ver_payload)
            if not attached_build_id:
                blocking.append("No build is attached to the App Store version")
            elif attached_build_state and attached_build_state != "VALID":
                blocking.append(
                    f"Attached build {attached_build_id} is not VALID (processingState={attached_build_state!r})"
                )
            info.append(
                f"ASC version={asc_version}, state={state}, releaseType={release_type}, "
                f"build={attached_build_id or 'none'} ({attached_build_state or 'unknown'})"
            )
        except json.JSONDecodeError as exc:
            blocking.append(f"Could not parse asc versions view JSON: {exc}")

    # 6b. Open review submissions check (only one open submission per app & platform allowed)
    sub_res = exec_fn(
        [
            "asc",
            "review",
            "submissions-list",
            "--app",
            app_id,
            "--platform",
            "IOS",
            "--output",
            "json",
        ]
    )
    if sub_res.returncode != 0:
        blocking.append(
            f"asc review submissions-list failed: {sub_res.stderr.strip() or sub_res.stdout.strip()}"
        )
    else:
        try:
            sub_payload = json.loads(sub_res.stdout)
            sub_data = sub_payload.get("data") if isinstance(sub_payload, Mapping) else None
            if isinstance(sub_data, list):
                for item in sub_data:
                    if not isinstance(item, Mapping):
                        continue
                    sub_id = str(item.get("id", "unknown"))
                    sub_state = str(item.get("attributes", {}).get("state", ""))
                    if sub_state in BLOCKING_SUBMISSION_STATES:
                        blocking.append(
                            f"Open blocking review submission {sub_id} in state {sub_state} "
                            f"(cancel or wait out before submitting)"
                        )
        except json.JSONDecodeError as exc:
            blocking.append(f"Could not parse asc review submissions-list JSON: {exc}")

    # 6c. `asc validate` check
    val_res = exec_fn(
        [
            "asc",
            "validate",
            "--app",
            app_id,
            "--version-id",
            version_id,
            "--platform",
            "IOS",
            "--output",
            "json",
        ]
    )
    v_block: list[str] = []
    if val_res.stdout.strip():
        try:
            val_payload = json.loads(val_res.stdout)
            v_block, v_warn, v_info = parse_asc_validate_json(val_payload)
            blocking.extend(v_block)
            warnings.extend(v_warn)
            info.extend(v_info)
        except json.JSONDecodeError:
            if val_res.returncode != 0:
                blocking.append(f"asc validate failed: {val_res.stderr.strip() or val_res.stdout.strip()}")
    if val_res.returncode != 0 and not v_block:
        detail = val_res.stderr.strip() or val_res.stdout.strip()
        blocking.append(
            f"asc validate exited {val_res.returncode} without parsed blocking checks"
            + (f": {detail[:300]}" if detail else "")
        )

    return PreflightResult(
        tuple(blocking),
        tuple(warnings),
        tuple(info),
        attached_build_id=attached_build_id,
        attached_build_state=attached_build_state,
    )


# ---------------------------------------------------------------------------
# CLI Entrypoint
# ---------------------------------------------------------------------------


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Suzaku iOS App Store Connect preflight, metadata prep, screenshot upload, and submission helper."
    )
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument(
        "--preflight",
        action="store_true",
        help="Run read-only preflight audit (local metadata, manifests, pbxproj, URLs, and live `asc validate`).",
    )
    action.add_argument(
        "--push-metadata",
        action="store_true",
        help=f"Push version settings (default MANUAL release), metadata, categories, content rights, pricing (default ${DEFAULT_PRICE_USD} USD), 174 territories, 4+ age rating, and review details.",
    )
    action.add_argument(
        "--push-screenshots",
        action="store_true",
        help='Validate and upload iPhone 6.9" and iPad 13" screenshots from --dir.',
    )
    action.add_argument(
        "--attach-build",
        metavar="BUILD_NUMBER",
        help="Wait for BUILD_NUMBER to reach VALID processing state and attach it to the App Store version.",
    )
    action.add_argument(
        "--submit",
        action="store_true",
        help="Submit the prepared App Store version for review (REQUIRES --confirm and 0 blocking preflight errors).",
    )

    parser.add_argument("--dry-run", action="store_true", help="Print planned `asc` commands without mutating ASC.")
    parser.add_argument("--confirm", action="store_true", help="Explicit confirmation required with --submit.")
    parser.add_argument("--json", action="store_true", help="Emit machine-readable JSON output.")
    parser.add_argument("--offline", action="store_true", help="Skip live `asc` API calls during --preflight.")
    parser.add_argument("--skip-url-check", action="store_true", help="Skip live HTTP 200 URL checks during --preflight.")

    parser.add_argument("--dir", type=Path, help="Screenshots directory (required with --push-screenshots).")
    parser.add_argument("--screenshots-dir", type=Path, help="Optional screenshots directory to validate during --preflight.")
    parser.add_argument("--replace-screenshots", action="store_true", help="Replace existing screenshots in each set on upload.")

    parser.add_argument(
        "--release-type",
        choices=VALID_RELEASE_TYPES,
        default=DEFAULT_RELEASE_TYPE,
        help="App Store release type: MANUAL (default) or AFTER_APPROVAL (when explicitly requested by the owner).",
    )
    pricing = parser.add_mutually_exclusive_group()
    pricing.add_argument(
        "--price",
        default=None,
        metavar="USD",
        help=f"One-time USD price for --push-metadata (default: {DEFAULT_PRICE_USD}). Mutually exclusive with --free.",
    )
    pricing.add_argument(
        "--free",
        action="store_true",
        help="Set Free ($0) price schedule during --push-metadata (mutually exclusive with --price).",
    )
    parser.add_argument("--sync-version", action="store_true", help="Also align ASC versionString to Xcode MARKETING_VERSION during --push-metadata.")
    parser.add_argument(
        "--include-whats-new",
        action="store_true",
        help="Include --whats-new (release_notes.txt) during --push-metadata. Omit on initial release (Apple returns HTTP 409 when no prior version is live).",
    )
    parser.add_argument("--build-id", default="", help="Optional build ID selector for --submit (defaults to the version's attached VALID build).")
    parser.add_argument("--build-number", default="", help="Optional build number selector for --submit (alternative to --build-id).")
    parser.add_argument("--app-id", default=os.environ.get("PHOENIX_ASC_APP_ID", DEFAULT_APP_ID))
    parser.add_argument("--version-id", default=DEFAULT_VERSION_ID)
    parser.add_argument("--app-info-id", default=DEFAULT_APP_INFO_ID)
    parser.add_argument("--app-info-loc-id", default=DEFAULT_APP_INFO_LOC_ID)
    parser.add_argument("--version-loc-id", default=DEFAULT_VERSION_LOC_ID)
    parser.add_argument("--locale", default=DEFAULT_LOCALE)
    parser.add_argument("--metadata-dir", type=Path, default=DEFAULT_METADATA_DIR)
    parser.add_argument("--pbxproj", type=Path, default=DEFAULT_PBXPROJ)

    parser.add_argument("--contact-first-name", default=os.environ.get("ASC_REVIEW_CONTACT_FIRST_NAME", ""))
    parser.add_argument("--contact-last-name", default=os.environ.get("ASC_REVIEW_CONTACT_LAST_NAME", ""))
    parser.add_argument("--contact-email", default=os.environ.get("ASC_REVIEW_CONTACT_EMAIL", ""))
    parser.add_argument("--contact-phone", default=os.environ.get("ASC_REVIEW_CONTACT_PHONE", ""))

    return parser.parse_args(argv)


def _print_preflight(result: PreflightResult, *, json_output: bool = False) -> None:
    if json_output:
        print(
            json.dumps(
                {
                    "ok": result.ok,
                    "blocking": list(result.blocking),
                    "warnings": list(result.warnings),
                    "info": list(result.info),
                    "attached_build_id": result.attached_build_id,
                    "attached_build_state": result.attached_build_state,
                },
                indent=2,
            )
        )
        return
    print(f"Preflight: {'PASS' if result.ok else 'FAIL'} ({len(result.blocking)} blocking, {len(result.warnings)} warnings)")
    for item in result.info:
        print(f"  [INFO] {item}")
    for item in result.warnings:
        print(f"  [WARN] {item}")
    for item in result.blocking:
        print(f"  [BLOCK] {item}")


def main(
    argv: Sequence[str] | None = None,
    *,
    runner: Callable[[Sequence[str]], subprocess.CompletedProcess[str]] | None = None,
    url_checker: Callable[[str], tuple[bool, str]] = check_url_http_200,
) -> int:
    args = parse_args(argv)
    try:
        if args.preflight:
            res = run_preflight(
                metadata_dir=args.metadata_dir,
                locale=args.locale,
                pbxproj_path=args.pbxproj,
                screenshots_dir=args.screenshots_dir,
                app_id=args.app_id,
                version_id=args.version_id,
                expected_release_type=args.release_type,
                offline=args.offline,
                skip_url_check=args.skip_url_check,
                runner=runner,
                url_checker=url_checker,
            )
            _print_preflight(res, json_output=args.json)
            return 0 if res.ok else 1

        if args.push_metadata:
            meta = load_ios_metadata(args.metadata_dir, args.locale)
            meta_issues = validate_ios_metadata(meta)
            if meta_issues:
                raise PrepError("Metadata validation failed:\n" + "\n".join(f"  - {i}" for i in meta_issues))
            sync_ver: str | None = None
            if args.sync_version:
                xcode_info = read_xcode_project_info(args.pbxproj)
                if xcode_info.issues or not xcode_info.marketing_version:
                    raise PrepError(
                        "Cannot read Xcode MARKETING_VERSION:\n"
                        + "\n".join(f"  - {i}" for i in xcode_info.issues)
                    )
                sync_ver = xcode_info.marketing_version
            selected_price = None if args.free else (args.price if args.price is not None else DEFAULT_PRICE_USD)
            commands = build_push_metadata_plan(
                meta=meta,
                app_id=args.app_id,
                version_id=args.version_id,
                app_info_id=args.app_info_id,
                app_info_loc_id=args.app_info_loc_id,
                version_loc_id=args.version_loc_id,
                sync_version=sync_ver,
                include_whats_new=args.include_whats_new,
                release_type=args.release_type,
                price=selected_price,
                free=args.free,
                contact_first_name=args.contact_first_name,
                contact_last_name=args.contact_last_name,
                contact_email=args.contact_email,
                contact_phone=args.contact_phone,
            )
            execute_plan(commands, dry_run=args.dry_run, json_output=args.json, runner=runner)
            return 0

        if args.push_screenshots:
            if not args.dir:
                raise PrepError("--push-screenshots requires --dir <path>")
            xcode_info = read_xcode_project_info(args.pbxproj)
            require_ipad = "2" in xcode_info.targeted_device_families
            ss_plan = collect_and_validate_screenshots(args.dir, require_ipad=require_ipad)
            if ss_plan.issues:
                raise PrepError("Screenshot validation failed:\n" + "\n".join(f"  - {i}" for i in ss_plan.issues))
            commands = build_push_screenshots_plan(
                ss_plan,
                version_loc_id=args.version_loc_id,
                replace=args.replace_screenshots,
            )
            execute_plan(commands, dry_run=args.dry_run, json_output=args.json, runner=runner)
            return 0

        if args.attach_build is not None:
            xcode_info = read_xcode_project_info(args.pbxproj)
            if xcode_info.issues or not xcode_info.marketing_version:
                raise PrepError(
                    "Cannot read Xcode MARKETING_VERSION:\n"
                    + "\n".join(f"  - {i}" for i in xcode_info.issues)
                )
            commands = build_attach_build_plan(
                build_number=args.attach_build,
                marketing_version=xcode_info.marketing_version,
                app_id=args.app_id,
                version_id=args.version_id,
            )
            execute_plan(commands, dry_run=args.dry_run, json_output=args.json, runner=runner)
            return 0

        if args.submit:
            if args.dry_run:
                execute_plan(
                    build_submit_plan(
                        app_id=args.app_id,
                        version_id=args.version_id,
                        build_id=args.build_id or None,
                        build_number=args.build_number or None,
                    ),
                    dry_run=True,
                    json_output=args.json,
                )
                return 0
            if not args.confirm:
                raise PrepError("Refusing to submit without --confirm. Run --preflight first, then pass --submit --confirm.")
            if args.offline or args.skip_url_check:
                raise PrepError("Refusing to submit with --offline or --skip-url-check; live preflight is mandatory.")
            res = run_preflight(
                metadata_dir=args.metadata_dir,
                locale=args.locale,
                pbxproj_path=args.pbxproj,
                screenshots_dir=args.screenshots_dir,
                app_id=args.app_id,
                version_id=args.version_id,
                expected_release_type=args.release_type,
                offline=False,
                skip_url_check=False,
                runner=runner,
                url_checker=url_checker,
            )
            _print_preflight(res, json_output=args.json)
            if not res.ok:
                raise PrepError(
                    f"Refusing to submit: preflight reported {len(res.blocking)} blocking issue(s)."
                )
            selected_build_id = args.build_id or (None if args.build_number else res.attached_build_id)
            selected_build_number = args.build_number or None
            execute_plan(
                build_submit_plan(
                    app_id=args.app_id,
                    version_id=args.version_id,
                    build_id=selected_build_id,
                    build_number=selected_build_number,
                ),
                dry_run=False,
                json_output=args.json,
                runner=runner,
            )
            return 0

    except PrepError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
