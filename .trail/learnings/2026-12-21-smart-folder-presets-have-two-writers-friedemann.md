---
title: "Smart Folder presets have two writers: desktop save merges three ways"
author: Friedemann
date: 2026-12-21
branch: feat/api-eagle-parity-smart-folders
cost: { minutes: 1, tokens: 1710 }
touches:
  - crates/phoenix-desktop/src/state.rs
  - crates/phoenixd/src/smart_folder_api.rs
  - crates/phoenix-eagle/src/smart_folders.rs
---

## Decided
Suzaku Desktop's save_smart_folders_to_library keeps, per preset, the JSON it last loaded or saved (smart_folders_known). On save, a preset the UI has not changed follows the stored list, so an update or delete made through the daemon's /api/smartFolder routes survives. A preset the UI changed keeps the UI's version. Stored presets the UI never knew are added.

## Tried and ruled out
Writing the in-memory list over the stored one. The desktop reloads presets only after Eagle deliveries, so every API update or delete was silently reverted by the next desktop save. Having the daemon write only the new preset when nothing was saved yet. The desktop would then load that list and lose its three built-ins, so read_presets starts from default_presets.

## Watch out
The desktop UI shows API changes only after it reloads the list (library open) or saves its own. The daemon cannot evaluate presets: SmartFolderPreset and its query live in the desktop crate, so there is no smart_folder_get_items route.
