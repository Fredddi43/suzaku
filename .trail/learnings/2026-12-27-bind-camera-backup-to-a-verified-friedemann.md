---
title: Bind camera backup to a verified desktop library and confirm uploads
author: Friedemann
date: 2026-12-27
branch: t3/fix-camera-backup-29
touches:
  - crates/phoenix-core/locales/de.json
  - crates/phoenix-core/locales/en.json
  - crates/phoenix-core/locales/es.json
  - crates/phoenix-core/locales/fr.json
  - crates/phoenix-core/locales/it.json
  - crates/phoenix-core/locales/ja.json
  - crates/phoenix-core/locales/ko.json
  - crates/phoenix-core/locales/pt-BR.json
  - crates/phoenix-core/locales/ru.json
  - crates/phoenix-core/locales/zh-Hans.json
---

## Decided
The mobile store activates camera backup after a verified directory response. Each native scanner reads the profile-specific secret and checks a binding over the complete configuration and token. The daemon advertises a persistent database and root identity in mobile library info, checks it before staging camera uploads and rechecks under the write lock. A different library requires a new opt-in.

## Tried and ruled out
A separate foreground upload queue could change desktop during a pass and treated a discarded entry like a completed upload. Manual and scheduled passes now share the same native scanner and SQLite ledger. Only a successful item receipt or matching active, visible remote hash confirms an asset.

## Watch out
Filter verified assets while walking the entire MediaStore or PhotoKit result. A cap before filtering starves older files. Disable redirects, revoke in-flight work on configuration changes and keep credentials out of job payloads. iOS BGProcessing registration runs through prepareUploads at launch. Regenerate both Nitro bridges with the mobile postinstall after changing the spec.
