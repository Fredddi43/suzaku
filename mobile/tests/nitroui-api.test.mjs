// Unit tests for the NitroUI client's pure TypeScript layer: pairing links, request URLs,
// phoenixd response parsing, browse filter/sort logic and the demo catalogue. These modules
// have no NitroUI imports, so the exact code the app ships is what runs here.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

import { DEMO_FOLDERS, DEMO_ITEMS, DEMO_PLUGINS, compatLabel, hslToRgb } from "../src/ui/demo.ts";
import {
  DEFAULT_COLUMNS,
  FILTERS,
  SORTS,
  browseItems,
  chunkRows,
  clampColumns,
  compareItems,
  defaultSettings,
  isFavourite,
  matchesQuery,
  naturalCompare,
  nextSort,
  pairingSettings,
  withStar,
  withTag,
} from "../src/ui/logic.ts";
import {
  DEFAULT_SERVER_URL,
  FAVOURITE_TAG,
  ITEM_PAGE_SIZE,
  SuzakuApiError,
  authHeaders,
  buildApiUrl,
  classifyDeepLink,
  encodeQuery,
  formatBytes,
  formatCount,
  isPairingUri,
  isPluginSourceUri,
  itemListUrl,
  kindFromExt,
  normalizeFolders,
  normalizeHealth,
  normalizeItem,
  normalizeItems,
  normalizeLibraryInfo,
  normalizePlugins,
  normalizeServerUrl,
  parsePairingUri,
  parseQuery,
  thumbnailUrl,
  unwrapEnvelope,
} from "../src/ui/protocol.ts";

const item = (overrides = {}) => ({
  id: "i1",
  name: "Set 01",
  ext: "jpg",
  kind: "image",
  size: 1000,
  width: 100,
  height: 200,
  star: 0,
  tags: [],
  folders: ["f1"],
  url: "",
  annotation: "",
  palettes: [],
  modifiedAt: 1,
  ...overrides,
});

/* ---------------------------------------------------------------------------------------
 * Pairing links
 * ------------------------------------------------------------------------------------- */

test("parsePairingUri reads url + token", () => {
  assert.deepEqual(
    parsePairingUri("phoenix://pair?url=http%3A%2F%2Fdesktop.local%3A47120&token=s3cret"),
    { url: "http://desktop.local:47120", token: "s3cret" },
  );
  assert.deepEqual(parsePairingUri("phoenix://pair?url=https://phoenix.example.ts.net/&token=t"), {
    url: "https://phoenix.example.ts.net",
    token: "t",
  });
});

test("parsePairingUri reads host + port (+ scheme) and defaults to http", () => {
  assert.deepEqual(parsePairingUri("phoenix://pair?host=192.168.1.20&port=47120&token=abc"), {
    url: "http://192.168.1.20:47120",
    token: "abc",
  });
  assert.deepEqual(parsePairingUri("phoenix://pair?host=192.168.1.20"), { url: "http://192.168.1.20" });
  assert.deepEqual(parsePairingUri("phoenix://pair?host=box.local&port=443&scheme=https"), {
    url: "https://box.local:443",
  });
});

test("a tokenless pairing link carries no token key at all", () => {
  const ticket = parsePairingUri("phoenix://pair?url=http://desktop.local:47120");
  assert.deepEqual(ticket, { url: "http://desktop.local:47120" });
  assert.equal("token" in ticket, false);
  // An empty token behaves the same as a missing one.
  assert.equal("token" in parsePairingUri("phoenix://pair?url=http://desktop.local:47120&token="), false);
  assert.equal("token" in parsePairingUri("phoenix://pair?url=http://desktop.local:47120&token=%20%20"), false);
});

test("parsePairingUri is case-insensitive on scheme and host and tolerates a slash", () => {
  assert.deepEqual(parsePairingUri("  PHOENIX://PAIR/?url=http://a:1  "), { url: "http://a:1" });
  assert.deepEqual(parsePairingUri("phoenix://pair/?host=a&port=2#frag"), { url: "http://a:2" });
});

test("parsePairingUri rejects malformed and unsafe links", () => {
  const bad = [
    "",
    "http://desktop.local:47120",
    "phoenix://other?url=http://a",
    "phoenix://pair",
    "phoenix://pair?token=only",
    "phoenix://pair?url=javascript:alert(1)",
    "phoenix://pair?url=ftp://a",
    "phoenix://pair?url=file:///etc/passwd",
    "phoenix://pair?url=http://",
    "phoenix://pair?url=http://a:99999",
    "phoenix://pair?url=http://a:0",
    "phoenix://pair?host=a&port=abc",
    "phoenix://pair?host=a&scheme=gopher",
    "phoenix://pair?host=a b",
    "phoenix://pair?url=%E0%A4%A",
    "phoenix://pairing?url=http://a",
    "phoenix://pair.evil.com?url=http://a",
  ];
  for (const raw of bad) assert.equal(parsePairingUri(raw), null, raw);
});

test("parsePairingUri keeps only the first value of a repeated key", () => {
  assert.deepEqual(parsePairingUri("phoenix://pair?url=http://a:1&url=http://b:2&token=x&token=y"), {
    url: "http://a:1",
    token: "x",
  });
});

test("isPairingUri recognises only pairing links", () => {
  assert.equal(isPairingUri("phoenix://pair?url=http://a"), true);
  assert.equal(isPairingUri("PHOENIX://PAIR"), true);
  assert.equal(isPairingUri("phoenix://pair/"), true);
  assert.equal(isPairingUri("phoenix://library"), false);
  assert.equal(isPairingUri("https://pair"), false);
  assert.equal(isPairingUri("phoenix://pairing"), false);
  assert.equal(isPairingUri("suzaku://add-plugin-source?url=https%3A%2F%2Fa.example%2Ff.json"), false);
});

test("isPluginSourceUri and classifyDeepLink handle desktop plugin source links with a clear notice", () => {
  const sourceLink = "suzaku://add-plugin-source?url=https%3A%2F%2Ffredddi43.github.io%2Fphoenix%2Fplugins-source.json";
  assert.equal(isPluginSourceUri(sourceLink), true);
  assert.equal(isPluginSourceUri("SUZAKU://Add-Plugin-Source/"), true);
  assert.equal(isPluginSourceUri("suzaku://add-plugin-sources"), false);
  assert.equal(isPluginSourceUri("https://add-plugin-source?url=https://a.example"), false);

  assert.deepEqual(classifyDeepLink(sourceLink), {
    kind: "notice",
    key: "store.plugin_source_desktop_only",
  });
  assert.deepEqual(classifyDeepLink("suzaku://inbox"), { kind: "inbox" });
  assert.deepEqual(classifyDeepLink("suzaku://pair?url=http://studio:47120"), {
    kind: "pairing",
    ticket: { url: "http://studio:47120" },
  });
  assert.deepEqual(classifyDeepLink("suzaku://pair?url=javascript:alert(1)"), {
    kind: "notice",
    key: "store.pairing_link_malformed",
  });
  assert.deepEqual(classifyDeepLink("suzaku://unknown-action"), {
    kind: "notice",
    key: "store.unsupported_link",
  });
  assert.deepEqual(classifyDeepLink("https://example.com"), { kind: "ignore" });
});

test("parseQuery decodes, ignores empties and rejects bad escapes", () => {
  assert.deepEqual(parseQuery("a=1&b=two%20words&c=x+y&&d"), { a: "1", b: "two words", c: "x y", d: "" });
  assert.equal(parseQuery("a=%ZZ"), null);
});

test("pairingSettings ALWAYS overwrites the bearer token (tokenless link clears a stale one)", () => {
  const stored = { serverUrl: "http://old-host:47120", bearerToken: "STALE-SECRET", demoMode: false };
  // A tokenless link to a different host must not carry the stored token along.
  const tokenless = pairingSettings(stored, parsePairingUri("phoenix://pair?url=http://attacker.example:80"));
  assert.equal(tokenless.bearerToken, "");
  assert.equal(tokenless.serverUrl, "http://attacker.example:80");
  assert.equal(tokenless.demoMode, false);
  // A link with a token replaces it.
  const tokened = pairingSettings(stored, parsePairingUri("phoenix://pair?url=http://new:1&token=NEW"));
  assert.equal(tokened.bearerToken, "NEW");
  // Same host, tokenless: still cleared.
  assert.equal(pairingSettings(stored, { url: stored.serverUrl }).bearerToken, "");
  // The input is not mutated, and demo mode is left.
  assert.equal(stored.bearerToken, "STALE-SECRET");
  assert.equal(pairingSettings(defaultSettings(), { url: "http://x:1" }).demoMode, false);
});

test("the store applies pairing through pairingSettings and only after confirmation", () => {
  const source = readFileSync(new URL("../src/ui/store.tsx", import.meta.url), "utf8");
  assert.match(source, /pairingSettings\(settingsRef\.current, ticket\)/);
  assert.match(source, /await applyPairing\(ticket\)/);
  // A link only sets pendingPairing; settings change in confirmPairing alone.
  assert.match(source, /setPendingPairing\(ticket\)/);
  const appliers = source.match(/pairingSettings\(/g) ?? [];
  assert.equal(appliers.length, 1);
  // The token fed into requests never comes from the typed draft after pairing.
  assert.doesNotMatch(source, /bearerToken: ticket\.token/);
});

/* ---------------------------------------------------------------------------------------
 * Server URL and request URLs
 * ------------------------------------------------------------------------------------- */

test("normalizeServerUrl adds http, drops paths and trailing slashes, rejects junk", () => {
  assert.equal(normalizeServerUrl("desktop.local:47120"), "http://desktop.local:47120");
  assert.equal(normalizeServerUrl("  http://desktop.local:47120/  "), "http://desktop.local:47120");
  assert.equal(normalizeServerUrl("HTTPS://Box.Local/some/path?x=1"), "https://Box.Local");
  assert.equal(normalizeServerUrl("http://[::1]:8080"), "http://[::1]:8080");
  assert.equal(normalizeServerUrl("192.168.1.2"), "http://192.168.1.2");
  assert.equal(DEFAULT_SERVER_URL, "");
  for (const bad of ["", "   ", "ftp://x", "http://", "http://a:70000", "http://user@host", "ht!tp://x", "http://a b"]) {
    assert.equal(normalizeServerUrl(bad), null, bad);
  }
});

test("encodeQuery and buildApiUrl skip empty values and encode the rest", () => {
  assert.equal(encodeQuery({ a: 1, b: "x y", c: null, d: undefined, e: "", f: false }), "a=1&b=x%20y&f=false");
  assert.equal(buildApiUrl("http://h:1/", "/api/folder/list"), "http://h:1/api/folder/list");
  assert.equal(buildApiUrl("http://h:1", "health"), "http://h:1/health");
  assert.equal(buildApiUrl("http://h:1", "/api/item/info", { id: "A/B" }), "http://h:1/api/item/info?id=A%2FB");
});

test("itemListUrl and thumbnailUrl hit the Eagle routes phoenixd serves", () => {
  assert.equal(itemListUrl("http://h:1"), `http://h:1/api/item/list?limit=${ITEM_PAGE_SIZE}&offset=0`);
  assert.equal(
    itemListUrl("http://h:1", { limit: 50, offset: 100, keyword: " maid cat ", folderId: "FOLDER1" }),
    "http://h:1/api/item/list?limit=50&offset=100&keyword=maid%20cat&folders=FOLDER1",
  );
  assert.equal(thumbnailUrl("http://h:1", "EAGLE0001"), "http://h:1/api/item/thumbnail?id=EAGLE0001");
});

test("authHeaders attaches Authorization: Bearer only for a non-empty token", () => {
  assert.deepEqual(authHeaders(""), {});
  assert.deepEqual(authHeaders("   "), {});
  assert.deepEqual(authHeaders(" tok "), { Authorization: "Bearer tok" });
  assert.deepEqual(authHeaders("tok", { "Content-Type": "application/json" }), {
    "Content-Type": "application/json",
    Authorization: "Bearer tok",
  });
});

/* ---------------------------------------------------------------------------------------
 * Responses (shapes taken from crates/phoenixd/src/http.rs)
 * ------------------------------------------------------------------------------------- */

test("unwrapEnvelope returns data on success and throws the server's message on error", () => {
  assert.deepEqual(unwrapEnvelope({ status: "success", data: [1, 2] }), [1, 2]);
  assert.throws(() => unwrapEnvelope({ status: "error", error: "item 9 not found" }), (error) => {
    assert.ok(error instanceof SuzakuApiError);
    assert.match(error.message, /item 9 not found/);
    return true;
  });
  assert.throws(() => unwrapEnvelope("nope"), SuzakuApiError);
});

test("normalizeItem maps Eagle fields, clamps stars and derives the media kind", () => {
  const parsed = normalizeItem({
    id: "EAGLE0000001",
    name: "maid cat 01",
    ext: ".JPG",
    size: 12345,
    width: 3000,
    height: 4500,
    star: 9,
    tags: ["maid", 7, "cafe"],
    folders: ["FOLDERAAAA"],
    url: "https://example.com/src",
    annotation: "good",
    palettes: [{ color: [1, 2, 3], ratio: 0.5 }, { color: [9] }, "junk"],
    modificationTime: 1700000000000,
  });
  assert.equal(parsed.id, "EAGLE0000001");
  assert.equal(parsed.ext, "jpg");
  assert.equal(parsed.kind, "image");
  assert.equal(parsed.star, 5);
  assert.deepEqual(parsed.tags, ["maid", "cafe"]);
  assert.deepEqual(parsed.palettes, [{ color: [1, 2, 3], ratio: 0.5 }]);
  assert.equal(parsed.modifiedAt, 1700000000000);
  assert.equal(normalizeItem({ name: "no id" }), null);
  assert.equal(normalizeItem(null), null);
  assert.equal(normalizeItem({ id: 42, ext: "mp4" }).kind, "video");
  assert.equal(normalizeItem({ id: 42 }).id, "42");
});

test("normalizeItems / normalizeFolders skip malformed entries", () => {
  assert.equal(normalizeItems({}).length, 0);
  assert.equal(normalizeItems([{ id: "a" }, 3, { name: "x" }]).length, 1);
  const folders = normalizeFolders([
    { id: "F1", name: "Cosplay", parent: null, imageCount: 12, modificationTime: 5 },
    { id: "F2", name: "Sub", parent: "F1", imageCount: -3 },
    { name: "no id" },
  ]);
  assert.equal(folders.length, 2);
  assert.equal(folders[0].parent, null);
  assert.equal(folders[1].parent, "F1");
  assert.equal(folders[1].itemCount, 0);
});

test("normalizePlugins reads the raw snake_case list (no envelope)", () => {
  const plugins = normalizePlugins([
    {
      id: "p1",
      name: "Translate",
      version: "1.0",
      description: "d",
      dir: "/x",
      main_url: null,
      logo_path: null,
      kind: "Window",
      compat: "WebShim",
      native_equivalent: null,
    },
    { id: "p2", name: "Dupes", kind: "Window", compat: "NativeBuiltin", native_equivalent: "Duplicate finder" },
    { name: "no id" },
  ]);
  assert.equal(plugins.length, 2);
  assert.equal(plugins[0].compat, "WebShim");
  assert.equal(plugins[0].nativeEquivalent, null);
  assert.equal(plugins[1].nativeEquivalent, "Duplicate finder");
  assert.deepEqual(normalizePlugins({ status: "success" }), []);
});

test("normalizeLibraryInfo and normalizeHealth", () => {
  assert.deepEqual(
    normalizeLibraryInfo({ name: "Lib", totalItems: 1502652, folders: [{}, {}], tagGroups: [{}] }),
    { totalItems: 1502652, folderCount: 2, tagGroupCount: 0, name: "Lib" },
  );
  assert.deepEqual(normalizeLibraryInfo(null), { totalItems: 0, folderCount: 0, tagGroupCount: 0, name: "" });
  assert.deepEqual(normalizeHealth({ ok: true, service: "phoenixd", version: "0.1.0", epoch: 7 }), {
    ok: true,
    service: "phoenixd",
    version: "0.1.0",
    epoch: 7,
  });
  assert.equal(normalizeHealth({ ok: "yes" }).ok, false);
});

test("kindFromExt, formatBytes and formatCount", () => {
  assert.equal(kindFromExt("PNG"), "image");
  assert.equal(kindFromExt(".mov"), "video");
  assert.equal(kindFromExt("psd"), "image");
  assert.equal(kindFromExt("zip"), "other");
  assert.equal(formatBytes(0), "0 B");
  assert.equal(formatBytes(1536), "1.5 KB");
  assert.equal(formatBytes(5 * 1024 * 1024), "5.2 MB");
  assert.equal(formatBytes(-1), "0 B");
  assert.equal(formatCount(1502652), "1,502,652");
  assert.equal(formatCount(12), "12");
  assert.equal(formatCount(Number.NaN), "0");
});

/* ---------------------------------------------------------------------------------------
 * Filters, sort, columns
 * ------------------------------------------------------------------------------------- */

test("each filter chip selects the right items", () => {
  const items = [
    item({ id: "img", kind: "image", star: 3 }),
    item({ id: "vid", kind: "video", ext: "mp4", star: 5 }),
    item({ id: "top", kind: "image", star: 4 }),
    item({ id: "fav", kind: "image", tags: [FAVOURITE_TAG] }),
    item({ id: "oth", kind: "other", ext: "psd" }),
  ];
  const ids = (filter) => browseItems(items, { filter, sort: "name" }).map((i) => i.id);
  assert.deepEqual(ids("all").sort(), ["fav", "img", "oth", "top", "vid"]);
  assert.deepEqual(ids("images").sort(), ["fav", "img", "top"]);
  assert.deepEqual(ids("videos"), ["vid"]);
  assert.deepEqual(ids("topRated").sort(), ["top", "vid"]);
  assert.deepEqual(ids("favourites"), ["fav"]);
  assert.deepEqual(FILTERS.map((f) => f.id), ["all", "images", "videos", "rated4", "unseen", "untagged", "favourites"]);
});

test("sort modes order items and never mutate the input", () => {
  const items = [
    item({ id: "a", name: "Set 10", modifiedAt: 3, star: 1, size: 50 }),
    item({ id: "b", name: "Set 2", modifiedAt: 9, star: 5, size: 10 }),
    item({ id: "c", name: "set 1", modifiedAt: 5, star: 3, size: 90 }),
  ];
  const snapshot = items.map((i) => i.id);
  const order = (sort) => browseItems(items, { sort }).map((i) => i.id);
  assert.deepEqual(order("newest"), ["b", "c", "a"]);
  assert.deepEqual(order("name"), ["c", "b", "a"]);
  assert.deepEqual(order("rating"), ["b", "c", "a"]);
  assert.deepEqual(order("size"), ["c", "a", "b"]);
  assert.deepEqual(items.map((i) => i.id), snapshot);
  assert.equal(compareItems(items[0], items[0], "rating"), 0);
});

test("naturalCompare orders digits numerically and ignores case", () => {
  assert.ok(naturalCompare("set 2", "Set 10") < 0);
  assert.ok(naturalCompare("Set 10", "set 2") > 0);
  assert.equal(naturalCompare("abc", "ABC"), 0);
  assert.ok(naturalCompare("a", "a1") < 0);
});

test("search matches every word across name, source URL, notes and tags", () => {
  const sample = item({ name: "Maid Cat 07", tags: ["cafe", "maid"], annotation: "Great pose", ext: "png", url:"https://museum.test" });
  assert.equal(matchesQuery(sample, ""), true);
  assert.equal(matchesQuery(sample, "maid"), true);
  assert.equal(matchesQuery(sample, "CAT pose"), true);
  assert.equal(matchesQuery(sample, "cafe museum"), true);
  assert.equal(matchesQuery(sample, "maid dog"), false);
  const found = browseItems([sample, item({ id: "z", name: "Armour" })], { query: "armour" });
  assert.deepEqual(found.map((i) => i.id), ["z"]);
});

test("folder scope keeps only that folder's items", () => {
  const items = [item({ id: "a", folders: ["f1"] }), item({ id: "b", folders: ["f2"] }), item({ id: "c", folders: ["f1", "f2"] })];
  assert.deepEqual(browseItems(items, { folderId: "f1", sort: "name" }).map((i) => i.id).sort(), ["a", "c"]);
  assert.equal(browseItems(items, { folderId: "nope" }).length, 0);
});

test("columns clamp to 2..5 and fall back to default for junk", () => {
  assert.equal(DEFAULT_COLUMNS, 4);
  assert.equal(clampColumns(1), 2);
  assert.equal(clampColumns(9), 5);
  assert.equal(clampColumns(2.6), 3);
  assert.equal(clampColumns(Number.NaN), 4);
});

test("nextSort cycles through every mode and returns to the start", () => {
  let sort = "newest";
  const seen = [];
  for (let i = 0; i < SORTS.length; i += 1) {
    seen.push(sort);
    sort = nextSort(sort);
  }
  assert.deepEqual(seen, SORTS.map((s) => s.id));
  assert.equal(sort, "newest");
});

test("chunkRows builds rows of N with a short last row", () => {
  assert.deepEqual(chunkRows([1, 2, 3, 4, 5, 6, 7], 3), [[1, 2, 3], [4, 5, 6], [7]]);
  assert.deepEqual(chunkRows([], 3), []);
  assert.deepEqual(chunkRows([1, 2], 0), [[1], [2]]);
});

/* ---------------------------------------------------------------------------------------
 * Optimistic edits
 * ------------------------------------------------------------------------------------- */

test("edits return new items and leave the original untouched", () => {
  const base = item({ star: 2, tags: ["a"], annotation: "x" });
  assert.equal(withStar(base, 9).star, 5);
  assert.equal(withStar(base, -3).star, 0);
  assert.equal(base.star, 2);
  assert.equal(isFavourite(base), false);
  assert.equal(isFavourite({ ...base, favourite: true }), true);
  assert.deepEqual(withTag(base, " b ").tags, ["a", "b"]);
  assert.equal(withTag(base, "A"), base, "duplicate tag (case-insensitive) changes nothing");
  assert.equal(withTag(base, "   "), base);
  assert.deepEqual(base.tags, ["a"]);
});

/* ---------------------------------------------------------------------------------------
 * Demo catalogue
 * ------------------------------------------------------------------------------------- */

test("demo catalogue is internally consistent", () => {
  assert.equal(DEMO_ITEMS.length, 36);
  assert.equal(new Set(DEMO_ITEMS.map((i) => i.id)).size, DEMO_ITEMS.length, "unique item ids");
  assert.equal(new Set(DEMO_FOLDERS.map((f) => f.id)).size, DEMO_FOLDERS.length, "unique folder ids");
  const folderIds = new Set(DEMO_FOLDERS.map((f) => f.id));
  for (const folder of DEMO_FOLDERS) {
    if (folder.parent !== null) assert.ok(folderIds.has(folder.parent), `parent of ${folder.id}`);
    const inside = DEMO_ITEMS.filter((i) => i.folders.includes(folder.id)).length;
    assert.equal(folder.itemCount, inside, `${folder.id} count`);
  }
  for (const entry of DEMO_ITEMS) {
    assert.ok(entry.folders.length > 0 && entry.folders.every((id) => folderIds.has(id)), entry.id);
    assert.ok(entry.star >= 0 && entry.star <= 5, `${entry.id} star`);
    assert.ok(entry.width > 0 && entry.height > 0 && entry.size > 0, `${entry.id} geometry`);
    assert.equal(entry.kind, kindFromExt(entry.ext));
    assert.equal(entry.palettes.length, 3);
    const total = entry.palettes.reduce((sum, swatch) => sum + swatch.ratio, 0);
    assert.ok(Math.abs(total - 1) < 0.01, `${entry.id} palette ratios sum to 1 (${total})`);
    for (const swatch of entry.palettes) {
      assert.ok(swatch.color.every((c) => Number.isInteger(c) && c >= 0 && c <= 255), `${entry.id} colour range`);
    }
  }
});

test("every filter chip and sort mode has demo content to show", () => {
  for (const { id } of FILTERS) assert.ok(browseItems(DEMO_ITEMS, { filter: id }).length > 0, id);
  assert.ok(DEMO_ITEMS.some((i) => i.kind === "video"));
  assert.ok(DEMO_FOLDERS.some((f) => f.parent !== null), "has a nested folder");
  const first = browseItems(DEMO_ITEMS, { sort: "name" })[0];
  assert.ok(first);
});

test("demo is deterministic across loads", async () => {
  const again = await import(`../src/ui/demo.ts?again=${Date.now()}`);
  assert.deepEqual(again.DEMO_ITEMS, DEMO_ITEMS);
});

test("demo omits legacy plugins", () => {
  assert.deepEqual(DEMO_PLUGINS, []);
  assert.equal(compatLabel("Mystery"), "Mystery");
});

test("hslToRgb produces valid channels", () => {
  assert.deepEqual(hslToRgb(0, 1, 0.5), [255, 0, 0]);
  assert.deepEqual(hslToRgb(120, 1, 0.5), [0, 255, 0]);
  assert.deepEqual(hslToRgb(-120, 1, 0.5), [0, 0, 255]);
  assert.deepEqual(hslToRgb(200, 0, 0.5), [128, 128, 128]);
});

test("network failures read as a cause, not an NSError dump", async () => {
  const { describeNetworkFailure } = await import("../src/ui/api.ts");
  assert.equal(
    describeNetworkFailure('Error Domain=NSURLErrorDomain Code=-1022 "The resource could not be loaded because the App Transport Security policy requires the use of a secure connection."'),
    "Could not reach the server: iOS blocked the plain HTTP connection",
  );
  assert.match(describeNetworkFailure("Error Domain=NSURLErrorDomain Code=-1004 \"Could not connect\""), /LAN access on/);
  assert.equal(describeNetworkFailure("Error Domain=NSURLErrorDomain Code=-9999"), "Could not reach the server (network error -9999)");
  assert.equal(describeNetworkFailure("offline"), "Could not reach the server (offline)");
  // Android's Cronet reports the same causes by name.
  assert.match(describeNetworkFailure("net::ERR_CONNECTION_REFUSED"), /LAN access on/);
  assert.equal(describeNetworkFailure("net::ERR_INTERNET_DISCONNECTED"), "Could not reach the server: this phone is offline");
  assert.equal(describeNetworkFailure("net::ERR_NAME_NOT_RESOLVED"), "Could not reach the server: that host name was not found");
});

test("ATS allows plain HTTP to any user-entered address (Tailscale 100.x IPs, custom hosts)", () => {
  const plist = readFileSync(new URL("../ios/NitroUI/Info.plist", import.meta.url), "utf8");
  const ats = plist.slice(plist.indexOf("<key>NSAppTransportSecurity</key>"));
  // The ATS dict runs until the next top-level key (one tab of indent).
  const end = ats.indexOf("\n\t<key>", 1);
  const dict = end === -1 ? ats : ats.slice(0, end);
  assert.match(dict, /<key>NSAllowsArbitraryLoads<\/key>\s*<true\/>/);
  // Any of these keys makes iOS ignore NSAllowsArbitraryLoads.
  assert.doesNotMatch(dict, /NSAllowsLocalNetworking|NSAllowsArbitraryLoadsInWebContent|NSAllowsArbitraryLoadsForMedia/);
});
