"""Write the Homebrew cask for the exact DMG packaged on the release runner."""
from __future__ import annotations

import argparse
from pathlib import Path

from release_tool import VERSION_RE, dmg_name, sha256


def cask(image: Path, version: str) -> str:
    if not VERSION_RE.fullmatch(version) or image.name not in {dmg_name(version, b) for b in (True, False)}:
        raise ValueError("Expected the release DMG for a stable version")
    if image.is_symlink() or not image.is_file() or image.stat().st_size == 0:
        raise ValueError("Expected a nonempty release DMG")
    file = image.name.replace(version, "#{version}")
    return f'''cask "suzaku" do
  version "{version}"
  sha256 "{sha256(image)}"

  url "https://github.com/Fredddi43/suzaku/releases/download/v#{{version}}/{file}"
  name "Suzaku"
  desc "Local media organizer and viewer for large libraries"
  homepage "https://fredddi43.github.io/suzaku/"

  auto_updates true
  depends_on arch: :arm64
  depends_on macos: ">= :ventura"

  app "Suzaku.app"
  binary "#{{appdir}}/Suzaku.app/Contents/MacOS/suzaku-cli"
  binary "#{{appdir}}/Suzaku.app/Contents/MacOS/suzakud"
end
'''


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("image", type=Path)
    parser.add_argument("version")
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(cask(args.image, args.version), encoding="utf-8")
