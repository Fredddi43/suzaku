# Open-Source Release Services Setup Guide

This guide documents the free open-source services configured (or planned) for **Suzaku** (`Fredddi43/suzaku`, licensed under `AGPL-3.0-only`).

> **Note:** Items marked **Planned** describe service onboarding and optional release hooks that are not yet wired into `.github/workflows/release.yml` or application source code until credentials/accounts are approved.

---

## 1. SignPath Foundation (Free Windows Authenticode Signing) — *Wired, waiting on an account*

[SignPath Foundation](https://signpath.org/) provides free Authenticode code signing certificates and hosted signing infrastructure for qualifying open-source projects (including `AGPL-3.0-only`).

### 1.1 Eligibility & Application Checklist

Before applying at <https://signpath.org/projects/>:

1. **Public repository & OSI license:** Make `Fredddi43/suzaku` public with the root [`LICENSE`](../../LICENSE) (`AGPL-3.0-only`).
2. **Code signing policy:** Published in [`code-signing-policy.md`](code-signing-policy.md) and linked as "Code signing policy" from the README and the website footer. It has the attribution SignPath requires, what gets signed, the role list, the privacy statement and how to check a download. It says that nothing is signed yet. After approval:
   - Remove the status note at the top and the "once the project is approved" wording.
   - Add a "Code signing policy" link to the notes of each GitHub release, because SignPath also wants it on download pages.
   - Turn on multi-factor authentication for every listed member on GitHub and SignPath.
   - Give `suzaku-cli.exe` a product name and version. SignPath wants the same ones on every signed file, and only `suzaku.exe` and `suzakud.exe` have them today.
3. **CI provenance:** SignPath requires artifacts to be produced by a hosted/reproducible CI workflow and submitted from GitHub Actions. Confirm whether SignPath accepts artifacts built by `release.yml` (cross-compiled Windows binaries on the self-hosted runner) or requires a GitHub-hosted `windows-latest` / `ubuntu-latest` build job for the Windows signing artifact.

### 1.2 SignPath Project Configuration

Once approved in the SignPath dashboard:

1. Add the predefined trusted build system **GitHub.com** to the organization and link it to the project.
2. Create a **Project** (e.g. `suzaku`) and make this its default **Artifact Configuration**. GitHub wraps every artifact in a zip, so the release archive is a zip inside a zip:
   ```xml
   <artifact-configuration xmlns="http://signpath.io/artifact-configuration/v1">
     <zip-file>
       <zip-file path="suzaku-windows-x86_64.zip">
         <directory path="suzaku-windows-x86_64">
           <pe-file path="suzaku.exe"><authenticode-sign/></pe-file>
           <pe-file path="suzakud.exe"><authenticode-sign/></pe-file>
           <pe-file path="suzaku-cli.exe"><authenticode-sign/></pe-file>
         </directory>
       </zip-file>
     </zip-file>
   </artifact-configuration>
   ```
3. Create a **Signing Policy** (e.g. `release-signing`) tied to the SignPath Foundation certificate, requiring maintainer approval.
4. Create a CI user in SignPath with the **Submitter** role for that policy and generate an API token.
5. Add these on `Fredddi43/suzaku` (**Settings → Secrets and variables → Actions**):
   - Secret: `SIGNPATH_API_TOKEN`
   - Variables: `SIGNPATH_ORGANIZATION_ID`, `SIGNPATH_PROJECT_SLUG`, `SIGNPATH_SIGNING_POLICY_SLUG`

### 1.3 GitHub Actions Integration

The `sign-windows` job in `.github/workflows/release.yml` sends the archive to SignPath when a `v*` tag is pushed and all four values above exist.

- **None set (today):** the unsigned `.zip` ships, with a notice in the run and a line in the release notes.
- **Some set:** the job fails and nothing is published.
- **All set:** the job waits up to 75 minutes for your approval in SignPath, checks that every `.exe` came back with a signature and that no file was added or lost, and passes the signed `.zip` on. Checksums are computed afterwards. It occupies the Linux runner while it waits.
- Manual runs never contact SignPath.

> **SignPath will refuse the current build.** Its [GitHub connector](https://docs.signpath.io/trusted-build-systems/github) requires, for open-source projects, that every job leading up to the signing request ran on GitHub-hosted runners. `release.yml` runs its version check, CI gate and Windows build on self-hosted runners. Before turning SignPath on, either agree an exception with SignPath or move the Windows build and signing into a workflow that uses only GitHub-hosted runners. Do not set the four values until then: with them set, a refused request fails the release.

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

### 4.1 GitHub Pages & AltStore / SideStore (iOS)

The AltStore / SideStore v2 source manifest lives at [`docs/altstore/altstore-source.json`](../altstore/altstore-source.json) and is published by [`.github/workflows/pages.yml`](../../.github/workflows/pages.yml).

#### One-Time Setup

1. In GitHub (`Fredddi43/suzaku` → **Settings → Pages**), set **Build and deployment → Source** to **GitHub Actions**.
2. Run **Actions → GitHub Pages → Run workflow** (or push to `main`).
3. Verify the published URLs resolve with HTTP 200:
   - Source manifest: `https://fredddi43.github.io/suzaku/altstore-source.json`
   - App icon: `https://fredddi43.github.io/suzaku/altstore/icon.png`
   - Obtainium config: `https://fredddi43.github.io/suzaku/obtainium-config.json`

#### One-Click Add-Source Links

- **AltStore:**
  ```text
  altstore://source?url=https://fredddi43.github.io/suzaku/altstore-source.json
  ```
- **SideStore:**
  ```text
  sidestore://source?url=https://fredddi43.github.io/suzaku/altstore-source.json
  ```

#### Release `.ipa`

The `build-ios` job in `release.yml` builds `Suzaku-<version>.ipa` with [`scripts/build_ios_sideload.sh`](../../scripts/build_ios_sideload.sh). It needs no Apple account, certificate or profile, because AltStore and SideStore sign the app with the user's own Apple ID. The bundles carry only an ad-hoc signature, which holds the app-group entitlement that the sideloading app reads. TestFlight builds are separate (`ios-testflight.yml`).

> **Known limit:** AltStore and SideStore register the app group under a changed name (the team ID is appended). The share extension and the app look for the fixed name `group.com.lipphardt.suzaku`, so sharing from other apps into a sideloaded Suzaku is expected to say "Shared storage is unavailable" until the app also reads the renamed group (`ALTAppGroups` in its `Info.plist`). This has not been tried on a device.

#### Per-Release Checklist

1. Before tagging, set the new version in `Cargo.toml` (`[workspace.package]`), every `MARKETING_VERSION` in `mobile/ios/NitroUI.xcodeproj/project.pbxproj` and `versionName` in `mobile/android/app/build.gradle.kts`. The release fails right away unless all three equal the tag. Raise `versionCode` too (see 4.2). `CURRENT_PROJECT_VERSION` becomes the `.ipa`'s build number. Raise it when you like: TestFlight picks its own number, and AltStore goes by the version.
2. Push the tag `v<version>` on a commit that is on `main`. The workflow attaches the `.ipa` and its checksum to the GitHub Release. Do not create the release on GitHub yourself: the workflow refuses to replace files of a public release.
3. Copy the ready-made entry from the **Assemble release files** job summary to the front of `apps[0].versions` in [`docs/altstore/altstore-source.json`](../altstore/altstore-source.json), and write a real `localizedDescription`. The entry has the exact download URL, size, SHA-256, build number and minimum iOS version. `versions` stays empty until the first release.
4. Push to `main`. `.github/workflows/pages.yml` validates the JSON and deploys the source (automatic once the repository is public). The release workflow never commits this itself.

### 4.2 Obtainium (Android)

[Obtainium](https://obtainium.imranr.dev/) tracks and updates Android APKs directly from GitHub Releases.

A ready-to-import template is committed at [`docs/release/obtainium-config.json`](obtainium-config.json) (also published at `https://fredddi43.github.io/suzaku/obtainium-config.json`):

- **App ID:** `com.lipphardt.suzaku` (matches `applicationId` in `mobile/android/app/build.gradle.kts`)
- **Source URL:** `https://github.com/Fredddi43/suzaku`
- **Asset filter:** `apkFilterRegEx` set to `\.apk$` with `autoApkFilterByArch: true`

#### Release `.apk` — *waiting on a keystore*

`release.yml` builds the minified release APK for `arm64-v8a` inside the CI sandbox on every run. Without a keystore it stays unsigned in the `unsigned-android` workflow artifact and is **not** attached to the GitHub Release, because Android refuses to install it. Obtainium has nothing to offer until the keystore exists.

1. Create one release keystore, and keep a backup outside GitHub. Android only accepts updates signed with the same key, so a lost key means every user has to reinstall:
   ```bash
   keytool -genkeypair -v -keystore suzaku-release.jks -alias suzaku -keyalg RSA -keysize 4096 -validity 10000
   ```
2. Add four Actions secrets: `ANDROID_KEYSTORE_BASE64` (`base64 -w0 suzaku-release.jks`), `ANDROID_KEYSTORE_PASSWORD`, `ANDROID_KEY_ALIAS` and `ANDROID_KEY_PASSWORD`. With only some of them set the release fails. A debug keystore is refused.
3. On the next `v*` tag, the `sign-android` job signs the finished APK with `apksigner`, verifies it and attaches `Suzaku-<version>.apk`. Gradle and npm code never run in the job that has the key.
4. Raise `versionCode` in `mobile/android/app/build.gradle.kts` for every release. From the second release on, the version check fails when it is not higher than at the previous tag.
5. Users import `obtainium-config.json` in Obtainium via **Import/Export → Obtainium Import**, or manually add `https://github.com/Fredddi43/suzaku`. Both need the repository to be public.

### 4.3 IzzyOnDroid (Android F-Droid-Compatible Repo) — *Planned*

[IzzyOnDroid](https://apt.izzysoft.de/fdroid/) mirrors open-source Android APKs directly from GitHub Releases so F-Droid / Droid-ify users can install and update Suzaku without waiting for F-Droid's full build server pipeline.

**What exists:** the Fastlane listing in [`fastlane/metadata/android/en-US/`](../../fastlane/metadata/android/en-US/). IzzyOnDroid and F-Droid clients read the title, summary, description, changelog and icon from there.

**What is missing:** screenshots, a signed release APK and the inclusion request.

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

## 5. Cloudflare Pages Mirror — *Waiting for an Account*

[`.github/workflows/cloudflare-pages.yml`](../../.github/workflows/cloudflare-pages.yml) publishes a second copy of the website. It runs on the same pushes to `main` as GitHub Pages, and both build the site with [`scripts/build_site.sh`](../../scripts/build_site.sh). Nothing is deployed until the setup below is done. Until then a run builds and checks the site and ends with a notice.

- **GitHub Pages stays the main address.** AltStore, SideStore and Obtainium links keep using `https://fredddi43.github.io/suzaku/`. The pages on both hosts name that address as canonical, so search engines treat the mirror as a copy.
- **Only `main` is deployed.** A manual run on another branch builds and checks the site, then stops.
- **Half a configuration fails.** If just one of the two secrets is set, the run stops with an error.
- **While the repository is private,** pushes are skipped, as they are for GitHub Pages. A manual run still works, and on `main` it deploys publicly once the secrets exist.

### One-Time Setup

1. **Create the Pages project** as Direct Upload, not connected to Git. Cloudflare can't switch a project between the two later. On your own computer:

   ```bash
   npx wrangler@4.176.0 login
   npx wrangler@4.176.0 pages project create suzaku --production-branch main
   ```

   The project name can be anything that is still free. The command prints the public `pages.dev` address.
2. **Create an API token** in the Cloudflare dashboard: **API Tokens → Create Token → Custom Token → Get started**. Give it one permission, **Account → Cloudflare Pages → Edit**, and limit it to the account that holds the project.
3. **Copy the account ID** from the Cloudflare dashboard. `npx wrangler@4.176.0 whoami` also shows it.
4. **Add both to GitHub** under **Settings → Environments** (some GitHub plans offer environments only for public repositories). Open `cloudflare-pages`, or create it if no run on `main` has made it yet. Set **Deployment branches and tags** to the `main` branch only, and add these environment secrets:
   - `CLOUDFLARE_API_TOKEN`
   - `CLOUDFLARE_ACCOUNT_ID`

   Repository secrets with the same names also work, but then a workflow edited on another branch could read them.
5. **Set the project name** if it isn't `suzaku`: add the repository variable `CLOUDFLARE_PAGES_PROJECT` under **Settings → Secrets and variables → Actions → Variables**.
6. **Test it** with **Actions → Cloudflare Pages → Run workflow** on `main`, then open the `pages.dev` address.

Wrangler and its dependencies are pinned in [`.github/cloudflare-pages/package-lock.json`](../../.github/cloudflare-pages/package-lock.json). Dependabot proposes updates monthly.

---

## 6. macOS Developer ID (Signed and Notarized `.dmg`) — *Wired, waiting on a certificate*

`release.yml` packs `suzaku`, `suzakud` and `suzaku-cli` into `Suzaku.app` (`jp.lipphardt.suzaku`, macOS 13 or newer, Apple Silicon) and a disk image with [`scripts/package_macos.sh`](../../scripts/package_macos.sh).

- **No secrets set (today):** the app is ad-hoc signed and ships as `Suzaku-<version>-macos-arm64-unnotarized.dmg`. macOS blocks the first launch until the user allows it under System Settings → Privacy & Security, and the release notes say so.
- **All five set:** the app is signed with the hardened runtime, notarized and stapled, and so is the image. The file is `Suzaku-<version>-macos-arm64.dmg`. If Apple rejects it, nothing is published.
- **Some set:** the release fails.

### Setup

This needs a paid Apple Developer Program membership.

1. As the Account Holder, create a **Developer ID Application** certificate (Xcode → Settings → Accounts → Manage Certificates, or the developer portal). This is not the Apple Distribution certificate TestFlight uses.
2. In Keychain Access, export the certificate with its private key as a `.p12` with a password.
3. In App Store Connect → **Users and Access → Integrations → App Store Connect API**, create a team key with the **Developer** role and download the `.p8`. It can be downloaded only once.
4. Add five Actions secrets:

   | Secret | Value |
   | --- | --- |
   | `MACOS_DEVELOPER_ID_P12_BASE64` | `base64 -i DeveloperID.p12` |
   | `MACOS_DEVELOPER_ID_P12_PASSWORD` | The export password |
   | `APPLE_NOTARY_KEY_P8_BASE64` | `base64 -i AuthKey_XXXXXXXXXX.p8` |
   | `APPLE_NOTARY_KEY_ID` | The key ID |
   | `APPLE_NOTARY_ISSUER_ID` | The issuer ID above the key list |

`release.yml` hands these secrets only to a pushed `v*` tag. That guards against accidents, not against people: anyone who can push to the repository can change a workflow and read its secrets, and builds of any branch run as the same user on the same machines. Give push access only to people you trust with the signing keys. The certificate goes into a temporary keychain that is deleted when the job ends, also when it fails.

### What the App Declares

- **One entitlement on `suzaku`:** `com.apple.security.cs.disable-library-validation`, because smart tagging loads Microsoft's ONNX Runtime, which Suzaku downloads and checks against a pinned SHA-256. The two other programs have none.
- **Local network use** (`NSLocalNetworkUsageDescription`, `_suzaku._tcp`), for phone pairing.
- **`PATH` with Homebrew's folders** (`LSEnvironment`), because apps opened from Finder would otherwise not find `ffmpeg`, `ffprobe` or `git`.

---

## 7. Trying a Release Without Publishing

**Actions → Release → Run workflow** builds the whole lineup on any branch and stops at workflow artifacts. It never receives a signing secret and never creates a release, even when run on a tag. `targets` picks `all`, `desktop`, `ios` or `android`, and `skip_ci` skips the full CI gate. Pushed tags ignore both. Dry runs use their own build caches (`~/.cache/phoenix-release-dryrun`), so the first one is slow.
