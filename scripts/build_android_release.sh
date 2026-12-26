#!/bin/bash
# Build the unsigned Android release APK, one phase per call.
#
# Usage: ./scripts/build_android_release.sh install-js|build
#
# Run the unsigned build in a separate job from scripts/sign_android_apk.sh.
# Only arm64-v8a is built. It covers the phones that run Android 8 or newer with a 64-bit system,
# and it is the one ABI CI builds and tests. NitroUI has no 32-bit build.

set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/../mobile"
ABIS=arm64-v8a
APK=app/build/outputs/apk/release/app-release-unsigned.apk

die() { echo "::error::$*" >&2; exit 1; }

case "${SUZAKU_INCLUDE_FUNSCRIPT:-}" in
    ""|0) ;;
    *) die "SUZAKU_INCLUDE_FUNSCRIPT must not be enabled for release builds" ;;
esac

case "${1:-}" in
    install-js)
        bun install --frozen-lockfile
        test -f .nitro/android/paths.properties
        ;;
    build)
        cd android
        # app/build.gradle.kts signs releases with this file when it exists.
        [ ! -e app/debug.keystore ] || die "mobile/android/app/debug.keystore must not exist in a release build"
        rm -rf app/build/outputs/apk/release
        ./gradlew --no-daemon "-PnitroUIAbis=$ABIS" \
            :app:assembleRelease
        [ -f "$APK" ] || die "Gradle did not produce $APK: $(ls app/build/outputs/apk/release 2>&1)"
        ;;
    *)
        die "usage: build_android_release.sh install-js|build"
        ;;
esac
