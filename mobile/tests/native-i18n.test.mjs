// Native code cannot be compiled here, so these checks read its text tables as source.
import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import test from "node:test";
import { LANGUAGE_STORAGE_KEY, SUPPORTED_LOCALES } from "../src/i18n/core.ts";
import { setNativeLanguage, setNativeModuleForTests } from "../src/ui/nativeBridge.ts";

const read = path => readFileSync(new URL("../" + path, import.meta.url), "utf8");
const translated = SUPPORTED_LOCALES.filter(locale => locale !== "en");
const sorted = values => [...values].sort();
const IOS = "Modules/SuzakuNative/ios/";
const ANDROID = "Modules/SuzakuNative/android/src/main/";
const KOTLIN = ANDROID + "java/com/margelo/nitro/app/suzakunative/";
const RES = ANDROID + "res/";
const resFolder = { "zh-Hans": "values-b+zh+Hans", "zh-Hant": "values-b+zh+Hant", "pt-BR": "values-pt-rBR" };

/** `[locale, entries]` for each language of a Swift `tables` literal, keeping duplicate keys. */
function swiftTables(source) {
  const body = source.match(/static let tables: \[String: \[String: String\]\] = \[\n([\s\S]*?)\n {2}\]\n/)[1];
  return [...body.matchAll(/^ {4}"([\w-]+)": \[\n([\s\S]*?)^ {4}\],/gm)].map(([, locale, rows]) => [
    locale,
    rows.trimEnd().split("\n").map(row => {
      const pair = row.match(/^ {6}("(?:[^"\\]|\\.)*"): ("(?:[^"\\]|\\.)*"),$/);
      assert.ok(pair, `${locale}: unreadable row ${row}`);
      return [JSON.parse(pair[1]), JSON.parse(pair[2])];
    }),
  ]);
}
const named = text => sorted(text.match(/\{\w+\}/g) ?? []);

function checkSwift(source, usedIn, call) {
  const tables = swiftTables(source);
  assert.deepEqual(sorted(tables.map(([locale]) => locale)), sorted(translated));
  const keys = tables[0][1].map(([key]) => key);
  assert.equal(new Set(keys).size, keys.length, "a duplicate key in a Swift dictionary literal crashes at launch");
  for (const [locale, rows] of tables) {
    assert.deepEqual(rows.map(([key]) => key), keys, locale);
    for (const [key, value] of rows) {
      assert.ok(value.trim(), `${locale}: ${key}`);
      assert.deepEqual(named(value), named(key), `${locale}: ${key}`);
    }
  }
  const used = [...usedIn.matchAll(new RegExp(call + '\\.text\\(("(?:[^"\\\\]|\\\\.)*")', "g"))].map(([, text]) => JSON.parse(text));
  assert.ok(used.length > 5);
  for (const text of used) assert.ok(keys.includes(text), `${call} has no translation for "${text}"`);
  return { keys, used };
}

/** Commands the thumbnail menu sends to JavaScript; `More actions` and `Rate` have no own branch there. */
const COMMANDS = ["Select", "Favorite", "Unfavorite", "Rate", "More actions", "1 star", "2 stars", "3 stars", "4 stars",
  "5 stars", "Clear rating", "Add to folder", "Share", "Move to Trash"];

test("iOS native text has every language, key and placeholder", () => {
  const sources = readdirSync(new URL("../" + IOS, import.meta.url)).filter(name => name.endsWith(".swift")).map(name => read(IOS + name)).join("\n");
  const { keys, used } = checkSwift(read(IOS + "L10n.swift"), sources, "L10n");
  for (const command of COMMANDS) assert.ok(keys.includes(command), command);
  for (const key of keys) assert.ok(used.includes(key) || COMMANDS.includes(key), `unused: ${key}`);
});

test("the Share extension's text has every language, key and placeholder", () => {
  const source = read("ios/SuzakuShare/ShareController.swift");
  const { keys, used } = checkSwift(source, source, "ShareText");
  assert.deepEqual(sorted(new Set(used)), sorted(keys));
});

test("Android native text has every language, key and placeholder", () => {
  const strings = folder => {
    const xml = read(`${RES}${folder}/suzaku_strings.xml`);
    const rows = [...xml.matchAll(/<string name="(\w+)">([^<]*)<\/string>/g)].map(([, name, text]) => [name, text]);
    assert.equal(rows.length, xml.match(/<string /g).length, folder);
    assert.equal(new Set(rows.map(([name]) => name)).size, rows.length, folder);
    return rows;
  };
  const args = text => sorted(text.match(/%\d\$s/g) ?? []);
  const english = strings("values");
  const folders = readdirSync(new URL("../" + RES, import.meta.url)).filter(name => name.startsWith("values-"));
  assert.deepEqual(sorted(folders), sorted(translated.map(locale => resFolder[locale] ?? "values-" + locale)));
  for (const folder of ["values", ...folders]) {
    const rows = strings(folder);
    assert.deepEqual(rows.map(([name]) => name), english.map(([name]) => name), folder);
    rows.forEach(([name, text], index) => {
      assert.ok(text.trim(), `${folder}: ${name}`);
      assert.doesNotMatch(text, /(^|[^\\])['"]|^[@?]|%(?!\d\$s)|\{/, `${folder}: ${name} needs escaping`);
      assert.deepEqual(args(text), args(english[index][1]), `${folder}: ${name}`);
    });
  }
  const kotlin = readdirSync(new URL("../" + KOTLIN, import.meta.url)).map(name => read(KOTLIN + name)).join("\n");
  const used = new Set([...kotlin.matchAll(/R\.string\.(\w+)/g)].map(([, name]) => name));
  assert.deepEqual(sorted(used), sorted(english.map(([name]) => name)));
  // The shown English of a menu command is the name JavaScript receives.
  const table = Object.fromEntries(english);
  const commands = [...read(KOTLIN + "L10n.kt").matchAll(/"([^"]+)" -> R\.string\.(\w+)/g)];
  for (const [, command, name] of commands) assert.equal(table[name], command);
  assert.deepEqual(sorted(commands.map(([, command]) => command)), sorted([...COMMANDS, "Open"]));
});

test("media menu commands still reach JavaScript in English", () => {
  const swift = read(IOS + "HybridSuzakuNative.swift");
  assert.match(swift, /UIAction\(title:L10n\.text\(label\)[^\n]*action\(label\)/);
  assert.match(swift, /UIAccessibilityCustomAction\(name: L10n\.text\(name\)\) \{ _ in action\(name\)/);
  const kotlin = read(KOTLIN + "Interaction.kt");
  assert.match(kotlin, /L10n\.command\(host\.context, label\)\) \{ _, _ -> action\.callAndForget\(label\)/);
  for (const command of ["Select", "Add to folder", "Share", "Move to Trash", "Clear rating"]) {
    assert.ok(kotlin.includes(`pick("${command}")`), command);
  }
  const grid = read("src/ui/screens/Grid.tsx");
  for (const command of ["Select", "Favorite", "Unfavorite", "Move to Trash", "Add to folder", "Share", "1 star"]) {
    assert.ok(grid.includes(`name==="${command}"`), command);
  }
});

test("iOS permission prompts are translated and keep their English text", () => {
  const catalog = JSON.parse(read("ios/NitroUI/InfoPlist.xcstrings"));
  const plist = read("ios/NitroUI/Info.plist");
  const prompts = [...plist.matchAll(/<key>(NS\w+UsageDescription)<\/key>\s*<string>([^<]+)<\/string>/g)];
  assert.deepEqual(sorted(Object.keys(catalog.strings)), sorted(prompts.map(([, key]) => key)));
  for (const [, key, english] of prompts) {
    const { localizations } = catalog.strings[key];
    assert.deepEqual(sorted(Object.keys(localizations)), sorted(SUPPORTED_LOCALES), key);
    assert.equal(localizations.en.stringUnit.value, english);
    for (const locale of translated) assert.notEqual(localizations[locale].stringUnit.value, english, `${locale}: ${key}`);
  }
  const regions = read("ios/NitroUI.xcodeproj/project.pbxproj").match(/knownRegions = \(([^)]*)\)/)[1];
  for (const locale of SUPPORTED_LOCALES) assert.match(regions, new RegExp(`\\b${locale}\\b`));
});

test("native code is told the app language once per change, without touching secrets", () => {
  const key = read(IOS + "L10n.swift").match(/channelKey = "([^"]+)"/)[1];
  assert.equal(read(KOTLIN + "L10n.kt").match(/CHANNEL_KEY = "([^"]+)"/)[1], key);
  assert.notEqual(key, LANGUAGE_STORAGE_KEY);
  assert.match(read(IOS + "HybridSuzakuNative.swift"), /if key == L10n\.channelKey \{\s*L10n\.select\(value\)/);
  assert.match(read(KOTLIN + "HybridSuzakuNative.kt"), /if \(key == L10n\.CHANNEL_KEY\) \{\s*L10n\.select\(/);
  const supported = read(KOTLIN + "L10n.kt").match(/supported = setOf\(([^)]*)\)/)[1];
  assert.deepEqual(sorted(JSON.parse(`[${supported}]`)), sorted(SUPPORTED_LOCALES));
  const calls = [];
  setNativeModuleForTests({ setSecret: async (...args) => { calls.push(args); return true; } });
  try {
    setNativeLanguage("ja");
    setNativeLanguage("ja");
    setNativeLanguage("en");
    assert.deepEqual(calls, [[key, "ja"], [key, "en"]]);
  } finally { setNativeModuleForTests(undefined); }
});
