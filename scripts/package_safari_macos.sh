#!/bin/bash
# Archive and export the standalone macOS Safari Web Extension (`Suzaku Clipper for Safari`)
# for Mac App Store submission.
#
# Runs on macOS with Xcode and Node.js installed.
#
# Usage:
#   ./scripts/package_safari_macos.sh [--out <dir>] [--build-number <n>] [--skip-export]
#                                     [--derived-data <dir>]
#
#   --out           output directory for the archive and exported .pkg
#                   (default: extensions/safari-macos/build)
#   --build-number  CFBundleVersion override (positive integer; default: 1)
#   --skip-export   archive and validate bundle contents only (skip App Store export)
#   --derived-data  DerivedData directory (default: $HOME/.cache/phoenix-ci/DerivedData-safari-mac)
#
# Bash 3.2 compatible (the macOS /bin/bash).

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
SAFARI_MAC_DIR="$PROJECT_DIR/extensions/safari-macos"
XCODE_PROJECT="$SAFARI_MAC_DIR/SuzakuSafariMac.xcodeproj"
SCHEME="Suzaku Clipper for Safari"
APP_NAME="Suzaku Clipper for Safari"
APP_BUNDLE_ID="com.lipphardt.suzaku.safari-mac"
EXT_BUNDLE_ID="com.lipphardt.suzaku.safari-mac.extension"
EXPORT_OPTIONS="$SAFARI_MAC_DIR/ExportOptions.plist"

OUT_DIR="$SAFARI_MAC_DIR/build"
BUILD_NUMBER="1"
SKIP_EXPORT=0
DERIVED_DATA="${SUZAKU_SAFARI_MAC_DERIVED_DATA:-$HOME/.cache/phoenix-ci/DerivedData-safari-mac}"

log() { echo "==> $*"; }
die() { echo "::error::$*" >&2; exit 1; }
need_value() { [ "$#" -ge 2 ] && [ -n "$2" ] || die "$1 needs a value"; }

while [ "$#" -gt 0 ]; do
    case "$1" in
        --out)          need_value "$@"; OUT_DIR="$2"; shift 2 ;;
        --build-number) need_value "$@"; BUILD_NUMBER="$2"; shift 2 ;;
        --skip-export)  SKIP_EXPORT=1; shift ;;
        --derived-data) need_value "$@"; DERIVED_DATA="$2"; shift 2 ;;
        -h|--help)      sed -n '2,18p' "${BASH_SOURCE[0]}"; exit 0 ;;
        *)              die "unknown argument: $1" ;;
    esac
done

case "$BUILD_NUMBER" in
    *[!0-9]*|""|0) die "--build-number must be a positive integer" ;;
esac

[ "$(uname -s)" = "Darwin" ] || die "macOS only"

export PATH="/opt/homebrew/bin:/usr/local/bin:$HOME/.bun/bin:$PATH"
command -v xcodebuild >/dev/null 2>&1 || die "xcodebuild not found on PATH"
command -v node >/dev/null 2>&1 || die "node not found on PATH"
command -v python3 >/dev/null 2>&1 || die "python3 not found on PATH"

MARKETING_VERSION="$(sed -n 's/^[[:space:]]*MARKETING_VERSION = \([^;[:space:]]*\);.*/\1/p' "$XCODE_PROJECT/project.pbxproj" | head -n 1 | tr -d '"')"
[ -n "$MARKETING_VERSION" ] || die "could not read MARKETING_VERSION from $XCODE_PROJECT/project.pbxproj"

mkdir -p "$OUT_DIR"
OUT_DIR="$(cd "$OUT_DIR" && pwd)"
ARCHIVE_PATH="$OUT_DIR/SuzakuClipperSafari.xcarchive"
EXPORT_DIR="$OUT_DIR/export"
rm -rf "$ARCHIVE_PATH" "$EXPORT_DIR"

run_logged() {
    local logfile="$1"; shift
    if ! "$@" >"$logfile" 2>&1; then
        tail -n 80 "$logfile" >&2
        die "failed (full log: $logfile): $1 $2"
    fi
}

mkdir -p "$DERIVED_DATA"
rm -rf "$DERIVED_DATA/Build/Intermediates.noindex/ArchiveIntermediates/$SCHEME/InstallationBuildProductsLocation"

log "Archiving $APP_NAME $MARKETING_VERSION ($BUILD_NUMBER)"
ARCHIVE_ARGS=(
    -project "$XCODE_PROJECT"
    -scheme "$SCHEME"
    -configuration Release
    -destination "generic/platform=macOS"
    -derivedDataPath "$DERIVED_DATA"
    -archivePath "$ARCHIVE_PATH"
    COMPILER_INDEX_STORE_ENABLE=NO
    CURRENT_PROJECT_VERSION="$BUILD_NUMBER"
)
if [ "$SKIP_EXPORT" -eq 1 ]; then
    ARCHIVE_ARGS+=(CODE_SIGNING_ALLOWED=NO CODE_SIGNING_REQUIRED=NO)
fi
run_logged "$OUT_DIR/archive.log" xcodebuild archive "${ARCHIVE_ARGS[@]}"

APP_IN_ARCHIVE="$ARCHIVE_PATH/Products/Applications/$APP_NAME.app"
EXT_IN_ARCHIVE="$APP_IN_ARCHIVE/Contents/PlugIns/SuzakuClipperExtension.appex"
[ -d "$APP_IN_ARCHIVE" ] || die "archive has no $APP_NAME.app at $APP_IN_ARCHIVE"
[ -d "$EXT_IN_ARCHIVE" ] || die "archive has no SuzakuClipperExtension.appex at $EXT_IN_ARCHIVE"
[ -f "$APP_IN_ARCHIVE/Contents/Resources/PrivacyInfo.xcprivacy" ] || die "missing PrivacyInfo.xcprivacy in host app"
[ -f "$EXT_IN_ARCHIVE/Contents/Resources/PrivacyInfo.xcprivacy" ] || die "missing PrivacyInfo.xcprivacy in extension"
[ -f "$EXT_IN_ARCHIVE/Contents/Resources/manifest.json" ] || die "missing synced manifest.json in extension"

python3 - "$APP_IN_ARCHIVE" "$EXT_IN_ARCHIVE" "$APP_BUNDLE_ID" "$EXT_BUNDLE_ID" "$MARKETING_VERSION" "$BUILD_NUMBER" <<'PYTHON'
import json, pathlib, plistlib, sys

app_path, ext_path, app_id, ext_id, expected_ver, expected_build = sys.argv[1:]
for bundle_dir, expected_id in ((app_path, app_id), (ext_path, ext_id)):
    info = plistlib.loads((pathlib.Path(bundle_dir) / "Contents" / "Info.plist").read_bytes())
    if info.get("CFBundleIdentifier") != expected_id:
        raise SystemExit(f"{bundle_dir}: CFBundleIdentifier={info.get('CFBundleIdentifier')!r} != {expected_id!r}")
    if str(info.get("CFBundleShortVersionString", "")) != expected_ver:
        raise SystemExit(f"{bundle_dir}: CFBundleShortVersionString={info.get('CFBundleShortVersionString')!r} != {expected_ver!r}")
    if str(info.get("CFBundleVersion", "")) != expected_build:
        raise SystemExit(f"{bundle_dir}: CFBundleVersion={info.get('CFBundleVersion')!r} != {expected_build!r}")

manifest = json.loads((pathlib.Path(ext_path) / "Contents" / "Resources" / "manifest.json").read_text(encoding="utf-8"))
if manifest.get("manifest_version") != 3:
    raise SystemExit(f"Expected manifest_version 3, got {manifest.get('manifest_version')!r}")
if "minimum_chrome_version" in manifest or "browser_specific_settings" in manifest:
    raise SystemExit("Safari manifest.json still contains Chrome/Firefox-only keys")
bg = manifest.get("background") or {}
if bg.get("service_worker") != "background.js" or bg.get("type") != "module" or "scripts" in bg:
    raise SystemExit(f"Unexpected Safari background config: {bg!r}")
PYTHON

log "Validated archive bundle versions, privacy manifests, and Safari MV3 manifest"

if [ "$SKIP_EXPORT" -eq 1 ]; then
    log "Skipping export (--skip-export)"
    echo "Archive: $ARCHIVE_PATH"
    exit 0
fi

[ -f "$EXPORT_OPTIONS" ] || die "missing ExportOptions.plist at $EXPORT_OPTIONS"
log "Exporting Mac App Store package"
run_logged "$OUT_DIR/export.log" xcodebuild -exportArchive \
    -archivePath "$ARCHIVE_PATH" \
    -exportPath "$EXPORT_DIR" \
    -exportOptionsPlist "$EXPORT_OPTIONS"

PKG_PATH=""
for candidate in "$EXPORT_DIR"/*.pkg; do
    [ -f "$candidate" ] || continue
    [ -z "$PKG_PATH" ] || die "export produced more than one .pkg in $EXPORT_DIR"
    PKG_PATH="$candidate"
done
[ -n "$PKG_PATH" ] || die "export did not produce a .pkg in $EXPORT_DIR"
PKG_BYTES="$(stat -f%z "$PKG_PATH")"
[ "$PKG_BYTES" -gt 0 ] || die "$PKG_PATH is empty"
log "Exported $PKG_PATH ($PKG_BYTES bytes)"
