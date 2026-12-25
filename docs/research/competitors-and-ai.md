# Phoenix research: competitors and AI sidebar design

Researched 2026-12-04. Every claim cites a URL. Labels used:

- **[derived]**: my own arithmetic from the cited price, token or benchmark pages. The formula is shown.
- **[unverified]**: from memory, from a search-result summary, or from a page I could not fetch. Check before relying on it.
- **[secondary]**: a third-party source, not the vendor.

Quotation marks are used only for text the fetch tool returned verbatim. Prices change, so re-check the pricing pages before you commit to a budget.

---

## TL;DR

- **AI tagging and an MCP server are table stakes now, not a differentiator.**
  - Eagle already offers these as Eagle 4 plugins, while Eagle 5 itself is still unreleased ([store](https://en.eagle.cool/store) says buyers get it "when it launches"):
    - AI Search and an Eagle MCP / Skill, advertised on the home page ([home](https://en.eagle.cool/)).
    - The AI Action batch tag/rename/sort plugin, v1.0.3, updated 2026-09-11 ([AI Action](https://community-en.eagle.cool/index.php/plugin/ai-action)).
    - A shared AI-model hub covering OpenAI, Claude, Gemini, Ollama, LM Studio and OpenAI-compatible endpoints ([AI Models plugin](https://community.eagle.cool/plugin/ai-sdk) [unverified, search summary]).
  - Muse ships on-device auto-tagging and OCR, an MCP server and a Local API ([Muse](https://www.theodorehq.com/muse/)).
  - Refto ships on-device semantic search, suggested tags and a local MCP server; its facts page says Refto asks before anything is changed ([llms.txt](https://refto.one/llms.txt)).
- **Phoenix's defensible gaps:**
  1. A server with thin clients that stays fast at 2M items.
  2. Linux, Android and iOS clients. Refto is Apple-silicon Mac only. Muse is Mac plus iPhone/iPad, with no Android, Linux or Windows. Eagle is Mac/Windows only.
  3. Open source.
  4. Working on the Eagle library *in place*, compatibly. Muse and Refto only *import* it.
  5. **Previewable, undoable bulk AI changes.** Eagle's AI Action has:
     - a pre-run "Execute Action" confirmation (file count plus operations), which shortcut-triggered manual actions skip;
     - no described preview of the actual proposed changes;
     - a revert only for a *paused* run ([AI Action](https://community-en.eagle.cool/index.php/plugin/ai-action)).
- **Eagle at scale: the evidence is mixed.** Both sides:
  - Eagle's own plugin docs warn against unrestricted `getAll()` on libraries of 200k+ ("20W+") items ([item API](https://developer.eagle.cool/plugin-api/api/item)).
  - A studio reports lag and crashes in "All", library-load failures, and 4 h to back up 130k assets because of one folder plus metadata file per item ([jefawk](http://jefawk.com/blogs/eagle-quick-overview.html)) [secondary].
  - On the other side, one user claims to manage 2M+ images with Eagle ([AlternativeTo](https://alternativeto.net/software/eagle-cool/about)) [secondary].
- **Local tagging of 2M images is an overnight job on one consumer GPU** if you use embedding/tagger models rather than generative VLMs. Figures are RTX 4090 GPU compute only, from timm benchmarks; decode and I/O come on top.
  - SigLIP ViT-B/16 at 224px: ~2,440 img/s, so roughly 14 min for 2M.
  - SO400M at 384px: ~154 img/s, roughly 3.6 h.
  - EVA02-L at 448px: ~102 img/s, roughly 5.4 h. This is a proxy for the WD-tagger v3 backbone; the tagger's input size is [unverified].
  - Source: [timm RTX 4090 CSV](https://raw.githubusercontent.com/huggingface/pytorch-image-models/main/results/benchmark-infer-amp-nchw-pt240-cu124-rtx4090.csv) [derived].
- **Generative VLM captioning of all 2M takes roughly half a day to several days locally.** Vendor data for Moondream (short answers) ([moondream.ai](https://moondream.ai/)) [derived]:
  - 38.8 req/s on an RTX PRO 6000: ~14 h.
  - 6.9 req/s on an L4: ~3.4 days.
  - A 4–8B VLM on a consumer GPU at 1–5 captions/s would take 4.6–23 days [unverified estimate].
  - So use a tiered pipeline: embeddings and tagger for everything, VLM only on demand or for a subset.
- **Remote captioning with the cheapest current models costs about $43–$53 per 1M images on batch APIs, and about $86–$106 at standard rates** [derived, §B.1.5]:
  - Assumes images downscaled to roughly 384–512px.
  - Covers Gemini 2.5 Flash-Lite, Claude Haiku 5.5 and gpt-6-luna.
  - Moondream Cloud is $60 per 1M.
  - Mid-tier models cost 2–10× more.
- **The core design is a two-phase commit.** The AI only ever *proposes* a `ChangeSet`: a frozen selection plus ops plus preconditions. The UI renders counts, a sample and a diff. The user confirms. The server applies it as one transaction and appends it to an operation log that supports undo/redo.
  - By default, auto-tag jobs write *suggestions* with provenance (model, version, confidence) into a review queue. An opt-in mode auto-accepts above a threshold, still as one undoable ChangeSet.
- **MCP tool annotations (`readOnlyHint`, `destructiveHint`, …) are hints that clients must not trust from untrusted servers** ([schema.ts](https://raw.githubusercontent.com/modelcontextprotocol/modelcontextprotocol/main/schema/2025-11-25/schema.ts)).
  - So the boundary has to be Phoenix's own: external agents get query tools plus `propose_*` tools. Committing needs a human in Phoenix's UI, or an explicitly granted policy.

## Open decisions for the owner

1. **Source of truth: Eagle files or Phoenix's database?** Eagle stores one `images/<ID>.info/metadata.json` per item plus a root `mtime.json` ([eagle_android README](https://github.com/kkkevvvinnn/eagle_android)).
   - Option (a), Eagle files as truth with a DB index: Eagle stays usable side by side, but a 500k-item bulk tag (or its undo) means 500k file writes.
   - Option (b), DB as truth with an exporter or write-back to Eagle: fast, and undo is cheap, but the library can no longer be opened concurrently by Eagle.
   - Option (c), a hybrid: DB as truth, with an asynchronous write-back queue that Phoenix owns and that coalesces writes.
2. **Default AI tier for the 2M backfill.**
   - Local embeddings plus tagger only (hours).
   - Plus a local VLM on a subset (days).
   - Or a remote batch API for captions (about $100–$200 for 2M with the cheapest models) [derived].
   - This also decides whether Phoenix needs a GPU-capable host by default.
3. **Tag vocabulary.** Danbooru-style tagger vocabulary (WD/JoyTag, thousands of fixed tags, anime-biased), free-form VLM tags, or a user-curated vocabulary scored zero-shot with SigLIP. Mixing them needs a mapping and synonym layer.
4. **Autonomy policy for external agents (MCP).**
   - Propose-only. Recommended.
   - Or allow auto-commit for additive-only ops (add tag, add to folder) under a size cap, with undo as the safety net.
5. **Undo retention.** How long and how deep the op log goes: for example 90 days, or N ops. Also whether destructive ops (delete, file move/rename) are soft-deleted to a trash so that they can be undone at all.

---

# Part A: competitors and alternatives

## A.1 Eagle (eagle.cool), the format Phoenix must be compatible with

- **Platforms:** macOS and Windows ([home](https://en.eagle.cool/)).
  - No official mobile app is mentioned on the home page or in the v5 teaser ([home](https://en.eagle.cool/), [teaser](https://en.eagle.cool/blog/post/eagle5-teaser)).
  - Third parties fill the gap: open-source Eagle Viewer for iOS opens libraries from local storage, iCloud Drive or NAS shares ([eagle-viewer-ios](https://github.com/naamiru/eagle-viewer-ios)). One open issue reports sync failing past 3,428 items on SMB ([#45](https://github.com/naamiru/eagle-viewer-ios/issues/45)) [unverified, search summary]. There is also an Android viewer ([eagle_android](https://github.com/kkkevvvinnn/eagle_android)).
- **Storage model:** a `.library` folder containing:
  - a root `metadata.json` with folders and tag groups;
  - `mtime.json`, mapping each item id to its last-modified time plus a total, used for incremental scans;
  - one `images/<ID>.info/` folder per item, holding `metadata.json` (id, name, ext, width, height, star, tags, palettes …), the original file and `<name>_thumbnail.png`.
  - Source: [eagle_android README](https://github.com/kkkevvvinnn/eagle_android).
  - Multi-computer use relies on third-party cloud folders ([home](https://en.eagle.cool/)).
- **Remote access and APIs:**
  - Web API v2 is a RESTful API "fully aligned with the Plugin API" across 7 categories ([Build 21](https://en.eagle.cool/blog/post/eagle4-build21)). The post does not say whether it is local-only or how authentication works [unverified].
  - Plugin API ([docs](https://developer.eagle.cool/plugin-api/api/item)).
  - Eagle MCP / Skill ([home](https://en.eagle.cool/)).
- **AI features (Eagle 4 builds and plugins; Eagle 5 is still unreleased per the [store](https://en.eagle.cool/store)):**
  - **AI Search** by image, by natural language and across languages. The teaser says it runs fully on your machine ([teaser](https://en.eagle.cool/blog/post/eagle5-teaser)).
  - **AI Action plugin** (v1.0.3, updated 2026-09-11): rename, describe, tag, sort into folders and rate "all in a single run". It needs the AI Models plugin with a vision model ([AI Action](https://community-en.eagle.cool/index.php/plugin/ai-action)).
    - Safety UX: a pre-run "Execute Action" screen showing the file count and operations. A later update lets shortcut-triggered manual actions "skip the confirmation page and execute directly".
    - No per-item preview before writing.
    - A "Completed" screen lists old and new names after the changes are applied.
    - "Revert all completed changes with one click when execution is paused". No general undo is described after a run finishes.
  - **AI SDK / "AI Models" hub** with provider ids `openai`, `ollama`, `openai-compatible` ([AI SDK docs](https://developer.eagle.cool/plugin-api/extra-module/ai-sdk) [unverified, search summary]).
  - A v5 public beta was planned for Q1 2026 ([teaser](https://en.eagle.cool/blog/post/eagle5-teaser)).
- **Speed claims:** "Eagle stays smooth with tens of thousands of images" ([home](https://en.eagle.cool/)). Note the claim is tens of thousands, not millions.
- **Price and license:**
  - US$34.95 one-time, but the store labelled this a Black Friday price ending Dec 1, and the regular price was not shown ([store](https://en.eagle.cool/store)). Muse's comparison table also quotes Eagle at $34.95 ([Muse](https://www.theodorehq.com/muse/)).
  - Two devices per key, Mac and Windows; free updates, including Eagle 5; 30-day trial ([store](https://en.eagle.cool/store)).
  - Closed source.
- **Known pain points at scale:**
  - The vendor itself warns against unrestricted `getAll()` at 200k+ items ([item API](https://developer.eagle.cool/plugin-api/api/item)).
  - Studio report [secondary] ([jefawk](http://jefawk.com/blogs/eagle-quick-overview.html)):
    - "All" view lagged and crashed;
    - splitting into multiple libraries "is not a scalable solution";
    - the library occasionally failed to load, and after the cache was cleared reloading took "an enormous amount of time";
    - backing up 130k assets (<150 GB) took 4 h to SSD and about 8 h to HDD, because of the per-item folder layout.
  - Data lock-in: "stored in a local database that can only be read with Eagle.cool" ([AlternativeTo](https://alternativeto.net/software/eagle-cool/about)) [secondary]. In practice the JSON is readable, which is exactly what Phoenix exploits.
  - Freezing when dragging thousands of selected images [unverified, search summary of a note.com review].
  - Reddit could not be searched: the search tool refuses reddit.com. Eagle has no public GitHub issue tracker that I found.
- **Standout UX worth copying:**
  - Smart folders, described as "a one-button preset for any set of filters" ([blog](https://en.eagle.cool/blog/post/how-to-manage-digital-assets)).
  - Tag groups.
  - Advanced search with OR and parentheses, plus 150 custom shortcuts ([Build 12, per search summary](https://en.eagle.cool/blog/post/eagle4-build12)) [unverified].
  - A browser extension.
  - 100+ previewable formats ([home](https://en.eagle.cool/)).

## A.2 Refto (refto.one)

- **Platforms:** Mac only, macOS 15+, Apple silicon. Beta. The browser extension works in Chrome, Edge, Arc, Brave and Safari ([llms.txt](https://refto.one/llms.txt), [home](https://refto.one/)).
- **Storage:** a local `.reflib` library. Files are copied in by default or linked in place, and moves are tracked. Daily DB backups and full ZIP backups ([llms.txt](https://refto.one/llms.txt)).
- **Eagle:** imports Eagle libraries ([llms.txt](https://refto.one/llms.txt)). This is import, not in-place compatibility.
- **Remote and mobile:** none. No sync is mentioned ([llms.txt](https://refto.one/llms.txt)).
- **AI:** all models run on the Mac.
  - Base pack ~1.3 GB, plus 1.7 GB for "image understanding".
  - Semantic search, search by picture, a Similar view, OCR, transcription, suggested tags, upscale, eraser and background removal.
  - Source: [llms.txt](https://refto.one/llms.txt).
- **Agent integration:** a local MCP server plus a `refto` CLI, and Refto asks you before anything is changed (paraphrased from the facts page). Also `refto://` URLs, a JSON search API, and an OpenAPI/MCP server card ([llms.txt](https://refto.one/llms.txt), [home](https://refto.one/)).
- **Speed claims:** none ([llms.txt](https://refto.one/llms.txt)).
- **Price:** launch pricing of $12.99 for 2 Macs and $16.99 for 3 Macs; regular price $18.99 / $24.99. One-time payment, 15-day trial per Mac ([llms.txt](https://refto.one/llms.txt)).
- **UX ideas:**
  - Search by what an item shows and says, without manual tagging.
  - Publishing `llms.txt` and an MCP server card as first-class "docs for agents".

## A.3 Theodore Muse (theodorehq.com/muse)

All facts from [Muse](https://www.theodorehq.com/muse/).

- **Platforms:** native Mac app (Apple silicon, macOS 14+), plus a free universal iPhone/iPad app. Clippers for Chrome, Firefox and Safari.
- **Storage:** local-first, with "Real files in Finder" and no account. Optional sync through the user's own iCloud. Scheduled backups. Export to files, spreadsheet, bookmarks, data and Markdown.
- **Eagle:** "Muse imports an entire Eagle library". It also imports Raindrop, Pinterest, mymind, Readwise and others.
- **Remote and mobile:** an iOS app over iCloud sync, plus an MCP Server and Local API for Claude, Codex, Gemini and "Any MCP App".
- **AI:**
  - On-device: auto-tagging, OCR, colour detection, AI renaming of screenshot slugs.
  - Pro pack: semantic visual search.
  - Opt-in online features: Pinterest visual search, and Claude features using your own key.
  - Stated stance: "The AI drafts the organisation; you always decide."
- **Speed claims:** qualitative only ("saves instantly", batch actions "instantly").
- **Price:** $29 one-time, unlimited items, 14-day trial.
- **UX ideas:**
  - A capture dial that rings collections around the cursor as you drag.
  - A global launcher.
  - An edge "Shelf" of recent saves.
  - Image backdrops tinted to the image.
  - Click-to-copy colour dots.
  - Canvas with PDF export.
  - Social bookmarks that auto-file themselves.

## A.4 Brief entries

| Tool | Platforms | Storage | Eagle compat | Remote/mobile | AI | License/price | Notes |
|---|---|---|---|---|---|---|---|
| **Allusion** | Win/Mac/Linux, Electron + TypeScript ([site](https://allusion-app.github.io/), [repo](https://github.com/allusion-app/Allusion)) | Watched local folders ([site](https://allusion-app.github.io/)) | None found | None | None mentioned | GPL-3.0, free ([repo](https://github.com/allusion-app/Allusion)) | Hierarchical tags, built to complement PureRef. Recent activity unverified. |
| **Hydrus Network** | Win/Linux builds; macOS from source; Docker ([site](https://hydrusnetwork.github.io/hydrus/)) | Local DB plus file store [unverified detail] | None | Client API (off by default; per-app 64-hex access keys; HTTP or self-signed HTTPS). Third-party Hydrus Web, hydit, aether (Android), Anime Boxes, HydrusMCP, plus WD-based auto-taggers ([Client API](https://hydrusnetwork.github.io/hydrus/client_api.html)) | Only via third-party taggers | Free; license file not named on page (WTFPL [unverified]). Weekly releases ([site](https://hydrusnetwork.github.io/hydrus/), [repo](https://github.com/hydrusnetwork/hydrus)) | Booru-style, tags instead of folders. Pitched at "10,000+ files". A security banner says to upgrade past v691 ([repo](https://github.com/hydrusnetwork/hydrus)). Strong model for API keys and third-party clients. |
| **PureRef** | Win/Mac/Linux ([site](https://www.pureref.com/)) | Board files [unverified] | None | None | None | Price not on homepage; a "Support us" link ([site](https://www.pureref.com/)) | Always-on-top minimal moodboard. A companion to a library, not a library. |
| **Billfish** | Windows, macOS 10.13+ ([site](https://www.billfish.cn/)) | Local, 100+ file types ([site](https://www.billfish.cn/)) | None mentioned | "Multi-device browsing" and a team "resource cloud library" exist; details not stated ([site](https://www.billfish.cn/)) | Content-recognition search, reverse image search ([site](https://www.billfish.cn/)) | Free download; enterprise tier ([site](https://www.billfish.cn/)) | Chinese-market Eagle alternative. |
| **Pixave** | Formerly Mac [unverified] | n/a | n/a | n/a | n/a | n/a | `pixave.com` now redirects to a domain-for-sale page ([pixave.com](https://www.pixave.com/)), so treat it as abandoned [derived]. |
| **TagSpaces** | Win/Mac/Linux, iOS, Android, self-hosted Pro Web ([site](https://www.tagspaces.org/)) | No DB; metadata beside the files ([site](https://www.tagspaces.org/)) | None | S3-compatible storage (AWS, R2, Wasabi), sync via Dropbox, Nextcloud or Syncthing ([site](https://www.tagspaces.org/)) | Local AI through Ollama, llama.cpp or LM Studio: auto-tag images, batch processing. AI tags are a Pro feature ([site](https://www.tagspaces.org/)) | Lite is AGPL and free; Pro is a subscription or one-time license ([site](https://www.tagspaces.org/)) | Closest open-source "local LLM tagging" precedent. |
| **Immich** | Server plus Flutter iOS/Android apps and a web UI ([repo](https://github.com/immich-app/immich)) | Postgres plus VectorChord for CLIP ([search docs](https://docs.immich.app/features/searching)). External libraries index files in place; read-only mounts keep files untouched ([libraries](https://docs.immich.app/features/libraries)) | None | **The reference for remote access:** mobile apps, background backup, offline mode on mobile ([repo](https://github.com/immich-app/immich)) | CLIP/SigLIP2 smart search with swappable models, facial recognition, OCR ([search docs](https://docs.immich.app/features/searching), [repo](https://github.com/immich-app/immich)) | AGPL-3.0, free ([repo](https://github.com/immich-app/immich)) | Separate ML container; per-model memory/latency/recall tables. Copy the "re-run job after changing model" flow. |
| **mymind** | iOS, Android, macOS, web, extensions ([site](https://mymind.com/)) | Hosted, synced [derived from "immediately synced"] | None (Muse imports *from* mymind) | Yes (cloud) | Auto-organisation, summaries, smart search by colour or brand, "Smart Spaces" rule collections, OCR ([site](https://mymind.com/)) | Freemium; prices not on homepage ([site](https://mymind.com/)) | "Remember everything. Organize nothing." A "Serendipity" resurfacing view. |
| **Cosmos** | Web, iOS ([site](https://www.cosmos.so/)) | Cloud | None | Yes (cloud) | Visual similarity, colour search, flag/blur/hide AI-generated images ([site](https://www.cosmos.so/)) | Free tier; paid plans not listed ([site](https://www.cosmos.so/)) | Social/discovery feed, collaborative collections. The AI-image filter is a nice idea for Phoenix. |
| **Are.na** | Web, iOS, Android, extensions ([about](https://www.are.na/about)) | Cloud; blocks connected to many channels ([about](https://www.are.na/about)) | None | Yes (cloud); open API, SDK, MCP resource ([about](https://www.are.na/about)) | No explicit AI features | Guest free (200 blocks); Premium $7/mo or $70/yr; Plus Plus $150/yr ([about](https://www.are.na/about)) | One item in many collections is the native model, which matches Eagle's multi-folder membership. |

**Speed claims for the tools in A.4:** none of the fetched pages gives a benchmark. The only qualitative claims are PureRef's "Fast, easy and customizable" ([site](https://www.pureref.com/)) and Hydrus's pitch at "10,000+ files" ([site](https://hydrusnetwork.github.io/hydrus/)).

## A.5 Comparison table: main competitors vs Phoenix

| | Eagle | Refto | Muse | Hydrus | Immich | TagSpaces | **Phoenix (target)** |
|---|---|---|---|---|---|---|---|
| Desktop OS | Mac, Win | Mac (AS) | Mac (AS) | Win, Linux (+Mac src) | server (Docker) | Win, Mac, Linux | server on Win/Mac/Linux |
| Mobile | 3rd-party viewers only | none | iOS (iCloud) | 3rd-party via API | iOS + Android | iOS + Android | iOS + Android thin clients |
| Remote over network | not documented (Web API v2 scope unverified) | no | iCloud sync | Client API | yes | S3-compatible | yes, server-native |
| Eagle library | native | import | import | no | no | no | **read/write in place** |
| Local AI tagging | AI Action plugin (local or remote models) | suggested tags | auto-tags | 3rd-party | CLIP search, faces | Pro, Ollama | yes, tiered |
| Review queue / undo for AI | pre-run confirm; revert only while paused | asks before changes (MCP) | "you always decide" | n/a | n/a | not described | **ChangeSet + op log + review queue** |
| MCP | yes | yes | yes | 3rd-party | no | no | yes (propose-only by default) |
| Scale evidence | warns at 200k | none | none | "10,000+" pitch | photo libraries | n/a | target 2M |
| License | closed, ~$35 | closed, $13–25 | closed, $29 | free | AGPL | AGPL / Pro | open source |

Sources: the per-product sections above.

## A.6 Gaps Phoenix fills

1. **2M-item scale with a server/client split.** No Eagle-compatible tool shows evidence of handling millions; Eagle's own docs flag 200k as a performance hazard ([item API](https://developer.eagle.cool/plugin-api/api/item)).
   - Phoenix should index into an embedded DB (SQLite/Postgres plus a vector index), consume `mtime.json` incrementally as third-party viewers already do ([eagle_android](https://github.com/kkkevvvinnn/eagle_android)), and never ask a client for "all".
2. **First-class mobile on both platforms against a home server.** Eagle has none; Muse is iOS via iCloud only; Refto has none. Immich proves the model ([repo](https://github.com/immich-app/immich)).
3. **In-place Eagle compatibility.** Muse and Refto are one-way import, which is migration lock-in. Phoenix can keep the Eagle desktop app usable on the same library (depends on Open decision 1).
4. **Trustworthy AI bulk actions.** Competitors gate with a coarse confirm:
   - Eagle AI Action has a pre-run screen plus revert-while-paused ([AI Action](https://community-en.eagle.cool/index.php/plugin/ai-action)).
   - Refto confirms before changes made over MCP ([llms.txt](https://refto.one/llms.txt)).
   - Muse's stance is "you always decide" ([Muse](https://www.theodorehq.com/muse/)).
   - None of the pages fetched describes a per-item preview of proposed changes, a transactional apply with conflict checks, multi-level undo after completion, or a per-suggestion review queue with provenance.
5. **Open source, plus Linux and Android.** Only Allusion, Hydrus, TagSpaces Lite and Immich are open, and none of them reads Eagle libraries.
6. **Provider-agnostic AI with cost visibility.** Eagle's AI Models hub shows users want "configure once". Phoenix can add per-job cost and time estimates before the run (§B.1.5).

---

# Part B: AI sidebar design

## B.1 Vision models for tagging and captioning

### B.1.1 Model families (local)

| Family | What it gives | Size | License | Source |
|---|---|---|---|---|
| **SigLIP 2** (e.g. `siglip2-so400m-patch14-384`) | Image/text embeddings: zero-shot tagging against any label list, semantic search, "find similar". Multilingual | ~1B params (F32 checkpoint) | Apache-2.0 | [HF card](https://huggingface.co/google/siglip2-so400m-patch14-384), [paper](https://arxiv.org/abs/2502.14786) |
| **WD tagger v3** (`wd-eva02-large-tagger-v3`) | Multi-label Danbooru tags (general, character, rating). ONNX with batch support. P=R threshold 0.5296 | ~0.3B | Apache-2.0 | [HF card](https://huggingface.co/SmilingWolf/wd-eva02-large-tagger-v3) |
| **JoyTag** | 5,000+ Danbooru-schema tags, aimed at photos as well as art. Mean F1 0.578 at threshold 0.4. 448px input | 91.5M (ViT-B/16) | Apache-2.0 | [repo](https://github.com/fpgaminer/joytag) |
| **Florence-2** base/large | Caption, detailed caption, OCR, OCR-with-region, object detection via task prompts (`<MORE_DETAILED_CAPTION>`, `<OD>`, `<OCR>`) | 0.23B / 0.77B | MIT | [HF card](https://huggingface.co/microsoft/Florence-2-large) |
| **Qwen3-VL** (e.g. 8B Instruct) | Full VLM: captions, structured JSON tags, OCR in 32 languages, video with timestamps | 8B (others in the family) | Apache-2.0 | [HF card](https://huggingface.co/Qwen/Qwen3-VL-8B-Instruct) |
| **Qwen2.5-VL** | VLM, 3B/7B/32B/72B GGUFs in llama.cpp | 3–72B | (Qwen license per size) [unverified] | [llama.cpp multimodal](https://github.com/ggml-org/llama.cpp/blob/master/docs/multimodal.md) |
| **Gemma 3** | VLM; images normalised to 896×896 = 256 tokens each | 4B/12B/27B (1B text-only context 32K) | Gemma Terms of Use (gated) | [HF card](https://huggingface.co/google/gemma-3-4b-it) |
| **Gemma 4** | VLM; GGUFs listed in llama.cpp (E2B, E4B, 26B-A4B, 31B); used in Ollama's vision examples | various | [unverified] | [llama.cpp multimodal](https://github.com/ggml-org/llama.cpp/blob/master/docs/multimodal.md), [Ollama vision](https://docs.ollama.com/capabilities/vision) |
| **SmolVLM2** | Tiny VLM with video; 5.2 GB GPU RAM for video inference | 256M / 500M / 2.2B | Apache-2.0 | [HF card](https://huggingface.co/HuggingFaceTB/SmolVLM2-2.2B-Instruct) |
| **Moondream** 2 / 3.1 | Query, caption, detect, point, segment. 3.1 is 9B MoE with 2B active | 0.5B–9B | Open weights, "free for commercial use" (own license) | [moondream.ai](https://moondream.ai/) |

**Recommended tiering for Phoenix** [design proposal]:

1. **Tier 0, always on: embeddings.** SigLIP 2 for every image and video keyframe. This powers semantic search and similarity, and gives zero-shot scores against the user's own tag vocabulary. "Is this a `cyberpunk` image?" becomes a cosine threshold per tag, calibrated from the user's accepted and rejected examples.
2. **Tier 1, cheap fixed-vocabulary tagger.** WD v3 or JoyTag, ONNX, batched. Good for art and reference libraries. The tags are Danbooru-flavoured, so map them through a synonym table to the user's vocabulary.
3. **Tier 2, VLM on demand.** Florence-2 for captions and OCR (small, fast). Qwen3-VL, Gemma or Moondream for "describe / answer a question / emit JSON tags". Used for subsets ("tag these 3,000 unsorted screenshots"), not the full backfill unless the user opts in.

### B.1.2 Runtimes

- **ONNX Runtime:** WD taggers ship ONNX, need `onnxruntime >= 1.17` and support batching ([WD card](https://huggingface.co/SmilingWolf/wd-eva02-large-tagger-v3)).
  - For a Rust server, the `ort` crate binds ONNX Runtime with CUDA, DirectML and CoreML execution providers [unverified, not fetched: https://github.com/pykeio/ort].
  - **Best fit for Tier 0/1 inside the Rust process.**
- **llama.cpp / libmtmd:** image, audio and video input through `libmtmd`. `llama-server` serves multimodal over an OpenAI-compatible `/chat/completions`. GGUFs are listed for Gemma 3/4, SmolVLM, Qwen2/2.5-VL, Moondream2, InternVL and others ([multimodal.md](https://github.com/ggml-org/llama.cpp/blob/master/docs/multimodal.md)).
  - Qwen3-VL was **not** listed on that page when fetched.
- **Ollama:**
  - Images go in an `images` array on `/api/chat`, base64 over REST ([vision](https://docs.ollama.com/capabilities/vision)).
  - The OpenAI-compatible `/v1/chat/completions` accepts base64 `image_url` data URIs (not remote URLs) and supports `response_format` / JSON mode ([OpenAI compat](https://docs.ollama.com/api/openai-compatibility)).
  - Ollama's library listing returned model names I could not verify, so check the current vision tags yourself ([search](https://ollama.com/search?c=vision)) [unverified].
- **MLX (Apple Silicon):** `mlx-vlm` runs Qwen2.5-VL, Qwen3-VL, Gemma 3n/4, Moondream 2/3 and others. Its FastAPI server offers OpenAI-compatible `/v1/chat/completions`, continuous batching, prefix caching and JSON-schema structured outputs. MIT license ([repo](https://github.com/Blaizzy/mlx-vlm)).
- **candle (Rust, Hugging Face):** pure-Rust inference with CLIP, SigLIP and some VLM examples [unverified, not fetched: https://github.com/huggingface/candle]. It is attractive for a single binary, but ONNX Runtime has broader execution-provider coverage.
- **Immich's approach:** a separate ML service with swappable CLIP/SigLIP2 models and a "re-run all" job after a model change ([search docs](https://docs.immich.app/features/searching)). This is a good pattern: keep embedding versioned by model id.

### B.1.3 Throughput: how long would 2M items take?

**Embedding and tagger backbones, measured GPU compute.** Source: timm inference benchmark, RTX 4090, AMP, PyTorch 2.4 ([CSV](https://raw.githubusercontent.com/huggingface/pytorch-image-models/main/results/benchmark-infer-amp-nchw-pt240-cu124-rtx4090.csv)). These are vision towers only: no JPEG decode, resize or disk I/O.

| Backbone (proxy for) | Input | img/s (4090) | 2M items [derived: 2,000,000 ÷ img/s] |
|---|---|---|---|
| `vit_base_patch16_siglip_224` (SigLIP-B/16) | 224 | 2,438.7 | ~14 min |
| `vit_base_patch16_siglip_384` | 384 | 796.2 | ~42 min |
| `vit_so400m_patch14_siglip_384` (≈ SigLIP 2 SO400M-384) | 384 | 153.9 | ~3.6 h |
| `eva02_large_patch14_448` (WD EVA02-L tagger v3 backbone) | 448 | 102.5 | ~5.4 h |
| `vit_large_patch14_clip_336` | 336 | 291.6 | ~1.9 h |

Caveats:

- SigLIP 2 rows are approximated by the SigLIP rows of the same architecture [derived].
- Real pipelines are usually bound by **decode and resize**. Phoenix should embed from its *existing thumbnails*, since Eagle already stores a `_thumbnail.png` per item ([eagle_android](https://github.com/kkkevvvinnn/eagle_android)). That avoids decoding multi-MB originals.
- Budget for 2–5× slower wall time than the table [unverified estimate].
- Apple Silicon (MLX/CoreML) is likely several times slower than a 4090 for these backbones [unverified estimate; no primary benchmark fetched].

**Generative VLMs.**

- Moondream's vendor benchmark (Photon engine, batch 1 latency and peak req/s on ChartQA with prefix caching) ([moondream.ai](https://moondream.ai/)):
  - L4: 6.9 req/s, so 2M takes ~3.4 days [derived].
  - RTX PRO 6000: 38.8 req/s, ~14 h [derived].
  - A10: 7.2 req/s, ~3.2 days [derived].
  - These are short answers; long captions are slower.
- A 4–8B VLM on a consumer GPU through llama.cpp or Ollama at roughly 1–5 captions/s takes **4.6–23 days for 2M** [unverified estimate; derived from 2M ÷ rate].
- **Conclusion:** do not caption the whole library by default. Caption on demand, for new imports, or for filtered subsets. Embeddings plus tagger cover the backfill overnight.

### B.1.4 Video

- **Keyframe extraction:** PySceneDetect (BSD-3) detects cuts and fades with Adaptive, Content, Hash, Histogram and Threshold detectors, and can `save-images` per scene ([scenedetect.com](https://www.scenedetect.com/)).
- **Proposed pipeline** [design proposal]:
  1. Run scene detection, plus a uniform cap (e.g. ≤1 frame per 10 s, ≤32 frames per video).
  2. Embed each frame with SigLIP.
  3. Item-level embedding = mean, plus keep the per-frame vectors for "find the moment" search.
  4. Tags = union of frame tags weighted by frame coverage.
  5. Optional VLM pass over a storyboard grid of 4–9 keyframes in one image to save tokens.
- Native video VLMs: Qwen3-VL claims long-video recall with timestamp alignment ([card](https://huggingface.co/Qwen/Qwen3-VL-8B-Instruct)). SmolVLM2 has video variants ([card](https://huggingface.co/HuggingFaceTB/SmolVLM2-2.2B-Instruct)). Too slow for 2M-scale backfill; useful on demand.

### B.1.5 Remote options and cost per 1M images

**Token rules from primary docs:**

- **Claude:** ⌈w/28⌉×⌈h/28⌉ visual tokens ([vision](https://platform.claude.com/docs/en/build-with-claude/vision)).
  - Claude 4.7+ models use the high-resolution tier: max 2,576 px and 4,784 tokens. Others: 1,568 px and 1,568 tokens. A 1000×1000 image costs 1,296 tokens.
- **OpenAI (current models):** 32 px patches, `ceil(w/32)×ceil(h/32)` × a model multiplier (1.2 for gpt-5.4-nano/mini and the 5.6 family; 1.5 for deprecated gpt-5-nano). `low` detail fits within 512×512 ([vision](https://developers.openai.com/api/docs/guides/images-vision)).
- **Gemini:** 258 tokens if both sides ≤384 px; larger images are tiled at 258 tokens per tile ([image understanding](https://aistudio.google.com/docs/image-understanding)).

**Prices (per 1M tokens, input/output):**

- Claude Haiku 5.5: $0.10/$0.50, batch $0.05/$0.25 (prompts ≤100k tokens). Claude Haiku 4.5: $1/$5, batch $0.50/$2.50 ([Claude pricing](https://platform.claude.com/docs/en/about-claude/pricing)).
- Gemini 2.5 Flash-Lite: $0.10/$0.40, batch $0.05/$0.20. Gemini 3.1 Flash-Lite: $0.25/$1.50 ([Gemini pricing](https://aistudio.google.com/docs/pricing)).
- OpenAI gpt-6-luna: $0.10/$0.50, batch $0.05/$0.25. gpt-5.4-nano: $0.20/$1.25, batch $0.10/$0.625 ([OpenAI pricing](https://developers.openai.com/api/docs/pricing)).
- OpenRouter Qwen3-VL-8B (Parasail): $0.25/$0.75 ([OpenRouter](https://openrouter.ai/qwen/qwen3-vl-8b-instruct)).
- Moondream Cloud: $0.06 per 1K images ([moondream.ai](https://moondream.ai/)).

**Cost estimate [derived].**

- Assumptions: image downscaled to 512×512 (384×384 for Gemini to hit the 258-token floor); 200 text prompt tokens; 100 output tokens of JSON tags or caption; no thinking tokens; no prompt caching.
- Formula: `cost = 1M × [(img_tok + 200) × in_price + 100 × out_price] / 1M`.

| Model | img tokens | Standard / 1M images | Batch / 1M images |
|---|---|---|---|
| Gemini 2.5 Flash-Lite (384²) | 258 | 458×0.10 + 100×0.40 = **$86** | **$43** |
| Claude Haiku 5.5 (512²: 19×19) | 361 | 561×0.10 + 100×0.50 = **$106** | **$53** |
| OpenAI gpt-6-luna (512²: 256×1.2, multiplier assumed [unverified]) | 308 | 508×0.10 + 100×0.50 = **$101** | **$51** |
| OpenAI gpt-5.4-nano (512²) | 308 | 508×0.20 + 100×1.25 = **$227** | **$113** |
| Qwen3-VL-8B via OpenRouter (image tokens assumed ~324 [unverified]) | ~324 | ~524×0.25 + 100×0.75 ≈ **$206** | n/a |
| Moondream Cloud | per image | **$60** | n/a |
| Claude Haiku 4.5 (512²) | 361 | 561×1 + 100×5 = **$1,061** | **$530** |

For the owner's 2M items, double these figures. Prompt caching of a shared system prompt could lower the text share; cache hits cost 0.1× base on Haiku ([Claude pricing](https://platform.claude.com/docs/en/about-claude/pricing)). Whether a ~200-token prompt meets the minimum cacheable length is [unverified].

## B.2 Prior art for safe bulk agent actions

- **MCP:**
  - The tools spec says there "SHOULD always be a human in the loop with the ability to deny tool invocations", and clients should show tool inputs and confirm sensitive operations ([tools spec](https://modelcontextprotocol.io/specification/2025-06-18/server/tools)).
  - `ToolAnnotations`:
    - `readOnlyHint` (default false);
    - `destructiveHint` (default true, meaningful only when not read-only);
    - `idempotentHint` (default false);
    - `openWorldHint` (default true).
    - "Clients should never make tool use decisions based on ToolAnnotations received from untrusted servers" ([schema.ts](https://raw.githubusercontent.com/modelcontextprotocol/modelcontextprotocol/main/schema/2025-11-25/schema.ts)).
  - `outputSchema` / `structuredContent` let a tool return typed JSON ([tools spec](https://modelcontextprotocol.io/specification/2025-06-18/server/tools)). Use them to return the ChangeSet.
- **Claude Code checkpoints:**
  - Each prompt creates a checkpoint, and `/rewind` restores code, conversation or both ([checkpointing](https://code.claude.com/docs/en/checkpointing)).
  - Its documented limits are the lesson for Phoenix: changes made outside the tracked edit tools (Bash) are not tracked, and restoring can discard concurrent external edits.
  - So **every mutation must go through the op log**, and undo must check preconditions.
- **Cursor-style agent review:**
  - Live diff while the agent works, Stop and redirect, and a "Review → Find Issues" pass over proposed edits ([agent review docs](https://docs.grok.com/build/agents-window/learn/reviewing-testing); `cursor.com/docs/agent/review` redirects there).
  - That page did not describe per-hunk accept/reject.
- **Notion AI:**
  - Inline edits offer "accept or discard those changes, or have Notion AI try again" ([FAQ](https://www.notion.com/help/notion-ai-faqs)).
  - Plan Mode: read-only planning, then "Approve plan" before any write ([blog](https://blog.notionfacile.fr/notion-plan-mode/)) [secondary; official article not fetched].
- **Linear agent:** acts directly within the user's permissions. Approval happens only if the user's own instructions ask for it, and no undo is documented ([Linear agent](https://linear.app/docs/linear-agent)). This is the counter-example: Phoenix should not rely on prompt-level approval.
- **Terraform plan/apply:** `plan` describes changes without applying them. `plan -out=FILE` saves a plan that `apply` then executes, rather than re-planning ([terraform plan](https://developer.hashicorp.com/terraform/cli/commands/plan)).
  - That page documents no stale-plan detection. The staleness check below is Phoenix's own addition.
- **Lightroom / Apple Photos** bulk "sync settings" and history panels: not verified. The Adobe help page returned 403.

## B.3 Proposed design

### B.3.1 Tool split

**Query tools.** `readOnlyHint: true`, auto-approved:

- `search_items(query, filters, limit, cursor)`: text, semantic and filter search. Returns ids plus a compact summary.
- `count_items(query, filters)`, `facet(query, field)`: so the model can reason about scale before acting.
- `get_items(ids, fields)`, `get_thumbnail(id, size)`: the model can *look* at a sample.
- `list_tags(prefix)`, `list_folders()`, `tag_stats(tag)`, `similar_items(id, k)`.
- `get_changeset(id)`, `list_history(limit)`, `list_jobs()`, `review_queue_stats(job_id)`.

**Proposal tools.** Not read-only, but non-mutating to the library: they write only a draft ChangeSet.

- `propose_changes(selection, ops[], rationale) → ChangeSet` (draft).
- `propose_autotag_job(spec) → JobDraft`.

**Commit tools.** `destructiveHint` per op type. In the sidebar, the user's click is the commit. Over MCP, gated by policy (Open decision 4):

- `apply_changeset(id, expected_hash)`, `undo(op_id)`, `redo(op_id)`.
- `review_suggestions(job_id, accept_ids[], reject_ids[])`.

The model never gets a direct `add_tag(item, tag)` tool. Every mutation is a ChangeSet, even a single item, so preview, undo and audit share one code path.

### B.3.2 ChangeSet object

```jsonc
{
  "id": "cs_01J…",
  "status": "draft|applied|undone|expired|conflicted",
  "created_by": {"kind": "sidebar|mcp|job|user", "agent": "…", "model": "…"},
  "rationale": "Tag all untagged screenshots containing code as `code`",
  "selection": {
    "query": {"text": "screenshot", "filters": {"tags": {"none": true}}}, // the query used
    "frozen_ids_ref": "blob://cs_01J/ids.u64",   // materialised id list (can be 500k), not inlined
    "count": 41230,
    "hash": "sha256:…"                           // hash of sorted ids; apply requires it
  },
  "ops": [
    {"op": "tag.add", "tags": ["code"]},
    {"op": "folder.add", "folder_id": "F123"}
    // also: tag.remove, tag.rename(global), rating.set, annotation.set, item.trash, item.move_file …
  ],
  "preconditions": {"per_item_version": true},   // each item's version/mtime captured at proposal
  "preview": {
    "sample_ids": ["…24 ids stratified across the selection…"],
    "per_op_counts": {"tag.add:code": {"would_change": 40102, "already_has": 1128}},
    "excluded": {"locked": 0, "missing_file": 3}
  },
  "risk": {"destructive": false, "touches_files": false, "eagle_writes": 41230},
  "estimate": {"duration_s": 95},
  "expires_at": "…"
}
```

**UI rendering:**

- A header with counts per op.
- A thumbnail grid of the stratified sample, with "show all" virtualised over `frozen_ids_ref`.
- A per-item diff badge (`+code`).
- Toggles to drop individual items or ops.
- One **Apply** button that names the action ("Add `code` to 40,102 items").

Destructive or file-touching ops (trash, move, rename on disk, global tag rename or merge) get a second, typed confirmation.

**Apply semantics:**

1. Check that `selection.hash` and the expiry are unchanged.
2. Re-check per-item preconditions. Items that changed since the proposal are skipped and listed (`conflicted`), never silently overwritten.
3. Write in one DB transaction.
4. Append one `OpLogEntry` holding the inverse ops (e.g. `tag.add` → remove only from items that did *not* already have the tag).
5. Then run Eagle write-back if Eagle files are the source of truth (Open decision 1).

### B.3.3 Operation log and undo

- An append-only `op_log`: `(op_id, changeset_id, actor, ts, forward_ops, inverse_ops, affected_ids_ref, item_versions_before/after)`.
- **Undo** = apply `inverse_ops` as a new ChangeSet with its own preconditions. If an item was edited after the op, skip it and report it, the same rule as apply. **Redo** re-applies the forward ops.
  - Linear history per library, plus "undo this specific op" when there are no conflicts.
- Destructive ops are made reversible by design: `item.trash` is a soft delete with retention; file moves keep the old path in the inverse.
- Global ops (tag rename or merge) store the full before-state mapping.
- **Provenance on every tag assignment:** `source` (user, changeset id, job id), `model`, `model_version`, `confidence`. This enables "revert everything model X did" and "show tags added by AI last week" as plain queries.

### B.3.4 Auto-tagging rules as persisted jobs with review queues

```jsonc
{
  "job_id": "job_…",
  "name": "Tag UI screenshots",
  "scope": {"query": {"folder": "Inbox"}, "include_new_imports": true},
  "model": {"provider": "local-onnx", "id": "siglip2-so400m-384", "version": "…"},
  "vocabulary": ["ui", "dashboard", "mobile", "dark-mode"],   // or "tagger:wd-v3" / "vlm:free-form"
  "thresholds": {"auto_accept": 0.92, "suggest": 0.55, "per_tag": {"dark-mode": 0.8}},
  "mode": "suggest_only | auto_accept_above_threshold",
  "budget": {"max_items": 50000, "max_cost_usd": 20},
  "schedule": "on_import | nightly | manual"
}
```

- The job writes **suggestions**, not tags: `(item_id, tag, score, model, job_id)`.
- Suggestions above `auto_accept` are batched into a ChangeSet per run. With `auto_accept_above_threshold` it is applied automatically, but still logged and undoable as one op.
- **Review queue UI:** group by tag; a grid of items, sorted by score, around the threshold. Keyboard accept/reject (Hydrus's swipe-archive clients are prior art: [Client API apps](https://hydrusnetwork.github.io/hydrus/client_api.html)). "Accept all above X" produces one ChangeSet.
- **Calibration:** accepted and rejected decisions feed per-tag threshold suggestions, e.g. pick the score where precision ≥ 0.95 on reviewed examples. For zero-shot SigLIP tags this matters because raw cosine scales differ per label.
- Before a run, show an **estimate**: item count × measured local img/s, or × tokens × price for remote (§B.1.5).

### B.3.5 Sidebar conversation flow

1. User: "tag all my untagged screenshots that show code".
2. The agent calls `count_items` and `search_items`, then `get_thumbnail` on a few items to verify its interpretation. Query tools only.
3. The agent calls `propose_changes`. The sidebar renders the ChangeSet card: the plan as plain steps, counts, the sample grid, and the risk line.
4. The user edits (drops items, changes the tag) or approves. Apply runs, and a toast offers **Undo**.
5. For a recurring need, the agent offers `propose_autotag_job`, and the user approves the job and its thresholds.

## B.4 Model provider abstraction

- **One internal trait for each capability, not each vendor:**
  - `Embedder` (image and text to vector; model id plus dims plus version).
  - `Tagger` (image to `(tag, score)[]`).
  - `Captioner/VLM` (image(s) plus prompt plus JSON schema to structured output).
  - `ChatAgent` (tool calling).
- **Backends:**
  - **In-process:** ONNX Runtime for Embedder and Tagger [ort unverified].
  - **OpenAI-compatible HTTP:** covers llama.cpp `llama-server`, Ollama `/v1`, mlx-vlm server, OpenRouter and many hosted providers ([llama.cpp](https://github.com/ggml-org/llama.cpp/blob/master/docs/multimodal.md), [Ollama compat](https://docs.ollama.com/api/openai-compatibility), [mlx-vlm](https://github.com/Blaizzy/mlx-vlm)).
  - **Native adapters** where they add value: Anthropic, Gemini and OpenAI batch APIs for the 50% discounts ([Claude pricing](https://platform.claude.com/docs/en/about-claude/pricing), [Gemini pricing](https://aistudio.google.com/docs/pricing), [OpenAI pricing](https://developers.openai.com/api/docs/pricing)).
  - Eagle's AI SDK uses the same three-way split, with provider ids `openai`, `ollama`, `openai-compatible`, and warns against hard-coding models ([AI SDK](https://developer.eagle.cool/plugin-api/extra-module/ai-sdk) [unverified, search summary]).
- **Capability probing:** vision support, JSON-schema support (Ollama's compat layer confirms JSON mode only), max images per request, and image token formula for cost estimates.
- **Privacy flag per provider:** local or remote. Remote jobs show what leaves the machine (thumbnail size, count) in the job preview.
- **Embedding versioning:** vectors are keyed by `(model_id, version, preprocess)`. Changing the model triggers a background re-embed job, as in Immich ([search docs](https://docs.immich.app/features/searching)).

### MCP server exposure

- Phoenix's server exposes the same tool registry over MCP (Streamable HTTP for remote, stdio shim for local), using `outputSchema` / `structuredContent` for ChangeSets ([tools spec](https://modelcontextprotocol.io/specification/2025-06-18/server/tools)).
- Annotations: query tools are `readOnlyHint: true`; `propose_*` are `readOnlyHint: false, destructiveHint: false, idempotentHint: false`; `apply_changeset` and `undo` are `destructiveHint: true`. These are hints only ([schema.ts](https://raw.githubusercontent.com/modelcontextprotocol/modelcontextprotocol/main/schema/2025-11-25/schema.ts)), so enforcement happens server-side:
  - **Per-client access keys with scopes** (`read`, `propose`, `apply:additive`, `apply:all`), modelled on Hydrus's per-app 64-hex keys and permission dialog ([Client API](https://hydrusnetwork.github.io/hydrus/client_api.html)).
  - **Default scope `read` + `propose`.** Proposals from external agents appear in Phoenix's UI (desktop and mobile) as pending ChangeSets for a human to apply. This matches Refto's ask-before-changing behaviour ([llms.txt](https://refto.one/llms.txt)), but adds a reviewable diff and undo.
  - Size caps per scope (e.g. `apply:additive` ≤ 1,000 items), rate limits, and an audit view of every MCP call ([tools spec security section](https://modelcontextprotocol.io/specification/2025-06-18/server/tools)).
- Publish an `llms.txt` and an MCP server card, as Refto does ([home](https://refto.one/)), so external agents discover the propose/apply contract.
