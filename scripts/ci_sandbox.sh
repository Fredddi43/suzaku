#!/bin/bash
# ci_sandbox.sh [--net] [--] <command...>
# ci_sandbox.sh --check-cache      (start of every Linux job: seconds)
# ci_sandbox.sh --maintain-cache   (scheduled: .github/workflows/ci-cache-maintenance.yml)
# ci_sandbox.sh --reset-cache      (manual reset: workflow_dispatch in ci-cache-maintenance.yml)
#
# Without --net the command gets its own network namespace with only loopback.
# --net runs inside a pasta (passt) user-mode network namespace with host loopback,
# gateway-to-host mapping, Tailscale (100.64.0.0/10), RFC1918 (10/8, 172.16/12,
# 192.168/16), and link-local (169.254/16) blackholed, using public DNS only.
# Only fetch steps pass --net: `cargo fetch`, `bun install --ignore-scripts`,
# the Gradle dependency prefetch, and the uvx warm-up. Every build, test, and
# lint step runs offline without --net.
#
# Runs repository code on the self-hosted Linux CI runner without the
# runner's home directory in view. .github/workflows/ci.yml wraps every step that
# executes code from the checkout in this wrapper.
#
# ── What the command sees ────────────────────────────────────────────────────
#
#   /              read-only.
#   $HOME          an empty tmpfs (allowlist only).
#   toolchains     ~/.rustup, ~/.cargo/bin and ~/dev/android-sdk: copy-on-write
#                  overlays (writes discarded).
#   tool caches    ~/dev/node, ~/dev/npm-global, ~/.bun/bin, and
#                  ~/.cache/phoenix-ci[-pr]/tools (cargo-nextest): read-only binds.
#                  For lint only, uvx and uv are bound read-only in /run/ci-tools.
#   caches         CI_SANDBOX_CACHE selects one of two disposable Linux roots
#                  under ~/.cache (phoenix-ci-linux-pr or phoenix-ci-linux-trusted).
#                  PR caches auto-reset after 7 days (or when corrupted / oversized).
#   workspace      $GITHUB_WORKSPACE (or $PWD) read-write, EXCEPT its git dir
#                  and git common dir, which are read-only.
#   /tmp           $RUNNER_TEMP/ci-sandbox-tmp (disk-backed) under Actions, else
#                  a private tmpfs.
#   /var/tmp       private tmpfs (host /var/tmp hidden).
#   /var/crash     private tmpfs (host apport crash reports hidden).
#   /var/snap/hwctl private tmpfs (host varlink socket hidden).
#   /dev, /run     private.
#   /proc          new PID namespace.
#   network        none by default (CARGO_NET_OFFLINE=true, UV_OFFLINE=1).
#                  With --net, pasta user-mode NAT with host loopback, tailnet,
#                  link-local, and RFC1918 blocked.
#
# Fails closed: without bubblewrap (or without pasta when --net is requested)
# it refuses to run the command.

set -euo pipefail

die() { echo "::error::ci_sandbox: $*" >&2; exit 2; }

NET=none
[ "${1:-}" = "--net" ] && { NET=pasta; shift; }
[ "${1:-}" = "--" ] && shift
[ $# -ge 1 ] || die "usage: ci_sandbox.sh [--net] [--] <command...>"

[ "$(uname -s)" = "Linux" ] || die "Linux only (bubblewrap)."
command -v bwrap >/dev/null 2>&1 || die "bubblewrap (bwrap) is not installed — refusing to run CI code unsandboxed. Install it: sudo apt-get install -y bubblewrap"

HOME_DIR="$(cd "${HOME:?}" && pwd -P)"
UID_NUM="$(id -u)"
WORKSPACE="$(cd "${GITHUB_WORKSPACE:-$PWD}" && pwd -P)"
CI_CACHE="${CI_SANDBOX_CACHE:?select a Linux CI cache root}"

case "$CI_CACHE" in
  "$HOME_DIR/.cache/phoenix-ci-linux-pr"|"$HOME_DIR/.cache/phoenix-ci-linux-trusted") ;;
  *) die "refusing unexpected CI cache root: $CI_CACHE" ;;
esac
case "$WORKSPACE" in
  /|"$HOME_DIR"|"$CI_CACHE"|"$CI_CACHE"/*) die "refusing to expose $WORKSPACE as the workspace" ;;
esac
case "$CI_CACHE" in
  "$WORKSPACE"/*) die "refusing a cache inside the workspace" ;;
esac
[ ! -L "$HOME_DIR/.cache" ] && [ ! -L "$CI_CACHE" ] || die "refusing symlinked CI cache path"
mkdir -p "$CI_CACHE"
if mountpoint -q "$CI_CACHE"; then
  die "refusing a mounted cache root"
else
  [ "$?" -eq 32 ] || die "cannot check cache mount"
fi

# Keep the directory inode (and lock) across resets.
exec 8<"$CI_CACHE"

cache_dirs=(
  cargo-home
  gradle
  bun-cache
  xdg-cache
  target-clippy
  target-test
  target-windows
  tmp
  xdg-cache/cargo-xwin
  xdg-cache/cargo-xwin/xwin
)

if [ "$1" = "--check-cache" ] || [ "$1" = "--maintain-cache" ] || [ "$1" = "--reset-cache" ]; then
  mode=check
  [ "$1" = "--maintain-cache" ] && mode=full
  [ "$1" = "--reset-cache" ] && mode=reset

  flock -x -n -E 75 8 || {
    [ "$?" -eq 75 ] || die "cannot lock CI cache"
    echo "CI cache in use, deferring maintenance: $CI_CACHE"
    exit 0
  }

  budget=$((20 * 1024 * 1024 * 1024))
  pr_max_age=$((7 * 24 * 60 * 60))
  is_pr=0
  [ "$CI_CACHE" = "$HOME_DIR/.cache/phoenix-ci-linux-pr" ] && is_pr=1

  echo "Checking ($mode) $CI_CACHE"
  bwrap --die-with-parent --unshare-pid --unshare-ipc --unshare-net --clearenv \
    --ro-bind / / --dev /dev --proc /proc --tmpfs /tmp --tmpfs /run --tmpfs "$HOME_DIR" \
    --bind-fd 8 /tmp/cache --chdir /tmp -- /bin/sh -ec '
      awk '\''$5 ~ /^\/tmp\/cache\// { exit 1 }'\'' /proc/self/mountinfo ||
        { echo "Unexpected mount below CI cache" >&2; exit 1; }
      mode=$1
      budget=$2
      pr_max_age=$3
      is_pr=$4
      shift 4
      reset=""
      now=$(date +%s)

      if [ "$mode" = reset ]; then
        echo "Explicit reset requested for CI cache"
        reset=1
      fi

      for sub in "$@"; do
        if [ -L "/tmp/cache/$sub" ] || { [ -e "/tmp/cache/$sub" ] && [ ! -d "/tmp/cache/$sub" ]; }; then
          echo "CI cache dir $sub is not a directory"
          reset=1
        fi
      done

      if [ "$is_pr" = 1 ] && [ -z "$reset" ]; then
        stamp="/tmp/cache/.created-at"
        if [ -L "$stamp" ] || { [ -e "$stamp" ] && [ ! -f "$stamp" ]; }; then
          echo "PR cache timestamp is not a regular file"
          reset=1
        elif [ -f "$stamp" ]; then
          created=$(cat "$stamp" 2>/dev/null || true)
          case "$created" in
            ""|*[!0-9]*)
              echo "PR cache timestamp is corrupt; resetting"
              reset=1
              ;;
            *)
              age=$((now - created))
              if [ "$age" -gt "$pr_max_age" ]; then
                echo "PR CI cache age ${age}s exceeds limit ${pr_max_age}s; auto-resetting"
                reset=1
              fi
              ;;
          esac
        else
          printf "%s\n" "$now" > "$stamp"
        fi
      fi

      if [ "$mode" = full ] && [ -z "$reset" ]; then
        chmod -R u+rwX /tmp/cache
        usage=$(du -sx -B1 /tmp/cache)
        bytes=${usage%%[[:space:]]*}
        echo "CI cache uses $bytes bytes (retention limit $budget)"
        [ "$bytes" -gt "$budget" ] && reset=1
      fi

      if [ -n "$reset" ]; then
        echo "Resetting disposable Linux CI cache"
        chmod -R u+rwX /tmp/cache
        find -P /tmp/cache -xdev -mindepth 1 -delete
        if [ "$is_pr" = 1 ]; then
          printf "%s\n" "$now" > /tmp/cache/.created-at
        fi
      fi
    ' _ "$mode" "$budget" "$pr_max_age" "$is_pr" "${cache_dirs[@]}"
  exit 0
fi

flock -s -w 600 8 || die "timed out waiting for cache maintenance"
for sub in "${cache_dirs[@]}"; do
  case "$sub" in xdg-cache/*) continue ;; esac
  if [ -L "$CI_CACHE/$sub" ] || { [ -e "$CI_CACHE/$sub" ] && [ ! -d "$CI_CACHE/$sub" ]; }; then
    die "cache dir $CI_CACHE/$sub is not a directory (planted by an earlier run?); the next job's --check-cache resets the root"
  fi
  mkdir -p "$CI_CACHE/$sub"
done

# Seed the CI-owned cargo-xwin cache with the host's MSVC CRT/SDK once inside an isolated bwrap.
XWIN_HOST="$HOME_DIR/.cache/cargo-xwin/xwin"
if [ -d "$XWIN_HOST" ] && [ ! -L "$XWIN_HOST" ]; then
  bwrap --die-with-parent --unshare-pid --unshare-ipc --unshare-net --clearenv 8<&- \
    --ro-bind / / --dev /dev --proc /proc --tmpfs /tmp --tmpfs /run --tmpfs "$HOME_DIR" \
    --ro-bind "$XWIN_HOST" /tmp/xwin-host \
    --bind "$CI_CACHE" "$CI_CACHE" \
    -- /bin/sh -c '
      set -eu
      dir="$1/xdg-cache/cargo-xwin"
      dst="$dir/xwin"
      if [ -e "$dst" ] || [ -L "$dst" ]; then exit 0; fi
      mkdir -p "$dir"
      exec 9<>"$dir/xwin-seed.lock"
      flock -w 600 9 || { echo "::error::ci_sandbox: timed out waiting for the xwin seed lock" >&2; exit 1; }
      if [ -e "$dst" ] || [ -L "$dst" ]; then exit 0; fi
      rm -rf "$dir"/.seed.*
      seed="$(mktemp -d "$dir/.seed.XXXXXX")"
      trap '\''rm -rf "$seed"'\'' EXIT
      cp -a --reflink=auto /tmp/xwin-host/. "$seed/"
      mv -T "$seed" "$dst"
      trap - EXIT
    ' _ "$CI_CACHE"
fi

args=(
  --die-with-parent
  --new-session
  --clearenv
  --unshare-pid
  --unshare-ipc
  --ro-bind / /
  --dev /dev
  --proc /proc
  --tmpfs /run
  --dir "/run/user/$UID_NUM"
  --chmod 0700 "/run/user/$UID_NUM"
  --tmpfs "$HOME_DIR"
)

if [ -n "${RUNNER_TEMP:-}" ] && [ -d "$RUNNER_TEMP" ]; then
  SANDBOX_TMP="$RUNNER_TEMP/ci-sandbox-tmp"
  mkdir -p "$SANDBOX_TMP"
  args+=(--bind "$SANDBOX_TMP" /tmp)
else
  args+=(--tmpfs /tmp)
fi

resolv_file=""
cleanup_resolv() {
  if [ -n "$resolv_file" ]; then
    rm -f "$resolv_file"
  fi
}
trap cleanup_resolv EXIT

if [ "$NET" = none ]; then
  args+=(--unshare-net --setenv CARGO_NET_OFFLINE true --setenv UV_OFFLINE 1)
else
  command -v pasta >/dev/null 2>&1 || die "pasta (passt) is not installed — refusing to share host network. Install it: sudo apt-get install -y passt"
  resolv_file="$(mktemp "${RUNNER_TEMP:-/tmp}/ci-sandbox-resolv.XXXXXX")"
  printf 'nameserver 1.1.1.1\nnameserver 8.8.8.8\n' > "$resolv_file"
  resolv_target="$(readlink -m /etc/resolv.conf)"
  resolv_parent="$(dirname "$resolv_target")"
  case "$resolv_parent" in
    /run/*)
      args+=(--dir "$resolv_parent")
      ;;
  esac
  args+=(--ro-bind "$resolv_file" "$resolv_target")
fi

# Hide host world-writable / sensitive paths outside /run, /tmp, and $HOME.
[ -d /var/snap/hwctl ] && args+=(--tmpfs /var/snap/hwctl)
[ -d /var/crash ] && args+=(--tmpfs /var/crash)
[ -d /var/tmp ] && args+=(--tmpfs /var/tmp)

# Toolchains and SDKs: copy-on-write, writes discarded.
for d in "$HOME_DIR/.rustup" "$HOME_DIR/.cargo/bin" "$HOME_DIR/dev/android-sdk"; do
  [ -d "$d" ] && args+=(--overlay-src "$d" --tmp-overlay "$d")
done

# Read-only tool caches (node, npm-global, bun, trusted & PR nextest tools).
for d in "$HOME_DIR/dev/node" "$HOME_DIR/dev/npm-global" "$HOME_DIR/.bun/bin" \
         "$HOME_DIR/.cache/phoenix-ci/tools" "$HOME_DIR/.cache/phoenix-ci-pr/tools"; do
  [ -d "$d" ] && args+=(--ro-bind "$d" "$d")
done

# uvx launches the adjacent uv binary. Never map ~/.local/bin.
if [ "$1" = uvx ]; then
  for tool in uv uvx; do
    binary="$HOME_DIR/.local/bin/$tool"
    [ -f "$binary" ] && [ -x "$binary" ] && [ ! -L "$binary" ] || die "missing or unsafe $tool"
    args+=(--ro-bind "$binary" "/run/ci-tools/$tool")
  done
  shift
  set -- /run/ci-tools/uvx "$@"
fi

# CI-only persistent caches, then the workspace.
args+=(--bind "$CI_CACHE" "$CI_CACHE")
args+=(--bind "$WORKSPACE" "$WORKSPACE")

# Keep git metadata read-only so sandboxed code cannot plant hooks or fsmonitor.
for d in "$(git -C "$WORKSPACE" rev-parse --path-format=absolute --git-common-dir 2>/dev/null || true)" \
         "$(git -C "$WORKSPACE" rev-parse --absolute-git-dir 2>/dev/null || true)"; do
  [ -n "$d" ] && [ -d "$d" ] && args+=(--ro-bind "$d" "$d")
done

build_path="$HOME_DIR/.cargo/bin:$HOME_DIR/dev/node/bin:$HOME_DIR/dev/npm-global/bin:$HOME_DIR/.bun/bin:/usr/local/bin:/usr/bin:/bin"
if [ -n "${CI_NEXTEST_DIR:-}" ]; then
  case "$CI_NEXTEST_DIR" in
    "$HOME_DIR/.cache/phoenix-ci/tools"/*|"$HOME_DIR/.cache/phoenix-ci-pr/tools"/*)
      build_path="$CI_NEXTEST_DIR:$build_path"
      ;;
  esac
fi
if [ "${CARGO_TARGET_DIR:-}" = "$CI_CACHE/target-windows" ]; then
  build_path="/usr/lib/llvm-21/bin:$build_path"
fi

sandbox_tmpdir="/tmp"
if [ -n "${TMPDIR:-}" ]; then
  case "$TMPDIR" in
    "$CI_CACHE"|"$CI_CACHE"/*) sandbox_tmpdir="$TMPDIR" ;;
  esac
fi

args+=(
  --setenv HOME "$HOME_DIR"
  --setenv PATH "$build_path"
  --setenv UV_CACHE_DIR "$CI_CACHE/xdg-cache/uv"
  --setenv XDG_RUNTIME_DIR "/run/user/$UID_NUM"
  --setenv CARGO_HOME "$CI_CACHE/cargo-home"
  --setenv RUSTUP_HOME "$HOME_DIR/.rustup"
  --setenv GRADLE_USER_HOME "$CI_CACHE/gradle"
  --setenv BUN_INSTALL_CACHE_DIR "$CI_CACHE/bun-cache"
  --setenv XDG_CACHE_HOME "$CI_CACHE/xdg-cache"
  --setenv TMPDIR "$sandbox_tmpdir"
  --chdir "$(pwd -P)"
)

for name in USER LANG LC_ALL CI CI_REQUIRE_SANDBOX GITHUB_ACTIONS GITHUB_WORKSPACE JAVA_HOME ANDROID_HOME ANDROID_SDK_ROOT \
            CARGO_TARGET_DIR CARGO_TERM_COLOR CARGO_INCREMENTAL CARGO_PROFILE_DEV_DEBUG \
            CARGO_PROFILE_TEST_DEBUG CARGO_NET_RETRY; do
  if [ -n "${!name:-}" ]; then
    args+=(--setenv "$name" "${!name}")
  fi
done

# Do not exec: the shell must keep its shared lock and clean up resolv_file until exit.
if [ "$NET" = none ]; then
  bwrap "${args[@]}" -- "$@" 8<&-
else
  pasta --config-net --no-map-gw --map-host-loopback none \
    -t none -u none -T none -U none -4 \
    -a 198.18.0.2 -n 24 -g 198.18.0.1 \
    -- /bin/sh -ec '
      for cidr in 10.0.0.0/8 172.16.0.0/12 192.168.0.0/16 100.64.0.0/10 169.254.0.0/16; do
        ip route add blackhole "$cidr"
      done
      exec "$@"
    ' _ bwrap "${args[@]}" -- "$@" 8<&-
fi
