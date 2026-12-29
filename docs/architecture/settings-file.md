# Settings file

`desktop_settings.json` lives in Suzaku's data directory (next to the default library database).
It stores appearance, shortcuts, Auto-Import folders, AI provider accounts and task picks,
the Autotagger install folder and schedule, recent libraries and the password lock's hash.
The library Autotagger runner reads its thresholds from `data/config/tagger.json` in its own installation.
The desktop WD3 review uses `auto_tag_general_threshold` and `auto_tag_character_threshold`.
The `auto_tag_stage_as_suggestions` preference sets the initial choice in both the image and
prompt reviews. `wd3_review_on_import` defaults to false, including on upgrades from the old
`auto_tag_on_import` preference. When enabled and WD3 is ready, a manual import queues newly
imported items for review. Watched-folder imports and duplicates are excluded.
Provider keys live in the operating system's keychain. The settings keep only a display
hint with the last four characters (see `ai-providers.md`).

## Reading

- Loading is lenient: a field this build cannot parse keeps its default and the rest of the file
  loads. Before such a file can be saved over, the original is copied to `desktop_settings.json.bak`
  (then `.bak.1` … `.bak.4`).
- A file that exists but cannot be read, or cannot be backed up, blocks every later save of it for
  the session, so the settings and the password lock inside survive. Suzaku says so at launch (after
  the unlock when a password is set). **Preferences → Password** refuses to set, change or remove a
  password while saves are blocked, and offers **Retry reading settings** once the file is fixed.
- A stored password hash this build cannot use (not an argon2 PHC string, or a cost outside the
  accepted bounds) is a lost lock, not a wrong password: the lock screen says so instead of
  "Wrong password".

## Writing

- One writer at a time: every save goes through a process-wide lock and writes a temp file with a
  name of its own before renaming it over the settings file.
- A save that fails is reported as failed. Setting or removing the password only claims success
  when the file was written, and rolls the change back otherwise.
- The removed Windows autostart entries of the background daemon (`SuzakuServer`, `PhoenixServer`)
  are remembered (both, when both were present) in this file before they are deleted from the
  registry, and are written back when Start at Boot is turned off.
- Suzaku writes the file at launch when there is none yet, so the daemon's MCP gate (below) sees
  the defaults the Settings screen shows.

## MCP policy

`phoenixd` reads `mcp_enabled` and `mcp_write_mode` from this file in the per-user data directory
on every MCP call, even when it was started with an explicit `--db` or `--data-dir`. It fails
closed: when the file is missing or unreadable, is not a JSON object, or holds a wrong-typed
`mcp_enabled` or an unknown `mcp_write_mode`, every tool call and resource read is refused (only
the `list_tools` catalogue still answers; `initialize`, `ping`, `tools/list` and `resources/list`
are protocol handshakes and also answer). `mcp_write_mode` must be one of the exact values the
desktop writes (`ReadOnly`, `ProposeChangeSet`, `DirectControl`). A field the file leaves out
takes the desktop default (enabled, Direct Control). Outside Direct Control the daemon itself
also refuses the tools that always write (`suzaku_mutate_items`, `suzaku_set_theme`,
`suzaku_auto_tag`, `suzaku_plugins`, `suzaku_add_comment`, `suzaku_update_comment`,
`suzaku_remove_comment`, and `suzaku_settings` with a `key` and `value`).

Suzaku Desktop applies the same settings to the actions MCP sends it. Read-Only and Propose Only
refuse item edits (including the viewer's rotate and flip), the theme, the loupe zoom, the saved
`include_subfolders` and `show_captions` toggles (also when Back or Forward would restore another
`include_subfolders`), a sort change in a folder that remembers its sort, settings, plugins, tag reviews and any viewer verb this build does not know. Navigation,
search, filters, other sort changes, layout, panels, selection and the other viewer verbs stay
allowed.

Settings → MCP & Mobile Sync copies a stdio-only client config: `command` is the `suzakud` (or
legacy `phoenixd`) binary installed beside the desktop app (or `"suzakud.exe"` on Windows Microsoft
Store MSIX builds, which register `uap5:AppExecutionAlias` entries for `suzakud.exe` and
`suzaku-cli.exe` on `PATH` so external MCP clients launch with Suzaku's package identity and keep
working across Store updates without pointing at a versioned `WindowsApps` path), and `args` are
`--mcp-stdio` plus the `--db` and `--data-dir` the desktop starts the background server with. The
stdio server reads the
per-run `rpc.token` itself on every request and forwards to the running background server, so the
config carries no secret and keeps working across restarts. The config is tied to the library
that was open when it was copied: its `--db` names that database, so after switching libraries it
has to be copied again (the page says so under the copy button). After opening its database, the
background server writes a private `rpc.library` file in the runtime directory containing a hash
of its token and canonical database path. Before forwarding each client request, the stdio server
checks that file against the token it will send and the canonical path of `--db`. A mismatch or
missing identity returns a transport error without opening the database locally. Restart the
background server with the intended library if it still serves the previous one or predates
this check. When the MCP client starts before
Suzaku (no server answering), the stdio server starts that background server itself, detached and
with the desktop's arguments (`--no-tray --db --data-dir`) in its own session on Unix, and
waits about 15 seconds for it to answer an authenticated MCP `ping` (each ping gives up after 2
seconds, because the server accepts connections before it serves them), then forwards to it. A
server still starting after that gets a "still starting; try again" error back to the client
instead of the library being opened alongside it. On Windows the stdio server first makes its own
standard handles (the MCP host's pipes) non-inheritable, so the background server never holds
them open, and starts it outside the host's job object when the job allows that. That server keeps running after the client quits, so the desktop finds
it listening and never starts a second one against a locked library. Only when the server cannot
be started does the stdio server open the library itself, and then it holds the library's writer
lock and the data-dir lock until the client quits. When no server binary sits beside the app, the
page shows why and there is nothing to copy; the binary is looked up again until it is found. The
page's status light is grey ("Checking") until the first status probe lands, green while the
background server answers an authenticated `tools/list` on `/mcp`, amber while MCP is on and it
does not (a server that hangs, refuses the token or is another program on the port included), and
off while MCP is off; its tool count is the length of that `tools/list` reply. The desktop probes
the server while Settings is open (the sidebar shows the same status dot on every tab), as the tray
does while its icon is up.

## Crash reports

The choice behind **Settings → General → Crash Reports** is not in this file but in one of its own
beside it, `crash-reports.on`, which exists only while reports are switched on. This file is
rewritten whole and its saves can be blocked, so a stale copy could switch reports back on or
switching off could fail. The desktop and the daemon read the choice at every crash and before
every send; a missing, unreadable or different file means nothing is sent. Reports are kept in
`crash-reports/` and deleted when the switch is turned off. See
`docs/release/open-source-services.md`.

## Downgrading

An older build ignores fields it does not know and rewrites the file without them. Downgrading to a
build from before the password lock (v2) therefore **drops the lock** and the `shortcuts_v2` entries
(shortcuts for newer actions) the next time that build saves, along with any other setting that
build does not know; a newer build then starts with those defaults. The library database is a
separate file and is not touched by this.

## The password lock

The lock is a screen lock for the Suzaku window only (see `app_lock.rs`): it does not encrypt the
library, and the daemon, mobile pairing, MCP and Auto-Import keep running while it is on. Deleting
`desktop_settings.json` removes it.
