#!/bin/bash
# Shared `ios_lane` build lock for macOS CI runners. Sourced, never executed.
#
# Only one iOS build may run on the Mac at a time. Callers point at a shared lock directory
# (<root>/_ios_lane.lock) so concurrent iOS builds on the same host serialize cleanly:
#   * the lock is a symlink whose target is the holder's pid, created with `ln -s`
#     (atomic: the owner is written in the same syscall that takes the lock);
#   * a lock whose owner is gone, or that has been held longer than the wedged timeout, is
#     retired with `mv` (rename(2) consumes it, so exactly one waiter wins the retire);
#   * release removes the lock only if it still names our pid.
# The implementation lives in this repo so deploy_testflight.sh never sources code from outside
# its own checkout on the signing runner.
#
# The timings are overridable only so tests can run the stale and wedged paths in seconds.

: "${IOS_LANE_LOCK_POLL_SECONDS:=5}"
: "${IOS_LANE_LOCK_WEDGED_SECONDS:=3600}"
: "${IOS_LANE_LOCK_LOUD_SECONDS:=300}"

IOS_LANE_LOCK_PATH=""

# ios_lane_lock_retire <path> <expected-owner>: returns 0 only if THIS caller retired it.
ios_lane_lock_retire() {
    local path="$1" expected="$2" stale
    stale="$path.stale.$$"
    rm -rf "$stale" 2>/dev/null
    [ "$(readlink "$path" 2>/dev/null || true)" = "$expected" ] || return 1
    mv "$path" "$stale" 2>/dev/null || return 1
    rm -rf "$stale"
    return 0
}

# ios_lane_lock_acquire <lock-root> <owner-pid> <label>
# Blocks until the lock is held. Returns 0 once held (or once it took a wedged lock).
ios_lane_lock_acquire() {
    local root="$1" pid="$2" label="$3"
    local path owner seen_owner="" waited=0 next_loud="$IOS_LANE_LOCK_LOUD_SECONDS"

    # Re-entrant: an ancestor process already holds the lock.
    case ":${TSUMIHON_BUILD_LOCKS_HELD:-}:" in
        *":ios_lane:"*) return 0 ;;
    esac

    if [ -z "$pid" ]; then
        echo "ios_lane_lock_acquire: refusing to take ios_lane with an empty owner pid" >&2
        return 1
    fi

    mkdir -p "$root" || return 1
    root="$(cd "$root" && pwd)" || return 1
    path="$root/_ios_lane.lock"
    IOS_LANE_LOCK_PATH="$path"

    # A real directory here is a lock from before the lock was a symlink. `ln -s` would
    # create the link INSIDE it and report success, so retire it first.
    if [ -d "$path" ] && [ ! -L "$path" ]; then
        rm -rf "$path"
    fi

    while ! ln -s "$pid" "$path" 2>/dev/null; do
        owner="$(readlink "$path" 2>/dev/null || true)"

        if [ -z "$owner" ]; then
            # Gone between ln and readlink: retry at once. An empty target (never written
            # by either implementation) is cleared on the second look.
            if [ "$waited" -gt 0 ]; then
                ios_lane_lock_retire "$path" "" || true
                continue
            fi
            sleep "$IOS_LANE_LOCK_POLL_SECONDS"
            waited=$((waited + IOS_LANE_LOCK_POLL_SECONDS))
            continue
        fi

        if [ "$owner" != "$seen_owner" ]; then
            seen_owner="$owner"
            waited=0
            next_loud="$IOS_LANE_LOCK_LOUD_SECONDS"
        fi

        if ! kill -0 "$owner" 2>/dev/null; then
            if ios_lane_lock_retire "$path" "$owner"; then
                echo "==> $label reclaimed the ios_lane lock (owner pid $owner is gone)" >&2
            fi
            continue
        fi

        if [ "$waited" -ge "$IOS_LANE_LOCK_WEDGED_SECONDS" ]; then
            if ios_lane_lock_retire "$path" "$owner"; then
                echo "::warning::ios_lane lock looked wedged (pid $owner, ${waited}s); $label took it anyway" >&2
            fi
            continue
        fi

        if [ "$waited" -ge "$next_loud" ]; then
            echo "==> $label has been waiting ${waited}s for the ios_lane lock (held by pid $owner)" >&2
            next_loud=$((next_loud + IOS_LANE_LOCK_LOUD_SECONDS))
        fi

        sleep "$IOS_LANE_LOCK_POLL_SECONDS"
        waited=$((waited + IOS_LANE_LOCK_POLL_SECONDS))
    done

    TSUMIHON_BUILD_LOCKS_HELD="${TSUMIHON_BUILD_LOCKS_HELD:-}:ios_lane"
    export TSUMIHON_BUILD_LOCKS_HELD
    return 0
}

# ios_lane_lock_release <owner-pid>: removes the lock only if it still names <owner-pid>.
ios_lane_lock_release() {
    local pid="$1"
    [ -n "$IOS_LANE_LOCK_PATH" ] || return 0
    if [ "$(readlink "$IOS_LANE_LOCK_PATH" 2>/dev/null || true)" = "$pid" ]; then
        rm -f "$IOS_LANE_LOCK_PATH"
    fi
}
