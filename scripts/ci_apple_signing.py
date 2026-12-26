"""Install dedicated signing credentials on a disposable GitHub macOS runner."""

from __future__ import annotations

import base64
import os
from pathlib import Path
import plistlib
import re
import secrets
import shutil
import subprocess
import sys

PROFILES = {
    "ios": {
        "com.lipphardt.suzaku": "IOS_APP_PROFILE_BASE64",
        "com.lipphardt.suzaku.share": "IOS_SHARE_PROFILE_BASE64",
        "com.lipphardt.suzaku.safari": "IOS_SAFARI_PROFILE_BASE64",
    },
    "macos-safari": {
        "com.lipphardt.suzaku.safari-mac": "MAC_APP_PROFILE_BASE64",
        "com.lipphardt.suzaku.safari-mac.extension": "MAC_EXTENSION_PROFILE_BASE64",
    },
}


def security(*args: str) -> bytes:
    # Some security commands take a password argument. Never report the full command.
    result = subprocess.run(["/usr/bin/security", *args], capture_output=True)
    if result.returncode:
        raise SystemExit(f"security {args[0]} failed ({result.returncode})")
    return result.stdout


def decode(name: str) -> bytes:
    value = os.environ.pop(name, "")
    if not value:
        raise SystemExit(f"Missing apple-signing secret {name}")
    return base64.b64decode(value, validate=True)


def select_profiles(target: str, root: Path, profiles: dict[str, str]) -> None:
    """Match each target's manual signing settings and export map to its CI profile."""
    folder = root / ("mobile/ios" if target == "ios" else "extensions/safari-macos")
    project = "NitroUI" if target == "ios" else "SuzakuSafariMac"
    settings = folder / f"{project}.xcodeproj/project.pbxproj"
    options = folder / "ExportOptions.plist"
    specifiers = settings.read_text()
    export = plistlib.loads(options.read_bytes())
    local = export["provisioningProfiles"]
    if profiles.keys() != local.keys() or profiles.keys() != PROFILES[target].keys():
        raise ValueError("Unexpected provisioning profile bundle IDs")
    for bundle, name in profiles.items():
        old = local[bundle]
        if name != old + " CI" or specifiers.count(f'= "{old}";') != 1:
            raise ValueError(f"Unexpected signing configuration for {bundle}")
        specifiers = specifiers.replace(f'= "{old}";', f'= "{name}";')
    export["provisioningProfiles"] = profiles
    settings.write_text(specifiers)
    options.write_bytes(plistlib.dumps(export))


def install(target: str, work: Path, profile_dir: Path) -> None:
    work.mkdir(mode=0o700)
    profile_dir.mkdir(parents=True, exist_ok=True)
    signing = work / "signing.keychain-db"
    password = secrets.token_hex(32)
    p12 = work / "distribution.p12"
    p12.write_bytes(decode("APPLE_DISTRIBUTION_P12_BASE64"))
    original = security("list-keychains", "-d", "user").decode()
    keychains = [s.strip().strip('"') for s in original.splitlines() if s.strip()]
    security("create-keychain", "-p", password, str(signing))
    security("set-keychain-settings", "-lut", "21600", str(signing))
    security("unlock-keychain", "-p", password, str(signing))
    security("import", str(p12), "-k", str(signing), "-P", os.environ.pop("APPLE_DISTRIBUTION_P12_PASSWORD"),
             "-T", "/usr/bin/codesign", "-T", "/usr/bin/security")
    p12.unlink()
    security("set-key-partition-list", "-S", "apple-tool:,apple:,codesign:", "-s", "-k", password, str(signing))
    security("list-keychains", "-d", "user", "-s", str(signing), *keychains)
    if b"Apple Distribution:" not in security("find-identity", "-v", "-p", "codesigning", str(signing)):
        raise SystemExit("No valid Apple Distribution identity in the temporary keychain")

    profiles = {}
    for bundle, variable in PROFILES[target].items():
        data = decode(variable)
        source = work / variable
        source.write_bytes(data)
        profile = plistlib.loads(security("cms", "-D", "-i", str(source)))
        entitlements = profile["Entitlements"]
        app_id = entitlements.get("application-identifier") or entitlements.get("com.apple.application-identifier")
        if app_id != "C8ADLLAK57." + bundle or not re.fullmatch(r"[0-9A-Fa-f-]{36}", profile["UUID"]):
            raise ValueError(f"Wrong profile for {bundle}")
        profiles[bundle] = profile["Name"]
        extension = "mobileprovision" if target == "ios" else "provisionprofile"
        filename = f'{profile["UUID"]}.{extension}'
        with (work / "profiles").open("a") as manifest:
            print(filename, file=manifest)
        (profile_dir / filename).write_bytes(data)
    select_profiles(target, Path.cwd(), profiles)

    with Path(os.environ["GITHUB_ENV"]).open("a") as github_env:
        print("SUZAKU_CI_PROFILES=1", file=github_env)
        for name, path in [("ASC_PRIVATE_KEY", "AuthKey.p8"), ("MAC_INSTALLER_KEY", "installer.key"),
                           ("MAC_INSTALLER_PEM", "installer.pem")]:
            if name == "ASC_PRIVATE_KEY" and not os.environ.get(name + "_BASE64"):
                continue
            if name != "ASC_PRIVATE_KEY" and target != "macos-safari":
                continue
            destination = work / path
            destination.write_bytes(decode(name + "_BASE64"))
            var = "ASC_PRIVATE_KEY_PATH" if name == "ASC_PRIVATE_KEY" else name + "_FILE"
            print(f"{var}={destination}", file=github_env)


def cleanup(work: Path, profile_dir: Path) -> None:
    # Called even on cancellation, before the ephemeral machine is discarded.
    manifest = work / "profiles"
    if manifest.is_file():
        for name in manifest.read_text().splitlines():
            if re.fullmatch(r"[0-9A-Fa-f-]{36}\.(mobileprovision|provisionprofile)", name):
                (profile_dir / name).unlink(missing_ok=True)
    try:
        for keychain in [work / "signing.keychain-db", *work.parent.glob("suzaku-mac-installer-*/mac-installer.keychain-db")]:
            if keychain.exists():
                security("delete-keychain", str(keychain))
    finally:
        shutil.rmtree(work, ignore_errors=True)
        for staging in work.parent.glob("suzaku-mac-installer-*"):
            shutil.rmtree(staging, ignore_errors=True)


if __name__ == "__main__":
    if os.getenv("GITHUB_ACTIONS") != "true" or os.getenv("RUNNER_ENVIRONMENT") != "github-hosted" or sys.platform != "darwin":
        raise SystemExit("Signing setup requires a GitHub-hosted macOS runner")
    os.umask(0o077)
    directory = Path(os.environ["RUNNER_TEMP"]) / "suzaku-signing"
    profiles_dir = Path.home() / "Library/Developer/Xcode/UserData/Provisioning Profiles"
    if sys.argv[1:] == ["cleanup"]:
        cleanup(directory, profiles_dir)
    elif len(sys.argv) == 2 and sys.argv[1] in PROFILES:
        install(sys.argv[1], directory, profiles_dir)
    else:
        raise SystemExit("usage: ci_apple_signing.py ios|macos-safari|cleanup")
