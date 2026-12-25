// Intiface Central / Buttplug over a websocket (message spec v3, JSON). The user gives
// `host:port` (Intiface's default server port is 12345, for example the Intiface app on this
// phone at 127.0.0.1:12345 or one on a PC). Messages are built as plain JSON so they are tested
// without a socket; the driver takes a socket factory and a clock.

import { DeviceError, type DeviceDriver } from "./devices.ts";
import { ft, type FunscriptTextKey } from "./text.ts";
import { HEAT_FULL_SPEED, firstActionAtOrAfter, withInvert, type Script, type Tuning } from "./script.ts";

export const CLIENT_NAME = "Suzaku";
export const MESSAGE_VERSION = 3;

/** `host`, `host:port` or `ws://host:port` to a websocket URL. Returns null when it is not usable. */
export function intifaceUrl(raw: string): string | null {
  let text = raw.trim();
  if (!text) return null;
  text = text.replace(/^wss?:\/\//i, "").replace(/\/+$/, "");
  const match = /^(\[[0-9a-fA-F:]+\]|[A-Za-z0-9.-]+)(?::(\d{1,5}))?$/.exec(text);
  if (!match) return null;
  const port = match[2] === undefined ? 12345 : Number(match[2]);
  if (port < 1 || port > 65535) return null;
  return `ws://${match[1]}:${port}`;
}

type Message = Record<string, Record<string, unknown>>;
/** One websocket frame is an array of messages. */
const frame = (...messages: Message[]): string => JSON.stringify(messages);

export const requestServerInfo = (id: number): string => frame({ RequestServerInfo: { Id: id, ClientName: CLIENT_NAME, MessageVersion: MESSAGE_VERSION } });
export const requestDeviceList = (id: number): string => frame({ RequestDeviceList: { Id: id } });
export const startScanning = (id: number): string => frame({ StartScanning: { Id: id } });
export const ping = (id: number): string => frame({ Ping: { Id: id } });
export const stopAllDevices = (id: number): string => frame({ StopAllDevices: { Id: id } });

const unit = (v: number): number => Math.min(1, Math.max(0, v));

/** Moves a linear actuator to `pos` (0..100) over `durationMs`. */
export const linearCmd = (id: number, deviceIndex: number, featureIndex: number, pos: number, durationMs: number): string =>
  frame({ LinearCmd: { Id: id, DeviceIndex: deviceIndex, Vectors: [{ Index: featureIndex, Duration: Math.max(0, Math.round(durationMs)), Position: Math.round(unit(pos / 100) * 1000) / 1000 }] } });

export const scalarCmd = (id: number, deviceIndex: number, featureIndex: number, scalar: number, actuatorType: string): string =>
  frame({ ScalarCmd: { Id: id, DeviceIndex: deviceIndex, Scalars: [{ Index: featureIndex, Scalar: Math.round(unit(scalar) * 1000) / 1000, ActuatorType: actuatorType }] } });

export interface IntifaceDevice {
  readonly index: number;
  readonly name: string;
  /** Feature indices that take LinearCmd (position + duration). */
  readonly linear: readonly number[];
  /** Scalar features (vibrate, oscillate…) with their actuator types, used when a device has no linear axis. */
  readonly scalar: readonly { readonly index: number; readonly type: string }[];
}

const asRecord = (v: unknown): Record<string, unknown> => (v && typeof v === "object" ? (v as Record<string, unknown>) : {});

/** Reads one device entry of `DeviceList` / `DeviceAdded`. */
export function parseDevice(raw: unknown): IntifaceDevice | null {
  const d = asRecord(raw);
  if (typeof d["DeviceIndex"] !== "number") return null;
  const messages = asRecord(d["DeviceMessages"]);
  const features = (name: string): Record<string, unknown>[] => (Array.isArray(messages[name]) ? (messages[name] as unknown[]).map(asRecord) : []);
  return {
    index: d["DeviceIndex"],
    name: typeof d["DeviceName"] === "string" ? d["DeviceName"] : ft("plugin.funscript.device_number", { number: d["DeviceIndex"] }),
    linear: features("LinearCmd").map((_, i) => i),
    scalar: features("ScalarCmd").map((f, i) => ({ index: i, type: typeof f["ActuatorType"] === "string" ? f["ActuatorType"] : "Vibrate" })),
  };
}

export type ServerMessage =
  | { kind: "ok"; id: number }
  | { kind: "serverInfo"; id: number; maxPingMs: number }
  | { kind: "deviceList"; id: number; devices: IntifaceDevice[] }
  | { kind: "deviceAdded"; device: IntifaceDevice }
  | { kind: "deviceRemoved"; index: number }
  | { kind: "error"; id: number; message: string }
  | { kind: "other" };

/** Parses one websocket frame into the messages we act on. */
export function parseFrame(text: string): ServerMessage[] {
  let data: unknown;
  try { data = JSON.parse(text); } catch { return []; }
  const out: ServerMessage[] = [];
  for (const entry of Array.isArray(data) ? data : [data]) {
    const message = asRecord(entry);
    const [type] = Object.keys(message);
    if (!type) continue;
    const body = asRecord(message[type]);
    const id = typeof body["Id"] === "number" ? body["Id"] : 0;
    if (type === "Ok") out.push({ kind: "ok", id });
    else if (type === "ServerInfo") out.push({ kind: "serverInfo", id, maxPingMs: typeof body["MaxPingTime"] === "number" ? body["MaxPingTime"] : 0 });
    else if (type === "DeviceList") out.push({ kind: "deviceList", id, devices: (Array.isArray(body["Devices"]) ? body["Devices"] : []).map(parseDevice).filter((d): d is IntifaceDevice => d !== null) });
    else if (type === "DeviceAdded") { const device = parseDevice(body); if (device) out.push({ kind: "deviceAdded", device }); }
    else if (type === "DeviceRemoved") out.push({ kind: "deviceRemoved", index: typeof body["DeviceIndex"] === "number" ? body["DeviceIndex"] : -1 });
    else if (type === "Error") out.push({ kind: "error", id, message: typeof body["ErrorMessage"] === "string" ? body["ErrorMessage"] : ft("plugin.funscript.intiface_error") });
    else out.push({ kind: "other" });
  }
  return out;
}

export interface SocketLike {
  send(data: string): Promise<void> | void;
  close(): void;
  onMessage(listener: (data: string) => void): void;
  onClose(listener: () => void): void;
  /** Resolves when the connection is open; rejects when it cannot be opened. */
  opened: Promise<void>;
}

export interface IntifaceDeps {
  readonly open: (url: string) => SocketLike;
  readonly now: () => number;
  readonly setTimer: (fn: () => void, ms: number) => unknown;
  readonly clearTimer: (handle: unknown) => void;
  /** How long to wait for the handshake and the first device list. */
  readonly timeoutMs?: number;
}

/** What a failed request is reported as. */
interface RequestErrors {
  readonly silent: FunscriptTextKey;
  readonly unexpected: FunscriptTextKey;
}
const HANDSHAKE: RequestErrors = { silent: "plugin.funscript.intiface_no_answer_handshake", unexpected: "plugin.funscript.intiface_unexpected_handshake" };
const DEVICE_LIST: RequestErrors = { silent: "plugin.funscript.intiface_no_answer_devices", unexpected: "plugin.funscript.intiface_unexpected_devices" };

export class IntifaceDriver implements DeviceDriver {
  readonly id = "intiface" as const;
  readonly label = "Intiface";
  onLost?: (reason: string) => void;
  private socket: SocketLike | null = null;
  private nextId = 1;
  private devices = new Map<number, IntifaceDevice>();
  private script: Script | null = null;
  private tuning: Tuning = { offsetMs: 0, inverted: false };
  private waiting = new Map<number, (m: ServerMessage) => void>();
  private pingTimer: unknown = null;
  private moveTimer: unknown = null;
  private run: { wall: number; videoMs: number; rate: number } | null = null;
  private closing = false;
  private disposed = false;

  private readonly url: string;
  private readonly deps: IntifaceDeps;

  constructor(url: string, deps: IntifaceDeps) {
    this.url = url;
    this.deps = deps;
  }

  /** Names of the devices Intiface currently has, for the status line. */
  deviceNames(): string[] { return [...this.devices.values()].map(d => d.name); }

  private id_(): number { return this.nextId++; }

  private send(text: string): void {
    try {
      const r = this.socket?.send(text);
      if (r && typeof (r as Promise<void>).catch === "function") (r as Promise<void>).catch(() => this.lose(ft("plugin.funscript.intiface_dropped")));
    } catch { this.lose(ft("plugin.funscript.intiface_dropped")); }
  }

  private request<T extends ServerMessage>(id: number, text: string, accept: (m: ServerMessage) => m is T, errors: RequestErrors): Promise<T> {
    return new Promise((resolve, reject) => {
      const timer = this.deps.setTimer(() => { this.waiting.delete(id); reject(new DeviceError(ft(errors.silent), true)); }, this.deps.timeoutMs ?? 8000);
      this.waiting.set(id, m => {
        this.deps.clearTimer(timer);
        this.waiting.delete(id);
        if (m.kind === "error") reject(new DeviceError(m.message));
        else if (accept(m)) resolve(m);
        else reject(new DeviceError(ft(errors.unexpected)));
      });
      this.send(text);
    });
  }

  async prepare(script: Script, tuning: Tuning): Promise<void> {
    this.script = script;
    this.tuning = tuning;
    this.closing = false;
    const socket = this.deps.open(this.url);
    this.socket = socket;
    socket.onMessage(text => this.handle(text));
    socket.onClose(() => this.lose(ft("plugin.funscript.intiface_closed")));
    try { await socket.opened; } catch { this.socket = null; throw new DeviceError(ft("plugin.funscript.intiface_unreachable", { address: this.url.replace(/^ws:\/\//, "") }), true); }
    const infoId = this.id_();
    const info = await this.request(infoId, requestServerInfo(infoId), (m): m is Extract<ServerMessage, { kind: "serverInfo" }> => m.kind === "serverInfo", HANDSHAKE);
    if (info.maxPingMs > 0) this.schedulePing(info.maxPingMs);
    const listId = this.id_();
    const list = await this.request(listId, requestDeviceList(listId), (m): m is Extract<ServerMessage, { kind: "deviceList" }> => m.kind === "deviceList", DEVICE_LIST);
    for (const d of list.devices) this.devices.set(d.index, d);
    this.send(startScanning(this.id_()));
  }

  private schedulePing(maxMs: number): void {
    const tick = () => { this.send(ping(this.id_())); this.pingTimer = this.deps.setTimer(tick, Math.max(250, maxMs / 2)); };
    this.pingTimer = this.deps.setTimer(tick, Math.max(250, maxMs / 2));
  }

  private handle(text: string): void {
    for (const m of parseFrame(text)) {
      if (m.kind === "deviceAdded") this.devices.set(m.device.index, m.device);
      else if (m.kind === "deviceRemoved") this.devices.delete(m.index);
      else if (m.kind === "ok" || m.kind === "serverInfo" || m.kind === "deviceList" || m.kind === "error") {
        const id = "id" in m ? m.id : 0;
        const waiter = this.waiting.get(id);
        if (waiter) waiter(m);
      }
    }
  }

  private lose(reason: string): void {
    if (this.closing) return;
    this.closing = true;
    this.clearMove();
    if (this.pingTimer !== null) this.deps.clearTimer(this.pingTimer);
    this.pingTimer = null;
    const waiting = [...this.waiting.values()];
    this.waiting.clear();
    for (const w of waiting) w({ kind: "error", id: 0, message: reason });
    this.socket = null;
    this.onLost?.(reason);
  }

  private clearMove(): void {
    if (this.moveTimer !== null) this.deps.clearTimer(this.moveTimer);
    this.moveTimer = null;
  }

  /** The script time that matches the video clock `run` started from, now. */
  private scriptNow(): number {
    const r = this.run!;
    return r.videoMs + this.tuning.offsetMs + (this.deps.now() - r.wall) * r.rate;
  }

  async halt(): Promise<void> {
    await this.stop();
    // Intiface stops every device when its client disconnects; the next play reconnects.
    this.closing = true;
    this.clearMove();
    if (this.pingTimer !== null) this.deps.clearTimer(this.pingTimer);
    this.pingTimer = null;
    try { this.socket?.close(); } catch { /* already closed */ }
    this.socket = null;
    this.devices.clear();
  }

  async play(videoMs: number, rate: number): Promise<void> {
    if (!this.socket) {
      if (!this.script || this.disposed) throw new DeviceError(ft("plugin.funscript.intiface_not_connected"), true);
      await this.prepare(this.script, this.tuning);
    }
    this.run = { wall: this.deps.now(), videoMs, rate: rate > 0 ? rate : 1 };
    this.clearMove();
    this.step();
  }

  /** Sends the move to the next action, then schedules itself for the moment that action is reached. */
  private step(): void {
    const script = this.script;
    if (!script || !this.run || !this.socket) return;
    const actions = withInvert(script, this.tuning.inverted).actions;
    const now = this.scriptNow();
    const i = firstActionAtOrAfter(actions, now + 1);
    const next = actions[i];
    if (!next) { this.sendStopMoves(); return; }
    const durationMs = (next.at - now) / this.run.rate;
    const prev = actions[i - 1];
    const span = prev ? next.at - prev.at : durationMs;
    for (const d of this.devices.values()) {
      if (d.linear.length > 0) {
        for (const f of d.linear) this.send(linearCmd(this.id_(), d.index, f, next.pos, durationMs));
      } else {
        // Vibrate/oscillate only: drive intensity by how fast this stroke is.
        const speed = prev && span > 0 ? (Math.abs(next.pos - prev.pos) * 1000) / span : 0;
        for (const f of d.scalar) this.send(scalarCmd(this.id_(), d.index, f.index, speed / HEAT_FULL_SPEED, f.type));
      }
    }
    this.moveTimer = this.deps.setTimer(() => this.step(), Math.max(1, durationMs));
  }

  private sendStopMoves(): void {
    if (this.socket) this.send(stopAllDevices(this.id_()));
  }

  async retune(tuning: Tuning, videoMs: number, rate: number, playing: boolean): Promise<void> {
    this.tuning = tuning;
    if (playing) await this.play(videoMs, rate);
  }

  async stop(): Promise<void> {
    this.clearMove();
    this.run = null;
    this.sendStopMoves();
  }

  async dispose(): Promise<void> {
    await this.stop();
    this.disposed = true;
    this.closing = true;
    if (this.pingTimer !== null) this.deps.clearTimer(this.pingTimer);
    this.pingTimer = null;
    try { this.socket?.close(); } catch { /* already closed */ }
    this.socket = null;
    this.script = null;
  }
}
