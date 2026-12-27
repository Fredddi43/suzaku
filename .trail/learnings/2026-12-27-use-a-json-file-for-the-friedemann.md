---
title: Use a JSON file for the Windows plugin approval test
author: Friedemann
date: 2026-12-27
branch: batch/desktop-and-mobile
touches:
  - crates/phoenix-desktop/src/plugins.rs
---

## Decided
Have the approved command read reply.json from the temporary plugin directory with cmd.exe /D /C type on Windows and cat on Unix. Check the greeting after both first approval and reuse. Give the worker its full production timeout plus a small allowance for delivering the result.

## Tried and ruled out
Passing JSON to echo introduced literal escapes. PowerShell ConvertTo-Json fixed quoting but the hosted run still showed the startup toast at the old five-second test deadline.

## Watch out
Keep the command a real child process. The worker needs its ten-second budget to report a timeout to the UI. The Windows fixture passed 80 executions through the actual process wrapper, including a working directory with spaces.
