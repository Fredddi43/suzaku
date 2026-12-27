# Continuous integration

Suzaku runs on standard GitHub-hosted virtual machines. Each job starts on a fresh machine. Pull requests from forks and from the main repository use the same checks, with a read-only token and no store credentials.

## What runs

[CI](../.github/workflows/ci.yml) runs the full suite on pushes to `main`, manual dispatches and release builds. On pull requests, [the scope selector](../scripts/ci_scope.py) reads the merge diff and [the Rust dependency graph](../scripts/ci_rust_scope.py) to include affected crates and their dependents. An unavailable diff runs every check. A failure to read Cargo metadata runs the entire Rust workspace.

| Job | GitHub runner | Checks |
| --- | --- | --- |
| Rust | Ubuntu, macOS and Windows | Native Clippy on all three platforms, formatting on Linux, nextest and doctests on Linux, macOS and Windows |
| Mobile | Ubuntu | Frozen Bun install, Biome, TypeScript and Node tests |
| Android | Ubuntu | JDK 17, project SDK and NDK, unit tests and arm64 debug APK |
| Website, registry and extensions | Ubuntu | Registry validation and Node tests for the site, clipper and packaging |
| Workflow, shell and release checks | Ubuntu | Actionlint, ShellCheck and Python tests |

The Rust toolchain is pinned in [rust-toolchain.toml](../rust-toolchain.toml). Only pushes to `main` save the Rust CI cache. Release builds use a clean target directory. No runner-side maintenance task is needed.

[Plugin Registry](../.github/workflows/plugin-registry.yml) validates submissions offline. Its refresh job can write catalog changes only on scheduled and manual runs on `main`. GitHub Pages, CodeQL and coverage also run on GitHub-hosted Ubuntu.

## Releases

[Release](../.github/workflows/release.yml) checks the tag against the versions in source and verifies that the tagged commit belongs to `main`. It builds native Linux, Windows and Apple Silicon binaries, a macOS disk image, a sideloadable iOS archive, an Android APK and browser extension archives. The Android signing job receives an unsigned APK separately from Gradle. Manual runs never publish. Only `verify-macos` on `main` uses production credentials to sign and notarize the Mac app and disk image.

Linux release builds use standard x64 and ARM64 runners with a pinned Ubuntu 22.04 container for glibc 2.35 compatibility. Each produces an AppImage, Debian package, complete archive and CLI archive. The repository job packages both Debian payloads as Flatpaks and signs the Flatpak and APT repositories with the tag-only `linux-packages` environment key. Manual runs use a disposable key. Pages checks the release digest, repository identity, APT signature and both Debian packages before publishing the feeds. [Linux installation instructions](guides/getting-started.md#linux)

The Windows job installs and uninstalls the Chocolatey package and compares its embedded MSI with the verified installer. Release assembly uses `msiinfo` from `msitools` to read the final MSI product code and generates `suzaku-winget.zip` and `suzaku.json`. The manifests pin versioned URLs and SHA-256 digests for the MSI and portable ZIP.

After publication, a clean Windows runner tests WinGet for both installation scopes and verifies Scoop's Start menu shortcut, command shims and uninstall. When the checkout contains an older bucket entry, the runner also installs that version and upgrades it with `scoop update suzaku`. A separate job updates only `bucket/suzaku.json` on `main` after checking the published digest and version.

The manual `verify-managers` target tests the public Scoop bucket and direct manifest URL against the latest release. It checks that Scoop saves the URL for updates and leaves the public bucket untouched. The WinGet ZIP contains the three YAML files for a separate community catalog submission.

On macOS, the workflow generates a Homebrew cask from the disk image checksum and tests a local tap. After publication, a separate job verifies the public asset digest and writes only `Casks/suzaku.rb` to `main`. The tap uses the same repository as the source.

A successful tag release publishes the files and their checksums before [submitting to the five stores](release/APP_STORE_SUBMISSION.md#7-automated-tag-release-5-store-pipeline-githubworkflowsreleaseyml). Apple signing uses a temporary keychain on GitHub-hosted macOS. See [signing and release services](release/open-source-services.md) for optional desktop signing.
