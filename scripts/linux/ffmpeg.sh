#!/usr/bin/env bash
# Run from the repository root in the Jammy build container, or from an extracted
# source bundle with build-essential, meson, nasm, pkg-config, xz-utils and zlib1g-dev.
set -euo pipefail
out="$PWD/target/media-tools"
sources="$PWD/sources"
mkdir -p "$out"
work=$(mktemp -d -p "$out" build.XXXXXX)
trap 'rm -rf -- "$work"' EXIT
prefix="$work/deps"
jobs=$(nproc)

# Keep the corresponding sources and build instructions alongside the release.
unpack() {
  local url=$1 sha=$2 dir=$3 archive=${1##*/}
  if [[ -f "$sources/$archive" ]]; then
    cp "$sources/$archive" "$work/$archive"
  else
    curl -fsSL --proto '=https' --retry 3 "$url" -o "$work/$archive"
  fi
  echo "$sha  $work/$archive" | sha256sum --check --strict
  mkdir "$work/$dir"
  tar -xf "$work/$archive" -C "$work/$dir" --strip-components=1
}
unpack https://ffmpeg.org/releases/ffmpeg-8.1.4.tar.xz \
  8155bdaf6640bfcec206d543a152832d1737a225eb64edf7d9e4f912f0f04bac ffmpeg
unpack https://deb.debian.org/debian/pool/main/x/x264/x264_0.164.3108+git31e19f9.orig.tar.gz \
  41606cb8e788a7f8c4514290646d4ba5c7bc68d9e1ccd1a73f446a90546913eb x264
unpack https://deb.debian.org/debian/pool/main/d/dav1d/dav1d_1.5.5.orig.tar.xz \
  ca96b1d0ba3f01f55de7231d775892b64994ba061aaeeaaa4f662a390b3abf9e dav1d

cp "$0" "$work/ffmpeg.sh"
(
  cd "$work"
  mkdir sources
  mv -- *.tar.* sources/
  tar -czf "$out/suzaku-ffmpeg-source.tar.gz" ffmpeg.sh sources
  cd x264
  ./configure --prefix="$prefix" --enable-static --enable-pic --disable-cli --disable-opencl
  make -j"$jobs" install
)
meson setup "$work/dav1d-build" "$work/dav1d" --prefix="$prefix" --libdir=lib \
  --default-library=static --buildtype=release -Denable_tests=false -Denable_tools=false
ninja -C "$work/dav1d-build" -j"$jobs" install
(
  cd "$work/ffmpeg"
  PKG_CONFIG_PATH="$prefix/lib/pkgconfig" ./configure --disable-autodetect --disable-debug \
    --disable-doc --disable-ffplay --disable-network --disable-devices --enable-indev=lavfi --enable-zlib \
    --enable-gpl --enable-libx264 --enable-libdav1d --pkg-config-flags=--static
  make -j"$jobs" ffmpeg ffprobe
  install -m755 ffmpeg ffprobe "$out/"
  cat COPYING.GPLv2 "$work/dav1d/COPYING" > "$out/ffmpeg.LICENSE"
)
"$out/ffmpeg" -v error -f lavfi -i color=size=64x64 -frames:v 1 -c:v libx264 "$work/sample.mp4"
"$out/ffprobe" -v error -show_entries stream=codec_name -of csv=p=0 "$work/sample.mp4" | grep -Fx h264
