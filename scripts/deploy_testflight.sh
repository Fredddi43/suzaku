#!/bin/bash
# Build, sign and (optionally) upload the Suzaku iOS app (mobile/) to TestFlight.
#
# Builds the NitroUI + React + TypeScript app in mobile/ (see mobile/ios/NitroUI.xcodeproj).
# Runs on a macOS CI runner (Xcode, bun, asc). Normally invoked by
# .github/workflows/ios-testflight.yml inside the user's Aqua GUI session so that
# codesign can reach the login keychain; see that workflow for why.
#
# Usage:
#   ./scripts/deploy_testflight.sh [--skip-upload] [--skip-js-checks] [--wait | --no-wait]
#                                  [--app-id <id>] [--build-number <n>]
#                                  [--what-to-test <text>] [--tester-email <email>]
#
#   --skip-upload     install deps, typecheck, archive + export a signed .ipa, do not touch
#                     App Store Connect
#   --skip-js-checks  skip bun install + typecheck (caller already ran them; still verifies
#                     mobile/.nitro/NitroUI.xcconfig exists)
#   --wait            wait for Apple to finish processing the uploaded build (also controlled
#                     via PHOENIX_WAIT_FOR_PROCESSING=true|1; skipped by default when the
#                     "Private Internal" group has access to all builds)
#   --no-wait         do not wait for Apple processing when "Private Internal" auto-distributes
#   --app-id          App Store Connect app id (default: $PHOENIX_ASC_APP_ID, else looked up
#                     by bundle id with `asc apps list`)
#   --build-number    CFBundleVersion override (default: `asc builds next-build-number`)
#   --what-to-test    TestFlight "What to Test" notes
#   --tester-email    optional internal tester to ensure is in the "Private Internal" group
#                     (default: $PHOENIX_TESTER_EMAIL; skipped when empty)
#
# Environment:
#   PHOENIX_DERIVED_DATA_PATH    persistent DerivedData directory for incremental archives
#                                (default: $HOME/.cache/phoenix-ci/DerivedData-<checkout-hash>)
#   PHOENIX_WAIT_FOR_PROCESSING  set to 1/true to wait for Apple processing after upload
#
# Bash 3.2 compatible (the macOS /bin/bash).

set -euo pipefail

# App Store / TestFlight builds must never bundle the opt-in funscript plugin.
case "${SUZAKU_INCLUDE_FUNSCRIPT:-}" in
    ""|0|false|FALSE|no|NO)
        export SUZAKU_INCLUDE_FUNSCRIPT=0
        ;;
    *)
        echo "::error::SUZAKU_INCLUDE_FUNSCRIPT must not be enabled for App Store / TestFlight builds" >&2
        exit 1
        ;;
esac

# Resolved from this file, not from $PWD or a hard-coded checkout: the CI workspace and a
# manual checkout live in different places.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
MOBILE_DIR="$PROJECT_DIR/mobile"
IOS_DIR="$MOBILE_DIR/ios"

BUNDLE_ID="com.lipphardt.suzaku"
XCODE_PROJECT="NitroUI.xcodeproj"
SCHEME="NitroUI"
GROUP_NAME="Private Internal"
# Optional shared iOS build lock directory (set IOS_LANE_LOCK_DIR on a shared macOS runner).
# The lock implementation lives in scripts/lib/ios_lane_lock.sh in this repo, never sourced
# from outside the checkout.
LOCK_DIR="${IOS_LANE_LOCK_DIR:-}"

SKIP_UPLOAD=0
SKIP_JS_CHECKS=0
WAIT_FOR_PROCESSING=0
case "${PHOENIX_WAIT_FOR_PROCESSING:-}" in
    1|true|TRUE|yes|YES) WAIT_FOR_PROCESSING=1 ;;
esac
APP_ID="${PHOENIX_ASC_APP_ID:-}"
BUILD_NUMBER=""
WHAT_TO_TEST="Suzaku iOS TestFlight build"
TESTER_EMAIL="${PHOENIX_TESTER_EMAIL:-}"
PROJECT_HASH="$(printf '%s' "$PROJECT_DIR" | shasum -a 256 | awk '{print substr($1, 1, 12)}')"
DERIVED_DATA_PATH="${PHOENIX_DERIVED_DATA_PATH:-$HOME/.cache/phoenix-ci/DerivedData-$PROJECT_HASH}"

log()  { echo "==> $*"; }
warn() { echo "::warning::$*" >&2; }
die()  { echo "::error::$*" >&2; exit 1; }

need_value() { [ "$#" -ge 2 ] && [ -n "$2" ] || die "$1 needs a value"; }

while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-upload)    SKIP_UPLOAD=1; shift ;;
        --skip-js-checks) SKIP_JS_CHECKS=1; shift ;;
        --wait)           WAIT_FOR_PROCESSING=1; shift ;;
        --no-wait)        WAIT_FOR_PROCESSING=0; shift ;;
        --app-id)         need_value "$@"; APP_ID="$2"; shift 2 ;;
        --build-number)   need_value "$@"; BUILD_NUMBER="$2"; shift 2 ;;
        --what-to-test)   need_value "$@"; WHAT_TO_TEST="$2"; shift 2 ;;
        --tester-email)   need_value "$@"; TESTER_EMAIL="$2"; shift 2 ;;
        -h|--help)        sed -n '2,32p' "${BASH_SOURCE[0]}"; exit 0 ;;
        *)                die "unknown argument: $1" ;;
    esac
done

if [ -n "$BUILD_NUMBER" ]; then
    case "$BUILD_NUMBER" in
        *[!0-9]*|0) die "--build-number must be a positive integer" ;;
    esac
fi

# bun (installed under ~/.bun), Homebrew tools (asc, jq, node) are not on the minimal PATH of
# launchd / CI shells.
export PATH="$HOME/.bun/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"

command -v bun >/dev/null 2>&1 || die "bun not found on PATH (expected \$HOME/.bun/bin/bun)"
command -v node >/dev/null 2>&1 || die "node not found on PATH (needed to sync Safari Web Extension resources)"
command -v xcodebuild >/dev/null 2>&1 || die "xcodebuild not found on PATH"
if [ "$SKIP_UPLOAD" -eq 0 ]; then
    command -v asc >/dev/null 2>&1 || die "asc not found on PATH"
    command -v jq >/dev/null 2>&1 || die "jq not found on PATH"
fi

# Serialize concurrent iOS builds on a shared macOS runner when IOS_LANE_LOCK_DIR is configured.
# shellcheck source=scripts/lib/ios_lane_lock.sh
. "$SCRIPT_DIR/lib/ios_lane_lock.sh"
if [ -n "$LOCK_DIR" ] && [ -d "$LOCK_DIR" ]; then
    ios_lane_lock_acquire "$LOCK_DIR" "$$" "phoenix-testflight" \
        || die "could not take the ios_lane lock in $LOCK_DIR"
    trap 'ios_lane_lock_release "$$"' EXIT
elif [ -n "$LOCK_DIR" ]; then
    warn "$LOCK_DIR not found; continuing without the ios_lane lock"
fi

# ---- JavaScript dependencies + typecheck ---------------------------------------------------
# `bun install` runs the package's `postinstall` (`nitro-ui prepare`), which writes
# mobile/.nitro/ with absolute paths of THIS checkout (xcconfig, linked native sources). It
# must therefore run in the checkout that gets archived, never be copied from another one.

cd "$MOBILE_DIR"

if [ "$SKIP_JS_CHECKS" -eq 1 ]; then
    log "Skipping JavaScript install + typecheck (--skip-js-checks)"
    [ -f "$MOBILE_DIR/.nitro/NitroUI.xcconfig" ] \
        || die "mobile/.nitro/NitroUI.xcconfig missing (--skip-js-checks requires bun install / nitro-ui prepare to have run first)"
    [ -f "$MOBILE_DIR/.nitro/app/Package.swift" ] \
        || die "mobile/.nitro/app/Package.swift missing (--skip-js-checks requires bun install / nitro-ui prepare to have run first)"
    [ -d "$MOBILE_DIR/.nitro/native" ] \
        || die "mobile/.nitro/native missing (--skip-js-checks requires bun install / nitro-ui prepare to have run first)"
    grep -Fq "NITRO_PROJECT_ROOT = $MOBILE_DIR" "$MOBILE_DIR/.nitro/NitroUI.xcconfig" \
        || die "mobile/.nitro/NitroUI.xcconfig does not point at $MOBILE_DIR (stale or copied .nitro directory)"
else
    # Locked install only. An unlocked `bun install` would resolve fresh versions and run their
    # install scripts on the signing runner, so an out-of-date mobile/bun.lock fails the build.
    log "Installing JavaScript dependencies (bun $(bun --version))"
    bun install --frozen-lockfile \
        || die "bun install --frozen-lockfile failed. mobile/bun.lock is out of date (or this bun version rewrites it): run 'bun install' in mobile/ and commit mobile/bun.lock."
    [ -f "$MOBILE_DIR/.nitro/NitroUI.xcconfig" ] || die "nitro-ui prepare did not generate mobile/.nitro/NitroUI.xcconfig"

    log "Typechecking"
    bun run typecheck
fi

cd "$IOS_DIR"

# MARKETING_VERSION is the same in every build configuration; take the first occurrence.
MARKETING_VERSION="$(sed -n 's/^[[:space:]]*MARKETING_VERSION = \([^;[:space:]]*\);.*/\1/p' "$XCODE_PROJECT/project.pbxproj" | head -n 1 | tr -d '"')"
[ -n "$MARKETING_VERSION" ] || die "could not read MARKETING_VERSION from $XCODE_PROJECT/project.pbxproj"

# ---- App Store Connect lookups (only when uploading) -------------------------------------

run_asc_optional() {
    # run_asc_optional <label> <command...>: run an idempotent `asc` step and surface stderr on failure
    # rather than silently swallowing broken flags or auth errors into /dev/null.
    local label="$1"; shift
    local err_file
    err_file="$(mktemp)"
    if ! "$@" >/dev/null 2>"$err_file"; then
        local detail
        detail="$(tr -s '[:space:]' ' ' < "$err_file" | sed 's/^ //; s/ $//')"
        warn "$label: ${detail:-command exited non-zero}"
    fi
    rm -f "$err_file"
}

if [ "$SKIP_UPLOAD" -eq 0 ]; then
    if [ -z "$APP_ID" ]; then
        log "Looking up App Store Connect app for $BUNDLE_ID"
        APP_ID="$(asc apps list --bundle-id "$BUNDLE_ID" --output json | jq -r '.data[0].id // empty')"
    fi
    [ -n "$APP_ID" ] || die "No App Store Connect app record exists for $BUNDLE_ID. Create it once (App Store Connect > Apps > + , bundle ID $BUNDLE_ID, name 'Suzaku'), or pass --app-id / set PHOENIX_ASC_APP_ID."
    log "App Store Connect app id: $APP_ID"

    if [ -z "$BUILD_NUMBER" ]; then
        NEXT_ERR="$(mktemp)"
        if NEXT_JSON="$(asc builds next-build-number --app "$APP_ID" --version "$MARKETING_VERSION" --platform IOS --output json 2>"$NEXT_ERR")"; then
            BUILD_NUMBER="$(printf '%s' "$NEXT_JSON" | jq -r '.nextBuildNumber // empty')"
        else
            NEXT_MSG="$(tr '\n' ' ' < "$NEXT_ERR")"
            rm -f "$NEXT_ERR"
            die "asc builds next-build-number failed: ${NEXT_MSG:-unknown error}. Pass --build-number to override."
        fi
        rm -f "$NEXT_ERR"
        [ -n "$BUILD_NUMBER" ] || die "asc builds next-build-number returned an empty nextBuildNumber. Pass --build-number to override."
    fi
fi
[ -n "$BUILD_NUMBER" ] || BUILD_NUMBER="${GITHUB_RUN_NUMBER:-1}"
log "Version $MARKETING_VERSION ($BUILD_NUMBER)"

# ---- Archive + export --------------------------------------------------------------------

BUILD_DIR="$IOS_DIR/build"
ARCHIVE_PATH="$BUILD_DIR/Phoenix.xcarchive"
EXPORT_DIR="$BUILD_DIR/export"
IPA_PATH=""
rm -rf "$ARCHIVE_PATH" "$EXPORT_DIR"
mkdir -p "$BUILD_DIR"

run_logged() {
    # run_logged <logfile> <command...>: keep CI output short, show the tail only on failure.
    local logfile="$1"; shift
    if ! "$@" >"$logfile" 2>&1; then
        tail -n 80 "$logfile" >&2
        die "failed (full log: $logfile): $1 $2"
    fi
}

mkdir -p "$DERIVED_DATA_PATH"
# Clear previously staged app bundle files while keeping compiled objects, Swift modules, and
# SourcePackages warm so deleted/renamed files cannot linger inside the new archive.
rm -rf "$DERIVED_DATA_PATH/Build/Intermediates.noindex/ArchiveIntermediates/$SCHEME/InstallationBuildProductsLocation"
log "Archiving (Release, generic iOS device, DerivedData: $DERIVED_DATA_PATH)"
run_logged "$BUILD_DIR/archive.log" xcodebuild archive \
    -project "$IOS_DIR/$XCODE_PROJECT" \
    -scheme "$SCHEME" \
    -configuration Release \
    -destination 'generic/platform=iOS' \
    -derivedDataPath "$DERIVED_DATA_PATH" \
    -archivePath "$ARCHIVE_PATH" \
    COMPILER_INDEX_STORE_ENABLE=NO \
    CURRENT_PROJECT_VERSION="$BUILD_NUMBER"

APP_IN_ARCHIVE="$ARCHIVE_PATH/Products/Applications/$SCHEME.app"
[ -d "$APP_IN_ARCHIVE" ] || die "archive has no $SCHEME.app at $APP_IN_ARCHIVE"
[ -f "$APP_IN_ARCHIVE/PrivacyInfo.xcprivacy" ] || die "archive has no PrivacyInfo.xcprivacy in $SCHEME.app"
[ -f "$APP_IN_ARCHIVE/PlugIns/SuzakuShare.appex/PrivacyInfo.xcprivacy" ] || die "archive has no PrivacyInfo.xcprivacy in SuzakuShare.appex"
[ -f "$APP_IN_ARCHIVE/PlugIns/SuzakuSafari.appex/PrivacyInfo.xcprivacy" ] || die "archive has no PrivacyInfo.xcprivacy in SuzakuSafari.appex"
[ -f "$APP_IN_ARCHIVE/PlugIns/SuzakuSafari.appex/manifest.json" ] || die "archive has no manifest.json in SuzakuSafari.appex"
validate_bundle_version() {
    local bundle="$1" label="$2"
    [ -f "$bundle/Info.plist" ] || die "Missing Info.plist for $label at $bundle/Info.plist"
    python3 - "$bundle/Info.plist" "$label" "$MARKETING_VERSION" "$BUILD_NUMBER" <<'PYTHON' || die "Version mismatch in $label Info.plist"
import pathlib, plistlib, sys
plist_path, label, expected_short, expected_build = sys.argv[1:]
info = plistlib.loads(pathlib.Path(plist_path).read_bytes())
short_ver = str(info.get("CFBundleShortVersionString", ""))
build_ver = str(info.get("CFBundleVersion", ""))
if short_ver != expected_short:
    raise SystemExit(f"{label}: CFBundleShortVersionString={short_ver!r} != {expected_short!r}")
if build_ver != expected_build:
    raise SystemExit(f"{label}: CFBundleVersion={build_ver!r} != {expected_build!r}")
PYTHON
}
validate_bundle_version "$APP_IN_ARCHIVE" "$BUNDLE_ID"
validate_bundle_version "$APP_IN_ARCHIVE/PlugIns/SuzakuShare.appex" "$BUNDLE_ID.share"
validate_bundle_version "$APP_IN_ARCHIVE/PlugIns/SuzakuSafari.appex" "$BUNDLE_ID.safari"
log "Signing identity: $(codesign -dvv "$APP_IN_ARCHIVE" 2>&1 | sed -n 's/^Authority=\(Apple Distribution.*\)/\1/p' | head -n 1)"
# Xcode reads each target's own profile specifier. Never override it globally.
validate_archive_profile() {
    local bundle="$1" identifier="$2" expected="$3" require_app_group="${4:-1}"
    [ -f "$bundle/embedded.mobileprovision" ] || die "Missing embedded profile for $identifier"
    python3 - "$bundle" "$identifier" "$expected" "$IOS_DIR/ExportOptions.plist" "$require_app_group" <<'PYTHON' || die "Invalid distribution profile for $identifier"
import datetime, pathlib, plistlib, subprocess, sys
bundle, identifier, expected, options, require_app_group = sys.argv[1:]
profile = plistlib.loads(subprocess.check_output(["security", "cms", "-D", "-i", bundle + "/embedded.mobileprovision"]))
export = plistlib.loads(pathlib.Path(options).read_bytes())
entitlements = profile["Entitlements"]
signed = plistlib.loads(subprocess.check_output(["codesign", "-d", "--entitlements", ":-", bundle]))
def check(condition, reason):
    if not condition:
        raise SystemExit(identifier + " · " + reason)
check(export["provisioningProfiles"][identifier] == profile["Name"] == expected, "Expected " + expected)
check(profile["ExpirationDate"] > datetime.datetime.now(datetime.timezone.utc).replace(tzinfo=None), "Expired profile")
check(not profile.get("ProvisionedDevices") and not profile.get("ProvisionsAllDevices") and not entitlements.get("get-task-allow"), "App Store profile required")
for values in (entitlements, signed):
    check(values["application-identifier"] == export["teamID"] + "." + identifier, "Wrong team or bundle")
    if require_app_group == "1":
        check("group.com.lipphardt.suzaku" in values.get("com.apple.security.application-groups", []), "Missing shared container")
PYTHON
    log "Verified $identifier with $expected"
}
validate_archive_profile "$APP_IN_ARCHIVE" "$BUNDLE_ID" "Suzaku TestFlight" 1
validate_archive_profile "$APP_IN_ARCHIVE/PlugIns/SuzakuShare.appex" "$BUNDLE_ID.share" "Suzaku Share TestFlight" 1
validate_archive_profile "$APP_IN_ARCHIVE/PlugIns/SuzakuSafari.appex" "$BUNDLE_ID.safari" "Suzaku Safari TestFlight" 0

log "Exporting IPA"
run_logged "$BUILD_DIR/export.log" xcodebuild -exportArchive \
    -archivePath "$ARCHIVE_PATH" \
    -exportPath "$EXPORT_DIR" \
    -exportOptionsPlist "$IOS_DIR/ExportOptions.plist"

# The IPA is named after the product (NitroUI.ipa); take whatever single .ipa the export produced.
for candidate in "$EXPORT_DIR"/*.ipa; do
    [ -f "$candidate" ] || continue
    [ -z "$IPA_PATH" ] || die "export produced more than one .ipa in $EXPORT_DIR"
    IPA_PATH="$candidate"
done
[ -n "$IPA_PATH" ] || die "export did not produce an .ipa in $EXPORT_DIR"
IPA_BYTES="$(stat -f%z "$IPA_PATH")"
[ "$IPA_BYTES" -gt 0 ] || die "$IPA_PATH is empty"
unzip -tq "$IPA_PATH" >/dev/null || die "$IPA_PATH is not a valid zip"

# Re-signing during export can change any profile. Verify what will be sent.
EXPORTED_CHECK="$(mktemp -d "$BUILD_DIR/verify-ipa.XXXXXXXX")"
unzip -q "$IPA_PATH" 'Payload/*' -d "$EXPORTED_CHECK"
EXPORTED_APP="$EXPORTED_CHECK/Payload/$(basename "$APP_IN_ARCHIVE")"
validate_archive_profile "$EXPORTED_APP" "$BUNDLE_ID" "Suzaku TestFlight" 1
validate_archive_profile "$EXPORTED_APP/PlugIns/SuzakuShare.appex" "$BUNDLE_ID.share" "Suzaku Share TestFlight" 1
validate_archive_profile "$EXPORTED_APP/PlugIns/SuzakuSafari.appex" "$BUNDLE_ID.safari" "Suzaku Safari TestFlight" 0
rm -rf -- "$EXPORTED_CHECK"

if [ "$SKIP_UPLOAD" -eq 1 ]; then
    log "Skipping upload (--skip-upload)"
    echo "IPA: $IPA_PATH"
    echo "Size: $IPA_BYTES bytes"
    exit 0
fi

# ---- TestFlight --------------------------------------------------------------------------

# Ensure the internal group and tester before waiting on processing (independent of this build).
log "Ensuring internal group \"$GROUP_NAME\""
GROUP_JSON="$(asc testflight groups list --app "$APP_ID" --internal --name "$GROUP_NAME" --output json)"
GROUP_ID="$(printf '%s' "$GROUP_JSON" | jq -r '.data[0].id // empty')"
GROUP_ALL_BUILDS="$(printf '%s' "$GROUP_JSON" | jq -r '.data[0].attributes.hasAccessToAllBuilds // false')"
if [ -z "$GROUP_ID" ]; then
    GROUP_ID="$(asc testflight groups create --app "$APP_ID" --name "$GROUP_NAME" --internal --access-all-builds --output json \
        | jq -r '(.data | if type == "array" then .[0] else . end).id // empty')"
    GROUP_ALL_BUILDS="true"
fi
[ -n "$GROUP_ID" ] || die "could not find or create TestFlight group \"$GROUP_NAME\""

if [ -n "$TESTER_EMAIL" ]; then
    log "Ensuring tester $TESTER_EMAIL"
    TESTER_ID="$(asc testflight testers list --app "$APP_ID" --email "$TESTER_EMAIL" --output json | jq -r '.data[0].id // empty')"
    if [ -n "$TESTER_ID" ]; then
        run_asc_optional "add $TESTER_EMAIL to \"$GROUP_NAME\"" \
            asc testflight testers add-groups --id "$TESTER_ID" --group "$GROUP_ID"
    else
        run_asc_optional "invite $TESTER_EMAIL to \"$GROUP_NAME\"" \
            asc testflight testers add --app "$APP_ID" --email "$TESTER_EMAIL" --group "$GROUP_NAME"
    fi
fi

log "Uploading to App Store Connect"
asc builds upload --app "$APP_ID" --ipa "$IPA_PATH" \
    --version "$MARKETING_VERSION" --build-number "$BUILD_NUMBER" \
    --test-notes "$WHAT_TO_TEST" --locale en-US

# Info.plist already sets ITSAppUsesNonExemptEncryption=NO, and an internal group with
# hasAccessToAllBuilds=true distributes every processed build automatically. Skip the
# 4-5 minute Apple processing wait unless explicitly requested or manual group assignment is needed.
if [ "$WAIT_FOR_PROCESSING" -eq 0 ] && [ "$GROUP_ALL_BUILDS" = "true" ]; then
    log "Done: Suzaku $MARKETING_VERSION ($BUILD_NUMBER) uploaded to App Store Connect; \"$GROUP_NAME\" receives all builds automatically once Apple finishes processing (pass --wait to wait for processing)."
    exit 0
fi

# Select this exact build rather than `--latest`, which could still resolve to the previous one
# while the new upload is being discovered.
log "Waiting for Apple to process build $BUILD_NUMBER"
asc builds wait --app "$APP_ID" --build-number "$BUILD_NUMBER" \
    --version "$MARKETING_VERSION" --platform IOS --timeout 40m --fail-on-invalid

BUILD_ID="$(asc builds info --app "$APP_ID" --build-number "$BUILD_NUMBER" \
    --version "$MARKETING_VERSION" --platform IOS --output json | jq -r '.data.id // empty')"
[ -n "$BUILD_ID" ] || die "processed build $BUILD_NUMBER not found in App Store Connect"

# Info.plist already declares ITSAppUsesNonExemptEncryption=NO; surface any error as a warning.
run_asc_optional "export compliance update" \
    asc builds update --build-id "$BUILD_ID" --uses-non-exempt-encryption=false

add_build_to_group() {
    # An internal group with access to all builds gets every build automatically, and App Store
    # Connect answers an explicit add with HTTP 422. Skip it then. Treat a 422 as already
    # assigned too (the group is internal), keeping the detail in the log; warn on anything else.
    if [ "$GROUP_ALL_BUILDS" = "true" ]; then
        log "\"$GROUP_NAME\" has access to all builds; build $BUILD_NUMBER is already assigned"
        return 0
    fi
    local err_file detail
    err_file="$(mktemp)"
    if asc builds add-groups --build-id "$BUILD_ID" --group "$GROUP_ID" >/dev/null 2>"$err_file"; then
        rm -f "$err_file"
        log "Added build $BUILD_NUMBER to \"$GROUP_NAME\""
        return 0
    fi
    detail="$(tr -s '[:space:]' ' ' < "$err_file" | sed 's/^ //; s/ $//')"
    rm -f "$err_file"
    if grep -Eq '(HTTP(/[0-9.]+)?|[Ss]tatus( code)?)[^0-9]{0,4}422([^0-9]|$)' <<< "$detail"; then
        log "\"$GROUP_NAME\" already receives the build (HTTP 422 on explicit add: $detail)"
        return 0
    fi
    warn "add build to \"$GROUP_NAME\": ${detail:-command exited non-zero}"
}
add_build_to_group

log "Done: Suzaku $MARKETING_VERSION ($BUILD_NUMBER) is on TestFlight (build id $BUILD_ID)"
