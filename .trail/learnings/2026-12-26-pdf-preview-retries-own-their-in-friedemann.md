---
title: PDF preview retries own their in-flight render
author: Friedemann
date: 2026-12-26
branch: verify/v0.1.0
touches:
  - crates/phoenix-desktop/src/viewer.rs
---

A path and page number can be reused while a previous render is still outstanding. Removing a cache entry alone allowed a late result to overwrite the retry or repopulate an evicted page. Each Loading slot now carries a unique request token. Match it under the cache lock before publishing a result or dropping an obsolete request. Keep the UI retry test sensitive to stale results. An unavailable renderer reproduced six failures in 400 attempts on Linux.
