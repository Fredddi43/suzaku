// Funscript parsing, heatmap and offset/invert maths. Pure TypeScript: nothing here touches the
// network or the native layer, and nothing is shared with the Rust crates.
//
// Offset convention (the same value suzakud stores as `offsetMs`): positive moves the device
// EARLIER relative to the video, i.e. the script time looked up for a video position `t` is
// `t + offsetMs`. Invert flips every position (`100 - pos`).

import { ft } from "./text.ts";

export interface ScriptAction {
  /** Milliseconds from the start of the script. */
  readonly at: number;
  /** 0..100. */
  readonly pos: number;
}

export interface Script {
  readonly actions: readonly ScriptAction[];
  /** `at` of the last action. */
  readonly durationMs: number;
}

export class FunscriptError extends Error {}

/** Parses a funscript (JSON text or an already parsed object). Sorts, clamps and drops bad rows. */
export function parseFunscript(input: unknown): Script {
  let data = input;
  if (typeof input === "string") {
    try { data = JSON.parse(input.replace(/^﻿/, "")); }
    catch { throw new FunscriptError(ft("plugin.funscript.not_json")); }
  }
  const raw = data && typeof data === "object" ? (data as { actions?: unknown }).actions : undefined;
  if (!Array.isArray(raw)) throw new FunscriptError(ft("plugin.funscript.no_actions"));
  const rows: ScriptAction[] = [];
  for (const entry of raw) {
    if (!entry || typeof entry !== "object") continue;
    const at = Number((entry as { at?: unknown }).at);
    const pos = Number((entry as { pos?: unknown }).pos);
    if (!Number.isFinite(at) || !Number.isFinite(pos) || at < 0) continue;
    rows.push({ at: Math.round(at), pos: Math.min(100, Math.max(0, Math.round(pos))) });
  }
  if (rows.length === 0) throw new FunscriptError(ft("plugin.funscript.no_usable_actions"));
  rows.sort((a, b) => a.at - b.at);
  // Two actions at the same time: the later one wins.
  const actions: ScriptAction[] = [];
  for (const row of rows) {
    if (actions.length > 0 && actions[actions.length - 1]!.at === row.at) actions[actions.length - 1] = row;
    else actions.push(row);
  }
  return { actions, durationMs: actions[actions.length - 1]!.at };
}

/** Index of the first action with `at >= timeMs` (== actions.length when there is none). */
export function firstActionAtOrAfter(actions: readonly ScriptAction[], timeMs: number): number {
  let lo = 0;
  let hi = actions.length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (actions[mid]!.at < timeMs) lo = mid + 1; else hi = mid;
  }
  return lo;
}

/** The interpolated position (0..100) at `timeMs`, or null before the first action. After the last it holds the last position. */
export function positionAt(actions: readonly ScriptAction[], timeMs: number): number | null {
  if (actions.length === 0 || timeMs < actions[0]!.at) return null;
  const next = firstActionAtOrAfter(actions, timeMs);
  if (next >= actions.length) return actions[actions.length - 1]!.pos;
  const b = actions[next]!;
  if (b.at === timeMs || next === 0) return b.pos;
  const a = actions[next - 1]!;
  return a.pos + ((b.pos - a.pos) * (timeMs - a.at)) / (b.at - a.at);
}

export interface Tuning {
  readonly offsetMs: number;
  readonly inverted: boolean;
}

export const NEUTRAL: Tuning = { offsetMs: 0, inverted: false };

/** The script time to look up for a video position. */
export const scriptTime = (videoMs: number, tuning: Tuning): number => videoMs + tuning.offsetMs;

/** Flips the positions. The offset is not baked in (it is applied when playing), so one hosted script serves every offset. */
export function withInvert(script: Script, inverted: boolean): Script {
  if (!inverted) return script;
  return { actions: script.actions.map(a => ({ at: a.at, pos: 100 - a.pos })), durationMs: script.durationMs };
}

/** Speed (position units per second) that draws as the hottest colour on the heatmap. */
export const HEAT_FULL_SPEED = 400;

/**
 * Average stroke speed per bucket over `durationMs` of VIDEO time, normalised to 0..1 against
 * {@link HEAT_FULL_SPEED}. `offsetMs` shifts the script like playback does. Buckets with no
 * motion are 0.
 */
export function heatmap(actions: readonly ScriptAction[], durationMs: number, buckets: number, offsetMs = 0): number[] {
  const out = new Array<number>(Math.max(0, Math.floor(buckets))).fill(0);
  if (out.length === 0 || !(durationMs > 0) || actions.length < 2) return out;
  const width = durationMs / out.length;
  for (let i = 1; i < actions.length; i++) {
    const a = actions[i - 1]!;
    const b = actions[i]!;
    const span = b.at - a.at;
    if (span <= 0) continue;
    const speed = (Math.abs(b.pos - a.pos) * 1000) / span;
    // The stroke covers video time [a.at - offset, b.at - offset].
    const from = a.at - offsetMs;
    const to = b.at - offsetMs;
    if (to <= 0 || from >= durationMs) continue;
    const first = Math.max(0, Math.floor(from / width));
    const last = Math.min(out.length - 1, Math.floor((to - 1e-9) / width));
    for (let k = first; k <= last; k++) {
      const lo = Math.max(from, k * width);
      const hi = Math.min(to, (k + 1) * width);
      if (hi > lo) out[k]! += (speed * (hi - lo)) / width;
    }
  }
  return out.map(v => Math.min(1, v / HEAT_FULL_SPEED));
}

/** SHA-256-free change key for caches: a cheap, stable fingerprint of the script content. */
export function fingerprint(script: Script): string {
  let h = 2166136261;
  for (const a of script.actions) {
    h = Math.imul(h ^ a.at, 16777619);
    h = Math.imul(h ^ a.pos, 16777619);
  }
  return `${script.actions.length}-${(h >>> 0).toString(16)}`;
}

/** Serialises a script back to funscript JSON (for hosting). */
export function toFunscriptJson(script: Script): string {
  return JSON.stringify({ version: "1.0", inverted: false, range: 100, actions: script.actions.map(a => ({ at: a.at, pos: a.pos })) });
}
