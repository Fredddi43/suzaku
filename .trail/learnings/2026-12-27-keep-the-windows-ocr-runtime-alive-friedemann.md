---
title: Keep the Windows OCR runtime alive between probes and worker exits
author: Friedemann
date: 2026-12-27
branch: batch/desktop-and-mobile
touches:
  - crates/phoenix-ai/src/ocr.rs
---

## Decided
Acquire one process-wide COM MTA reference with CoIncrementMTAUsage before creating a Windows OCR engine. Keep it for the lifetime of the windows-rs cached WinRT factories. Cache availability so rendering the inspector and Settings does not repeatedly create engines. Holding the MTA reference fixed repeated probes and recognition on both the same thread and successive short-lived threads, even before caching availability.

## Tried and ruled out
Per-call CoInitializeEx and CoUninitialize caused 0xc0000005 on the second call in a standalone reproduction.

## Watch out
A single probe misses this crash. Exercise recognition after the first worker has exited. Restart Suzaku after installing a language pack to refresh availability.
