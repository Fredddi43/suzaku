import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import { PhoenixClient } from "../src/ui/api.ts";
import { fetchMissingPreviewItems } from "../src/ui/threads.ts";

const __dirname = path.dirname(fileURLToPath(import.meta.url));

function rawItem(id, overrides = {}) {
  return {
    id,
    name: `Item ${id}`,
    ext: "png",
    kind: "image",
    size: 1024,
    width: 800,
    height: 600,
    star: 0,
    tags: [],
    folders: [],
    palettes: [],
    annotation: "",
    url: "",
    favourite: false,
    seen: true,
    isDeleted: false,
    ...overrides,
  };
}

test("PhoenixClient.itemInfos batches deduplicated IDs in one POST /api/item/infos round-trip", async () => {
  const originalFetch = globalThis.fetch;
  const calls = [];
  globalThis.fetch = async (url, init) => {
    calls.push({ url: String(url), init });
    return {
      status: 200,
      ok: true,
      json: async () => ({
        status: "success",
        data: [rawItem("A"), rawItem("B")],
      }),
    };
  };

  try {
    const client = new PhoenixClient("http://127.0.0.1:41595", "secret-token");
    const items = await client.itemInfos(["A", "B", "A", "  ", "B"]);
    assert.equal(calls.length, 1);
    assert.equal(calls[0].url, "http://127.0.0.1:41595/api/item/infos");
    assert.equal(calls[0].init.method, "POST");
    assert.equal(calls[0].init.headers["Authorization"], "Bearer secret-token");
    assert.deepEqual(JSON.parse(calls[0].init.body), { ids: ["A", "B"] });
    assert.deepEqual(
      items.map((i) => i.id),
      ["A", "B"],
    );

    // Empty input sends zero requests
    assert.deepEqual(await client.itemInfos(["", "   "]), []);
    assert.equal(calls.length, 1);
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("PhoenixClient.itemInfos chunks requests above 64 IDs cleanly", async () => {
  const originalFetch = globalThis.fetch;
  const sentChunks = [];
  globalThis.fetch = async (url, init) => {
    const body = JSON.parse(init.body);
    sentChunks.push(body.ids);
    return {
      status: 200,
      ok: true,
      json: async () => ({
        status: "success",
        data: body.ids.map((id) => rawItem(id)),
      }),
    };
  };

  try {
    const client = new PhoenixClient("http://127.0.0.1:41595", "secret-token");
    const ids = Array.from({ length: 70 }, (_, i) => `ITEM_${i}`);
    const items = await client.itemInfos(ids);
    assert.equal(sentChunks.length, 2);
    assert.equal(sentChunks[0].length, 64);
    assert.equal(sentChunks[1].length, 6);
    assert.equal(items.length, 70);
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("PhoenixClient.itemInfos falls back to parallel single fetches on 404/405 and remembers older daemons", async () => {
  for (const fallbackStatus of [404, 405]) {
    const originalFetch = globalThis.fetch;
    const calls = [];
    let inflightSingle = 0;
    let peakInflightSingle = 0;
    const pendingResolvers = [];

    globalThis.fetch = async (url, init) => {
      const target = String(url);
      calls.push({ url: target, method: init.method });
      if (target.endsWith("/api/item/infos")) {
        return {
          status: fallbackStatus,
          ok: false,
          json: async () => ({ status: "error", error: "not found" }),
        };
      }
      inflightSingle += 1;
      peakInflightSingle = Math.max(peakInflightSingle, inflightSingle);
      const id = new URL(target).searchParams.get("id");
      // Defer resolution so all concurrent single fetches must be in flight simultaneously.
      await new Promise((resolve) => {
        pendingResolvers.push(resolve);
        if (pendingResolvers.length === 3) {
          for (const done of pendingResolvers.splice(0)) done();
        }
      });
      inflightSingle -= 1;
      if (id === "MISSING") {
        return {
          status: 404,
          ok: false,
          json: async () => ({ status: "error", error: "not found" }),
        };
      }
      return {
        status: 200,
        ok: true,
        json: async () => ({ status: "success", data: rawItem(id) }),
      };
    };

    try {
      const client = new PhoenixClient("http://127.0.0.1:41595", "secret-token");
      const first = await client.itemInfos(["A", "MISSING", "B"]);
      // 1 failed batch attempt + 3 concurrent single fetches
      assert.equal(peakInflightSingle, 3, `expected parallel fallback for HTTP ${fallbackStatus}`);
      assert.equal(calls.filter((c) => c.url.endsWith("/api/item/infos")).length, 1);
      assert.deepEqual(
        first.map((i) => i.id),
        ["A", "B"],
      );

      // Subsequent calls skip /api/item/infos once downgraded and go straight to parallel single fetches
      const callsBefore = calls.length;
      const second = await client.itemInfos(["C", "D", "E"]);
      assert.equal(calls.filter((c) => c.url.endsWith("/api/item/infos")).length, 1);
      assert.equal(calls.length - callsBefore, 3);
      assert.deepEqual(
        second.map((i) => i.id),
        ["C", "D", "E"],
      );
    } finally {
      globalThis.fetch = originalFetch;
    }
  }
});

test("fetchMissingPreviewItems skips local items, caps at limit, filters trashed/extra items, and wires AssistantScreen", async () => {
  const requested = [];
  const client = {
    async itemInfos(ids) {
      requested.push(ids);
      return [
        rawItem("B"),
        rawItem("C", { isDeleted: true, trashed: true }),
        rawItem("UNREQUESTED"),
      ].map((r) => ({ ...r, trashed: Boolean(r.trashed) }));
    },
  };

  const local = new Set(["A"]);
  const rows = await fetchMissingPreviewItems(
    ["A", "B", "C", "B", "D_OVER_LIMIT"],
    4,
    (id) => local.has(id),
    client,
  );
  assert.deepEqual(requested, [["B", "C"]]);
  assert.deepEqual([...rows.keys()], ["B"]);

  // All local -> zero network calls
  const localOnly = await fetchMissingPreviewItems(["A"], 8, (id) => local.has(id), client);
  assert.equal(localOnly.size, 0);
  assert.equal(requested.length, 1);

  // Client errors return empty map gracefully
  const failed = await fetchMissingPreviewItems(
    ["X", "Y"],
    8,
    () => false,
    {
      async itemInfos() {
        throw new Error("network down");
      },
    },
  );
  assert.equal(failed.size, 0);

  // AssistantScreen uses batched fetchMissingPreviewItems without a serial loop
  const assistantSrc = fs.readFileSync(
    path.resolve(__dirname, "../src/ui/screens/AssistantScreen.tsx"),
    "utf8",
  );
  assert.match(assistantSrc, /fetchMissingPreviewItems/);
  assert.doesNotMatch(assistantSrc, /for\s*\(\s*const\s+id\s+of\s+missing\s*\)/);
});
