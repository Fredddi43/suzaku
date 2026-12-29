#!/usr/bin/env bash
# Assemble the static website, the AltStore source and the Obtainium config into one directory.
# pages.yml (GitHub Pages) deploys this output.
#
# Usage: scripts/build_site.sh [output-dir-name]   (default: _site; replaced if it exists)
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
out="${1:-_site}"
case "$out" in
  -* | .* | */*)
    echo "build_site.sh: output must be a plain directory name in the repository root, got '$out'" >&2
    exit 2
    ;;
esac
# The output directory is deleted first, so never let it hold tracked files.
if [ -n "$(git ls-files -- "$out" 2>/dev/null)" ]; then
  echo "build_site.sh: '$out' holds files tracked by git" >&2
  exit 2
fi

rm -rf -- "$out"
mkdir -p "$out/altstore"

if [ -d website/dist ]; then
  cp -R website/dist/. "$out/"
elif [ -f website/index.html ]; then
  cp -R website/. "$out/"
fi
rm -rf -- "$out/tests" "$out/graft/.cache"

if [ ! -f "$out/index.html" ]; then
  cat > "$out/index.html" <<'EOF'
<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Suzaku</title>
  <style>
    body { font-family: system-ui, -apple-system, sans-serif; max-width: 680px; margin: 4rem auto; padding: 0 1.25rem; line-height: 1.6; color: #18181b; }
    a { color: #e04a2a; }
    code { background: #f4f4f5; padding: 0.15rem 0.35rem; border-radius: 4px; }
  </style>
</head>
<body>
  <h1>Suzaku</h1>
  <p>Local-first media library for Windows, macOS, Linux, iOS, and Android (AGPL-3.0-only).</p>
  <ul>
    <li><a href="https://github.com/Fredddi43/suzaku">GitHub Repository</a></li>
    <li><a href="https://github.com/Fredddi43/suzaku/releases">Releases</a></li>
    <li><a href="./altstore-source.json">Feather / SideStore / AltStore Classic source JSON</a></li>
    <li><a href="./obtainium-config.json">Obtainium Config JSON (Android)</a></li>
  </ul>
</body>
</html>
EOF
fi

cp docs/altstore/altstore-source.json "$out/altstore-source.json"
cp docs/altstore/altstore-source.json "$out/altstore/altstore-source.json"
python3 -m json.tool "$out/altstore-source.json" >/dev/null

if [ -f docs/release/obtainium-config.json ]; then
  cp docs/release/obtainium-config.json "$out/obtainium-config.json"
  python3 -m json.tool "$out/obtainium-config.json" >/dev/null
fi

if [ -f mobile/ios/NitroUI/Assets.xcassets/AppIcon.appiconset/AppIcon.png ]; then
  cp mobile/ios/NitroUI/Assets.xcassets/AppIcon.appiconset/AppIcon.png "$out/altstore/icon.png"
fi

touch "$out/.nojekyll"
