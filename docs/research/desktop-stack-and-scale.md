# Phoenix: desktop stack and scaling to 2M items

Research date: 2026-12-04. Versions come from the crates.io API on that day unless noted otherwise.

Phoenix has no code yet. Every design statement below is a proposal, not a description of existing code.

> **Decision update (2026-12-04, D5):** Fred selected **Rune** ([`anomalyco/rune`](https://github.com/anomalyco/rune), MIT, verified at `dev` commit `fa6790b3`) for the desktop UI across macOS (native Metal), Windows (DX12), and Linux (Vulkan + `CpuPainter` fallback), superseding the Slint/egui recommendation below and the intermediate Iced pick. Mobile stays NitroUI + native views (D6).
>
> **Verified Rune fit & caveats (source-checked 2026-12-04):**
> - **Strengths:** Native GPU uber-quad renderer with squircles, Gaussian shadows, OKLab gradients, analytic springs (`rune-motion`), `El::backdrop_blur`, OS materials (`El::system_material`: macOS `NSGlassEffectView`/`NSVisualEffectView`, Windows 11 Mica/Acrylic, Linux Wayland blur), `rune-kit` components (`SplitView`, `Sidebar::virtual_rows`, `Tree` benchmarked at 50k nodes / ~0.4 ms p50, `TextInput` with `Mark::Pill` chips, `Markdown`, `Popover`, `Menu`, `Dialog`), AccessKit accessibility (macOS/Windows/Linux), native IME, native menus/tray/file dialogs/drag-drop/drag-out, and headless `--snap`/`--tree`/`--script` verification without a display server.
> - **2M-item grid caveat:** Built-in `El::virtual_grid`/`VirtualList` (`crates/rune/src/el/virtual_list.rs`) holds `Vec<String>` keys and `Vec<f32>` prefix sums, so at 2M items it hits `f32` scroll precision (~16.7M px) and unnecessary key allocation. Plan: use a custom virtualized grid viewport `(row_index: u32, sub_row_offset: f32)` + custom scrollbar + byte-budgeted LRU (via windowed Rune tiles/`Pixels` or a custom `Compositor<S>` pass). Built-in `Tree` and `virtual_grid` are planned for the 54k-folder sidebar and normal sets.
> - **Video caveat:** `rune-media::Player` (`crates/rune-media/src/video/mod.rs`) has built-in zero-copy backends on macOS (AVFoundation + `IOSurface`) and Windows (Media Foundation + D3D12 NV12 + WASAPI) plus Web, while Linux returns `unsupported`. `NativeSurface` works cross-platform (`IOSurface`, D3D shared textures, Linux `dmabuf`, or `push_bytes`), so Linux (and exotic codecs on all platforms) is planned to use our FFmpeg→`NativeSurface` + `cpal` path.
> - **Pre-release ergonomics:** Pin a `dev` git rev and copy Rune's root `[patch.crates-io]` block (currently 9 forked crates) into the workspace `Cargo.toml`. Upstream accepts issues rather than PRs.

**How to read the citations**
- **(secondary)**: the claim comes from a search digest or a third-party write-up, and the cited page was not opened directly.
- **(unverified)** or **(estimate)**: my inference or back-of-envelope arithmetic, not a measurement.
- Every untagged link was opened and read on the cited page.

---

## TL;DR

**Recommended stack**

| Layer | Pick | Fallback | Why (detail below) |
|---|---|---|---|
| Desktop UI chrome | **Slint 1.19** *(superseded — decided **Rune**, D5)* | **egui 0.38** | Historical research pick before Rune (see D5 update note above). Stable 1.x releases, AccessKit and IME already released, a declarative design language with live preview, and import of wgpu textures |
| Thumbnail grid and video surface | **Planned Rune path (D5):** custom virtualized grid viewport `(row_index: u32, sub_row_offset: f32)` over windowed Rune tiles/`Pixels` or a `Compositor<S>` pass; `rune-media::Player` on macOS/Windows and FFmpeg→`NativeSurface` (+ `cpal`) on Linux/exotic codecs | *(Superseded pre-Rune proposal: standalone wgpu texture-array renderer composited into Slint/egui)* | Keeps 2M-item scroll precision free of `f32` limits (B.1) while reusing Rune's native GPU and `NativeSurface` pipeline |
| Not chosen now | Tauri 2 webview (Linux GTK3 scrolling measured at about 60 fps on a 120 Hz monitor in one test; no control over decode or texture memory); GPUI (best design ceiling, but no crates.io release since 0.2.2 and accessibility not released). **Re-evaluate GPUI** once the standalone `zed-industries/gpui` release ships | | |
| Daemon process | Rust daemon on tokio, **axum 0.8** (HTTP/1.1 + HTTP/2), REST plus a binary body format (postcard or protobuf) | tonic or ConnectRPC if typed RPC becomes a requirement | Mature crates. h3 (HTTP/3) is still labelled "very experimental" |
| Durable index | **SQLite (WAL)** through rusqlite. One writer thread in the daemon. FTS5 for text | | The same lesson Hydrus, digiKam and Lightroom learned: one SQLite writer is enough. PhotoPrism's lock problems came from concurrent writers |
| Query engine | **In-memory columns plus roaring bitmaps** for tags, folders, type and colour bins. Each query result is materialized as a `Vec<u32>` of item ids | | Filtering, facet counts and random access by rank in milliseconds, with no keyset limits on scrollbar jumps |
| Thumbnails | Tiers: **T0** thumbhash (about 30 B, all in RAM), **T1** grid thumbnail about 320 px as WebP or JPEG, **T2** preview at 1440 px on demand. Packed into sharded blob files | | 2M separate thumbnail files would waste space and cost an open() each. SQLite measured small-blob reads 35% to 10x faster than separate files |
| Decoding | turbojpeg (libjpeg-turbo) with DCT-domain 1/2 to 1/8 scaling (zune-jpeg once its scaled decode is released), libvips for everything else, fast_image_resize, FFmpeg for video | | Each is the fastest option in its class, per the benchmarks below |
| Semantic search | SigLIP 2 (Apache-2.0) or OpenCLIP through **ort** (ONNX Runtime), with **usearch** HNSW at f16 or i8 | hnsw_rs (pure Rust), or brute force over i8 vectors | 2M × 768 × i8 is about 1.5 GB |
| Dedupe and colour | BLAKE3 for exact duplicates; image_hasher dHash or pHash (64-bit) with multi-index Hamming search; Eagle's own `palettes` converted to OKLab bins | | |
| Change tracking | macOS: FSEvents on the root. Windows: ReadDirectoryChangesW (subtree) plus the USN journal. Linux: a few inotify watches, mtime.json diffing and an idle stat sweep, with fanotify as an option | | 2M item folders exceed Linux's largest default inotify budget of 1,048,576 watches (raisable by root) |

**Performance targets.** These are targets and estimates, not measurements. Each must be verified by the first benchmark spike.

| Metric | Target | Basis |
|---|---|---|
| Cold index build (2M `metadata.json`, NVMe, 8 to 16 cores, warm OS cache not assumed) | **≤ 60 s** on Linux and macOS, **≤ 120 s** on Windows | (estimate) About 2M open+read+close calls in parallel with rayon, at roughly 20 to 50 µs each across 16 threads (about 3 to 6 s of I/O when the page cache is warm, much more when cold). Parsing about 2 to 3 GB of JSON with simd-json. Bulk SQLite insert of about 2M item rows plus about 20M tag rows is likely the biggest cost, so do it after the in-memory index is already serving. On Windows, file-open overhead and Defender scanning dominate (unverified) |
| Warm start (index persisted) to first grid frame | **< 1 s** | Load the column arrays and bitmaps by mmap or a bulk read, then reconcile in the background |
| Background reconcile after start | **< 30 s** | Journal replay on macOS and Windows. A `mtime.json` diff on Linux |
| Filter, sort and facet query p99 over 2M items | **< 20 ms** in memory; **< 50 ms** with FTS5 involved | Roaring AND/OR and cardinality operations are in the µs to ms range (estimate) |
| Semantic top-100 | **< 30 ms** HNSW; about 100 ms brute force on i8 (estimate) | |
| Frame budget at 120 Hz | **8.3 ms**. UI-thread work **< 4 ms**. No decoding on the UI thread. At most N (about 16 to 32) texture uploads per frame | 120 Hz arithmetic; [gpui-kit.com](https://gpui-kit.com/) also quotes "about 8.3 ms" |
| Thumbnail ready after scroll stops | **< 50 ms** from the RAM cache, **< 150 ms** from the disk blob store | |
| T1 generation throughput (JPEG sources, 16 cores) | **≥ 300 images/s**, so about 2 h for 2M images | (estimate) DCT-scaled decode plus an AVX2 resize of a few ms per image ([fast_image_resize](https://github.com/Cykooz/fast_image_resize)) |
| Daemon RAM for the 2M-item index, excluding vectors | **< 1.5 GB** | (estimate) Columns of about 64 MB, tag bitmaps of about 100 to 200 MB, FTS and SQLite page cache |

**Context.** Eagle officially recommends at most **250,000 files per library**, and about **500,000 on powerful machines** ([Eagle support](https://en.eagle.cool/support/article/how-much-storage-capacity-does-eagle-support)). Phoenix's target is 4 to 8 times what Eagle supports.

**Open decisions for the owner**
1. **Coexisting with Eagle.**
   - Option one: Phoenix is read-only while Eagle runs.
   - Option two: Phoenix writes `metadata.json`, `mtime.json` and `tags.json` concurrently with Eagle.
   - This drives the locking and conflict design, and whether we may add our own sidecar files (thumbnail tiers, hashes) inside the library or must keep them in a separate cache directory.
2. ~~**UI framework bet and licence.**~~ **Settled (D5 + D6, 2026-12-04):** **Rune** (`anomalyco/rune`, MIT, desktop-only across macOS/Windows/Linux; mobile stays NitroUI + native views; see decision update note above). *(Historical Slint/GPUI/egui comparison retained in Part A below.)*
3. **Thumbnail tier format and location.**
   - Format: WebP (smaller) or JPEG (fastest decode).
   - Size: T1 at about 256 px or about 320 px.
   - Whether to reuse Eagle's `_thumbnail.png` at all, which is slow to decode as PNG.
   - Where the 20 to 40 GB T1 store lives.
4. **Semantic search scope.**
   - Which model. The licence matters: SigLIP 2 is Apache-2.0, while MobileCLIP weights are under Apple's own terms of use.
   - Whether embedding requires a GPU or may take days on CPU.
   - Whether mobile clients ever compute embeddings.
5. **Linux change detection and the remote protocol.**
   - Change detection: accept a privileged fanotify helper, or rely on `mtime.json` plus sweeps.
   - Remote protocol: REST plus binary, or ConnectRPC/gRPC for the mobile clients.

---

## Part A: Rust desktop GUI stack

### A.1 Current versions and maturity (2026-12-04)

| Framework | Latest stable (crates.io) | Pre-release | Licence | Notes |
|---|---|---|---|---|
| Tauri | 2.13.0 (2026-11-28, [releases](https://github.com/tauri-apps/tauri/releases)) | 3.0.0-alpha.6 | Apache-2.0 OR MIT (crates.io) | v3 alpha adds a CEF (Chromium) runtime ([Tauri v3 CEF docs](https://v3.tauri.app/develop/cef/), secondary) |
| Dioxus | 0.7.10 | 0.8.0-alpha.4 | MIT OR Apache-2.0 (crates.io) | Desktop defaults to a webview. "Native" uses Blitz, still labelled work in progress ([0.7 blog](https://dioxuslabs.com/blog/release-070/)) |
| Slint | 1.19.1 (blog post 2026-11-16, [blog](https://slint.dev/blog)) | — | GPLv3, royalty-free (desktop, mobile, web), or commercial ([repo](https://github.com/slint-ui/slint)) | Stable 1.x line with roughly two-monthly releases |
| GPUI | 0.2.2 (published 2025-10-22, per community in [discussion #55271](https://github.com/zed-industries/zed/discussions/55271)) | none official | Apache-2.0 (a `LICENSE-APACHE` file sits in the [crate dir](https://github.com/zed-industries/zed/tree/main/crates/gpui)) | "still pre-1.0", "often breaking changes". A placeholder repo [zed-industries/gpui](https://github.com/zed-industries/gpui) says "See you in a few weeks." |
| gpui-component / gpui-kit | 0.12.0 (2026-11-30) | — | Apache-2.0 ([gpui-kit.com](https://gpui-kit.com/)) | Ships its own GPUI snapshot crates (`gpui-pre-*`) (secondary) |
| egui / eframe | 0.38.0 (2026-12-01, [releases](https://github.com/emilk/egui/releases)) | — | MIT/Apache-2.0 | About monthly releases. wgpu has been the default renderer since 0.34 ([CHANGELOG](https://github.com/emilk/egui/blob/main/CHANGELOG.md), secondary) |
| Iced | 0.14.0 (2025-12-07, [releases](https://github.com/iced-rs/iced/releases)) | — | MIT | No release in 12 months |
| Makepad | makepad-widgets 1.0.0 (2025-05-13) | — | MIT ([repo](https://github.com/makepad/makepad)) | README now says "AI-accelerated application and game development environment". No releases are tagged on GitHub |
| Freya | 0.5.4 | 0.6.0-alpha.3 | MIT (crates.io) | Skia-based, own reactive core since 0.4 (no Dioxus) ([0.4 post](https://freyaui.dev/posts/0.4), secondary). Effectively a single maintainer |
| Xilem / Masonry | 0.5.0 (2026-12-03) | — | Apache-2.0 (crates.io) | README calls it "An experimental Rust native UI framework" ([repo](https://github.com/linebender/xilem), secondary) |

**Third-party cross-check.** The [GoldStrikeArch Rust GUI ecosystem report](https://github.com/GoldStrikeArch/rust-gui-desktop-ecosystem-state) covers these frameworks with the same app built in each.
- It is third-party and dated July to August 2026, and it used older versions: Tauri 2.11.5, Slint 1.17.1, egui 0.35, gpui 0.2.2, iced 0.14, Xilem 0.4.
- It measured build size and time only. It has **no scroll, memory or image benchmarks**.
- The accessibility and IME notes in A.2 come from its [ecosystem map](https://github.com/GoldStrikeArch/rust-gui-desktop-ecosystem-state/blob/main/report/00-ecosystem-map.md).

**Platform support (desktop targets)**

| Framework | macOS | Windows | Linux | Mobile or web | Source |
|---|---|---|---|---|---|
| Tauri 2 | WKWebView | WebView2 | WebKitGTK (GTK3) | iOS, Android | Release notes mention Android and iOS features ([releases](https://github.com/tauri-apps/tauri/releases)) |
| Dioxus | webview / Blitz | webview / Blitz | webview / Blitz | iOS, Android, web | [0.7 blog](https://dioxuslabs.com/blog/release-070/) |
| Slint | ✓ | ✓ | ✓ | Android, iOS, WASM, embedded | [repo](https://github.com/slint-ui/slint) |
| GPUI | Metal | Win32 + DirectWrite | Wayland and/or X11 (also FreeBSD) | web crate exists (secondary) | [crate README](https://github.com/zed-industries/zed/tree/main/crates/gpui) |
| gpui-kit | ✓ | ✓ | ✓ | WebAssembly | [gpui-kit.com](https://gpui-kit.com/) |
| egui | ✓ | ✓ | ✓ | web (WASM), Android (unverified) | not verified on a page |
| Iced | ✓ | ✓ | ✓ (x11 and wayland flags) | web (unverified) | [CHANGELOG](https://docs.rs/crate/iced/latest/source/CHANGELOG.md), secondary |
| Makepad | Metal | DX11 | OpenGL | wasm/WebGL, iOS, Android, tvOS, Quest | [repo](https://github.com/makepad/makepad) |
| Freya | ✓ (unverified) | ✓ (unverified) | ✓ (unverified) | — | not verified |
| Xilem | ✓ (unverified) | ✓ (unverified) | ✓ (unverified) | Xilem Web | not verified |

### A.2 Capability matrix

| | Rendering | Large virtualized grid | GPU texture control | Video | Accessibility and IME | Theming and design | Hot reload | Real apps |
|---|---|---|---|---|---|---|---|---|
| **Tauri 2** | OS webview: WKWebView, WebView2, WebKitGTK (GTK3) | JavaScript virtualizer. Browser maximum element height caps the scroll extent (B.1) | None. The browser decides decoding and GPU residency | `<video>` uses the platform codecs (unverified per OS) | The browser's accessibility tree; IME inherited ([report](https://github.com/GoldStrikeArch/rust-gui-desktop-ecosystem-state/blob/main/report/00-ecosystem-map.md)) | Full CSS: best design freedom | Vite HMR for the frontend | Many. Spacedrive v2 uses Tauri 2 + React 19 (secondary) |
| **Dioxus (desktop / Blitz)** | Webview by default; Blitz renders on wgpu with Vello | Same as webview, or Blitz (not focused on performance) | Blitz: not documented | Webview `<video>`; Blitz: none found | Browser tree; Blitz has AccessKit ([0.7 blog](https://dioxuslabs.com/blog/release-070/)) | CSS | Subsecond hot-patching on desktop and mobile ([0.7 blog](https://dioxuslabs.com/blog/release-070/)) | Webview apps; Blitz is experimental |
| **Slint** | FemtoVG (GL or wgpu), Skia, software ([repo](https://github.com/slint-ui/slint)) | `ListView` instantiates only visible rows (unverified for 100k+ items) | `Image::try_from(wgpu::Texture)` behind an `unstable-wgpu-NN` feature. The feature is renamed for each wgpu major version ([`slint::Image` docs](https://docs.slint.dev/latest/docs/rust/slint/struct.Image): `TryFrom<Texture>` for wgpu 29 and 30, "may be removed or changed in future minor releases"; [PR #8278](https://github.com/slint-ui/slint/pull/8278), secondary). Renderer coverage and texture-format rules were not on the docs page (secondary: Rgba8Unorm with TEXTURE_BINDING and RENDER_ATTACHMENT) | Render or upload frames into a wgpu texture, then import it. The wgpu texture example names video frames as a use case (secondary) | AccessKit on by default for winit desktop; built-in IME (report) | `.slint` DSL with Fluent, Material 3 and Cupertino styles; live preview | Live preview for Rust and C++ (1.13 blog title, [blog](https://slint.dev/blog)) | Embedded and industrial apps ([madewithslint.com](https://madewithslint.com), not opened) |
| **GPUI (+ gpui-kit)** | Metal on macOS, DirectX on Windows, wgpu on Linux (report) | `uniform_list`. gpui-kit `VirtualList`/`Table`: "virtual scrolling … across hundreds of thousands of rows" ([gpui-kit.com](https://gpui-kit.com/)) | Images go through GPUI's sprite atlas. A zero-copy `surface()` exists **only on macOS** (CVPixelBuffer); the DirectX and wgpu renderers skip it (secondary: [gpui-video-player](https://github.com/cijiugechu/gpui-video-player), [discussion #64849](https://github.com/zed-industries/zed/discussions/64849)) | macOS zero-copy through surface; Linux and Windows go through the atlas (a bottleneck at 4K, secondary) | AccessKit merged 2026-05-27 but **unreleased**; Windows IME "rough" (report) | gpui-kit offers 75+ components and semantic theme tokens ([gpui-kit.com](https://gpui-kit.com/)). Zed shows the polish ceiling | None built in | Zed, Longbridge ([gpui-kit.com](https://gpui-kit.com/)) |
| **egui** | epaint on wgpu (default) or glow | `ScrollArea::show_rows` plus your own grid maths. One project at 1M images flagged **f32 scroll precision** (secondary: [nicti PR](https://github.com/jordanfelle/nicti/pull/315)) | Full: `TextureHandle` or wgpu paint callbacks. Avoid `ui.image(uri)` for galleries ([egui_jxl docs](https://docs.rs/egui-jxl/latest/egui_jxl/), secondary) | libmpv through glow (egui-sharkplayer and others, secondary). New **`EmbeddedView`** for native views such as video players and webviews (0.38, [release](https://github.com/emilk/egui/releases/tag/0.38.0)) | AccessKit since 0.20 (report); IME "much improved" in 0.34 ([CHANGELOG](https://github.com/emilk/egui/blob/main/CHANGELOG.md), secondary) | Immediate-mode look by default. Styling can be heavily customized, but top-class polish takes real effort (my judgement) | No official support (hot-lib-reloader exists, not verified) | Rerun, many tools |
| **Iced** | wgpu, with tiny-skia fallback | `grid` and `table` widgets; "concurrent image decoding and uploading" in 0.14 ([CHANGELOG](https://docs.rs/crate/iced/latest/source/CHANGELOG.md), secondary) | Shader widget gives direct wgpu access | wgpu shader; mpv through GL interop (tinystream, secondary) | IME in 0.14; **no AccessKit merged** (report) | Theme palette uses Oklch | Experimental `cargo hot` built on subsecond ([PR #3000](https://github.com/iced-rs/iced/pull/3000)) | COSMIC desktop (libcosmic) |
| **Makepad** | Own GPU shaders: Metal, DX11, GL, WebGL ([repo](https://github.com/makepad/makepad)) | Custom (unverified) | Shader-level | Not documented | Not mentioned in README | Shader-styled, striking visuals | Live design editing; "coding agents … hot-patch running apps" | Robrix, Moly, Moxin Studio (secondary) |
| **Freya** | Skia | Virtual scroll components (unverified) | Skia surfaces | Not documented | AccessKit (report) | Builder API | Not verified | Small apps |
| **Xilem** | Vello on wgpu, Parley text | Not verified | Not verified | None | AccessKit integrated and non-optional (report) | Early | No | Experimental |

### A.3 Webview (Tauri) vs native GPU UI for an image-heavy grid

No head-to-head benchmark of a webview against a native GPU renderer for an image grid was found. The case below is built from platform limits and bug reports.

**Evidence against the webview for the desktop grid**
- **Linux scroll appears capped at 60 fps (one measurement on one machine).**
  - Tauri 2 uses WebKitGTK's GTK3 port. One measurement: "GTK 3: 59 fps while scrolling" against "GTK 4: 125 fps" on a 120 Hz monitor ([blog, single machine](https://blog.crstian.me/en/post/2026-11-10-wails-vs-tauri-linux/)).
  - The GTK4 ports are open and unmerged: [wry PR #1767](https://github.com/tauri-apps/wry/pull/1767) (opened 2026-07-14) and [Tauri PR #14684](https://github.com/tauri-apps/tauri/pull/14684) (milestone 3.0).
  - Further WebKitGTK problems (secondary): uneven wheel events for virtualized lists ([wry #1948](https://github.com/tauri-apps/wry/issues/1948)); a silent software-render fallback; DMABuf renderer pitfalls.
- **Serving media.**
  - Base64 over IPC adds about 33% overhead plus JavaScript heap pressure. The asset protocol reads files on the event-loop thread, and large or remote files hang the app (secondary: [#7434](https://github.com/tauri-apps/tauri/issues/7434), [PR #16050](https://github.com/tauri-apps/tauri/pull/16050), merge status unknown).
  - One report measured a 148 MB GIF transferring at about 1.3 MB/s (secondary: [#4197](https://github.com/tauri-apps/tauri/issues/4197)).
  - Workaround: an async custom protocol or a local HTTP server.
- **Scroll extent.** Chromium caps element height at about **33,554,428 px** (secondary: [vlist PR #324](https://github.com/floor/vlist/pull/324), [react-virtualized #1178](https://github.com/bvaughn/react-virtualized/issues/1178)); WebKit's cap is believed similar (unverified). A grid of 2M items (about 55M px) exceeds it, so it needs a scaled or custom scrollbar. Firefox's lower 17,895,697 px cap matters only for a browser client, not for Tauri's webviews.
- **No control over decoding or texture residency.** The browser decides when to decode, how long to keep decoded bitmaps and when to evict GPU tiles. In a native renderer we can cap uploads per frame, keep a byte-budgeted LRU and pre-decode in scroll direction.
  - Every serious egui gallery converged on exactly this design (secondary: [nicti](https://github.com/jordanfelle/nicti/pull/315), [photon](https://github.com/bsg62/photon/pull/230), [ThumbLib](https://github.com/ndx-au/ThumbLib/issues/16)).
- **Bundling Chromium is not a cure-all.** CEF fixes the Linux engine at about 150 MB per app (blog above). Tauri's CEF runtime is alpha and only works with Tauri 3 alpha, and Linux and MSI packaging were broken as of this week (secondary: [#16702](https://github.com/tauri-apps/tauri/issues/16702)).

**Evidence for the webview**
- Design freedom (CSS), the largest component ecosystem, and hot module reload.
- `<video>` playback for free.
- WebView2 (Chromium) and WKWebView perform well on Windows and macOS; the Linux problems are specific to WebKitGTK GTK3.
- Spacedrive v2, a file explorer with grid views over a Rust daemon, chose Tauri 2 + React (secondary).
- Immich's web timeline was made "smooth even with 2 million assets" using month buckets (secondary: [discussion #9798](https://github.com/immich-app/immich/discussions/9798)). A browser grid is feasible when the data protocol is right.
- Immich still freezes the main thread for about 18 s when a single bucket holds 50k or more assets (secondary: [#28861](https://github.com/immich-app/immich/issues/28861)).

**Verdict.** For a desktop app whose main screen is a 120 Hz thumbnail wall over 2M items, a native GPU renderer gives deterministic frame pacing and memory control on all three OSes. The webview cannot give this on Linux today. A web UI stays useful for a browser client of the daemon, as Immich-style buckets.

### A.4 Video playback options for native UIs

- **libmpv render API**
  - Supports **OpenGL, Direct3D 11 and software (SW)**. There is no Vulkan or Metal render type, and the software renderer is "slow" ([render.h](https://raw.githubusercontent.com/mpv-player/mpv/master/include/mpv/render.h)).
  - With wgpu: on Windows, D3D11 shared textures (unverified interop); on macOS and Linux, GL interop or a CPU copy.
  - Projects doing this (secondary): egui+glow (dyplayer, OK Player); iced+wgpu through Vulkan↔GL external memory (tinystream); [mpv-engine](https://github.com/ophymx/mpv-engine), which exports frames to wgpu.
  - Crate: `libmpv2` 7.0.1 (the crate is LGPL-2.1 on crates.io). libmpv itself is GPL or LGPL depending on build options (unverified), so mind the licence.
- **FFmpeg decode → wgpu texture.**
  - ffmpeg-next 9.1.0 with hardware decode (VideoToolbox, D3D11VA, VA-API), then an NV12→RGB shader.
  - A CPU-copy path is simplest everywhere. Zero-copy is per-OS later: IOSurface→Metal, D3D11 shared handle, dmabuf→Vulkan.
  - gpui-kit's PR adds an FFmpeg-based player that uses CVPixelBuffer zero-copy on macOS (secondary: [gpui-kit #4234](https://github.com/longbridge/gpui-kit/pull/4234)).
- **Native view embedding.** egui 0.38 `EmbeddedView` can host a native player view (AVPlayerLayer, MediaFoundation, GStreamer sink) above or below the UI ([release](https://github.com/emilk/egui/releases/tag/0.38.0)).
- **Recommendation:**
  - In the grid, hover previews and animated GIF/WebP play through our own small decoder at thumbnail size.
  - The full viewer uses FFmpeg→wgpu with audio through cpal.
  - "Open in mpv" is the fallback for exotic codecs.

### A.5 Recommendation

Applied to Phoenix's needs:

| Criterion | Tauri 2 | Slint | egui | GPUI | Iced | Others |
|---|---|---|---|---|---|---|
| Direct texture upload control on all three OSes | ✗ | ✓ (unstable feature flag) | ✓ | ✗ (atlas only; surface on macOS only) | ✓ | ? |
| Cross-platform video path | ✓ (`<video>`) | ✓ (wgpu import) | ✓ (glow/mpv, EmbeddedView) | macOS only for zero-copy | ✓ | ✗ / ? |
| Accessibility and IME **released** | ✓ | ✓ | ✓ | ✗ (accessibility unreleased) | IME only | Makepad ?, Freya/Xilem partial |
| Dependable crates.io release line | ✓ | ✓ (1.x) | ✓ (monthly 0.x) | ✗ (0.2.2 from 2025; new release pending) | △ (yearly) | ✗ (Makepad stale 1.0, Xilem experimental) |
| 120 Hz on Linux | ✗ (GTK3, one measurement) | ✓ (unverified) | ✓ (unverified) | ✓ (unverified) | ✓ (unverified) | ? |
| Design ceiling (my judgement) | ★★★ | ★★ | ★ | ★★★ | ★★ | Makepad ★★★ |

> *Historical pre-Rune recommendation below — superseded by **Rune** (D5, 2026-12-04; see top note).*

On the four hard criteria, egui and Slint both pass, and egui passes without caveats (Slint's texture import is an unstable feature flag). **The tie-break is design: the "top-class design" requirement favours Slint's declarative styling and live preview over egui's immediate-mode look. That is a judgement, not a measurement.** If the spike shows Slint's imported-texture path costs frame time, swap primary and fallback.

- **Primary: Slint with a custom wgpu thumbnail-grid component.**
  - Slint carries the chrome: sidebar, inspector, tag editor, dialogs, text input with IME, and accessibility.
  - Phoenix's own renderer draws the grid into a wgpu texture that Slint composites through `Image::try_from(wgpu::Texture)`. The video viewer works the same way.
  - Risks:
    - The texture import API is "unstable" and tied to the wgpu major version.
    - There are known bugs around imported textures ([#15033](https://github.com/slint-ui/slint/issues/15033) fixed by [#15053](https://github.com/slint-ui/slint/pull/15053); [#14686](https://github.com/slint-ui/slint/issues/14686); all secondary).
    - Grid items drawn by our renderer do not appear in the accessibility tree. We must expose the focused item and its neighbours through an invisible Slint overlay (unverified approach).
- **Fallback: egui with the same wgpu grid**, if Slint's texture path or design system proves limiting.
  - egui has the best control, frequent releases and `EmbeddedView` for native video.
  - The cost is more design work to reach "top-class" polish.
- **Watch: GPUI.** Re-evaluate when all three ship: the standalone release ([announcement, secondary](https://alphasignal.ai/news/zed-breaks-gpui-out-of-its-editor-monorepo-into-a-standalone-rust-package)), AccessKit, and a cross-platform external-texture primitive. It has the best polish-to-effort ratio (Zed, gpui-kit).
- **First spike before committing:** render 2M fake items as a 120 Hz grid with the wgpu component inside both Slint and egui on all three OSes. Measure frame times, upload stalls and input latency.

---

## Part B: scaling to 2M items

### B.1 Index and query engine

**Query patterns**
- Filters: tag (AND, OR, NOT), folder (including subfolders), type or extension, colour, size, dimensions, date, rating.
- Full-text search on name, annotation and URL.
- Sorting by date added, modified, name, size, random or manual folder order.
- Facet counts: tags, types and folders within the current result.
- Windowed access for a virtualized grid, including **scrollbar jumps to an arbitrary rank**.

**Options**

| Engine | Fit | Evidence |
|---|---|---|
| **SQLite (WAL) + FTS5** | Durable store, ad hoc queries, FTS. Readers don't block the single writer | WAL: "readers do not block writers and a writer does not block readers … there can only be one writer at a time" ([wal.html](https://www.sqlite.org/wal.html)). Keep the WAL small with checkpoints in reader gaps (same page). Use **3.51.3+** to avoid the WAL-reset bug (same page). FTS5 options: trigram tokenizer for substring and LIKE search, contentless-delete tables, `detail=column/none` shrinks the index (743 → 340 → 134 MiB in their test) ([fts5.html](https://www.sqlite.org/fts5.html)) |
| redb 5.0.1 / LMDB (heed 0.23) | Pure key-value. Fast reads, but we would build every secondary index by hand | redb README: random reads 1.18M/s (redb) vs 1.59M/s (LMDB) vs 370K/s (SQLite); bulk load 608K keys/s ([redb](https://github.com/cberner/redb)). Good for a **blob store or id maps**, not as the query layer |
| DuckDB | Analytics. One read-write process, optimistic concurrency, many processes only when read-only ([concurrency](https://duckdb.org/docs/2.0/connect/concurrency.html)) | Poor fit for many small writes and point lookups. Possible for offline analytics exports |
| tantivy 0.27 | Ranked full-text, facets, fast fields, mmap, "<10ms" startup ([repo](https://github.com/quickwit-oss/tantivy)) | Worth it only if we need relevance ranking, fuzzy matching or stemming beyond FTS5. A second store to keep in sync |
| Roaring bitmaps (roaring 0.12.0) | In-memory set algebra for tags, folders, types, colour bins and ratings; cardinality gives facet counts | [roaring-rs](https://github.com/RoaringBitmap/roaring-rs), SIMD accelerated, paper arXiv 1402.6407 |

**Recommended design**
1. **Dense internal ids.** Map Eagle's 13-character ids to `u32` ids 0..N, which fit easily in 2M.
   - Every per-item attribute is stored as a column: `Vec<u32|u64|f32>` for dates, size, width, height, rating and type.
   - Strings are interned. Tags and folders are normalized to integer ids.
   - This is the same normalization Hydrus uses: `(tag_id, file_id)` pairs and `(tag_id, tag)` definitions ([Hydrus FAQ](https://hydrusnetwork.github.io/hydrus/faq.html)).
2. **One bitmap per tag, folder, type, colour bin and rating.**
   - A query is bitmap algebra; a facet count is `(result ∧ tag_bitmap).len()`.
   - Text predicates run in FTS5 (`SELECT rowid … MATCH`), and the rowids are turned into a bitmap.
3. **Sorting.**
   - Keep one presorted permutation per common sort key, as a 2M × 4 B = 8 MB `Vec<u32>` each (estimate).
   - Filter the permutation by the result bitmap to get a **materialized result `Vec<u32>`**: 8 MB worst case, built in about 10 ms (estimate).
   - Cache it per view or client, keyed by (query, index generation).
4. **Windowing.**
   - The desktop grid reads `result[offset..offset+n]` directly, so random access by rank is O(1) and **scrollbar jumps are free**. This is what keyset pagination cannot do: keyset needs a seek key, not a rank.
   - Remote clients get a result handle plus `(offset, len)` windows.
   - Keyset (`after=(sort_key,id)`) is only used for stable infinite feeds or exports.
   - For date-sorted views, also expose **bucket counts**, Immich-style `/timeline/buckets` (secondary: [Immich #28861](https://github.com/immich-app/immich/issues/28861)). Split oversized buckets: Immich froze for about 18 s on a 50k bucket.
5. **SQLite stays the durable source of the index.**
   - One writer thread in the daemon with `synchronous=NORMAL` and batched transactions; separate read connections.
   - The in-memory structures are rebuilt from SQLite at start, or persisted as a snapshot file that is mmapped for less than 1 s warm start.
   - Following Hydrus, split the files by role so that rebuildable caches are separate: client.db, client.master.db, client.mappings.db and client.caches.db, where caches can be regenerated ([Hydrus install docs](https://hydrusnetwork.github.io/hydrus/getting_started_installing.html), secondary).

**Scroll-extent warning for every framework.**
- 2M items at 8 columns and about 220 px row height is about 55M px.
- f32 represents integers exactly only up to 16,777,216. At 55M px the f32 step is 4 px, which causes jitter.
- Browsers cap at 17.9M px (Firefox) or 33.5M px (Chrome) (A.3).
- So the grid must track the scroll position as **(row index: u32, sub-row offset: f32)** and draw its own scrollbar.

### B.2 Cold build: indexing from 2M `metadata.json` files

**Layout facts**
- Each item lives in `images/<ID>.info/` with `metadata.json`, the original file and `<name>_thumbnail.png`.
- Root files: `metadata.json` (folders and smart folders), `tags.json` and `mtime.json` ([prinsss blog](https://prinsss.github.io/organize-images-with-eagle/), secondary; [eagle-wrapper PR](https://github.com/NatLee/eagle-wrapper/pull/1), secondary).
- Item fields include `id, name, size, btime, mtime, ext, tags, folders, url, annotation, modificationTime, width, height, noThumbnail, lastModified, palettes[{color:[r,g,b], ratio}]` ([Eagle API item/info](https://api.eagle.cool/item/info), secondary; [Plugin API Item](https://developer.eagle.cool/plugin-api/api/item), secondary).
- **`mtime.json` schema is not documented.** It is believed to map item id to mtime in ms (unverified). One Eagle 4.0 study observed delayed `mtime.json` updates (secondary: [eyrie-app PR #62](https://github.com/alessandrocaetanob/eyrie-app/pull/62)). **Do not rely on it as the only change log.**

**Pipeline**
1. `readdir(images/)` once to get about 2M entries; IDs come from the directory names. Do not list each `.info` directory: the metadata path is known from the ID.
   - Use `jwalk` or `ignore` only if needed. Both are current (jwalk 0.9.0, ignore 0.4.35).
2. A rayon pool of about 2 to 4 × the core count, sized for I/O.
   - Each task does open, read into a pooled buffer, then **simd-json** `to_borrowed_value`, which needs a mutable buffer and uses AVX2, SSE4.2 or NEON ([simd-json](https://github.com/simd-lite/simd-json)).
   - simd-json is a port of simdjson; its README gives no GB/s figures. Parsing will not be the bottleneck (estimate). sonic-rs 0.5.12 is an alternative.
3. Build the columns and bitmaps directly in memory **first**, so the UI is usable as soon as the scan ends.
4. Stream rows into SQLite in large transactions on the writer thread. FTS can be populated with external-content `rebuild` after the bulk load ([fts5.html](https://www.sqlite.org/fts5.html)).
5. Read the original file's `stat` lazily. It is not needed for the first frame.

**Expected bottlenecks**
- Per-file open and close: SQLite's own measurement shows `open()`/`close()` dominate small-file reads, with Windows the worst ([fasterthanfs](https://www.sqlite.org/fasterthanfs.html)).
- Windows Defender real-time scanning (unverified).
- HDDs: Hydrus reports file migration speeds of 3,000 to 5,000 files/s on NVMe and 100 to 500 files/s on HDD ([Hydrus migration](https://hydrusnetwork.github.io/hydrus/database_migration.html)), so cold indexing of 2M items from an HDD takes **hours, not seconds**.

### B.3 Keeping in sync

| OS | Mechanism | Limits | Plan |
|---|---|---|---|
| Linux | inotify | **Not recursive.** One watch per directory, and adding watches over big trees "can take a significant amount time". Queue overflow sets `IN_Q_OVERFLOW` and events are lost ([inotify(7)](https://man7.org/linux/man-pages/man7/inotify.7.html)). Since 5.11 the default `max_user_watches` is about 1% of RAM, clamped to [8192, **1,048,576**]; `max_queued_events` is 16384 ([kernel commit](https://github.com/torvalds/linux/commit/92890123749bafc317bbfacbe0a62ce08d78efb7), secondary) | 2M `.info` directories do **not** fit within the default watch budget (root can raise the sysctl, at a kernel-memory cost per watch, and adding 2M watches is slow). Watch `images/` (creation and deletion of `.info` directories) plus the root JSON files, and diff `mtime.json` when it changes. Add watches to recently touched items within a budget (for example 50k). Run an idle-time stat sweep: 2M `stat()` calls on metadata files, a few seconds to tens of seconds (estimate). Optional: **fanotify** filesystem marks with directory-entry events (Linux 5.1+) give race-free whole-tree monitoring ([fanotify(7)](https://man7.org/linux/man-pages/man7/fanotify.7.html)). The privilege requirement (believed CAP_SYS_ADMIN for mount and filesystem marks) is **unverified** |
| macOS | FSEvents | One stream covers a whole hierarchy. Events can be replayed from a stored event ID after restart. `MustScanSubDirs` means a rescan is needed (paraphrased from Apple's [FSEvents guide](https://developer.apple.com/library/archive/documentation/Darwin/Conceptual/FSEvents_ProgGuide/Introduction/Introduction.html); the overview page I opened only confirms hierarchy-level monitoring and "changed since a given event ID", so the rest is **unverified**) | One stream on the library root with file-level events. Persist the last event ID and replay at start |
| Windows | ReadDirectoryChangesW | `bWatchSubtree=TRUE` monitors the whole tree. On buffer overflow it returns zero bytes, and `ERROR_NOTIFY_ENUM_DIR` means "compute the changes by enumerating". Network buffers are limited to 64 KB ([MS docs](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-readdirectorychangesw)) | One recursive watch with a large buffer and fast draining. Use the **NTFS USN change journal** for changes while the daemon was off: it is volume-wide and persistent ([Change journals](https://learn.microsoft.com/en-us/windows/win32/fileio/change-journals)). Fall back to a sweep on non-NTFS volumes |

- **notify 9.0.0** wraps all three backends. It documents:
  - the inotify limits;
  - on macOS, FSEvents stream roots capped at `floor(RLIMIT_NOFILE/12)`;
  - "may fail to receive all events" for very large trees;
  - "Windows may emit no event for a directory rename or move";
  - no events on NFS ([docs](https://docs.rs/notify/latest/notify/)).
- Use notify on macOS and Windows, or the raw APIs, and **write a custom Linux strategy**.
- **Network shares:** never put the SQLite index on a network path; Hydrus warns that network file locking is "often faked" ([migration doc](https://hydrusnetwork.github.io/hydrus/database_migration.html)). For a library on a NAS, use polling or sweeps only.

### B.4 Thumbnails

**Generation**
- **JPEG:** decode with DCT-domain downscaling, where a 24 MP JPEG decoded at 1/8 is about 0.4 MP and the resize is nearly free.
  - **Today:** `turbojpeg` 1.5.1 (libjpeg-turbo) has `Decompressor::set_scaling_factor` ("downscaling … while decoding") ([docs](https://docs.rs/turbojpeg/latest/turbojpeg/)).
  - **Later:** zune-jpeg (pure Rust, "almost match libjpeg-turbo speeds") documents reduced-IDCT n/8 decoding on its `dev` branch README ([zune-jpeg dev](https://github.com/etemesi254/zune-image/tree/dev/crates/zune-jpeg)). The API (`JpegScale`) is **not** in the released 0.5.15 or 0.5.16-rc3 docs ([docs.rs 0.5.15](https://docs.rs/zune-jpeg/0.5.15/zune_jpeg/)), so it is unreleased.
- **Resize:** fast_image_resize 6.2.0.
  - On 4928×3279 → 852×567 RGB8 Lanczos3, single thread: **13.26 ms with AVX2**, against libvips at 16.07 ms and the `image` crate at 173.98 ms.
  - Bilinear: 3.53 ms ([README](https://github.com/Cykooz/fast_image_resize)).
- **Everything else** (HEIC, TIFF, PSD previews, RAW through libraw, SVG, PDF): libvips (bindings crate `libvips` 2.3.0).
  - The vips benchmark: 0.57 s and 94 MB, against ImageMagick at 4.41 s and 1.5 GB ([vips speed wiki](https://github.com/libvips/libvips/wiki/Speed-and-memory-use)).
  - libvips is a C dependency under LGPL (unverified); the Rust `libvips` bindings crate is MIT (crates.io).
- **Video:** FFmpeg (ffmpeg-next 9.1.0 bindings, or ffmpeg-sidecar 2.7.1 as a subprocess). Seek to about 10% and take one keyframe; optionally build a scrub strip for hover.
- **Reference point:** Immich uses sharp (libvips) and ffmpeg. Its defaults are a WebP thumbnail at 250 px (short edge) and quality 80, and a JPEG preview at 1440 px and quality 80, plus a thumbhash ([v1.117.0 notes](https://github.com/immich-app/immich/discussions/13135)).

**Tiers (proposal)**

| Tier | Size | Format | Storage | 2M total |
|---|---|---|---|---|
| T0 placeholder | about 30 B | thumbhash (the `thumbhash` crate is 0.1.0 from 2023: tiny, can be vendored) | In the index, all in RAM | about 60 MB |
| T1 grid | about 320 px long edge (open decision: 256 or 320) | WebP q75–80, or JPEG (fastest decode, every mobile OS) | Packed blob shards | about 15 KB each, about **30 GB** (estimate; Immich's 250 WebP is 14 to 27 KB, secondary from [homebase issue](https://github.com/homebase-id/chat-kmp/issues/2220)) |
| T2 preview | 1440 px | JPEG or WebP | Generated on demand, LRU-capped cache | Bounded by the cap |
| Original | — | as is | Eagle library | — |

- **Formats.** AVIF decodes noticeably slower than WebP and JPEG, and JPEG XL is slower still in recent Pillow tests (secondary, blog-quality: [go-tools](https://go-tools.org/blog/webp-vs-avif-vs-jpeg-image-format-guide), [21-breakincode](https://21-breakincode.com/en/writing/image-format-benchmark-webp-wins/)). For a tier decoded at about 1000 images/s during fast scrolling, choose **JPEG or WebP**, not AVIF or JXL. Mobile thin clients decode both natively.
- **Storage.**
  - SQLite's test with 100K blobs of 8 to 12 KB measured reads **35% faster** than separate files (up to about 10x on Windows with mmap) and **20% less disk** ([fasterthanfs](https://www.sqlite.org/fasterthanfs.html)).
  - Use about 256 shard files: SQLite blob DBs, or append-only pack files with an `(offset, len)` column in the index.
  - Hydrus spreads separate files over 256 folders and added a 4096-folder mode because huge folders slowed access ([migration doc](https://hydrusnetwork.github.io/hydrus/database_migration.html)). Lightroom keeps previews in a separate `Previews.lrdata` cache that grows to tens of GB ([Adobe](https://helpx.adobe.com/lightroom-classic/desktop/technical-support/performance-guidelines/optimize-performance-lightroom.html), secondary).
- **GPU formats (BC7, ASTC, KTX2).**
  - BC7 is 8 bpp: a 320×320 tile is about 100 KB, so 2M tiles is about **200 GB** on disk (arithmetic). Storing BC7 is not viable.
  - Basis Universal / KTX2 transcodes from a compact supercompressed form to BC7 or ASTC at runtime: ETC1S about 0.3 to 3 bpp, the new XUASTC about 0.3 to 5.7 bpp ([basis_universal](https://github.com/BinomialLLC/basis_universal)). That ties mobile clients to a Basis transcoder and adds encoder cost.
  - **Recommendation:** keep resident thumbnails as RGBA8 in a texture-array atlas (for example 2048² pages). About 1,000 resident 320 px tiles is about 400 MB of VRAM at RGBA8 (estimate). Use a byte-budgeted LRU with a limit on uploads per frame.
  - Revisit runtime BC7 encoding (`intel_tex_2`) only if VRAM becomes the constraint.

### B.5 Colour, dedupe and semantic search

- **Colour.**
  - Eagle already stores `palettes` with RGB and ratio per item (B.2 sources).
  - Convert to OKLab, quantize into about 64 to 128 bins, and keep one roaring bitmap per bin for filtering. Re-rank candidates by ΔE weighted by ratio.
  - For items without palettes, compute k-means on the T1 thumbnail.
- **Exact duplicates.** BLAKE3 1.8.9 (multi-GB/s, SIMD) over the originals. Hydrus keys everything by SHA-256 ([FAQ](https://hydrusnetwork.github.io/hydrus/faq.html)).
- **Near duplicates.**
  - `image_hasher` 3.1.1 supports aHash, dHash, pHash and Blockhash. It is a fork whose maintainer seeks co-maintainers ([qarmin/img_hash](https://github.com/qarmin/img_hash)), so it is a maintenance risk; the algorithms are small enough to vendor.
  - Store 64-bit hashes: 2M × 8 B = 16 MB.
  - Use **multi-index hashing** (split into four 16-bit chunks; Hamming ≤ 3 guarantees a chunk match) or a BK-tree.
- **Semantic search.**
  - **Models.** SigLIP 2 base/16-224 (about 0.4B parameters, **Apache-2.0**) ([HF card](https://huggingface.co/google/siglip2-base-patch16-224)). MobileCLIP2-S2 is 3.6 ms image latency on iPhone 12 Pro Max at 77.2% IN-1k, but the **weights are under Apple's terms of use** and the data is CC-BY-NC-ND ([ml-mobileclip](https://github.com/apple/ml-mobileclip)).
  - **Runtime.** `ort` 2.0.0-rc.15 (ONNX Runtime) with CoreML, DirectML or CUDA execution providers; Immich's ML also uses ONNX models (unverified detail). Alternatives: candle 0.11 (pure Rust), burn 0.22.
  - **Throughput (estimate, unverified).** A GPU or Apple Neural Engine manages hundreds of images/s; a CPU manages tens. 2M images take hours on GPU and about a day on CPU, so run it as a resumable background job.
  - **Vector memory for 2M items (arithmetic).** 512 is typical for ViT-B CLIP models; 768 is shown as the believed SigLIP 2 base width (unverified, not on the model card).

| dim | f32 | f16 | i8 | 1-bit |
|---|---|---|---|---|
| 512 | 4.1 GB | 2.0 GB | 1.0 GB | 128 MB |
| 768 | 6.1 GB | 3.1 GB | 1.5 GB | 192 MB |

  HNSW graph at M=16 adds about 2M × 32 links × 4 B, roughly 256 MB (estimate).

  - **Index options.**
    - **usearch 2.26.6**: Apache-2.0, Rust crate, i8/bf16/e4m3 by default (f16 in the full build). Indexes can be served as immutable read-only views on NVMe. Builds about 1.9x faster than FAISS HNSW with similar recall ([usearch](https://github.com/unum-cloud/usearch)).
    - **hnsw_rs 0.3.5**: pure Rust, filtering *during* search (so tag filters plus semantic search work together), dump and reload, mmap of the data part. sift1m: 15,000 req/s at recall@10 of 0.99 on a 24-core laptop ([hnswlib-rs](https://github.com/jean-pierreBoth/hnswlib-rs)).
    - **sqlite-vec 0.1.9**: "pre-v1, expect breaking changes". float, int8 and bit vectors. DiskANN and IVF source files exist but are **undocumented** ([sqlite-vec](https://github.com/asg017/sqlite-vec)). Brute force over 2M × 768 i8 (1.5 GB) means about 100 ms+ per query (estimate).
    - **LanceDB 0.42**: embedded, Arrow/Lance format, vector + FTS + SQL ([lancedb](https://github.com/lancedb/lancedb)). A heavy dependency for one feature.
    - **arroy 0.9** (Meilisearch, LMDB-based): an option if we adopt heed (not evaluated).
    - **Pick:** usearch with i8 (or f16), with a filtered fallback that intersects our bitmap with the top-k×m results. Choose hnsw_rs if a pure-Rust build matters.
  - Immich's lineage is Postgres with pgvecto.rs, migrated to **VectorChord** (pgvecto.rs dropped in v3) for speed, RAM and quality ([v1.133.0](https://github.com/immich-app/immich/releases/tag/v1.133.0), secondary). That confirms the vector layer gets swapped, so keep it behind a trait.

### B.6 Daemon server framework

- **axum 0.8.9** ([repo](https://github.com/tokio-rs/axum), not opened; version from crates.io) on hyper serves HTTP/1.1 and HTTP/2 (h2 through TLS ALPN; rustls) (unverified detail).
  - Item windows: binary bodies (postcard or protobuf), with JSON only for debugging.
  - Thumbnails: `GET /t/{tier}/{content-hash}` with `Cache-Control: immutable` so mobile caches are trivially correct.
  - A **batch thumbnail endpoint** (a framed stream of `(id, bytes)`) avoids hundreds of requests per screen on high-latency links.
  - Originals: HTTP Range requests for video seeking.
- **gRPC (tonic 0.14.9, [repo](https://github.com/hyperium/tonic), not opened).** Typed streaming, but browsers need grpc-web. **ConnectRPC** (`connectrpc` 0.9.1) serves Connect, gRPC and gRPC-web from one definition (crate seen on crates.io; maturity unverified).
- **HTTP/3.** The `h3` crate says it is "still very experimental … API could change"; WebTransport and datagram subcrates exist without status ([h3](https://github.com/hyperium/h3)). quinn 0.11.12 (QUIC, [repo](https://github.com/quinn-rs/quinn), not opened) is widely used (about 469M downloads on crates.io). Defer HTTP/3. Consider QUIC (quinn or iroh) only for P2P or NAT traversal later.
- **Push updates:** WebSocket or SSE with index-generation numbers, so clients invalidate cached windows.

### B.7 Lessons from other media managers

| Project | Store | Scale lessons |
|---|---|---|
| **Hydrus Network** | SQLite split into `client.db`, `client.master.db` (definitions), `client.mappings.db` (tag mappings, usually the largest and busiest) and `client.caches.db` (rebuildable, can take "ten or more hours" to regenerate) ([install docs](https://hydrusnetwork.github.io/hydrus/getting_started_installing.html), secondary) | <ul><li>Normalizes everything to integer ids and stores SHA-256 hashes as 32 raw bytes ([FAQ](https://hydrusnetwork.github.io/hydrus/faq.html)).</li><li>PTR sync brings "a couple billion mappings" (same).</li><li>Puts the DB and thumbnails on low-latency storage and originals on cheap disks.</li><li>Added 4096-folder file storage for huge clients ([migration](https://hydrusnetwork.github.io/hydrus/database_migration.html)).</li><li>Has no built-in result limits ("search for 300,000 files, the client will try to fetch that many"). Pages over 10,000 files make it lag ([reducing lag](https://hydrusnetwork.github.io/hydrus/reducing_lag.html)).</li><li>**Takeaway:** never materialize full item objects for a result. Keep only `u32` ids, and fetch metadata per visible window.</li></ul> |
| **Immich** | Postgres + VectorChord | <ul><li>Month time buckets: counts first, then per-bucket columnar payloads.</li><li>"Smooth even with 2 million assets", but the initial load took 2 to 3 s, and buckets of 50k+ assets freeze the browser (secondary: [#9798](https://github.com/immich-app/immich/discussions/9798), [#28861](https://github.com/immich-app/immich/issues/28861)).</li><li>An unindexed `date_trunc` query cost 152 ms against 28 ms at 200k assets (secondary: [PR #32434](https://github.com/immich-app/immich/pull/32434)).</li><li>The iOS client reloading the whole timeline at launch made 524k libraries unusable (secondary: [#24371](https://github.com/immich-app/immich/discussions/24371)).</li><li>**Takeaway:** the mobile client must persist a local index and sync deltas.</li></ul> |
| **digiKam** | SQLite (WAL) or MariaDB | Current docs: SQLite with WAL is fine below 500k items even on an HDD; long-time users report over 1M items with WAL (in the docs' HDD paragraph). MariaDB is recommended beyond that, and MySQL was dropped in 9.2 (secondary: [digiKam docs](https://docs.digikam.org/en/_sources/setup_application/database_settings.rst.txt)) |
| **PhotoPrism** | SQLite or MariaDB | "SQLite frequently locks its index so that other operations have to wait", which leads to timeouts during indexing. Recommends MariaDB for scale ([FAQ](https://docs.photoprism.app/getting-started/faq/)). **Takeaway (my interpretation):** the problem is concurrent access contending for locks. Phoenix avoids it with a single writer thread in one daemon process |
| **Lightroom Classic** | SQLite `.lrcat` + `Previews.lrdata` cache | Put the catalog and previews on SSD, keep them side by side, and use "Optimize Catalog" (VACUUM) periodically. Previews grow to tens of GB ([Adobe](https://helpx.adobe.com/lightroom-classic/desktop/technical-support/performance-guidelines/optimize-performance-lightroom.html), secondary) |
| **Eagle** | Per-item JSON files, Electron app | Official guidance: 250k items, or 500k on powerful machines; performance depends on the number of items, not their bytes ([support](https://en.eagle.cool/support/article/how-much-storage-capacity-does-eagle-support)) |
| **Spacedrive v2** | Rust daemon (JSON-RPC over sockets or WebSockets, per README) + Tauri 2 (secondary) | "Watchers keep names, sizes, timestamps … current, so opening a folder never rescans the disk" ([README](https://github.com/spacedriveapp/spacedrive/blob/main/README.md)). Its published performance numbers (for example "55 ms search on 1M") were **not** found in the README, so they are omitted |

---

## Sources not verified and things to check first

1. The real `mtime.json` schema, and whether Eagle updates it on every metadata edit. Test against a live library.
2. Privileges and kernel versions for fanotify `FAN_MARK_FILESYSTEM` with `FAN_REPORT_DFID_NAME`. See fanotify_init(2) and fanotify_mark(2), not opened.
3. Slint `ListView` with 2M rows, and the cost of an extra blit for an imported wgpu texture at 120 Hz.
4. A Windows cold-scan benchmark with Defender on and off.
5. Whether Tauri asset-protocol PR #16050 merged. This only matters if the webview is reconsidered.
6. GPUI standalone release contents and AccessKit status. Re-check in Q1 2027.
