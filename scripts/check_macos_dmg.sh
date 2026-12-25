#!/bin/bash
# Mount a release .dmg and check that the programs in Suzaku.app start.
#
# Usage: ./scripts/check_macos_dmg.sh <file.dmg> <version>
#
# macOS kills a badly signed binary on Apple Silicon, so this proves more than codesign does. It
# runs in its own workflow step: the programs contain third-party code and must never start while
# the signing secrets or the signing keychain are around.
#
# Bash 3.2 compatible (the macOS /bin/bash).

set -euo pipefail

die() { echo "::error::$*" >&2; exit 1; }

[ "$#" -eq 2 ] || die "usage: check_macos_dmg.sh <file.dmg> <version>"
DMG="$1" VERSION="$2"
[ -f "$DMG" ] || die "no disk image at $DMG"

WORK="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/suzaku-macos.XXXXXX")"
MOUNT="$WORK/mount"
mkdir "$MOUNT"
cleanup() {
    hdiutil detach "$MOUNT" -force >/dev/null 2>&1 || true
    rm -rf "$WORK" || true
}
trap cleanup EXIT

hdiutil attach -quiet -nobrowse -readonly -mountpoint "$MOUNT" "$DMG"
[ "$(readlink "$MOUNT/Applications")" = "/Applications" ] || die "the disk image has no Applications link"
BIN="$MOUNT/Suzaku.app/Contents/MacOS"
codesign --verify --deep --strict "$MOUNT/Suzaku.app"
reported="$("$BIN/suzaku-cli" --version)"
[ "$reported" = "suzaku-cli $VERSION" ] || die "suzaku-cli --version says '$reported', expected $VERSION"
"$BIN/suzakud" --help >/dev/null || die "suzakud does not start"
echo "==> $(basename "$DMG") mounts and its programs start"
