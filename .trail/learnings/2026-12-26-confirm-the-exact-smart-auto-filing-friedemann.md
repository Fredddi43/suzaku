---
title: Confirm the exact Smart Auto-Filing preview
author: Friedemann
date: 2026-12-26
branch: fix/loop-p1-plugin-cmd-and-dedup
touches:
  - crates/phoenix-desktop/src/auto_filing_ui.rs
  - crates/phoenix-desktop/src/library/auto_filing.rs
---

Another client can edit a rule or change item eligibility after the desktop preview. Comparing rule counts or IDs alone misses replacement actions. Recheck the sorted rules and stream the current matches in item ID order against the approved report before creating tags. The final writer-side check for locked folders is still required.
