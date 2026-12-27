#!/usr/bin/env bash
# Produce one signed APT archive and Flatpak remote from the exact Debian payloads.
# The public site unpacks only the two repositories and the installation descriptors.
set -euo pipefail
key_material=${LINUX_REPOSITORY_SIGNING_KEY:-}
unset LINUX_REPOSITORY_SIGNING_KEY
version=$1
packages=$(realpath "$2")
dist=$(realpath -m "$3")
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
mkdir -p target "$dist"
work=$(mktemp -d -p "$PWD/target" suzaku-repos.XXXXXX)
# GnuPG keeps its keyring in memory-backed storage, outside all artifacts.
GNUPGHOME=$(mktemp -d /dev/shm/suzaku-keys.XXXXXX)
export GNUPGHOME
cleanup() {
  gpgconf --kill all || true
  rm -rf -- "$GNUPGHOME" "$work"
}
trap cleanup EXIT

if [[ ${IS_RELEASE:-false} = true ]]; then
  [[ -n "$key_material" && ${GITHUB_EVENT_NAME:-} = push && ${GITHUB_REF:-} = "refs/tags/v$version" ]]
  gpg --batch --quiet --import <<< "$key_material"
  unset key_material
  # Reject a missing key or an unexpected signing identity before signing any package.
  gpg --batch --dearmor --output "$work/pin.gpg" scripts/linux/repository-key.asc
  gpg --batch --export | cmp "$work/pin.gpg" -
else
  [[ -z "$key_material" ]]
  gpg --batch --quiet --pinentry-mode loopback --passphrase '' \
    --quick-generate-key 'Suzaku package rehearsal' rsa3072 sign 1d
fi
key=$(gpg --batch --with-colons --list-secret-keys | awk -F: '$1 == "fpr" {print $10}')
[[ "$key" =~ ^[A-F0-9]{40}$ ]]
site="$work/site"
apt="$site/apt"
repo="$site/flatpak"
id=jp.lipphardt.suzaku
base=https://fredddi43.github.io/suzaku
runtime_repo=https://dl.flathub.org/repo/flathub.flatpakrepo
mkdir -p "$apt/pool/main"
gpg --batch --export "$key" > "$work/public.gpg"
gpg --batch --armor --export "$key" > "$site/suzaku.asc"
cat > "$site/suzaku.sources" <<EOF
Types: deb
URIs: $base/apt
Suites: stable
Components: main
Signed-By:
$(sed -e 's/^$/./' -e 's/^/ /' "$site/suzaku.asc")
EOF
cat > "$site/suzaku.flatpakref" <<EOF
[Flatpak Ref]
Name=$id
Branch=stable
Title=Suzaku
Url=$base/flatpak/
IsRuntime=false
SuggestRemoteName=suzaku
RuntimeRepo=$runtime_repo
GPGKey=$(base64 -w0 "$work/public.gpg")
EOF

for arch in x86_64 aarch64; do
  if [[ "$arch" = x86_64 ]]; then deb_arch=amd64; else deb_arch=arm64; fi
  deb="pool/main/suzaku_${version}_$deb_arch.deb"
  cp "$packages/suzaku-linux-$deb_arch.deb" "$apt/$deb"
  test "$(dpkg-deb -f "$apt/$deb" Package)" = suzaku
  test "$(dpkg-deb -f "$apt/$deb" Architecture)" = "$deb_arch"
  test "$(dpkg-deb -f "$apt/$deb" Version)" = "$version"
  index="$apt/dists/stable/main/binary-$deb_arch"
  mkdir -p "$index"
  (cd "$apt"; apt-ftparchive packages "$deb") > "$index/Packages"
  grep -Fx "Filename: $deb" "$index/Packages"
  gzip -n -c "$index/Packages" > "$index/Packages.gz"

  build="$work/$arch"
  dpkg-deb -x "$apt/$deb" "$build"
  mv "$build/usr" "$build/files"
  # Bundle the pinned static ffmpeg binary and license from the portable archive so the
  # Flatpak sandbox has a decoder even when the runtime omits the ffmpeg CLI.
  tar -xzf "$packages/suzaku-linux-$arch.tar.gz" -C "$build/files/bin" --strip-components=1 \
    "suzaku-linux-$arch/ffmpeg"
  tar -xzf "$packages/suzaku-linux-$arch.tar.gz" -C "$build/files/share/doc/suzaku" --strip-components=1 \
    "suzaku-linux-$arch/ffmpeg.LICENSE"
  test -x "$build/files/bin/ffmpeg"
  test -f "$build/files/share/doc/suzaku/ffmpeg.LICENSE"
  cat > "$build/metadata" <<EOF
[Application]
name=$id
runtime=org.freedesktop.Platform/$arch/25.08
sdk=org.freedesktop.Sdk/$arch/25.08
EOF
  share="$build/files/share"
  # Flatpak reads the catalog form of AppStream metadata when it generates its summary.
  mkdir -p "$share/app-info/xmls" "$share/app-info/icons/flatpak/64x64"
  cp "$share/icons/hicolor/64x64/apps/$id.png" "$share/app-info/icons/flatpak/64x64/"
  {
    echo '<components version="1.0">'
    sed -e "1d" -e "/<name>Suzaku<\/name>/a\  <icon type=\"cached\" width=\"64\" height=\"64\">$id.png</icon>" "$share/metainfo/$id.metainfo.xml"
    echo '</components>'
  } | gzip -n > "$share/app-info/xmls/$id.xml.gz"
  # Libraries are frequently on removable drives. Keep OS files and devices outside the sandbox.
  flatpak build-finish --command=suzaku --share=ipc --share=network \
    --socket=wayland --socket=fallback-x11 --socket=pulseaudio --device=dri \
    --filesystem=home --filesystem=/media --filesystem=/run/media --filesystem=/mnt \
    --talk-name=org.kde.StatusNotifierWatcher "$build"
  flatpak build-export --no-update-summary --arch="$arch" --gpg-sign="$key" "$repo" "$build" stable
  flatpak build-bundle --arch="$arch" --gpg-keys="$work/public.gpg" \
    --repo-url="$base/flatpak/" --runtime-repo="$runtime_repo" \
    "$repo" "$dist/suzaku-linux-$arch.flatpak" "$id" stable
done

release="$apt/dists/stable/Release"
apt-ftparchive -o APT::FTPArchive::Release::Origin=Suzaku \
  -o APT::FTPArchive::Release::Label=Suzaku -o APT::FTPArchive::Release::Suite=stable \
  -o APT::FTPArchive::Release::Codename=stable -o APT::FTPArchive::Release::Architectures='amd64 arm64' \
  -o APT::FTPArchive::Release::Components=main release "$apt/dists/stable" > "$work/Release"
mv "$work/Release" "$release"
gpg --batch --local-user "$key" --digest-algo SHA256 --clearsign --output "$apt/dists/stable/InRelease" "$release"
gpgv --keyring "$work/public.gpg" "$apt/dists/stable/InRelease"
flatpak build-update-repo --title=Suzaku --default-branch=stable --gpg-sign="$key" "$repo"
ostree --repo="$repo" fsck
ostree --repo="$work/check" init --mode=bare-user
ostree --repo="$work/check" remote add --gpg-import="$work/public.gpg" --set=gpg-verify-summary=true suzaku "file://$repo"
ostree --repo="$work/check" pull --untrusted --commit-metadata-only suzaku \
  "app/$id/x86_64/stable" "app/$id/aarch64/stable"
tar -C "$site" -czf "$dist/suzaku-linux-repositories.tar.gz" apt flatpak suzaku.sources suzaku.asc suzaku.flatpakref
