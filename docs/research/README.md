# Suzaku research — summary (2026-12-04)

Suzaku (internal crate name `phoenix-*`) is a speed-first media manager targeting 2M+ items. **Decided 2026-12-04:** Suzaku is a separate app with its own metadata, settings and index format. Eagle `.library` compatibility is **user-initiated import, export, and sync**. A Rust server runs on a desktop and hosts the library while thin iOS and Android clients connect over LAN or remote access.

Detail docs (each claim cited there):

| Doc | Scope |
|---|---|
| [desktop-stack-and-scale.md](desktop-stack-and-scale.md) | Rust GUI options, index/DB, thumbnails, embeddings, file watching, perf targets |
| [mobile-and-remote-access.md](mobile-and-remote-access.md) | NitroUI evaluation, mobile grid, iroh/remote access, pairing, protocol |
| [competitors-and-ai.md](competitors-and-ai.md) | Competitors, vision-model throughput and cost, safe AI-action UX |
| [cutting-edge-ui-and-design-skills.md](cutting-edge-ui-and-design-skills.md) | Design/motion patterns, Liquid Glass rules, and Suzaku UI blueprint (desktop + mobile) |
| [handy-api.md](handy-api.md) | Public OpenAPI / Buttplug protocol notes for the optional funscript plugin |

## Key constraints

- **Scale target:** 1.5M–2M+ items and tens of thousands of folders, without running out of memory or taking multi-second pauses on search.
- **Single-writer safety:** External apps may rewrite metadata from memory when open, so outgoing sync requires closing the external app first and backs up modified metadata files.
- **NitroUI** (Margelo, v0.3 at initial evaluation) lacked multi-column lists, pinch-to-zoom, and native video out of the box, which drove the decision to pair NitroUI with custom native views.
- **Competitors:** Existing media managers with AI tagging and MCP typically import libraries without scaling to 2M items, serving thin mobile clients, or running natively on Linux and Android.

## Recommended stack (starting point for grilling)

- **Core:** a Rust daemon. Index in SQLite (WAL, FTS5) plus in-memory roaring bitmaps, so a query is a list of ids and any scroll position can be fetched at once.
- **Writes:** one writer process that keeps the Eagle JSON as the format of record. It writes files atomically and keeps an operation log for undo.
- **Thumbnails:** a ThumbHash placeholder in RAM, about 320 px WebP packed into shard files, and previews made on demand.
- **Search:** SigLIP 2 embeddings via ONNX Runtime with a usearch index (about 1.5 GB for 2M items), BLAKE3 hashes for exact duplicates and a pHash for near duplicates.
- **Desktop UI:** **Decided 2026-12-04 (D5):** **Rune** (`anomalyco/rune`, MIT, pinned `dev` commit `fa6790b3`) for macOS, Windows, and Linux, with a planned custom virtualized grid viewport for 2M items. *(Supersedes the earlier Slint/egui research pick and the intermediate Iced choice.)*
- **Mobile:** **Decided 2026-12-04 (D6, re-confirmed with Rune switch):** **NitroUI + our own native views** (grid, video player, image loader) on a shared Rust core via UniFFI; Rune stays desktop-only. *(Overrides the initial research recommendation to wait until mid-2027.)*
- **Remote:** iroh over QUIC with QR pairing and a device-key allowlist, a direct-HTTPS fallback, and a binary RPC plus a loopback HTTP proxy for video.
- **AI:** query, propose and apply are separate tools. Changes go through a ChangeSet that is previewed, then applied as a transaction, with persistent undo. Auto-tag jobs feed a review queue. Embeddings are computed for everything, captions with a generative model only on demand. An MCP server lets outside agents propose by default.

## Open decisions (for grilling)

1. ~~Coexistence with a running Eagle~~. Settled: separate app, Eagle import/export only. Still open: do we adopt the files in place on import or copy them, and where does Phoenix's own metadata live?
2. ~~Desktop UI framework: Slint (its free licence requires an attribution badge) or egui.~~ Settled: **Rune** (D5).
3. ~~Mobile UI: fully native, or an RN/Expo shell around a native grid. Do we wait for NitroUI?~~ Settled: **NitroUI + native views** (D6; Rune stays desktop-only).
4. Remote access: who pays for relays (n0's are $19/mo, or self-hosted), and does the HTTPS fallback ship in v1?
5. Whether the client may keep a disposable on-device cache ("stores no data" vs. speed on cellular).
6. AI: the tier for the 2M backfill (local SigLIP vs. VLM vs. remote batch), reusing the autotagger's vocabulary, how much outside agents may do on their own, and how long undo history is kept.
7. Scope of v1: read-only browse first, or full write parity with Eagle?
