# Mobile clients and remote access

Research for Phoenix: a Rust server on a home desktop hosts an Eagle-compatible library of about 2 million images and videos. iOS and Android apps are thin clients that keep no data of their own and browse, search and tag the library from anywhere.

- **Retrieved:** 2026-12-04. Version numbers and prices are as of that date.
- **Status:** Phoenix has no code yet. Everything written about Phoenix's behaviour below is a **proposal**.
- **Uncertainty markers:**
  - **[unverified]:** the primary source could not be read in full. The claim rests on a secondary source or on prior knowledge.
  - **[estimate]:** my own model, not from a source. Each one needs a measurement before it is relied on.

---

## TL;DR

### Recommended stack (proposal)

**1. Mobile UI: native grid plus a shared Rust core.**
- **Grid and viewer:** build these natively.
  - iOS: `UICollectionView` with prefetching.
  - Android: `RecyclerView` with `GridLayoutManager`, or Compose `LazyVerticalGrid`.
- **Other screens:** search, tags and settings can be native or React Native/Expo. The deciding factor is the team, not performance.
- **Shared code:** one Rust crate, bound with UniFFI (Swift and Kotlin), or with `uniffi-bindgen-react-native` if those screens use RN. It holds the transport, protocol, auth, cache and prefetch logic.
- **NitroUI:** do not build on it yet.
  - It is a brand-new framework from Margelo, not React Native. v0.1.0 shipped on 2026-12-01.
  - It has no native grid layout on Android.
  - It has no pinch recognizer and no video component.
  - With the shipped loader, remote images pass through JS `fetch` as ArrayBuffers.
  - Re-evaluate around mid-2027.

**2. Transport: iroh 1.x on both ends.**
- Each device dials the server by public key over QUIC.
- iroh hole-punches a direct path where it can, which iroh says works in roughly 9 of 10 network setups, and otherwise falls back to an encrypted relay.
- Users install no VPN and need no account.
- A second "direct URL" mode (plain HTTPS) serves LAN use and users who already run Tailscale or a reverse proxy.

**3. Pairing:**
- The desktop shows a QR code containing the server's iroh endpoint ticket and a one-time secret.
- The phone generates its own keypair and keeps it in the Keychain or Keystore. The server stores the phone's EndpointId as an authorized device.
- After that, the QUIC handshake itself is the mutual authentication. Each device can be revoked from the desktop.
- No passwords, no passkeys and no certificate authority are involved.

**4. Protocol:**
- One long-lived QUIC connection.
- A small binary RPC carries queries, tags and windowed batch thumbnail fetches.
- HTTP semantics, including Range requests and HLS, are used only where the platform players need them. These run through a loopback HTTP proxy inside the Rust core, so AVPlayer, ExoPlayer and the image loaders work unchanged.

**5. Thumbnails:**
- The server pre-generates WebP at two or three sizes. Proposed: 128, 256 and 512 px on the long edge.
- A ThumbHash placeholder (about 25 bytes) travels with every metadata row.
- AVIF is optional. JPEG XL is out, because Android has no platform decoder.

**6. Client cache:**
- An in-memory LRU, plus an optional bounded disk cache in the OS-purgeable cache directory.
- Nothing durable is stored.

### Open decisions for the owner

1. **Who pays for relays?**
   - n0's public relays are free but meant for "development and hobby use only".
   - Shared relays cost $19/month for 100 GB of egress, then $0.09/GB.
   - The alternatives are a self-hosted `iroh-relay` on a VPS, or each user configuring their own relay.
   - The default an open-source project ships with is a policy decision, and it bears on cost.
2. **UI technology for the screens other than the grid:**
   - Fully native: SwiftUI or UIKit plus Compose, two UI codebases.
   - RN/Expo shell with native grid and viewer modules: one JS codebase, plus native modules and a bridge.
   - Wait for NitroUI.
3. **Is an ephemeral disk cache allowed?**
   - "Stores no data" could mean memory only, or OS-purgeable disk cache allowed.
   - On cellular this decides whether scrolling back is free or costs bandwidth again.
4. **Video policy:**
   - Option A: stream originals with Range requests only, and refuse or download codecs the phone cannot play.
   - Option B: add on-the-fly HLS transcoding with ffmpeg on the desktop. This costs CPU and GPU, and brings complexity on the scale of Jellyfin.
5. **Fallback "direct URL" mode:** support plain HTTPS with a device token, for Tailscale or reverse-proxy users, in v1, or ship iroh-only first?

---

## Part A: Nitro / NitroUI and the mobile client

### A1. What nitro-ui.com actually is

nitro-ui.com is **NitroUI**, a new React-based native UI framework. It is **not React Native**, and it is not the Nitro Modules library itself, although it is built on Nitro.

- **What it does:**
  - Renders React to real UIKit views on iOS and Android views on Android, synchronously on the main thread.
  - Calls Swift and Kotlin through bindings that Nitro generates.
  - Lays out with Lynx Starlight by default, or Yoga.
  - Pre-compiles core packages with Static Hermes.
  - Sources: [README L22-25](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/README.md#L22-L25), [docs/index.mdx](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/docs/content/docs/index.mdx).
- **No CNG:** there is no Continuous Native Generation. The `ios` and `android` folders are checked in ([index.mdx](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/docs/content/docs/index.mdx)).
- **Relationship to React Native:**
  - Migrating from RN means replacing anything that "depend[s] on the React Native runtime".
  - Host components are imported from `nitro-ui-renderer`, not `react-native`.
  - RN or Expo packages that use native code do not carry over.
  - Source: [migrate-from-react-native.mdx](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/docs/content/docs/migrate-from-react-native.mdx).
  - **This rules out FlashList, LegendList, expo-image and react-native-video inside NitroUI.** They appear only under the RN/Expo alternative below.
- **Maintainers:**
  - Built by Margelo ([README](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/README.md)).
  - The site footer reads "Margelo & Callstack" ([site-shell.tsx L49](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/docs/components/site/site-shell.tsx#L49)).
  - Top contributors are mrousavy (345 commits) and hannojg (202) (GitHub contributors API, retrieved 2026-12-04).
- **License:** MIT ([repo](https://github.com/margelo/nitro-ui)).
- **Maturity:**
  - The repo was created 2026-09-16 and has about 1.6k stars.
  - Releases: alpha builds until v0.0.1-alpha.19, then **v0.1.0 on 2026-12-01**, v0.2.0 and v0.2.1 the same day, and **v0.3.0 on 2026-12-02** ([releases](https://github.com/margelo/nitro-ui/releases)).
  - It depends on `nitro-core` and `nitrogen` **`1.0.0-alpha.nightly.137`**, an unreleased Nitro v1 ([package.json L12-13](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/package.json#L12-L13)).
  - The stable Nitro Modules line for React Native is v0.37.2 ([margelo/nitro releases](https://github.com/margelo/nitro/releases)).
- **Platforms:**
  - **iOS:** deployment target 16.0 ([project.pbxproj L289](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/packages/nitro-ui-cli/ios/NitroUI.xcodeproj/project.pbxproj#L289)).
  - **Android:** minSdk 26 ([build.gradle.kts L13](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/packages/nitro-ui-cli/android/project/app/build.gradle.kts#L13)).
  - **Development:** iOS builds need an Apple Silicon Mac with Xcode 27 ([README L52](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/README.md#L52)).
- **Rendering model:**
  - React commits apply to native views synchronously on the main thread.
  - In a list, binding a recycled cell calls the React row renderer synchronously on the main thread.
  - The project's own performance guidance says that at 120 Hz "the entire frame has about 8.3 ms for binding, layout, and display work" ([nitro-ui-performance SKILL.md](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/packages/nitro-ui-cli/skills/nitro-ui-performance/SKILL.md)).
  - So a fling that brings 5-10 new cells into view must render 5-10 React subtrees inside one frame.
- **Native views and modules:**
  - Local modules are scaffolded with `bun run nitro-ui module X`. A `.nitro.ts` spec drives generated Swift and Kotlin bindings.
  - Nitro can also bind C++ ([native-modules.mdx L6](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/docs/content/docs/native-modules.mdx#L6)).
- **Navigation:**
  - `nitro-ui-navigation` uses React Navigation's router.
  - It presents screens with UIKit navigation controllers and AndroidX Fragments.
  - It has stack, tab and split navigators and shared-element transitions.
  - Source: [navigation/index.mdx L6](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/docs/content/docs/navigation/index.mdx#L6).
- **Lists:**
  - `List` is backed by `UICollectionView` on iOS and `RecyclerView` on Android, with typed renderers and recycling keys ([list.mdx L10](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/docs/content/docs/components/list.mdx#L10)).

### A2. Can NitroUI do a 2M-thumbnail grid at 120 fps with pinch-to-zoom columns?

Not today without significant native work. Findings from the source at commit `0317f91`:

| Need | NitroUI v0.3.0 status | Evidence |
| --- | --- | --- |
| Multi-column grid | **Android: no.** The list uses a hard-coded `LinearLayoutManager`, so it shows one item per row. **iOS: probably.** `UICollectionViewFlowLayout` honours per-item `width`, so fixed-width cells should wrap. **[unverified]**, not run. | [HybridListView.kt L23](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/packages/nitro-ui-renderer/android/src/main/java/com/margelo/nitro/renderer/HybridListView.kt#L23), [NativeListCollectionView.swift](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/packages/nitro-ui-renderer/Sources/NitroUIRenderer/Components/List/NativeListCollectionView.swift) |
| 2M items | Every `replaceData` builds the **full** descriptor array (`id: string, type, version, width?, height?`) in JS. Native then builds dictionaries keyed by id for all of them. There is no paged or lazy data source. | [ListView.nitro.ts L7-14](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/packages/nitro-ui-renderer/src/specs/ListView.nitro.ts#L7-L14), [NativeListSnapshot.swift](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/packages/nitro-ui-renderer/Sources/NitroUIRenderer/Components/List/NativeListSnapshot.swift), [ListDataSource.ts](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/packages/nitro-ui-renderer/src/components/List/ListDataSource.ts) |
| Pinch gesture | Only Tap, Pan and LongPress recognizers exist. A pinch would need a custom Nitro module. | [gestures.mdx L33-35](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/docs/content/docs/gestures.mdx#L33-L35) |
| Remote images | `Image` takes an `ImageLoader` whose `load()` returns bytes, or an already-created native `Image`. The shipped example web loader calls JS `fetch` and returns `arrayBuffer()`, so every thumbnail's bytes cross JS. Decoding happens natively at view size, with an in-memory cache (`allowCaching`). There is no SDWebImage, Coil or Glide equivalent. | [ImageLoader.nitro.ts L49](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/packages/nitro-ui-renderer/src/specs/Image/ImageLoader.nitro.ts#L49), [createWebImageLoader.ts](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/apps/example/src/createWebImageLoader.ts) |
| HTTP stack | **iOS:** `URLSession(configuration: .default)`. **Android:** embedded Cronet with HTTP/2, QUIC, Brotli and a 50 MB disk HTTP cache. | [HybridNetworking.swift L5](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/packages/nitro-networking/Sources/NitroUINetworking/HybridNetworking.swift#L5), [CronetTransport.kt L28-32](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/packages/nitro-networking/android/src/main/java/com/margelo/nitro/networking/CronetTransport.kt#L28-L32) |
| Video | No video component in the repo. A grep for AVPlayer, ExoPlayer, media3 and VideoView over the Swift, Kotlin, TS and MDX sources finds nothing. | repo grep at `0317f91` |
| Rust binding | `nitro-ffigen` generates Static Hermes FFI for selected C functions, but "struct values, buffers, callbacks... fail generation". For Rust, the realistic path is a Nitro C++ HybridObject over a C ABI (cbindgen or cxx), or Swift and Kotlin modules over UniFFI. | [nitro-ffigen README](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/packages/nitro-ffigen/README.md) |

**Row-chunking workaround:** each `List` row could be a `View` holding N images. This fakes a grid on Android, but it still falls short:
- Every column change rebuilds the full snapshot.
- Each row renders on the main thread.
- There is no animated relayout and no pinch recognizer.

**What could work in NitroUI:** write the whole grid as one native Nitro view.
- iOS: `UICollectionView` with a custom layout plus a pinch recognizer.
- Android: `RecyclerView` with `GridLayoutManager`, plus `ScaleGestureDetector`.
- The view takes a query handle and fetches thumbnails itself through the Rust core.

That is the same native work as the "native grid" recommendation, but done on top of a framework that is three days old.

### A3. Candidate list and image libraries (React Native / Expo only)

| Library | Version (2026-12-04) | Notes |
| --- | --- | --- |
| FlashList v2 | v2.3.3 ([releases](https://github.com/Shopify/flash-list/releases)) | Targets the RN New Architecture. No size estimates needed. Has a `masonry` prop ([v2 changes](https://shopify.github.io/flash-list/docs/v2-changes)) and `numColumns` grids ([usage](https://shopify.github.io/flash-list/docs/usage)). Recycling is JS-driven **[unverified]**. |
| Legend List | v3.9.2 ([repo](https://github.com/LegendApp/legend-list)) | "100% JS", no native module. `recycleItems` ([README](https://github.com/LegendApp/legend-list)). |
| expo-image | Expo SDK 58 ([expo package.json](https://github.com/expo/expo/blob/main/packages/expo/package.json)) | Built on SDWebImage and Glide. Decodes AVIF, HEIC and WebP. JXL is not listed. Has `cachePolicy` (`none`, `memory`, `disk`, `memory-disk`), `recyclingKey`, BlurHash and ThumbHash placeholders, `prefetch`, `priority`, `headers`, `allowDownscaling` ([docs](https://docs.expo.dev/versions/latest/sdk/image/)). |
| react-native-nitro-image | v0.15.2 ([repo](https://github.com/mrousavy/react-native-nitro-image)) | Nitro Views, New Architecture only. Web loading uses SDWebImage on iOS and Coil on Android, through the separate `react-native-nitro-web-image` package. Supports ThumbHash, `priority` and `preload` ([README](https://github.com/mrousavy/react-native-nitro-image)). |

**Assessment [estimate]:**
- All JS-driven lists, FlashList and Legend List included, compute layout and recycling in JS.
- A 2M-item grid with a fast fling and a scrubber jump, at 120 Hz, is a stress case for them.
- Pinch-to-change-columns needs an animated relayout, which JS lists do not provide natively.
- The safest RN design is therefore a **custom native grid component** (Nitro View or Expo Module) wrapping `UICollectionView` and `RecyclerView`, with images loaded natively.
- FlashList or Legend List would remain useful for normal lists: tags and search results.

### A4. Video playback options

- **Native:**
  - iOS: AVPlayer, which plays HLS. Progressive MP4 over byte ranges is assumed **[unverified]**.
  - Android: Media3 ExoPlayer.
  - Android's platform formats table lists H.264 and VP9 decoding everywhere, HEVC from 5.0 and AV1 from 10. The platform's built-in HLS support is MPEG-2 TS only ([Android supported formats](https://developer.android.com/media/platform/supported-formats)). ExoPlayer supports fMP4 HLS on its own **[unverified]**.
- **React Native:** react-native-video v6.20.0 is the stable line. v7.0.0-rc.0 (2026-11-30) is built on Nitro Modules and requires `react-native-nitro-modules >= 0.37.2`, the New Architecture and Xcode 16.4 or later ([README](https://github.com/TheWidlarzGroup/react-native-video)).
- **NitroUI:** you would write a Nitro view around `AVPlayerViewController` and the Media3 `PlayerView`.

### A5. Binding shared Rust code on device

- **UniFFI** (Mozilla, MPL-2.0, v0.33.0) generates Swift and Kotlin from Rust proc-macros ([repo](https://github.com/mozilla/uniffi-rs)).
  - iroh's own Swift and Kotlin bindings (`iroh-ffi`) are generated this way ([iroh Swift docs](https://docs.iroh.computer/languages/swift.md)).
- **uniffi-bindgen-react-native** (`ubrn`, 0.31.0-8) generates TypeScript plus JSI C++ and a Turbo Module from the same UniFFI annotations. It supports sync and async calls in both directions ([README](https://github.com/jhugman/uniffi-bindgen-react-native)).
- **Nitro / NitroUI:** use a Nitro C++ HybridObject that calls a C ABI exported by Rust, or wrap UniFFI's Swift and Kotlin output in Swift and Kotlin Nitro modules. `nitro-ffigen` is too limited (no buffers or callbacks) for a networking core (see A2).
- **Recommendation:** design the Rust core as a UniFFI library first. That keeps every UI option open: native, RN through `ubrn`, NitroUI through Swift and Kotlin wrappers, or Flutter **[unverified: flutter_rust_bridge or UniFFI-Dart not evaluated]**.

### A6. Alternatives compared

| Option | Grid at 2M / 120 fps / pinch | Video | Rust core | Maturity risk | Team cost |
| --- | --- | --- | --- | --- | --- |
| **Native (UIKit/SwiftUI + Compose/Views)** | Best. Platform grids, prefetch APIs ([UICollectionViewDataSourcePrefetching](https://developer.apple.com/documentation/uikit/uicollectionviewdatasourceprefetching)) and native pinch. | AVPlayer, ExoPlayer | UniFFI, first-class | Low | Two UI codebases |
| **RN/Expo (New Arch) + native grid module** | Good, provided the grid is native. Weak if the grid is JS. | react-native-video v6/v7 | `ubrn` | Low to medium | One JS codebase plus native modules |
| **NitroUI** | Grid must be native anyway (see A2). There is no Android grid today. | Build it yourself | Nitro C++ or Swift/Kotlin wrappers | **High** (v0.3.0, Nitro v1 alpha) | One codebase, few ecosystem packages |
| **Flutter** | Proven at scale: Immich's mobile app is Flutter 3.47.9 with a Drift SQLite store and the platform HTTP stacks (`cupertino_http`, `ok_http`) ([pubspec.yaml](https://github.com/immich-app/immich/blob/f1c4a8b15ca48a97c15d478780f1f22c6bbe07f9/mobile/pubspec.yaml)). It renders its own frames, not native views **[unverified here]**. | `native_video_player` fork in Immich | FFI or flutter_rust_bridge **[unverified]** | Low | One codebase, Dart |

**Recommendation:**
- Build the grid and viewer natively whatever the shell is.
- For a small team that wants one codebase, use an **Expo/RN shell + a native grid and viewer module + a UniFFI Rust core**.
- If the owner is comfortable with Swift and Kotlin, **go fully native**. The UI surface of a thin client is small (grid, viewer, search, tag editor, settings).
- Revisit NitroUI once it has an Android grid, a pinch recognizer, a stable Nitro v1 and a few months of releases.

---

## Part B: Remote access "from anywhere"

### B1. How existing self-hosted media servers do it

| Product | Remote-access model |
| --- | --- |
| **Immich** | No built-in relay. The docs list three options. **(1) VPN** (WireGuard or OpenVPN): needs an open router port. **(2) Tailscale:** installed on both ends, runs as root, paid with a free tier. **(3) Reverse proxy:** domain plus Let's Encrypt, or Cloudflare as a remote proxy. The docs warn: never forward port 2283 directly ([remote access guide](https://docs.immich.app/guides/remote-access/)). The mobile app supports **experimental** PKCS12 client certificates for mTLS ([i18n strings `client_cert_*`](https://github.com/immich-app/immich/blob/f1c4a8b15ca48a97c15d478780f1f22c6bbe07f9/i18n/en.json), [HttpClientManager.kt](https://github.com/immich-app/immich/blob/f1c4a8b15ca48a97c15d478780f1f22c6bbe07f9/mobile/android/app/src/main/kotlin/app/alextran/immich/core/HttpClientManager.kt)). |
| **Jellyfin** | Jellyfin is fully self-hosted, so the admin must expose it manually. Options: port forward (not recommended), reverse proxy, VPN, or a VPS reverse proxy ([networking](https://jellyfin.org/docs/general/post-install/networking/)). **Quick Connect:** a new device shows a 6-character code, and an already signed-in device approves it ([Quick Connect](https://jellyfin.org/docs/general/server/quick-connect/)). |
| **PhotoPrism** | Reverse proxy (preferred), built-in TLS (self-signed or custom), or automatic Let's Encrypt with a public domain and port 443 ([using HTTPS](https://docs.photoprism.app/getting-started/using-https/)). |
| **Syncthing** | Direct connections, with fallback to a public relay pool or self-hosted relays. Connections stay end-to-end encrypted. The relay sees IPs, device IDs and traffic volume ([relaying](https://docs.syncthing.net/users/relaying.html)). Device IDs derive from TLS certificates **[unverified: not on the fetched page]**. |
| **Plex** | Direct remote access via port forward or UPnP, with a fallback relay capped at **2 Mbps**. The relay is end-to-end encrypted when secure connections are on ([support article 216766168](https://support.plex.tv/articles/216766168-accessing-a-server-through-relay/)). **[unverified]:** the page returned 403, and these facts come from the search-result excerpt. The plex.direct per-server certificate scheme was not verified. |

**Lesson for Phoenix:**
- Every mature self-hosted product pushes networking onto the user (VPN, proxy, port forward) or runs a relay with a central account (Plex).
- iroh gives Syncthing and Plex-style "direct if possible, relay otherwise" without a central account. The identity is a key pair.

### B2. Options compared

| Option | User setup | Account / control plane | Mobile embedding | Cost / limits | Fit |
| --- | --- | --- | --- | --- | --- |
| **iroh** | None (QR pairing) | None. Dialing is by public key; address lookup uses Pkarr via DNS, DHT or mDNS ([address lookup](https://docs.iroh.computer/concepts/address-lookup.md)) | Rust crate. iOS and Android supported ([compatibility](https://docs.iroh.computer/compatibility.md)) | Relay egress only when hole-punching fails (see B3) | **Best** |
| **Tailscale, user-installed** | Install the Tailscale app on the phone and the desktop | Tailscale account, or Headscale | n/a; the OS VPN carries plain HTTPS | Personal plan is free and **non-commercial**, up to 6 users ([pricing](https://tailscale.com/pricing)) | Good as "bring your own network" via the direct URL mode |
| **Tailscale embedded** (tsnet / libtailscale / TailscaleKit) | Login URL or auth key per node ([tsnet](https://tailscale.com/kb/1244/tsnet)) | Requires a tailnet: Tailscale SaaS or [Headscale](https://github.com/juanfont/headscale) | **iOS/macOS only:** TailscaleKit Swift package "Non-apple swift builds are not supported" ([swift/README](https://github.com/tailscale/libtailscale/tree/main/swift)). Android would need its own gomobile build **[unverified]** | Distributing to many users points to OEM or sales ([pricing](https://tailscale.com/pricing)) | Poor for a default |
| **WireGuard** | Port forward plus DDNS, and install the WireGuard app | None | Userspace Rust `boringtun`; last release 2022 ([repo](https://github.com/cloudflare/boringtun)) | Free | Advanced users only |
| **Cloudflare Tunnel** | Cloudflare account; `cloudflared` on the desktop | Cloudflare | n/a (HTTPS) | Quick Tunnels: testing only, 200 in-flight requests, random hostname ([trycloudflare](https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/do-more-with-tunnels/trycloudflare/)). The CDN terms reserve the right to limit use of the CDN to "serve video or a disproportionate percentage of pictures, audio files, or other large files" without paid services ([service terms](https://www.cloudflare.com/service-specific-terms-application-services/)). **[unverified]** whether that clause covers Tunnel. TLS ends at Cloudflare's edge **[unverified for this setup]** | Poor for photo libraries |
| **ngrok** | Account | ngrok | n/a | Free: 1 GB/month out. Hobbyist: $10/month, 5 GB, then $0.10/GB ([pricing](https://ngrok.com/pricing)) | Poor |
| **Port forward + TLS** | Router configuration, DDNS, Let's Encrypt | None | n/a | Free. Fails behind CGNAT **[estimate: CGNAT is common on mobile and some ISPs]**. Exposes the server to the internet, which Immich and Jellyfin warn against | Advanced option only |

### B3. iroh in detail

- **What it is:** dial by public key. iroh hole-punches to a direct QUIC connection and falls back to relays. It uses `noq` for QUIC and provides "authenticated encryption, concurrent streams with stream priorities, a datagram transport" ([README](https://github.com/n0-computer/iroh)).
- **License:** MIT or Apache-2.0 ([repo](https://github.com/n0-computer/iroh)).
- **Maturity:**
  - **v1.0.0 on 2026-06-15**, then minor releases roughly monthly. **v1.6.0 on 2026-12-02** ([releases](https://github.com/n0-computer/iroh/releases)).
  - Policy: wire compatibility within a major version and with the previous major. Patch releases go only to the latest minor ([release policy](https://docs.iroh.computer/about/release-policy.md)).
- **NAT traversal:**
  - "Roughly 9 out of 10 network configurations allow a direct connection." Traversal is deterministic for a stable setup ([NAT traversal](https://docs.iroh.computer/concepts/nat-traversal.md)).
  - Relays are stateless and cannot read traffic ([relays](https://docs.iroh.computer/concepts/relays.md)).
- **Mobile:**
  - iOS and Android are supported ([compatibility](https://docs.iroh.computer/compatibility.md)).
  - FFI bindings exist for Swift and Kotlin, but **Android Kotlin requires building from source** ([Kotlin docs](https://docs.iroh.computer/languages/kotlin.md)).
  - iOS needs `-framework Network` ([Swift docs](https://docs.iroh.computer/languages/swift.md)).
  - The Kotlin docs warn that Android suspends background sockets, so foreground and background transitions must be treated as endpoint lifecycle events.
  - Phoenix would link the `iroh` Rust crate directly in its own UniFFI core, not `iroh-ffi`.
- **Relays and cost:**
  - **Public (n0):** free, rate-limited, no SLA, "development and hobby use only". The relay operator can see IPs and traffic volume ([public relays](https://docs.iroh.computer/iroh-services/relays/public.md)).
  - **Shared:** **$19/month**, 4 global relays, 10k concurrent connections, **100 GB egress then $0.09/GB**, a **5 MB/s** rate limit and API-key authentication ([shared relays](https://docs.iroh.computer/iroh-services/relays/shared.md)).
  - **Dedicated:** no rate limits ([rate limiting](https://docs.iroh.computer/relays/rate-limiting.md)).
  - **Self-hosted:** an `iroh-relay` binary or Docker image with automatic ACME TLS ([self-hosted](https://docs.iroh.computer/iroh-services/relays/self-hosted.md)). It needs a publicly reachable host, so a VPS, not the home desktop.
- **Auth hooks:** `EndpointHooks` can reject a connection after the QUIC/TLS handshake, using the remote endpoint ID and ALPN ([endpoint hooks](https://docs.iroh.computer/connecting/endpoint-hooks.md)). This is the allow-list for paired devices.
- **Tickets:** these pack the endpoint ID, relay URL and direct addresses, are suitable for QR codes, and contain IP addresses ([tickets](https://docs.iroh.computer/concepts/tickets.md)).
- **HTTP over iroh:**
  - `h3-iroh` in n0's experiments repo provides HTTP/3 over iroh, with optional axum integration, depending on `iroh = "1"` and `h3 0.0.8` ([Cargo.toml](https://github.com/n0-computer/iroh-experiments/blob/41ebc455678d7789459add9c2218d463bc74866a/h3-iroh/Cargo.toml)). It is **experimental**.
  - The third-party [Le-Maz/iroh-h3](https://github.com/Le-Maz/iroh-h3) has 23 stars.
- **Relay egress budget [estimate]:**
  - Assume about 10% of sessions are relayed, and a relayed user scrolls 2,000 thumbnails at about 12 KB each, which is 24 MB.
  - 100 GB covers about 4,000 such sessions a month.
  - Relayed video is the real cost driver: one 10-minute 720p HLS view at about 3 Mbit/s is about 225 MB.

### B4. Pairing and authentication design (proposal)

1. **Pair:**
   - The desktop UI shows a QR code: `phoenix://pair?t=<iroh EndpointTicket>&s=<32-byte one-time secret>&exp=<5 min>`.
   - The phone creates an iroh keypair, stored in the iOS Keychain or Android Keystore, which hold a credential and not library data.
   - The phone connects with a dedicated pairing ALPN and sends the secret plus a device name.
   - The server stores `(device EndpointId, name, scopes, created_at)` and burns the secret.
2. **Connect:**
   - The phone dials the server's EndpointId. iroh resolves the current address via Pkarr or DNS, or through the last-known relay.
   - The server's after-handshake hook (`EndpointHooks`) rejects any EndpointId that is not on the allow-list.
   - Both sides are proven by the QUIC/TLS handshake, which is effectively mutual TLS with raw public keys. No bearer token travels.
3. **Revoke:** delete the device on the desktop. Its next handshake is rejected.
4. **Alternative pairing without a camera:** use Jellyfin-style Quick Connect, where the phone shows a code and the desktop approves it ([Quick Connect](https://jellyfin.org/docs/general/server/quick-connect/)).
5. **Direct URL fallback mode (HTTPS):**
   - Use a per-device bearer token from the same pairing flow, over TLS.
   - mTLS with an imported PKCS12 works but has poor UX. Immich marks it experimental and allows import only before login.
6. **Passkeys:** not suitable as the primary mechanism.
   - Apple: "You need to have an associated domain with the [webcredentials] service type when making a registration or assertion request; otherwise, the request returns an error" ([Supporting passkeys](https://developer.apple.com/documentation/authenticationservices/supporting-passkeys)).
   - An app published by the Phoenix project can only declare domains the project controls, not each user's home server.
   - Android Credential Manager has a similar Digital Asset Links requirement **[unverified]**.
   - Passkeys might later protect a Phoenix-hosted web UI, but not raw device pairing.

### B5. Protocol for a thumbnail-heavy client

- **Transport:** one QUIC connection (iroh) per session.
  - Streams are independent, so a lost packet does not stall the other thumbnails, unlike HTTP/2 over TCP.
  - iroh supports stream priorities ([README](https://github.com/n0-computer/iroh)).
- **Control and metadata:** a compact binary RPC over QUIC.
  - For example n0's `irpc` ([RPC docs](https://docs.iroh.computer/protocols/rpc.md)), or a hand-rolled postcard or protobuf protocol.
  - gRPC is not recommended. It assumes HTTP/2 and adds tooling weight on mobile without a gain over QUIC streams **[estimate]**.
- **Windowed queries, not ID lists:**
  - The server keeps the ordering for a query and returns `count` plus time-bucket section headers for the scrubber.
  - The client asks for `items[i..i+n)` of `(query_id, version)`.
  - 2M items never cross the wire as a list.
- **Batched thumbnails:**
  - Request format: one request per visible window: `{query_id, range, tier}`.
  - Response format: a stream of length-prefixed `(item_id, bytes)` frames in viewport-centre-first order.
  - Cancellation: if the user flings past, reset the stream.
  - Cost: one round trip per window instead of per image.
- **Platform-player compatibility:**
  - The Rust core runs a loopback HTTP/1.1 server on `127.0.0.1:<random>`, with a per-launch secret in the path or a header.
  - It translates requests onto the iroh connection.
  - AVPlayer, ExoPlayer and SDWebImage, Coil or Glide-based loaders then work unchanged.
  - **[unverified]:** ATS treatment of loopback on iOS (`NSAllowsLocalNetworking`) and AVPlayer behaviour against a loopback origin. This needs a spike.
- **Direct URL mode:**
  - Plain HTTPS with HTTP/2 or HTTP/3.
  - iOS URLSession can attempt HTTP/3 on the first connection via `assumesHTTP3Capable` (iOS 14.5+). Otherwise it discovers HTTP/3 through Alt-Svc ([Apple docs](https://developer.apple.com/documentation/foundation/urlrequest/assumeshttp3capable)).
  - Android Cronet supports HTTP/2, HTTP/3 over QUIC, Brotli and request priorities ([Cronet](https://developer.android.com/develop/connectivity/cronet)).
- **Thumbnail formats:**

| Format | iOS | Android (platform `ImageDecoder`) | Verdict |
| --- | --- | --- | --- |
| JPEG | yes | yes | Fallback |
| WebP | yes **[unverified: native ImageIO since iOS 14]** | decode on Android 4.0+ | **Default for the grid** |
| AVIF | iOS 16 (Safari/WebKit statement) ([WebKit 16.0](https://webkit.org/blog/13152/webkit-features-in-safari-16-0/)). **[unverified]** for native ImageIO. expo-image bundles libdav1d ([expo-image](https://docs.expo.dev/versions/latest/sdk/image/)) | 8-bit decode on Android 12+ ([formats](https://developer.android.com/media/platform/supported-formats)) | Optional, smaller files. Decode cost to measure |
| JPEG XL | iOS 17 / macOS 14 ([WWDC23 10122](https://developer.apple.com/videos/play/wwdc2023/10122)) | **not in the platform table** | **Avoid** |

- **Thumbnail sizes [estimate]:**
  - A 3-column grid on a 393-pt-wide iPhone at 3x is about 390 px per cell. A 6-column grid is about 195 px. A 12-column grid is about 100 px.
  - Proposed tiers: **128 / 256 / 512 px** long edge, plus a **ThumbHash** in metadata.
  - Pinch-out from 3 to 12 columns reuses the cached 256 tier, downscaled, so no refetch is needed.
- **Video:**
  - Phones need originals served with HTTP Range requests ([RFC 9110 §14](https://www.rfc-editor.org/rfc/rfc9110#section-14)).
  - Android needs `moov` before `mdat` for progressive streaming ([formats](https://developer.android.com/media/platform/supported-formats)), so the server may have to faststart-remux.
  - Codecs the phone cannot play (ProRes, some AV1 on older devices, MKV containers) need on-the-fly HLS transcoding with ffmpeg ([Apple HLS authoring spec](https://developer.apple.com/documentation/http-live-streaming/hls-authoring-specification-for-apple-devices)). This is open decision 4.

### B6. Latency budget for a grid fling over cellular [estimate, needs a spike]

**Assumptions:**
- LTE RTT 40-80 ms, 5G 20-50 ms, plus 10-60 ms when relayed.
- Downlink 10-50 Mbit/s.
- 6-column grid with about 66 cells visible.
- WebP at 128 px is about 3 KB. At 256 px it is about 10 KB.

| Phase | Budget |
| --- | --- |
| Finger lifts, the client predicts the landing window from fling velocity | 0 ms (the native scroll view gives the target offset) |
| Metadata for the window (IDs and ThumbHash), one RPC | 1 RTT ≈ 50-120 ms. Prefetch ±3 screens to hide it |
| ThumbHash placeholders rendered | same frame as metadata |
| 128 px tier for 66 cells (≈200 KB) | ≈ 30-160 ms transfer |
| 256 px tier upgrade (≈660 KB) | ≈ 100-530 ms, centre first |
| Server side: read from a packed thumbnail store and send | under 5 ms per batch (SSD, pre-generated) |

**Implications:**
- During a fast fling, show only ThumbHash and do not request bytes.
- Request when velocity drops below a threshold, and for the predicted landing window.
- A scrubber jump into the middle of 2M items costs one metadata RTT plus one 128-tier batch, roughly 150-300 ms to a recognisable grid on LTE.

**Spike acceptance criteria:** on a mid-range Android and an iPhone over throttled LTE (100 ms RTT, 20 Mbit/s):
- 99th-percentile frame time under 8.3 ms during a fling.
- Placeholders visible in under 100 ms after a scrubber jump.
- 128-tier thumbnails visible within 300 ms.

### B7. Client caching under "stores no data"

- **Memory:** a decoded-bitmap LRU sized to roughly 3-5 screens per tier, plus an encoded-bytes LRU of about 50-100 MB.
- **Disk (open decision 3):** a bounded cache (for example 500 MB to 2 GB) in the platform cache directory (iOS `Caches/`, Android `cacheDir`). The OS may purge it, and it holds only re-derivable thumbnails, so it is not library data.
  - Comparable defaults: Cronet in NitroUI uses a 50 MB disk HTTP cache ([CronetTransport.kt L32](https://github.com/margelo/nitro-ui/blob/0317f9108804e85e263d2ee2db491dc226bc8b44/packages/nitro-networking/android/src/main/java/com/margelo/nitro/networking/CronetTransport.kt#L32)).
  - Glide in expo-image defaults to 250 MB ([expo-image](https://docs.expo.dev/versions/latest/sdk/image/)).
- **Keys:** use content-addressed keys (`item_id + thumbnail_version + tier`), so tag edits never invalidate images and changed thumbnails get new keys.
- **Never cached:** originals, metadata DB snapshots, search indexes. The client re-queries the server.

---

## Proposed spikes (in order)

1. **iroh mobile spike:**
   - A Rust core with the iroh endpoint plus a loopback HTTP proxy, inside a minimal iOS and Android app.
   - Measure direct-versus-relay rate on cellular, reconnect after backgrounding, and AVPlayer and ExoPlayer through loopback.
2. **Native grid spike:**
   - `UICollectionView` and `RecyclerView` (or Compose) over a synthetic 2M-item windowed source, with pinch-to-change-columns.
   - Use the acceptance criteria in B6.
3. **Thumbnail tier spike:**
   - Generate WebP and AVIF 128/256/512 from a sample of the Eagle library.
   - Measure size, server encode time and on-device decode time.

## Sources not fully verified

- Plex relay details: support page returned 403.
- Syncthing device IDs as certificate fingerprints.
- NitroUI grid wrapping on iOS: inferred from the code, not run.
- Loopback proxy: iOS ATS treatment and AVPlayer behaviour.
- AVPlayer progressive MP4 over byte ranges.
- FlashList v2 JS-driven recycling.
- Native ImageIO support for WebP and AVIF on iOS: the evidence is WebKit-level.
- Android passkey asset-links requirement.
- Embedding Tailscale on Android.
- Whether the Cloudflare CDN clause applies to Tunnel.
- ExoPlayer fMP4 HLS.
- Rust binding route for Flutter.
- All rows marked **[estimate]**.
