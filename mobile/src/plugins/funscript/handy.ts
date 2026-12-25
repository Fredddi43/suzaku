// The Handy over its cloud API (HSSP streaming). Everything here builds plain request objects, so
// it is tested with recorded fixtures and no live calls. API facts come from the live OpenAPI
// specs (see docs/design/mobile-v2.md and /tmp findings): v2 needs only the connection key; v3
// also needs an application key (`X-Api-Key`). The script itself is the one thing that leaves the
// phone: HSSP makes the device download it from a URL, so it is uploaded to Handy's temporary
// hosting first (no account needed).

import { DeviceError, type DeviceDriver } from "./devices.ts";
import { ft } from "./text.ts";
import { fingerprint, toFunscriptJson, withInvert, type Script, type Tuning } from "./script.ts";

export type HandyVersion = "v2" | "v3";

export interface HandyConfig {
  readonly connectionKey: string;
  readonly version: HandyVersion;
  /** Application key for v3. Ignored by v2. */
  readonly apiKey?: string;
  /** Overrides the cloud address (tests, self-hosted fixture). */
  readonly baseUrl?: string;
  readonly hostingUrl?: string;
}

export interface HttpRequest {
  readonly method: "GET" | "PUT" | "POST";
  readonly url: string;
  readonly headers: Readonly<Record<string, string>>;
  readonly body?: string;
}

export interface HttpReply {
  readonly status: number;
  readonly json: () => Promise<unknown>;
}
export type Http = (request: HttpRequest) => Promise<HttpReply>;

export const HANDY_BASE = { v2: "https://www.handyfeeling.com/api/handy-rest/v2", v3: "https://www.handyfeeling.com/api/handy-rest/v3" } as const;
export const HANDY_HOSTING = "https://www.handyfeeling.com/api/hosting/v2";

/** Keys are 5-64 letters and digits. Returns the trimmed key or throws a readable error. */
export function cleanConnectionKey(raw: string): string {
  const key = raw.trim();
  if (!/^[a-zA-Z0-9]{5,64}$/.test(key)) throw new DeviceError(ft("plugin.funscript.handy_key_format"));
  return key;
}

const root = (c: HandyConfig) => (c.baseUrl ?? HANDY_BASE[c.version]).replace(/\/+$/, "");

function headers(c: HandyConfig, json: boolean): Record<string, string> {
  const h: Record<string, string> = { "X-Connection-Key": cleanConnectionKey(c.connectionKey) };
  if (c.version === "v3" && c.apiKey) h["X-Api-Key"] = c.apiKey.trim();
  if (json) h["Content-Type"] = "application/json";
  return h;
}

export const buildServerTime = (c: HandyConfig): HttpRequest => ({ method: "GET", url: `${root(c)}/servertime`, headers: {} });
export const buildConnected = (c: HandyConfig): HttpRequest => ({ method: "GET", url: `${root(c)}/connected`, headers: headers(c, false) });
export const buildSetup = (c: HandyConfig, scriptUrl: string): HttpRequest =>
  ({ method: "PUT", url: `${root(c)}/hssp/setup`, headers: headers(c, true), body: JSON.stringify({ url: scriptUrl }) });
export const buildStop = (c: HandyConfig): HttpRequest => ({ method: "PUT", url: `${root(c)}/hssp/stop`, headers: headers(c, false) });

/** `startTimeMs` is the script time to play from (>= 0); `serverTimeMs` the Handy-server time at which that moment is. */
export function buildPlay(c: HandyConfig, serverTimeMs: number, startTimeMs: number, rate: number): HttpRequest {
  const start = Math.max(0, Math.round(startTimeMs));
  const server = Math.round(serverTimeMs);
  const body = c.version === "v3"
    ? { start_time: start, server_time: server, playback_rate: rate, loop: false }
    : { estimatedServerTime: server, startTime: start };
  return { method: "PUT", url: `${root(c)}/hssp/play`, headers: headers(c, true), body: JSON.stringify(body) };
}

const BOUNDARY = "----SuzakuFunscriptBoundary7d3f";

/** Multipart upload of a funscript to Handy's temporary hosting. */
export function buildUpload(c: Pick<HandyConfig, "hostingUrl">, filename: string, scriptJson: string): HttpRequest {
  const safe = filename.replace(/[^A-Za-z0-9._-]/g, "_") || "script.funscript";
  const body = `--${BOUNDARY}\r\nContent-Disposition: form-data; name="file"; filename="${safe}"\r\nContent-Type: application/json\r\n\r\n${scriptJson}\r\n--${BOUNDARY}--\r\n`;
  return { method: "POST", url: `${(c.hostingUrl ?? HANDY_HOSTING).replace(/\/+$/, "")}/upload`, headers: { "Content-Type": `multipart/form-data; boundary=${BOUNDARY}` }, body };
}

/** A copy of the request that is safe to log: keys are masked. */
export function redact(request: HttpRequest): HttpRequest {
  const masked: Record<string, string> = {};
  for (const [k, v] of Object.entries(request.headers)) masked[k] = /key/i.test(k) ? `${v.slice(0, 2)}…` : v;
  return { ...request, headers: masked };
}

// ---- Replies ----

const record = (v: unknown): Record<string, unknown> => (v && typeof v === "object" ? (v as Record<string, unknown>) : {});

export function parseServerTime(version: HandyVersion, body: unknown): number {
  const value = record(body)[version === "v3" ? "server_time" : "serverTime"];
  if (typeof value !== "number" || !Number.isFinite(value)) throw new DeviceError(ft("plugin.funscript.handy_no_time"), true);
  return value;
}

export function parseConnected(version: HandyVersion, body: unknown): boolean {
  const b = record(body);
  const inner = version === "v3" ? record(b["result"]) : b;
  return inner["connected"] === true;
}

export function parseUploadUrl(body: unknown): string {
  const url = record(body)["url"];
  if (typeof url !== "string" || !/^https?:\/\//.test(url)) throw new DeviceError(ft("plugin.funscript.handy_no_link"));
  return url;
}

/** The message of an `{error:{…}}` reply, or null. */
export function parseError(body: unknown): { message: string; connected: boolean | null } | null {
  const error = record(record(body)["error"]);
  if (Object.keys(error).length === 0) return null;
  return { message: typeof error["message"] === "string" ? error["message"] : ft("plugin.funscript.handy_error"), connected: typeof error["connected"] === "boolean" ? error["connected"] : null };
}

/** The clock offset (add to local time to get Handy-server time) from the sample with the shortest round trip. */
export function estimateServerOffset(samples: readonly { sentAt: number; receivedAt: number; serverTime: number }[]): { offsetMs: number; rttMs: number } {
  if (samples.length === 0) throw new DeviceError("No server time samples.");
  let best = samples[0]!;
  for (const s of samples) if (s.receivedAt - s.sentAt < best.receivedAt - best.sentAt) best = s;
  const rtt = best.receivedAt - best.sentAt;
  return { offsetMs: best.serverTime + rtt / 2 - best.receivedAt, rttMs: rtt };
}

/**
 * Where to start the device: `videoMs` plus the tuning offset is the script time. A negative script
 * time means the script has not started yet, so the device starts at 0 later (in server time).
 */
export function playTarget(videoMs: number, rate: number, offsetMs: number, serverNowMs: number): { startTimeMs: number; serverTimeMs: number } {
  const script = videoMs + offsetMs;
  if (script >= 0) return { startTimeMs: script, serverTimeMs: serverNowMs };
  return { startTimeMs: 0, serverTimeMs: serverNowMs + -script / (rate > 0 ? rate : 1) };
}

export interface HandyDeps {
  readonly http: Http;
  readonly now: () => number;
  /** Server-time samples to take before the first play. */
  readonly samples?: number;
}

export class HandyDriver implements DeviceDriver {
  readonly id = "handy" as const;
  readonly label = "The Handy";
  onLost?: (reason: string) => void;
  private script: Script | null = null;
  private tuning: Tuning = { offsetMs: 0, inverted: false };
  private clockOffset = 0;
  /** Hosted copies by script fingerprint: flipping invert back and forth uploads each variant once. */
  private hosted = new Map<string, string>();
  private setupKey = "";

  private readonly config: HandyConfig;
  private readonly deps: HandyDeps;

  constructor(config: HandyConfig, deps: HandyDeps) {
    this.config = config;
    this.deps = deps;
  }

  private async call(request: HttpRequest): Promise<unknown> {
    let reply: HttpReply;
    try {
      reply = await this.deps.http(request);
    } catch {
      throw new DeviceError(ft("plugin.funscript.handy_unreachable"), true);
    }
    let body: unknown = null;
    try { body = await reply.json(); } catch { /* an empty body is fine for some replies */ }
    const error = parseError(body);
    if (error) throw new DeviceError(error.connected === false ? ft("plugin.funscript.handy_offline") : error.message, error.connected === false);
    if (reply.status === 401 || reply.status === 403) throw new DeviceError(this.config.version === "v3" ? ft("plugin.funscript.handy_refused_key") : ft("plugin.funscript.handy_refused"));
    if (reply.status < 200 || reply.status >= 300) throw new DeviceError(ft("plugin.funscript.handy_http", { status: reply.status }), reply.status >= 500);
    return body;
  }

  private async syncClock(): Promise<void> {
    const samples: { sentAt: number; receivedAt: number; serverTime: number }[] = [];
    for (let i = 0; i < (this.deps.samples ?? 5); i++) {
      const sentAt = this.deps.now();
      const serverTime = parseServerTime(this.config.version, await this.call(buildServerTime(this.config)));
      samples.push({ sentAt, receivedAt: this.deps.now(), serverTime });
    }
    this.clockOffset = estimateServerOffset(samples).offsetMs;
  }

  async probe(): Promise<void> {
    if (!parseConnected(this.config.version, await this.call(buildConnected(this.config)))) throw new DeviceError(ft("plugin.funscript.handy_offline"), true);
    await this.syncClock();
  }

  async prepare(script: Script, tuning: Tuning): Promise<void> {
    this.script = script;
    this.tuning = tuning;
    const connected = parseConnected(this.config.version, await this.call(buildConnected(this.config)));
    if (!connected) throw new DeviceError(ft("plugin.funscript.handy_offline"), true);
    await this.syncClock();
    await this.load();
  }

  /** Hosts the (possibly inverted) script and tells the device to fetch it. Skips both when nothing changed. */
  private async load(): Promise<void> {
    const script = this.script;
    if (!script) throw new DeviceError("No script loaded.");
    const effective = withInvert(script, this.tuning.inverted);
    const key = fingerprint(effective);
    let url = this.hosted.get(key);
    if (!url) {
      url = parseUploadUrl(await this.call(buildUpload(this.config, "suzaku.funscript", toFunscriptJson(effective))));
      this.hosted.set(key, url);
    }
    if (this.setupKey !== url) {
      await this.call(buildSetup(this.config, url));
      this.setupKey = url;
    }
  }

  async play(videoMs: number, rate: number): Promise<void> {
    if (this.config.version === "v2" && Math.abs(rate - 1) > 0.01) {
      await this.stop();
      throw new DeviceError(ft("plugin.funscript.handy_speed"));
    }
    const target = playTarget(videoMs, rate, this.tuning.offsetMs, this.deps.now() + this.clockOffset);
    await this.call(buildPlay(this.config, target.serverTimeMs, target.startTimeMs, rate));
  }

  async retune(tuning: Tuning, videoMs: number, rate: number, playing: boolean): Promise<void> {
    const invertChanged = tuning.inverted !== this.tuning.inverted;
    this.tuning = tuning;
    if (invertChanged) {
      await this.stop();
      await this.load();
    }
    if (playing) await this.play(videoMs, rate);
  }

  async stop(): Promise<void> {
    await this.call(buildStop(this.config));
  }

  async dispose(): Promise<void> {
    try { await this.stop(); } catch { /* the device may already be gone */ }
    this.script = null;
    this.hosted.clear();
    this.setupKey = "";
  }
}
