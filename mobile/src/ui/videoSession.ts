import { tr, type TranslationKey } from "../i18n/core.ts";
import type { InlineVideoCommand, InlineVideoEvent, InlineVideoOptions } from "./studioContracts.ts";
import { stepFramePosition } from "./videoPowerTools.ts";

export const HIDE_AFTER = 2800;
export const SCRUB_INTERVAL = 100;
export const MIN_AB_SPAN_MS = 250;
/** Playback failures are catalog keys, so the player shows them in the current language. */
export type VideoFailure = Extract<
  TranslationKey,
  "video.original_not_downloaded" | "video.format_unsupported" | "video.playback_interrupted"
>;
export const OFFLINE: VideoFailure = "video.original_not_downloaded";
export const UNSUPPORTED: VideoFailure = "video.format_unsupported";
export const STALLED: VideoFailure = "video.playback_interrupted";
export type VideoSource = {url: string; bearerToken: string};
export interface AbLoopRange {
  readonly startMs: number | null;
  readonly endMs: number | null;
}
export const EMPTY_AB_LOOP: AbLoopRange = { startMs: null, endMs: null };

/** True while point A is marked and the user has not yet marked point B. */
export function isAwaitingAbLoopEnd(abLoop: AbLoopRange): boolean {
  return abLoop.startMs !== null && abLoop.endMs === null;
}

/**
 * Formats full A-B repeat status with explicit timecodes for transport chrome:
 * - Off -> `"A-B"`
 * - Point A marked, awaiting B -> `"A 0:12 → B?"`
 * - Active A-B range -> `"A 0:12 – B 0:24"`
 */
export function formatAbLoopText(abLoop: AbLoopRange): string {
  if (abLoop.startMs === null) return "A-B";
  const a = timecode(abLoop.startMs);
  if (abLoop.endMs === null) return `A ${a} → B?`;
  return `A ${a} – B ${timecode(abLoop.endMs)}`;
}

/** Compact label for fixed-width 44pt rail buttons (`"A-B"`, `"B?"`, `"A–B"`). */
export function formatAbLoopCompactText(abLoop: AbLoopRange): string {
  if (abLoop.startMs !== null && abLoop.endMs === null) return "B?";
  if (abLoop.startMs !== null && abLoop.endMs !== null) return "A–B";
  return "A-B";
}

/** Accessibility label describing the current A-B repeat state and next tap action. */
export function formatAbLoopLabel(abLoop: AbLoopRange): string {
  if (abLoop.startMs === null) return tr("video.set_ab_start");
  const a = timecode(abLoop.startMs);
  if (abLoop.endMs === null) return tr("video.ab_point_a_set", { time: a });
  return tr("video.ab_range_clear", { start: a, end: timecode(abLoop.endMs) });
}
export interface PlayerBridge {
  mount(session: string, source: VideoSource, options: InlineVideoOptions, receive: (e: InlineVideoEvent) => void): Promise<boolean>;
  control(session: string, command: InlineVideoCommand): Promise<boolean>;
  unmount(session: string): Promise<boolean>;
}

interface Snapshot {
  readonly event: InlineVideoEvent;
  readonly firstFrame: boolean;
  readonly error?: VideoFailure;
  readonly legacy?: boolean;
  readonly target?: number;
  readonly awaiting?: number;
  readonly intent: boolean;
  readonly scrubbing: boolean;
  readonly abLoop: AbLoopRange;
}

export function initialVideo(session: string, p: InlineVideoOptions): Snapshot {
  return {firstFrame:false, intent:p.autoplay, scrubbing:false, abLoop:EMPTY_AB_LOOP, event:{
    v:1, session, seq:-1, type:"state", state:"loading", positionMs:p.startMs, durationMs:0,
    bufferedToMs:0, seekable:false, rate:p.rate, muted:p.muted, loop:p.loop,
    wall:0, canPip:false, presentation:"inline",
  }};
}

export function shouldHideVideoThumb(params: {
  readonly isVideo: boolean;
  readonly firstFrame: boolean;
  readonly unavailable: boolean;
  readonly sessionId: string;
  readonly hiddenSession: string | null;
}): boolean {
  return (
    params.isVideo &&
    params.firstFrame &&
    !params.unavailable &&
    params.sessionId !== "" &&
    params.hiddenSession === params.sessionId
  );
}

/**
 * Cycles A-B repeat cleanly:
 * - Off -> marks A at `positionMs`
 * - A marked -> marks B at `positionMs`, swapping if `B < A` and enforcing `MIN_AB_SPAN_MS`
 * - A-B active -> clears back to Off
 */
export function nextAbLoop(current: AbLoopRange, positionMs: number, durationMs: number): AbLoopRange {
  if (!Number.isFinite(durationMs) || durationMs < MIN_AB_SPAN_MS) return EMPTY_AB_LOOP;
  const dur = Math.round(durationMs);
  const pos = Math.round(Math.max(0, Math.min(dur, Number.isFinite(positionMs) ? positionMs : 0)));
  if (current.startMs === null) {
    return { startMs: pos, endMs: null };
  }
  if (current.endMs === null) {
    const rawA = Math.round(Math.max(0, Math.min(dur, current.startMs)));
    let start = Math.min(rawA, pos);
    let end = Math.max(rawA, pos);
    if (end - start < MIN_AB_SPAN_MS) {
      end = Math.min(dur, start + MIN_AB_SPAN_MS);
      if (end - start < MIN_AB_SPAN_MS) {
        start = Math.max(0, end - MIN_AB_SPAN_MS);
      }
    }
    return { startMs: start, endMs: end };
  }
  return EMPTY_AB_LOOP;
}

export function videoEvent(s: Snapshot, event: InlineVideoEvent): Snapshot {
  if (s.error || s.legacy || event.v !== 1 || event.session !== s.event.session || event.seq <= s.event.seq) return s;
  if (event.type === "seeked" && (s.awaiting === undefined || event.requestId !== s.awaiting)) return s;
  const failed = event.type === "error" || event.state === "failed" || event.type === "closed";
  const error = failed ? (/offline|missing|source_unavailable/i.test(event.code ?? "") ? OFFLINE :
    /format|codec|decode|unsupported/i.test(event.code ?? "") ? UNSUPPORTED : STALLED) : undefined;
  const done = failed || event.type === "seeked";
  return {...s, event, error, firstFrame:s.firstFrame || event.type === "firstFrame",
    awaiting:done ? undefined : s.awaiting, target:done ? undefined : s.target,
    scrubbing:failed ? false : s.scrubbing,
    intent:failed || (event.state === "ended" && !event.loop && s.target === undefined) ? false : s.intent};
}

export function timecode(ms: number) {
  if (!Number.isFinite(ms) || ms < 0) return "–:––";
  const s = Math.floor(ms / 1000), h = Math.floor(s / 3600), m = Math.floor(s / 60) % 60;
  const pad = (n: number) => String(n).padStart(2,"0");
  return (h ? h + ":" + pad(m) : String(m)) + ":" + pad(s % 60);
}

// All mounted viewers share a single native decoder. Cleanup queues behind any
// outstanding mount, including a mount from a screen now below the stack.
let tail = Promise.resolve();
function serial(job: () => Promise<void>) {
  tail = tail.then(job).catch(() => {});
  return tail;
}
let sequence = 0;
type Hold = "drag" | "blur" | "sheet" | "menu";
type Timer = ReturnType<typeof setTimeout>;
export class VideoSession {
  private snapshot: Snapshot;
  private listeners = new Set<() => void>();
  private holds = new Set<Hold>();
  private bridge?: PlayerBridge;
  private generation = 0;
  private request = 0;
  private before?: number;
  private lastPreview = -Infinity;
  private previewTimer?: Timer;
  private hideTimer?: Timer;
  private seekTimeout?: Timer;
  private reader = false;
  private explicitPause = false;
  private pendingPlay = false;
  private pinned = false;
  private keepChromeHidden = false;
  private chromeShown = true;
  private pluginProgress = false;
  private alwaysEmitProgress = false;
  private lastSentProgress = true;
  private readonly chrome: (show:boolean) => void;
  private readonly options: InlineVideoOptions;
  private readonly publish: (e: InlineVideoEvent) => void;

  constructor(options: InlineVideoOptions, chrome: (show:boolean) => void, publish: (e: InlineVideoEvent) => void = () => {}, initialChromeVisible = true) {
    this.options = options;
    this.chrome = chrome;
    this.publish = publish;
    this.keepChromeHidden = !initialChromeVisible;
    this.chromeShown = initialChromeVisible;
    this.snapshot = initialVideo("", options);
  }
  read = () => this.snapshot;
  subscribe = (fn: () => void) => { this.listeners.add(fn); return () => { this.listeners.delete(fn); }; };
  private progressRequired() {
    return this.chromeShown || this.pluginProgress || this.alwaysEmitProgress || this.scrubbing;
  }
  private syncProgress() {
    const needed = this.progressRequired();
    if (needed === this.lastSentProgress) return;
    this.lastSentProgress = needed;
    if (this.bridge && !this.snapshot.error && !this.snapshot.legacy) {
      this.send({ op: "progress", value: needed });
    }
  }
  private update(next: Snapshot) {
    this.snapshot = next;
    for (const fn of this.listeners) fn();
  }
  private fail(error: VideoFailure) {
    this.clearSeek();
    this.keepChromeHidden = false;
    this.chromeShown = true;
    this.update({...this.snapshot, error, intent:false, target:undefined, awaiting:undefined, scrubbing:false});
    this.publish({...this.snapshot.event,type:"error",state:"failed"});
    void this.close();
    this.interact();
  }
  async start(bridge: PlayerBridge | undefined, resolve: () => Promise<VideoSource | null>, ready?: (source: VideoSource) => void) {
    this.close();
    const generation = this.generation;
    const session = "inline-" + Date.now() + "-" + ++sequence;
    const current = () => generation === this.generation;
    const old = this.snapshot;
    const preservedAbLoop = old.abLoop;
    const options = {...this.options, startMs:old.event.positionMs, autoplay:old.error ? true : old.intent,
      loop:old.event.loop, muted:old.event.muted, rate:old.event.rate};
    this.explicitPause = !options.autoplay;
    this.pendingPlay = false;
    this.update({ ...initialVideo(session, options), abLoop: preservedAbLoop });
    this.interact(!this.keepChromeHidden);
    try {
      const source = await resolve();
      if (!current()) return;
      if (!source) { this.fail(OFFLINE); return; }
      if (!bridge) { this.update({...this.snapshot, legacy:true}); return; }
      await serial(async () => {
        if (!current()) return;
        this.bridge = bridge;
        this.lastSentProgress = true;
        try {
          const ok = await bridge.mount(session, source, {...options, autoplay:this.canPlay()}, e => {
            if (current()) this.receive(e);
          });
          if (!current() || this.snapshot.error) return;
          if (!ok) this.update({...this.snapshot, legacy:true});
          else {
            this.syncProgress();
            const activeAb = this.snapshot.abLoop;
            if (activeAb.startMs !== null && activeAb.endMs !== null) {
              this.send({ op: "abLoop", startMs: activeAb.startMs, endMs: activeAb.endMs });
            }
            try { ready?.(source); } catch { /* optional overlay */ }
          }
        } catch { if (current()) this.fail(STALLED); }
      });
    } catch { if (current()) this.fail(STALLED); }
  }
  close() {
    ++this.generation;
    this.clearSeek();
    this.holds.delete("menu");
    this.holds.delete("drag");
    clearTimeout(this.hideTimer);
    this.hideTimer = undefined;
    const bridge = this.bridge, session = this.snapshot.event.session;
    this.bridge = undefined;
    if (bridge) return serial(async () => { await bridge.unmount(session); });
    return Promise.resolve();
  }
  private send(command: InlineVideoCommand) {
    const bridge = this.bridge, generation = this.generation, session = this.snapshot.event.session;
    if (!bridge || this.snapshot.error || this.snapshot.legacy) return;
    if (command.op === "pause") {
      this.pendingPlay = false;
      this.publish({...this.snapshot.event,type:"state",state:"paused"});
    }
    if (command.op === "play") this.pendingPlay = true;
    void serial(async () => {
      if (generation !== this.generation) return;
      if (command.op === "seek" && !command.exact && !this.scrubbing) return;
      if (command.op === "play" && !this.canPlay()) return;
      let ok = false;
      try { ok = await bridge.control(session,command); } catch { /* report as interrupted */ }
      if (!ok && generation === this.generation && (command.op === "play" || command.op === "pause" ||
        (command.op === "seek" && command.requestId === this.snapshot.awaiting))) this.fail(STALLED);
    });
  }
  private receive(event: InlineVideoEvent) {
    const old = this.snapshot;
    let next = videoEvent(old,event);
    if (old === next) return;
    // Native pauses from interruptions and fullscreen controls override autoplay.
    if (!this.holds.size && old.target === undefined && event.type === "state") {
      if (event.state === "paused" && !this.pendingPlay &&
        (old.event.state === "playing" || old.event.state === "buffering")) next = {...next,intent:false};
      if (event.state === "playing") {
        this.pendingPlay = false;
        if (event.presentation !== "inline") this.explicitPause = false;
        if (!this.explicitPause) next = {...next,intent:true};
      }
    }
    this.update(next);
    this.publish(!this.canPlay() && event.state === "playing" ? {...event,state:"paused"} : event);
    if (next.error) { this.keepChromeHidden = false; void this.close(); this.interact(); return; }
    if (event.type === "seeked") {
      clearTimeout(this.seekTimeout);
      if (this.canPlay()) this.send({op:"play"});
    }
    if (event.state !== old.event.state || event.type === "seeked") this.interact(!this.keepChromeHidden);
  }
  private canPlay() { return this.snapshot.intent && !this.holds.size && this.snapshot.target === undefined; }
  get scrubbing() { return this.before !== undefined; }
  hold(reason: Hold, active: boolean) {
    if (this.holds.has(reason) === active) return;
    const playing = this.canPlay();
    if (active) this.holds.add(reason); else this.holds.delete(reason);
    if (playing !== this.canPlay()) this.send({op:playing ? "pause" : "play"});
    this.interact(reason !== "drag" && !this.keepChromeHidden);
  }
  background() {
    if (this.snapshot.event.presentation === "pip") return;
    this.explicitPause = true;
    this.keepChromeHidden = false;
    this.update({...this.snapshot,intent:false});
    this.send({op:"pause"});
    this.interact();
  }
  pinChrome(active: boolean) { this.pinned = active; this.interact(false); }
  setChromeHidden(hidden: boolean) {
    this.keepChromeHidden = hidden;
    this.chromeShown = !hidden;
    this.syncProgress();
    this.interact(false);
  }
  setPluginProgressNeeded(needed: boolean) {
    if (this.pluginProgress === needed) return;
    this.pluginProgress = needed;
    this.syncProgress();
  }
  setAlwaysEmitProgress(needed: boolean) {
    if (this.alwaysEmitProgress === needed) return;
    this.alwaysEmitProgress = needed;
    this.syncProgress();
  }
  setFullscreen(active: boolean) {
    this.send({ op: "fullscreen", value: active });
  }
  screenReader(active: boolean) {
    this.reader = active;
    if (active) this.keepChromeHidden = false;
    this.interact(active || !this.keepChromeHidden);
  }
  interact(show = true) {
    clearTimeout(this.hideTimer);
    if (show) {
      this.keepChromeHidden = false;
      this.chromeShown = true;
      this.syncProgress();
      this.chrome(true);
    }
    if (
      this.canPlay() &&
      !this.reader &&
      !this.pinned &&
      !isAwaitingAbLoopEnd(this.snapshot.abLoop) &&
      this.snapshot.event.state === "playing"
    ) {
      this.hideTimer = setTimeout(() => {
        this.chromeShown = false;
        this.syncProgress();
        this.chrome(false);
      }, HIDE_AFTER);
    }
  }
  cycleAbLoop(): AbLoopRange {
    if (!this.canAbLoop()) return this.snapshot.abLoop;
    const prev = this.snapshot.abLoop;
    const currentPos = this.snapshot.target ?? this.snapshot.event.positionMs;
    const next = nextAbLoop(prev, currentPos, this.snapshot.event.durationMs);
    const wasActive = prev.startMs !== null && prev.endMs !== null;
    const isActive = next.startMs !== null && next.endMs !== null;
    const restartEnded = isActive && this.snapshot.event.state === "ended";
    if (restartEnded) this.explicitPause = false;
    this.update({
      ...this.snapshot,
      abLoop: next,
      ...(restartEnded ? { intent: true } : {}),
    });
    this.interact();
    if (isActive) {
      this.send({ op: "abLoop", startMs: next.startMs, endMs: next.endMs });
      if (restartEnded && this.canPlay()) this.send({ op: "play" });
    } else if (wasActive) {
      this.send({ op: "abLoop", startMs: null, endMs: null });
    }
    return next;
  }
  clearAbLoop() {
    const prev = this.snapshot.abLoop;
    if (prev.startMs === null && prev.endMs === null) return;
    const wasActive = prev.startMs !== null && prev.endMs !== null;
    this.update({ ...this.snapshot, abLoop: EMPTY_AB_LOOP });
    this.interact(!this.keepChromeHidden);
    if (wasActive) this.send({ op: "abLoop", startMs: null, endMs: null });
  }
  toggle() {
    if (this.snapshot.error || this.snapshot.legacy) return;
    const intent = !this.snapshot.intent;
    this.explicitPause = !intent;
    this.update({...this.snapshot,intent});
    if (intent && this.snapshot.event.state === "ended" && this.canSeek()) this.scrub("end",0);
    else if (!intent || this.canPlay()) this.send({op:intent ? "play" : "pause"});
    this.interact();
  }
  command(command: Exclude<InlineVideoCommand,{op:"play"|"pause"|"seek"}>) {
    const restartEnded = command.op === "loop" && command.value && this.snapshot.event.state === "ended";
    if (restartEnded) {
      this.explicitPause = false;
      this.update({ ...this.snapshot, intent: true });
    }
    this.interact();
    this.send(command);
    if (restartEnded && this.canPlay()) {
      this.send({ op: "play" });
    }
  }
  canSeek() { return this.snapshot.event.seekable && this.snapshot.event.durationMs > 0 && !this.snapshot.error; }
  canAbLoop() { return this.canSeek() && this.snapshot.event.durationMs >= MIN_AB_SPAN_MS; }
  skip(ms: number) {
    if (!this.canSeek()) return false;
    const {event,target} = this.snapshot;
    this.scrub("end", ((target ?? event.positionMs) + ms) / event.durationMs);
    return true;
  }
  /** Jumps directly to `ms` (clamped to `[0, durationMs]`) using an exact seek. */
  seekToMs(ms: number) {
    if (!this.canSeek() || !Number.isFinite(ms)) return false;
    const dur = this.snapshot.event.durationMs;
    if (dur <= 0) return false;
    const clamped = Math.max(0, Math.min(dur, Math.round(ms)));
    this.scrub("end", clamped / dur);
    return true;
  }
  /**
   * Steps backward (`-1`) or forward (`+1`) by one frame (`1000 / fps` ms, defaulting to
   * 30 fps = 33 ms). Auto-pauses cleanly if playback is active, then performs an exact seek.
   */
  stepFrame(direction: -1 | 1, fps?: number | null) {
    if (!this.canSeek()) return false;
    const { event, target } = this.snapshot;
    const baseMs = target ?? event.positionMs;
    const nextMs = stepFramePosition(baseMs, direction, event.durationMs, fps);
    const wasPlaying = this.canPlay();
    this.explicitPause = true;
    this.clearSeek();
    const requestId = ++this.request;
    this.update({ ...this.snapshot, intent: false, target: nextMs, awaiting: requestId, scrubbing: false });
    this.interact();
    if (wasPlaying) this.send({ op: "pause" });
    this.send({ op: "seek", ms: nextMs, exact: true, requestId });
    this.seekTimeout = setTimeout(() => {
      if (this.snapshot.awaiting !== requestId) return;
      this.update({ ...this.snapshot, awaiting: undefined, target: undefined, scrubbing: false });
      this.interact();
    }, 8000);
    return true;
  }
  /** Sets player output volume (`0..1`) as fallback when system volume adjustment is unavailable. */
  setVolume(value: number) {
    if (this.snapshot.error || this.snapshot.legacy || !Number.isFinite(value)) return false;
    const clamped = Math.max(0, Math.min(1, value));
    this.send({ op: "volume", value: clamped });
    return true;
  }
  private clearSeek() {
    clearTimeout(this.previewTimer);
    clearTimeout(this.seekTimeout);
    this.previewTimer = undefined;
    this.before = undefined;
    this.lastPreview = -Infinity;
  }
  scrub(phase: "begin"|"change"|"end"|"cancel", fraction: number) {
    if (!this.canSeek() || !Number.isFinite(fraction)) return;
    if (this.before === undefined) {
      if (phase === "cancel" || phase === "change") return;
      this.before = this.snapshot.target ?? this.snapshot.event.positionMs;
      if (this.canPlay()) this.send({op:"pause"});
      clearTimeout(this.seekTimeout);
    }
    const exact = phase === "end" || phase === "cancel";
    const ms = phase === "cancel" ? this.before : Math.round(Math.max(0,Math.min(1,fraction)) * this.snapshot.event.durationMs);
    const requestId = exact ? ++this.request : undefined;
    this.update({...this.snapshot, target:ms, awaiting:requestId, scrubbing:!exact});
    this.interact();
    if (requestId !== undefined) {
      this.clearSeek();
      this.send({op:"seek",ms,exact:true,requestId});
      this.seekTimeout = setTimeout(() => {
        if (this.snapshot.awaiting !== requestId) return;
        // A slow remote seek should recover gracefully instead of tearing down playback.
        this.update({...this.snapshot, awaiting:undefined, target:undefined, scrubbing:false});
        if (this.canPlay()) this.send({op:"play"});
        this.interact();
      }, 8000);
    } else if (this.previewTimer === undefined) {
      this.previewTimer = setTimeout(() => {
        this.previewTimer = undefined;
        if (!this.scrubbing || this.snapshot.target === undefined) return;
        this.lastPreview = Date.now();
        this.send({op:"seek",ms:this.snapshot.target,exact:false,requestId:++this.request});
      }, Math.max(0, SCRUB_INTERVAL - (Date.now() - this.lastPreview)));
    }
  }
}
