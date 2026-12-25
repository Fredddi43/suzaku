import type { InlineVideoEvent } from "../ui/studioContracts.ts";
// Runs plugin sessions for the native video player: starts them before it opens, feeds them the
// native player's events and the app's background signal, and stops them when it closes.

import { tr } from "../i18n/core.ts";
import type { ItemRef, PlayerEvent, PlayerHud, PlayerSession, PluginRegistry } from "./registry.ts";

export interface HostDeps {
  readonly registry: PluginRegistry;
  /** Draws (or with "" removes) the strip over the native player. */
  setHud(model: string, action?: (id: string) => void): void;
  /** Subscribes to the native player's events; call with nothing to stop. */
  observe(listener?: (event: PlayerEvent) => void): void;
  subscribeBackground(listener: () => void): () => void;
  notify(message: string): void;
}

interface Running {
  readonly id: string;
  readonly session: PlayerSession;
}

export class PlayerHost {
  private running: Running[] = [];
  private hudOwner: string | null = null;
  private unsubscribeBackground: (() => void) | null = null;
  private generation = 0;

  private readonly deps: HostDeps;

  constructor(deps: HostDeps) {
    this.deps = deps;
  }

  /** Plugin sessions are running for the player on screen. */
  get active(): boolean { return this.running.length > 0; }

  /**
   * Starts the enabled plugins' sessions for `item`, calls `present` (which opens the native
   * player and resolves whether it opened), then follows the player until it closes. A plugin that
   * fails to start is skipped: playback is never blocked by a plugin.
   */
  async play(item: ItemRef, offline: boolean, present: () => Promise<boolean>): Promise<boolean> {
    const stopping = this.endAll("replaced");
    const generation = this.generation;
    await stopping;
    if (generation !== this.generation) return false;
    const started: Running[] = [];
    for (const plugin of this.deps.registry.enabledWith("player-overlay")) {
      if (!plugin.startPlayer) continue;
      const id = plugin.manifest.id;
      // A session draws its first strip while it is still starting: the first plugin to try owns the strip.
      const claimed = this.hudOwner === null;
      if (claimed) this.hudOwner = id;
      try {
        const session = await plugin.startPlayer({
          item,
          offline,
          setHud: hud => { if (this.hudOwner === id && generation === this.generation) this.pushHud(hud); },
          notify: message => this.deps.notify(message),
        }, this.deps.registry.settings(id), this.deps.registry.secretReader(id));
        if (generation !== this.generation) {
          if (session) started.push({ id, session });
          await this.stopAll(started, "replaced");
          return false;
        }
        if (session) started.push({ id, session });
        else if (claimed && generation === this.generation) this.hudOwner = null;
      } catch (error) {
        if (claimed && generation === this.generation) this.hudOwner = null;
        this.deps.notify(error instanceof Error ? error.message : tr("plugin.could_not_start", { name: plugin.manifest.name }));
      }
    }
    // A newer play() overtook this one while it was starting.
    if (generation !== this.generation) { await this.stopAll(started, "replaced"); return false; }
    this.running = started;
    let opened = false;
    try { opened = await present(); }
    catch (error) { await this.endAll("closed"); throw error; }
    if (!opened || generation !== this.generation) {
      if (generation === this.generation) await this.endAll("closed");
      return false;
    }
    if (this.running.length > 0) {
      this.deps.observe(event => this.route(event));
      this.unsubscribeBackground = this.deps.subscribeBackground(() => { for (const r of this.running) r.session.onBackground?.(); });
    }
    return true;
  }

  private pushHud(hud: PlayerHud): void {
    this.deps.setHud(JSON.stringify(hud), id => this.running.find(r => r.id === this.hudOwner)?.session.onHudAction(id));
  }

  private route(event: PlayerEvent): void {
    if (event.type === "closed") { void this.endAll("closed"); return; }
    for (const r of this.running) r.session.onEvent(event);
  }

  /** Stops every running session (a disabled plugin, leaving the app screen) and clears the strip. */
  async endAll(reason: "closed" | "background" | "replaced" | "disabled"): Promise<void> {
    ++this.generation;
    const running = this.running;
    this.running = [];
    this.hudOwner = null;
    this.deps.observe(undefined);
    this.unsubscribeBackground?.();
    this.unsubscribeBackground = null;
    this.deps.setHud("");
    await this.stopAll(running, reason);
  }

  private async stopAll(list: readonly Running[], reason: "closed" | "background" | "replaced" | "disabled"): Promise<void> {
    await Promise.all(list.map(async r => { try { await r.session.stop(reason); } catch { /* a plugin's cleanup must not break the app */ } }));
  }
}


// Unlike the legacy host this owns no singleton native callbacks. The viewer
// supplies only events already validated against its decoder generation.
export class InlinePluginHost {
  private readonly registry: PluginRegistry;
  private readonly notify: (message: string) => void;
  private generation = 0;
  private running: Running[] = [];
  private latest?: PlayerEvent;
  private lastTick = -Infinity;
  private owner?: string;
  private hud?: PlayerHud;
  private listeners = new Set<() => void>();
  private activeListeners = new Set<(active: boolean) => void>();
  private lastActive = false;
  private off?: () => void;
  constructor(registry: PluginRegistry, notify: (message: string) => void) {
    this.registry = registry;
    this.notify = notify;
  }
  get active(): boolean { return this.running.length > 0; }
  read = () => this.hud;
  subscribe = (cb: () => void) => { this.listeners.add(cb); return () => { this.listeners.delete(cb); }; };
  observeActive = (cb: (active: boolean) => void) => {
    this.activeListeners.add(cb);
    cb(this.active);
    return () => { this.activeListeners.delete(cb); };
  };
  private syncActive() {
    const next = this.running.length > 0;
    if (next === this.lastActive) return;
    this.lastActive = next;
    for (const cb of this.activeListeners) cb(next);
  }
  private display(hud?: PlayerHud) {
    if (this.hud === hud) return;
    this.hud = hud;
    for (const cb of this.listeners) cb();
  }
  start(item: ItemRef, offline: boolean) {
    this.end();
    const generation = this.generation;
    const enabled = this.registry.enabledWith("player-overlay");
    this.off = this.registry.subscribe(() => {
      const active = this.registry.enabledWith("player-overlay");
      if (enabled.some(p => !active.includes(p))) this.end("disabled");
    });
    for (const plugin of enabled) {
      const id = plugin.manifest.id;
      void Promise.resolve().then(async () => {
        if (generation !== this.generation) return;
        let model: PlayerHud | undefined;
        const session = await plugin.startPlayer?.({
          item, offline, inline:true,
          notify: text => { if (generation === this.generation) this.notify(text); },
          setHud: hud => {
            model = hud;
            if (generation === this.generation && this.owner === id) this.display(hud);
          },
        },this.registry.settings(id),this.registry.secretReader(id));
        if (!session) return;
        if (generation !== this.generation) { await session.stop("replaced"); return; }
        this.running.push({id,session});
        this.syncActive();
        if (!this.owner) { this.owner = id; this.display(model); }
        if (this.latest) session.onEvent({...this.latest,type:"state"});
      }).catch(() => { if (generation === this.generation) this.notify(tr("plugin.player_extension_unavailable")); });
    }
  }
  action(id: string) {
    try { this.running.find(r => r.id === this.owner)?.session.onHudAction(id); }
    catch { this.notify(tr("plugin.device_action_unavailable")); }
  }
  event(e: InlineVideoEvent) {
    if (e.type === "closed" || e.type === "error" || e.state === "failed") { this.end(); return; }
    const tick = e.type === "progress";
    const event: PlayerEvent = {type:tick ? "tick" : "state",state:e.state === "loading" ? "buffering" : e.state,
      positionMs:e.positionMs, durationMs:e.durationMs, rate:e.rate, wall:e.wall};
    this.latest = event;
    if (tick && e.wall - this.lastTick < 1000) return;
    this.lastTick = e.wall;
    for (const r of this.running) {
      try { r.session.onEvent(event); } catch { /* isolate a failing extension */ }
    }
  }
  background() {
    for (const r of this.running) {
      try { r.session.onBackground?.(); } catch { /* independent sessions */ }
    }
  }
  end(reason: "closed"|"disabled" = "closed") {
    ++this.generation;
    this.off?.();
    this.off = undefined;
    this.owner = this.latest = undefined;
    this.lastTick = -Infinity;
    this.display();
    const stopped = this.running.splice(0);
    this.syncActive();
    for (const r of stopped) {
      try { void Promise.resolve(r.session.stop(reason)).catch(() => {}); } catch { /* independent cleanup */ }
    }
  }
}
