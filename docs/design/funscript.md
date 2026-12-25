# Funscript plugin

An official plugin installed from `Fredddi43/suzaku-plugins` (Settings → Plugins → "Funscript Player & Devices",
opt-in once installed) that plays `.funscript` files with videos in the viewer and drives devices from them.
Code: `crates/phoenix-desktop/src/funscript.rs` and `funscript/`, the format and matching helpers in
`crates/phoenix-media/src/funscript.rs`, the stored choices in `crates/phoenix-db/src/funscript.rs`
(migration 0011) and the phone routes in `crates/phoenixd/src/funscript.rs`.

## Scripts

- **Format.** `actions: [{at, pos}]` with `at` in milliseconds and `pos` 0–100, plus `inverted`,
  `range` and `metadata`. The parser accepts a UTF-8 BOM, numbers written as strings, fractional times,
  positions outside 0–100 (clamped), unsorted actions and duplicate times (the last wins). Entries
  with no usable `at` or `pos` are skipped; a file with none left, or that is not JSON, gives a plain
  error naming the file.
- **Axes.** `<name>.roll.funscript`, `.twist`, `.pitch`, `.surge`, `.sway`, `.vib`, `.lube` (also the
  TCode names `R0`, `R1`, `R2`, `L1`, `L2`, `V0`, `V1`) and any other short lowercase suffix are read as
  extra axes and listed in the panel. Only the main axis (`<name>.funscript`, or `.stroke` / `.L0`)
  drives devices.
- **Offset and invert.** The script position shown at video time `t` is the script's position at
  `t + offset`; a positive offset makes the device act earlier than the video (the phone uses the same sign). A script is flipped when the file says
  `inverted` **or** the user switches Invert on, not both.

## Finding the script

In order: **the script you chose**, a file **next to the video** with the same base name, then a
funscript **item in the same library folder** with the same name. The lookup runs on a background
thread when the viewer opens a video, only while the plugin is on, and never scans the library (it uses
the folder membership index). The desktop and the daemon's phone route share these rules.

- **Base name.** The video's catalog name, then the original file's own stem when it differs (an item
  renamed in the catalog only keeps its old file name and its old sidecars). The first name whose
  matches include a main script supplies every axis; when no name has a main, the first name with any
  match does. Axes of two names never mix. So `Title.v2.funscript` beside `Title.v2.mp4` still plays
  for a video catalogued as `Title`, which alone would read it as a `v2` axis. Names compare ignoring
  case and Unicode normalization, so a decomposed name stored by macOS matches the composed catalog
  name.
- **First match per axis.** Sidecars are taken in sorted file-name order and folder items newest first,
  except that an exact `<name>.funscript` beats a `.stroke` / `.L0` alias for the main axis.
- **A choice that no longer loads is an error, not a fallback.** A deleted library item, a moved or
  unreadable file, or an upload that is not the video's own leaves the stored choice in place: the panel
  shows the error and keeps Clear, and the phone gets `404` (missing) or `403` (invalid target).
- **A main script is required.** Siblings without a main play nothing, and they still stop the lookup
  before the folder items: a sidecar set never borrows a main from the library. A main script that cannot
  be parsed is an error naming the file (`422` on the phone). One that cannot be read is an error too:
  the desktop names the file or library item; the phone answers `404` (missing or too large), `403`
  (denied, or outside the library) or `500` (any other read failure) without naming it. A broken
  optional axis is skipped.
- **Permission denials are errors.** A denied video folder or script file, main or axis, is reported
  (`403` on the phone) and never makes the lookup try the next source.

"Load funscript…" in the Funscript panel picks any file on disk (it is not copied); "From library"
lists funscript items of the library. The desktop plays a picked file from wherever it is; the daemon's
`/api/item/funscript` route (the phone) serves only plain files inside the adopted library and answers `403`
for a symlink, a file outside the library, or a sidecar or library item that is a symlink out of its item
folder. A picked file outside the library therefore plays on the desktop but not on the phone; import it into
the library or upload it from the phone. "Clear" returns to automatic matching; it is offered whenever a choice is stored, including one that
no longer loads. The choice and the per-video
sync offset and invert are stored in the `funscript_links` table of Suzaku's database. Scripts uploaded from a phone live in
`<library>/suzaku/funscripts/` for a migrated library. Device settings stay in the per-user data directory. The panel names the active script and where it came from.

## In the player

A speed-coloured heat strip above the seek bar, a small live graph (two seconds behind and four ahead of
the playhead, with a gauge of the current position), and the panel (the bolt button in the dock) with the
sync offset (±10 ms, ±100 ms, reset), Invert and the device controls. Offset and invert changes are saved
about half a second after the last change. Seeks, pauses, speed changes and A–B wraps are followed.

## Devices

All device work happens on worker threads; the UI only pushes the player's position (about 30 times a
second while playing) and reads a status.

- **The Handy** (cloud API v3, script sync). Needs the device's connection key and an Application ID
  from user.handyfeeling.com; enter both in Plugins → Funscript devices. The player also has a Device settings button. Connecting checks the keys, estimates
  the clock offset with 12 `/servertime` round trips, and switches the device to script-sync mode. The
  script (with inversion baked in) is uploaded to the Handy's script host, because the device must
  download it from a public address, and the device is pointed at it. Play, seek and speed changes
  restart playback at the video position (`/hssp/play` with the estimated server time and playback
  rate), pause stops it, and the device clock is nudged every 15 s. Offset is applied to the start
  position (a positive offset at the very start of the video cannot go below zero).
- **Intiface / Buttplug.** Connects to Intiface Central's websocket (default `ws://127.0.0.1:12345`,
  message spec v3), lists devices, scans, and streams `LinearCmd` strokes (duration from the next action)
  for linear devices, or `ScalarCmd` intensities from the stroke speed for vibrators. The delay setting
  sends commands earlier to make up for a device's reaction time. Commands to one device are at least
  100 ms apart. "Test stroke" moves a device out and back.
- **Fail-safe.** Devices stop on pause, when the viewer leaves the video, when the plugin is switched
  off, when the script changes, when the connection drops, at app exit, with "Stop all devices", and when
  the UI has not reported a position for 1.5 s. A process that is killed cannot send a stop: a Handy
  keeps playing its uploaded script until it ends or another app stops it.
- **Privacy.** Only the script file leaves the machine, and only to the Handy's script host when a Handy
  is connected. The connection key, Application ID and Intiface address live in their own file
  (`funscript_settings.json` in Suzaku's data folder, owner-only where the OS allows), not in the
  preferences, and are never logged.

## Phone (daemon routes)

`GET /api/item/funscript?id=` returns the resolved script (`source`, `name`, `libraryItemId`, `offsetMs`,
`inverted` and the `axes` as normalised funscript JSON) or 404 `no funscript`. `POST /api/item/funscript`
accepts a `libraryItemId`, an uploaded `script` or `clear`. A phone upload uses
`<library>/suzaku/funscripts/<numericId>.funscript` after migration. Libraries using the old layout
keep uploads under the server data folder until migration. The request can also change `offsetMs` or
`inverted` on their own. The response has the same form as GET.
Both use the usual JSend envelope and the bearer token. `GET /api/library/info` advertises
`funscriptVersion: 1`. The list routes do not carry a `hasFunscript` flag: it cannot be computed cheaply
for a large library.

## Verification status

Everything here is covered by tests that use fixtures taken from the vendors' published documents
(`docs/research/handy-api.md`) and a fake Intiface server; **nothing has been run against a real Handy
or Intiface device**, and the resume position and the frame preview need checking in the real player.
