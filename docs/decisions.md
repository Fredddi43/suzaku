# Phoenix — design decisions (grilling log)

Settled with Fred during grilling. Newest round at the bottom.

## Round 1–2 (2026-12-04)

| # | Decision | Choice |
|---|---|---|
| D1 | Relationship to Eagle | Phoenix is a separate app. It keeps Eagle's file folder layout (`images/<ID>.info/`), but metadata, settings and indexes are in its own format. Eagle compatibility is **import/export only**. Features Eagle lacks are dropped on export. |
| D2 | Import mode | **Adopt in place.** No copying of originals; Suzaku adds its own data folder, `suzaku/`, at the library root (D45). |
| D3 | Metadata storage | **SQLite (WAL) is the source of truth**, plus an append-only operation log (undo, sync, audit). No per-item metadata files. |
| D4 | v1 scope | Eagle import, fast grid, search/filter, viewer, tags/folders/ratings, edits with undo, AI sidebar (tagging, change sets), background server, mobile remote browse + tag. Later (v1.x): Eagle export, smart folders, browser extension, web capture. |
| D5 | Desktop UI | **Rune** (`anomalyco/rune`, MIT, pinned `dev` rev `fa6790b3` with workspace `[patch.crates-io]` block) for macOS (Metal), Windows (DX12), and Linux (Vulkan + `CpuPainter` fallback), with `rune-kit` chrome, AccessKit accessibility, native IME, and headless `--snap`/`--tree`/`--script` verification. Planned custom virtualized grid viewport `(row_index: u32, sub_row_offset: f32)` for the 2M-item grid (avoiding `f32` scroll limits and 2M `String` keys in built-in `VirtualList`). Planned video path: `rune-media::Player` on macOS/Windows and FFmpeg→`NativeSurface` (+ `cpal`) on Linux and for exotic codecs. *(Updated 2026-12-04: replaces Iced.)* |
| D6 | Mobile UI | **NitroUI + our own native views**: grid (UICollectionView / RecyclerView + pinch), video player and image loader written as Nitro native views. Upstream them where possible. *(Confirmed 2026-12-04: Rune stays desktop-only.)* |
| D7 | Processes | **Headless daemon `phoenixd`** owns the DB, thumbnails, AI jobs and the remote endpoint. The Rune desktop app is a client over local IPC, with shared-memory thumbnails. Desktop, mobile, CLI, MCP and extension all use the same API. *(Status 2026-12-07: the desktop app does not use IPC yet. It opens the SQLite file directly next to phoenixd (WAL, no exclusive lock), and its edits bypass the op log and the daemon's in-memory index. Moving the desktop onto the daemon API is planned.)* |
| D8 | Remote access | **iroh** (QUIC P2P), QR pairing, a self-hostable relay binary (n0's paid relay optional), and direct HTTPS as a second transport in v1. |
| D9 | Mobile data | Disposable LRU cache (thumbnails and metadata, capped, wiped on unpair) **plus offline albums** (pinned folders). |

## Round 3 (2026-12-04)

| # | Decision | Choice |
|---|---|---|
| D10 | AI backfill | **Full pass on all items**: embeddings plus VLM captions and tags, run continuously in the background. Settings control speed and resources (GPU/CPU share, concurrency, schedule or idle-only). |
| D11 | Existing autotagger | **Port it as a built-in tagger pack** (ONNX inside phoenixd: WD v3, SigLIP2, PixAI, faces, calibrated vocabulary and thresholds), with chunked claim → score → write and tags provenance-stamped. The generic pack ships without any private tagger vocabulary. |
| D12 | AI autonomy | **A setting with all three modes**: propose → you apply; trusted auto-apply for non-destructive changes; always confirm. Undo is always available. |
| D13 | License | **AGPL-3.0**. |

## Round 4 (2026-12-04)

| # | Decision | Choice |
|---|---|---|
| D14 | Compute | **Local only, plus remote APIs.** AI runs on the phoenixd host or calls OpenAI-compatible and other remote endpoints. No phoenix-worker in v1. |
| D15 | Reference desktop host | Windows desktop with a discrete GPU adopting an existing `.library` in place. Windows is a first-class server platform. |
| D16 | Offline edits | **Queued ops**, replayed through the op log. Conflicts resolve per field, last writer wins, and they are shown in history and undoable. |
| D17 | History retention | **90 days** for undo and the op log (rolling). |

## Round 5 (2026-12-04)

| # | Decision | Choice |
|---|---|---|
| D18 | AI runtime | **Providers, plus local models run through llama.cpp.** ONNX Runtime serves the taggers and embeddings. Language and vision models go through a registry of providers (OpenAI, Anthropic, Gemini, OpenRouter, DeepSeek, OpenCode Zen and Go, Mistral, Groq, xAI, Together, Fireworks, Cerebras, Perplexity, Moonshot, Qwen, Zhipu, Azure OpenAI, Bedrock, Ollama, LM Studio, llama.cpp, vLLM, or any OpenAI-compatible URL). Local models are curated GGUF downloads from Hugging Face (default vision model: Qwen3-VL 8B, Q4_K_M) or a `.gguf` the user points at. llama.cpp is **not linked into the app**: Suzaku installs llama.cpp's own prebuilt `llama-server` on demand (one pinned release, sha256-checked; Vulkan, CUDA or CPU, Metal on a Mac) and runs it as a loopback child process. See `docs/architecture/ai-providers.md`. |
| D19 | Eagle export | **Chosen per export.** A separate destination can be updated in place after backing up its root metadata, or created with hardlinks or copies. The adopted library uses explicit outgoing sync (D38). |
| D20 | Tenancy | **Single library, single user** in v1. |
| D21 | Build order | **phoenixd + Rune desktop** first, then the NitroUI iOS app, then Android. |

## Round 6 (2026-12-04)

| # | Decision | Choice |
|---|---|---|
| D22 | Video | **Direct play** over range requests (faststart remux if needed), plus **on-the-fly HLS transcoding** (NVENC/QSV/VideoToolbox) when the codec or bandwidth requires it. No stored transcodes. |
| D23 | Trash | **Phoenix trash on the same volume, 30 days** (configurable), then purged. Deletes are part of change sets and undo. The purge and Empty Trash leave only Eagle's own trash alone (an Eagle item the sync mirrored into the trash, whose trash state the user never edited, and whose Eagle files are still there) — that is Eagle's to empty. An item the sync flagged missing (its Eagle folder is gone for good) is deleted with the rest after 30 days / on Empty Trash, and leaves a re-importable tombstone (schema v8) so it comes back if it ever reappears in Eagle. The Empty Trash dialog states the real number of items it deletes and how many stay. |
| D24 | Adding items (v1) | **Drag-drop, CLI import, watched inbox folders and mobile share-sheet upload**, with BLAKE3 dedupe on add. |
| D25 | v1 formats | **Images (incl. GIF/animated WebP/AVIF/HEIC) and video.** RAW/PSD/docs/audio/3D are later. Other files are stored and shown with a generic icon. |

## Round 7 (2026-12-04)

| # | Decision | Choice |
|---|---|---|
| D26 | Sidebar LLM | **A provider picked per task; nothing leaves the computer until the user adds and picks one.** Local models are the default. API keys live in the OS keychain (never the settings file, an export or a log). The sidebar chat model gets only ids, metadata and text; library images go only to the account chosen for the vision task, and the UI names its host when that is not this computer. The sidebar assistant calls the picked chat model with its library actions as tools (it can only propose changes, which the user applies); image descriptions call the picked vision model; the embeddings pick is recorded and unused. See `docs/architecture/ai-providers.md`. |
| D27 | Desktop OS | **Windows, macOS and Linux from the start**, with CI on each. Platform-specific code sits behind traits. |
| D28 | Mobile AI | **Full sidebar on mobile** (chat, change-set preview, apply/undo) plus a swipe review queue. |
| D29 | Visual direction | **Dark-first, content-forward**: near-black canvas, receding translucent chrome, one accent colour; light theme supported. |

## Round 8 (2026-12-04)

| # | Decision | Choice |
|---|---|---|
| D30 | Repo | GitHub `Fredddi43/phoenix`, **private now, public at v1**. Private tagger vocabularies never go in it. |
| D31 | Tickets | **None yet.** Use `docs/` and `.agents/HANDOFF.md` until the design is done. |
| D32 | Name | **Keep "Phoenix"** (binaries `phoenixd`, crates `phoenix-*`). Revisit before going public. |

Grilling done (2026-12-04). Next: UI drafts, shown to Fred before any code.

## Design round 3 (2026-12-04)

| # | Decision | Choice |
|---|---|---|
| D33 | Mobile focus | **The phone app is a media browser first**: grid, viewer, video, folders, search, plus **Assistant** as one of the bottom tabs (alongside Folders and Library, with a floating Search button). Manual tagging and the review deck are not mobile screens. Replaces the mobile half of D28 and narrows "mobile remote browse + tag" in D4 to browse + assistant. *(Updated 2026-12-05: Assistant promoted to a bottom tab.)* |
| D34 | Desktop browsing | **Dense, folder-driven browser**, replacing the round-3 media wall. The library is category → creator → set, so the main views are a creator's sets (cover cards with count, date, rating, unseen mark) and one set's items (uniform 2:3 grid, ~8 columns with docked inspector / ~10 full-width, adjustable via zoom slider). Navigation: folder tree with type-to-jump and creator avatars, Ctrl K search that also jumps to any creator or set, `[`/`]` for the previous/next set and Shift+`[`/`]` for the previous/next creator. Styling follows Muse with restrained **Liquid Glass** floating chrome (specular top rim, subtle translucent blur on floating toolbar capsules, set/creator nav pill, and palette pill — never overboard transparency on reading surfaces): content sits on a raised rounded panel beside a borderless sidebar, and the inspector is built from grouped cards. Dark and light themes. Strict compact type scale (3 sizes desktop, 4 sizes mobile; no tiny micro-text). The info panel follows the real Eagle data: preview over a soft ambient backdrop, a proportional palette strip, similar items, then name and format, then identity rows (performer, character, series, set, content rating) that link to related items, then tags grouped by their colour-coded tag group. AI suggestions appear inline as dashed chips with accept/reject, low-value groups fold into "Other", and a provenance line shows which tagger wrote them. Only that pill floats over the grid. Mockups: `docs/design/browse.html` and `docs/design/mobile.html`. |

## Round 9: commercial and legal (2026-12-07)

Fred may sell the app (at least the mobile version). These replace D8 (for v1), D13, D30 and D32 where they conflict. Nothing below is implemented yet unless marked.

| # | Decision | Choice |
|---|---|---|
| D35 | Product name | **Suzaku** (user-facing: app, store listing, window titles, tray, installer, binaries users see). On 2026-12-07 no app in the top 50 US App Store search results was named exactly that (one Japanese app has "Suzaku" inside a longer name); only reserving the name in App Store Connect settles it. Internal crate and repo names may stay `phoenix-*`. Replaces D32. |
| D36 | Bundle ID | **`com.lipphardt.suzaku`** for iOS and the Android `applicationId` (Fred, 2026-12-07, replacing his earlier `com.lipphardt.phoenix`). The iOS app's display name is Suzaku. The `phoenix://` pairing URL scheme, the Android `namespace` and internal module names stay until the full rebrand. |
| D37 | License | **Proprietary, all rights reserved.** Fred is the only author, so relicensing from AGPL-3.0 needs no one else's consent. Third-party dependency licenses still apply and need an audit. Replaces D13 and the "public at v1" half of D30. |
| D38 | Third-party libraries | **Name the application when choosing a source or destination.** Import and incoming sync open a source list. **Sync to Another App… → Eagle** previews changes and asks for confirmation before writing Eagle-format files. CLI users can preview with `sync-to-eagle --dry-run`. Ordinary library work leaves the other application’s data untouched. See [library storage and outgoing sync](design/library-storage-and-eagle-sync.md) and D45. |
| D39 | Mobile role | **Companion app.** It needs a paired desktop library and does not run without one, but works offline from its cache. Phone imports (Photos, Files, share sheet) upload to the desktop library and queue while offline. A built-in demo library lets App Review and new users try it unpaired. |
| D40 | Mobile offline cache | **Full searchable metadata index, thumbnails of recently viewed items, and full originals for pinned sets.** Not every thumbnail: about 45 GB at 1.5M items. Refines D9. |
| D41 | Remote access (v1) | **LAN discovery plus a manually entered address** (works over a private VPN / Tailscale). A relay or cloud sync comes later. Defers the relay half of D8. |
| D42 | Work order | **Desktop fixes first** (large library on Windows, i.e. the SQLite exclusive-lock fallback; the custom frameless title bar; icon size and centring polish), then the Suzaku rebrand and legal pass, then the App Store Connect record and TestFlight. |
| D43 | Image edits | **Non-destructive, per item.** Rotate, flip and crop in the viewer are stored in the Suzaku database (`item_edits`, schema v7: quarter-turns, a horizontal flip and a crop rectangle in source coordinates) and applied wherever the picture is decoded: the viewer, grid tiles, filmstrip, the inspector preview and Files exports. The original file is never written (an adopted Eagle library may still be in use by another app); "Save as new item" and "Export edited copy" render a new file and refuse to overwrite the original, never replace a file the person did not confirm in the save dialog (such names get ` (2)`, ` (3)`, …) and never write inside the adopted library or Suzaku's uploads folder. Edited copies carry the original's colour profile and EXIF (orientation reset to upright; EXIF is dropped when it embeds a preview picture that would no longer match). A Files export says when an edited item could only be copied unedited. If the saved edits cannot be read, editing and edited exports stop until a re-read succeeds (an unreadable table is never treated as "no edits"). Edits are undoable. Not yet applied: set/folder covers, duplicate tiles, and the grid cell shape (an edited tile is shown whole inside its original-shaped cell). |
| D44 | Plugin runner | **The Plugins button runs plugins; Settings → Plugins manages them.** A popover lists plugins with a panel (the Autotagger, any plugin that declares `RunnerPanel`); long-running plugin processes are *jobs* (one per plugin, live progress, log tail, pause/cancel/resume, restart recovery, the whole process tree ended on cancel or quit), separate from the 10-second hook timeout. The Autotagger edits the tagger's tuning in a validated overrides file with backups, never in its git-tracked vocabulary, and downloads its models with a resumable, sha256-checked downloader. Details: `docs/architecture/plugin-runner.md`. |
| D45 | Library storage | **The library carries its data.** Adopted libraries use `<library>/suzaku/` for uploads, staging, managed scripts, cover and thumbnail indexes, exports, sync records, backups and the database or its portable snapshot. Settings, credentials, model installations, player resume state and the fast tile cache stay on the machine. A database on a removable, spinning, network or unclassified drive defaults to local storage. Migrations verify copies before publishing the manifest and setting aside old files. Folder imports preserve the dropped root, nesting and empty folders. |
