---
title: MCP stdio must check the daemon database on every request
author: Friedemann
date: 2026-12-20
touches:
  - "crates/phoenixd/src/main.rs#forward_mcp_http_loopback_within"
  - "crates/phoenixd/tests/daemon_lifecycle.rs#mcp_stdio_refuses_a_running_server_for_another_library"
---

## Decided
Check the private rpc.library digest against the canonical --db path and the exact rpc.token used to send the request. The daemon publishes the digest after opening its prepared database.

## Tried and ruled out
The port and token identify a running server, but the desktop reuses the runtime directory across library switches. With A running, a client configured for B could list A's tools.

## Watch out
A different daemon can win the startup race. An authenticated startup ping only proves readiness. Check the library again before forwarding client bytes, and treat an absent or mismatched identity as a transport error so it cannot trigger local fallback.
