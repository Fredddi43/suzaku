import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  addSmartExtensionRule,
  addSmartTagRule,
  compileCollectionQuery,
  countActiveQueryFilters,
  createCollectionQuery,
  allSmartFolderPresets,
  duplicateSmartPreset,
  editSmartPresetDraft,
  flattenSmartDraftQuery,
  normalizeCollectionQuery,
  parseDesktopSmartFolder,
  removeSmartRule,
  setSmartColorRule,
  setSmartFolderRule,
  setSmartTagMatchRule,
  smartPresetOpenIntent,
  smartRuleChips,
} from "../src/ui/collections/index.ts";

const readSrc = (rel) => readFileSync(new URL(`../src/ui/${rel}`, import.meta.url), "utf8");

const FOLDERS = [
  { id: "f-cos", numericId: 7, name: "Cosplay", parentId: null, recursiveItemCount: 3 },
  { id: "f-cos-2025", numericId: 8, name: "2025", parentId: "f-cos", recursiveItemCount: 1 },
];
const folderName = (id) => FOLDERS.find((f) => f.id === id)?.name;

// One query that holds every rule a Smart Folder can carry (except `base` scope tokens, which a
// folder-scoped `search` base adds below).
const EVERY_RULE = normalizeCollectionQuery({
  base: { kind: "search", query: "is:unsorted", folderId: "f-cos", recursive: true },
  searchText: "night shoot",
  searchFields: ["name", "tags"],
  tagFilter: { include: ["Lumine", "Studio"], exclude: ["Draft"], required: ["Final"], rule: "or" },
  colorFamily: "blue",
  extensions: ["jpg", "png"],
  kinds: ["image", "video"],
  rating: { mode: "exact", stars: 2 },
  shape: "portrait",
  unseenOnly: true,
  favoritesOnly: true,
  dateFromMs: Date.UTC(2026, 0, 2, 12),
  dateToMs: Date.UTC(2026, 5, 30, 12),
  sort: { key: "rating", direction: "desc" },
});

test("smartRuleChips lists a removable chip for every rule kind", () => {
  const chips = smartRuleChips(EVERY_RULE, folderName);
  const kinds = new Set(chips.map((c) => c.kind));
  for (const kind of [
    "folder", "scope", "text", "fields", "tag", "tagMatch", "color", "extension",
    "kind", "rating", "shape", "unseen", "favorites", "dateFrom", "dateTo",
  ]) {
    assert.ok(kinds.has(kind), `missing chip kind ${kind}`);
  }
  const labels = chips.map((c) => c.label);
  assert.ok(labels.includes("In Cosplay"));
  assert.ok(labels.includes("Unsorted"));
  assert.ok(labels.includes('"night shoot"'));
  assert.ok(labels.includes("+Lumine"));
  assert.ok(labels.includes("−Draft"));
  assert.ok(labels.includes("+Final (required)"));
  assert.ok(labels.includes("Any tag"));
  assert.ok(labels.includes("Blue"));
  assert.ok(labels.includes(".jpg"));
  assert.ok(labels.includes("2 ★"), "a rating outside the editor presets still shows");
  assert.equal(new Set(chips.map((c) => c.id)).size, chips.length, "chip ids are unique");
  // Every query key other than base and sort is represented by at least one chip.
  const keyToKinds = {
    searchText: ["text"], searchFields: ["fields"], tagFilter: ["tag", "tagMatch"], colorFamily: ["color"],
    extensions: ["extension"], kinds: ["kind"], rating: ["rating"], shape: ["shape"], unseenOnly: ["unseen"],
    favoritesOnly: ["favorites"], dateFromMs: ["dateFrom"], dateToMs: ["dateTo"],
  };
  for (const key of Object.keys(EVERY_RULE)) {
    if (key === "base" || key === "sort") continue;
    assert.ok(keyToKinds[key], `no chip mapping for query key ${key}`);
    assert.ok(keyToKinds[key].some((k) => kinds.has(k)), `no chip for query key ${key}`);
  }
  assert.deepEqual(smartRuleChips(createCollectionQuery({ kind: "all" })), []);
  // The editor keeps typed text raw; blank text is no rule and padded text shows trimmed.
  const typed = { ...createCollectionQuery({ kind: "all" }), searchText: "   " };
  assert.deepEqual(smartRuleChips(typed), []);
  assert.deepEqual(smartRuleChips({ ...typed, searchText: "night " }).map((c) => c.label), ['"night"']);
});

test("removing a chip clears exactly that rule", () => {
  const chips = smartRuleChips(EVERY_RULE, folderName);
  const byId = (id) => removeSmartRule(EVERY_RULE, id);

  const noFolder = byId("folder");
  assert.deepEqual(noFolder.base, { kind: "unsorted" }, "folder removal keeps the Unsorted scope");
  const noScope = byId("scope:is:unsorted");
  assert.deepEqual(noScope.base, { kind: "folder", folderId: "f-cos", recursive: true }, "scope removal keeps the folder");
  assert.equal(byId("text").searchText, undefined);
  assert.equal(byId("text").searchFields, undefined, "text removal drops its field scope too");
  assert.equal(byId("fields").searchFields, undefined);
  assert.equal(byId("fields").searchText, "night shoot");
  assert.deepEqual(byId("tag:+:Lumine").tagFilter.include, ["Studio"]);
  assert.deepEqual(byId("tag:-:Draft").tagFilter.exclude, []);
  assert.equal(byId("tag:=:Final").tagFilter.required, undefined);
  assert.equal(byId("tagMatch").tagFilter.rule, "and");
  assert.equal(byId("color").colorFamily, undefined);
  assert.deepEqual(byId("ext:jpg").extensions, ["png"]);
  assert.deepEqual(byId("kind:video").kinds, ["image"]);
  assert.equal(byId("rating").rating, undefined);
  assert.equal(byId("shape").shape, undefined);
  assert.equal(byId("unseen").unseenOnly, undefined);
  assert.equal(byId("favorites").favoritesOnly, undefined);
  assert.equal(byId("dateFrom").dateFromMs, undefined);
  assert.equal(byId("dateTo").dateToMs, undefined);

  // Each removal changes only its own chip: every other chip survives.
  for (const chip of chips) {
    const after = new Set(smartRuleChips(removeSmartRule(EVERY_RULE, chip.id), folderName).map((c) => c.id));
    assert.ok(!after.has(chip.id), `${chip.id} still present after removal`);
    for (const other of chips) {
      if (other.id === chip.id || (chip.id === "text" && other.id === "fields")) continue;
      assert.ok(after.has(other.id), `removing ${chip.id} also removed ${other.id}`);
    }
  }

  // Removing every chip in turn leaves an unfiltered All Items query with the sort intact.
  let q = EVERY_RULE;
  for (let guard = 0; guard < 40; guard += 1) {
    const [next] = smartRuleChips(q, folderName);
    if (!next) break;
    q = removeSmartRule(q, next.id);
  }
  assert.deepEqual(q.base, { kind: "all" });
  assert.equal(countActiveQueryFilters(q), 0);
  assert.equal(q.searchText, undefined);
  assert.deepEqual(q.sort, { key: "rating", direction: "desc" });
});

test("inline setters edit tag, color, folder and extension rules", () => {
  let q = createCollectionQuery({ kind: "unsorted" });
  q = addSmartTagRule(q, "Lumine", "include");
  q = addSmartTagRule(q, "Draft", "exclude");
  q = addSmartTagRule(q, "lumine", "exclude");
  assert.deepEqual(q.tagFilter.include, [], "a tag moves between include and exclude");
  assert.deepEqual(q.tagFilter.exclude, ["Draft", "lumine"]);
  q = addSmartTagRule(q, "Studio", "include");
  q = setSmartTagMatchRule(q, "or");
  assert.equal(q.tagFilter.rule, "or");
  q = setSmartColorRule(q, "pink");
  assert.equal(q.colorFamily, "pink");
  q = addSmartExtensionRule(q, ".JPG, png");
  assert.deepEqual(q.extensions, ["jpg", "png"]);
  q = setSmartFolderRule(q, { folderId: "f-cos", recursive: false });
  assert.deepEqual(q.base, { kind: "search", query: "is:unsorted", folderId: "f-cos", recursive: false });
  q = setSmartFolderRule(q, null);
  assert.deepEqual(q.base, { kind: "unsorted" });
  q = setSmartColorRule(q, null);
  assert.equal(q.colorFamily, undefined);

  const fav = setSmartFolderRule(createCollectionQuery({ kind: "favorites" }), { folderId: "f-cos", recursive: true });
  assert.deepEqual(fav.base, { kind: "folder", folderId: "f-cos", recursive: true });
  assert.equal(fav.favoritesOnly, true, "Favorites scope becomes the Favorites only rule inside a folder");
});

test("duplicating a desktop preset saves a local copy, opens it in the editor and shows a toast", () => {
  const desktop = parseDesktopSmartFolder({
    id: "sf-9",
    name: "Blue Lumine",
    tags: ["Lumine"],
    excluded_tags: ["Draft"],
    color: "blue",
    extensions: ["png"],
  });
  assert.equal(desktop.supported, true);
  const { copy, draft, toast } = duplicateSmartPreset(desktop, [desktop], 1234);
  assert.equal(copy.id, "local:1234");
  assert.equal(copy.origin, "local");
  assert.equal(copy.name, "Blue Lumine Copy");
  assert.deepEqual(draft, { id: copy.id, name: copy.name, query: copy.query }, "the editor edits the saved copy, not a new preset");
  assert.equal(toast, 'Saved "Blue Lumine Copy" on this device');
  const labels = smartRuleChips(draft.query).map((c) => c.label);
  for (const label of ["+lumine", "−draft", "Blue", ".png"]) assert.ok(labels.includes(label), `copied ${label} rule is editable`);

  const screen = readSrc("screens/SmartFoldersScreen.tsx");
  const body = screen.slice(screen.indexOf("const duplicatePreset"), screen.indexOf("const deleteLocal"));
  assert.match(body, /duplicateSmartPreset\(preset, store\.smartPresets\)/);
  assert.match(body, /store\.savePreset\(copy\)/);
  assert.match(body, /setEditing\(draft\)/);
  assert.match(body, /copied\.show\(toast\)/);
  assert.match(screen, /\{copied\.toast\}/);
  assert.match(screen, /smartRuleChips\(query, folderLabel, presetLabel\)/);
  assert.match(screen, /removeSmartRule\(q, rule\.id\)/);
});

test("opening a preset keeps every non-text rule, with or without a host navigator", () => {
  const preset = {
    id: "local:42",
    name: "Cosplay blues",
    origin: "local",
    supported: true,
    query: normalizeCollectionQuery({
      base: { kind: "folder", folderId: "f-cos", recursive: true },
      searchText: "night",
      tagFilter: { include: ["Lumine"], exclude: ["Draft"], rule: "and" },
      colorFamily: "blue",
      extensions: ["png"],
      rating: { mode: "min", stars: 4 },
      sort: { key: "created", direction: "desc" },
    }),
  };
  const intent = smartPresetOpenIntent(preset);
  assert.equal(intent.kind, "openCollection");
  assert.equal(intent.title, "Cosplay blues");
  assert.deepEqual(intent.query.base, { kind: "smart", presetId: "local:42" });

  const compiled = compileCollectionQuery(intent.query, FOLDERS, [preset]);
  assert.equal(compiled.supported, true);
  assert.equal(compiled.folderId, "f-cos");
  assert.ok(compiled.folderScope.has("f-cos-2025"), "recursive folder scope includes subfolders");
  assert.deepEqual(compiled.resolved.tagFilter, preset.query.tagFilter);
  assert.equal(compiled.resolved.colorFamily, "blue");
  assert.deepEqual(compiled.resolved.extensions, ["png"]);
  assert.deepEqual(compiled.resolved.rating, { mode: "min", stars: 4 });
  assert.equal(compiled.resolved.searchText, "night");

  // The standalone screen (no onNavigate) uses the same intent through workspace navigation
  // instead of copying only the search text into Search.
  const screen = readSrc("screens/SmartFoldersScreen.tsx");
  const open = screen.slice(screen.indexOf("const openPreset"), screen.indexOf("const startCreate"));
  assert.match(open, /const intent = smartPresetOpenIntent\(preset\)/);
  assert.match(open, /if \(onNavigate\) onNavigate\(intent\);\s*else prefs\.openDestination\(intent\);/);
  assert.doesNotMatch(open, /setSearchQuery|openWorkspaceSearch/);
  // openDestination swaps the root workspace view and only pops to the root screen: no stack reset.
  const ctx = readSrc("chrome/ChromeContext.tsx");
  const dest = ctx.slice(ctx.indexOf("const openDestination"), ctx.indexOf("const openWorkspaceFolder"));
  assert.match(dest, /popToRootIfNeeded\(\)/);
  assert.doesNotMatch(dest, /\.reset\(/);
});

test("a draft started from a smart collection shows the preset's own rules as chips", () => {
  const preset = {
    id: "local:7",
    name: "Lumine in Cosplay",
    origin: "local",
    supported: true,
    query: normalizeCollectionQuery({
      base: { kind: "folder", folderId: "f-cos", recursive: true },
      tagFilter: { include: ["Lumine"], exclude: [], rule: "and" },
      colorFamily: "blue",
      sort: { key: "created", direction: "desc" },
    }),
  };
  const draft = normalizeCollectionQuery({
    base: { kind: "smart", presetId: "local:7" },
    shape: "portrait",
    sort: { key: "rating", direction: "desc" },
  });
  const flat = flattenSmartDraftQuery(draft, [preset]);
  assert.deepEqual(flat.base, { kind: "folder", folderId: "f-cos", recursive: true });
  const labels = smartRuleChips(flat, folderName).map((c) => c.label);
  for (const label of ["In Cosplay", "+Lumine", "Blue", "Portrait"]) assert.ok(labels.includes(label), `missing ${label}`);
  assert.deepEqual(flat.sort, { key: "rating", direction: "desc" });
  // Changing the folder keeps the preset's other rules.
  const moved = setSmartFolderRule(flat, { folderId: "f-cos-2025", recursive: true });
  assert.deepEqual(moved.tagFilter, flat.tagFilter);
  assert.equal(moved.colorFamily, "blue");
  // An unknown preset keeps the reference (never widened to All Items) behind a "Based on" chip.
  const orphan = flattenSmartDraftQuery(draft, []);
  assert.deepEqual(orphan.base, { kind: "smart", presetId: "local:7" });
  assert.equal(orphan.shape, "portrait");
  assert.equal(flattenSmartDraftQuery(preset.query, [preset]), preset.query, "non-smart drafts pass through");

  const screen = readSrc("screens/SmartFoldersScreen.tsx");
  assert.match(screen, /flattenSmartDraftQuery\(initialDraftQuery, store\.smartPresets\)/);
});

// The JSON `SmartFolderPreset::to_json` writes on the desktop: every `extra` field is present,
// set to its default when unused.
const DESKTOP_EXTRA_DEFAULTS = {
  scope: { name: true, folder_name: false, folder_description: false, extension: false, tags: true, url: true, notes: true },
  added: null,
  modified: null,
  size_bytes: { min: null, max: null },
  width: { min: null, max: null },
  height: { min: null, max: null },
  duration_ms: { min: null, max: null },
  ratio: null,
  rating_set: 0,
  custom_color: null,
  folders: [],
  has_url: null,
  url_text: "",
  has_note: null,
  note_text: "",
};
const desktopJson = (extra, rest = {}) => ({
  id: "sf-folder",
  name: "Blue Lumine in Cosplay",
  min_rating: null,
  unseen_only: false,
  favourites_only: false,
  kinds: [],
  orientation: null,
  color: "blue",
  extensions: [],
  tags: ["Lumine"],
  excluded_tags: [],
  tags_any: false,
  tag_untagged: false,
  oklab_bins: [],
  search_query: "",
  untagged_only: false,
  unsorted_only: false,
  extra: { ...DESKTOP_EXTRA_DEFAULTS, ...extra },
  ...rest,
});

test("a desktop preset's folder rule becomes a folder base, so a copy keeps it", () => {
  const defaults = parseDesktopSmartFolder(desktopJson({}), FOLDERS);
  assert.equal(defaults.supported, true, "default extra fields are not rules");
  assert.deepEqual(defaults.query.base, { kind: "all" });

  const preset = parseDesktopSmartFolder(desktopJson({ folders: [7] }), FOLDERS);
  assert.equal(preset.supported, true);
  assert.deepEqual(preset.query.base, { kind: "folder", folderId: "f-cos", recursive: true });
  assert.deepEqual(preset.query.tagFilter, { include: ["lumine"], exclude: [], rule: "and" });
  assert.equal(preset.query.colorFamily, "blue");
  const { copy } = duplicateSmartPreset(preset, [preset], 1);
  assert.deepEqual(copy.query.base, preset.query.base, "Save copy stores the folder rule");
  assert.ok(smartRuleChips(copy.query, folderName).some((c) => c.label === "In Cosplay"));

  // Folders not loaded yet, an unknown folder, or several folders can't be a folder base.
  for (const [folders, ids] of [[[], [7]], [FOLDERS, [99]], [FOLDERS, [7, 8]]]) {
    const p = parseDesktopSmartFolder(desktopJson({ folders: ids }), folders);
    assert.equal(p.supported, false, `folders ${JSON.stringify(ids)} must not widen`);
    assert.equal(p.unsupportedReason, "Open on desktop");
  }
  // allSmartFolderPresets threads the folder list through.
  const kv = { getString: () => undefined };
  const all = allSmartFolderPresets("lib", [desktopJson({ folders: [7] })], kv, FOLDERS);
  assert.deepEqual(all.find((p) => p.id === "desktop:sf-folder").query.base, preset.query.base);
});

test("a desktop preset with a rule mobile can't express is Open on desktop, not a wider copy", () => {
  for (const extra of [
    { size_bytes: { min: 1e6, max: null } },
    { duration_ms: { min: null, max: 5000 } },
    { width: { min: 1000, max: null } },
    { ratio: { min: 2, max: null } },
    { has_note: true },
    { has_url: false },
    { url_text: "x" },
    { note_text: "y" },
    { modified: { preset: "Custom", from_ms: 1, to_ms: 2 } },
    { added: { preset: "Last7Days", from_ms: 1, to_ms: 2 } },
    { rating_set: 0b001010 },
    { size_bytes_min: 1e6 },
  ]) {
    const p = parseDesktopSmartFolder(desktopJson(extra), FOLDERS);
    assert.equal(p.supported, false, `${JSON.stringify(extra)} must be Open on desktop`);
  }
  // The reviewer's probe: a folder plus size, note and URL rules.
  const probe = parseDesktopSmartFolder(
    { id: "p", name: "Probe", tags: ["A"], color: "blue", extra: { folders: [7], size_bytes: { min: 1e6 }, has_note: true, url_text: "x", scope: { name: true } } },
    FOLDERS,
  );
  assert.equal(probe.supported, false);
});

test("desktop scope, custom added dates and single-star rating sets map onto the query", () => {
  const p = parseDesktopSmartFolder(
    desktopJson(
      {
        scope: { name: true, folder_name: true, folder_description: false, extension: false, tags: false, url: false, notes: false },
        added: { preset: "Custom", from_ms: 1000, to_ms: 5000 },
        rating_set: 1 << 3,
      },
      { search_query: "night" },
    ),
    FOLDERS,
  );
  assert.equal(p.supported, true);
  assert.equal(p.query.searchText, "night");
  assert.deepEqual(p.query.searchFields, ["folderName", "name"]);
  assert.equal(p.query.dateFromMs, 1000);
  assert.equal(p.query.dateToMs, 4999, "the desktop's exclusive upper bound becomes inclusive");
  assert.deepEqual(p.query.rating, { mode: "exact", stars: 3 });
  const min = parseDesktopSmartFolder(desktopJson({ rating_set: 0b111000 }), FOLDERS);
  assert.deepEqual(min.query.rating, { mode: "min", stars: 3 });
});

const LOCAL_TARGET = {
  id: "local:7",
  name: "Lumine in Cosplay",
  origin: "local",
  supported: true,
  query: normalizeCollectionQuery({
    base: { kind: "folder", folderId: "f-cos", recursive: true },
    tagFilter: { include: ["Lumine"], exclude: [], rule: "and" },
    colorFamily: "blue",
    sort: { key: "created", direction: "desc" },
  }),
};
const SMART_BASED = {
  id: "local:8",
  name: "Portrait Lumine",
  origin: "local",
  supported: true,
  query: normalizeCollectionQuery({
    base: { kind: "smart", presetId: "local:7" },
    shape: "portrait",
    sort: { key: "created", direction: "desc" },
  }),
};

test("Edit and Duplicate of a local preset with a smart base show the referenced preset's rules", () => {
  const presets = [LOCAL_TARGET, SMART_BASED];
  const draft = editSmartPresetDraft(SMART_BASED, presets);
  assert.equal(draft.id, "local:8");
  assert.equal(draft.name, "Portrait Lumine");
  assert.deepEqual(draft.query.base, { kind: "folder", folderId: "f-cos", recursive: true });
  const labels = smartRuleChips(draft.query, folderName).map((c) => c.label);
  for (const label of ["In Cosplay", "+Lumine", "Blue", "Portrait"]) assert.ok(labels.includes(label), `edit shows ${label}`);

  const { copy, draft: dupDraft } = duplicateSmartPreset(SMART_BASED, presets, 5);
  assert.deepEqual(copy.query, draft.query, "the saved copy holds the flattened rules");
  assert.deepEqual(dupDraft.query, copy.query);

  // A chain of references resolves; a cycle stays a reference.
  const chained = { ...SMART_BASED, id: "local:9", query: normalizeCollectionQuery({ base: { kind: "smart", presetId: "local:8" }, unseenOnly: true, sort: SMART_BASED.query.sort }) };
  const flat = flattenSmartDraftQuery(chained.query, [...presets, chained]);
  assert.equal(flat.base.kind, "folder");
  assert.equal(flat.shape, "portrait");
  assert.equal(flat.unseenOnly, true);
  const loop = { ...SMART_BASED, id: "local:10", query: normalizeCollectionQuery({ base: { kind: "smart", presetId: "local:10" }, sort: SMART_BASED.query.sort }) };
  assert.equal(flattenSmartDraftQuery(loop.query, [loop]), loop.query);

  // Opening the preset resolves the same chain, so the collection matches what the editor shows.
  const opened = compileCollectionQuery(smartPresetOpenIntent(SMART_BASED).query, FOLDERS, presets);
  assert.equal(opened.supported, true);
  assert.equal(opened.folderId, "f-cos");
  assert.equal(opened.resolved.colorFamily, "blue");
  assert.equal(opened.resolved.shape, "portrait");
  assert.equal(compileCollectionQuery(loop.query, FOLDERS, [loop]).supported, false, "a cycle never opens as All Items");

  const screen = readSrc("screens/SmartFoldersScreen.tsx");
  assert.match(screen, /setEditing\(editSmartPresetDraft\(preset, store\.smartPresets\)\)/);
  assert.match(screen, /smartRuleChips\(query, folderLabel, presetLabel\)/);
});

test("an unresolved smart base stays a 'Based on' chip and the folder control keeps it", () => {
  const unsupported = { id: "desktop:x", name: "Huge files", origin: "desktop", supported: false, unsupportedReason: "Open on desktop", query: createCollectionQuery({ kind: "all" }) };
  const local = { ...SMART_BASED, query: normalizeCollectionQuery({ ...SMART_BASED.query, base: { kind: "smart", presetId: "desktop:x" } }) };
  const presets = [unsupported, local];
  const name = (id) => presets.find((p) => p.id === id)?.name;

  for (const query of [editSmartPresetDraft(local, presets).query, duplicateSmartPreset(local, presets, 1).copy.query]) {
    assert.deepEqual(query.base, { kind: "smart", presetId: "desktop:x" }, "never widened to All Items");
    const chips = smartRuleChips(query, folderName, name);
    assert.equal(chips[0].label, "Based on Huge files");
    assert.ok(chips.some((c) => c.label === "Portrait"));
    // The folder control can't replace the reference.
    assert.equal(setSmartFolderRule(query, { folderId: "f-cos", recursive: true }), query);
    assert.equal(setSmartFolderRule(query, null), query);
    // Removing the chip lifts it deliberately.
    assert.deepEqual(removeSmartRule(query, "based").base, { kind: "all" });
  }
  const missing = smartRuleChips(normalizeCollectionQuery({ base: { kind: "smart", presetId: "gone" }, sort: SMART_BASED.query.sort }));
  assert.deepEqual(missing.map((c) => c.label), ["Based on a missing Smart Folder"]);
});

test("conflicting merged rules show one 'No matches' chip, not 1970 dates", () => {
  const draft = normalizeCollectionQuery({ base: { kind: "smart", presetId: "local:7" }, colorFamily: "red", sort: SMART_BASED.query.sort });
  const flat = flattenSmartDraftQuery(draft, [LOCAL_TARGET]);
  const chips = smartRuleChips(flat, folderName);
  assert.ok(chips.some((c) => c.id === "conflict" && c.label === "No matches (conflicting rules)"));
  assert.ok(!chips.some((c) => c.kind === "dateFrom" || c.kind === "dateTo"));
  const cleared = removeSmartRule(flat, "conflict");
  assert.equal(cleared.dateFromMs, undefined);
  assert.equal(cleared.dateToMs, undefined);
});

test("including a required tag keeps it required under Match any", () => {
  const q = normalizeCollectionQuery({
    base: { kind: "all" },
    tagFilter: { include: ["A", "B"], exclude: [], required: ["Final"], rule: "or" },
    sort: SMART_BASED.query.sort,
  });
  assert.deepEqual(addSmartTagRule(q, "final", "include").tagFilter, q.tagFilter);
  const excluded = addSmartTagRule(q, "Final", "exclude").tagFilter;
  assert.equal(excluded.required, undefined);
  assert.deepEqual(excluded.exclude, ["Final"]);
});
