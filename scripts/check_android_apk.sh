#!/bin/bash
# Check a release APK: package, version, ABI, alignment, and that it is not debuggable.
#
# Usage: ./scripts/check_android_apk.sh <apk> <versionName> <versionCode>
#
# Uses the newest build-tools in $ANDROID_HOME (default ~/dev/android-sdk).

set -euo pipefail

die() { echo "::error::$*" >&2; exit 1; }
[ "$#" -eq 3 ] || die "usage: check_android_apk.sh <apk> <versionName> <versionCode>"
apk="$1" version_name="$2" version_code="$3"
sdk="${ANDROID_HOME:-$HOME/dev/android-sdk}"
tools="$(find "$sdk/build-tools" -mindepth 1 -maxdepth 1 -type d | sort -V | tail -n 1)"
[ -x "$tools/aapt2" ] || die "no aapt2 in $sdk/build-tools"

badging="$("$tools/aapt2" dump badging "$apk")"
expected="package: name='com.lipphardt.suzaku' versionCode='$version_code' versionName='$version_name'"
[[ "$badging" == "$expected"* ]] || die "unexpected APK identity: ${badging%%$'\n'*} (expected $expected)"
native="$(grep '^native-code:' <<< "$badging" || true)"
[ "$native" = "native-code: 'arm64-v8a'" ] || die "unexpected ABIs: ${native:-none}"
! grep -q '^application-debuggable' <<< "$badging" || die "the APK is debuggable"
"$tools/zipalign" -c -p 4 "$apk" >/dev/null || die "the APK is not aligned"
echo "==> $(basename "$apk"): ${expected#package: }, arm64-v8a, $(stat -c%s "$apk") bytes"
