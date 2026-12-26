#!/usr/bin/env bash
# Build inside the Ubuntu 22.04 container with the runner's pinned Rust toolchain.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get update
apt-get install -y --no-install-recommends build-essential ca-certificates git pkg-config \
  cmake nasm libxkbcommon-dev libxkbcommon-x11-0 libwayland-dev libfontconfig1-dev
export PATH="/opt/rust/bin:$PATH"
cargo build --release --locked -p phoenixd -p phoenix-cli -p phoenix-desktop

for program in target/release/{suzaku,suzakud,suzaku-cli}; do
  required="$(LC_ALL=C readelf -W --version-info "$program" |
    awk '/Name: GLIBC_[0-9]/ { print substr($3, 7) }' | sort -V | tail -1)"
  echo "$program requires glibc $required"
  if [[ -z "$required" ]] || ! dpkg --compare-versions "$required" le 2.35; then
    echo "::error::$program must run on glibc 2.35"
    exit 1
  fi
done
target/release/suzaku-cli --version
target/release/suzakud --help >/dev/null

# These X11 keyboard libraries are often absent on minimal desktops.
mkdir -p target/appimage-libs
for pkg in libxkbcommon-x11-0 libxkbcommon0 libxcb-xkb1; do
  cp -L "/usr/share/doc/$pkg/copyright" "target/appimage-libs/$pkg.copyright"
done
lib="/usr/lib/$(dpkg-architecture -qDEB_HOST_MULTIARCH)"
cp -L "$lib"/{libxkbcommon-x11.so.0,libxkbcommon.so.0,libxcb-xkb.so.1} target/appimage-libs/
