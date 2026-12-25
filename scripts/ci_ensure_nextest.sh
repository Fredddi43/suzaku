#!/usr/bin/env bash
# Print the directory holding a pinned, checksummed cargo-nextest, installing it first if this
# host does not have a verified copy yet. CI runs `PATH="$(scripts/ci_ensure_nextest.sh):$PATH"`.
#
# Trusted runs (`CI_TRUST=trusted`) store the binary in ~/.cache/phoenix-ci/tools/nextest-<version>/;
# PR runs (`CI_TRUST=pr`, or unset under GitHub Actions) use
# ~/.cache/phoenix-ci-pr/tools/nextest-<version>/ so a PR job running on the macOS host cannot
# poison the trusted binary. Every invocation verifies the cached binary's SHA-256 (not just `-x`),
# unpacking into a private temp dir and moving into place with one rename on any miss or mismatch.
set -euo pipefail

version=0.9.154
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64)
    asset=x86_64-unknown-linux-gnu.tar.gz
    tar_sha256=4168dffaa1d41dd9490c7027e4f59fe654d0a139cebcc96bf418d42c7c4b0e31
    bin_sha256=d1c67f6626b63822641e12cfd97a9b201ee2ae977c07c578f22ba3fb3585adbd
    ;;
  Darwin-*)
    asset=universal-apple-darwin.tar.gz
    tar_sha256=0418664e66de28e13d9e2cf8c3e0db947b2f59c6d5133c593538aef4e23f4ca8
    bin_sha256=6a5a08c2b5259f4d6cc765a8f3169d429a88501df89b2091efc34194f4d88f9c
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
bin="$dir/cargo-nextest"

for ancestor in "$HOME/.cache" "$(dirname "$tools_root")" "$tools_root" "$dir"; do
  if [ -L "$ancestor" ]; then
    echo "ci_ensure_nextest.sh: refusing symlinked cache path: $ancestor" >&2
    exit 1
  fi
done

verify_bin() {
  [ -f "$bin" ] && [ ! -L "$bin" ] && [ -x "$bin" ] && \
    printf '%s  %s\n' "$bin_sha256" "$bin" | shasum -a 256 -c - >/dev/null 2>&1
}

if ! verify_bin; then
  mkdir -p "$dir"
  tmp="$(mktemp -d "$dir/.install.XXXXXX")"
  trap 'rm -rf "$tmp"' EXIT
  curl -fsSL --retry 3 -o "$tmp/nextest.tar.gz" \
    "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-$version/cargo-nextest-$version-$asset"
  printf '%s  %s\n' "$tar_sha256" "$tmp/nextest.tar.gz" | shasum -a 256 -c - >/dev/null
  tar -xzf "$tmp/nextest.tar.gz" -C "$tmp" cargo-nextest
  printf '%s  %s\n' "$bin_sha256" "$tmp/cargo-nextest" | shasum -a 256 -c - >/dev/null
  chmod 0755 "$tmp/cargo-nextest"
  if [ -L "$bin" ]; then
    rm -f "$bin"
  elif [ -d "$bin" ]; then
    rm -rf "$bin"
  fi
  mv -f "$tmp/cargo-nextest" "$bin"
  if ! verify_bin; then
    echo "ci_ensure_nextest.sh: installed cargo-nextest failed verification" >&2
    exit 1
  fi
fi
printf '%s\n' "$dir"
