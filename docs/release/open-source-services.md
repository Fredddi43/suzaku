# Open-Source Release Services Setup Guide

This guide documents the free open-source services configured (or planned) for **Suzaku** (`Fredddi43/suzaku`, licensed under `AGPL-3.0-only`).

> **Note:** Items marked **Planned** describe service onboarding and optional release hooks that are not yet wired into `.github/workflows/release.yml` or application source code until credentials/accounts are approved.

---

## Desktop update signing

The desktop release workflow sets `SUZAKU_OFFICIAL_DESKTOP_BUILD=1`. Direct downloads check for updates by default. Source, Debian and Flatpak builds offer manual checks and leave installation to the user or package manager.

For a release tag, a separate job verifies the assembled checksums and signs a manifest covering the app ID, stable version and the names, sizes and SHA-256 digests of eight desktop packages. These are the Windows MSI and ZIP, macOS DMG and archive, and Linux AppImage and desktop archive for each of x64 and ARM64. Publication requires a valid signing key. The signed envelope `suzaku-update.json` is itself listed in `SHA256SUMS.txt`. Desktop clients use GitHub's latest stable release and validate the envelope before selecting a package.

- The GitHub environment `desktop-updates` is restricted to `v*` tags. Its only secret is `DESKTOP_UPDATE_PRIVATE_KEY`, a PEM-encoded Ed25519 private key. The signing job compares the matching public key with [the pinned public key](../../scripts/desktop-update-public.key). Only the signing step receives the secret. Dry runs never use it.
- Keep the same key for future releases. To rotate it, first ship clients that trust the new public key using a release signed with the existing key. Losing the old key requires older clients to reinstall manually.
- Update signing is independent of Windows Authenticode and Apple notarization. A platform signature cannot replace the update signature.

To test a published desktop release, download the eight desktop packages and `suzaku-update.json` into an empty folder. Set `SUZAKU_RELEASE_FIXTURE` to that folder's absolute path and run `cargo test --locked -p phoenix-desktop --bin suzaku signed_release_updates_a_disposable_portable_installation -- --ignored`. The test verifies the signed package list and every file, then updates a temporary portable installation for the current platform.

Also exercise a normal **Quit** with an older build in a disposable installation and library. After Settings reports the verified update is ready, check that the installed files stay unchanged until Quit. Then compare the new executables or AppImage with the release and reopen the library. Rune normally terminates inside `App::run`, so the final quit hook must install the update. Closing to the tray should leave it staged.

### Linux package repositories

The `linux-packages` environment restricts `LINUX_REPOSITORY_SIGNING_KEY` to release tags. Its OpenPGP public key must match [the repository key](../../scripts/linux/repository-key.asc). The release job signs the APT index, Flatpak commits and Flatpak summary. It checks both architectures and packages the repositories in `suzaku-linux-repositories.tar.gz`. Pages verifies the archive digest, the APT signature, the keys in both installation descriptors and the two Debian package digests before deployment. Manual builds use a disposable key. Keep those builds out of the public feed.

### Homebrew and Chocolatey

The [installation guide](../guides/getting-started.md#homebrew) uses the main repository as a Homebrew tap. The macOS release job tests the generated cask against the same disk image it uploads. After publication, a separate job checks the latest release version and DMG digest before updating `Casks/suzaku.rb` on `main`. This uses the repository's own workflow token.

The release also dispatches GitHub Pages on `main`. The read-only build checks the published assets, renders the public installer links and updates the versioned DMG, IPA, APK and Chocolatey links in a copy of the README. A separate job commits only that file if the release is still the latest and the original README is unchanged. If a concurrent README edit prevents the update, run GitHub Pages from `main` with the latest public tag as `release_tag`.

The Windows release job installs and removes the Chocolatey package on a fresh runner. The package embeds the verified MSI and checks its SHA-256 before installation. Download the `.nupkg` from the GitHub release and use it as a local package source.

## 1. SignPath Foundation for Windows

Suzaku ships an x64 MSI and a portable ZIP. Both packages are unsigned pending approval. The public [code signing policy](code-signing-policy.md) describes what the project will sign, who can approve requests and how to verify each download.

### Apply for free signing

1. Review the [Foundation conditions](https://signpath.org/terms) and the repository's [AGPL-3.0-only license](../../LICENSE). The project must have a public release of the package formats it wants to sign.
2. Use the [SignPath Foundation application](https://signpath.org/apply). Link to the published MSI, ZIP, source repository, project website and code signing policy. Disclose the optional paid iOS App Store distribution.
3. Use multi-factor authentication on GitHub and SignPath for all team members. Update the policy when approved.

### Configure the project after approval

1. Add GitHub.com as a trusted build system and link `Fredddi43/suzaku`.
2. Set [signpath.xml](../../scripts/windows/signpath.xml) as the default artifact configuration. One GitHub artifact contains the MSI and portable ZIP. SignPath signs the three nested executables in each package and the outer MSI. The required `version` parameter matches the Windows file version, such as `0.1.0.0`.
3. Create a signing policy using the Foundation certificate with manual maintainer approval. Grant a CI user the Submitter role and generate an API token for it.
4. Create a GitHub environment named `windows-signing` restricted to `v*` tags and store `SIGNPATH_API_TOKEN` as an environment secret there. Set the three repository Actions variables `SIGNPATH_ORGANIZATION_ID`, `SIGNPATH_PROJECT_SLUG` and `SIGNPATH_SIGNING_POLICY_SLUG`. Dry runs use `package-rehearsal` and never receive `SIGNPATH_API_TOKEN`.

> **One-time migration:** Before tagging a release, create both `v*`-restricted environments (`windows-signing` and `android-signing`), copy `SIGNPATH_API_TOKEN` into `windows-signing` and the four `ANDROID_KEYSTORE_*` secrets into `android-signing`, and then delete the old repository-level secrets. Deleting repository-level secrets before populating the environments causes `sign-windows` to fail with a partial-configuration error (when `SIGNPATH_*` variables exist) and causes `sign-android` to fall back to an unsigned APK; leaving them in place defeats environment isolation.

### Release behavior

Only pushed release tags can send packages to SignPath. With no configuration, the workflow clearly labels both Windows packages as unsigned. A partial configuration blocks publication. With all four settings in place, the job waits up to 75 minutes for approval. Manual dry runs always use unsigned packages.

A separate GitHub-hosted Windows machine checks both packages before publication. It verifies all three executable names and versions, exercises installation and upgrade in both scopes, checks the Start menu shortcut and verifies that uninstall preserves unrelated files. For signed releases it also checks Windows trust and the publisher of the MSI and each executable. The release workflow computes checksums after these checks pass.

---

## 2. Sentry Open Source Plan (Rust + iOS + Android Crash Reporting) — *Desktop and daemon ready, mobile planned*

[Sentry for Open Source](https://sentry.io/for/open-source/) offers free error/crash monitoring for qualifying public open-source projects.

### 2.1 Application Steps

1. Create a Sentry organization and apply at <https://sentry.io/for/open-source/> once `Fredddi43/suzaku` is public under `AGPL-3.0-only`.
2. Note clearly in the application that the full codebase and sideloadable desktop/iOS/Android builds are free and open source under `AGPL-3.0-only` (mention the optional paid App Store convenience build transparently so eligibility is confirmed up front).
3. Create three Sentry projects (or separate environments/platforms):
   - `suzaku-desktop` (Rust — desktop & daemon)
   - `suzaku-ios` (Apple / iOS — `com.lipphardt.suzaku`)
   - `suzaku-android` (Android — `com.lipphardt.suzaku`)

### 2.2 Desktop and Daemon

`crates/phoenix-crash` reports Rust panics of `suzaku` and `suzakud`. It stays inert until a build has an address:

1. In the `suzaku-desktop` Sentry project, copy the DSN from **Settings → Client Keys (DSN)**.
2. In GitHub (`Fredddi43/suzaku` → **Settings → Secrets and variables → Actions → Variables**), create a repository variable named `SUZAKU_SENTRY_DSN` with it. A DSN only allows sending events, so it is not a secret. `release.yml` compiles it into the next release, and a mistyped one fails the build.
3. In the Sentry project, turn on **Settings → Security & Privacy → Prevent Storing of IP Addresses**. Reports carry no address, but any server sees the one a request comes from.

How it protects the person using it:

- **Off by default.** Nothing is recorded or sent until the person turns on **Settings → General → Crash Reports**. The switch only shows in builds with an address. The daemon reads the same saved choice. Turning it off deletes every report kept on disk.
- **Allowlist, not filter.** A report holds the app version, system type and architecture, desktop or daemon, the time, a random report id, the source file and line of the panic, and function names. A panic message is kept only when it is a literal from the source or a known standard-library message with nothing but numbers. Of a few other standard-library messages the fixed opening is kept (such as ``called `Result::unwrap()` on an `Err` value``). The rest of those, and any other message, is replaced by `[message withheld]`. There is no host name, user, thread name, breadcrumb or log.
- **No Sentry SDK.** The crate sends Sentry's envelope format with the `reqwest` client the workspace already uses, so no integration can add data on its own.

Limits: a crash inside a native library, a kill or running out of memory is not reported, and neither is a panic in the `suzakud --mcp-stdio` client. A panic that the program survives is reported like any other, so events have the level `error`, not `fatal`. Windows builds have no symbols beside them, so their reports name the source line but not the functions around it.

To try it locally, build with `SUZAKU_SENTRY_DSN=<dsn> cargo run -p phoenix-desktop`.

### 2.3 Mobile Checklist (Planned)

The same rules apply: strictly opt-in, off by default, no library contents.

- **iOS (`mobile/ios/`, `com.lipphardt.suzaku`):**
  - Add `sentry-cocoa` (SwiftPM) initialized only when the user enables crash reporting and a DSN is configured in build settings.
  - Upload `.dSYM` archives from `scripts/deploy_testflight.sh` / iOS release builds via `sentry-cli debug-files upload`.
- **Android (`mobile/android/`, `com.lipphardt.suzaku`):**
  - Add the Sentry Android SDK + Gradle plugin (`io.sentry.android.gradle`) guarded by opt-in preference and release-only DSN.
  - Upload R8/ProGuard mapping files and native `.so` debug symbols during release builds.

---

## 3. Codecov (Rust + Mobile JS Coverage)

[`.github/workflows/coverage.yml`](../../.github/workflows/coverage.yml) is already configured to run on `ubuntu-latest` on every push to `main` and on manual `workflow_dispatch`:

- **Rust (`rust` flag):** runs `cargo llvm-cov nextest --workspace --locked --profile ci --lcov --output-path lcov-rust.info`.
- **Mobile (`mobile` flag):** runs `node --test --experimental-test-coverage --test-coverage-exclude='tests/**' --test-reporter=lcov` over `mobile/tests/*.test.mjs`.
- **Fork / unconfigured safety:** if `CODECOV_TOKEN` is unset, both jobs still verify coverage collection and skip upload cleanly without failing CI.

### Setup Steps

1. Sign in to <https://app.codecov.io/> with GitHub (`Fredddi43`) and install/grant the Codecov GitHub App access to `Fredddi43/suzaku`.
2. Open the repository settings in Codecov and copy the **Repository Upload Token**.
3. In GitHub (`Fredddi43/suzaku` → **Settings → Secrets and variables → Actions**), create a repository secret named `CODECOV_TOKEN` with that token.
4. Trigger **Actions → Coverage → Run workflow** once on `main` to verify both `rust` and `mobile` flags appear in Codecov.
5. Optional README badge (once enabled):
   ```markdown
   [![codecov](https://codecov.io/gh/Fredddi43/suzaku/graph/badge.svg)](https://codecov.io/gh/Fredddi43/suzaku)
   ```

---

## 4. Mobile Sideloading Distribution

### 4.1 GitHub Pages, Feather, SideStore and AltStore Classic (iOS)

The source template lives at [`docs/altstore/altstore-source.json`](../altstore/altstore-source.json) and is published by [`.github/workflows/pages.yml`](../../.github/workflows/pages.yml).

#### One-Time Setup

1. In GitHub (`Fredddi43/suzaku` → **Settings → Pages**), set **Build and deployment → Source** to **GitHub Actions**.
2. Run **Actions → GitHub Pages → Run workflow** (or push to `main`).
3. Verify the published URLs resolve with HTTP 200:
   - Source manifest: `https://fredddi43.github.io/suzaku/altstore-source.json`
   - App icon: `https://fredddi43.github.io/suzaku/altstore/icon.png`
   - Obtainium config: `https://fredddi43.github.io/suzaku/obtainium-config.json`

#### One-Click Add-Source Links

The [download badges](https://fredddi43.github.io/suzaku/#installers) use each app’s registered scheme. Feather expects a literal HTTPS URL after `feather://source/`. SideStore and AltStore Classic expect an encoded `url` query parameter on `sidestore://source` and `altstore://source`. All three use the same source file.

#### Release `.ipa`

The `build-ios` job in `release.yml` builds `Suzaku-<version>.ipa` with [`scripts/build_ios_sideload.sh`](../../scripts/build_ios_sideload.sh). It needs no Apple account, certificate or profile, because AltStore and SideStore sign the app with the user's own Apple ID. The bundles carry only an ad-hoc signature, which holds the app-group entitlement that the sideloading app reads. TestFlight builds are separate (`ios-testflight.yml`).

> **Known limit:** AltStore and SideStore register the app group under a changed name (the team ID is appended). The share extension and the app look for the fixed name `group.com.lipphardt.suzaku`, so sharing from other apps into a sideloaded Suzaku is expected to say "Shared storage is unavailable" until the app also reads the renamed group (`ALTAppGroups` in its `Info.plist`). This has not been tried on a device.

#### Per-Release Checklist

1. Before tagging, set the new version in `Cargo.toml` (`[workspace.package]`), every `MARKETING_VERSION` in `mobile/ios/NitroUI.xcodeproj/project.pbxproj` and `versionName` in `mobile/android/app/build.gradle.kts`. The release fails right away unless all three equal the tag. Raise `versionCode` too (see 4.2). `CURRENT_PROJECT_VERSION` becomes the `.ipa`'s build number. Raise it when you like: TestFlight picks its own number, and AltStore goes by the version.
2. Push the tag `v<version>` on a commit that is on `main`. The workflow attaches the `.ipa` and its checksum to the GitHub Release. Do not create the release on GitHub yourself: the workflow refuses to replace files of a public release.
3. The release includes `altstore-version.json` and its checksum. Publishing a version tag dispatches the Pages workflow on main. Every Pages build reconstructs the version history from stable GitHub releases, checks each IPA’s URL, size and SHA-256 against GitHub, and updates the direct download links. Drafts and prereleases stay out of the source.
4. Check the [live source](https://fredddi43.github.io/suzaku/altstore-source.json). If Pages failed, correct the reported mismatch and rerun the Pages workflow for that tag. No manual version edit is needed.

### 4.2 Obtainium (Android)

[Obtainium](https://obtainium.imranr.dev/) tracks and updates Android APKs directly from GitHub Releases.

A ready-to-import template is committed at [`docs/release/obtainium-config.json`](obtainium-config.json) (also published at `https://fredddi43.github.io/suzaku/obtainium-config.json`):

- **App ID:** `com.lipphardt.suzaku` (matches `applicationId` in `mobile/android/app/build.gradle.kts`)
- **Source URL:** `https://github.com/Fredddi43/suzaku`
- **Asset filter:** `apkFilterRegEx` set to `\.apk$` with `autoApkFilterByArch: true`

#### Android release signing

`release.yml` builds the minified `arm64-v8a` APK on GitHub-hosted Ubuntu whenever Android is selected. A separate job signs it on release tags. Dry runs and builds without a keystore leave the unsigned APK in the `unsigned-android` workflow artifact. Only signed APKs are published for Android and Obtainium.

1. Keep the original release keystore and its backup outside GitHub. Replacing the key would prevent existing installations from accepting updates.
2. Create a GitHub environment named `android-signing` restricted to `v*` tags and store the four environment secrets `ANDROID_KEYSTORE_BASE64`, `ANDROID_KEYSTORE_PASSWORD`, `ANDROID_KEY_ALIAS` and `ANDROID_KEY_PASSWORD` there. Dry runs use `package-rehearsal` and never receive the keystore. The signing job rejects partial configuration and debug certificates.
3. On a pushed `v*` tag, the `sign-android` job signs the finished APK with `apksigner`, verifies it and attaches `Suzaku-<version>.apk`. Gradle and npm code never run in the job that has the key.
4. Raise `versionCode` in `mobile/android/app/build.gradle.kts` for every release. From the second release on, the version check fails when it is not higher than at the previous tag.
5. Users import `obtainium-config.json` in Obtainium via **Import/Export → Obtainium Import**, or manually add `https://github.com/Fredddi43/suzaku`. Both need the repository to be public.

### 4.3 IzzyOnDroid (Android F-Droid-Compatible Repo) — *Planned*

[IzzyOnDroid](https://apt.izzysoft.de/fdroid/) mirrors open-source Android APKs directly from GitHub Releases so F-Droid / Droid-ify users can install and update Suzaku without waiting for F-Droid's full build server pipeline.

**What exists:** the Fastlane listing in [`fastlane/metadata/android/en-US/`](../../fastlane/metadata/android/en-US/). IzzyOnDroid and F-Droid clients read the title, summary, description, changelog and icon from there.

Before requesting inclusion, check the signed release APK against the size and network policy below and add current Android screenshots.

#### Keep the Listing Current

- **Changelog:** add `changelogs/<versionCode>.txt` (500 characters at most) whenever `versionCode` in `mobile/android/app/build.gradle.kts` goes up.
- **Limits:** `mobile/tests/store-listing.test.mjs` checks the text lengths, the changelog for the current `versionCode` and the icon size. It runs with the mobile tests, so a pull request that changes `versionCode` runs it. One that only changes `fastlane/` does not, so run `node --test mobile/tests/store-listing.test.mjs` yourself.
- **Icon:** `scripts/generate_app_icons.py` writes `images/icon.png` from the light master icon.
- **Screenshots:** none are included. The images in `docs/design/` are design mockups or iPhone and iPad captures of an earlier interface, so they don't show the current Android app. Take new ones on an Android phone or emulator with the built-in sample library, and save them as `images/phoneScreenshots/1.png`, `2.png` and so on.

#### Submission Checklist

Check these against the [inclusion policy](https://izzyondroid.org/docs/general/AppInclusionPolicy/) (last read December 2026):

1. **AI-generated code:** the policy rejects "vibe-coded" apps and apps that are front ends for language models or integrate with them (the phone's assistant runs on fixed rules in `suzakud`, not on a model), strongly opposes apps made partly with generative AI, and says that a lack of openness can lead to rejection. The maintainer decides whether to apply, and describes how Suzaku is developed truthfully in the request.
2. **Screenshots:** required for any app with a screen.
3. **Release APK:** attach an APK signed with the release key, not the debug key, to a tagged GitHub Release. The limit is generally 30 MB per APK, so check the size and use per-ABI APKs if needed.
4. **Cleartext traffic:** `AndroidManifest.xml` sets `usesCleartextTraffic="true"`, because paired desktops are reached over plain HTTP on the local network. The policy asks for a Network Security Configuration in that case. The app doesn't have one yet.
5. **No trackers or proprietary libraries:** keep both out of the APK. Default builds leave out the optional Funscript plugin (`SUZAKU_INCLUDE_FUNSCRIPT` unset), which would add a third-party cloud service.
6. **Reproducible builds (recommended):** avoid timestamps and local paths in the APK, and document the build steps.
7. **Inclusion request:** open one in the [IzzyOnDroid repodata tracker](https://codeberg.org/IzzyOnDroid/repodata/issues) with `https://github.com/Fredddi43/suzaku`, `AGPL-3.0-only` and the release tag.

---

## 5. macOS Developer ID and notarization

Public desktop releases require Developer ID signing and Apple notarization. For a normal Mac installation, open `Suzaku-<version>-macos-arm64.dmg` and drag **Suzaku.app** to Applications. The app contains the server and command-line tool. The separate `suzaku-macos-aarch64.tar.gz` serves portable installations and their automatic updates.

### Signing and verification

A GitHub-hosted Apple Silicon runner builds the programs without signing credentials. A separate job runs [the packaging script](../../scripts/package_macos.sh). It signs the two helpers, the app and the portable programs with the hardened runtime and a secure timestamp. The portable executable has its own signature because the app's signature depends on its bundle metadata.

The job submits the app and portable programs together to Apple's notary service. It staples the app's ticket, creates and signs the disk image, then submits the image and staples its ticket. Both submissions must succeed. After keychain cleanup, [the verification script](../../scripts/check_macos_dmg.sh) checks Gatekeeper, the stapled tickets, the signing team, the portable programs' online tickets, the disk layout and the program versions. The job also exercises the generated Homebrew cask. A missing credential or failed check blocks publication.

### Credentials

The `apple-signing` GitHub environment permits the `main` branch and `v*` tags. The Account Holder issues a **Developer ID Application** certificate against the dedicated signing request. Keep the private key separate from the iOS and Safari App Store identities.

| Environment secret | Contents |
| --- | --- |
| `MACOS_DEVELOPER_ID_KEY_BASE64` | Base64 of the dedicated PEM private key |
| `MACOS_DEVELOPER_ID_PEM_BASE64` | Base64 of the matching PEM certificate followed by the Apple Developer ID intermediate |
| `ASC_PRIVATE_KEY_BASE64`, `ASC_KEY_ID`, `ASC_ISSUER_ID` | Existing App Store Connect team API credentials used by `notarytool` |

Only the packaging step needs these values for the desktop build. The runner creates a temporary keychain and removes it even on failure. The existing Apple Distribution and Mac Installer Distribution identities continue to serve App Store builds.

### What the App Declares

- **One entitlement on `suzaku`:** `com.apple.security.cs.disable-library-validation`, because smart tagging loads Microsoft's ONNX Runtime, which Suzaku downloads and checks against a pinned SHA-256. The two other programs have none.
- **Local network use** (`NSLocalNetworkUsageDescription`, `_suzaku._tcp`), for phone pairing.
- **`PATH` with Homebrew's folders** (`LSEnvironment`), because apps opened from Finder would otherwise not find `ffmpeg`, `ffprobe` or `git`.

---

## 6. Trying a release without publishing

In **Actions → Release → Run workflow**, select `all`, `desktop`, `ios`, `android` or `extensions` for a dry run on any branch. These runs receive no production signing credentials. A desktop dry run uses an ad-hoc signature, marks the DMG filename with `-unnotarized` and signs the Linux repositories with a disposable key.

Choose `verify-macos` on `main` to test the real Developer ID and notarization flow. This sends the Mac build to Apple's notary service and produces workflow artifacts. No manual run publishes a GitHub release or submits a store build. The `skip_ci` option applies only to manual runs. A pushed release tag always runs the full checks.
