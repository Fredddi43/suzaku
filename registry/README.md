# Suzaku Community Plugin Registry

Welcome to the community plugin registry for **Suzaku**. Anyone can publish a Suzaku plugin to the [Suzaku Community Plugin Directory](../website/plugins.html) and the in-app Plugin Store feed (`website/plugins-source.json`) by opening a **1-file Pull Request**.

Adding a source JSON feed in Suzaku only populates the Plugin Store catalog — Suzaku **never** auto-installs plugins without explicit user action.

---

## Submit a Plugin in 3 Steps

### Step 1 — Host your plugin on GitHub with a `plugin.json` manifest

Publish a public GitHub repository containing a valid Suzaku `plugin.json` manifest at the repository root (or at a custom relative `manifestPath`, such as `plugins/my-plugin/plugin.json`).

Your `plugin.json` should declare the same `id` as your registry submission file, along with its `name`, `version`, `author`, `description`, `capabilities`, and actions/theme overrides.

### Step 2 — Add one file: `registry/plugins/<id>.json`

Fork this repository and create a single JSON file at `registry/plugins/<id>.json` where `<id>` matches the `"id"` field inside the file (lowercase ASCII letters, digits, `_`, `-`, max 64 characters).

```json
{
  "id": "my-awesome-plugin",
  "repo": "your-github-handle/suzaku-my-awesome-plugin",
  "name": "My Awesome Plugin",
  "summary": "Short, clear description of what your plugin adds to Suzaku.",
  "category": "Workflow",
  "tags": ["workflow", "export", "batch"],
  "capabilities": ["ToolbarAction", "BatchMacro"],
  "permissions": ["library:read", "export:files"],
  "author": "Your Name",
  "version": "1.0.0",
  "homepage": "https://github.com/your-github-handle/suzaku-my-awesome-plugin",
  "manifestPath": "plugin.json",
  "license": "MIT"
}
```

### Step 3 — Validate locally and open a Pull Request

Run the offline validator before pushing:

```bash
node scripts/build_plugin_registry.mjs --validate
```

Then open a Pull Request targeting `main`. The `Plugin Registry` GitHub Action automatically validates your JSON against [`registry/schema.json`](./schema.json) and runs the registry test suite.

---

## Field Reference

| Field | Required | Notes |
| --- | --- | --- |
| `id` | Yes | `^[a-z0-9][a-z0-9_-]{0,63}$`, must match filename `<id>.json`, lowercase ASCII letters/digits/`-`/`_` only. |
| `repo` | Yes | Public GitHub repository in `owner/repo` format. |
| `name` | Yes | Display name (2–120 characters). |
| `summary` | Yes | Concise description (10–400 characters). |
| `category` | Yes | One of: `AI & Tagging`, `Media & Formats`, `Workflow`, `Themes & UI`, `Integrations`. |
| `tags` | Yes | 1–10 unique lowercase slug tags (`^[a-z0-9][a-z0-9-]{0,31}$`). |
| `capabilities` | Yes | 1–16 unique Suzaku capabilities (`ThemeOverride`, `ToolbarAction`, `InspectorPanel`, `ContextMenu`, `AutoTagger`, `BatchMacro`, `CommandHook`, `WasmModule`, `DeviceControl`, `RunnerPanel`). |
| `permissions` | Yes | 0–32 unique audited permissions (`library:read`, `library:write`, `tags:write`, `folders:write`, `metadata:read`, `metadata:write`, `export:files`, `clipboard:write`, `theme:override`, `ui:panel`, `ui:toolbar`, `network:local`, `network:https`, `process:exec`, `wasm:sandbox`). |
| `author` | No | Display name for the author/team (defaults to GitHub `owner`). |
| `version` | No | Fallback SemVer used offline or before your first GitHub release. |
| `homepage` | No | Optional `https://` documentation or project URL. |
| `manifestPath` | No | Relative path to `plugin.json` in your repo (defaults to `"plugin.json"`). |
| `branch` | No | Fallback git branch (defaults to `"main"`, overridden by GitHub `default_branch` when online). |
| `minSuzakuVersion` | No | Minimum supported Suzaku version (e.g. `"0.1.0"`). |
| `license` | No | SPDX license identifier (e.g. `"MIT"`, `"Apache-2.0"`, `"AGPL-3.0-only"`). |
| `verified` / `featured` / `starterTemplate` | No | Maintainer-managed flags; leave unset in community PRs. |

---

## Auto-Populated Metadata from GitHub

Once your PR is merged, the scheduled `Plugin Registry` workflow runs `node scripts/build_plugin_registry.mjs --build --fetch-github` daily (and on manual dispatch) to enrich `website/plugins-source.json` directly from your repository:

- **Latest release version** from GitHub Releases (or your `plugin.json` manifest version)
- **Star count** and **last updated timestamp** from the GitHub repository API
- **Manifest URL** (`raw.githubusercontent.com/<owner>/<repo>/<default_branch>/<manifestPath>`)
- **SHA-256 integrity digest** computed from the fetched `plugin.json` manifest bytes

If a repository is temporarily unreachable or GitHub API rate limits apply, the generator falls back gracefully to your submission metadata without dropping your listing.

---

## Security & Clean-Room Guidelines

All community submissions must follow these rules:

1. **Honest permission declarations:** Every `capabilities` and `permissions` entry must accurately reflect what your plugin does. Plugins executing external scripts must declare `CommandHook` and `process:exec`; sandboxed WebAssembly modules should declare `WasmModule` and `wasm:sandbox`.
2. **Local-first & privacy-respecting:** No hidden telemetry, no credential harvesting, and no undisclosed outbound network calls. Any remote API integration must declare `network:https` and be opt-in by the user.
3. **Clean-room & open licensing:** Submit only original work or properly licensed open-source code with an explicit SPDX license in your repository. Do not copy proprietary assets or code from third-party apps.
4. **Safe URLs & paths:** Only `https://` links are permitted. Path traversal (`..`), symlinks, and duplicate IDs are rejected automatically in CI.
5. **User-controlled installs:** Suzaku treats community registries as read-only discovery feeds. Users review permissions and install plugins explicitly.
