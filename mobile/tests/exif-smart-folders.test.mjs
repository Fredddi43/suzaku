import assert from "node:assert/strict";
import test from "node:test";
import { ExifInfoCache } from "../src/ui/exifCache.ts";
import { smartFolder } from "../src/ui/refine.ts";
import {
  allSmartFolderPresets,
  parseDesktopSmartFolder,
  queryFromDesktopSaved,
  queryFromSaved,
} from "../src/ui/collections/presets.ts";
import { compileCollectionQuery } from "../src/ui/collections/query.ts";
import {
  buildGpsMapsUrl,
  formatGpsCoordinates,
  formatGpsCopyText,
  normalizeItem,
} from "../src/ui/protocol.ts";
import { compileSearch } from "../src/ui/search.ts";
import { createSearchPager } from "../src/ui/searchPager.ts";

const FOLDERS = [
  {
    id: "f-studio",
    numericId: 7,
    name: "Studio",
    parentId: null,
    parent: null,
    itemCount: 12,
    recursiveItemCount: 12,
    childCount: 0,
    modifiedAt: 0,
  },
];

const desktopExifPreset = (exif, overrides = {}) => ({
  id: "sf-exif-1",
  name: "Sony Portraits",
  min_rating: null,
  unseen_only: false,
  favourites_only: false,
  kinds: ["image"],
  orientation: null,
  color: null,
  extensions: [],
  tags: [],
  excluded_tags: [],
  tags_any: false,
  tag_untagged: false,
  oklab_bins: [],
  search_query: "",
  untagged_only: false,
  unsorted_only: false,
  extra: { exif },
  ...overrides,
});

test("smartFolder rejects every active EXIF camera rule so Search, Sidebar, and Quick Jump never broaden", () => {
  const exifPayloads = [
    { camera_text: "Sony" },
    { lens_text: "50mm" },
    { iso: { min: 800, max: null } },
    { iso: { min: null, max: 400 } },
    { aperture: { min: 1.4, max: 2.8 } },
    { focal_length_mm: { min: 35, max: 85 } },
    { exposure_secs: { min: null, max: 0.004 } },
    { has_gps: true },
    { has_gps: false },
    { gps_bbox: { min_lat: 35.0, min_lon: 139.0, max_lat: 36.0, max_lon: 140.0 } },
    // Combined with normal tags/rating: MUST still be rejected as a unit rather than dropping EXIF!
    { camera_text: "Canon", iso: { min: 100, max: 1600 } },
    // Malformed non-object EXIF payload: must fail closed.
    "Sony A7",
    123,
    ["Sony"],
  ];

  for (const exif of exifPayloads) {
    const raw = desktopExifPreset(exif, { tags: ["portrait"], min_rating: 4 });
    assert.equal(
      smartFolder(raw),
      undefined,
      `smartFolder must reject EXIF preset ${JSON.stringify(exif)}`,
    );
    const parsed = parseDesktopSmartFolder(raw, FOLDERS);
    assert.ok(parsed, "parseDesktopSmartFolder keeps the row visible as desktop-only");
    assert.equal(parsed.supported, false);
    assert.equal(parsed.unsupportedReason, "Open on desktop");
  }
});

test("queryFromSaved preserves GPS operators and compileCollectionQuery fails closed instead of broadening", () => {
  const plainItem = normalizeItem({
    id: "PLAIN_1",
    name: "studio",
    ext: "jpg",
    kind: "image",
    size: 100,
    width: 100,
    height: 100,
    star: 0,
    tags: [],
    folders: [],
    url: "",
    annotation: "",
    palettes: [],
  });
  assert.ok(plainItem);

  for (const query of ["has:gps", "-has:gps", "bbox:35,139,36,140", "tokyo has:gps"]) {
    const converted = queryFromSaved({
      id: "saved-gps",
      name: "Saved GPS",
      query,
      any: false,
    });
    assert.ok(
      converted.searchText && converted.searchText.includes(query.split(" ").pop()),
      `queryFromSaved must preserve GPS operator in searchText for ${query}, got ${converted.searchText}`,
    );
    const compiled = compileCollectionQuery(converted, FOLDERS);
    assert.equal(compiled.supported, false, `compileCollectionQuery must not broaden ${query}`);
    assert.equal(
      compiled.matches(plainItem),
      false,
      `compileCollectionQuery must not match non-GPS item locally for ${query}`,
    );
  }
});

test("smartFolder rejects unknown non-empty desktop extra keys consistently with queryFromDesktopSaved", () => {
  const unknown = desktopExifPreset(undefined, {
    extra: { future_desktop_rule: { min: 1 } },
  });
  assert.equal(smartFolder(unknown), undefined);
  assert.equal(
    queryFromDesktopSaved({ name: "Future", query: "", extra: unknown.extra }, FOLDERS),
    null,
  );
  const parsed = parseDesktopSmartFolder(unknown, FOLDERS);
  assert.equal(parsed.supported, false);
  assert.equal(parsed.unsupportedReason, "Open on desktop");
});

test("smartFolder accepts default/empty extra.exif without leaking exif into Saved.extra", () => {
  for (const emptyExif of [
    undefined,
    null,
    {},
    {
      camera_text: "",
      lens_text: "   ",
      iso: { min: null, max: null },
      aperture: { min: null, max: null },
      focal_length_mm: { min: null, max: null },
      exposure_secs: { min: null, max: null },
    },
  ]) {
    const raw = desktopExifPreset(emptyExif, {
      id: "sf-plain",
      name: "Plain Images",
      tags: ["studio"],
    });
    const saved = smartFolder(raw);
    assert.ok(saved, `empty exif ${JSON.stringify(emptyExif)} should remain supported`);
    assert.equal(saved.name, "Plain Images");
    assert.equal("exif" in (saved.extra ?? {}), false);
    const parsed = parseDesktopSmartFolder(raw, FOLDERS);
    assert.equal(parsed.supported, true);
  }
});

test("Search, Sidebar, Quick Jump, and offline smart folder lists never expose EXIF presets as runnable queries", () => {
  const mixedServerSmartFolders = [
    desktopExifPreset({ camera_text: "SONY ILCE-7M4" }, { id: "sf-sony", name: "Sony A7 IV" }),
    desktopExifPreset({ aperture: { min: null, max: 2.0 } }, { id: "sf-bokeh", name: "Fast Glass" }),
    {
      id: "sf-favs",
      name: "Starred Studio",
      min_rating: 4,
      favourites_only: true,
      kinds: ["image"],
      extra: { folders: [7] },
    },
  ];

  // SearchScreen desktopSmartFolders mapping (`{ raw, preset: smartFolder(raw) }`):
  const searchRows = mixedServerSmartFolders.map((raw) => ({ raw, preset: smartFolder(raw) }));
  assert.equal(searchRows[0].preset, undefined, "Sony EXIF preset renders Desktop only in Search");
  assert.equal(searchRows[1].preset, undefined, "Aperture EXIF preset renders Desktop only in Search");
  assert.equal(searchRows[2].preset?.name, "Starred Studio");

  // Sidebar fallback + Quick Jump (`flatMap((raw) => smartFolder(raw) ?? [])`):
  const jumpAndSidebarFallback = mixedServerSmartFolders.flatMap((raw) => smartFolder(raw) ?? []);
  assert.deepEqual(
    jumpAndSidebarFallback.map((entry) => entry.name),
    ["Starred Studio"],
  );

  // Unified preset catalog used by Sidebar, Home, and offline snapshots:
  const kv = { getString: () => undefined };
  const presets = allSmartFolderPresets("lib-1", mixedServerSmartFolders, kv, FOLDERS);
  const sony = presets.find((p) => p.id === "desktop:sf-sony");
  const bokeh = presets.find((p) => p.id === "desktop:sf-bokeh");
  const starred = presets.find((p) => p.id === "desktop:sf-favs");
  assert.equal(sony?.supported, false);
  assert.equal(sony?.unsupportedReason, "Open on desktop");
  assert.equal(bokeh?.supported, false);
  assert.equal(bokeh?.unsupportedReason, "Open on desktop");
  assert.equal(starred?.supported, true);
  assert.deepEqual(starred?.query.base, { kind: "folder", folderId: "f-studio", recursive: true });
});

test("normalizeItem parses daemon /api/item/info camera EXIF fields and drops invalid entries", () => {
  const withExif = normalizeItem({
    id: "ITEM1",
    name: "sunset",
    ext: "jpg",
    kind: "image",
    size: 4096,
    width: 6000,
    height: 4000,
    star: 5,
    tags: [],
    folders: [],
    url: "",
    annotation: "",
    palettes: [],
    exif: {
      make: "SONY",
      model: "ILCE-7M4",
      camera: "SONY ILCE-7M4",
      lensModel: "FE 50mm F1.4 GM",
      iso: 800,
      aperture: 2.8,
      apertureLabel: "f/2.8",
      focalLengthMm: 50,
      focalLength35mm: 50,
      focalLengthLabel: "50 mm",
      exposureSecs: 0.004,
      exposureLabel: "1/250 s",
      takenAt: "2026-06-15 14:23:10",
      gpsLatitude: 35.6762,
      gpsLongitude: 139.6503,
      gpsAltitudeM: 42.5,
    },
  });
  assert.ok(withExif);
  assert.deepEqual(withExif.exif, {
    make: "SONY",
    model: "ILCE-7M4",
    camera: "SONY ILCE-7M4",
    lensModel: "FE 50mm F1.4 GM",
    iso: 800,
    aperture: 2.8,
    apertureLabel: "f/2.8",
    focalLengthMm: 50,
    focalLength35mm: 50,
    focalLengthLabel: "50 mm",
    exposureSecs: 0.004,
    exposureLabel: "1/250 s",
    takenAt: "2026-06-15 14:23:10",
    gpsLatitude: 35.6762,
    gpsLongitude: 139.6503,
    gpsAltitudeM: 42.5,
  });

  // Equator / prime meridian with one zero coordinate is retained; Null Island (0, 0) and
  // out-of-range coordinates are rejected.
  const equator = normalizeItem({
    id: "ITEM_EQUATOR",
    name: "equator",
    ext: "jpg",
    kind: "image",
    size: 100,
    width: 100,
    height: 100,
    star: 0,
    tags: [],
    folders: [],
    url: "",
    annotation: "",
    palettes: [],
    exif: { gpsLatitude: 0, gpsLongitude: 15.5 },
  });
  assert.deepEqual(equator?.exif, { gpsLatitude: 0, gpsLongitude: 15.5 });

  for (const rawExif of [
    { gpsLatitude: 0, gpsLongitude: 0 },
    { gpsLatitude: 95, gpsLongitude: 139.65, gpsAltitudeM: 10 },
  ]) {
    const badGps = normalizeItem({
      id: "ITEM_BAD_GPS",
      name: "bad",
      ext: "jpg",
      kind: "image",
      size: 100,
      width: 100,
      height: 100,
      star: 0,
      tags: [],
      folders: [],
      url: "",
      annotation: "",
      palettes: [],
      exif: rawExif,
    });
    assert.equal(badGps?.exif, undefined, `must drop ${JSON.stringify(rawExif)}`);
  }

  assert.equal(formatGpsCoordinates(35.6762, 139.6503, 42.5), "35.6762° N, 139.6503° E · 43 m");
  assert.equal(formatGpsCoordinates(-34.6037, -58.3816, -430.5), "34.6037° S, 58.3816° W · -431 m");
  assert.equal(formatGpsCoordinates(35.6762, 139.6503, -0.2), "35.6762° N, 139.6503° E · 0 m");
  assert.equal(formatGpsCoordinates(-34.6037, -58.3816), "34.6037° S, 58.3816° W");
  assert.equal(formatGpsCopyText(35.6762, 139.6503), "35.676200, 139.650300");
  assert.equal(
    buildGpsMapsUrl(35.6762, 139.6503, "ios").primary,
    "https://maps.apple.com/?ll=35.676200,139.650300&q=35.676200,139.650300",
  );
  assert.equal(
    buildGpsMapsUrl(35.6762, 139.6503, "android").primary,
    "geo:35.676200,139.650300?q=35.676200,139.650300",
  );

  const withoutExif = normalizeItem({
    id: "ITEM2",
    name: "note",
    ext: "png",
    kind: "image",
    size: 100,
    width: 100,
    height: 100,
    star: 0,
    tags: [],
    folders: [],
    url: "",
    annotation: "",
    palettes: [],
    exif: { iso: -10, aperture: Number.NaN, camera: "   " },
  });
  assert.ok(withoutExif);
  assert.equal(withoutExif.exif, undefined);
});

test("smartFolder and queryFromDesktopSaved fail closed on pure-black custom_color and 0/false unknown extra rules", () => {
  const pureBlack = desktopExifPreset(undefined, {
    id: "sf-black",
    name: "Pure Black",
    extra: { custom_color: { r: 0, g: 0, b: 0, tolerance: 0 } },
  });
  assert.equal(
    smartFolder(pureBlack),
    undefined,
    "pure-black custom_color {r:0,g:0,b:0,tolerance:0} must never be dropped",
  );
  const parsedBlack = parseDesktopSmartFolder(pureBlack, FOLDERS);
  assert.equal(parsedBlack?.supported, false);
  assert.equal(parsedBlack?.unsupportedReason, "Open on desktop");

  for (const extra of [
    { future_bool_rule: false },
    { future_num_rule: 0 },
    { nested_zero: { min: 0 } },
    { nested_false: { enabled: false } },
  ]) {
    const raw = desktopExifPreset(undefined, { id: "sf-zero", name: "Zero/False", extra });
    assert.equal(
      smartFolder(raw),
      undefined,
      `smartFolder must reject non-empty 0/false extra ${JSON.stringify(extra)}`,
    );
    assert.equal(
      queryFromDesktopSaved({ name: "Zero/False", query: "", extra }, FOLDERS),
      null,
      `queryFromDesktopSaved must reject non-empty 0/false extra ${JSON.stringify(extra)}`,
    );
  }
});

test("ExifInfoCache clears cached and in-flight entries on invalidate and drops stale responses", async () => {
  const cache = new ExifInfoCache();
  const key = "http://desk.local\u0000ITEM_LOCKED";
  let resolveFirst;
  const firstFetch = new Promise((resolve) => {
    resolveFirst = resolve;
  });

  // Start an in-flight request before folder lock / server switch.
  const pending = cache.load(key, () => firstFetch);
  // Deduplicates concurrent call for same key.
  const pending2 = cache.load(key, () => Promise.resolve({ camera: "SHOULD NOT RUN" }));
  assert.equal(pending, pending2);

  // Lock folder / switch server / logout / refresh invalidates cache before first response lands.
  cache.invalidate();
  assert.equal(cache.has(key), false);

  // Stale response resolves after lock: must NOT repopulate cache and must return null.
  resolveFirst({ camera: "Leica M11 Secret", lensModel: "Summilux 35mm" });
  const staleResult = await pending;
  assert.equal(staleResult, null);
  assert.equal(cache.has(key), false);

  // A subsequent request after invalidation fetches fresh state cleanly.
  const fresh = await cache.load(key, async () => ({ camera: "SONY ILCE-7M4" }));
  assert.deepEqual(fresh, { camera: "SONY ILCE-7M4" });
  assert.equal(cache.has(key), true);

  // Another invalidate clears the cached entry immediately.
  cache.invalidate();
  assert.equal(cache.has(key), false);
});

test("compileSearch recognizes GPS operators as server-only, searchPager trusts daemon online and flags offline", async () => {
  const tokyoItem = normalizeItem({
    id: "GPS_TOKYO",
    name: "shibuya",
    ext: "jpg",
    kind: "image",
    size: 1024,
    width: 4000,
    height: 3000,
    star: 5,
    tags: ["travel"],
    folders: [],
    url: "",
    annotation: "",
    palettes: [],
  });
  assert.ok(tokyoItem);

  for (const expr of ["has:gps", "-has:gps", "bbox:35.0,139.0,36.0,140.0", "has:gps tag:travel"]) {
    const compiled = compileSearch(expr, []);
    assert.equal(compiled.serverOnly, true, `${expr} must be serverOnly`);
    assert.equal(compiled.keyword, "", `${expr} must not leak GPS operators into keyword`);
    assert.equal(compiled.options.matches?.(tokyoItem), true, `${expr} must keep daemon-matched row`);
  }

  // Invalid bbox stays plain text, not serverOnly.
  const badBbox = compileSearch("bbox:99,0,100,1", []);
  assert.equal(badBbox.serverOnly, false);
  assert.equal(badBbox.keyword, "bbox:99,0,100,1");

  // Online serverOnly pager returns daemon rows and ignores local rows.
  const onlinePager = createSearchPager();
  let localCalled = false;
  const compiled = compileSearch("has:gps", []);
  await new Promise((resolve) => {
    const unsub = onlinePager.subscribe(() => {
      if (!onlinePager.snapshot().loading) {
        unsub();
        resolve(undefined);
      }
    });
    onlinePager.start({
      options: compiled.options,
      serverOnly: true,
      immediate: () => [tokyoItem],
      local: async () => {
        localCalled = true;
        return [];
      },
      remote: async () => [tokyoItem],
      remotePaging: true,
    });
  });
  assert.equal(localCalled, false, "serverOnly query must not run local fallback");
  assert.equal(onlinePager.snapshot().needsDesktop, false);
  assert.deepEqual(onlinePager.snapshot().items.map((i) => i.id), ["GPS_TOKYO"]);

  // Offline serverOnly pager sets needsDesktop immediately with 0 items.
  const offlinePager = createSearchPager();
  offlinePager.start({
    options: compiled.options,
    serverOnly: true,
    immediate: () => [tokyoItem],
    local: async () => [tokyoItem],
    remote: undefined,
  });
  assert.equal(offlinePager.snapshot().loading, false);
  assert.equal(offlinePager.snapshot().needsDesktop, true);
  assert.deepEqual(offlinePager.snapshot().items, []);
});

test("smartFolder rejects desktop smart folders with GPS operators in search_query", () => {
  for (const search_query of ["has:gps", "-has:gps", "bbox:35,139,36,140", "tokyo has:gps"]) {
    const raw = desktopExifPreset(undefined, {
      id: "sf-gps-search",
      name: "Geotagged Trips",
      search_query,
      extra: {},
    });
    assert.equal(smartFolder(raw), undefined, `smartFolder must reject ${search_query}`);
    const parsed = parseDesktopSmartFolder(raw, FOLDERS);
    assert.ok(parsed);
    assert.equal(parsed.supported, false);
    assert.equal(parsed.unsupportedReason, "Open on desktop");
  }
});

test("queryFromSaved preserves GPS operators and compileCollectionQuery fails closed instead of broadening", () => {
  const plainItem = normalizeItem({
    id: "PLAIN_1",
    name: "studio",
    ext: "jpg",
    kind: "image",
    size: 100,
    width: 100,
    height: 100,
    star: 0,
    tags: [],
    folders: [],
    url: "",
    annotation: "",
    palettes: [],
  });
  assert.ok(plainItem);

  for (const query of ["has:gps", "-has:gps", "bbox:35,139,36,140", "tokyo has:gps"]) {
    const converted = queryFromSaved({
      id: "saved-gps",
      name: "Saved GPS",
      query,
      any: false,
    });
    assert.ok(
      converted.searchText && converted.searchText.includes(query.split(" ").pop()),
      `queryFromSaved must preserve GPS operator in searchText for ${query}, got ${converted.searchText}`,
    );
    const compiled = compileCollectionQuery(converted, FOLDERS);
    assert.equal(compiled.supported, false, `compileCollectionQuery must not broaden ${query}`);
    assert.equal(
      compiled.matches(plainItem),
      false,
      `compileCollectionQuery must not match non-GPS item locally for ${query}`,
    );
  }
});

test("exact_tag and -exact_tag operators route as serverOnly, preserve quotes in queryFromSaved, and fail closed", () => {
  const taggedItem = normalizeItem({
    id: "EXACT_1",
    name: "rim-shot",
    ext: "jpg",
    kind: "image",
    size: 256,
    width: 1000,
    height: 1000,
    star: 4,
    tags: ["rim light", "foo"],
    folders: [],
    url: "",
    annotation: "",
    palettes: [],
  });
  assert.ok(taggedItem);

  const quoted = compileSearch('exact_tag:"rim light" studio', []);
  assert.equal(quoted.serverOnly, true);
  assert.equal(quoted.keyword, "studio");
  assert.deepEqual(quoted.serverOnlyTerms, ['exact_tag:"rim light"']);

  const negated = compileSearch("-exact_tag:foo", []);
  assert.equal(negated.serverOnly, true);
  assert.equal(negated.keyword, "");
  assert.deepEqual(negated.serverOnlyTerms, ["-exact_tag:foo"]);

  // Empty value stays plain text, not serverOnly.
  const emptyExact = compileSearch("exact_tag:", []);
  assert.equal(emptyExact.serverOnly, false);

  // queryFromSaved preserves quotes verbatim and compileCollectionQuery fails closed.
  const convertedQuoted = queryFromSaved({
    id: "saved-exact-quoted",
    name: "Exact Rim Light",
    query: 'studio exact_tag:"rim light"',
    any: false,
  });
  assert.equal(convertedQuoted.searchText, 'studio exact_tag:"rim light"');
  const compiledQuoted = compileCollectionQuery(convertedQuoted, FOLDERS);
  assert.equal(compiledQuoted.supported, false);
  assert.equal(compiledQuoted.matches(taggedItem), false);

  const convertedNegated = queryFromSaved({
    id: "saved-exact-neg",
    name: "No Exact Foo",
    query: "-exact_tag:foo",
    any: false,
  });
  assert.equal(convertedNegated.searchText, "-exact_tag:foo");
  const compiledNegated = compileCollectionQuery(convertedNegated, FOLDERS);
  assert.equal(compiledNegated.supported, false);
  assert.equal(compiledNegated.matches(taggedItem), false);

  // Desktop SmartFolderPreset with exact_tags / exact_excluded_tags or exact_tag: in search_query
  // must be rejected by smartFolder() ("Open on desktop") rather than broadening.
  for (const extraFields of [
    { search_query: 'exact_tag:"rim light"' },
    { search_query: "-exact_tag:foo" },
    { exact_tags: ["Lighting"] },
    { exact_excluded_tags: ["Draft"] },
  ]) {
    const raw = desktopExifPreset(undefined, {
      id: "sf-exact-tag",
      name: "Exact Tag Preset",
      extra: {},
      ...extraFields,
    });
    assert.equal(smartFolder(raw), undefined);
    const parsed = parseDesktopSmartFolder(raw, FOLDERS);
    assert.ok(parsed);
    assert.equal(parsed.supported, false);
    assert.equal(parsed.unsupportedReason, "Open on desktop");
  }
});
