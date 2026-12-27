# iOS App Store Submission & Release Readiness Runbook

This runbook tracks App Store Connect identifiers, the release-readiness audit, all known blockers, compliance decisions, and the repeatable `asc` CLI submission workflow for **Suzaku** on iOS and iPadOS.

> **Release policy** · Pushing a release tag on `main` starts the [automated store submissions](#7-automated-tag-release-5-store-pipeline-githubworkflowsreleaseyml). Both Apple listings use `AFTER_APPROVAL`. The separate `scripts/asc_appstore_prep.py` tool defaults to `MANUAL` when preparing a listing by hand.

---

## 1. App Store Connect Identifiers (Verified `2026-12-26` via `asc 7.1.0`)

| Field | Value | Source / Notes |
| --- | --- | --- |
| **App ID** | `6844010636` | Live ASC audit (`2026-12-26`) |
| **Primary Bundle ID** | `com.lipphardt.suzaku` | `mobile/ios/NitroUI.xcodeproj/project.pbxproj` |
| **Share Extension Bundle ID** | `com.lipphardt.suzaku.share` | `mobile/ios/NitroUI.xcodeproj/project.pbxproj` |
| **Safari Web Extension Bundle ID** | `com.lipphardt.suzaku.safari` | Embedded `SuzakuSafari.appex` in `mobile/ios/NitroUI.xcodeproj` (`Suzaku Safari TestFlight` profile; no App Group entitlement needed) |
| **App Group** | `group.com.lipphardt.suzaku` | `NitroUI.entitlements`, `SuzakuShare/SharedStorage.entitlements` (not needed on `SuzakuSafari`) |
| **Pricing** | **`$3.99` USD** one-time purchase | Default in `scripts/asc_appstore_prep.py` (`--price 3.99 --base-territory US`; supports `--free` when needed). Zero IAP, zero subscriptions. |
| **SKU** | `suzaku-ios` | Live ASC audit (`2026-12-26`) |
| **App Store Version ID** | `f663a953-b63f-460f-8bbd-a3ff0495be13` | Build 40 approved · [App Store listing](https://apps.apple.com/app/id6844010636) |
| **Version String Alignment** | `0.1.0` | Matches `MARKETING_VERSION` in `project.pbxproj` |
| **Release Type** | `AFTER_APPROVAL` | The manual preparation tool accepts `--release-type AFTER_APPROVAL` |
| **AppInfo ID** | `551c6b7c-5a8b-42b5-bc19-33765256229b` | Live ASC audit (`2026-12-26`) |
| **`en-US` AppInfoLocalization ID** | `2c8c2bc3-7a18-4ca1-8e23-4bb17ccc47ec` | Holds `name`, `subtitle`, `privacyPolicyUrl` |
| **`en-US` Version Localization ID** | `1622d8ad-d4c1-4a80-bd24-26b6f43ad994` | Holds `description`, `keywords`, `promotionalText`, `whatsNew`, `supportUrl`, `marketingUrl` |
| **Targeted Device Families** | `"1,2"` (iPhone + iPad) | Requires **both** iPhone 6.9" (`APP_IPHONE_69`) and iPad 13" (`APP_IPAD_PRO_3GEN_129`) screenshots |
| **Minimum iOS Version** | `16.0` | `IPHONEOS_DEPLOYMENT_TARGET = 16.0` in `project.pbxproj` |
| **Funscript App Store Gate** | Excluded (`SUZAKU_INCLUDE_FUNSCRIPT=0`) | Enforced by `mobile/scripts/funscript-gate.mjs` and `scripts/deploy_testflight.sh` |

---

## 2. Initial release readiness audit (`2026-12-26`)

Sections 2 and 3 record the audit **before submission**. The team resolved the submission blockers and submitted both builds listed in the [submission log](#8-submission-log). Check the current status in App Store Connect before repeating any writes.

| Area | System | Expected (Code Reference) | Live State (How Read) | Verdict |
| --- | --- | --- | --- | --- |
| **1. Payments** | StoreKit / IAP / RevenueCat | One-time `$3.99` USD App Store purchase; zero IAP, subscriptions, or payment SDKs (`mobile/package.json`) | ASC price schedule missing (`asc validate`, `2026-12-26`) | **WRONG** (set `$3.99` USD schedule via `--push-metadata`) |
| **2. Push** | APNs / FCM | No remote push notifications; no `aps-environment` entitlement (`NitroUI.entitlements`) | Not configured / not required | **OK** |
| **3. Auth** | OAuth / SIWA / Accounts | No user accounts, no cloud login, no social login; local-first LAN/Tailscale pairing only (`mobile/src/ui/storage.ts`, `PairSheet.tsx`) | No account system; `demoAccountRequired = false` | **OK** |
| **4. Database** | Cloud backend / DB | No developer-hosted backend or database; SQLite & MMKV stay on-device (`Catalog.swift`, `storage.ts`) | None | **OK** |
| **5. Legal & Site** | Support, Marketing & Privacy URLs | `https://github.com/Fredddi43/suzaku/issues`, `https://fredddi43.github.io/suzaku/`, `https://fredddi43.github.io/suzaku/privacy.html` (`fastlane/metadata/ios/en-US/*.txt`) | Not yet set in ASC (`asc validate`); public reachability depends on repo/site publication | **UNVERIFIED** (verify HTTP `200` with `--preflight` once public) |
| **5. Legal & Site** | App Privacy Answers & Publish | "No, we do not collect data from this app" matching all three `PrivacyInfo.xcprivacy` files (`NitroUI`, `SuzakuShare`, `SuzakuSafari` — see `docs/release/APP_PRIVACY_ANSWERS.md`) | Unpublished in ASC (`asc validate` info notice) | **NEEDS-OWNER** (publish in ASC web UI) |
| **5. Legal & Site** | EU DSA Trader Status | Required before EU distribution | Not yet verified in ASC | **NEEDS-OWNER** (declare in ASC web UI) |
| **5. Legal & Site** | Export Compliance | `ITSAppUsesNonExemptEncryption = false` (`mobile/ios/NitroUI/Info.plist:44-45`); standard OS HTTPS/TLS only | Verified in `Info.plist`; owner legal confirmation + France check required | **NEEDS-OWNER** |
| **6. Secrets** | Bundled IPA / Assets | Zero secrets or private keys in repo or IPA; optional funscript blocked (`funscript-gate.mjs`) | Source checked OK; final signed release `.ipa` must be scanned after build | **UNVERIFIED** (scan release `.ipa` after archive) |
| **7. Webhooks** | Inbound Webhooks / ASSN | None (no server backend or IAP) | None | **OK** |
| **8. Docs vs Live** | Privacy Manifests (`PrivacyInfo.xcprivacy`) | `NitroUI/PrivacyInfo.xcprivacy`, `SuzakuShare/PrivacyInfo.xcprivacy`, and `SuzakuSafari/PrivacyInfo.xcprivacy` wired into `project.pbxproj` | Added in source; must verify inside next archived `.ipa` before submission | **UNVERIFIED** (verify after next Xcode archive) |
| **8. Docs vs Live** | ASC Listing & Version State | Version `"0.1.0"`, `$3.99` USD pricing, `releaseType = MANUAL` (or `AFTER_APPROVAL` if explicitly selected), metadata, categories, age rating `4+`, 174 territories (excl. `CHN`), screenshots, attached build | 35 blocking issues from `asc validate` (`2026-12-26`); version `"1.0"` | **WRONG** (remediate via `scripts/asc_appstore_prep.py`) |
| **9. Data Cleanup** | Sample / Review State | Built-in navigable sample library opens by default (`demoMode: true` in `mobile/src/ui/storage.ts:107`, `sample.ts`) | Verified in source; verify on physical iPhone/iPad release build | **UNVERIFIED** (smoke-test release build on device) |

### Original remediation plan
1. Run `scripts/asc_appstore_prep.py --push-metadata --sync-version` (after reviewing `--dry-run`) to align version `"0.1.0"`, set release type (`MANUAL` default, or `--release-type AFTER_APPROVAL` if explicitly requested), upload `en-US` metadata, set categories, content rights, `$3.99` USD pricing (`--price 3.99`), 174 territories (excluding `CHN`), `4+` age rating, and review details.
2. Capture and upload both iPhone 6.9" and iPad 13" screenshots via `scripts/asc_appstore_prep.py --push-screenshots --dir <path>`.
3. Build a fresh release `.ipa` from `main` (containing `SuzakuShare/PrivacyInfo.xcprivacy`, `SuzakuSafari.appex` + `SuzakuSafari/PrivacyInfo.xcprivacy`, and `SUZAKU_INCLUDE_FUNSCRIPT=0`), upload via `scripts/deploy_testflight.sh`, verify all three `PrivacyInfo.xcprivacy` files in the `.ipa`, and attach it with `--attach-build <build_number>`.
4. Complete the manual ASC web UI steps in Section 4 (App Privacy **Publish**, Export Compliance legal sign-off, EU DSA Trader declaration).
5. Ensure `support_url`, `marketing_url`, and `privacy_url` return HTTP `200` publicly.

### Checks identified during the initial audit
- **Live HTTP `200` on public URLs:** Public GitHub repo / GitHub Pages site (`https://fredddi43.github.io/suzaku/` and `privacy.html`) must be live and checked with `--preflight` before submitting.
- **Packaged `.ipa` privacy manifests & secret scan:** Must be verified on the actual exported release `.ipa` built *after* `SuzakuShare/PrivacyInfo.xcprivacy` and `SuzakuSafari.appex` (`SuzakuSafari/PrivacyInfo.xcprivacy`) land on `main`. Never attach an older TestFlight build missing either extension privacy manifest.
- **Physical device smoke test:** Verify first-launch sample library, Share Extension, QR scanner, and Local Network prompt on a release-signed TestFlight build on iPhone and iPad.
- **Private ASC `/iris` age-rating fields (`sharedLocation`, `datingAndRelationships`):** Cannot be confirmed via public API until `asc validate --deep` or submission check runs.

### Accepted Risks
- **Mainland China (`CHN`) excluded from initial launch (`174` territories):** Avoids ICP filing, Security Assessment, and AIGC blockers on initial release. Can be revisited later if compliance filings are pursued.

---

## 3. Baseline `asc validate` Blockers (`2026-12-26`) & Remediation

The `2026-12-26` baseline audit reported **35 blocking issues**, **2 warnings**, and **1 info notice**:

| Blocker / Warning | Count | Remediation |
| --- | --- | --- |
| Version string `"1.0"` != binary `0.1.0` & release type | — | `scripts/asc_appstore_prep.py --push-metadata --sync-version` (`--release-type MANUAL` default, or `AFTER_APPROVAL`, `--version 0.1.0`) |
| Missing `description`, `keywords`, `supportUrl`, `copyright` | 4 | `scripts/asc_appstore_prep.py --push-metadata` (reads `fastlane/metadata/ios/`) |
| Missing App Store Review details (contact + review notes) | 1 | `scripts/asc_appstore_prep.py --push-metadata` (with `--contact-*` flags or `ASC_REVIEW_CONTACT_*` env vars) |
| Missing `primaryCategory` (+ optional `secondaryCategory`) | 1 | `scripts/asc_appstore_prep.py --push-metadata` (`GRAPHICS_AND_DESIGN` + `PRODUCTIVITY`) |
| Missing `contentRightsDeclaration` | 1 | `scripts/asc_appstore_prep.py --push-metadata` (`DOES_NOT_USE_THIRD_PARTY_CONTENT`) |
| Missing price schedule | 1 | `scripts/asc_appstore_prep.py --push-metadata` (`--price 3.99 --base-territory US`; `--free` available for free listings) |
| Missing app availability | 1 | `scripts/asc_appstore_prep.py --push-metadata` (all territories available, then `CHN` disabled → `174` territories) |
| Missing all 24 age rating declaration fields | 24 | `scripts/asc_appstore_prep.py --push-metadata` (`asc age-rating edit --all-none` → `4+`) |
| Missing screenshots (iPhone 6.9" + iPad 13") | 1 | `scripts/asc_appstore_prep.py --push-screenshots --dir <path>` |
| Missing attached build | 1 | Build fresh IPA (`scripts/deploy_testflight.sh`), then `scripts/asc_appstore_prep.py --attach-build <n>` |
| Warnings: missing `subtitle`, `privacyPolicyUrl` | 2 | `scripts/asc_appstore_prep.py --push-metadata` (app-info `en-US` localization) |
| Info: App Privacy publish state | 1 | Manual publish in ASC web UI (see Section 4 & `docs/release/APP_PRIVACY_ANSWERS.md`) |

---

## 4. Owner-Only Compliance Checklists (ASC Web UI)

### 4.1 App Privacy (Must Be Published)
1. Open **App Store Connect → Suzaku (`6844010636`) → App Privacy**.
2. Set Privacy Policy URL to `https://fredddi43.github.io/suzaku/privacy.html`.
3. Answer **"No, we do not collect data from this app"** (full justification in [`docs/release/APP_PRIVACY_ANSWERS.md`](APP_PRIVACY_ANSWERS.md)).
4. Click **Publish**. Do not leave it in draft state.

### 4.2 Export Compliance
- `mobile/ios/NitroUI/Info.plist` sets `ITSAppUsesNonExemptEncryption = false`.
- **Technical basis:** Suzaku implements no custom cryptographic algorithms. Network connections use standard Apple OS `URLSession` HTTPS/TLS only when connecting to a user-configured HTTPS endpoint, plus plain LAN/Tailscale transport.
- **Owner action:** Confirm the legal basis for export compliance (and the French encryption declaration if shipping in France) in App Store Connect. Using OS crypto alone does not automatically guarantee exemption under every jurisdiction; record any changes here.

### 4.3 China Mainland Availability (`174` Territories)
- `scripts/asc_appstore_prep.py --push-metadata` enables all territories and disables `CHN` (Mainland China), leaving **174 territories**.
- This prevents `409` submission errors for China ICP, Security Assessment, and AIGC declarations.

### 4.4 EU Digital Services Act (DSA) Trader Status
- Before shipping to EU storefronts, the owner must complete **App Store Connect → Business / Compliance → Digital Services Act** and declare trader or non-trader status (and any required contact details/address if declaring trader status).

### 4.5 Age Rating Private Fields Fallback
- `asc age-rating edit --app 6844010636 --all-none` sets all public API fields to `NONE` / `false` (`4+`).
- If Apple returns `409 / UNRESOLVED_ISSUES` referencing newer age-rating fields not exposed on the public API (previously observed: `sharedLocation`, `datingAndRelationships`), complete the remaining checkboxes in **App Store Connect → App Information → Age Rating** (or inspect via `asc validate --deep`).

---

## 5. Repeatable `asc` Preparation & Submission Commands

Run these commands on the authenticated macOS host (`PATH=/opt/homebrew/bin:$PATH`).

### Step 1 — Dry-Run Preview (Zero Writes)
```bash
python3 scripts/asc_appstore_prep.py --push-metadata --sync-version --dry-run
```

### Step 2 — Push Metadata, Categories, $3.99 USD Pricing, 174 Territories, Age Rating & Review Details
Provide reviewer contact details via environment variables (never commit phone numbers or personal emails to git):

```bash
export ASC_REVIEW_CONTACT_FIRST_NAME="Friedemann"
export ASC_REVIEW_CONTACT_LAST_NAME="Lipphardt"
export ASC_REVIEW_CONTACT_EMAIL="<support-or-developer-email>"
export ASC_REVIEW_CONTACT_PHONE="<+country-code-phone>"

# Default: $3.99 USD one-time purchase, MANUAL release
python3 scripts/asc_appstore_prep.py --push-metadata --sync-version

# Optional overrides: --price 3.99 | --free, --release-type MANUAL | AFTER_APPROVAL
python3 scripts/asc_appstore_prep.py --push-metadata --sync-version --price 3.99 --release-type AFTER_APPROVAL
```

> **Note on `whatsNew`:** `--push-metadata` omits `--whats-new` by default because Apple rejects `whatsNew` (HTTP `409`) on an initial App Store release with no prior live version. For subsequent updates, pass `--include-whats-new`.

### Step 3 — Validate & Upload Screenshots (iPhone 6.9" + iPad 13")
Place screenshots in a directory (either flat or under `iphone/` and `ipad/` subdirectories):
- iPhone 6.9" (`APP_IPHONE_69`): `1290x2796`, `1320x2868`, or `1260x2736` (portrait or landscape), opaque PNG/JPEG (no alpha channel).
- iPad 13" (`APP_IPAD_PRO_3GEN_129`): `2064x2752` or `2048x2732` (portrait or landscape), opaque PNG/JPEG.

```bash
# Preview first
python3 scripts/asc_appstore_prep.py --push-screenshots --dir ./path/to/screenshots --dry-run

# Upload
python3 scripts/asc_appstore_prep.py --push-screenshots --dir ./path/to/screenshots
```

### Step 4 — Build Fresh Release IPA, Verify Privacy Manifests, Upload & Attach Build
```bash
# 1. Build & upload to TestFlight (enforces SUZAKU_INCLUDE_FUNSCRIPT=0)
./scripts/deploy_testflight.sh --wait

# 2. Verify ALL THREE PrivacyInfo.xcprivacy files exist in the exported IPA
#    (NitroUI.app, PlugIns/SuzakuShare.appex, PlugIns/SuzakuSafari.appex)
unzip -l mobile/ios/build/export/*.ipa | grep -E 'PrivacyInfo\.xcprivacy$'

# 3. Wait for VALID processing state and attach the exact build number
python3 scripts/asc_appstore_prep.py --attach-build <BUILD_NUMBER>
```

### Step 5 — Read-Only Preflight Audit
Must exit `0` with **zero blocking issues** before submitting:

```bash
python3 scripts/asc_appstore_prep.py --preflight --screenshots-dir ./path/to/screenshots
```

### Step 6 — Submit for App Review (Owner-Gated)
`--submit` refuses to execute without `--confirm` AND a passing live `--preflight`. It resolves the attached `VALID` build ID from `asc versions view --include-build` and passes `--build-id` to `asc review submit` (or pass `--build-number <BUILD_NUMBER>` / `--build-id <BUILD_ID>` explicitly):

```bash
python3 scripts/asc_appstore_prep.py --submit --confirm
```

If Apple rejects submission with `409` or `UNRESOLVED_ISSUES`, inspect `errors[].meta.associatedErrors` in the script output (that is where real causes such as `"data usages not published"` or unanswered age-rating fields appear).

### Step 7 — Manual Release After Approval (Owner Only)
By default, `releaseType` is set to **`MANUAL`**, so an approved version waits in `PENDING_DEVELOPER_RELEASE` until the owner explicitly runs (unless `--release-type AFTER_APPROVAL` was explicitly selected by the owner during `--push-metadata`):

```bash
asc versions release --version-id f663a953-b63f-460f-8bbd-a3ff0495be13 --confirm
```

### Cancelling & Resubmitting a New Build
Only one open review submission per app and platform is allowed at a time. To replace a submitted build:
1. Check current submissions: `asc review submissions-list --app 6844010636 --output json`
2. Cancel an active submission (`WAITING_FOR_REVIEW`, `IN_REVIEW`, `UNRESOLVED_ISSUES`):
   `asc review submissions-cancel --id <SUBMISSION_ID> --confirm` (wait out transitional `CANCELING` / `COMPLETING` states)
3. Attach the new processed build (`--attach-build <NEW_BUILD_NUMBER>`), re-run `--preflight`, and re-submit (`--submit --confirm`).

---

## 6. Standalone Free macOS Safari Web Extension (`Suzaku Clipper for Safari`)

Suzaku Desktop on macOS is distributed free via GitHub Releases (`.dmg`), and the companion **Suzaku Clipper for Safari** macOS Safari Web Extension is packaged as a standalone **free** Mac App Store app under `extensions/safari-macos/`.

| Field | Value | Source |
| --- | --- | --- |
| **Host App Target** | `Suzaku Clipper for Safari` | `extensions/safari-macos/SuzakuSafariMac.xcodeproj` |
| **App ID** | `6852240733` | Mac App Store (`platform = MAC_OS`) |
| **Host Bundle ID** | `com.lipphardt.suzaku.safari-mac` | Profile: `"Suzaku Safari macOS App Store"` |
| **Extension Target** | `SuzakuClipperExtension` | `NSExtensionPointIdentifier = com.apple.Safari.web-extension` |
| **Extension Bundle ID** | `com.lipphardt.suzaku.safari-mac.extension` | Profile: `"Suzaku Safari macOS Extension App Store"` |
| **Minimum macOS** | `13.0` | App Sandbox + `com.apple.security.network.client` on both targets |
| **Pricing** | **Free ($0)** on the Mac App Store | Open-source companion for Suzaku Desktop |
| **Metadata** | `fastlane/metadata/macos-safari/` | Listing copy & App Review notes |
| **Web Resource Sync** | `scripts/sync_safari_extension_resources.mjs` | Shared with iOS `SuzakuSafari`; strips Chrome/Firefox-only manifest keys |

Archive and export on macOS:

```bash
# Local unsigned archive + bundle validation
./scripts/package_safari_macos.sh --skip-export

# Signed Mac App Store archive + .pkg export
./scripts/package_safari_macos.sh --build-number <BUILD_NUMBER>
```

---

## 7. Automated Tag-Release 5-Store Pipeline (`.github/workflows/release.yml`)

Every pushed `v*` tag on `main` automatically publishes the GitHub Release (`publish-release`) and then triggers three post-release store-submission jobs (`needs: [gate, publish-release]`), all strictly gated on:

```yaml
if: ${{ !cancelled() && needs.publish-release.result == 'success' && github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v') }}
```

Manual releases never run these store jobs. Only the separate `verify-macos` target on `main` receives Apple credentials for desktop notarization. All three jobs run with read-only `permissions: { contents: read }` and invoke `scripts/release_submit_stores.py`:

| Workflow Job | Runner | Target Flag | Stores / App ID |
| --- | --- | --- | --- |
| `submit-browser-extensions` | `ubuntu-latest` | `--target extensions --version "$VERSION"` | Chrome Web Store, Firefox AMO, Microsoft Edge Add-ons |
| `submit-apple-appstore` (ios) | `xcode-27` | `--target ios --version "$VERSION"` | Apple iOS/iPadOS App Store (`6844010636`) |
| `submit-apple-appstore` (macos-safari) | `xcode-27` | `--target macos-safari --version "$VERSION"` | Mac App Store `Suzaku Clipper for Safari` (`6852240733`) |

### GitHub signing setup

The release workflow runs one Apple job per target. Each job selects the `apple-signing` environment directly. The manual [TestFlight workflow](../../.github/workflows/ios-testflight.yml) uses the same [build preparation](../../.github/actions/prepare-apple/action.yml) and signing helper. Restrict the environment to the `main` branch and `v*` tags. Store these values as environment secrets. Base64 values use a single line.

| Purpose | Secret names |
| --- | --- |
| App Store Connect API | `ASC_KEY_ID`, `ASC_ISSUER_ID`, `ASC_PRIVATE_KEY_BASE64` (P8) |
| Apple Distribution identity | `APPLE_DISTRIBUTION_P12_BASE64`, `APPLE_DISTRIBUTION_P12_PASSWORD` |
| iOS, Share and Safari profiles | `IOS_APP_PROFILE_BASE64`, `IOS_SHARE_PROFILE_BASE64`, `IOS_SAFARI_PROFILE_BASE64` |
| macOS host and Safari extension profiles | `MAC_APP_PROFILE_BASE64`, `MAC_EXTENSION_PROFILE_BASE64` |
| Mac Installer Distribution key and certificate | `MAC_INSTALLER_KEY_BASE64`, `MAC_INSTALLER_PEM_BASE64` |

Each App Store profile must include the distribution certificate and use its local profile name followed by ` CI`. The [signing helper](../../scripts/ci_apple_signing.py) verifies the target bundle IDs, updates the temporary checkout and installs the identity in an isolated keychain. An unconditional cleanup step removes the profiles, temporary keychain and credential files. The browser submission job uses the `extension-publish` environment.

To verify signing without a store upload, run **iOS TestFlight and Apple signing** on `main`. Choose `ios` and enable `skip_upload` to validate the signed IPA. Choose `macos-safari` to export the signed installer. A manual Safari run never submits to the store.

### Idempotency & Safety Guarantees (`scripts/release_submit_stores.py`)
- Suzaku `0.1.1` and `0.1.2` are GitHub-only desktop fixes. The two Apple jobs read the state of `0.1.0` without uploading or editing either submission. The browser job leaves all three stores untouched, even if a submission receipt is missing. The `v0.1.3` tag skips all browser, Apple and Microsoft submission jobs in the release workflow. Later tags resume normal submissions.
- Each browser store receives the version in `extensions/browser/manifest.json`. Bump this version when shipping extension changes. A missing account is reported as skipped. A failed upload to one store still allows the other stores to run.
- The Suzaku `0.1.0` launch sent Clipper `0.2.1` to GitHub and Edge only. Suzaku `0.1.3` packages Clipper `0.2.2` for direct download. The next ordinary release uses the Clipper version in its own manifest.
- Later releases submit newer versions through each store’s normal submission process. Stores decide whether the new version supersedes a pending one. The workflow never cancels a review. If a store blocks the submission, the job reports the failure and can be retried once the store accepts updates.
- A version already submitted by hand can be recorded in the `extension-publish` environment with `CHROME_SUBMITTED_VERSION`, `FIREFOX_SUBMITTED_VERSION` or `EDGE_SUBMITTED_VERSION`. Only an exact match skips that store’s upload. Clear the matching entry before retrying a rejected manual submission with the same version. Generic conflicts, a pending review or a timeout alone cannot confirm that the intended version reached the store.
- **iOS & macOS Safari (`--target ios`, `--target macos-safari`):**
  1. Queries `asc versions list --app <app_id> --platform <platform> --paginate --output json` first. If `--version` already exists in a submitted or live state (`WAITING_FOR_REVIEW`, `IN_REVIEW`, `PENDING_DEVELOPER_RELEASE`, `PENDING_APPLE_RELEASE`, `READY_FOR_SALE`, `READY_FOR_DISTRIBUTION`, `PREORDER_READY_FOR_SALE`, `PROCESSING_FOR_APP_STORE`), exits `0` with an `already_submitted` receipt without disrupting active review.
  2. Reuses an existing editable version (`PREPARE_FOR_SUBMISSION`, `DEVELOPER_REJECTED`, `REJECTED`, `METADATA_REJECTED`, `INVALID_BINARY`) and sets `releaseType = AFTER_APPROVAL`, or creates the version with `asc versions create ... --release-type AFTER_APPROVAL`.
  3. Updates `en-US` `whatsNew` (from `--release-notes-file`, e.g. `fastlane/metadata/<platform>/en-US/release_notes.txt`) **only** when a prior live/approved version already exists in ASC, preventing HTTP `409` on initial releases.
  4. **iOS build:** runs `./scripts/deploy_testflight.sh --skip-js-checks --wait --app-id 6844010636` with the temporary signing keychain and resolves the `VALID` build ID via `asc builds list`.
  5. **macOS Safari build:** auto-increments `CURRENT_PROJECT_VERSION` above the highest existing ASC build for `6852240733`, runs `xcodebuild archive` with full code signing under `umask 022`, verifies `com.apple.security.app-sandbox = <true/>` on both `.app` and `.appex` via `codesign -d --entitlements :-`, exports a signed `.pkg` under `umask 022` with `installerSigningCertificate = "3rd Party Mac Developer Installer"` using a temporary non-interactive keychain (`umask 077`, populated from `MAC_INSTALLER_KEY_FILE` and `MAC_INSTALLER_PEM_FILE`, with `security set-key-partition-list -S apple-tool:,apple:,codesign:` and guaranteed `finally` cleanup restoring `login.keychain-db`), and uploads via `asc builds upload --pkg ... --wait`.
  6. Attaches the `VALID` build (`asc versions attach-build --version-id ... --build-id ...`), runs `asc validate` (aborting if any blocking error remains), submits via `asc review submit ... --confirm`, and writes a Markdown receipt to `$GITHUB_STEP_SUMMARY`.

### Local Dry-Run Verification (Zero Store API Calls)
```bash
python3 -B scripts/release_submit_stores.py --target extensions --dry-run
python3 -B scripts/release_submit_stores.py --target ios --version 0.1.0 --dry-run
python3 -B scripts/release_submit_stores.py --target macos-safari --version 0.1.0 --dry-run
```

---

## 8. Submission Log

| Date | Version (Build) | App | Release Type | Status | Notes |
| --- | --- | --- | --- | --- | --- |
| `2026-12-26` | `0.1.0` (40) | Suzaku for iOS and iPadOS | `AFTER_APPROVAL` | [Available on the App Store](https://apps.apple.com/app/id6844010636) | US price $3.99. |
| `2026-12-26` | `0.1.0` (3) | Suzaku Clipper for Safari on macOS | `AFTER_APPROVAL` | Submitted for review | Free standalone app with three screenshots. |
