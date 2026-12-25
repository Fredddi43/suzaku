---
title: "CI under 2 minutes: what was slow and what fixed it"
author: Friedemann
date: 2026-12-21
branch: ci/under-2-min
cost: { minutes: 23, tokens: 56405 }
touches:
  - ".github/workflows/ci.yml"
  - scripts/ci_ensure_nextest.sh
  - ".config/nextest.toml"
---

- macos-ci-host: actions/checkout was the cost, not cargo. Its `git submodule` calls (the repo has none) took ~100 s each under the launchd runner, which added up to ~11.5 min plus a 5 min post step. Plain `git fetch --depth=2 origin $GITHUB_SHA` in the persistent workspace clone takes 1-2 s. Homebrew git on macos-ci-host was not needed, and `brew install git` hung there for 40 min.
- dev-linux-host could not be made fast. Under agent load it is IO-bound: IO pressure ~74%, swap full, user.slice using only ~9.6 of 16 cores. app-t3code.slice already has cpu.weight 10, so CPU weights do not help. Linux CI moved to linux-ci-host.
- linux-ci-host's /tmp is tmpfs. There, like on APFS, removing a dir entry changes the directory's size. That breaks `a_watcher_batch_at_zero_budget_does_not_make_the_next_forced_pass_relist`, so the Linux test lane sets TMPDIR to disk.
- nextest: many tests sleep or wait on locks. On macos-ci-host, 32 threads ran the suite in 30 s against 47 s with the default (10 threads); 64 threads gave no further gain. On linux-ci-host (32 cores, 64 threads) 3101 tests run in ~9 s. nextest skips doctests, so `cargo test --doc` still runs after it.
- Scope: a pull_request run checks out the merge commit, so diff `HEAD^1 HEAD`. A `--depth=1` fetch makes `BASE...HEAD` fail silently into a full-workspace fallback.
- Target dirs are per runner and per lane (`~/.cache/phoenix-ci/runners/<runner>/target-*`). Clippy and test in one shared target serialise on the cargo lock.
