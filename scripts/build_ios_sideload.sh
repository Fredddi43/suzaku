#!/bin/bash
# Build Suzaku-<version>.ipa for AltStore / SideStore, without an Apple account.
#
# Usage: ./scripts/build_ios_sideload.sh --out <dir>
#
# No certificate, provisioning profile or keychain is used: the sideloading app signs with the
# user's own Apple ID. The bundles only get an ad-hoc signature, because that is where the
# app-group entitlement is stored. AltStore and SideStore read it to register a group for the
# share extension, and a bundle with no signature at all would lose it.
#
# TestFlight builds stay in deploy_testflight.sh. This script shares only the iOS build lock with
# it and keeps its own DerivedData.
#
# Environment:
#   IOS_LANE_LOCK_DIR         shared iOS build lock directory (see lib/ios_lane_lock.sh)
#   SUZAKU_IOS_DERIVED_DATA   DerivedData (default: $HOME/.cache/phoenix-release/DerivedData-ios)
#
# Bash 3.2 compatible (the macOS /bin/bash).

set -euo pipefail

# The opt-in funscript plugin is never part of a published build.
case "${SUZAKU_INCLUDE_FUNSCRIPT:-}" in
    ""|0|false|FALSE|no|NO) export SUZAKU_INCLUDE_FUNSCRIPT=0 ;;
    *) echo "::error::SUZAKU_INCLUDE_FUNSCRIPT must not be enabled for release builds" >&2; exit 1 ;;
esac

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
MOBILE_DIR="$PROJECT_DIR/mobile"
IOS_DIR="$MOBILE_DIR/ios"
SCHEME="NitroUI"
LOCK_DIR="${IOS_LANE_LOCK_DIR:-}"
DERIVED_DATA="${SUZAKU_IOS_DERIVED_DATA:-$HOME/.cache/phoenix-release/DerivedData-ios}"

log()  { echo "==> $*"; }
warn() { echo "::warning::$*" >&2; }
die()  { echo "::error::$*" >&2; exit 1; }

OUT=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        --out) [ "$#" -ge 2 ] || die "--out needs a value"; OUT="$2"; shift 2 ;;
        *)     die "unknown argument: $1" ;;
    esac
done
[ -n "$OUT" ] || die "--out is required"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"

export PATH="$HOME/.bun/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
command -v bun >/dev/null 2>&1 || die "bun not found on PATH (expected \$HOME/.bun/bin/bun)"
command -v node >/dev/null 2>&1 || die "node not found on PATH (needed to sync Safari Web Extension resources)"
command -v xcodebuild >/dev/null 2>&1 || die "xcodebuild not found on PATH"

VERSION="" BUILD_NUMBER=""
VERSIONS="$(python3 -B "$SCRIPT_DIR/release_tool.py" versions)" || die "version check failed"
while IFS='=' read -r key value; do
    case "$key" in
        version)   VERSION="$value" ;;
        ios_build) BUILD_NUMBER="$value" ;;
    esac
done <<< "$VERSIONS"
if [ -z "$VERSION" ] || [ -z "$BUILD_NUMBER" ]; then die "could not read the iOS version"; fi

WORK="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/suzaku-ios.XXXXXX")"
cleanup() {
    ios_lane_lock_release "$$"
    rm -rf "$WORK"
}
# shellcheck source=scripts/lib/ios_lane_lock.sh
. "$SCRIPT_DIR/lib/ios_lane_lock.sh"
trap cleanup EXIT

if [ -n "$LOCK_DIR" ] && [ -d "$LOCK_DIR" ]; then
    ios_lane_lock_acquire "$LOCK_DIR" "$$" "suzaku-sideload" \
        || die "could not take the ios_lane lock in $LOCK_DIR"
elif [ -n "$LOCK_DIR" ]; then
    warn "$LOCK_DIR not found; continuing without the ios_lane lock"
fi

run_logged() {
    # run_logged <logfile> <command...>: show the end of the log only on failure.
    local logfile="$1"; shift
    if ! "$@" >"$logfile" 2>&1; then
        tail -n 80 "$logfile" >&2
        die "failed: $1 $2"
    fi
}

# `nitro-ui prepare` (postinstall) writes absolute paths of this checkout into .nitro.
cd "$MOBILE_DIR"
log "Installing JavaScript dependencies (bun $(bun --version))"
bun install --frozen-lockfile
grep -Fq "NITRO_PROJECT_ROOT = $MOBILE_DIR" .nitro/NitroUI.xcconfig \
    || die "mobile/.nitro/NitroUI.xcconfig does not point at $MOBILE_DIR"

log "Archiving Suzaku $VERSION ($BUILD_NUMBER) without code signing"
mkdir -p "$DERIVED_DATA"
# Files removed from the app must not linger from an earlier archive.
rm -rf "$DERIVED_DATA/Build/Intermediates.noindex/ArchiveIntermediates/$SCHEME/InstallationBuildProductsLocation"
run_logged "$WORK/archive.log" xcodebuild archive \
    -project "$IOS_DIR/NitroUI.xcodeproj" \
    -scheme "$SCHEME" \
    -configuration Release \
    -destination 'generic/platform=iOS' \
    -derivedDataPath "$DERIVED_DATA" \
    -archivePath "$WORK/Suzaku.xcarchive" \
    COMPILER_INDEX_STORE_ENABLE=NO \
    CODE_SIGNING_ALLOWED=NO \
    CODE_SIGNING_REQUIRED=NO

ARCHIVED="$WORK/Suzaku.xcarchive/Products/Applications/$SCHEME.app"
[ -d "$ARCHIVED" ] || die "the archive has no $SCHEME.app"
mkdir "$WORK/ipa" "$WORK/ipa/Payload"
APP="$WORK/ipa/Payload/$SCHEME.app"
ditto "$ARCHIVED" "$APP"
SHARE="$APP/PlugIns/SuzakuShare.appex"
[ -d "$SHARE" ] || die "the app has no SuzakuShare extension"
SAFARI="$APP/PlugIns/SuzakuSafari.appex"
[ -d "$SAFARI" ] || die "the app has no SuzakuSafari extension"
[ -f "$SAFARI/PrivacyInfo.xcprivacy" ] || die "SuzakuSafari extension is missing PrivacyInfo.xcprivacy"
[ -f "$SAFARI/manifest.json" ] || die "SuzakuSafari extension is missing synced manifest.json"

# Ad-hoc ("-") signing needs no identity. Inside out: nested code, extensions, app.
adhoc() { codesign --force --sign - --timestamp=none "$@"; }
for nested in "$SHARE/Frameworks"/* "$SAFARI/Frameworks"/* "$APP/Frameworks"/*; do
    [ ! -e "$nested" ] || adhoc "$nested"
done
adhoc --entitlements "$IOS_DIR/SuzakuShare/SharedStorage.entitlements" "$SHARE"
adhoc "$SAFARI"
adhoc --entitlements "$IOS_DIR/NitroUI/NitroUI.entitlements" "$APP"
codesign --verify --deep --strict "$APP"
for bundle in "$SHARE" "$APP"; do
    entitlements="$(codesign -d --entitlements :- "$bundle" 2>/dev/null)"
    grep -Fq "group.com.lipphardt.suzaku" <<< "$entitlements" \
        || die "$(basename "$bundle") lost its app-group entitlement"
done
for bundle in "$SHARE" "$SAFARI" "$APP"; do
    signature="$(codesign -dvv "$bundle" 2>&1)"
    grep -Fxq "Signature=adhoc" <<< "$signature" \
        || die "$(basename "$bundle") is not ad-hoc signed"
done

IPA="$OUT/Suzaku-$VERSION.ipa"
rm -f "$IPA"
(cd "$WORK/ipa" && zip -qryX "$IPA" Payload)
python3 -B "$SCRIPT_DIR/release_tool.py" check-ipa "$IPA" --version "$VERSION" --build "$BUILD_NUMBER"
log "Built $IPA ($(stat -f%z "$IPA") bytes)"
