"""Build WinGet and Scoop manifests for the exact, final Windows packages."""
from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess
import zipfile

ID = "Suzaku.Suzaku"
SCHEMA = "1.28.0"
UPGRADE = "{0C3C96A1-0A23-4FCE-B064-58665CA6F587}"
WINGET = "suzaku-winget.zip"
SCOOP = "suzaku.json"
REPO = "https://github.com/Fredddi43/suzaku"
HOME = "https://fredddi43.github.io/suzaku/"
DESCRIPTION = "Local media organizer and viewer for large libraries"


def product_code(installer: Path, version: str) -> str:
    """WiX generates a fresh product code for each build, even of one version."""
    table = subprocess.run(["msiinfo", "export", str(installer), "Property"],
                           capture_output=True, text=True, check=True).stdout
    properties = dict(row.split("\t", 1) for row in table.splitlines()[3:])
    for key, expected in {"Manufacturer": "Suzaku", "ProductName": "Suzaku", "ProductVersion": version,
                          "UpgradeCode": UPGRADE, "ALLUSERS": "2"}.items():
        if properties.get(key) != expected:
            raise ValueError(f"Unexpected MSI {key}")
    code = properties.get("ProductCode", "")
    if not re.fullmatch(r"\{[0-9A-F]{8}(?:-[0-9A-F]{4}){3}-[0-9A-F]{12}\}", code) or code == UPGRADE:
        raise ValueError("Invalid MSI product code")
    return code


def winget(version: str, url: str, digest: str, code: str) -> dict[str, str]:
    def document(kind, body):
        return (f"# yaml-language-server: $schema=https://aka.ms/winget-manifest.{kind}.{SCHEMA}.schema.json\n\n"
                f"PackageIdentifier: {ID}\nPackageVersion: {version}\n{body}\n"
                f"ManifestType: {kind}\nManifestVersion: {SCHEMA}\n")

    locale = f"""PackageLocale: en-US
Publisher: Suzaku
PublisherUrl: {REPO}
PublisherSupportUrl: {REPO}/issues
PackageName: Suzaku
PackageUrl: {HOME}
License: AGPL-3.0-only
LicenseUrl: {REPO}/blob/v{version}/LICENSE
ShortDescription: {DESCRIPTION}
Moniker: suzaku
Tags:
- images
- media
- organizer
- photography
- viewer
ReleaseNotesUrl: {REPO}/releases/tag/v{version}"""
    installer = f"""InstallerType: wix
InstallerLocale: en-US
UpgradeBehavior: install
ProductCode: '{code}'
AppsAndFeaturesEntries:
- UpgradeCode: '{UPGRADE}'
Installers:"""
    for scope in ("machine", "user"):
        installer += f"""
- Architecture: x64
  Scope: {scope}
  InstallerUrl: {url}
  InstallerSha256: {digest.upper()}"""
        if scope == "user":
            installer += """
  InstallerSwitches:
    Custom: ALLUSERS=2 MSIINSTALLPERUSER=1"""
    return {
        f"{ID}.yaml": document("version", "DefaultLocale: en-US"),
        f"{ID}.locale.en-US.yaml": document("defaultLocale", locale),
        f"{ID}.installer.yaml": document("installer", installer),
    }


def scoop(version: str, url: str, digest: str) -> dict:
    return {
        "version": version,
        "description": DESCRIPTION,
        "homepage": HOME,
        "license": "AGPL-3.0-only",
        "architecture": {"64bit": {"url": url, "hash": digest}},
        "extract_dir": "suzaku-windows-x86_64",
        "bin": ["suzaku.exe", "suzaku-cli.exe", "suzakud.exe"],
        "shortcuts": [["suzaku.exe", "Suzaku"]],
    }


def build(version: str, installer: Path, portable: Path, output: Path) -> list[Path]:
    if not re.fullmatch(r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)", version):
        raise ValueError("Windows packages need a stable version")
    base = f"{REPO}/releases/download/v{version}/"
    hashes = []
    for package, extension in [(installer, "msi"), (portable, "zip")]:
        if (package.name != f"suzaku-windows-x86_64.{extension}" or package.is_symlink()
                or not package.is_file() or not package.stat().st_size):
            raise ValueError(f"Missing or invalid Windows {extension}")
        with package.open("rb") as file:
            hashes.append(hashlib.file_digest(file, "sha256").hexdigest())
    manifests = winget(version, base + installer.name, hashes[0], product_code(installer, version))
    bucket = scoop(version, base + portable.name, hashes[1])
    output.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(output / WINGET, "w") as archive:
        for name, contents in manifests.items():
            archive.writestr(zipfile.ZipInfo(name), contents)
    (output / SCOOP).write_bytes((json.dumps(bucket, indent=4) + "\n").encode())
    return [output / WINGET, output / SCOOP]


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version")
    parser.add_argument("input", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    build(args.version, args.input / "suzaku-windows-x86_64.msi",
          args.input / "suzaku-windows-x86_64.zip", args.output)
