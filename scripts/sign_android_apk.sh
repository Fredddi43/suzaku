#!/bin/bash
# Sign the release APK with the release keystore and verify the result.
#
# Usage: ./scripts/sign_android_apk.sh <unsigned.apk> <signed.apk>
#
# Environment (all four required):
#   ANDROID_KEYSTORE_BASE64    the release keystore, base64 encoded
#   ANDROID_KEYSTORE_PASSWORD
#   ANDROID_KEY_ALIAS
#   ANDROID_KEY_PASSWORD
#
# Runs after the build, in its own job, so Gradle and npm code never see the key.

set -euo pipefail

die() { echo "::error::$*" >&2; exit 1; }
[ "$#" -eq 2 ] || die "usage: sign_android_apk.sh <unsigned.apk> <signed.apk>"
unsigned="$1" signed="$2"
for name in ANDROID_KEYSTORE_BASE64 ANDROID_KEYSTORE_PASSWORD ANDROID_KEY_ALIAS ANDROID_KEY_PASSWORD; do
    [ -n "${!name:-}" ] || die "$name is not set"
done
sdk="${ANDROID_HOME:-$HOME/dev/android-sdk}"
tools="$(find "$sdk/build-tools" -mindepth 1 -maxdepth 1 -type d | sort -V | tail -n 1)"
[ -x "$tools/apksigner" ] || die "no apksigner in $sdk/build-tools"

keystore="$(mktemp "${RUNNER_TEMP:-/tmp}/suzaku-keystore.XXXXXX")" # created 0600
trap 'rm -f "$keystore"' EXIT
printf '%s' "$ANDROID_KEYSTORE_BASE64" | base64 -d > "$keystore"

"$tools/apksigner" sign --ks "$keystore" \
    --ks-key-alias "$ANDROID_KEY_ALIAS" \
    --ks-pass env:ANDROID_KEYSTORE_PASSWORD \
    --key-pass env:ANDROID_KEY_PASSWORD \
    --v4-signing-enabled false \
    --out "$signed" "$unsigned"
certificate="$("$tools/apksigner" verify --verbose --print-certs "$signed")"
if grep -qi 'CN=Android Debug' <<< "$certificate"; then
    rm -f "$signed"
    die "the keystore is an Android debug keystore. Releases need their own key."
fi
grep -E '^(Verified using v[23]|Signer #1 certificate (DN|SHA-256))' <<< "$certificate"
