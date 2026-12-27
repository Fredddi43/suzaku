#!/usr/bin/env bash
# Package one native build. Run from the repository root on a matching Linux host.
set -euo pipefail
version=$1
programs=$2
libraries=$3
dist=$4
arch=$(uname -m)
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
case "$arch" in
  x86_64)
    deb_arch=amd64
    ffmpeg_arch=linux64
    ffmpeg_sha=3bd3f0fbc19de29dc1ab395ca8539cd4f202d6a95be6a7ff7a8e2ddb966f92da
    tool_sha=ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0
    runtime_sha=2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d ;;
  aarch64)
    deb_arch=arm64
    ffmpeg_arch=linuxarm64
    ffmpeg_sha=ecc3b94e08441bbb1d1ed4e1d27c6000d8f8e7069a74661db639b8228fce6fdd
    tool_sha=f0837e7448a0c1e4e650a93bb3e85802546e60654ef287576f46c71c126a9158
    runtime_sha=00cbdfcf917cc6c0ff6d3347d59e0ca1f7f45a6df1a428a0d6d8a78664d87444 ;;
  *) echo "Unsupported Linux architecture $arch" >&2; exit 1 ;;
esac

mkdir -p "$dist" target
work=$(mktemp -d -p "$PWD/target" linux-packaging.XXXXXX)
trap 'rm -rf -- "$work"' EXIT
fetch() {
  curl --proto '=https' -fsSL --retry 3 "$1" -o "$2"
  echo "$3  $2" | sha256sum --check --strict
}

# Pin a month-end retained GPL-3.0 static FFmpeg build (glibc 2.28+, compatible with AGPL-3.0-only).
ffmpeg_release=autobuild-2026-11-30-12-45
ffmpeg_archive="ffmpeg-n8.1.3-1018-g945159fc5b-${ffmpeg_arch}-gpl-8.1.tar.xz"
fetch "https://github.com/BtbN/FFmpeg-Builds/releases/download/$ffmpeg_release/$ffmpeg_archive" \
  "$work/$ffmpeg_archive" "$ffmpeg_sha"
mkdir -p "$work/ffmpeg-pkg"
tar -xJf "$work/$ffmpeg_archive" -C "$work/ffmpeg-pkg" --strip-components=1 --wildcards \
  '*/bin/ffmpeg' '*/LICENSE.txt'
ffmpeg_bin="$work/ffmpeg-pkg/bin/ffmpeg"
ffmpeg_license="$work/ffmpeg-pkg/LICENSE.txt"
required_glibc="$(LC_ALL=C readelf -W --version-info "$ffmpeg_bin" |
  awk '/Name: GLIBC_[0-9]/ { print substr($3, 7) }' | sort -V | tail -1)"
if [[ -n "$required_glibc" ]] && ! dpkg --compare-versions "$required_glibc" le 2.35; then
  echo "::error::bundled ffmpeg requires glibc $required_glibc (must be <= 2.35)" >&2
  exit 1
fi
"$ffmpeg_bin" -version >/dev/null

id=jp.lipphardt.suzaku
folder="suzaku-linux-$arch"
mkdir "$work/$folder"
install -m755 "$programs"/{suzaku,suzaku-cli,suzakud} "$ffmpeg_bin" "$work/$folder/"
install -m644 README.md LICENSE "$work/$folder/"
install -m644 "$ffmpeg_license" "$work/$folder/ffmpeg.LICENSE"
tar -C "$work" -czf "$dist/$folder.tar.gz" "$folder"
cli="suzaku-cli-linux-$arch"
mkdir "$work/$cli"
cp "$work/$folder"/{suzaku-cli,LICENSE,README.md} "$work/$cli/"
tar -C "$work" -czf "$dist/$cli.tar.gz" "$cli"

# The Debian package and AppImage share a launcher, metainfo and icons.
root="$work/root"
mkdir -p "$root/usr/bin" "$root/DEBIAN"
install -m755 "$work/$folder"/{suzaku,suzaku-cli,suzakud} "$root/usr/bin/"
share="$root/usr/share"
install -Dm644 LICENSE "$share/doc/suzaku/copyright"
install -Dm644 "scripts/linux/$id.desktop" "$share/applications/$id.desktop"
desktop-file-validate "$share/applications/$id.desktop"
for size in 64 256 512; do
  install -Dm644 "crates/phoenix-desktop/assets/suzaku-icon-$size.png" \
    "$share/icons/hicolor/${size}x$size/apps/$id.png"
done
mkdir -p "$share/metainfo"
sed -e "s/@VERSION@/$version/" -e "s/@DATE@/$(date -u +%F)/" \
  "scripts/linux/$id.metainfo.xml" > "$share/metainfo/$id.metainfo.xml"
cat > "$root/DEBIAN/control" <<EOF
Package: suzaku
Version: $version
Architecture: $deb_arch
Section: graphics
Priority: optional
Maintainer: Friedemann Lipphardt <friedemann.lipphardt@gmail.com>
Homepage: https://fredddi43.github.io/suzaku/
Installed-Size: $(du -sk "$root/usr" | cut -f1)
Depends: libc6 (>= 2.35), libgcc-s1, libfontconfig1, libxkbcommon-x11-0, libwayland-client0, libx11-6, libxrandr2, libxi6, libxcursor1, libvulkan1, ffmpeg
Recommends: mesa-vulkan-drivers, xdg-utils
Description: Local media organizer and viewer
 Organize large libraries of photos, illustrations and video on your own drives.
 Includes the desktop app, local server and command-line tools.
EOF
deb="$dist/suzaku-linux-$deb_arch.deb"
dpkg-deb --root-owner-group -Zxz -z3 --build "$root" "$deb"
test "$(dpkg-deb --field "$deb" Version)" = "$version"
test "$(dpkg-deb --field "$deb" Architecture)" = "$deb_arch"
grep -qw ffmpeg <<< "$(dpkg-deb --field "$deb" Depends)"

# Pin both the packager and the runtime embedded in the resulting executable.
fetch "https://github.com/AppImage/appimagetool/releases/download/1.9.1/appimagetool-$arch.AppImage" \
  "$work/appimagetool" "$tool_sha"
fetch "https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-$arch" \
  "$work/runtime" "$runtime_sha"
chmod +x "$work/appimagetool"
app="$work/Suzaku.AppDir"
mkdir -p "$app" "$root/usr/lib"
mv "$root/usr" "$app/"
install -m755 scripts/linux/AppRun "$app/"
install -m755 "$ffmpeg_bin" "$app/usr/bin/ffmpeg"
install -m644 "$libraries"/*.so.* "$app/usr/lib/"
install -m644 "$libraries"/*.copyright scripts/linux/appimage-runtime.LICENSE "$app/usr/share/doc/suzaku/"
install -m644 "$ffmpeg_license" "$app/usr/share/doc/suzaku/ffmpeg.LICENSE"
ln -s "usr/share/applications/$id.desktop" "$app/$id.desktop"
ln -s "usr/share/icons/hicolor/256x256/apps/$id.png" "$app/$id.png"
ln -s "$id.png" "$app/.DirIcon"
image=$(realpath -m "$dist/$folder.AppImage")
ARCH="$arch" VERSION="$version" "$work/appimagetool" --appimage-extract-and-run \
  --runtime-file "$work/runtime" --no-appstream "$app" "$image"
# Use the built-in extraction path so the check also works on hosts without FUSE.
(cd "$work"; "$image" --appimage-extract >/dev/null)
test -x "$work/squashfs-root/AppRun"
for program in suzaku suzakud suzaku-cli; do
  cmp "$work/squashfs-root/usr/bin/$program" "$programs/$program"
done
cmp "$work/squashfs-root/usr/bin/ffmpeg" "$ffmpeg_bin"
cmp "$work/squashfs-root/usr/share/doc/suzaku/ffmpeg.LICENSE" "$ffmpeg_license"
for library in libxkbcommon.so.0 libxkbcommon-x11.so.0 libxcb-xkb.so.1; do
  cmp "$work/squashfs-root/usr/lib/$library" "$libraries/$library"
done
"$work/squashfs-root/usr/bin/suzaku-cli" --version
"$work/squashfs-root/usr/bin/ffmpeg" -version >/dev/null
