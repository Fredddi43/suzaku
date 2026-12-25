// One funscript session per played video: it follows the native player's events and drives the
// devices. The decisions (when to start, resync or stop) are pure functions so they are tested
// without devices or a clock.

import type { PlayerEvent, PlayerHud, PlayerSession } from "../registry.ts";
import { DeviceError, type DeviceDriver } from "./devices.ts";
import { ft } from "./text.ts";
import { NEUTRAL, heatmap, type Script, type Tuning } from "./script.ts";

/** A video position this far from where the device should be triggers a resync (a seek or drift). */
export const DRIFT_TOLERANCE_MS = 250;
/** No event for this long while playing means the app or the player has stalled: stop the devices. */
export const STALE_AFTER_MS = 3500;
export const HEAT_BUCKETS = 160;
export const OFFSET_STEP_MS = 50;

export interface Anchor {
  readonly videoMs: number;
  readonly wall: number;
  readonly rate: number;
}

export type SyncPlan = "play" | "stop" | "none";

/**
 * What to do with the devices for a player event. `anchor` is where the devices were last told to
 * play from (null when they are stopped); `blocked` means a background/connection stop is in force
 * and only a fresh state change (not a tick) may resume.
 */
export function planSync(anchor: Anchor | null, event: PlayerEvent, blocked: boolean): SyncPlan {
  if (event.type === "closed" || event.state !== "playing") return anchor ? "stop" : "none";
  if (blocked && event.type !== "state") return "none";
  if (!anchor) return "play";
  if (Math.abs(event.rate - anchor.rate) > 0.001) return "play";
  const expected = anchor.videoMs + (event.wall - anchor.wall) * anchor.rate;
  return Math.abs(event.positionMs - expected) > DRIFT_TOLERANCE_MS ? "play" : "none";
}

/**
 * The app resigned active (background, app switcher, Control Centre, a call). Devices stop unless
 * the user allowed background playback AND the video is still playing.
 */
export function shouldStopOnBackground(opts: { allowBackground: boolean; playing: boolean }): boolean {
  return !(opts.allowBackground && opts.playing);
}

export interface TuningStore {
  /** Saves offset/invert for the video (suzakud POST). Failures are reported, not thrown. */
  save(tuning: Tuning): Promise<void>;
}

export interface SessionDeps {
  readonly script: Script;
  readonly tuning: Tuning;
  readonly drivers: readonly DeviceDriver[];
  readonly connect?: () => Promise<DeviceDriver[]>;
  readonly allowBackground: boolean;
  readonly now: () => number;
  readonly setHud: (hud: PlayerHud) => void;
  readonly notify: (message: string) => void;
  readonly store: TuningStore;
  /** Loads another script from a file / library item; resolves the new script and tuning. */
  readonly loadOther: () => Promise<{ script: Script; tuning: Tuning } | null>;
  readonly setTimer: (fn: () => void, ms: number) => unknown;
  readonly clearTimer: (handle: unknown) => void;
  /** Debounce for saving tuning. */
  readonly saveDelayMs?: number;
}

export class FunscriptSession implements PlayerSession {
  private script: Script;
  private tuning: Tuning;
  private anchor: Anchor | null = null;
  private blocked = false;
  private last: PlayerEvent | null = null;
  private lastSeen = 0;
  private status: string;
  private drivers: readonly DeviceDriver[];
  private consent = 0;
  private connecting = false;
  private ready: DeviceDriver[] = [];
  private failures = new Map<DeviceDriver, string>();
  private saveTimer: unknown = null;
  private watchdog: unknown = null;
  private ended = false;
  private chain: Promise<void> = Promise.resolve();

  private readonly deps: SessionDeps;

  constructor(deps: SessionDeps) {
    this.deps = deps;
    this.drivers = deps.drivers;
    this.script = deps.script;
    this.tuning = deps.tuning;
    this.status = deps.connect ? ft("plugin.funscript.loaded_disconnected") : deps.drivers.length === 0 ? ft("plugin.funscript.loaded_no_device") : ft("plugin.funscript.connecting");
    for (const d of deps.drivers) d.onLost = reason => this.lost(d, reason);
    this.publish();
  }

  /** Connects the devices; failures show in the HUD and never block the video. */
  private async connect() {
    if (!this.deps.connect || this.connecting || this.ended) return;
    const consent = ++this.consent;
    this.connecting = true;
    this.status = ft("plugin.funscript.connecting");
    this.publish();
    try {
      const devices = await this.deps.connect();
      if (consent !== this.consent || this.ended) {
        await Promise.allSettled(devices.map(d => d.dispose()));
        return;
      }
      this.drivers = devices;
      for (const d of devices) d.onLost = reason => this.lost(d, reason);
      this.blocked = false;
      await this.start();
    } catch {
      if (consent === this.consent) this.status = ft("plugin.funscript.could_not_connect");
    } finally {
      if (consent === this.consent) { this.connecting = false; this.publish(); }
    }
  }

  private disconnect() {
    ++this.consent;
    this.connecting = false;
    this.anchor = null;
    const devices = this.drivers;
    this.drivers = [];
    this.ready = [];
    this.failures.clear();
    if (this.watchdog !== null) this.deps.clearTimer(this.watchdog);
    this.watchdog = null;
    this.status = ft("plugin.funscript.disconnected");
    if (!this.ended) this.publish();
    for (const d of devices) {
      d.onLost = undefined;
      void (d.halt ? d.halt() : d.stop()).catch(() => {}).then(() => d.dispose()).catch(() => {});
    }
  }

  async start(): Promise<void> {
    const consent = this.consent;
    await Promise.all(this.drivers.map(async d => {
      try {
        await d.prepare(this.script, this.tuning);
        if (this.ended || consent !== this.consent) { await d.dispose(); return; }
        this.ready.push(d);
      } catch (error) {
        if (consent === this.consent) this.failures.set(d, describe(error, d.label));
      }
    }));
    if (this.ended || consent !== this.consent) return;
    this.refreshStatus();
    this.publish();
    // The player may already be playing while devices connected.
    if (this.last && !this.ended) this.onEvent(this.last);
    if (this.drivers.length) this.armWatchdog();
  }

  /** Runs device work one step at a time, so a stop is never overtaken by an older play. */
  private enqueue(work: () => Promise<void>): void {
    this.chain = this.chain.then(work, work).catch(() => {});
  }

  private refreshStatus(): void {
    const names = this.ready.map(d => d.label);
    const failed = [...this.failures.values()];
    this.status = failed.length > 0 ? failed.join(" ") : names.length > 0 ? ft("plugin.funscript.playing_on", { devices: names.join(" + ") }) : this.drivers.length === 0 ? ft("plugin.funscript.loaded_no_device") : ft("plugin.funscript.connecting");
  }

  private publish(): void {
    const label = (ms: number) => (ms > 0 ? `+${ms}` : `${ms}`);
    this.deps.setHud({
      heat: heatmap(this.script.actions, this.last?.durationMs || this.script.durationMs, HEAT_BUCKETS, this.tuning.offsetMs),
      status: this.blocked ? ft("plugin.funscript.status_stopped", { status: this.status }) : this.status,
      chips: [
        ...(this.deps.connect ? [this.drivers.length || this.connecting
          ? {id:"disconnect",label:ft("plugin.funscript.disconnect")} : {id:"connect",label:ft("plugin.funscript.connect")}] : []),
        { id: `offset:-${OFFSET_STEP_MS}`, label: `−${OFFSET_STEP_MS} ms` },
        { id: "offset:reset", label: `${label(this.tuning.offsetMs)} ms`, on: this.tuning.offsetMs !== 0 },
        { id: `offset:+${OFFSET_STEP_MS}`, label: `+${OFFSET_STEP_MS} ms` },
        { id: "invert", label: ft("plugin.funscript.invert"), on: this.tuning.inverted },
        { id: "load", label: ft("plugin.funscript.load_menu") },
      ],
    });
  }

  onEvent(event: PlayerEvent): void {
    if (this.ended) return;
    this.last = event;
    this.lastSeen = this.deps.now();
    if (event.type === "state") this.blocked = false;
    const plan = planSync(this.anchor, event, this.blocked);
    if (plan === "stop") {
      this.anchor = null;
      this.enqueue(() => this.eachReady(d => d.stop()));
    } else if (plan === "play" && this.ready.length > 0) {
      this.anchor = { videoMs: event.positionMs, wall: event.wall, rate: event.rate };
      const anchor = this.anchor;
      this.enqueue(() => this.eachReady(d => d.play(anchor.videoMs, anchor.rate)));
    }
    if (event.type === "closed") void this.stop("closed");
  }

  private async eachReady(act: (d: DeviceDriver) => Promise<void>): Promise<void> {
    await Promise.all([...this.ready].map(async d => {
      try { await act(d); }
      catch (error) {
        this.failures.set(d, describe(error, d.label));
        if (error instanceof DeviceError && error.lost) this.lost(d, error.message);
        else { this.anchor = null; this.refreshStatus(); this.publish(); }
      }
    }));
  }

  /** A device dropped or became unreachable: stop every device, keep the video going. */
  private lost(driver: DeviceDriver, reason: string): void {
    if (this.ended) return;
    this.failures.set(driver, reason);
    this.ready = this.ready.filter(d => d !== driver);
    this.anchor = null;
    this.blocked = true;
    this.enqueue(() => this.stopEverything());
    this.refreshStatus();
    this.publish();
  }

  private async stopEverything(): Promise<void> {
    await Promise.all(this.drivers.map(d => (d.halt ? d.halt() : d.stop()).catch(() => {})));
  }

  /** The app resigned active. Pass whether the player is still playing in the background. */
  onBackground(): void {
    if (this.ended) return;
    if (this.deps.connect) { this.disconnect(); return; }
    const playing = this.last?.state === "playing";
    if (!shouldStopOnBackground({ allowBackground: this.deps.allowBackground, playing })) return;
    this.anchor = null;
    this.blocked = true;
    this.enqueue(() => this.stopEverything());
    this.status = ft("plugin.funscript.stopped_background");
    this.publish();
  }

  private lastWatch = 0;

  private armWatchdog(): void {
    if (this.ended) return;
    this.watchdog = this.deps.setTimer(() => {
      if (this.ended) return;
      const now = this.deps.now();
      // Timers did not run for a while: the app was suspended, so the silence is not the player's.
      const suspended = this.lastWatch !== 0 && now - this.lastWatch > 2500;
      this.lastWatch = now;
      if (suspended) this.lastSeen = now;
      if (this.anchor && this.deps.now() - this.lastSeen > STALE_AFTER_MS) {
        this.anchor = null;
        this.blocked = true;
        this.enqueue(() => this.stopEverything());
        this.status = ft("plugin.funscript.stopped_stalled");
        this.publish();
      }
      this.armWatchdog();
    }, 1000);
  }

  onHudAction(id: string): void {
    if (this.ended) return;
    if (id === "connect" && !this.drivers.length) void this.connect();
    else if (id === "disconnect" && this.deps.connect) this.disconnect();
    else if (id.startsWith("offset:")) {
      const arg = id.slice(7);
      const next = arg === "reset" ? 0 : this.tuning.offsetMs + Number(arg);
      this.retune({ ...this.tuning, offsetMs: Math.max(-30000, Math.min(30000, Math.round(next))) });
    } else if (id === "invert") this.retune({ ...this.tuning, inverted: !this.tuning.inverted });
    else if (id === "load") void this.loadOther();
  }

  private retune(next: Tuning): void {
    this.tuning = next;
    const ev = this.last;
    const playing = ev?.state === "playing" && !this.blocked && this.ready.length > 0;
    if (playing && ev) {
      const elapsed = (this.deps.now() - ev.wall) * ev.rate;
      this.anchor = { videoMs: ev.positionMs + elapsed, wall: this.deps.now(), rate: ev.rate };
    }
    const anchor = this.anchor;
    this.enqueue(() => this.eachReady(d => d.retune(next, anchor?.videoMs ?? 0, anchor?.rate ?? 1, playing)));
    this.publish();
    this.scheduleSave();
  }

  private scheduleSave(): void {
    if (this.saveTimer !== null) this.deps.clearTimer(this.saveTimer);
    this.saveTimer = this.deps.setTimer(() => { this.saveTimer = null; void this.flushSave(); }, this.deps.saveDelayMs ?? 600);
  }

  private async flushSave(): Promise<void> {
    try { await this.deps.store.save(this.tuning); }
    catch { this.deps.notify(ft("plugin.funscript.could_not_save_offset")); }
  }

  private async loadOther(): Promise<void> {
    let loaded: { script: Script; tuning: Tuning } | null;
    try { loaded = await this.deps.loadOther(); }
    catch (error) { this.deps.notify(error instanceof Error ? error.message : ft("plugin.funscript.could_not_load_that")); return; }
    if (!loaded || this.ended) return;
    this.script = loaded.script;
    this.tuning = loaded.tuning;
    this.anchor = null;
    this.blocked = false;
    if (this.deps.connect && !this.drivers.length) { this.publish(); return; }
    const consent = this.consent;
    this.status = ft("plugin.funscript.connecting");
    this.publish();
    this.enqueue(async () => {
      if (this.ended || consent !== this.consent) return;
      this.ready = [];
      this.failures.clear();
      await Promise.all(this.drivers.map(async d => {
        try { await d.prepare(this.script, this.tuning); if (!this.ended && consent === this.consent) this.ready.push(d); else await d.dispose(); }
        catch (error) { this.failures.set(d, describe(error, d.label)); }
      }));
      if (this.ended || consent !== this.consent) return;
      this.refreshStatus();
      this.publish();
      if (this.last) this.onEvent({ ...this.last, type: "state" });
    });
  }

  async stop(reason: "closed" | "background" | "replaced" | "disabled"): Promise<void> {
    if (this.ended) return;
    this.ended = true;
    if (this.deps.connect) this.disconnect();
    if (this.saveTimer !== null) { this.deps.clearTimer(this.saveTimer); this.saveTimer = null; await this.flushSave(); }
    if (this.watchdog !== null) this.deps.clearTimer(this.watchdog);
    await this.chain.catch(() => {});
    await Promise.all(this.drivers.map(d => d.dispose().catch(() => {})));
    void reason;
  }
}

function describe(error: unknown, label: string): string {
  return error instanceof Error && error.message ? error.message : ft("plugin.funscript.device_failed", { device: label });
}

export { NEUTRAL };
