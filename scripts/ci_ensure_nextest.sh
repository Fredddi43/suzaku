#!/usr/bin/env bash
# Print the directory holding a pinned, checksummed cargo-nextest, installing it first if this
# host does not have a verified copy yet. CI runs `PATH="$(scripts/ci_ensure_nextest.sh):$PATH"`.
#
# Trusted runs (`CI_TRUST=trusted`) store the binary in ~/.cache/phoenix-ci/tools/nextest-<version>/;
# PR runs (`CI_TRUST=pr`, or unset under GitHub Actions) use
# ~/.cache/phoenix-ci-pr/tools/nextest-<version>/ to isolate them on machines used for local testing.
# Every invocation verifies the cached binary's SHA-256 (not just `-x`),
# unpacking into a private temp dir and moving into place with one rename on any miss or mismatch.
set -euo pipefail

version=0.9.154
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64)
    asset=x86_64-unknown-linux-gnu.tar.gz
    tar_sha256=4168dffaa1d41dd9490c7027e4f59fe654d0a139cebcc96bf418d42c7c4b0e31
    bin_sha256=d1c67f6626b63822641e12cfd97a9b201ee2ae977c07c578f22ba3fb3585adbd
    bin_name=cargo-nextest
    archive_name=nextest.tar.gz
    ;;
  Darwin-*)
    asset=universal-apple-darwin.tar.gz
    tar_sha256=0418664e66de28e13d9e2cf8c3e0db947b2f59c6d5133c593538aef4e23f4ca8
    bin_sha256=6a5a08c2b5259f4d6cc765a8f3169d429a88501df89b2091efc34194f4d88f9c
    bin_name=cargo-nextest
    archive_name=nextest.tar.gz
    ;;
  MINGW*-x86_64|MSYS*-x86_64|CYGWIN*-x86_64)
    asset=x86_64-pc-windows-msvc.zip
    tar_sha256=5e12f72b603894c6e0a2b2b8c4421e1a3009633ff6ef49be8c85be61f43a9e83
    bin_sha256=3302e2f3de5726677b6b3def268e56c9f584cebd4efe136999b227a22470f205
    bin_name=cargo-nextest.exe
    archive_name=nextest.zip
    ;;
  *)
    echo "ci_ensure_nextest.sh: no pinned cargo-nextest for $(uname -sm)" >&2
    exit 1
    ;;
esac

case "${CI_TRUST:-}" in
  pr)
    tools_root="$HOME/.cache/phoenix-ci-pr/tools"
    ;;
  trusted)
    tools_root="$HOME/.cache/phoenix-ci/tools"
    ;;
  "")
    if [ "${GITHUB_ACTIONS:-}" = "true" ]; then
      tools_root="$HOME/.cache/phoenix-ci-pr/tools"
    else
      tools_root="$HOME/.cache/phoenix-ci/tools"
    fi
    ;;
  *)
    echo "ci_ensure_nextest.sh: invalid CI_TRUST=${CI_TRUST}" >&2
    exit 1
    ;;
esac

dir="$tools_root/nextest-$version"
bin="$dir/$bin_name"

for ancestor in "$HOME/.cache" "$(dirname "$tools_root")" "$tools_root" "$dir"; do
  if [ -L "$ancestor" ]; then
    echo "ci_ensure_nextest.sh: refusing symlinked cache path: $ancestor" >&2
    exit 1
  fi
done

check_sha256() {
  local expected="$1"
  local path="$2"
  if command -v sha256sum >/dev/null 2>&1; then
    printf '%s *%s\n' "$expected" "$path" | sha256sum -c - >/dev/null
  elif command -v shasum >/dev/null 2>&1; then
    printf '%s *%s\n' "$expected" "$path" | shasum -a 256 -c - >/dev/null
  else
    echo "ci_ensure_nextest.sh: neither sha256sum nor shasum is available" >&2
    return 1
  fi
}

verify_bin() {
  [ -f "$bin" ] && [ ! -L "$bin" ] && [ -x "$bin" ] && \
    check_sha256 "$bin_sha256" "$bin" 2>/dev/null
}

if ! verify_bin; then
  mkdir -p "$dir"
  tmp="$(mktemp -d "$dir/.install.XXXXXX")"
  trap 'rm -rf "$tmp"' EXIT
  curl -fsSL --retry 3 -o "$tmp/$archive_name" \
    "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-$version/cargo-nextest-$version-$asset"
  check_sha256 "$tar_sha256" "$tmp/$archive_name"
  case "$archive_name" in
    *.zip)
      # Git Bash on hosted Windows lacks unzip. Extract only the pinned executable.
      python3 -c 'import sys, zipfile
with zipfile.ZipFile(sys.argv[1]) as archive:
    archive.extract(sys.argv[2], sys.argv[3])' "$tmp/$archive_name" "$bin_name" "$tmp"
      ;;
    *)
      tar -xzf "$tmp/$archive_name" -C "$tmp" "$bin_name"
      ;;
  esac
  check_sha256 "$bin_sha256" "$tmp/$bin_name"
  chmod 0755 "$tmp/$bin_name"
  if [ -L "$bin" ]; then
    rm -f "$bin"
  elif [ -d "$bin" ]; then
    rm -rf "$bin"
  fi
  mv -f "$tmp/$bin_name" "$bin"
  if ! verify_bin; then
    echo "ci_ensure_nextest.sh: installed cargo-nextest failed verification" >&2
    exit 1
  fi
fi
printf '%s\n' "$dir"
