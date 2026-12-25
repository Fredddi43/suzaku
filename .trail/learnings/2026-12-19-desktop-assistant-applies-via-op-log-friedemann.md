---
title: Desktop assistant applies via op log
author: Friedemann
date: 2026-12-19
branch: t3/loop-desktop-assistant-apply
cost: { minutes: 1, tokens: 1318 }
touches:
  - crates/phoenix-desktop/src/library/change_sets.rs
  - crates/phoenix-desktop/src/assistant.rs
  - crates/phoenix-desktop/src/ops.rs
  - crates/phoenix-desktop/src/state.rs
---

Desktop assistant Apply/Undo/Revert run through phoenix_db::op_log (LiveLibrary::apply_change_set / undo_change_set), not the desktop Edit/exec_edit path. Gotchas: (1) proposal ids are 9000+len and repeat across threads/sessions, and apply_and_stamp refuses an id already recorded, so apply re-keys the proposal to a fresh now_ms*1000+seq id (retrying on collision) and writes that id onto both the message card and applied_history. (2) apply_and_stamp opens its own transaction, but a WriteStamp still works around it: under the writer mutex take LiveLibrary::stamp_before_own_transaction (writer_dv read first), commit, read the touched rows back (the op log keeps the inverses to itself, so apply and undo both patch from the final DB values), seal_own_commit, drop the mutex, then patch_catalog_sealed with the FastCatalog mutators. Leaving the catalog stale instead cost a 2 s hold (views from SQLite, image search off) and a full 1.5M-item rebuild per apply/undo. (3) DesktopState::refresh_after_change_set re-reads rows/detail/folder counts and clears the Ctrl+Z stack, since its steps were recorded against values the op-log write changed; it returns whether anything was cleared so the toast can say so. (7) Message Revert/Delete confirm on a separate line below the chips with Confirm on the far side from the chips, plus a 500 ms guard after arming (Cancel and the armed chip too): an inline Confirm chip in the same row sat under the Revert chip on right-aligned user rows, so a double click reverted. (4) The status-toast Undo pill dispatches via DesktopState::toast_with_undo/undo_from_toast (assistant change set or deleted thread), else the Ctrl+Z stack; toast_edit_marker no longer counts applied_history. (5) Actor stays 'assistant' so a paired phone cannot undo desktop change sets (#88). (6) With no live library (demo) Apply is refused, never faked.
