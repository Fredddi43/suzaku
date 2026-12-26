#!/bin/bash
# Mount a release .dmg and check that the programs in Suzaku.app start.
#
# Usage: ./scripts/check_macos_dmg.sh <file.dmg> <version> [portable.tar.gz]
#
# macOS kills a badly signed binary on Apple Silicon, so this proves more than codesign does. It
# runs in its own workflow step: the programs contain third-party code and must never start while
# the signing secrets or the signing keychain are around.
#
# Bash 3.2 compatible (the macOS /bin/bash).

set -euo pipefail

die() { echo "::error::$*" >&2; exit 1; }

[ "$#" -ge 2 ] && [ "$#" -le 3 ] || die "usage: check_macos_dmg.sh <file.dmg> <version> [portable.tar.gz]"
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
APP="$MOUNT/Suzaku.app"
visible=("$MOUNT"/*)
[ "${#visible[@]}" -eq 2 ] && [ -d "$APP" ] && [ ! -L "$APP" ] || die "expected only Suzaku.app and Applications"
[ "$(plutil -extract CFBundlePackageType raw -o - "$APP/Contents/Info.plist")" = APPL ] || die "expected an app bundle"
[ "$(plutil -extract CFBundleShortVersionString raw -o - "$APP/Contents/Info.plist")" = "$VERSION" ] || die "wrong app version"
BIN="$APP/Contents/MacOS"
codesign --verify --deep --strict "$APP"

verify_identity() {
    local details
    details="$(codesign --display --verbose=4 "$1" 2>&1)"
    grep -q '^Authority=Developer ID Application:' <<< "$details" || die "wrong signing identity for $1"
    grep -qx 'TeamIdentifier=C8ADLLAK57' <<< "$details" || die "wrong signing team for $1"
    grep -q '^Timestamp=' <<< "$details" || die "missing timestamp for $1"
    grep -q 'flags=.*runtime' <<< "$details" || die "missing hardened runtime for $1"
}

if [ "${REQUIRE_NOTARIZATION:-}" = true ] || [[ "$DMG" != *-unnotarized.dmg ]]; then
    xcrun stapler validate "$DMG"
    xcrun stapler validate "$APP"
    spctl --assess --type open --context context:primary-signature --verbose=2 "$DMG"
    spctl --assess --type execute --verbose=2 "$APP"
    for bin in suzaku suzakud suzaku-cli; do
        verify_identity "$BIN/$bin"
    done
fi

if [ -n "${3:-}" ]; then
    tar -xzf "$3" -C "$WORK"
    portable="$WORK/suzaku-macos-aarch64"
    for bin in suzaku suzakud suzaku-cli; do
        codesign --verify --strict "$portable/$bin"
        if [ "${REQUIRE_NOTARIZATION:-}" = true ] || [[ "$DMG" != *-unnotarized.dmg ]]; then
            verify_identity "$portable/$bin"
            codesign --verify --check-notarization "$portable/$bin"
        fi
    done
    [ "$("$portable/suzaku-cli" --version)" = "suzaku-cli $VERSION" ] || die "wrong portable version"
    "$portable/suzakud" --help >/dev/null || die "portable suzakud does not start"
fi
reported="$("$BIN/suzaku-cli" --version)"
[ "$reported" = "suzaku-cli $VERSION" ] || die "suzaku-cli --version says '$reported', expected $VERSION"
"$BIN/suzakud" --help >/dev/null || die "suzakud does not start"
echo "==> $(basename "$DMG") mounts and its programs start"
