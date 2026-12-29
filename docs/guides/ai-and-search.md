# AI Capabilities, Auto-Tagging & Search

You can search, filter and tag images on your device. Installing models or plugins contacts their download hosts. If you choose a remote AI provider, it receives your requests and the library details needed to answer them.

## 1. Local AI & Bring-Your-Own Providers

Configure models in **Preferences → AI Models**:

- **Local servers:** Connect to **Ollama** (`127.0.0.1:11434`), **LM Studio** (`127.0.0.1:1234`), **vLLM**, or Suzaku's managed **llama.cpp** server with verified local model downloads.
- **Remote BYOK providers:** OpenAI, Anthropic, Google Gemini, DeepSeek, Mistral, xAI, Moonshot, Qwen, OpenRouter, Groq, Together, Fireworks, Cerebras, Azure OpenAI, Amazon Bedrock, or any custom OpenAI-compatible endpoint.
- **Security:** API keys are stored in your OS keychain and scrubbed from error output. Chat models receive metadata only — never raw image bytes.

## 2. Library Assistant (with Reviewable Changes & Undo)

Open the **Assistant** panel to triage and query your library in natural language:

- Works out of the box with a built-in deterministic local assistant, or connect any configured chat model for streaming responses with tool calling.
- Supported tools include searching, summarizing formats, finding untagged items or duplicates, navigating folders, describing images, and proposing ratings, favorites, or seen flags.
- **Safety first:** The assistant can never silently edit, trash, or change settings. Every proposed edit appears as a reviewable **ChangeSet** card that applies in one atomic database transaction and can be undone with a single click.

## 3. AI Image Descriptions & Tag Suggestions

- Select any image and click **AI Description** in the inspector to generate a caption and up to 8 clickable tag suggestions using your configured vision model (local `llama-server` + `mmproj` or a remote vision model).
- Before sending an image to a remote host, Suzaku always asks for explicit confirmation and sends only an in-memory JPEG scaled to at most 1280 px on the longest side.

## 4. Optional AI & Metadata Plugins

Install optional plugins from **Settings → Plugins → Plugin Store** (source: [`Fredddi43/suzaku-plugins`](https://github.com/Fredddi43/suzaku-plugins)):

- **Suzaku Autotagger (`wd3-auto-tagger`):** Local WD v3 ONNX auto-tagging for batch tagging and suggested tags in the inspector, with SHA-256 verified on-demand model/runtime downloads.
- **ComfyUI Prompt Extractor (`comfyui-prompt-extractor`):** Extracts generation prompts and parameters from PNG/WebP metadata.

## 5. Fast Filtering, Hierarchical Tags, OCR, GPS & Similarity Search

- **Search scopes & on-device OCR:** Search across names, tags, folders, extensions, URLs, notes, item comments, and locally extracted image text (OCR via Apple Vision on macOS, Windows OCR on Windows, and multilingual Tesseract on Linux) with FTS5 and trigram matching. Toggle **Image text (OCR)** and other fields in the search-box scope menu.
- **Hierarchical parent-child tags:** Organize tags into parent-child trees in the sidebar (drag-and-drop reparenting or API). Filtering by a parent tag (`tag:<name>` / `#<name>`) matches its descendants recursively; use `exact_tag:<name>` (or `-exact_tag:<name>`) when you want direct assignments only.
- **GPS EXIF & geographic search:** Indexed photo GPS coordinates support `has:gps`, `-has:gps`, and WGS-84 bounding-box queries (`bbox:minLat,minLon,maxLat,maxLon`) in both the search bar and Smart Folders.
- **Multi-facet filter bar:** Combine `Color` (OKLab palette bins + custom hex with tolerance), `Tags` (include/exclude, Any/All, hierarchical expansion), `Folder`, `Shape` / aspect ratio, `Rating`, `Types`, `Unseen`, `Favorites`, dates (relative presets or custom ranges), dimensions, file size, and duration.
- **Visual similarity & deduplication:** Right-click any image to find visually similar items (ranked by palette, perceptual hash, and mean-color grid) or open **Duplicates** for exact BLAKE3 and perceptual matches.

For implementation details, see [AI providers and local models](../architecture/ai-providers.md) and [Filters, search scope, and image search](../architecture/filters-search-view.md).
