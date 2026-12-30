# Phoenix Parallel Implementation Plan (48 Narrow Tasks, 4 Waves)

> **Status:** Planned roadmap for building Phoenix from the Phase 0 workspace scaffold.
> Every task within a parallel sub-wave owns disjoint file paths so up to 8–14 tasks can run concurrently in isolated branches/worktrees without merge conflicts.

## Ground Rules (Every Task)

1. **Disjoint ownership:** Only edit files listed under **Owned paths** (plus new unit test files inside that crate). Do not modify root `Cargo.toml` or crate `Cargo.toml` files; all standard dependencies are pre-declared in Phase 0, and wave-specific heavy dependencies (e.g. ONNX Runtime, `iroh`, `criterion`) are landed by a single coordinator manifest-prep commit before that wave launches.
2. **Trait stability:** Implement the existing traits and types defined in `phoenix-core` and `phoenix-protocol` without breaking signatures.
3. **Acceptance gate:** Every task must pass `cargo fmt --all --check`, `cargo test -p <crate>`, and `cargo check -p <crate> --all-targets` with zero warnings (and `cargo clippy -p <crate> --all-targets -- -D warnings` where clippy is installed). No `todo!()` left in implemented code paths.
4. **Error handling:** Return typed `PhoenixError` variants; never panic on malformed user files or corrupt Eagle JSON.
5. **No secrets or real user paths:** Unit/integration tests use `tempfile::tempdir()` and synthetic fixtures only.

---

## Wave 1 — Core Storage, Indexing, Eagle, Media & Platform Watchers (16 Tasks)

Split into **Wave 1A (14 fully parallel tasks)** and **Wave 1B (2 integration tasks)** so Wave 1B builds on Wave 1A's merged code.

### Wave 1A (14 Parallel Tasks)

| ID | Crate | Title | Owned Paths | Complexity | Acceptance Check |
| --- | --- | --- | --- | --- | --- |
| **W1-01** | `phoenix-db` | Item CRUD, batched upsert (10k/tx), 30-day trash purge & trigram FTS5 | `crates/phoenix-db/src/items.rs` | standard | `cargo test -p phoenix-db items` (batch upsert 10k items, get, trash/purge, Latin+CJK FTS5) |
| **W1-02** | `phoenix-db` | Folder hierarchy CRUD, subtree query, cover & counts | `crates/phoenix-db/src/folders.rs` | standard | `cargo test -p phoenix-db folders` (nested folders, counts, pin, cover fallback, `eagle_extra_json`) |
| **W1-03** | `phoenix-db` | Tags, tag groups, provenance & suggested-tag acceptance | `crates/phoenix-db/src/tags.rs` | standard | `cargo test -p phoenix-db tags` (provenance preserved, accept/reject suggested tags) |
| **W1-04** | `phoenix-db` | ChangeSet executor, 90-day `op_log`, atomic undo & orphan prune | `crates/phoenix-db/src/op_log.rs` | complex | `cargo test -p phoenix-db op_log` (apply + inverse + atomic undo + 90-day prune incl. `change_sets`) |
| **W1-05** | `phoenix-index` | SoA `ColumnStore` builder, mutation updates & memory bounds | `crates/phoenix-index/src/columns.rs` | standard | `cargo test -p phoenix-index columns` (insert/update/delete dense IDs, `name_lower`, 100k row smoke) |
| **W1-06** | `phoenix-index` | `BitmapStore` builders, recursive folder union & incremental remove/update | `crates/phoenix-index/src/bitmaps.rs` | standard | `cargo test -p phoenix-index bitmaps` (normalized ext, clamped ratings, recursive folder bitmaps) |
| **W1-07** | `phoenix-index` | `PresortedOrders` incremental maintenance + seeded shuffle & manual order | `crates/phoenix-index/src/sort.rs` | complex | `cargo test -p phoenix-index sort` (all 7 `SortKey`s + `Asc`/`Desc` + seeded `Random` + `ManualFolderOrder`) |
| **W1-09** | `phoenix-eagle` | Streaming parallel `images/<ID>.info/` scanner & asset resolver | `crates/phoenix-eagle/src/scanner.rs` | standard | `cargo test -p phoenix-eagle scanner` (handles missing/corrupt dirs, progress counts) |
| **W1-10** | `phoenix-eagle` | Tolerance-first item parser & `EagleItemMetadata -> Item` mapper | `crates/phoenix-eagle/src/parser.rs` | standard | `cargo test -p phoenix-eagle parser` (missing fields, malformed UTF-8, `duration_ms()`, `extra`, palettes) |
| **W1-11** | `phoenix-eagle` | Root `metadata.json` folder tree, smart folders & tag-group flattener | `crates/phoenix-eagle/src/root_meta.rs` | standard | `cargo test -p phoenix-eagle root_meta` (nested 5-level tree, tag groups, cover IDs, `extra`) |
| **W1-13** | `phoenix-media` | Exact OKLab conversion, 128-bin quantizer & k-means palette extractor | `crates/phoenix-media/src/palette.rs` | standard | `cargo test -p phoenix-media palette` (exact Björn Ottosson OKLab, normalized ratios) |
| **W1-14** | `phoenix-media` | 64-bit DCT perceptual hash + BLAKE3 exact/near dedupe clustering | `crates/phoenix-media/src/hash.rs` | standard | `cargo test -p phoenix-media hash` (resized/recompressed distance <= 4, MIH scale & remove) |
| **W1-15** | `phoenix-media` | Tiered thumbnail pack store (`T0` ThumbHash, `T1` 256px sharded, `T2` LRU) + decode | `crates/phoenix-media/src/thumb_store.rs`, `crates/phoenix-media/src/decode.rs` | complex | `cargo test -p phoenix-media` (atomic write, LRU eviction under budget, PNG/JPEG/WebP decode/resize) |
| **W1-16** | `phoenix-media`, `phoenix-watch` | FFmpeg video probe/poster/faststart/HLS + cross-platform debounced watcher | `crates/phoenix-media/src/video.rs`, `crates/phoenix-watch/src/{lib,linux,macos,windows}.rs` | standard | `cargo test -p phoenix-media video && cargo test -p phoenix-watch` (graceful missing-ffmpeg + debounce queue) |

### Wave 1B (2 Integration Tasks — after Wave 1A merges)

| ID | Crate | Title | Owned Paths | Complexity | Acceptance Check |
| --- | --- | --- | --- | --- | --- |
| **W1-08** | `phoenix-index` | Full `LibraryIndex` incremental apply, bulk build from `Item` slice & query perf | `crates/phoenix-index/src/index.rs`, `crates/phoenix-index/src/snapshot.rs` | complex | `cargo test -p phoenix-index` (100k synthetic items filter+sort < 15ms, epoch bumps) |
| **W1-12** | `phoenix-eagle` | Eagle library exporter (`InPlaceWithBackup`, `NewFolderHardlink`, `NewFolderCopy`) | `crates/phoenix-eagle/src/exporter.rs` | standard | `cargo test -p phoenix-eagle exporter` (round-trip adopt -> export -> re-adopt parity using W1-09/10/11) |

---

## Wave 2 — AI Pipeline, Remote Access, Daemon, CLI & Mobile Core (12 Tasks)

Depends on Wave 1 merged into `main` (plus optional coordinator manifest-prep if native `ort`/`iroh` crates are added).

| ID | Crate | Title | Owned Paths | Complexity | Acceptance Check |
| --- | --- | --- | --- | --- | --- |
| **W2-01** | `phoenix-ai` | Local tagger runner + tag-pack manifest loader & CSV vocabulary parser | `crates/phoenix-ai/src/tagger.rs` | complex | `cargo test -p phoenix-ai tagger` (mock runtime + WD3/Camie threshold/category mapping) |
| **W2-02** | `phoenix-ai` | SigLIP2 embedding store & cosine/HNSW nearest-neighbour search | `crates/phoenix-ai/src/embeddings.rs` | complex | `cargo test -p phoenix-ai embeddings` (10k float vectors top-k recall + persistence) |
| **W2-03** | `phoenix-ai` | OpenAI-compatible VLM & sidebar LLM HTTP client + tool schema | `crates/phoenix-ai/src/llm.rs` | standard | `cargo test -p phoenix-ai llm` (local loopback mock HTTP server & error handling) |
| **W2-04** | `phoenix-ai` | Natural-language query & action planner -> validated `ChangeSet` | `crates/phoenix-ai/src/planner.rs` | standard | `cargo test -p phoenix-ai planner` (autonomy gating, destructive ops always confirm) |
| **W2-05** | `phoenix-ai` | Priority backfill scheduler (`ViewportNow` > `CurrentFolder` > `Idle`) | `crates/phoenix-ai/src/scheduler.rs` | standard | `cargo test -p phoenix-ai scheduler` (priority preemption, checkpoint resume, retry cap) |
| **W2-06** | `phoenix-remote` | Remote QUIC endpoint wrapper, Ed25519 allowlist & revocation | `crates/phoenix-remote/src/endpoint.rs` | complex | `cargo test -p phoenix-remote endpoint` (allowlist enforcement, revoke rejects reconnect) |
| **W2-07** | `phoenix-remote` | Pairing ticket minting, expiry enforcement, QR payload & challenge | `crates/phoenix-remote/src/pairing.rs` | standard | `cargo test -p phoenix-remote pairing` (expired/replayed token rejected) |
| **W2-08** | `phoenix-remote` | HTTPS fallback client/auth middleware + loopback Range video proxy | `crates/phoenix-remote/src/https.rs`, `crates/phoenix-remote/src/proxy.rs` | standard | `cargo test -p phoenix-remote` (HTTP 206 byte-range streaming + token verification) |
| **W2-09** | `phoenixd` | Daemon state hydration (`phoenix-db` -> `phoenix-index`), Eagle adopt & live apply | `crates/phoenixd/src/state.rs` | complex | `cargo test -p phoenixd state` (load DB -> index, apply/undo ChangeSet updates both + bumps epoch) |
| **W2-10** | `phoenixd` | Full HTTP/RPC (`/rpc`, `/thumbs`, `/events`) + local IPC server | `crates/phoenixd/src/http.rs`, `crates/phoenixd/src/ipc.rs` | complex | `cargo test -p phoenixd` (all `RpcRequest` variants over HTTP + Unix socket) |
| **W2-11** | `phoenixd` | MCP tool dispatcher (search, tag, organize, dedupe, propose ChangeSet) | `crates/phoenixd/src/mcp.rs` | standard | `cargo test -p phoenixd mcp` (schema validation + read/propose-only safety) |
| **W2-12** | `phoenix-cli`, `phoenix-mobile-core` | Full CLI subcommands + mobile client, LRU cache & offline op queue replay | `crates/phoenix-cli/src/main.rs`, `crates/phoenix-mobile-core/src/{client,cache,queue}.rs` (crate removed 2026-12: unused; the app talks to `phoenixd` over HTTP) | standard | `cargo test -p phoenix-cli && cargo test -p phoenix-mobile-core` |

---

## Wave 3 — Rune Desktop Application (12 Tasks)

Implements the approved desktop design (`docs/design/browse.html`, D5, D34) with headless `Runtime` and `--snap` tests. All Wave 3 module declarations (`header`, `thumb_cache`, `command_palette`) and shared `DesktopState` fields were pre-scaffolded in Phase 0 so **Wave 3A (11 tasks)** runs in parallel, followed by **Wave 3B (W3-12)** wiring them into `main.rs`.

### Wave 3A (11 Parallel Tasks)

| ID | Crate | Title | Owned Paths | Complexity | Acceptance Check |
| --- | --- | --- | --- | --- | --- |
| **W3-01** | `phoenix-desktop` | Full D34 theme tokens, Liquid Glass surfaces, dark/light & forced-colors | `crates/phoenix-desktop/src/theme.rs` | standard | `cargo test -p phoenix-desktop theme` (WCAG contrast assertions >= 4.5:1) |
| **W3-02** | `phoenix-desktop` | Desktop state transitions, keyboard shortcuts, multi-select & undo stack | `crates/phoenix-desktop/src/state.rs` | standard | `cargo test -p phoenix-desktop state` (range select, J/K/Space/Esc/Undo helpers) |
| **W3-03** | `phoenix-desktop` | Async daemon IPC/HTTP client + prefetching window/thumbnail bridge (removed: superseded by direct `LiveLibrary` + `loopback_http_json`) | `crates/phoenix-desktop/src/library.rs`, `crates/phoenix-desktop/src/state.rs` (`ipc_client.rs` removed) | complex | `cargo test -p phoenix-desktop library::` |
| **W3-04** | `phoenix-desktop` | Left sidebar: virtualized 50k folder tree, smart collections, pinned sets | `crates/phoenix-desktop/src/sidebar.rs` | standard | `cargo test -p phoenix-desktop sidebar` (expand/collapse, unread counts, type-to-jump) |
| **W3-05** | `phoenix-desktop` | Floating Liquid Glass header bar (`y = 35px` center line, segmented tabs, search) | `crates/phoenix-desktop/src/header.rs` | standard | `cargo test -p phoenix-desktop header` (exact center-line geometry check) |
| **W3-06** | `phoenix-desktop` | 2M-item custom virtualized grid (`(row_index, sub_row_offset)`) + Sets/Items cards | `crates/phoenix-desktop/src/grid.rs` | complex | `cargo test -p phoenix-desktop grid` (2M scroll math + video pill layout + hover) |
| **W3-07** | `phoenix-desktop` | Byte-budgeted thumbnail LRU (originally `thumb_cache.rs`, superseded by the decoded-pixel LRU and generation-stamped decode queue in `assets.rs`) | `crates/phoenix-desktop/src/assets.rs` | complex | `cargo test -p phoenix-desktop assets::` |
| **W3-08** | `phoenix-desktop` | Right inspector: proportional palette strip, metadata, rating & grouped tag chips | `crates/phoenix-desktop/src/inspector.rs` | standard | `cargo test -p phoenix-desktop inspector` (zero overflow, suggested-tag accept/reject) |
| **W3-09** | `phoenix-desktop` | Full-bleed lightbox viewer (image pan/zoom + video playback abstraction) | `crates/phoenix-desktop/src/viewer.rs` | complex | `cargo test -p phoenix-desktop viewer` (zoom/fit, prev/next, filmstrip) |
| **W3-10** | `phoenix-desktop` | AI Assistant drawer: chat log, ChangeSet diff cards, Apply & Undo | `crates/phoenix-desktop/src/assistant.rs` | standard | `cargo test -p phoenix-desktop assistant` (propose -> apply -> undo round-trip) |
| **W3-11** | `phoenix-desktop` | Filter popover (tags, color bins, rating, kind, ext, unseen) + Command palette | `crates/phoenix-desktop/src/command_palette.rs` | standard | `cargo test -p phoenix-desktop command_palette` (keyboard navigation + query update) |

### Wave 3B (1 Integration Task — after Wave 3A merges)

| ID | Crate | Title | Owned Paths | Complexity | Acceptance Check |
| --- | --- | --- | --- | --- | --- |
| **W3-12** | `phoenix-desktop` | Shell wiring, headless `--snap` visual scenes & end-to-end UI interaction tests | `crates/phoenix-desktop/src/main.rs` | complex | `cargo test -p phoenix-desktop` + headless `--snap` dark/light renders |

---

## Wave 4 — Mobile Shell, Benchmarks, Integration & Cross-OS CI (8 Tasks)

Depends on Waves 1–3 merged into `main`.

| ID | Scope | Title | Owned Paths | Complexity | Acceptance Check |
| --- | --- | --- | --- | --- | --- |
| **W4-01** | `crates/phoenix-index` | 2,000,000-item synthetic benchmark harness (RAM, filter p99, sort p99) | `crates/phoenix-index/benches/scale_2m.rs` | standard | Benchmark binary runs & reports targets (< 15ms filter, < 250 MB index RAM) |
| **W4-02** | `crates/phoenix-eagle` | 100k-item synthetic Eagle adopt + export stress integration test | `crates/phoenix-eagle/tests/adopt_scale.rs` | standard | `cargo test -p phoenix-eagle --test adopt_scale` |
| **W4-03** | `crates/phoenixd` | End-to-end daemon + CLI + IPC + MCP + ChangeSet undo integration suite | `crates/phoenixd/tests/e2e_daemon.rs` | complex | `cargo test -p phoenixd --test e2e_daemon` |
| **W4-04** | `crates/phoenix-remote` | End-to-end remote pairing + QUIC/HTTPS fallback + Range video proxy test | `crates/phoenix-remote/tests/e2e_remote.rs` | complex | `cargo test -p phoenix-remote --test e2e_remote` |
| **W4-05** | `mobile/` | Mobile app workspace scaffold matching `docs/design/mobile.html` (D6, D33, D34) | `mobile/package.json`, `mobile/tsconfig.json`, `mobile/src/theme.*`, `mobile/src/bridge.*` | complex | Clean workspace layout, UniFFI bindings stub, Liquid Glass dock + 4-size tokens |
| **W4-06** | `mobile/` | Mobile Browse (`Folders`, `Library`), Detail & Search screens | `mobile/src/screens/Folders.*`, `mobile/src/screens/Library.*`, `mobile/src/screens/SetDetail.*`, `mobile/src/screens/Search.*` | standard | Typecheck + unit tests pass |
| **W4-07** | `mobile/` | Mobile dedicated Video Player, Info Sheet & Assistant Tab (ChangeSet + Undo) | `mobile/src/screens/VideoPlayer.*`, `mobile/src/screens/InfoSheet.*`, `mobile/src/screens/Assistant.*` | standard | Typecheck + unit tests pass |
| **W4-08** | `ci` / docs | 3-OS GitHub Actions CI matrix (`ubuntu-latest`, `macos-latest`, `windows-latest`, D27) + README | `.github/workflows/ci.yml`, `README.md` | standard | Valid 3-OS matrix YAML (`fmt`, `clippy`, `test`, Linux `CpuPainter` headless snap) |

---

## Execution Cadence & Verification Gate

- **Wave concurrency:** Run sub-waves in parallel batches respecting host/cloud memory caps (8–14 concurrent tasks per batch).
- **Per-PR merge policy:** Every PR must pass its crate tests + formatting + warnings check, rebase cleanly on `main`, and pass an independent automated PR review before merge.
- **Final coordinator verification:** After Wave 4, run full `cargo test --workspace`, headless desktop `--snap` inspection against `docs/design/browse.html`, and the 2M-item scale benchmark.
