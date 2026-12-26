#!/bin/bash
# Build Suzaku.app and its .dmg from the binaries in suzaku-macos-aarch64.tar.gz.
#
# Usage: ./scripts/package_macos.sh --archive <suzaku-macos-aarch64.tar.gz> --version <x.y.z> --out <dir>
#
# With these set, the app is signed with Developer ID, notarized and stapled:
#   MACOS_DEVELOPER_ID_KEY_BASE64    the dedicated Developer ID Application private key (PEM)
#   MACOS_DEVELOPER_ID_PEM_BASE64    matching certificate followed by its Apple intermediate
#   APPLE_NOTARY_KEY_P8_BASE64       App Store Connect API key (.p8) for notarytool
#   APPLE_NOTARY_KEY_ID
#   APPLE_NOTARY_ISSUER_ID
# A normal dry run receives no credentials. Releases and main's verification run require
# all five. SUZAKU_SIGNING_KEYCHAIN lets the workflow clean up even on cancellation.
#
# suzaku, suzakud and suzaku-cli all go in Contents/MacOS: each looks for the others beside its
# own executable.
#
# Bash 3.2 compatible (the macOS /bin/bash).

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
BUNDLE_ID="jp.lipphardt.suzaku"
MIN_MACOS="13.0"

log() { echo "==> $*"; }
die() { echo "::error::$*" >&2; exit 1; }

ARCHIVE="" VERSION="" OUT=""
while [ "$#" -gt 0 ]; do
    [ "$#" -ge 2 ] || die "$1 needs a value"
    case "$1" in
        --archive) ARCHIVE="$2" ;;
        --version) VERSION="$2" ;;
        --out)     OUT="$2" ;;
        *)         die "unknown argument: $1" ;;
    esac
    shift 2
done
[ -f "$ARCHIVE" ] || die "--archive must name the macOS release archive"
[ -n "$VERSION" ] || die "--version is required"
[ -n "$OUT" ] || die "--out is required"

# ---- Signing configuration ---------------------------------------------------------------

present="" missing=""
for name in MACOS_DEVELOPER_ID_KEY_BASE64 MACOS_DEVELOPER_ID_PEM_BASE64 \
    APPLE_NOTARY_KEY_P8_BASE64 APPLE_NOTARY_KEY_ID APPLE_NOTARY_ISSUER_ID; do
    if [ -n "${!name:-}" ]; then present="$present $name"; else missing="$missing $name"; fi
done
if [ -n "$missing" ] && { [ -n "$present" ] || [ "${REQUIRE_NOTARIZATION:-}" = true ] || [ "${IS_RELEASE:-}" = true ]; }; then
    die "macOS signing requires all credentials. Missing:$missing"
fi
[ "$(uname -s)" = "Darwin" ] || die "macOS only"
NOTARIZE=0
[ -z "$present" ] || NOTARIZE=1

WORK="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/suzaku-macos.XXXXXX")"
KEYCHAIN="${SUZAKU_SIGNING_KEYCHAIN:-$WORK/signing.keychain-db}"
cleanup() {
    if [ "$NOTARIZE" -eq 1 ]; then
        # Also takes the keychain off the user's search list.
        security delete-keychain "$KEYCHAIN" >/dev/null 2>&1 || true
        rm -f "$KEYCHAIN"
    fi
    rm -rf "$WORK"
}
trap cleanup EXIT

# ---- Bundle ------------------------------------------------------------------------------

PORTABLE="$WORK/notary/suzaku-macos-aarch64"
mkdir -p "$PORTABLE" "$WORK/dmg"
tar -xzf "$ARCHIVE" -C "$PORTABLE" --strip-components 1
APP="$WORK/notary/Suzaku.app"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
for bin in suzaku suzakud suzaku-cli; do
    [ -f "$PORTABLE/$bin" ] && [ ! -L "$PORTABLE/$bin" ] || die "$ARCHIVE has no regular $bin"
    install -m 0755 "$PORTABLE/$bin" "$APP/Contents/MacOS/$bin"
    [ "$(lipo -archs "$APP/Contents/MacOS/$bin")" = "arm64" ] || die "$bin is not an arm64 binary"
    # A library from Homebrew on the build machine would be missing on everyone else's Mac.
    foreign="$(otool -L "$APP/Contents/MacOS/$bin" | sed '1d' | awk '{print $1}' \
        | grep -Ev '^(/usr/lib/|/System/Library/)' || true)"
    [ -z "$foreign" ] || die "$bin links libraries that are not part of macOS: $foreign"
    minos="$(otool -l "$APP/Contents/MacOS/$bin" | awk '$1 == "minos" { print $2; exit }')"
    [ "$minos" = "$MIN_MACOS" ] || die "$bin was built for macOS '$minos', expected $MIN_MACOS (MACOSX_DEPLOYMENT_TARGET)"
done
install -m 0644 "$PROJECT_DIR/LICENSE" "$APP/Contents/Resources/LICENSE"
python3 -B "$SCRIPT_DIR/release_tool.py" macos-plist --version "$VERSION" --output "$APP/Contents/Info.plist"
plutil -lint "$APP/Contents/Info.plist" >/dev/null

# No 1024 px slot: the largest rounded desktop icon in the repo is 512 px.
ICONSET="$WORK/Suzaku.iconset"
ICON="$PROJECT_DIR/crates/phoenix-desktop/assets/suzaku-icon-512.png"
mkdir "$ICONSET"
for size in 16 32 128 256; do
    sips -z "$size" "$size" "$ICON" --out "$ICONSET/icon_${size}x${size}.png" >/dev/null
    sips -z "$((size * 2))" "$((size * 2))" "$ICON" --out "$ICONSET/icon_${size}x${size}@2x.png" >/dev/null
done
cp "$ICON" "$ICONSET/icon_512x512.png"
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/Suzaku.icns"

# ---- Signing -----------------------------------------------------------------------------

if [ "$NOTARIZE" -eq 1 ]; then
    # $WORK is 0700.
    # Use Apple's LibreSSL for a PKCS#12 format supported by Keychain. Feed the key via stdin.
    printf '%s' "$MACOS_DEVELOPER_ID_PEM_BASE64" | base64 -D > "$WORK/chain.pem"
    p12_password="$(openssl rand -hex 24)"
    printf '%s' "$MACOS_DEVELOPER_ID_KEY_BASE64" | base64 -D | \
        SUZAKU_P12_PASS="$p12_password" /usr/bin/openssl pkcs12 -export -inkey /dev/stdin \
            -in "$WORK/chain.pem" -out "$WORK/certificate.p12" -passout env:SUZAKU_P12_PASS
    printf '%s' "$APPLE_NOTARY_KEY_P8_BASE64" | base64 -D > "$WORK/notary.p8"
    unset MACOS_DEVELOPER_ID_KEY_BASE64 MACOS_DEVELOPER_ID_PEM_BASE64 APPLE_NOTARY_KEY_P8_BASE64
    keychain_password="$(openssl rand -hex 24)"
    security delete-keychain "$KEYCHAIN" >/dev/null 2>&1 || true
    security create-keychain -p "$keychain_password" "$KEYCHAIN"
    security set-keychain-settings -lut 18000 "$KEYCHAIN"
    security unlock-keychain -p "$keychain_password" "$KEYCHAIN"
    security import "$WORK/certificate.p12" -k "$KEYCHAIN" -f pkcs12 \
        -P "$p12_password" -T /usr/bin/codesign >/dev/null
    unset p12_password
    rm -f "$WORK/certificate.p12"
    security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$keychain_password" "$KEYCHAIN" >/dev/null
    # codesign only builds the certificate chain from keychains on the search list. Append ours
    # to the user's list. Deleting the keychain takes it off again.
    search_list=()
    while IFS= read -r line; do
        line="${line#*\"}"; line="${line%\"*}"
        [ -z "$line" ] || search_list+=("$line")
    done < <(security list-keychains -d user)
    security list-keychains -d user -s ${search_list[@]+"${search_list[@]}"} "$KEYCHAIN"
    IDENTITY="$(security find-identity -v -p codesigning "$KEYCHAIN" \
        | awk '/"Developer ID Application: .*\(C8ADLLAK57\)"/ { print $2; exit }')"
    [ -n "$IDENTITY" ] || die "No valid Developer ID Application identity for the Suzaku team"
    sign() { codesign --force --timestamp --options runtime --keychain "$KEYCHAIN" --sign "$IDENTITY" "$@"; }
else
    echo "::notice::No Developer ID configured: Suzaku.app is ad-hoc signed and not notarized."
    sign() { codesign --force --timestamp=none --sign - "$@"; }
fi

# The one entitlement. Smart tagging loads Microsoft's ONNX Runtime (downloaded on request and
# checked against a pinned SHA-256) into the desktop process with dlopen, and library validation
# only admits libraries signed by our own team. Plugins run in the wasmi interpreter and models in
# a separate llama.cpp process, so no JIT or unsigned-memory entitlement is needed.
cat > "$WORK/entitlements.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>com.apple.security.cs.disable-library-validation</key>
	<true/>
</dict>
</plist>
PLIST

# Inside out: the two helpers, then the bundle, which signs Contents/MacOS/suzaku.
sign --identifier "$BUNDLE_ID.suzakud" "$APP/Contents/MacOS/suzakud"
sign --identifier "$BUNDLE_ID.suzaku-cli" "$APP/Contents/MacOS/suzaku-cli"
sign --entitlements "$WORK/entitlements.plist" "$APP"
codesign --verify --deep --strict --verbose=2 "$APP"

# Portable installs update from the tarball. The bundle's main executable is sealed
# against Info.plist, so give the standalone executable its own signature.
for bin in suzakud suzaku-cli; do
    cp "$APP/Contents/MacOS/$bin" "$PORTABLE/$bin"
done
sign --identifier "$BUNDLE_ID" --entitlements "$WORK/entitlements.plist" "$PORTABLE/suzaku"
codesign --verify --strict "$PORTABLE"/{suzaku,suzakud,suzaku-cli}

# check_macos_dmg.sh starts the programs later, in a step without the signing secrets.

notarize() {
    # Record the request ID before waiting so an interrupted run can be checked with Apple.
    local result status id
    local auth=(--key "$WORK/notary.p8" --key-id "$APPLE_NOTARY_KEY_ID" --issuer "$APPLE_NOTARY_ISSUER_ID")
    log "Notarizing $(basename "$1")"
    result="$(xcrun notarytool submit "$1" "${auth[@]}" --no-wait --output-format plist)"
    id="$(printf '%s' "$result" | plutil -extract id raw -o - -)"
    [ -n "$id" ] || die "Missing Apple notarization request ID"
    log "Apple notarization request $id"
    result="$(xcrun notarytool wait "$id" "${auth[@]}" --timeout 120m --output-format plist)" || true
    status="$(printf '%s' "$result" | plutil -extract status raw -o - - 2>/dev/null || true)"
    if [ "$status" != "Accepted" ]; then
        xcrun notarytool log "$id" "${auth[@]}" >&2 || true
        die "Apple did not accept $(basename "$1") (status: ${status:-no answer})"
    fi
    log "Apple accepted $(basename "$1")"
}

# The app gets its own ticket before it goes in the image, so it also opens offline once copied out.
if [ "$NOTARIZE" -eq 1 ]; then
    ditto -c -k "$WORK/notary" "$WORK/Suzaku.zip"
    notarize "$WORK/Suzaku.zip"
    xcrun stapler staple "$APP"
    xcrun stapler validate "$APP"
    spctl --assess --type execute --verbose=2 "$APP"
fi

# ---- Disk image --------------------------------------------------------------------------

SUFFIX="-unnotarized"
[ "$NOTARIZE" -eq 0 ] || SUFFIX=""
mkdir -p "$OUT"
COPYFILE_DISABLE=1 tar -C "$WORK/notary" -czf "$OUT/suzaku-macos-aarch64.tar.gz" suzaku-macos-aarch64
mv "$APP" "$WORK/dmg/Suzaku.app"
DMG="$OUT/Suzaku-$VERSION-macos-arm64$SUFFIX.dmg"
rm -f "$DMG"
chmod 0755 "$WORK/dmg"
ln -s /Applications "$WORK/dmg/Applications"
attempt=1
until hdiutil create -quiet -volname "Suzaku" -srcfolder "$WORK/dmg" -fs HFS+ -format UDZO -ov "$DMG"; do
    # hdiutil reports "Resource busy" now and then while the system indexes the new volume.
    [ "$attempt" -lt 4 ] || die "hdiutil could not create $DMG"
    attempt=$((attempt + 1))
    sleep 5
done

if [ "$NOTARIZE" -eq 1 ]; then
    codesign --force --timestamp --keychain "$KEYCHAIN" --sign "$IDENTITY" "$DMG"
    notarize "$DMG"
    xcrun stapler staple "$DMG"
    xcrun stapler validate "$DMG"
    spctl --assess --type open --context context:primary-signature --verbose=2 "$DMG"
fi

if [ -n "${GITHUB_OUTPUT:-}" ]; then
    if [ "$NOTARIZE" -eq 1 ]; then echo "signing=notarized"; else echo "signing=adhoc"; fi >> "$GITHUB_OUTPUT"
fi
log "Built $DMG ($(stat -f%z "$DMG") bytes)"
