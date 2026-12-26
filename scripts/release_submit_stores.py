#!/usr/bin/env python3
"""Automated 5-store release submission orchestrator for Suzaku.

Stdlib-only Python 3.9+ CLI invoked by `.github/workflows/release.yml` after a
pushed `v*` tag publishes its GitHub Release:

  - `--target extensions`: submits `extensions/browser/` to Chrome Web Store,
    Firefox AMO, and Microsoft Edge Add-ons independently via
    `scripts/publish_extensions.mjs`, handling unconfigured stores and
    already-submitted versions idempotently.
  - `--target ios`: builds and uploads via `scripts/deploy_testflight.sh`,
    creates or reuses the App Store Connect version (`AFTER_APPROVAL`),
    conditionally updates `whatsNew` only when a prior live version exists,
    attaches the `VALID` build, runs `asc validate`, and submits for review.
  - `--target macos-safari`: auto-increments the build number above the highest
    ASC build for `Suzaku Clipper for Safari`, archives with code signing and
    `umask 022`, verifies `com.apple.security.app-sandbox` on `.app` and
    `.appex`, exports a signed `.pkg` using a temporary non-interactive
    keychain (with guaranteed `finally` cleanup), uploads, attaches, validates,
    and submits for Mac App Store review.
"""

from __future__ import annotations

import argparse
import dataclasses
import json
import os
import plistlib
import re
import secrets
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
from pathlib import Path
from typing import Any, Callable, Mapping, Sequence

REPO_ROOT = Path(__file__).resolve().parent.parent

DEFAULT_IOS_APP_ID = "6844010636"
DEFAULT_MACOS_SAFARI_APP_ID = "6852240733"
DEFAULT_LOCALE = "en-US"

EXTENSION_STORES: tuple[str, ...] = ("chrome", "firefox", "edge")
DEFAULT_EXTENSION_MANIFEST = REPO_ROOT / "extensions" / "browser" / "manifest.json"
DEFAULT_SAFARI_MAC_DIR = REPO_ROOT / "extensions" / "safari-macos"
DEFAULT_SAFARI_MAC_SCHEME = "Suzaku Clipper for Safari"
DEFAULT_SAFARI_MAC_APP_NAME = "Suzaku Clipper for Safari.app"
DEFAULT_SAFARI_MAC_EXT_NAME = "SuzakuClipperExtension.appex"
INSTALLER_SIGNING_CERTIFICATE = "3rd Party Mac Developer Installer"
MAX_WHATS_NEW_CHARS = 4000

VERSION_RE = re.compile(r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)")

SUBMITTED_OR_LIVE_STATES: frozenset[str] = frozenset(
    {
        "WAITING_FOR_REVIEW",
        "IN_REVIEW",
        "PENDING_DEVELOPER_RELEASE",
        "PENDING_APPLE_RELEASE",
        "READY_FOR_SALE",
        "READY_FOR_DISTRIBUTION",
        "PREORDER_READY_FOR_SALE",
        "PROCESSING_FOR_APP_STORE",
    }
)

EDITABLE_VERSION_STATES: frozenset[str] = frozenset(
    {
        "PREPARE_FOR_SUBMISSION",
        "DEVELOPER_REJECTED",
        "REJECTED",
        "METADATA_REJECTED",
        "INVALID_BINARY",
    }
)

PRIOR_LIVE_STATES: frozenset[str] = frozenset(
    {
        "READY_FOR_SALE",
        "READY_FOR_DISTRIBUTION",
        "PENDING_DEVELOPER_RELEASE",
        "PENDING_APPLE_RELEASE",
        "PROCESSING_FOR_APP_STORE",
        "REMOVED_FROM_SALE",
        "DEVELOPER_REMOVED_FROM_SALE",
        "REPLACED_WITH_NEW_VERSION",
    }
)

SECRET_ENV_PREFIXES = ("CWS_", "AMO_", "EDGE_", "ASC_", "MAC_INSTALLER_")
SECRET_PATTERNS = (
    re.compile(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----"),
    re.compile(r"\b(Bearer|JWT|ApiKey)\s+[A-Za-z0-9._~+/=-]{8,}", re.IGNORECASE),
    re.compile(r'"private_key"\s*:\s*"[^"]*"', re.IGNORECASE),
    re.compile(r'"access_token"\s*:\s*"[^"]*"', re.IGNORECASE),
)

CommandRunner = Callable[
    [Sequence[str], Mapping[str, str] | None, Path | None],
    subprocess.CompletedProcess[str],
]


class SubmissionError(RuntimeError):
    """Raised when a store submission step fails unexpectedly."""


@dataclasses.dataclass(frozen=True)
class ExtensionStoreResult:
    store: str
    version: str
    status: str  # submitted | already_submitted | skipped | failed | dry_run
    details: str


@dataclasses.dataclass(frozen=True)
class AscSubmissionReceipt:
    target: str
    app_id: str
    platform: str
    version: str
    status: str  # submitted | already_submitted | dry_run
    version_id: str | None = None
    build_number: str | None = None
    build_id: str | None = None
    whats_new_updated: bool = False
    details: str = ""


# ---------------------------------------------------------------------------
# Environment, Redaction, Summary & Command Helpers
# ---------------------------------------------------------------------------


def collect_secret_values(
    env: Mapping[str, str] | None = None,
    extra_secrets: Sequence[str] = (),
) -> list[str]:
    values: list[str] = [s for s in extra_secrets if isinstance(s, str) and len(s) >= 6]
    if env:
        for key, val in env.items():
            if not isinstance(val, str) or len(val) < 6:
                continue
            if key.startswith(SECRET_ENV_PREFIXES) or "SECRET" in key or "PASSWORD" in key or "TOKEN" in key:
                values.append(val)
                if key == "CWS_SA_JSON":
                    try:
                        parsed = json.loads(val)
                        if isinstance(parsed, Mapping):
                            pk = parsed.get("private_key")
                            if isinstance(pk, str) and len(pk) >= 6:
                                values.append(pk)
                    except json.JSONDecodeError:
                        pass
    # Longest first so partial substrings cannot break full redaction.
    return sorted(set(values), key=len, reverse=True)


def redact_secrets(
    text: str,
    *,
    env: Mapping[str, str] | None = None,
    extra_secrets: Sequence[str] = (),
) -> str:
    out = str(text or "")
    for secret in collect_secret_values(env=env, extra_secrets=extra_secrets):
        out = out.replace(secret, "[REDACTED]")
        escaped = json.dumps(secret)[1:-1]
        if escaped != secret and len(escaped) >= 6:
            out = out.replace(escaped, "[REDACTED]")
    for pattern in SECRET_PATTERNS:
        out = pattern.sub(
            lambda m: (
                f"{m.group(1)} [REDACTED]"
                if m.lastindex
                else '"private_key":"[REDACTED]"'
                if m.group(0).lower().startswith('"private_key"')
                else '"access_token":"[REDACTED]"'
                if m.group(0).lower().startswith('"access_token"')
                else "[REDACTED]"
            ),
            out,
        )
    return out


def format_shell(argv: Sequence[str]) -> str:
    return " ".join(shlex.quote(str(arg)) for arg in argv)


def build_tool_env(base_env: Mapping[str, str] | None = None) -> dict[str, str]:
    env = dict(os.environ if base_env is None else base_env)
    home = env.get("HOME") or str(Path.home())
    extra_bins = [f"{home}/.bun/bin", "/opt/homebrew/bin", "/usr/local/bin"]
    current_parts = [p for p in env.get("PATH", "").split(os.pathsep) if p]
    merged_parts: list[str] = []
    for entry in extra_bins + current_parts:
        if entry and entry not in merged_parts:
            merged_parts.append(entry)
    env["PATH"] = os.pathsep.join(merged_parts)
    return env


def default_runner(
    argv: Sequence[str],
    env: Mapping[str, str] | None = None,
    cwd: Path | None = None,
) -> subprocess.CompletedProcess[str]:
    merged_env = build_tool_env(env)
    return subprocess.run(
        [str(a) for a in argv],
        env=merged_env,
        cwd=str(cwd) if cwd is not None else None,
        capture_output=True,
        text=True,
        check=False,
    )


def append_step_summary(markdown: str, env: Mapping[str, str] | None = None) -> None:
    source = os.environ if env is None else env
    summary_path = source.get("GITHUB_STEP_SUMMARY", "").strip()
    if not summary_path:
        return
    path = Path(summary_path)
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a", encoding="utf-8") as handle:
        handle.write(markdown.rstrip() + "\n\n")


def _parse_json_output(raw: str, context: str) -> Any:
    text = raw.strip()
    if not text:
        raise SubmissionError(f"{context} returned empty JSON output")
    try:
        return json.loads(text)
    except json.JSONDecodeError:
        start = text.find("{")
        if start >= 0:
            try:
                return json.loads(text[start:])
            except json.JSONDecodeError:
                pass
        raise SubmissionError(f"Could not parse JSON from {context}: {text[:300]}")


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

    errors = payload.get("errors") if isinstance(payload, Mapping) else None
    if not isinstance(errors, list):
        return found

    for err in errors:
        if not isinstance(err, Mapping):
            continue
        meta = err.get("meta")
        if not isinstance(meta, Mapping):
            continue
        associated = meta.get("associatedErrors")
        if isinstance(associated, Mapping):
            for path_key, sub_list in associated.items():
                if isinstance(sub_list, list):
                    for sub in sub_list:
                        if isinstance(sub, Mapping):
                            detail = sub.get("detail") or sub.get("title") or json.dumps(sub)
                            code = sub.get("code", "")
                            prefix = f"{path_key} [{code}]" if code else str(path_key)
                            found.append(f"{prefix}: {detail}")
    return found


def _run_checked(
    runner: CommandRunner,
    argv: Sequence[str],
    *,
    label: str,
    env: Mapping[str, str] | None = None,
    cwd: Path | None = None,
    extra_secrets: Sequence[str] = (),
) -> subprocess.CompletedProcess[str]:
    res = runner(argv, env, cwd)
    if res.returncode != 0:
        combined = f"{res.stdout}\n{res.stderr}".strip()
        associated = extract_associated_errors(combined)
        safe = redact_secrets(combined, env=env, extra_secrets=extra_secrets)
        if len(safe) > 2000:
            safe = safe[-2000:]
        detail = f"{label} failed (exit {res.returncode}): {safe}"
        if associated:
            detail += "\nAssociated ASC errors:\n" + "\n".join(f"  - {item}" for item in associated)
        raise SubmissionError(detail)
    return res


def _run_asc_json(
    runner: CommandRunner,
    argv: Sequence[str],
    *,
    label: str,
    env: Mapping[str, str] | None = None,
    cwd: Path | None = None,
) -> Any:
    res = _run_checked(runner, argv, label=label, env=env, cwd=cwd)
    return _parse_json_output(res.stdout, label)


# ---------------------------------------------------------------------------
# Browser Extension Submission (Chrome, Firefox, Edge)
# ---------------------------------------------------------------------------


def read_extension_version(repo_root: Path = REPO_ROOT, fallback: str | None = None) -> str:
    manifest_path = repo_root / "extensions" / "browser" / "manifest.json"
    if manifest_path.is_file():
        try:
            data = json.loads(manifest_path.read_text(encoding="utf-8"))
            ver = str(data.get("version") or "").strip()
            if ver:
                return ver
        except (OSError, json.JSONDecodeError):
            pass
    return (fallback or "unknown").strip()


def missing_extension_env(store: str, env: Mapping[str, str]) -> list[str]:
    missing: list[str] = []
    if store == "chrome":
        if not env.get("CWS_PUBLISHER_ID", "").strip():
            missing.append("CWS_PUBLISHER_ID")
        if not env.get("CWS_ITEM_ID", "").strip():
            missing.append("CWS_ITEM_ID")
        if not (env.get("CWS_SA_JSON", "").strip() or env.get("CWS_SA_KEY_PATH", "").strip()):
            missing.append("CWS_SA_JSON")
    elif store == "firefox":
        if not env.get("AMO_JWT_ISSUER", "").strip():
            missing.append("AMO_JWT_ISSUER")
        if not env.get("AMO_JWT_SECRET", "").strip():
            missing.append("AMO_JWT_SECRET")
    elif store == "edge":
        if not env.get("EDGE_CLIENT_ID", "").strip():
            missing.append("EDGE_CLIENT_ID")
        if not env.get("EDGE_PRODUCT_ID", "").strip():
            missing.append("EDGE_PRODUCT_ID")
        if not env.get("EDGE_API_KEY", "").strip():
            missing.append("EDGE_API_KEY")
    else:
        raise SubmissionError(f"Unknown browser extension store: {store}")
    return missing


def classify_extension_already_submitted(
    store: str,
    output: str,
    version: str | None = None,
) -> str | None:
    """Return a concise reason if `output` indicates the version is already submitted/live."""
    text = output or ""
    lower = text.lower()

    # Never misclassify auth/permission errors as already-submitted.
    if re.search(r"\b(401|403|unauthorized|invalid_grant|forbidden)\b", lower):
        return None

    if store == "chrome":
        patterns: list[tuple[str, str]] = [
            (r"\bitem_not_updatable\b", "Chrome Web Store reported ITEM_NOT_UPDATABLE (pending review or locked)"),
            (r"\bpending_review\b", "Chrome Web Store item is already PENDING_REVIEW"),
            (r"\bin_review\b", "Chrome Web Store item is already in review"),
            (r"\balready_published\b", "Chrome Web Store version is already published"),
            (r"\balready_submitted\b", "Chrome Web Store version is already submitted"),
            (
                r"already\s+(?:published|submitted|uploaded|exists)\s+(?:at\s+)?(?:version|the\s+same)",
                "Chrome Web Store version is already published/submitted",
            ),
            (
                r"(?:same|duplicate)\s+version|must\s+be\s+(?:greater|higher)\s+than|version\s+already\s+exists",
                "Chrome Web Store version already exists or is published",
            ),
        ]
        for pat, reason in patterns:
            if re.search(pat, lower):
                return reason
        return None

    if store == "firefox":
        patterns = [
            (r"version\s+submission\s+failed\s*\(409\)", "Firefox AMO returned HTTP 409 (version already exists)"),
            (r"\b409\b.*(?:already\s+exists|duplicate|conflict|version)", "Firefox AMO returned HTTP 409 (duplicate version)"),
            (r"(?:version|already\s+exists|duplicate).*\b409\b", "Firefox AMO returned HTTP 409 (duplicate version)"),
            (r"version\s+[0-9.]+\s+already\s+exists", "Firefox AMO reported version already exists"),
            (r"\bduplicate\s+version\b", "Firefox AMO reported duplicate version"),
            (r"already\s+(?:exists|submitted|uploaded)", "Firefox AMO version already exists/submitted"),
        ]
        for pat, reason in patterns:
            if re.search(pat, lower):
                return reason
        if version and re.search(rf"\b{re.escape(version)}\b.*already\s+exists", lower):
            return f"Firefox AMO version {version} already exists"
        return None

    if store == "edge":
        # Do not treat a generic operation poll timeout as already-submitted.
        is_poll_timeout = "did not finish" in lower
        patterns = [
            (r"\binreview\b|\bin\s+review\b|\bmoduleinreview\b", "Microsoft Edge Add-ons submission is already InReview"),
            (r"\bincertification\b|\bin\s+certification\b", "Microsoft Edge Add-ons submission is already in certification"),
            (r"\bsubmissioninprogress\b|\balready\s+submitted\b|\balready\s+published\b", "Microsoft Edge Add-ons version is already submitted"),
            (r"active\s+submission|submission\s+(?:is\s+)?already\s+in\s+progress", "Microsoft Edge Add-ons already has an active submission"),
            (r"(?:same|duplicate)\s+version|version\s+already\s+exists|must\s+be\s+(?:greater|higher)\s+than", "Microsoft Edge Add-ons version already exists"),
        ]
        for pat, reason in patterns:
            if re.search(pat, lower):
                return reason
        if not is_poll_timeout and re.search(r"\binprogress\b", lower):
            return "Microsoft Edge Add-ons reported an InProgress submission"
        return None

    return None


def _short_error_line(text: str, limit: int = 240) -> str:
    lines = [line.strip() for line in text.splitlines() if line.strip()]
    if not lines:
        return "command exited non-zero"
    joined = " | ".join(lines[-3:])
    joined = joined.replace("|", "/").replace("\n", " ")
    return joined[:limit] + ("..." if len(joined) > limit else "")


def render_extensions_summary(
    results: Sequence[ExtensionStoreResult],
    *,
    version: str,
    dry_run: bool = False,
) -> str:
    heading = f"## Browser Extension Store Submission (`v{version}`)"
    if dry_run:
        heading += " — Dry Run"
    lines = [
        heading,
        "",
        "| Store | Version | Outcome | Details |",
        "| --- | --- | --- | --- |",
    ]
    for item in results:
        safe_details = item.details.replace("|", "/").replace("\n", " ")
        lines.append(f"| `{item.store}` | `{item.version}` | `{item.status}` | {safe_details} |")
    return "\n".join(lines) + "\n"


def submit_extensions(
    *,
    repo_root: Path = REPO_ROOT,
    version: str | None = None,
    dry_run: bool = False,
    env: Mapping[str, str] | None = None,
    runner: CommandRunner = default_runner,
) -> tuple[int, list[ExtensionStoreResult]]:
    effective_env = dict(os.environ if env is None else env)
    ext_version = read_extension_version(repo_root, fallback=version)
    script_path = repo_root / "scripts" / "publish_extensions.mjs"
    results: list[ExtensionStoreResult] = []

    for store in EXTENSION_STORES:
        missing = missing_extension_env(store, effective_env)
        if missing:
            msg = f"unconfigured (missing {', '.join(missing)})"
            print(f"::warning::[{store}] Skipping browser extension submission: {msg}", file=sys.stderr)
            results.append(
                ExtensionStoreResult(
                    store=store,
                    version=ext_version,
                    status="skipped",
                    details=msg,
                )
            )
            continue

        argv = ["node", str(script_path), "--publish", "--store", store, "--submit"]
        if dry_run:
            print(f"[DRY-RUN] [{store}] Would run: {format_shell(argv)}")
            results.append(
                ExtensionStoreResult(
                    store=store,
                    version=ext_version,
                    status="dry_run",
                    details="planned (no store API calls executed)",
                )
            )
            continue

        child_env = dict(effective_env)
        child_env.pop("DRY_RUN", None)

        print(f"==> [{store}] Submitting Suzaku Clipper v{ext_version}...")
        res = runner(argv, child_env, repo_root)
        combined = redact_secrets(f"{res.stdout}\n{res.stderr}".strip(), env=child_env)
        if res.returncode == 0:
            print(f"==> [{store}] Submitted v{ext_version}")
            results.append(
                ExtensionStoreResult(
                    store=store,
                    version=ext_version,
                    status="submitted",
                    details=f"v{ext_version} uploaded and submitted for review",
                )
            )
            continue

        already_reason = classify_extension_already_submitted(store, combined, ext_version)
        if already_reason:
            print(f"::notice::[{store}] v{ext_version} already submitted: {already_reason}")
            results.append(
                ExtensionStoreResult(
                    store=store,
                    version=ext_version,
                    status="already_submitted",
                    details=already_reason,
                )
            )
            continue

        short_err = _short_error_line(combined)
        print(f"::error::[{store}] Submission failed: {short_err}", file=sys.stderr)
        results.append(
            ExtensionStoreResult(
                store=store,
                version=ext_version,
                status="failed",
                details=short_err,
            )
        )

    summary_md = render_extensions_summary(results, version=ext_version, dry_run=dry_run)
    print("\n" + summary_md)
    append_step_summary(summary_md, env=effective_env)

    has_failure = any(item.status == "failed" for item in results)
    return (1 if has_failure else 0), results


# ---------------------------------------------------------------------------
# App Store Connect Helpers (iOS & macOS Safari)
# ---------------------------------------------------------------------------


def _version_states(item: Mapping[str, Any]) -> tuple[str, str]:
    attrs = item.get("attributes")
    if not isinstance(attrs, Mapping):
        return "", ""
    return (
        str(attrs.get("appStoreState") or "").strip(),
        str(attrs.get("appVersionState") or "").strip(),
    )


def display_version_state(item: Mapping[str, Any]) -> str:
    app_store_state, app_version_state = _version_states(item)
    return app_store_state or app_version_state or "UNKNOWN"


def is_submitted_or_live_version(item: Mapping[str, Any]) -> bool:
    app_store_state, app_version_state = _version_states(item)
    return app_store_state in SUBMITTED_OR_LIVE_STATES or app_version_state in SUBMITTED_OR_LIVE_STATES


def is_editable_version(item: Mapping[str, Any]) -> bool:
    if is_submitted_or_live_version(item):
        return False
    app_store_state, app_version_state = _version_states(item)
    return app_store_state in EDITABLE_VERSION_STATES or app_version_state in EDITABLE_VERSION_STATES


def is_prior_live_version(item: Mapping[str, Any]) -> bool:
    app_store_state, app_version_state = _version_states(item)
    return app_store_state in PRIOR_LIVE_STATES or app_version_state in PRIOR_LIVE_STATES


def has_prior_live_version(
    versions: Sequence[Mapping[str, Any]],
    *,
    current_version_id: str | None = None,
    target_version: str | None = None,
) -> bool:
    for item in versions:
        if not isinstance(item, Mapping):
            continue
        item_id = str(item.get("id") or "")
        attrs = item.get("attributes")
        ver_str = str(attrs.get("versionString") or "") if isinstance(attrs, Mapping) else ""
        if current_version_id and item_id == current_version_id:
            continue
        if not current_version_id and target_version and ver_str == target_version:
            continue
        if is_prior_live_version(item):
            return True
    return False


def compute_next_build_number(builds_payload: Mapping[str, Any]) -> int:
    data = builds_payload.get("data")
    highest = 0
    if isinstance(data, list):
        for item in data:
            if not isinstance(item, Mapping):
                continue
            attrs = item.get("attributes")
            if not isinstance(attrs, Mapping):
                continue
            raw = str(attrs.get("version") or attrs.get("buildNumber") or "").strip()
            if raw.isdigit():
                highest = max(highest, int(raw))
    return highest + 1


def select_valid_build_id(
    builds_payload: Mapping[str, Any],
    *,
    preferred_build_number: str | None = None,
    strict_preferred: bool = False,
) -> tuple[str | None, str | None]:
    """Return `(build_id, build_number)` for the best `VALID` build from `asc builds list`.

    When `strict_preferred=True` and `preferred_build_number` is provided, only an exact
    `preferred_build_number` match is returned (never falling back to an older `VALID` build).
    """
    data = builds_payload.get("data")
    if not isinstance(data, list):
        return None, None

    valid_entries: list[tuple[int, str, str, str]] = []
    for item in data:
        if not isinstance(item, Mapping):
            continue
        build_id = str(item.get("id") or "").strip()
        if not build_id:
            continue
        attrs = item.get("attributes")
        if not isinstance(attrs, Mapping):
            continue
        state = str(attrs.get("processingState") or "").strip()
        if state and state != "VALID":
            continue
        build_num = str(attrs.get("version") or attrs.get("buildNumber") or "").strip()
        uploaded = str(attrs.get("uploadedDate") or "").strip()
        if preferred_build_number and build_num == preferred_build_number:
            return build_id, build_num
        sort_num = int(build_num) if build_num.isdigit() else -1
        valid_entries.append((sort_num, uploaded, build_id, build_num))

    if strict_preferred and preferred_build_number:
        return None, None
    if not valid_entries:
        return None, None
    valid_entries.sort(key=lambda entry: (entry[0], entry[1]), reverse=True)
    _, _, best_id, best_num = valid_entries[0]
    return best_id, (best_num or None)


def find_build_number_by_id(
    builds_payload: Mapping[str, Any],
    build_id: str,
) -> str | None:
    data = builds_payload.get("data")
    if not isinstance(data, list):
        return None
    for item in data:
        if not isinstance(item, Mapping):
            continue
        if str(item.get("id") or "").strip() != build_id:
            continue
        attrs = item.get("attributes")
        if isinstance(attrs, Mapping):
            num = str(attrs.get("version") or attrs.get("buildNumber") or "").strip()
            if num:
                return num
    return None


def validate_whats_new_text(text: str) -> str:
    if len(text) > MAX_WHATS_NEW_CHARS:
        raise SubmissionError(
            f"Release notes (whatsNew) exceed Apple's {MAX_WHATS_NEW_CHARS}-character limit "
            f"(got {len(text)} characters)"
        )
    return text


def parse_asc_validate_blocking(payload: Mapping[str, Any]) -> list[str]:
    """Extract blocking errors from `asc validate --output json`."""
    blocking: list[str] = []

    checks = payload.get("checks") or payload.get("issues")
    if isinstance(checks, list):
        for entry in checks:
            if not isinstance(entry, Mapping):
                continue
            sev = str(entry.get("severity") or entry.get("level") or "").lower()
            if sev not in ("error", "blocking", "fail"):
                continue
            msg = str(entry.get("message") or entry.get("detail") or entry.get("id") or entry)
            field = str(entry.get("field") or "").strip()
            check_id = str(entry.get("id") or "").strip()
            qualifier = " / ".join(p for p in (check_id, field) if p and p != msg)
            blocking.append(f"({qualifier}): {msg}" if qualifier else msg)
    else:
        errors = payload.get("errors")
        if isinstance(errors, list):
            for item in errors:
                if isinstance(item, Mapping):
                    msg = str(item.get("message") or item.get("detail") or item)
                    field = str(item.get("field") or "").strip()
                    check_id = str(item.get("id") or "").strip()
                    qualifier = " / ".join(p for p in (check_id, field) if p and p != msg)
                    blocking.append(f"({qualifier}): {msg}" if qualifier else msg)
                else:
                    blocking.append(str(item))

    summary = payload.get("summary")
    if isinstance(summary, Mapping) and not blocking:
        for key in ("blocking", "errors"):
            count = summary.get(key)
            if isinstance(count, int) and count > 0:
                blocking.append(f"asc validate summary reported {count} {key} issue(s)")
    return blocking


def load_release_notes_text(
    *,
    release_notes_file: Path | None,
    target: str,
    repo_root: Path = REPO_ROOT,
) -> str:
    if release_notes_file is not None:
        if not release_notes_file.is_file():
            raise SubmissionError(f"Release notes file not found: {release_notes_file}")
        return release_notes_file.read_text(encoding="utf-8").strip()

    default_subdir = "ios" if target == "ios" else "macos-safari"
    default_path = repo_root / "fastlane" / "metadata" / default_subdir / DEFAULT_LOCALE / "release_notes.txt"
    if default_path.is_file():
        return default_path.read_text(encoding="utf-8").strip()
    return ""


def parse_deploy_testflight_output(output: str) -> tuple[str | None, str | None]:
    """Extract `(build_id, build_number)` printed by `scripts/deploy_testflight.sh --wait`."""
    build_id_match = re.search(r"build id\s+([A-Za-z0-9-]+)", output)
    build_num_match = re.search(r"Suzaku\s+[0-9.]+\s+\((\d+)\)", output)
    return (
        build_id_match.group(1) if build_id_match else None,
        build_num_match.group(1) if build_num_match else None,
    )


def verify_app_sandbox_entitlement(
    bundle_path: Path,
    *,
    runner: CommandRunner = default_runner,
    env: Mapping[str, str] | None = None,
) -> None:
    res = _run_checked(
        runner,
        ["codesign", "-d", "--entitlements", ":-", str(bundle_path)],
        label=f"codesign entitlements check ({bundle_path.name})",
        env=env,
    )
    raw = res.stdout or ""
    xml_start = raw.find("<?xml")
    if xml_start < 0:
        raise SubmissionError(
            f"codesign entitlements output for {bundle_path.name} did not contain an XML plist"
        )
    try:
        entitlements = plistlib.loads(raw[xml_start:].encode("utf-8"))
    except Exception as exc:
        raise SubmissionError(f"Failed to parse entitlements plist for {bundle_path.name}: {exc}") from exc

    if not isinstance(entitlements, Mapping) or entitlements.get("com.apple.security.app-sandbox") is not True:
        raise SubmissionError(
            f"{bundle_path.name} is missing com.apple.security.app-sandbox=<true/> "
            f"(found: {entitlements.get('com.apple.security.app-sandbox') if isinstance(entitlements, Mapping) else None!r})"
        )


def parse_security_keychain_list(output: str) -> list[str]:
    keychains: list[str] = []
    for line in output.splitlines():
        stripped = line.strip()
        if not stripped:
            continue
        if stripped.startswith('"') and stripped.endswith('"'):
            stripped = stripped[1:-1]
        if stripped and stripped not in keychains:
            keychains.append(stripped)
    return keychains


def prepare_macos_export_options(source_plist: Path, dest_plist: Path) -> Path:
    if not source_plist.is_file():
        raise SubmissionError(f"ExportOptions.plist not found: {source_plist}")
    data = plistlib.loads(source_plist.read_bytes())
    if not isinstance(data, dict):
        raise SubmissionError(f"ExportOptions.plist must contain a plist dict: {source_plist}")
    updated = dict(data)
    updated["installerSigningCertificate"] = INSTALLER_SIGNING_CERTIFICATE
    dest_plist.write_bytes(plistlib.dumps(updated, fmt=plistlib.FMT_XML))
    return dest_plist


def build_and_export_macos_safari_pkg(
    *,
    repo_root: Path,
    version: str,
    build_number: int,
    env: Mapping[str, str],
    runner: CommandRunner = default_runner,
) -> Path:
    safari_dir = repo_root / "extensions" / "safari-macos"
    xcode_project = safari_dir / "SuzakuSafariMac.xcodeproj"
    source_export_options = safari_dir / "ExportOptions.plist"
    build_dir = safari_dir / "build"
    archive_path = build_dir / "SuzakuClipperSafari.xcarchive"
    export_dir = build_dir / "export"

    home = Path(env.get("HOME") or str(Path.home()))
    derived_data = Path(
        env.get("SUZAKU_SAFARI_MAC_DERIVED_DATA")
        or str(home / ".cache" / "phoenix-ci" / "DerivedData-safari-mac")
    )

    key_file = Path(
        env.get("MAC_INSTALLER_KEY_FILE")
        or str(home / ".claude" / "secrets" / "mac-installer-dist.key")
    )
    pem_file = Path(
        env.get("MAC_INSTALLER_PEM_FILE")
        or str(home / ".claude" / "secrets" / "mac-installer-dist.pem")
    )
    if not key_file.is_file():
        raise SubmissionError(f"Mac Installer private key not found: {key_file}")
    if not pem_file.is_file():
        raise SubmissionError(f"Mac Installer certificate PEM not found: {pem_file}")

    # Clean stale archive/export staging inside repo build dir.
    shutil.rmtree(archive_path, ignore_errors=True)
    shutil.rmtree(export_dir, ignore_errors=True)
    build_dir.mkdir(parents=True, exist_ok=True)
    derived_data.mkdir(parents=True, exist_ok=True)
    shutil.rmtree(
        derived_data
        / "Build"
        / "Intermediates.noindex"
        / "ArchiveIntermediates"
        / DEFAULT_SAFARI_MAC_SCHEME
        / "InstallationBuildProductsLocation",
        ignore_errors=True,
    )

    # 1. Archive with full code signing enabled under umask 022.
    prev_umask = os.umask(0o022)
    try:
        print(f"==> [macos-safari] Archiving {DEFAULT_SAFARI_MAC_SCHEME} {version} ({build_number})...")
        _run_checked(
            runner,
            [
                "xcodebuild",
                "archive",
                "-project",
                str(xcode_project),
                "-scheme",
                DEFAULT_SAFARI_MAC_SCHEME,
                "-configuration",
                "Release",
                "-destination",
                "generic/platform=macOS",
                "-derivedDataPath",
                str(derived_data),
                "-archivePath",
                str(archive_path),
                "COMPILER_INDEX_STORE_ENABLE=NO",
                f"MARKETING_VERSION={version}",
                f"CURRENT_PROJECT_VERSION={build_number}",
            ],
            label="xcodebuild archive (macos-safari)",
            env=env,
            cwd=repo_root,
        )
    finally:
        os.umask(prev_umask)

    # 2. Verify App Sandbox entitlement on both .app and .appex.
    app_in_archive = archive_path / "Products" / "Applications" / DEFAULT_SAFARI_MAC_APP_NAME
    ext_in_archive = app_in_archive / "Contents" / "PlugIns" / DEFAULT_SAFARI_MAC_EXT_NAME
    if not app_in_archive.is_dir():
        raise SubmissionError(f"Archive missing app bundle: {app_in_archive}")
    if not ext_in_archive.is_dir():
        raise SubmissionError(f"Archive missing Safari extension bundle: {ext_in_archive}")

    verify_app_sandbox_entitlement(app_in_archive, runner=runner, env=env)
    verify_app_sandbox_entitlement(ext_in_archive, runner=runner, env=env)
    print("==> [macos-safari] Verified com.apple.security.app-sandbox=<true/> on .app and .appex")

    # 3. Export signed .pkg using a temporary non-interactive keychain with guaranteed cleanup.
    login_keychain = str(home / "Library" / "Keychains" / "login.keychain-db")
    list_res = runner(["security", "list-keychains", "-d", "user"], env, repo_root)
    original_keychains = parse_security_keychain_list(list_res.stdout if list_res.returncode == 0 else "")
    if not original_keychains:
        original_keychains = [login_keychain]
    elif not any(Path(k).name == "login.keychain-db" for k in original_keychains):
        original_keychains.append(login_keychain)

    temp_root = env.get("RUNNER_TEMP") or tempfile.gettempdir()
    kc_password = secrets.token_hex(24)
    p12_password = secrets.token_hex(24)
    ephemeral_secrets = (kc_password, p12_password)

    prev_umask = os.umask(0o077)
    temp_dir: Path | None = None
    temp_keychain: Path | None = None
    temp_p12: Path | None = None
    prev_sigterm_handler: Any = None
    installed_sigterm = False
    if hasattr(signal, "SIGTERM") and threading.current_thread() is threading.main_thread():
        def _handle_sigterm(signum: int, _frame: Any) -> None:
            raise SystemExit(128 + signum)

        prev_sigterm_handler = signal.signal(signal.SIGTERM, _handle_sigterm)
        installed_sigterm = True
    try:
        temp_dir = Path(tempfile.mkdtemp(prefix="suzaku-mac-installer-", dir=temp_root))
        temp_keychain = temp_dir / "mac-installer.keychain-db"
        temp_p12 = temp_dir / "mac-installer.p12"
        temp_export_plist = temp_dir / "ExportOptions.plist"

        # Prefer macOS system LibreSSL (/usr/bin/openssl) when present so PKCS12 ciphers
        # remain compatible with `security import` even if Homebrew OpenSSL 3 is on PATH.
        openssl_bin = "/usr/bin/openssl" if Path("/usr/bin/openssl").is_file() else "openssl"
        p12_env = dict(env)
        p12_env["SUZAKU_P12_PASS"] = p12_password

        _run_checked(
            runner,
            [
                openssl_bin,
                "pkcs12",
                "-export",
                "-inkey",
                str(key_file),
                "-in",
                str(pem_file),
                "-out",
                str(temp_p12),
                "-passout",
                "env:SUZAKU_P12_PASS",
            ],
            label="openssl pkcs12 export (mac installer identity)",
            env=p12_env,
            cwd=repo_root,
            extra_secrets=ephemeral_secrets,
        )

        _run_checked(
            runner,
            ["security", "create-keychain", "-p", kc_password, str(temp_keychain)],
            label="security create-keychain",
            env=env,
            cwd=repo_root,
            extra_secrets=ephemeral_secrets,
        )
        _run_checked(
            runner,
            ["security", "set-keychain-settings", "-lut", "7200", str(temp_keychain)],
            label="security set-keychain-settings",
            env=env,
            cwd=repo_root,
            extra_secrets=ephemeral_secrets,
        )
        _run_checked(
            runner,
            ["security", "unlock-keychain", "-p", kc_password, str(temp_keychain)],
            label="security unlock-keychain",
            env=env,
            cwd=repo_root,
            extra_secrets=ephemeral_secrets,
        )
        _run_checked(
            runner,
            [
                "security",
                "import",
                str(temp_p12),
                "-k",
                str(temp_keychain),
                "-f",
                "pkcs12",
                "-P",
                p12_password,
                "-T",
                "/usr/bin/codesign",
                "-T",
                "/usr/bin/productbuild",
                "-T",
                "/usr/bin/productsign",
                "-T",
                "/usr/bin/pkgbuild",
            ],
            label="security import (mac installer p12)",
            env=env,
            cwd=repo_root,
            extra_secrets=ephemeral_secrets,
        )
        temp_p12.unlink(missing_ok=True)

        _run_checked(
            runner,
            [
                "security",
                "set-key-partition-list",
                "-S",
                "apple-tool:,apple:,codesign:",
                "-s",
                "-k",
                kc_password,
                str(temp_keychain),
            ],
            label="security set-key-partition-list",
            env=env,
            cwd=repo_root,
            extra_secrets=ephemeral_secrets,
        )
        _run_checked(
            runner,
            ["security", "list-keychains", "-d", "user", "-s", str(temp_keychain), *original_keychains],
            label="security list-keychains (add temp keychain)",
            env=env,
            cwd=repo_root,
            extra_secrets=ephemeral_secrets,
        )

        # Switch to umask 022 for exportArchive so exported bundle/pkg permissions satisfy Apple.
        os.umask(0o022)
        prepare_macos_export_options(source_export_options, temp_export_plist)
        print("==> [macos-safari] Exporting signed Mac App Store .pkg...")
        _run_checked(
            runner,
            [
                "xcodebuild",
                "-exportArchive",
                "-archivePath",
                str(archive_path),
                "-exportPath",
                str(export_dir),
                "-exportOptionsPlist",
                str(temp_export_plist),
            ],
            label="xcodebuild -exportArchive (macos-safari)",
            env=env,
            cwd=repo_root,
            extra_secrets=ephemeral_secrets,
        )
    finally:
        # Always restore user keychain search list (including login.keychain-db), delete temp keychain,
        # remove temp secret material, restore original umask, and restore SIGTERM handler.
        try:
            runner(["security", "list-keychains", "-d", "user", "-s", *original_keychains], env, repo_root)
        except Exception:
            pass
        if temp_keychain is not None:
            try:
                runner(["security", "delete-keychain", str(temp_keychain)], env, repo_root)
            except Exception:
                pass
        if temp_p12 is not None:
            temp_p12.unlink(missing_ok=True)
        if temp_dir is not None:
            shutil.rmtree(temp_dir, ignore_errors=True)
        os.umask(prev_umask)
        if installed_sigterm:
            signal.signal(signal.SIGTERM, prev_sigterm_handler)

    pkgs = sorted(p for p in export_dir.glob("*.pkg") if p.is_file())
    if len(pkgs) != 1:
        raise SubmissionError(
            f"Expected exactly 1 exported .pkg in {export_dir}, found {len(pkgs)}: {[p.name for p in pkgs]}"
        )
    pkg_path = pkgs[0]
    if pkg_path.stat().st_size <= 0:
        raise SubmissionError(f"Exported .pkg is empty: {pkg_path}")
    return pkg_path


def render_asc_receipt(receipt: AscSubmissionReceipt) -> str:
    store_title = "Apple iOS / iPadOS App Store" if receipt.target == "ios" else "Mac App Store (`Suzaku Clipper for Safari`)"
    lines = [
        f"## {store_title} Submission (`v{receipt.version}`)",
        "",
        "| Field | Value |",
        "| --- | --- |",
        f"| App ID | `{receipt.app_id}` |",
        f"| Platform | `{receipt.platform}` |",
        f"| Version | `{receipt.version}` |",
        f"| Outcome | `{receipt.status}` |",
    ]
    if receipt.version_id:
        lines.append(f"| App Store Version ID | `{receipt.version_id}` |")
    if receipt.build_number:
        lines.append(f"| Build Number | `{receipt.build_number}` |")
    if receipt.build_id:
        lines.append(f"| Build ID | `{receipt.build_id}` |")
    lines.append(f"| `whatsNew` Updated | `{'yes' if receipt.whats_new_updated else 'no'}` |")
    if receipt.details:
        safe_details = receipt.details.replace("|", "/").replace("\n", " ")
        lines.append(f"| Details | {safe_details} |")
    return "\n".join(lines) + "\n"


def _plan_asc_dry_run_steps(
    *,
    target: str,
    app_id: str,
    platform: str,
    version: str,
    release_notes_text: str,
) -> list[str]:
    steps = [
        format_shell(["asc", "versions", "list", "--app", app_id, "--platform", platform, "--paginate", "--output", "json"]),
        format_shell(
            [
                "asc",
                "versions",
                "create",
                "--app",
                app_id,
                "--version",
                version,
                "--platform",
                platform,
                "--release-type",
                "AFTER_APPROVAL",
                "--output",
                "json",
            ]
        )
        + "  # (or reuse existing editable version & ensure releaseType=AFTER_APPROVAL; skip if already submitted/live)",
    ]
    if release_notes_text:
        steps.append(
            format_shell(
                [
                    "asc",
                    "localizations",
                    "update",
                    "--version",
                    "<VERSION_ID>",
                    "--locale",
                    DEFAULT_LOCALE,
                    "--whats-new",
                    "<RELEASE_NOTES>",
                    "--output",
                    "json",
                ]
            )
            + "  # (only when a prior live version exists)"
        )
    if target == "ios":
        steps.extend(
            [
                format_shell(["./scripts/deploy_testflight.sh", "--skip-js-checks", "--wait", "--app-id", app_id]),
                format_shell(
                    [
                        "asc",
                        "builds",
                        "list",
                        "--app",
                        app_id,
                        "--version",
                        version,
                        "--platform",
                        platform,
                        "--processing-state",
                        "VALID",
                        "--sort",
                        "-uploadedDate",
                        "--output",
                        "json",
                    ]
                ),
            ]
        )
    else:
        steps.extend(
            [
                format_shell(
                    [
                        "asc",
                        "builds",
                        "list",
                        "--app",
                        app_id,
                        "--platform",
                        platform,
                        "--processing-state",
                        "all",
                        "--paginate",
                        "--output",
                        "json",
                    ]
                )
                + "  # compute next build number",
                f"umask 022 && xcodebuild archive -project extensions/safari-macos/SuzakuSafariMac.xcodeproj "
                f"-scheme {shlex.quote(DEFAULT_SAFARI_MAC_SCHEME)} -configuration Release "
                f"-destination generic/platform=macOS COMPILER_INDEX_STORE_ENABLE=NO "
                f"MARKETING_VERSION={version} CURRENT_PROJECT_VERSION=<NEXT_BUILD_NUMBER>",
                "codesign -d --entitlements :- <.app and .appex>  # verify com.apple.security.app-sandbox=<true/>",
                f"umask 077 temp keychain (mac-installer-dist.{{key,pem}}) + umask 022 xcodebuild -exportArchive "
                f"(installerSigningCertificate={INSTALLER_SIGNING_CERTIFICATE!r}) + finally restore login.keychain-db",
                format_shell(
                    [
                        "asc",
                        "builds",
                        "upload",
                        "--app",
                        app_id,
                        "--pkg",
                        "<EXPORTED_PKG>",
                        "--version",
                        version,
                        "--build-number",
                        "<NEXT_BUILD_NUMBER>",
                        "--wait",
                        "--output",
                        "json",
                    ]
                ),
            ]
        )
    steps.extend(
        [
            format_shell(["asc", "versions", "attach-build", "--version-id", "<VERSION_ID>", "--build-id", "<BUILD_ID>", "--output", "json"]),
            format_shell(["asc", "validate", "--app", app_id, "--version-id", "<VERSION_ID>", "--platform", platform, "--output", "json"]),
            format_shell(
                [
                    "asc",
                    "review",
                    "submit",
                    "--app",
                    app_id,
                    "--version-id",
                    "<VERSION_ID>",
                    "--build-id",
                    "<BUILD_ID>",
                    "--platform",
                    platform,
                    "--confirm",
                    "--output",
                    "json",
                ]
            ),
        ]
    )
    return steps


def submit_asc_app(
    *,
    target: str,
    version: str,
    app_id: str | None = None,
    release_notes_file: Path | None = None,
    dry_run: bool = False,
    repo_root: Path = REPO_ROOT,
    env: Mapping[str, str] | None = None,
    runner: CommandRunner = default_runner,
) -> tuple[int, AscSubmissionReceipt]:
    if target not in ("ios", "macos-safari"):
        raise SubmissionError(f"Unsupported ASC target: {target}")
    if not VERSION_RE.fullmatch(version):
        raise SubmissionError(f"--version must be MAJOR.MINOR.PATCH (got {version!r})")

    effective_env = dict(os.environ if env is None else env)
    resolved_app_id = (app_id or "").strip() or (
        DEFAULT_IOS_APP_ID if target == "ios" else DEFAULT_MACOS_SAFARI_APP_ID
    )
    platform = "IOS" if target == "ios" else "MAC_OS"
    release_notes_text = load_release_notes_text(
        release_notes_file=release_notes_file,
        target=target,
        repo_root=repo_root,
    )

    if dry_run:
        planned = _plan_asc_dry_run_steps(
            target=target,
            app_id=resolved_app_id,
            platform=platform,
            version=version,
            release_notes_text=release_notes_text,
        )
        print(f"[DRY-RUN] [{target}] Planned {len(planned)} step(s) (no writes or store API calls executed):")
        for idx, step in enumerate(planned, 1):
            print(f"  {idx}. {step}")
        receipt = AscSubmissionReceipt(
            target=target,
            app_id=resolved_app_id,
            platform=platform,
            version=version,
            status="dry_run",
            details=f"{len(planned)} step(s) planned; no writes executed",
        )
        summary = render_asc_receipt(receipt)
        print("\n" + summary)
        append_step_summary(summary, env=effective_env)
        return 0, receipt

    # 1. Idempotency check: query existing versions for this app & platform.
    versions_payload = _run_asc_json(
        runner,
        [
            "asc",
            "versions",
            "list",
            "--app",
            resolved_app_id,
            "--platform",
            platform,
            "--paginate",
            "--output",
            "json",
        ],
        label=f"asc versions list ({target})",
        env=effective_env,
        cwd=repo_root,
    )
    raw_versions = versions_payload.get("data") if isinstance(versions_payload, Mapping) else []
    versions: list[Mapping[str, Any]] = [
        item
        for item in (raw_versions if isinstance(raw_versions, list) else [])
        if isinstance(item, Mapping)
        and (
            not str(item.get("attributes", {}).get("platform") or "")
            or str(item.get("attributes", {}).get("platform")) == platform
        )
    ]

    exact_match: Mapping[str, Any] | None = None
    editable_other: Mapping[str, Any] | None = None
    for item in versions:
        attrs = item.get("attributes") if isinstance(item.get("attributes"), Mapping) else {}
        ver_str = str(attrs.get("versionString") or "").strip()
        if ver_str == version:
            exact_match = item
            break
    if exact_match is None:
        for item in versions:
            if is_editable_version(item):
                editable_other = item
                break

    # 2. Reuse / skip / create App Store version.
    version_id: str
    if exact_match is not None:
        existing_id = str(exact_match.get("id") or "").strip()
        existing_state = display_version_state(exact_match)
        if is_submitted_or_live_version(exact_match):
            notice = f"Version {version} already exists in state {existing_state}; skipping without disrupting review."
            print(f"::notice::[{target}] {notice}")
            receipt = AscSubmissionReceipt(
                target=target,
                app_id=resolved_app_id,
                platform=platform,
                version=version,
                status="already_submitted",
                version_id=existing_id or None,
                details=notice,
            )
            summary = render_asc_receipt(receipt)
            print("\n" + summary)
            append_step_summary(summary, env=effective_env)
            return 0, receipt
        if not is_editable_version(exact_match):
            raise SubmissionError(
                f"[{target}] Version {version} (id={existing_id}) exists in non-editable state {existing_state}"
            )
        version_id = existing_id
        attrs = exact_match.get("attributes") if isinstance(exact_match.get("attributes"), Mapping) else {}
        if str(attrs.get("releaseType") or "") != "AFTER_APPROVAL":
            print(f"==> [{target}] Updating editable version {version} ({version_id}) to releaseType=AFTER_APPROVAL...")
            _run_asc_json(
                runner,
                [
                    "asc",
                    "versions",
                    "update",
                    "--version-id",
                    version_id,
                    "--release-type",
                    "AFTER_APPROVAL",
                    "--output",
                    "json",
                ],
                label=f"asc versions update ({target})",
                env=effective_env,
                cwd=repo_root,
            )
    elif editable_other is not None:
        version_id = str(editable_other.get("id") or "").strip()
        old_ver = str(editable_other.get("attributes", {}).get("versionString") or "")
        print(
            f"==> [{target}] Reusing editable version {version_id} ({old_ver} -> {version}, releaseType=AFTER_APPROVAL)..."
        )
        _run_asc_json(
            runner,
            [
                "asc",
                "versions",
                "update",
                "--version-id",
                version_id,
                "--version",
                version,
                "--release-type",
                "AFTER_APPROVAL",
                "--output",
                "json",
            ],
            label=f"asc versions update ({target})",
            env=effective_env,
            cwd=repo_root,
        )
    else:
        print(f"==> [{target}] Creating App Store version {version} (platform={platform}, releaseType=AFTER_APPROVAL)...")
        created = _run_asc_json(
            runner,
            [
                "asc",
                "versions",
                "create",
                "--app",
                resolved_app_id,
                "--version",
                version,
                "--platform",
                platform,
                "--release-type",
                "AFTER_APPROVAL",
                "--output",
                "json",
            ],
            label=f"asc versions create ({target})",
            env=effective_env,
            cwd=repo_root,
        )
        created_data = created.get("data") if isinstance(created, Mapping) else None
        version_id = str(created_data.get("id") or "").strip() if isinstance(created_data, Mapping) else ""
        if not version_id:
            raise SubmissionError(f"[{target}] asc versions create did not return a version ID")

    # 3. Conditionally update `whatsNew` only when a prior live/approved version already exists.
    prior_live = has_prior_live_version(
        versions,
        current_version_id=version_id,
        target_version=version,
    )
    whats_new_updated = False
    if prior_live and release_notes_text:
        validated_notes = validate_whats_new_text(release_notes_text)
        print(f"==> [{target}] Updating {DEFAULT_LOCALE} whatsNew for version {version}...")
        _run_checked(
            runner,
            [
                "asc",
                "localizations",
                "update",
                "--version",
                version_id,
                "--locale",
                DEFAULT_LOCALE,
                "--whats-new",
                validated_notes,
                "--output",
                "json",
            ],
            label=f"asc localizations update whatsNew ({target})",
            env=effective_env,
            cwd=repo_root,
        )
        whats_new_updated = True
    elif not prior_live:
        print(f"==> [{target}] Skipping whatsNew update (initial release: no prior live version in ASC)")
    else:
        print(f"==> [{target}] Skipping whatsNew update (no release notes text provided)")

    # 4. Build & upload.
    build_id: str | None = None
    build_number: str | None = None
    if target == "ios":
        print(f"==> [ios] Building and uploading via scripts/deploy_testflight.sh --skip-js-checks --wait...")
        deploy_res = _run_checked(
            runner,
            [
                "./scripts/deploy_testflight.sh",
                "--skip-js-checks",
                "--wait",
                "--app-id",
                resolved_app_id,
            ],
            label="deploy_testflight.sh",
            env=effective_env,
            cwd=repo_root,
        )
        parsed_build_id, parsed_build_num = parse_deploy_testflight_output(
            f"{deploy_res.stdout}\n{deploy_res.stderr}"
        )
        builds_payload = _run_asc_json(
            runner,
            [
                "asc",
                "builds",
                "list",
                "--app",
                resolved_app_id,
                "--version",
                version,
                "--platform",
                platform,
                "--processing-state",
                "VALID",
                "--sort",
                "-uploadedDate",
                "--output",
                "json",
            ],
            label="asc builds list (ios)",
            env=effective_env,
            cwd=repo_root,
        )
        if parsed_build_id:
            if parsed_build_num:
                found_id, found_num = select_valid_build_id(
                    builds_payload,
                    preferred_build_number=parsed_build_num,
                    strict_preferred=True,
                )
                build_id = found_id or parsed_build_id
                build_number = found_num or parsed_build_num
            else:
                build_id = parsed_build_id
                build_number = find_build_number_by_id(builds_payload, parsed_build_id)
        else:
            found_id, found_num = select_valid_build_id(
                builds_payload,
                preferred_build_number=parsed_build_num,
            )
            build_id = found_id
            build_number = found_num or parsed_build_num
        if not build_id:
            raise SubmissionError(f"[ios] No VALID build found in ASC for version {version}")
    else:
        all_builds_payload = _run_asc_json(
            runner,
            [
                "asc",
                "builds",
                "list",
                "--app",
                resolved_app_id,
                "--platform",
                platform,
                "--processing-state",
                "all",
                "--paginate",
                "--output",
                "json",
            ],
            label="asc builds list (macos-safari next build number)",
            env=effective_env,
            cwd=repo_root,
        )
        next_build_num = compute_next_build_number(all_builds_payload)
        build_number = str(next_build_num)
        pkg_path = build_and_export_macos_safari_pkg(
            repo_root=repo_root,
            version=version,
            build_number=next_build_num,
            env=effective_env,
            runner=runner,
        )
        print(f"==> [macos-safari] Uploading {pkg_path.name} ({version} build {build_number}) to ASC...")
        upload_payload = _run_asc_json(
            runner,
            [
                "asc",
                "builds",
                "upload",
                "--app",
                resolved_app_id,
                "--pkg",
                str(pkg_path),
                "--version",
                version,
                "--build-number",
                build_number,
                "--wait",
                "--output",
                "json",
            ],
            label="asc builds upload (macos-safari)",
            env=effective_env,
            cwd=repo_root,
        )
        if isinstance(upload_payload, Mapping):
            raw_bid = upload_payload.get("buildId")
            if not raw_bid and isinstance(upload_payload.get("data"), Mapping):
                raw_bid = upload_payload["data"].get("id")
            if raw_bid:
                build_id = str(raw_bid).strip()
        if not build_id:
            builds_payload = _run_asc_json(
                runner,
                [
                    "asc",
                    "builds",
                    "list",
                    "--app",
                    resolved_app_id,
                    "--version",
                    version,
                    "--platform",
                    platform,
                    "--build-number",
                    build_number,
                    "--processing-state",
                    "VALID",
                    "--output",
                    "json",
                ],
                label="asc builds list (macos-safari uploaded build)",
                env=effective_env,
                cwd=repo_root,
            )
            build_id, _ = select_valid_build_id(
                builds_payload,
                preferred_build_number=build_number,
                strict_preferred=True,
            )
        if not build_id:
            raise SubmissionError(
                f"[macos-safari] Uploaded build {build_number} for version {version} did not resolve to a VALID build ID"
            )

    # 5. Attach VALID build to the version.
    print(f"==> [{target}] Attaching build {build_id} to version {version_id}...")
    _run_checked(
        runner,
        [
            "asc",
            "versions",
            "attach-build",
            "--version-id",
            version_id,
            "--build-id",
            build_id,
            "--output",
            "json",
        ],
        label=f"asc versions attach-build ({target})",
        env=effective_env,
        cwd=repo_root,
    )

    # 6. Validate version before submission; abort if any blocking errors remain.
    print(f"==> [{target}] Running asc validate for version {version_id}...")
    val_res = runner(
        [
            "asc",
            "validate",
            "--app",
            resolved_app_id,
            "--version-id",
            version_id,
            "--platform",
            platform,
            "--output",
            "json",
        ],
        effective_env,
        repo_root,
    )
    blocking_errors: list[str] = []
    if val_res.stdout.strip():
        try:
            val_payload = _parse_json_output(val_res.stdout, f"asc validate ({target})")
            if isinstance(val_payload, Mapping):
                blocking_errors = parse_asc_validate_blocking(val_payload)
        except SubmissionError:
            if val_res.returncode != 0:
                blocking_errors = [
                    redact_secrets(val_res.stderr.strip() or val_res.stdout.strip(), env=effective_env)
                ]
    if val_res.returncode != 0 and not blocking_errors:
        blocking_errors = [
            f"asc validate exited {val_res.returncode}: "
            + redact_secrets((val_res.stderr or val_res.stdout).strip()[:400], env=effective_env)
        ]
    if blocking_errors:
        bullets = "\n".join(f"  - {err}" for err in blocking_errors)
        raise SubmissionError(f"[{target}] asc validate reported blocking error(s); aborting submission:\n{bullets}")

    # 7. Submit for App Review.
    print(f"==> [{target}] Submitting version {version} (build {build_id}) for App Review...")
    _run_checked(
        runner,
        [
            "asc",
            "review",
            "submit",
            "--app",
            resolved_app_id,
            "--version-id",
            version_id,
            "--build-id",
            build_id,
            "--platform",
            platform,
            "--confirm",
            "--output",
            "json",
        ],
        label=f"asc review submit ({target})",
        env=effective_env,
        cwd=repo_root,
    )

    receipt = AscSubmissionReceipt(
        target=target,
        app_id=resolved_app_id,
        platform=platform,
        version=version,
        status="submitted",
        version_id=version_id,
        build_number=build_number,
        build_id=build_id,
        whats_new_updated=whats_new_updated,
        details="Validated and submitted for App Review (releaseType=AFTER_APPROVAL)",
    )
    summary = render_asc_receipt(receipt)
    print("\n" + summary)
    append_step_summary(summary, env=effective_env)
    return 0, receipt


# ---------------------------------------------------------------------------
# CLI Entrypoint
# ---------------------------------------------------------------------------


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Automated 5-store release submission CLI for Suzaku."
    )
    parser.add_argument(
        "--target",
        required=True,
        choices=("extensions", "ios", "macos-safari"),
        help="Store target to submit.",
    )
    parser.add_argument(
        "--version",
        default="",
        help="Release version X.Y.Z (required for ios and macos-safari; optional for extensions).",
    )
    parser.add_argument(
        "--release-notes-file",
        type=Path,
        default=None,
        help="Optional release notes text file for ASC whatsNew on non-initial releases.",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Print planned steps/commands without executing writes or calling store APIs.",
    )
    parser.add_argument(
        "--app-id",
        default="",
        help=(
            f"Optional App Store Connect app ID override "
            f"(defaults: ios={DEFAULT_IOS_APP_ID}, macos-safari={DEFAULT_MACOS_SAFARI_APP_ID})."
        ),
    )
    args = parser.parse_args(argv)
    if args.target in ("ios", "macos-safari") and not args.version.strip():
        parser.error(f"--version is required for --target {args.target}")
    return args


def main(
    argv: Sequence[str] | None = None,
    *,
    repo_root: Path = REPO_ROOT,
    env: Mapping[str, str] | None = None,
    runner: CommandRunner = default_runner,
) -> int:
    args = parse_args(argv)
    try:
        if args.target == "extensions":
            code, _ = submit_extensions(
                repo_root=repo_root,
                version=args.version.strip() or None,
                dry_run=args.dry_run,
                env=env,
                runner=runner,
            )
            return code
        code, _ = submit_asc_app(
            target=args.target,
            version=args.version.strip(),
            app_id=args.app_id.strip() or None,
            release_notes_file=args.release_notes_file,
            dry_run=args.dry_run,
            repo_root=repo_root,
            env=env,
            runner=runner,
        )
        return code
    except SubmissionError as exc:
        print(f"::error::{redact_secrets(str(exc), env=env)}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
