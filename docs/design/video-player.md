# Video player

The viewer plays videos with `rune::Player` (Media Foundation on Windows, AVFoundation on macOS).
This page lists what the player layer adds on top of it. Code: `crates/phoenix-desktop/src/viewer.rs`
(the dock and the stage) and `crates/phoenix-desktop/src/viewer/` (`player_ui.rs`, `subs.rs`,
`media_info.rs`, `resume.rs`).

## What it does

- **Dock.** One glass bar over the bottom of the picture: seek bar, play, ±5 s / ±10 s, frame step,
  elapsed or remaining time (click the time or press `T`), subtitles, A–B repeat, a speed menu with a
  −/+ stepper, loop, mute and volume, a "more" menu, open in the default player and fullscreen.
  Controls drop by priority when the bar is narrow. The bar hides during fullscreen playback.
- **Seek bar.** Hovering shows the time, the chapter title (if the file has chapters) and a preview
  frame; chapters are drawn as notches. Dragging scrubs, release lands on the exact frame.
- **Keys.** `Space`/`K` play, `←` `→` ±5 s, `J` `L` ±10 s, `Shift`/`Ctrl` + arrows ±3 s / ±30 s, `,` `.`
  frame step, `[` `]` speed, `Backspace` normal speed, `0`–`9` jump to that tenth of the clip, `↑` `↓`
  volume, `M` mute, `F` fullscreen, `B` A–B repeat, `V` subtitles, `T` time mode, `X` zoom to fill,
  `A` aspect ratio, `S` save frame, `I` stats, `N` `P` next / previous, `?` or `H` the shortcut list,
  `Esc` closes a menu or overlay first. While a video is open the digits jump in the clip; they do not
  rate the item (use the inspector).
- **Mouse.** A click plays or pauses after a short wait (so a double click can go fullscreen without
  pausing); a double click toggles fullscreen.
- **Subtitles.** `.srt`, `.vtt`, `.ass` and `.ssa` files next to the video with the same name (and
  language-tagged names like `clip.en.srt`) load in the background and the first one is shown. "Load
  file…" in the captions menu picks any other. The viewer draws the line itself; ASS styling and
  positioning are ignored.
- **Stats.** Resolution, codec, frame rate, bitrate, container and audio tracks (from `ffprobe`, when
  it is on `PATH`), position and speed.
- **Save frame.** Writes the frame at the current position as a PNG you choose the place for (decoded
  at full size by `ffmpeg`, so `ffmpeg` must be on `PATH`).
- **Zoom to fill / aspect.** Crops the picture to fill the stage or a 16:9, 4:3, 1:1, 21:9 or 9:16 frame.
  Both reset when another video opens.
- **Window on top.** The "more" menu toggles the existing Always on Top pin.
- **Resume.** The position of each file is saved (never inside the library: `video_resume.json` in
  Suzaku's data folder, 500 files at most) and restored when the file opens again. Positions in the
  first five seconds or the last ten seconds are not saved, so a finished video starts over.

## What it cannot do

`rune::Player` has no API for these, so they are not offered:

- Switching audio tracks, or showing subtitle tracks embedded in the video (the captions menu says
  how many there are and suggests extracting them to a `.srt`).
- Dropped-frame counts and buffering ranges (the stats panel says "not reported by the player").
- Rotating or flipping a playing video, and a picture-in-picture mini window.
