import assert from "node:assert/strict";
import test from "node:test";
import { ExifInfoCache } from "../src/ui/exifCache.ts";
import { smartFolder } from "../src/ui/refine.ts";
import {
  allSmartFolderPresets,
  parseDesktopSmartFolder,
  queryFromDesktopSaved,
} from "../src/ui/collections/presets.ts";
import {
  buildGpsMapsUrl,
  formatGpsCoordinates,
  formatGpsCopyText,
  normalizeItem,
} from "../src/ui/protocol.ts";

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

  // GPS-only item including zero coordinates (equator/prime meridian) is retained,
  // while out-of-range or partial GPS coordinates are dropped.
  const gpsZero = normalizeItem({
    id: "ITEM_GPS0",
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
    exif: { gpsLatitude: 0, gpsLongitude: 0 },
  });
  assert.deepEqual(gpsZero?.exif, { gpsLatitude: 0, gpsLongitude: 0 });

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
    exif: { gpsLatitude: 95, gpsLongitude: 139.65, gpsAltitudeM: 10 },
  });
  assert.equal(badGps?.exif, undefined);

  assert.equal(formatGpsCoordinates(35.6762, 139.6503, 42.5), "35.6762° N, 139.6503° E · 43 m");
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
