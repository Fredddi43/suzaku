# Security Policy

## Supported Versions

Security fixes are applied to the `main` branch and included in the next tagged release.

| Version | Supported |
| --- | --- |
| `main` / latest `v*` release | Yes |
| Older releases | No |

## Reporting a Vulnerability

**Please do not report security vulnerabilities through public GitHub issues, pull requests, or discussions.**

Instead, report vulnerabilities privately using **GitHub Private Security Advisories**:

- <https://github.com/Fredddi43/suzaku/security/advisories/new>

When submitting a report, please include as much of the following as possible:

- Affected component (`suzakud`, `suzaku` desktop, `suzaku-cli`, mobile iOS/Android, WASM plugin host) and commit SHA or release tag.
- Clear step-by-step reproduction instructions or a minimal proof of concept.
- Potential impact (for example, unauthorized file read/write, auth bypass, SSRF, or locked-folder disclosure).
- Any suggested mitigation or patch, if you have one.

### Response Process

- We aim to acknowledge new private advisories within **5 business days**.
- Once confirmed, we will work on a fix privately, coordinate disclosure timing with you, and publish a security advisory / release notes once patched.
- Let us know if you would like public credit in the advisory.

## Security Scope

We are especially interested in vulnerabilities affecting these security boundaries:

1. **Daemon (`suzakud`) loopback & LAN authentication**
   - Bypass of the per-run bearer token (`rpc.token`) on loopback for `/rpc`, `/rpc/bin`, `/mcp`, `GET /api/server/pairing`, or mutating `/api/*` routes.
   - Bypass of LAN authentication (`--lan` / `server.json`) on library API routes, or exposure of loopback-only routes (`/rpc`, `/rpc/bin`, `/mcp`, desktop bridge, local-path capture, permanent trash deletion) to non-loopback peers or mobile pairing tokens.
   - Cross-origin browser request enforcement (CSRF / DNS rebinding / `Host` header validation).
   - URL capture SSRF guards (`/api/item/addFromURL`, `/api/item/addFromURLs`, `/api/item/addBookmark`): scheme restrictions, redirect handling, private/loopback/link-local IP blocking, header allowlist, size/timeout limits, and credential stripping.
2. **Password-locked folders**
   - Bypass of salted `argon2id` lock verification across daemon, desktop, or mobile.
   - Leakage of locked folder items, thumbnails, previews, search/index results, counts, or metadata while a folder is locked.
3. **Mobile storage & device pairing**
   - Weaknesses in offline pairing ticket generation, redemption, or transport handling.
   - Unauthorized disclosure or path traversal in mobile offline cache/SQLite/MMKV storage, iOS App Group share staging (`group.com.lipphardt.suzaku`), or Android `FileProvider` sharing (`com.lipphardt.suzaku.suzaku.files`).
4. **Plugin sandbox & process isolation**
   - Escapes from the `phoenix-wasm` WebAssembly sandbox or unsafe argument/process handling in `phoenix-proc`.

### Out of Scope

- Local attackers who already have shell/filesystem read access as the same OS user (who can read `rpc.token` or the library directory directly).
- Denial-of-service reports that require physical access or deliberately feeding malformed files on a single-user local desktop without memory corruption or privilege escalation.
- Vulnerabilities in third-party dependencies that do not have a plausible exploit path in Suzaku (though Dependabot updates and hardening PRs are always welcome).
