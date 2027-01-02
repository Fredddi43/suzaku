"""Build public download links and the iOS source from verified GitHub release assets."""

import argparse
import base64
import hashlib
import json
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile

REPO = "Fredddi43/suzaku"
RELEASES = f"https://github.com/{REPO}/releases"
VERSION = re.compile(r"v([0-9]+\.[0-9]+\.[0-9]+)")


def public_releases():
    pages = json.loads(subprocess.check_output([
        "gh", "api", "--paginate", "--slurp", f"repos/{REPO}/releases?per_page=100",
    ]))
    return [release for page in pages for release in page]


def read_metadata(asset):
    if not 0 < asset["size"] < 64 * 1024:
        raise ValueError("Invalid size for altstore-version.json")
    data = subprocess.check_output([
        "gh", "api", "-H", "Accept: application/octet-stream",
        f"repos/{REPO}/releases/assets/{int(asset['id'])}",
    ])
    if len(data) != asset["size"] or "sha256:" + hashlib.sha256(data).hexdigest() != asset["digest"]:
        raise ValueError("GitHub release metadata checksum mismatch")
    return json.loads(data)


def repositories(site, releases, required_tag=""):
    """Publish the newest complete, stable APT and Flatpak repositories with every Pages build."""
    stable = [r for r in releases if not r["draft"] and not r["prerelease"] and VERSION.fullmatch(r["tag_name"])]
    if not stable:
        if required_tag:
            raise ValueError("No public Linux repositories")
        return
    newest = max(stable, key=lambda r: tuple(map(int, r["tag_name"][1:].split("."))))
    assets = {a["name"]: a for a in newest["assets"] if a["state"] == "uploaded"}
    asset = assets.get("suzaku-linux-repositories.tar.gz")
    if asset is None or not 0 < asset["size"] <= 512 * 1024**2:
        raise ValueError("Missing or invalid Linux repositories")
    with tempfile.TemporaryDirectory() as temp:
        path = Path(temp) / "repositories.tar.gz"
        with path.open("wb") as out:
            subprocess.run(["gh", "api", "-H", "Accept: application/octet-stream",
                            f"repos/{REPO}/releases/assets/{int(asset['id'])}"], stdout=out, check=True)
        with path.open("rb") as source:
            if (path.stat().st_size != asset["size"] or
                    "sha256:" + hashlib.file_digest(source, "sha256").hexdigest() != asset["digest"]):
                raise ValueError("Linux repository archive checksum mismatch")
        unpack_repositories(path, site)
        key = Path(temp) / "release.gpg"
        subprocess.run(["gpg", "--batch", "--dearmor", "--output", str(key),
                        str(Path(__file__).parent / "linux/repository-key.asc")], check=True)
        subprocess.run(["gpgv", "--keyring", str(key), str(site / "apt/dists/stable/InRelease")], check=True)
        encoded = base64.b64encode(key.read_bytes()).decode("ascii")
        if f"GPGKey={encoded}" not in (site / "suzaku.flatpakref").read_text().splitlines():
            raise ValueError("Wrong Flatpak remote key")
        armored = (site / "suzaku.asc").read_text()
        if (armored.split() != (Path(__file__).parent / "linux/repository-key.asc").read_text().split() or
                "".join(" " + (line or ".") + "\n" for line in armored.splitlines())
                not in (site / "suzaku.sources").read_text()):
            raise ValueError("Wrong APT repository key")
        for arch in ("amd64", "arm64"):
            deb = site / f"apt/pool/main/suzaku_{newest['tag_name'][1:]}_{arch}.deb"
            with deb.open("rb") as source:
                if "sha256:" + hashlib.file_digest(source, "sha256").hexdigest() != assets[f"suzaku-linux-{arch}.deb"]["digest"]:
                    raise ValueError("APT packages differ from the published Debian packages")


def unpack_repositories(path, site):
    allowed = {"suzaku.asc", "suzaku.sources", "suzaku.flatpakref"}
    total = 0
    with tarfile.open(path, "r:gz") as archive:
        for member in archive:
            total += member.size
            if ((member.name not in allowed and member.name.split("/")[0] not in {"apt", "flatpak"})
                    or not (member.isdir() or member.isfile()) or ".." in Path(member.name).parts
                    or total > 768 * 1024**2):
                raise ValueError("Unexpected Linux repository entry")
            archive.extract(member, site, filter="data")


def collect(releases, required_tag=""):
    """Never advertise drafts, prereleases, external URLs or partially uploaded IPAs."""
    versions = {}
    links = {}
    stable = [
        r for r in releases if not r["draft"] and not r["prerelease"] and VERSION.fullmatch(r["tag_name"])
    ]
    stable.sort(key=lambda r: tuple(map(int, r["tag_name"][1:].split("."))), reverse=True)
    for release in stable:
        tag = release["tag_name"]
        ver = tag[1:]
        assets = {a["name"]: a for a in release["assets"] if a["state"] == "uploaded" and a["size"] > 0}
        base = f"{RELEASES}/download/{tag}/"
        ipa_name = f"Suzaku-{ver}.ipa"
        if ipa_name in assets or "altstore-version.json" in assets:
            if ipa_name not in assets or "altstore-version.json" not in assets:
                raise ValueError(f"Incomplete iOS release for {tag}")
            ipa = assets[ipa_name]
            entry = read_metadata(assets["altstore-version.json"])
            if (
                entry["version"] != ver or entry["downloadURL"] != base + ipa_name
                or entry["size"] != ipa["size"] or not re.fullmatch("[a-f0-9]{64}", entry["sha256"])
                or "sha256:" + entry["sha256"] != ipa["digest"]
                or not re.fullmatch(r"[0-9]+(\.[0-9]+)*", entry["buildVersion"])
                or not re.fullmatch(r"[0-9]+(\.[0-9]+)*", entry["minOSVersion"])
            ):
                raise ValueError(f"Source entry does not match the published IPA for {tag}")
            versions[tag] = {k: entry[k] for k in (
                "version", "buildVersion", "date", "localizedDescription", "downloadURL",
                "size", "sha256", "minOSVersion",
            )}
        for platform, name in [
            ("windows", "suzaku-windows-x86_64.msi"),
            ("windows-portable", "suzaku-windows-x86_64.zip"),
            ("winget", "suzaku-winget.zip"),
            ("scoop", "suzaku.json"),
            ("macos", f"Suzaku-{ver}-macos-arm64.dmg"),
            ("macos", f"Suzaku-{ver}-macos-arm64-unnotarized.dmg"),
            ("chocolatey", f"suzaku.{ver}.nupkg"),
            ("linux", "suzaku-linux-x86_64.tar.gz"),
            ("linux-arm", "suzaku-linux-aarch64.tar.gz"),
            ("linux-appimage", "suzaku-linux-x86_64.AppImage"),
            ("linux-arm-appimage", "suzaku-linux-aarch64.AppImage"),
            ("linux-deb", "suzaku-linux-amd64.deb"),
            ("linux-arm-deb", "suzaku-linux-arm64.deb"),
            ("linux-flatpak", "suzaku-linux-x86_64.flatpak"),
            ("linux-arm-flatpak", "suzaku-linux-aarch64.flatpak"),
            ("linux-cli", "suzaku-cli-linux-x86_64.tar.gz"),
            ("linux-arm-cli", "suzaku-cli-linux-aarch64.tar.gz"),
            ("ios", ipa_name),
            ("android", f"Suzaku-{ver}.apk"),
        ]:
            if name in assets:
                links.setdefault(platform, base + name)
    if required_tag and required_tag not in versions:
        raise ValueError(f"Expected a public iOS release for {required_tag}")
    return list(versions.values()), links


def render_readme(text, links):
    """Update only direct installer links. Leave stable filenames and historical prose alone."""
    for platform, filename in [
        ("macos", r"Suzaku-\1-macos-arm64(?:-unnotarized)?\.dmg"),
        ("ios", r"Suzaku-\1\.ipa"),
        ("android", r"Suzaku-\1\.apk"),
        ("chocolatey", r"suzaku\.\1\.nupkg"),
    ]:
        if platform not in links:
            continue
        url = links[platform]
        asset = re.escape(RELEASES) + "/download/" + VERSION.pattern + "/" + filename
        if not re.fullmatch(asset, url):
            raise ValueError(f"Unexpected {platform} release asset")
        link = r'(?:(?<=href=")|(?<=\]\())' + asset + r'(?=["\)])'
        text, count = re.subn(link, url, text)
        if not count:
            raise ValueError(f"Missing README download for {platform}")
    return text


def render(site, versions, links):
    root_source = site / "altstore-source.json"
    source = json.loads(root_source.read_text(encoding="utf-8"))
    source["apps"][0]["versions"] = versions
    text = json.dumps(source, indent=2, ensure_ascii=False) + "\n"
    root_source.write_text(text, encoding="utf-8")
    (site / "altstore/altstore-source.json").write_text(text, encoding="utf-8")
    page = site / "index.html"
    html = page.read_text(encoding="utf-8")
    for platform, url in links.items():
        marker = f'data-release="{platform}" href="{RELEASES}"'
        if marker not in html:
            raise ValueError(f"Missing download link for {platform}")
        html = html.replace(marker, f'data-release="{platform}" href="{url}"')
    if "-unnotarized.dmg" in links.get("macos", ""):
        html = html.replace("DMG for Apple Silicon", "Unnotarized DMG for Apple Silicon")
    elif links.get("macos", "").endswith("-macos-arm64.dmg"):
        html = html.replace("DMG for Apple Silicon", "Notarized DMG for Apple Silicon")
    page.write_text(html, encoding="utf-8")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("site", type=Path)
    parser.add_argument("--require-tag", default="")
    parser.add_argument("--readme", type=Path, help="Refresh versioned README installer links")
    args = parser.parse_args()
    releases = public_releases()
    versions, links = collect(releases, args.require_tag)
    repositories(args.site, releases, args.require_tag)
    render(args.site, versions, links)
    if args.readme:
        text = args.readme.read_text(encoding="utf-8")
        args.readme.write_text(render_readme(text, links), encoding="utf-8")
    print(f"Published source includes {len(versions)} iOS versions and {len(links)} direct downloads.")
