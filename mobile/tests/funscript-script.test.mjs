import assert from "node:assert/strict";
import test from "node:test";
import { FunscriptError, HEAT_FULL_SPEED, fingerprint, heatmap, parseFunscript, positionAt, firstActionAtOrAfter, withInvert, scriptTime, toFunscriptJson } from "../src/plugins/funscript/script.ts";
import { parsePickedFunscript, utf8FromBase64, utf8ToBase64 } from "../src/plugins/funscript/source.ts";

const script = actions => parseFunscript({ actions });

test("parsing sorts, clamps, rounds, drops bad rows and keeps the later of equal times", () => {
  const s = parseFunscript(JSON.stringify({ actions: [{ at: 1000, pos: 140 }, { at: 0, pos: -5 }, { at: 500.4, pos: 50.6 }, { at: 500, pos: 10 }, { at: "x", pos: 1 }, { at: -10, pos: 1 }, null] }));
  assert.deepEqual(s.actions, [{ at: 0, pos: 0 }, { at: 500, pos: 10 }, { at: 1000, pos: 100 }]);
  assert.equal(s.durationMs, 1000);
});

test("parsing accepts a BOM and rejects what is not a funscript", () => {
  assert.equal(parseFunscript("﻿" + JSON.stringify({ actions: [{ at: 1, pos: 1 }] })).actions.length, 1);
  assert.throws(() => parseFunscript("not json"), FunscriptError);
  assert.throws(() => parseFunscript({ nope: 1 }), /no funscript actions/);
  assert.throws(() => parseFunscript({ actions: [] }), /no usable actions/);
});

test("positionAt interpolates and holds the ends", () => {
  const a = script([{ at: 100, pos: 0 }, { at: 200, pos: 100 }, { at: 300, pos: 0 }]).actions;
  assert.equal(positionAt(a, 50), null);
  assert.equal(positionAt(a, 100), 0);
  assert.equal(positionAt(a, 150), 50);
  assert.equal(positionAt(a, 250), 50);
  assert.equal(positionAt(a, 999), 0);
  assert.equal(firstActionAtOrAfter(a, 200), 1);
  assert.equal(firstActionAtOrAfter(a, 201), 2);
  assert.equal(firstActionAtOrAfter(a, 301), 3);
});

test("offset convention: positive offset looks the script up later", () => {
  assert.equal(scriptTime(1000, { offsetMs: 120, inverted: false }), 1120);
  assert.equal(scriptTime(1000, { offsetMs: -120, inverted: false }), 880);
});

test("invert flips positions and leaves the original untouched", () => {
  const s = script([{ at: 0, pos: 10 }, { at: 100, pos: 90 }]);
  assert.deepEqual(withInvert(s, true).actions.map(a => a.pos), [90, 10]);
  assert.equal(withInvert(s, false), s);
  assert.deepEqual(s.actions.map(a => a.pos), [10, 90]);
});

test("heatmap: speed per bucket, normalised, empty stretches are cold", () => {
  // 0->100 in 250 ms is 400 units/s (full heat) for the first quarter; nothing after.
  const s = script([{ at: 0, pos: 0 }, { at: 250, pos: 100 }, { at: 1000, pos: 100 }]);
  const h = heatmap(s.actions, 1000, 4);
  assert.equal(h.length, 4);
  assert.ok(Math.abs(h[0] - 1) < 1e-9, `first bucket full: ${h[0]}`);
  assert.deepEqual(h.slice(1), [0, 0, 0]);
  const slow = heatmap(script([{ at: 0, pos: 0 }, { at: 1000, pos: 100 }]).actions, 1000, 2);
  assert.ok(Math.abs(slow[0] - 100 / HEAT_FULL_SPEED) < 1e-9 && Math.abs(slow[1] - 100 / HEAT_FULL_SPEED) < 1e-9);
});

test("heatmap shifts with the offset and survives odd input", () => {
  const s = script([{ at: 500, pos: 0 }, { at: 750, pos: 100 }]);
  const plain = heatmap(s.actions, 1000, 4);
  assert.deepEqual(plain.map(v => v > 0), [false, false, true, false]);
  const early = heatmap(s.actions, 1000, 4, 500); // device moves 500 ms earlier: video time 0..250
  assert.deepEqual(early.map(v => v > 0), [true, false, false, false]);
  assert.deepEqual(heatmap(s.actions, 0, 4), [0, 0, 0, 0]);
  assert.deepEqual(heatmap([], 1000, 3), [0, 0, 0]);
  assert.deepEqual(heatmap(s.actions, 1000, 0), []);
});

test("fingerprint changes with content and the JSON round-trips", () => {
  const a = script([{ at: 0, pos: 0 }, { at: 100, pos: 50 }]);
  const b = script([{ at: 0, pos: 0 }, { at: 100, pos: 51 }]);
  assert.notEqual(fingerprint(a), fingerprint(b));
  assert.equal(fingerprint(a), fingerprint(parseFunscript(toFunscriptJson(a))));
});

test("UTF-8 and base64 round-trip, including multibyte text", () => {
  for (const text of ["", "a", "ab", "abc", "ひらがな 青井 😀", JSON.stringify({ name: "é" })]) assert.equal(utf8FromBase64(utf8ToBase64(text)), text);
  assert.equal(utf8ToBase64("Man"), Buffer.from("Man").toString("base64"));
  assert.equal(utf8ToBase64("ひら😀"), Buffer.from("ひら😀").toString("base64"));
});

test("a picked file must be a funscript and is parsed", () => {
  const body = JSON.stringify({ version: "1.0", actions: [{ at: 0, pos: 0 }, { at: 400, pos: 100 }] });
  const picked = parsePickedFunscript({ filename: "x.funscript", base64Data: Buffer.from(body).toString("base64") });
  assert.equal(picked.script.durationMs, 400);
  assert.equal(picked.json.version, "1.0");
  assert.throws(() => parsePickedFunscript({ filename: "x.pdf", base64Data: "" }), /Pick a .funscript/);
  assert.throws(() => parsePickedFunscript({ filename: "x.funscript", base64Data: Buffer.from("[]").toString("base64") }), FunscriptError);
});
