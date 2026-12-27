#!/usr/bin/env bash
# Build inside the Ubuntu 22.04 container with the runner's pinned Rust toolchain.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get update
apt-get install -y --no-install-recommends build-essential ca-certificates git pkg-config \
  cmake nasm xz-utils zlib1g-dev libxkbcommon-dev libwayland-dev libfontconfig1-dev curl bison meson libxcb-xkb-dev xkb-data
export PATH="/opt/rust/bin:$PATH"

# Some desktops lack the X11 adapter. Jammy's 1.4 parser rejects newer Compose
# tables, and mixing its adapter with a newer system parser can crash at startup.
# Build both libraries from the same pinned source against the target glibc.
mkdir -p target/appimage-libs
(
  cd target
  curl -fsSL --proto '=https' --retry 3 \
    https://codeload.github.com/xkbcommon/libxkbcommon/tar.gz/refs/tags/xkbcommon-1.13.1 -o xkb.tar.gz
  echo "aeb951964c2f7ecc08174cb5517962d157595e9e3f38fc4a130b91dc2f9fec18  xkb.tar.gz" | sha256sum --check --strict
  mkdir xkb
  tar -xzf xkb.tar.gz --strip-components=1 -C xkb
  meson setup xkb/out xkb --prefix=/usr --buildtype=release \
    -Denable-docs=false -Denable-tools=false -Denable-xkbregistry=false
  ninja -C xkb/out libxkbcommon.so.0.13.1 libxkbcommon-x11.so.0.13.1
  cp -L xkb/out/libxkbcommon{,-x11}.so.0 appimage-libs/
  cp xkb/LICENSE appimage-libs/libxkbcommon.copyright
  cp -L "/usr/lib/$(dpkg-architecture -qDEB_HOST_MULTIARCH)/libxcb-xkb.so.1" appimage-libs/
  cp -L /usr/share/doc/libxcb-xkb1/copyright appimage-libs/libxcb-xkb1.copyright
)

bash scripts/linux/ffmpeg.sh
cargo build --release --locked -p phoenixd -p phoenix-cli -p phoenix-desktop
for program in target/release/{suzaku,suzakud,suzaku-cli} target/media-tools/{ffmpeg,ffprobe} target/appimage-libs/*.so.*; do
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
