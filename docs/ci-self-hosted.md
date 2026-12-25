# Self-Hosted CI & Runner Sandbox

This document covers Suzaku's CI runner topology, Linux bubblewrap/`pasta` isolation sandbox, cache retention, and release runner notes. For day-to-day local checks and pull request guidelines, see [`CONTRIBUTING.md`](../CONTRIBUTING.md).

## Workflow Overview

- **Pull requests, `main` pushes, and release gates (`.github/workflows/ci.yml`):**
  - Runs `cargo fmt --check`, Clippy (Linux `x86_64`, plus Windows `x86_64-pc-windows-msvc` via `cargo-xwin`), workspace tests (`cargo nextest` + doctests), mobile Biome lint + TypeScript typecheck + Node tests, Android Kotlin unit tests + debug APK assembly, website tests, plugin registry validation/tests, browser extension tests, extension publisher tests, and `actionlint` + `shellcheck`.
  - On `pull_request`, [`scripts/ci_rust_scope.py`](../scripts/ci_rust_scope.py) narrows Rust Clippy and tests to changed crates plus their transitive reverse workspace dependents, falling back safely to `--workspace` on workspace-wide edits.
  - Same-repo pull requests, `main` pushes, and release `workflow_call` gates run on self-hosted Linux (`linux-ci`) and macOS (`macos-ci`) runners.
  - **Public fork pull requests** route to ephemeral GitHub-hosted runners (`ubuntu-latest` and `macos-latest`) in `ci-fork-linux` and `rust-macos-fork` rather than self-hosted runners.
- **Release packaging (`.github/workflows/release.yml`):**
  - Runs only on version tag pushes (`v*`) or manual `workflow_dispatch`, gated on `ci.yml` passing first.
  - Builds Linux `x86_64` and cross-compiles Windows `x86_64` via `cargo-xwin` on `linux-ci`, and builds macOS `aarch64` (`.dmg` + `.tar.gz`) and sideloadable iOS `.ipa` on `macos-ci`.
  - Release packaging does not run on ordinary pushes or pull requests.

## Linux CI Sandbox (`scripts/ci_sandbox.sh`)

On Linux, [`scripts/ci_sandbox.sh`](../scripts/ci_sandbox.sh) requires `bubblewrap` (`bwrap`) and `pasta` (`passt`) for repository checks, including pinned `actionlint` and `shellcheck` runs:

- Starts with an empty `$HOME` and an explicit environment variable allowlist.
- Mounts Rust and Android toolchains through disposable copy-on-write overlays.
- Binds Node, Bun, `cargo-nextest` tools (`~/.cache/phoenix-ci/tools`), and Git metadata read-only; lint lanes mount only the `uvx` and `uv` executables read-only.
- Uses private `/run`, `/tmp`, `/var/tmp`, `/var/crash`, and PID namespaces.
- Every build, test, lint, and typecheck step executes in a private loopback-only network namespace with Cargo, `uv`, and Gradle running offline.
- Only dependency fetch steps pass `--net`, which executes inside a `pasta` user-mode network namespace with host loopback, gateway-to-host mapping, Tailscale (`100.64.0.0/10`), RFC1918 (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`), and link-local (`169.254.0.0/16`) ranges blackholed, using public DNS only.

## Cache Trust Split & Maintenance

- Trusted caches are used only for `refs/heads/main` and `v*` tags whose commit is already an ancestor of `origin/main` (on both Linux and macOS); all other refs use disposable PR caches.
- Linux keeps separate roots under `~/.cache/` for PRs (`phoenix-ci-linux-pr`, auto-reset after 7 days or on corruption) and trusted runs (`phoenix-ci-linux-trusted`).
- Each Linux cache root enforces a **20 GiB retention budget** trimmed off the CI critical path by [`.github/workflows/ci-cache-maintenance.yml`](../.github/workflows/ci-cache-maintenance.yml) (which also supports manual `workflow_dispatch` cache resets).
- To verify sandbox isolation and cache retention locally on a Linux host with `bwrap` and `pasta`:

```bash
python3 -B -m unittest scripts/test_ci_sandbox.py
```

## Mobile Lint Notes

- Mobile linting uses [Biome](https://biomejs.dev/) (`mobile/biome.json`): `bun run lint` fails on errors only, while warnings and style hints are advisory.
- Accessibility rules are disabled because they target web DOM/ARIA rather than NitroUI native views, and `useExhaustiveDependencies` is disabled pending hook audits.
- `bun run typecheck` checks `.ts`/`.tsx` files in `mobile/src/` and `mobile/scripts/`; `.mjs` tests and scripts are executed directly with `node --test`.
