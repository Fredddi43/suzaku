"""Build public download links and the iOS source from verified GitHub release assets."""

import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess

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
            ("macos", f"Suzaku-{ver}-macos-arm64.dmg"),
            ("macos", f"Suzaku-{ver}-macos-arm64-unnotarized.dmg"),
            ("linux", "suzaku-linux-x86_64.tar.gz"),
            ("ios", ipa_name),
            ("android", f"Suzaku-{ver}.apk"),
        ]:
            if name in assets:
                links.setdefault(platform, base + name)
    if required_tag and required_tag not in versions:
        raise ValueError(f"Expected a public iOS release for {required_tag}")
    return list(versions.values()), links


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
        if html.count(marker) != 1:
            raise ValueError(f"Expected exactly one download link for {platform}")
        html = html.replace(marker, f'data-release="{platform}" href="{url}"')
    if "-unnotarized.dmg" in links.get("macos", ""):
        html = html.replace("Apple Silicon · DMG", "Apple Silicon · Unnotarized DMG")
    page.write_text(html, encoding="utf-8")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("site", type=Path)
    parser.add_argument("--require-tag", default="")
    args = parser.parse_args()
    versions, links = collect(public_releases(), args.require_tag)
    render(args.site, versions, links)
    print(f"Published source includes {len(versions)} iOS versions and {len(links)} direct downloads.")
