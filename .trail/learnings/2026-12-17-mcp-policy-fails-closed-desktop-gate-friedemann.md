---
title: MCP policy fails closed; desktop gate is exhaustive
author: Friedemann
date: 2026-12-17
branch: t3/fix-mcp-policy-bypasses
cost: { minutes: 1, tokens: 1251 }
touches:
  - "crates/phoenixd/src/mcp.rs#read_mcp_policy"
  - "crates/phoenix-desktop/src/app_control.rs#mcp_action_writes"
  - "crates/phoenix-desktop/src/state.rs#save_if_missing"
---

- phoenixd reads Settings → MCP & Sync from <user_dir>/desktop_settings.json (DaemonState::mcp_settings), never from the runtime data dir: an explicit --db moves data_dir to the DB parent, where the desktop never writes. No path / missing / unreadable / malformed / wrong-typed / unknown mode = CLOSED (everything but list_tools refused). Absent fields take desktop defaults (enabled, DirectControl) on purpose — that is what DesktopPreferences' struct-level serde(default) loads and Settings shows.
- Because missing = closed, the desktop writes the file on first launch (DesktopPreferences::save_if_missing in main.rs after apply_loaded_prefs). Without it a fresh install's MCP would be dead while Settings shows Direct Control.
- Tests that dispatch MCP tools must grant policy explicitly (adopted_state() and the e2e harness write a DirectControl file + with_mcp_settings). Don't add a 'no path means open' escape.
- Desktop: mcp_action_writes(state, action) has no catch-all arm so new AppActions must be classified. Viewer verbs are an allowlist of session-only verbs (open/close/fullscreen/loupe/zoom/fit/slideshow/compare), normalized with trim+lowercase like the handler; rotate/flip (item edit), loupe_zoom (save_prefs) and unknown verbs are writes. SetFilter.include_subfolders and SetLayout.show_captions are writes because sync_ui_prefs persists them on every poll.
- SetSort is state-aware: a write when sort_owner_folder is set, because sync_folder_sort (run before every query) saves the new sort into prefs.folder_sort_overrides. actions_allowed_in_read_only_mcp_never_change_saved_preferences snapshots prefs as JSON around every allowed action (+ sync_ui_prefs/sync_folder_sort): extend it when adding an allowed action. Viewer open does not mark items seen (seen is only set explicitly).
- mcp_write_mode: the daemon accepts only the exact variants the desktop serializes (ReadOnly / ProposeChangeSet / DirectControl). The desktop's McpWriteMode never had serde aliases, and its lenient loader turns any unknown string into the default DirectControl, so an alias accepted only by the daemon ("ProposeOnly") made the desktop run Direct Control. Old "FullControl"/"ProposeOnly" strings only ever existed in the daemon parser, never in a desktop-written file.
- The daemon also refuses always-writing desktop tools (mutate_items, set_theme, auto_tag, plugins, settings key+value) outside Direct Control (require_full_control); view tools still go to the desktop's per-action gate. Navigate back/forward is a write when the history entry's include_subfolders differs (restore_nav + sync_ui_prefs would save it).
