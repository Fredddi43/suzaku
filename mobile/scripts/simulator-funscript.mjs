// Loopback test desktop for the funscript plugin: the sample library plus
//  - the funscript contract routes (GET/POST /api/item/funscript, funscriptVersion in library info),
//  - a playable original for one video (Range requests, so the native players can seek),
//  - a fake Handy cloud under /handy (servertime, connected, hssp setup/play/stop, script hosting),
//  - a fake Intiface server (Buttplug v3 websocket) with one stroker.
// Everything that reaches the fake Handy or Intiface is recorded: GET /__log, DELETE /__log.
// Usage: node simulator-funscript.mjs --video clip.mp4 [--port 8787] [--intiface 12345] [--stall-after <bytes>]
// It also accepts uploads (/api/item/upload/stream, resumable) and logs them; --stall-after drops one upload connection once.
// Reads only bundled sample media and the clip you name. No pairing secrets.
import { createServer } from "node:http";
import { createHash } from "node:crypto";
import { readFileSync, statSync, createReadStream } from "node:fs";
import { SAMPLE_FOLDERS as folders, SAMPLE_ITEMS as items, SAMPLE_TRASH, SAMPLE_ART, SAMPLE_MOVIES } from "../src/ui/sample.ts";
import { itemsInFolder } from "../src/ui/logic.ts";

const arg = (name, fallback) => { const i = process.argv.indexOf("--" + name); return i > 0 ? process.argv[i + 1] : fallback; };
const port = Number(arg("port", "8787"));
const intifacePort = Number(arg("intiface", "12345"));
const videoPath = arg("video", new URL("../ios/NitroUI/study-0.mp4", import.meta.url).pathname);
const videoSize = statSync(videoPath).size;
const records = [...items, ...SAMPLE_TRASH];
const poster = key => new URL("../src/assets/demo/" + key.replace(/([A-Z])/g, m => "_" + m.toLowerCase()).replace(/study(\d)/, "study-$1") + ".jpg", import.meta.url);

// ---- the funscript for the first movie: a 60 s sweep with calm and fast stretches ----
const movieIds = [...SAMPLE_MOVIES.keys()];
const target = movieIds[0];
function sweep() {
  const actions = [];
  let t = 0;
  while (t < 60000) {
    const fast = Math.floor(t / 10000) % 2 === 1;
    const half = fast ? 250 : 900;
    actions.push({ at: t, pos: actions.length % 2 ? 95 : 5 });
    t += half;
  }
  return { version: "1.0", inverted: false, range: 100, actions };
}
const scripts = new Map([[target, { source: "sidecar", name: "study-0.funscript", libraryItemId: null, script: sweep(), offsetMs: 0, inverted: false }]]);
const funscriptBody = id => {
  const s = scripts.get(id);
  return { source: s.source, name: s.name, libraryItemId: s.libraryItemId, offsetMs: s.offsetMs, inverted: s.inverted, axes: { main: s.script } };
};

// ---- recording ----
let log = [];
const note = (who, what, detail = {}) => { const e = { t: Date.now(), who, what, ...detail }; log.push(e); console.log(JSON.stringify(e)); };
const hosted = new Map();
const uploads = new Map();
const stallAfter = Number(arg("stall-after", "0"));
let stalled = false;
let hostedCount = 0;

const server = createServer(async (req, res) => {
  const url = new URL(req.url, "http://localhost");
  const { pathname, searchParams: p } = url;
  const json = (data, status = 200) => { res.statusCode = status; res.setHeader("Content-Type", "application/json"); res.end(JSON.stringify(data)); };
  const send = data => json({ status: "success", data });
  const body = async () => { const chunks = []; for await (const c of req) chunks.push(c); return Buffer.concat(chunks); };

  if (pathname === "/__log") { if (req.method === "DELETE") { log = []; return json({ ok: true }); } return json(log); }

  // ---- fake Handy cloud ----
  if (pathname.startsWith("/handy/")) {
    const route = pathname.slice("/handy".length);
    if (route === "/servertime") return json({ serverTime: Date.now() });
    if (route === "/connected") { note("handy", "connected", { key: req.headers["x-connection-key"] ? "present" : "missing" }); return json({ connected: true }); }
    if (route === "/hosting/upload") {
      const raw = (await body()).toString("utf8");
      const content = raw.split("\r\n\r\n")[1]?.split("\r\n--")[0] ?? "";
      const id = String(++hostedCount);
      hosted.set(id, content);
      const first = JSON.parse(content).actions?.[0];
      note("handy", "upload", { bytes: content.length, firstPos: first?.pos, actions: JSON.parse(content).actions?.length });
      return json({ url: `http://${req.headers.host}/handy/hosting/dl/${id}` });
    }
    if (route.startsWith("/hosting/dl/")) { res.setHeader("Content-Type", "application/json"); return res.end(hosted.get(route.split("/").pop()) ?? "{}"); }
    if (route === "/hssp/setup") { const b = JSON.parse((await body()).toString() || "{}"); note("handy", "setup", { url: b.url }); return json({ result: 1 }); }
    if (route === "/hssp/play") { const b = JSON.parse((await body()).toString() || "{}"); note("handy", "play", b); return json({ result: 0 }); }
    if (route === "/hssp/stop") { note("handy", "stop"); return json({ result: 0 }); }
    return json({ error: { name: "x", message: "unknown route", code: 1000, connected: true } }, 404);
  }

  switch (pathname) {
    case "/health": return json({ ok: true, service: "suzakud", version: "fixture", epoch: 1 });
    case "/api/library/info": return send({ name: "Studio archive", folders, totalItems: items.length, funscriptVersion: 1, mobileSearchVersion: 2, tagGroups: [] });
    case "/api/folder/list": return send(folders);
    case "/api/item/list": {
      const folder = p.get("folders");
      let result = folder ? itemsInFolder(items, folders, folder, p.get("includeSubfolders") === "true") : items;
      if (p.get("ext") === "funscript") result = [];
      const limit = Number(p.get("limit") || 120), offset = Number(p.get("offset") || 0);
      return send(result.slice(offset, offset + limit));
    }
    case "/api/sync/delta": {
      const start = Number(p.get("since") || 0), limit = Number(p.get("limit") || 120);
      const page = records.slice(start, start + limit);
      const end = start + page.length;
      return send({ items: page, deletedIds: [], nextSince: end, nextAfterId: end, serverEpoch: 1, hasMore: end < records.length });
    }
    // Resumable upload sink: `bytes */total` probes the stored offset, `bytes a-b/total` appends a piece (202 until
    // the last one), a plain body is stored whole. `--stall-after <bytes>` drops the connection once to test resume.
    case "/api/item/upload/stream": {
      const key = String(req.headers["x-suzaku-transfer"] ?? "") || "single";
      const range = /^bytes (?:(\d+)-(\d+)|\*)\/(\d+)$/.exec(String(req.headers["content-range"] ?? ""));
      const have = uploads.get(key) ?? { bytes: 0, name: p.get("filename") };
      uploads.set(key, have);
      if (range && range[1] === undefined) { note("upload", "probe", { key, offset: have.bytes }); return send({ offset: have.bytes }); }
      let received = 0;
      const start = range ? Number(range[1]) : 0;
      if (range && start !== have.bytes) { note("upload", "conflict", { key, start, have: have.bytes }); await body(); return json({ status: "error", error: "offset" }, 409); }
      for await (const chunk of req) {
        received += chunk.length;
        if (stallAfter > 0 && !stalled && have.bytes + received > stallAfter) { stalled = true; have.bytes += received; note("upload", "stall", { key, kept: have.bytes }); req.socket.destroy(); return; }
      }
      have.bytes += received;
      const total = range ? Number(range[3]) : have.bytes;
      note("upload", "piece", { key, received, stored: have.bytes, total, width: req.headers["x-suzaku-width"], height: req.headers["x-suzaku-height"], bearer: req.headers.authorization ? "present" : "missing" });
      if (have.bytes < total) return json({ status: "success", data: { offset: have.bytes } }, 202);
      uploads.delete(key);
      const item = { ...items[0], id: "upload-" + Date.now(), name: p.get("filename") ?? "upload", ext: String(p.get("filename") ?? "").split(".").pop() };
      return send(item);
    }
    case "/api/item/thumbnail": {
      const key = SAMPLE_ART.get(p.get("id"));
      if (!key) break;
      res.setHeader("Content-Type", "image/jpeg");
      return res.end(readFileSync(poster(key)));
    }
    case "/api/item/original": {
      const id = p.get("id");
      if (id === target) {
        const range = /^bytes=(\d*)-(\d*)$/.exec(req.headers.range ?? "");
        const start = range && range[1] !== "" ? Number(range[1]) : 0;
        const end = range && range[2] !== "" ? Math.min(Number(range[2]), videoSize - 1) : videoSize - 1;
        res.setHeader("Content-Type", "video/mp4");
        res.setHeader("Accept-Ranges", "bytes");
        if (range) { res.statusCode = 206; res.setHeader("Content-Range", `bytes ${start}-${end}/${videoSize}`); }
        res.setHeader("Content-Length", end - start + 1);
        return createReadStream(videoPath, { start, end }).pipe(res);
      }
      const key = SAMPLE_ART.get(id);
      if (!key) break;
      res.setHeader("Content-Type", "image/jpeg");
      return res.end(readFileSync(poster(key)));
    }
    case "/api/item/funscript": {
      if (req.method === "GET") {
        const id = p.get("id");
        if (!scripts.has(id)) return json({ error: "no funscript" }, 404);
        note("suzakud", "funscript.get", { id });
        return send(funscriptBody(id));
      }
      const b = JSON.parse((await body()).toString() || "{}");
      note("suzakud", "funscript.post", { ...b, script: b.script ? { actions: b.script.actions?.length } : undefined });
      if (b.clear) { scripts.get(b.id) && Object.assign(scripts.get(b.id), { source: "sidecar", name: "study-0.funscript", script: sweep() }); }
      else {
        const s = scripts.get(b.id) ?? { source: "manual", name: "", libraryItemId: null, script: sweep(), offsetMs: 0, inverted: false };
        if (b.script) { s.script = b.script; s.name = b.name ?? "upload.funscript"; s.source = "manual"; }
        if (typeof b.offsetMs === "number") s.offsetMs = Math.round(b.offsetMs);
        if (typeof b.inverted === "boolean") s.inverted = b.inverted;
        scripts.set(b.id, s);
      }
      if (!scripts.has(b.id)) return json({ error: "no funscript" }, 404);
      return send(funscriptBody(b.id));
    }
  }
  json({ status: "error", error: "not found: " + pathname }, 404);
});
server.listen(port, "0.0.0.0", () => console.log(`fixture on :${port}; funscript item ${target}; video ${videoPath}`));

// ---- fake Intiface (Buttplug v3) over a hand-rolled websocket ----
const wsServer = createServer((req, res) => { res.statusCode = 426; res.end("websocket only"); });
wsServer.on("upgrade", (req, socket) => {
  const key = req.headers["sec-websocket-key"];
  socket.write(["HTTP/1.1 101 Switching Protocols", "Upgrade: websocket", "Connection: Upgrade",
    "Sec-WebSocket-Accept: " + createHash("sha1").update(key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest("base64"), "", ""].join("\r\n"));
  note("intiface", "connected");
  const frame = text => { const data = Buffer.from(text); const head = data.length < 126 ? Buffer.from([0x81, data.length]) : Buffer.from([0x81, 126, data.length >> 8, data.length & 255]); return Buffer.concat([head, data]); };
  const reply = obj => socket.write(frame(JSON.stringify([obj])));
  const device = { DeviceName: "Fixture Stroker", DeviceIndex: 0, DeviceMessages: { LinearCmd: [{ StepCount: 100, ActuatorType: "Position", FeatureDescriptor: "Position" }] } };
  let buffer = Buffer.alloc(0);
  socket.on("data", chunk => {
    buffer = Buffer.concat([buffer, chunk]);
    for (;;) {
      if (buffer.length < 2) return;
      const opcode = buffer[0] & 15;
      let length = buffer[1] & 127, offset = 2;
      if (length === 126) { if (buffer.length < 4) return; length = buffer.readUInt16BE(2); offset = 4; }
      const masked = (buffer[1] & 128) !== 0;
      if (buffer.length < offset + (masked ? 4 : 0) + length) return;
      const mask = masked ? buffer.subarray(offset, offset + 4) : null;
      if (masked) offset += 4;
      const payload = Buffer.from(buffer.subarray(offset, offset + length));
      if (mask) for (let i = 0; i < payload.length; i++) payload[i] ^= mask[i % 4];
      buffer = buffer.subarray(offset + length);
      if (opcode === 8) { socket.end(); return; }
      if (opcode !== 1) continue;
      for (const message of JSON.parse(payload.toString())) {
        const [type] = Object.keys(message);
        const id = message[type].Id;
        if (type === "RequestServerInfo") reply({ ServerInfo: { Id: id, MessageVersion: 3, MaxPingTime: 0, ServerName: "Fixture Intiface" } });
        else if (type === "RequestDeviceList") reply({ DeviceList: { Id: id, Devices: [device] } });
        else if (type === "StartScanning") reply({ Ok: { Id: id } });
        else if (type === "LinearCmd") { note("intiface", "linear", message[type].Vectors[0]); reply({ Ok: { Id: id } }); }
        else if (type === "StopAllDevices") { note("intiface", "stop"); reply({ Ok: { Id: id } }); }
        else if (type === "Ping") reply({ Ok: { Id: id } });
      }
    }
  });
  socket.on("close", () => note("intiface", "closed"));
  socket.on("error", () => {});
});
wsServer.listen(intifacePort, "0.0.0.0", () => console.log(`fake Intiface on :${intifacePort}`));
