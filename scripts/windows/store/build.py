"""Build an x64 Microsoft Store submission with the Windows SDK. Never publish or sign."""

import argparse
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import tomllib
from xml.dom import minidom
from zipfile import ZipFile

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
TARGET = "x86_64-pc-windows-msvc"
NAME = "FriedemannLipphardt.Suzaku"
PUBLISHER = "CN=A77EF21F-5C3C-4933-BD71-C75F144A93FB"
DISPLAY_NAME = "Friedemann Lipphardt"
PROGRAMS = ("suzaku.exe", "suzakud.exe", "suzaku-cli.exe")


def package_version(version):
    # Store requires a nonzero major and reserves the final field. Offset all
    # majors so 1.0.0 sorts above every 0.x.y without changing the app version.
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        raise ValueError("Expected a stable major.minor.patch app version")
    major, minor, patch = map(int, version.split("."))
    # Leave nine rebuild numbers before the next patch. Partner Center tracks even draft uploads.
    patch *= 10
    if max(major + 1, minor, patch) > 65535:
        raise ValueError("MSIX version component exceeds 65535")
    return f"{major + 1}.{minor}.{patch}.0"


def manifest(version, name=NAME, publisher=PUBLISHER, display_name=DISPLAY_NAME):
    if not re.fullmatch(r"[A-Za-z0-9.-]{3,50}", name):
        raise ValueError("Use the package identity name from Partner Center")
    if not publisher.startswith("CN=") or not publisher[3:].strip() or not display_name.strip():
        raise ValueError("Both Partner Center publisher fields are required")
    doc = minidom.parse(str(HERE / "AppxManifest.xml"))
    identity = doc.getElementsByTagName("Identity")[0]
    identity.setAttribute("Name", name)
    identity.setAttribute("Publisher", publisher)
    identity.setAttribute("Version", package_version(version))
    doc.getElementsByTagName("PublisherDisplayName")[0].appendChild(doc.createTextNode(display_name))
    return doc.toxml(encoding="utf-8")


def pack(makeappx, binaries, output, xml):
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output.parent) as work:
        stage = Path(work) / "package"
        assets = stage / "Assets"
        assets.mkdir(parents=True)
        for size in (44, 50, 150):
            shutil.copyfile(HERE / f"Suzaku{size}.png", assets / f"Suzaku{size}.png")
        for name in PROGRAMS:
            shutil.copyfile(binaries / name, stage / name)
        shutil.copyfile(ROOT / "LICENSE", stage / "LICENSE.txt")
        (stage / "AppxManifest.xml").write_bytes(xml)
        package = Path(work) / "Suzaku.msix"
        subprocess.run([makeappx, "pack", "/d", stage, "/p", package], check=True)
        with ZipFile(package) as archive:
            if archive.testzip() or not set(PROGRAMS).issubset(archive.namelist()):
                raise ValueError("MSIX archive verification failed")
        package.replace(output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--makeappx", default="makeappx.exe")
    args = parser.parse_args()
    version = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["version"]
    xml = manifest(version)
    target = ROOT / "target" / "store"
    subprocess.run([
        "cargo", "build", "--locked", "--release", "--target", TARGET, "--target-dir", target,
        "-p", "phoenix-desktop", "-p", "phoenixd", "-p", "phoenix-cli",
        "--features", "phoenix-desktop/microsoft-store",
    ], cwd=ROOT, check=True)
    output = target / f"Suzaku-{version}-x64.msix"
    pack(args.makeappx, target / TARGET / "release", output, xml)
    print(f"Partner Center upload: {output} (package {package_version(version)})")


if __name__ == "__main__":
    main()
