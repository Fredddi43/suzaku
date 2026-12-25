# iOS App Store Connect — App Privacy Answers

**App:** Suzaku (`com.lipphardt.suzaku`, Share Extension `com.lipphardt.suzaku.share`, Safari Web Extension `com.lipphardt.suzaku.safari`)
**App Store Connect App ID:** `6844010636`
**Privacy Policy URL:** `https://fredddi43.github.io/suzaku/privacy.html`
**Last verified against source:** `2026-12-26`

> **Important:** App Store Connect has **no public REST API** for App Privacy answers or publishing them. You must enter these answers in **App Store Connect → App Privacy** (or via an authenticated ASC web session) and click **Publish**. Leaving App Privacy unpublished causes submission to fail with `409 / UNRESOLVED_ISSUES` (`errors[].meta.associatedErrors`: `"data usages not published"`).

---

## 1. Top-Level App Store Connect Questionnaire

| Question | Answer | Basis in Code |
| --- | --- | --- |
| **Privacy Policy URL** | `https://fredddi43.github.io/suzaku/privacy.html` | Matches `fastlane/metadata/ios/en-US/privacy_url.txt`. Must return HTTP `200` before submission. |
| **Do you or your third-party partners collect data from this app?** | **No, we do not collect data from this app** | Zero developer backend, zero user accounts, zero analytics/crash/advertising SDKs, zero IDFA/ATT usage, and compile-time exclusion of the optional funscript module (`mobile/scripts/funscript-gate.mjs` and `SUZAKU_INCLUDE_FUNSCRIPT=0` in `scripts/deploy_testflight.sh`). |

---

## 2. Category-by-Category Verification Matrix

Every Apple App Privacy data category is **Not Collected**:

| Apple App Privacy Category | Collected? | Linked to User? | Used for Tracking? | Verification Notes |
| --- | --- | --- | --- | --- |
| **Contact Info** (Name, Email, Phone, Address) | No | N/A | No | No account creation, sign-in, or support form inside the iOS app. |
| **Health & Fitness** | No | N/A | No | Not accessed. |
| **Financial Info** | No | N/A | No | One-time App Store purchase handled by Apple; no IAP, subscriptions, or payment SDKs. |
| **Location** | No | N/A | No | No CoreLocation usage or location entitlements. |
| **Sensitive Info** | No | N/A | No | Not accessed. |
| **Contacts** | No | N/A | No | No Contacts framework usage. |
| **User Content** (Photos, Videos, PDFs, Notes) | No | N/A | No | Files remain on-device or transfer directly between the user's iOS device and the user's own self-hosted Suzaku Desktop over local Wi-Fi or Tailscale. Nothing is transmitted to the developer or any third party. |
| **Browsing History** | No | N/A | No | Not accessed. |
| **Search History** | No | N/A | No | Searches run locally against the sample library or the user's own Suzaku Desktop; never sent to the developer. |
| **Identifiers** (User ID, Device ID, IDFA) | No | N/A | No | No IDFA / `ASIdentifierManager` / `ATTrackingManager`. Device identity headers (`mobile/src/ui/deviceIdentity.ts`) and local download IDs (`mobile/Modules/SuzakuNative/ios/Downloader.swift`) are sent only to the user's own paired Suzaku Desktop. |
| **Purchases** | No | N/A | No | No StoreKit purchases or subscriptions. |
| **Usage Data** (Product Interaction, Advertising Data) | No | N/A | No | No analytics, telemetry, or advertising SDKs (`mobile/package.json` contains only NitroUI, React, and app-local modules). |
| **Diagnostics** (Crash Data, Performance Data) | No | N/A | No | No crash-reporting SDK bundled in iOS builds (`docs/release/open-source-services.md` marks mobile Sentry as unbuilt/planned). Launch timing (`ProcessInfo.processInfo.systemUptime`) stays local. |
| **Other Data** | No | N/A | No | No third-party cloud service is contacted by App Store builds. The optional funscript plugin (which can talk to external device services) is blocked at bundle time by `mobile/scripts/funscript-gate.mjs` when `SUZAKU_INCLUDE_FUNSCRIPT` is unset or `0`. |

---

## 3. Privacy Manifests (`PrivacyInfo.xcprivacy`) Inventory

All three shipped iOS bundles declare `NSPrivacyTracking = false`, `NSPrivacyTrackingDomains = []`, and `NSPrivacyCollectedDataTypes = []`, and list only the exact Required Reason APIs used by their compiled code:

| Bundle / Target | Source Manifest | Required Reason API Category | Reason Code | Code Reference |
| --- | --- | --- | --- | --- |
| **Suzaku (`NitroUI.app`, `com.lipphardt.suzaku`)** | `mobile/ios/NitroUI/PrivacyInfo.xcprivacy` | `NSPrivacyAccessedAPICategoryDiskSpace` | `E174.1` | `mobile/Modules/SuzakuNative/ios/Catalog.swift` (`volumeAvailableCapacityKey` for offline cache budget) |
| **Suzaku (`NitroUI.app`, `com.lipphardt.suzaku`)** | `mobile/ios/NitroUI/PrivacyInfo.xcprivacy` | `NSPrivacyAccessedAPICategoryFileTimestamp` | `C617.1` | `mobile/ios/NitroUI/ShareStaging.swift` (`contentModificationDateKey` / `modificationDate` for stale App Group staging cleanup) |
| **Suzaku (`NitroUI.app`, `com.lipphardt.suzaku`)** | `mobile/ios/NitroUI/PrivacyInfo.xcprivacy` | `NSPrivacyAccessedAPICategorySystemBootTime` | `35F9.1` | `mobile/Modules/SuzakuNative/ios/HybridSuzakuNative.swift` & `Transfers.swift` (`ProcessInfo.processInfo.systemUptime` for launch timing) |
| **Suzaku (`NitroUI.app`, `com.lipphardt.suzaku`)** | `mobile/ios/NitroUI/PrivacyInfo.xcprivacy` | `NSPrivacyAccessedAPICategoryUserDefaults` | `CA92.1` | `mobile/Modules/SuzakuNative/ios/Downloader.swift` (`UserDefaults.standard` for app-local download identifier) |
| **Share Extension (`SuzakuShare.appex`, `com.lipphardt.suzaku.share`)** | `mobile/ios/SuzakuShare/PrivacyInfo.xcprivacy` | `NSPrivacyAccessedAPICategoryFileTimestamp` | `C617.1` | `mobile/ios/NitroUI/ShareStaging.swift` (compiled into `SuzakuShare` target; accesses `contentModificationDateKey` / `modificationDate` on `.share-*` staging directories inside App Group `group.com.lipphardt.suzaku`) |
| **Safari Web Extension (`SuzakuSafari.appex`, `com.lipphardt.suzaku.safari`)** | `mobile/ios/SuzakuSafari/PrivacyInfo.xcprivacy` | *(none — `NSPrivacyAccessedAPITypes = []`)* | — | `mobile/ios/SuzakuSafari/SafariWebExtensionHandler.swift` uses only `SafariServices` and `os.log` |

`SuzakuShare` does **not** use `UserDefaults`, disk-space queries, system boot time, or active keyboards. `SuzakuSafari` uses none of Apple's Required Reason APIs.

---

## 4. Pre-Submission Binary Verification

Source manifests do not prove the packaged IPA. Before attaching a build for App Review, verify **all three** manifests are present inside the exported `.ipa`:

```bash
unzip -l NitroUI.ipa | grep -E 'PrivacyInfo\.xcprivacy$'
```

Expected output must include all three:
- `Payload/NitroUI.app/PrivacyInfo.xcprivacy`
- `Payload/NitroUI.app/PlugIns/SuzakuShare.appex/PrivacyInfo.xcprivacy`
- `Payload/NitroUI.app/PlugIns/SuzakuSafari.appex/PrivacyInfo.xcprivacy`
