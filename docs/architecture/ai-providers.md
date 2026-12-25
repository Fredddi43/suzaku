# AI providers and local models

Everything here is in `crates/phoenix-ai` (registry, requests, downloads, runtime) and
`crates/phoenix-desktop` (`ai_settings.rs`, `ai_settings_ui.rs`, `ai_keys.rs`, `ai_models.rs`).

## What runs today

- **Connection tests, model lists, local downloads and the managed llama.cpp server** run from
  **Preferences → AI Models**.
- **Assistant chat** uses the *chat* task model (`assistant_llm.rs`). With none picked the assistant
  is exactly the built-in local one.
- **Image descriptions** use the *vision* task model (`ai_vision.rs`), from the inspector's
  **AI description** block and the assistant's `describe_image` tool.
- **Embeddings** is recorded only. The library stores no image or text embeddings, the
  similar-image search ranks by palette, perceptual hash and a mean-colour grid
  (`image_search.rs`), and `phoenix_ai::embeddings` has no consumer in the app, so wiring a
  model in would mean building and filling an index over every item: it is left for a feature
  that does that on purpose, not switched on by a setting.

## The assistant with a model

- **Streaming:** the reply arrives into a live card (OpenAI-style and Anthropic server-sent
  events, parsed in `phoenix_ai::stream`); **Stop** cancels the request and keeps the text so far.
  A provider that ignores `stream` still works (its text arrives at once).
- **Tools:** the assistant's existing library actions are the model's tools: `get_app_state`,
  `find_untagged_items`, `find_duplicates`, `summarize_formats`, `search`, `navigate`,
  `clear_filters`, `describe_image`, and the proposal tools `propose_rating`, `propose_favourite`
  and `propose_seen`. The proposal tools build the same ChangeSet card as before, which the user
  applies or rejects. The model has **no** tool that edits, trashes or changes settings.
  Suzaku runs tools for up to three rounds. A fourth reply can finish the answer.
  All rounds use the account and model selected when the message was sent.
- **Apply and Undo:** Apply writes every op of the card through the library's op log
  (`phoenix_db::op_log`) in one transaction, recorded with actor `assistant`; Undo reverts it in
  one transaction from the inverses recorded then. The card shows Applied only after all its ops
  were written. Read-Only Mode, a running Action, no open library or a failing op leave it
  Proposed and the toast says why. The in-memory catalog is patched in place, as after the
  desktop's own edits, so it stays warm. The desktop's own Undo history is cleared, and the
  toast says so when there was any. A message's Revert and Delete open a confirmation line below
  the message's buttons; its Confirm ignores clicks for 500 ms after it opens, so a double click
  never confirms. A deleted thread comes back from the toast's Undo.
- **No native tools?** Providers whose API has none (Perplexity) or models whose list entry says
  so use a structured-JSON protocol (`phoenix_ai::tools_fallback`: the tools are described in the
  system prompt and the model answers `{"reply", "call"}`); a model that rejects `tools` at run
  time is retried that way once. That path does not stream the raw JSON.
- **History:** per thread, the visible messages of the active thread (last 20, about 12,000
  characters); tool steps are kept only within one answer. Switching or deleting a thread drops
  an answer still being written.
- **Errors** are classified (`ChatErrorKind`) and explained in the thread: a key the provider
  rejected, rate limit or quota (with `Retry-After` when sent), a model that does not exist, no
  connection, a server error. The provider's message is shown with the key scrubbed from it.
- **Privacy:** the chat model receives text, item ids and metadata (names, counts, ratings,
  folders), never image bytes; the line above the composer names the host when it is not this
  computer. Image bytes only go through the vision task.

## Image descriptions

The **AI description** block (image items only; videos and formats the app cannot decode are
refused) runs the vision pick: a llama-server on this computer with its mmproj, or a remote vision
model. A remote account (decided from its real base URL) is asked first, every time: "This sends a
copy of the image (scaled down) to <host>. Send it?" Only a JPEG copy with the longest side at most
1280 px is built in memory and sent; nothing is written to disk. The model's caption and up to
eight tags show in the inspector and change nothing by themselves: **Save as note** writes the
annotation (an undoable edit in Suzaku's database, never an Eagle file) and a tag chip adds that tag
when clicked. The inspector's existing *suggested tags* are produced elsewhere and are not touched;
descriptions are not stored.

## The registry

`phoenix_ai::providers::REGISTRY` is data: one row per provider with id, name, group, API family,
base URL, chat and embeddings paths, model-list URL and format, auth style, the key's conventional
environment variable, capability flags (chat, vision, tools, embeddings, streaming) and how far its
address and sign-in were checked (`Verification`).

Almost every provider speaks the OpenAI chat-completions dialect, so one family covers them. Only
APIs that truly differ get their own: **Anthropic** (Messages API, `x-api-key` and
`anthropic-version: 2023-06-01`) and **Azure OpenAI** (the deployment is in the URL, `api-key`
header, `api-version=2024-10-21`). Gemini and Amazon Bedrock both publish OpenAI-compatible
endpoints, so they are data rows (Gemini lists models through Google's native API with an
`x-goog-api-key` header; Bedrock uses a Bedrock API key as a bearer token, not SigV4).

| Provider | Base URL | Checked |
|---|---|---|
| OpenAI | `https://api.openai.com/v1` | address answers; docs page not read |
| Anthropic | `https://api.anthropic.com/v1` | docs |
| Google Gemini | `https://generativelanguage.googleapis.com/v1beta/openai` | docs |
| DeepSeek | `https://api.deepseek.com` | docs |
| Mistral | `https://api.mistral.ai/v1` | address answers; docs page not read |
| xAI | `https://api.x.ai/v1` | docs |
| Moonshot (Kimi) | `https://api.moonshot.ai/v1` | docs |
| Qwen (DashScope) | `https://dashscope-intl.aliyuncs.com/compatible-mode/v1` (China: `dashscope.aliyuncs.com`) | docs |
| Zhipu / Z.ai | `https://api.z.ai/api/paas/v4` | docs |
| Perplexity | `https://api.perplexity.ai` (no `/v1`; no model list) | docs |
| OpenRouter | `https://openrouter.ai/api/v1` | docs |
| OpenCode Zen | `https://opencode.ai/inference/openai/v1` (list: `/inference/v1/models`) | docs |
| OpenCode Zen (Claude) | `https://opencode.ai/inference/anthropic/v1` | docs |
| OpenCode Go | `https://opencode.ai/inference/go/openai/v1` (needs an `x-opencode-session` header) | docs |
| Groq | `https://api.groq.com/openai/v1` | docs |
| Together AI | `https://api.together.ai/v1` | docs |
| Fireworks AI | `https://api.fireworks.ai/inference/v1` | docs |
| Cerebras | `https://api.cerebras.ai/v1` | docs |
| Azure OpenAI | `https://{resource}.openai.azure.com` | docs |
| Amazon Bedrock | `https://bedrock-runtime.{region}.amazonaws.com/openai/v1` | docs |
| Ollama / LM Studio / llama.cpp | `http://127.0.0.1:11434/v1` / `:1234/v1` / `:8080/v1` | docs |
| vLLM | `http://127.0.0.1:8000/v1` | paths in docs; default port not on the page read |
| Custom OpenAI-compatible | any base URL | unverifiable by nature |

"Docs" means the provider's official documentation was read for the base URL and auth, and an
unauthenticated call to the path got a 401/403 (not a 404). Not live-tested with keys: no real
key was used anywhere. Moonshot's China endpoint, Zhipu's `bigmodel.cn` endpoint and Bedrock model
lists were not exercised; Gemini's OpenAI-compatible `/models` returned 404 unauthenticated, so
Gemini lists models through the native API instead.

OpenCode's list covers every endpoint it serves; entries that need the Responses or generate-content
API (the GPT and native Gemini models) cannot be called by the shared client, so the list is
filtered to the models offering the account's API (`chat-completions`, or `messages` for the Claude
row).

## Requests and the privacy gate

`phoenix_ai::wire` builds requests and parses responses as pure functions (tested against
recorded and documented response shapes, no live calls); `phoenix_ai::client::ProviderClient` sends
them. One check, `wire::check_images`, runs before every family's builder: an image-bearing message
is refused unless the caller says images may go to this endpoint (a loopback host, or an explicit
opt-in). A key only travels in a header, never in a URL, and request debug output and error text
are scrubbed of it.

Whether an account is "remote" is decided from its **actual base-URL host**, never from the preset
it came from (an "Ollama" account can point anywhere). Choosing a remote account for the vision
task shows "Library images will be sent to <host>". Changing the account or model
invalidates a pending image confirmation.

## Keys

Keys live in the operating system's keychain (`keyring`: Credential Manager, macOS Keychain, the
Secret Service on Linux), never in `desktop_settings.json`, an export, a log or a URL. The account
stores `key_hint` (the last four characters) for display. An account can instead name an
environment variable (`api_key_env`); the importer keeps its existing rules (key-shaped names only,
no `AWS_…`-style credentials, a confirmation before a key variable meets an unfamiliar host).

Each keychain entry belongs to one account id and HTTP origin (scheme, host and port).
Changing the origin requires a new key or an explicit choice to move the saved key.
Config imports preserve local model settings and cannot replace the managed server account.
Provider requests refuse redirects and cross-origin model lists. The response limit is 16 MiB.

There is **no plaintext fallback**: with no keychain reachable (a Linux box without a Secret
Service), saving a key fails and the message points at the environment variable. Keychain calls run
on worker threads. The Windows and macOS keychain backends are not exercised on the Linux machine
this was built on; the failure path (no Secret Service) was.

## Local models

- **Catalogue** (`phoenix_ai::local_models::CATALOG`): Qwen3-VL 2B / 4B / 8B and Gemma 3 4B / 12B
  (vision, with their mmproj files) and Qwen3 1.7B / 4B / 8B / 14B (text), all Q4_K_M. Each file is
  pinned to a Hugging Face commit with its size and sha256. Video-memory figures are estimates
  (download size + about 1 GB).
- **Downloads** (`downloader.rs`, shared with the desktop Autotagger's model downloads) write
  `<file>.part`, resume with an HTTP `Range` request (a server that ignores it restarts the
  file), can pause and cancel, hash the whole file at the end and only then rename it into place. A wrong hash deletes the file. Each model lives in its own folder under the models
  folder, which is configurable and may not be inside a photo library folder.
- **A model file you point at** (`.gguf`, plus an mmproj for vision) is read in place after its GGUF
  header is checked (architecture, projector vs model, complete split shards).
- **Runtime:** Suzaku bundles no inference runtime, so it installs llama.cpp's own prebuilt
  `llama-server` on demand (`phoenix_ai::llama_runtime`, release b13171, every archive pinned by
  size and sha256; Vulkan or CPU on Windows and Linux, CUDA as an option, Metal on a Mac) and runs
  it as a child process listening on 127.0.0.1 only. A runtime download keeps the installer small
  and lets a model crash without taking the UI down. Archives are unpacked after every entry is
  checked for path escapes. To move to a newer llama.cpp, replace `PINNED_TAG` and the `ASSETS`
  rows with the size and `sha256:` digest GitHub lists for each archive.
- **Servers already running** (Ollama, LM Studio, llama.cpp, vLLM) are found only when you press
  **Detect**; nothing is probed on its own.

Checked end to end on Linux: the pinned CPU runtime was downloaded and unpacked, Qwen3 1.7B was
downloaded with its sha256 verified, `llama-server` loaded it, and `ProviderClient` listed its model,
chatted and passed a connection test. Windows (the main platform) and macOS paths are covered by unit
tests (asset selection, argument building) but were not run.
