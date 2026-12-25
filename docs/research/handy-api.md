# The Handy and Intiface / Buttplug: what the funscript plugin relies on

Read on 2026-12-14 from the official OpenAPI documents (Handy REST v3: `https://www.handyfeeling.com/api/handy-rest/v3/docs/spec.yaml`; Hosting API v2: `https://www.handyfeeling.com/api/hosting/v2/docs/spec.yaml`) and the Buttplug spec (<https://buttplug.io/docs/spec/>). The long-form Notion docs do not render without JavaScript, so everything below comes from the specs themselves. Nothing here was tested against a real device.

## The Handy: v2 vs v3, and what has to be created

- v3 is the current API ("v3-beta" in the spec, core considered stable). Base URL `https://www.handyfeeling.com/api/handy-rest/v3`. Devices need firmware 4 or newer.
- **Every v3 device call needs authentication** (v2 did not). Register at <https://user.handyfeeling.com> and issue an **Application ID** there. (An "Application Key" also exists; it is for server-side apps that mint short-lived client tokens through `GET /auth/token/issue`. A desktop or phone app uses the Application ID.)
- Auth header: `X-Api-Key: <Application ID>`, or `Authorization: Bearer <client token>`; the SSE endpoint takes `?apikey=`. `GET /servertime` needs no auth.
- Device header: `X-Connection-Key: <connection key>`, the 5–64 letter/digit key shown on the Handy's screen (8 characters by default; the user cannot choose it). The device must be in online mode.
- Optional query `?timeout=<ms>` (5000–60000). Rate limit 240 requests per minute (`X-RateLimit-*` headers).
- Replies are `{"result": ...}` or `{"error": {"code","name","message","connected"}}` (1001 DeviceNotConnected, 1002 DeviceTimeout).

## Script hosting

v3 HSSP does **not** accept scripts on private networks: the device downloads the script from a public URL. Use the Hosting API: `POST https://www.handyfeeling.com/api/hosting/v2/upload`, `multipart/form-data` with one `file` part, no auth, reply `{"url": "https://www.handyfeeling.com/api/hosting/v0/download/<id>"}` (temporary; the host converts the script to the CSV the device needs). This upload is the only data that leaves the machine.

## HSSP sequence

1. Clock sync once per connection: take about 12–30 `GET /servertime` samples; for each, `rtd = t_recv − t_send`, estimate `server_time + rtd/2`, offset = estimate − `t_recv`; use the median of the faster half. Later: client-estimated server time = local wall clock + offset.
2. `PUT /mode` `{"mode":1}` (HSSP). Modes: 0 hamp, 1 hssp, 2 hdsp, 3 maintenance, 4 hsp, 5 ota, 6 button, 7 idle, 8 vibrate, 9 hrpp.
3. `PUT /hssp/setup` `{"url":"<hosted script url>"}`.
4. `PUT /hssp/play` `{"start_time": <script ms>, "server_time": <estimated server ms now>, "playback_rate": 1.0, "loop": false}`. `start_time` and `server_time` are required; **`playback_rate` is supported** (0.5 half speed, 2.0 double), so a speed change is a fresh `play`. **A seek is another `play`** with the new `start_time`.
5. `PUT /hssp/stop` stops (the position is lost). `PUT /hssp/synctime` `{"current_time","server_time","filter"}` nudges the device clock; a reference client re-syncs about every 10 s and re-plays above about 500 ms of drift.
6. `GET /hssp/state` → `play_state`: 0 not initialised, 1 playing, 2 stopped, 3 paused, 4 starving. `GET /connected` and `GET /info` for status.

Gotchas: `server_time` must be the client's *estimate*, not 0 or the raw local clock. The device keeps playing the uploaded script by itself, so every exit path must send `stop`. The device is single-axis: only the main axis is uploaded.

## Intiface Central / Buttplug

- Websocket, default `ws://127.0.0.1:12345`, plain `ws`. Message spec v3 JSON: each frame is an array of single-key objects with a unique `Id` (0 is for server events).
- Handshake: `[{"RequestServerInfo":{"Id":1,"ClientName":"Suzaku","MessageVersion":3}}]` → `ServerInfo {Id, ServerName, MessageVersion, MaxPingTime}`; if `MaxPingTime > 0`, send `Ping {Id}` at least that often.
- `StartScanning` / `StopScanning`; the server pushes `DeviceAdded`, `DeviceRemoved`, `ScanningFinished`; `RequestDeviceList` → `DeviceList`. Devices carry `DeviceName`, `DeviceIndex` and `DeviceMessages` with `LinearCmd[]` (`StepCount`, `ActuatorType`) and/or `ScalarCmd[]`.
- `LinearCmd {Id, DeviceIndex, Vectors:[{Index, Duration, Position 0–1}]}`; `ScalarCmd {Id, DeviceIndex, Scalars:[{Index, Scalar 0–1, ActuatorType}]}`; `StopDeviceCmd {Id, DeviceIndex}`; `StopAllDevices {Id}`. Each request is answered with `Ok {Id}` or `Error {Id, ErrorMessage, ErrorCode}`.
- Respect `DeviceMessageTimingGap` (about 100 ms between commands to one device).
