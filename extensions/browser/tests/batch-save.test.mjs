import assert from "node:assert/strict";
import test from "node:test";

import {
  applyBatchSelectionAction,
  filterBatchItems,
  getBatchSelectionCounts,
  getUploadableBatchItems,
  runBatchSavePipeline,
} from "../lib/batch-save.js";
import { SuzakuApiError, SuzakuClient } from "../lib/client.js";
import {
  SUPPORTED_I18N_LANGS,
  getRawMessagesForLanguage,
  t,
} from "../lib/i18n.js";

function delay(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function jsonResponse(body, status = 200) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

// ---------- Finding 1: Bounded-concurrency media fetching & pipelined chunked uploads ----------

test("runBatchSavePipeline parallelizes browser fetches with bounded concurrency and overlaps chunk uploads", async () => {
  const items = Array.from({ length: 18 }, (_, i) => ({
    url: i === 5 ? "https://cdn.example.com/clip.mp4" : `https://cdn.example.com/img-${i}.png`,
    kind: i === 5 ? "video" : "image",
    name: `item-${i}`,
  }));

  let activeFetches = 0;
  let peakFetches = 0;
  let completedFetches = 0;
  let activeUploads = 0;
  let peakUploads = 0;
  let uploadsStartedBeforeAllFetched = false;
  const fetchedUrls = [];
  const uploadedChunkSizes = [];

  const outcome = await runBatchSavePipeline({
    items,
    pageUrl: "https://example.com/gallery",
    tags: ["gallery"],
    folderId: "fld-1",
    useBrowserDownload: true,
    fetchConcurrency: 4,
    uploadConcurrency: 2,
    maxChunkItems: 4,
    fetchMedia: async (url) => {
      fetchedUrls.push(url);
      activeFetches += 1;
      peakFetches = Math.max(peakFetches, activeFetches);
      await delay(10);
      activeFetches -= 1;
      completedFetches += 1;
      return `data:image/png;base64,${Buffer.from(url).toString("base64")}`;
    },
    uploadChunk: async (chunk) => {
      if (completedFetches < items.length - 1) {
        uploadsStartedBeforeAllFetched = true;
      }
      uploadedChunkSizes.push(chunk.length);
      activeUploads += 1;
      peakUploads = Math.max(peakUploads, activeUploads);
      await delay(20);
      activeUploads -= 1;
      return {
        total: chunk.length,
        succeeded: chunk.length,
        failed: 0,
        results: chunk.map((it, index) => ({
          index,
          status: "success",
          data: { id: `saved-${it.name}` },
        })),
      };
    },
  });

  assert.equal(outcome.total, 18);
  assert.equal(outcome.succeeded, 18);
  assert.equal(outcome.failed, 0);
  assert.equal(peakFetches, 4, `expected peak fetch concurrency 4, got ${peakFetches}`);
  assert.ok(peakUploads >= 2 && peakUploads <= 2, `expected bounded upload concurrency 2, got ${peakUploads}`);
  assert.equal(uploadsStartedBeforeAllFetched, true, "chunk uploads should overlap with media fetching");
  assert.equal(fetchedUrls.includes("https://cdn.example.com/clip.mp4"), false, "videos must bypass browser base64 fetch");
  assert.ok(uploadedChunkSizes.every((size) => size <= 4));

  for (let i = 0; i < items.length; i += 1) {
    assert.equal(outcome.results[i].index, i);
    assert.equal(outcome.results[i].status, "success");
    assert.equal(outcome.results[i].data.id, `saved-item-${i}`);
  }
});

test("runBatchSavePipeline enforces memory byte budget per chunk and accounts for partial failures accurately", async () => {
  const largePayload = "A".repeat(4000);
  const items = Array.from({ length: 10 }, (_, i) => ({
    url: `https://cdn.example.com/photo-${i}.jpg`,
    kind: "image",
    name: `photo-${i}`,
  }));

  const chunkSizes = [];
  const progressSnapshots = [];

  const client = new SuzakuClient({
    serverUrl: "http://127.0.0.1:47120",
    token: "valid-token",
    fetchImpl: async (_url, init) => {
      const body = JSON.parse(init.body);
      chunkSizes.push(body.items.length);
      // Simulate chunk failure when photo-7 is present, and per-item failure for photo-3
      if (body.items.some((it) => it.name === "photo-7")) {
        return jsonResponse({ status: "error", error: "Payload too large" }, 413);
      }
      return jsonResponse({
        status: "success",
        data: body.items.map((it, idx) =>
          it.name === "photo-3"
            ? { index: idx, status: "error", error: "Unsupported format" }
            : { index: idx, status: "success", data: { id: `id-${it.name}` } },
        ),
      });
    },
  });

  const outcome = await runBatchSavePipeline({
    items,
    pageUrl: "https://example.com/set",
    tags: ["ref"],
    folderId: "fld-2",
    useBrowserDownload: true,
    fetchConcurrency: 3,
    uploadConcurrency: 2,
    maxChunkItems: 5,
    maxChunkBytes: 5000, // Forces each ~4 KiB item into its own bounded chunk
    client,
    fetchMedia: async (url, { index }) => {
      await delay((index % 3) * 5);
      if (index === 1) {
        throw new Error("CORS blocked");
      }
      if (index === 4) {
        // Fallback to direct daemon URL fetch when browser fetch returns null
        return null;
      }
      return `data:image/jpeg;base64,${largePayload}`;
    },
    onProgress: (snap) => progressSnapshots.push(snap),
  });

  // Because maxChunkBytes=5000 and each base64 payload is >4000 bytes, chunks stay memory-bounded
  assert.ok(chunkSizes.every((size) => size <= 2), `expected small memory-bounded chunks, got ${chunkSizes}`);

  // Failures: index 1 (fetchMedia error), index 3 (per-item daemon error), index 7 (HTTP 413 chunk error)
  assert.equal(outcome.total, 10);
  assert.equal(outcome.failed, 3);
  assert.equal(outcome.succeeded, 7);

  assert.equal(outcome.results[1].status, "error");
  assert.match(outcome.results[1].error, /CORS blocked/);
  assert.equal(outcome.results[3].status, "error");
  assert.match(outcome.results[3].error, /Unsupported format/);
  assert.equal(outcome.results[7].status, "error");
  assert.match(outcome.results[7].error, /Payload too large/);

  for (const okIdx of [0, 2, 4, 5, 6, 8, 9]) {
    assert.equal(outcome.results[okIdx].index, okIdx);
    assert.equal(outcome.results[okIdx].status, "success");
    assert.equal(outcome.results[okIdx].data.id, `id-photo-${okIdx}`);
  }

  assert.ok(progressSnapshots.length > 0);
  const last = progressSnapshots[progressSnapshots.length - 1];
  assert.equal(last.uploaded, 10);
  assert.equal(last.succeeded, 7);
  assert.equal(last.failed, 3);
});

test("runBatchSavePipeline aborts cleanly on fatal 401 and external AbortSignal", async () => {
  const items = Array.from({ length: 16 }, (_, i) => ({
    url: `https://cdn.example.com/a-${i}.png`,
    kind: "image",
  }));

  let fetchCount = 0;
  const client401 = new SuzakuClient({
    serverUrl: "http://127.0.0.1:47120",
    token: "expired",
    fetchImpl: async () => jsonResponse({ status: "error", error: "Unauthorized" }, 401),
  });

  await assert.rejects(
    () =>
      runBatchSavePipeline({
        items,
        useBrowserDownload: true,
        fetchConcurrency: 2,
        uploadConcurrency: 2,
        maxChunkItems: 2,
        client: client401,
        fetchMedia: async () => {
          fetchCount += 1;
          await delay(5);
          return "data:image/png;base64,iVBORw0KGgo=";
        },
      }),
    (err) => err instanceof SuzakuApiError && err.status === 401,
  );
  assert.ok(fetchCount < items.length, `expected early abort before fetching all items (${fetchCount})`);

  const controller = new AbortController();
  controller.abort();
  await assert.rejects(
    () =>
      runBatchSavePipeline({
        items,
        useBrowserDownload: true,
        signal: controller.signal,
        fetchMedia: async () => {
          throw new Error("must not fetch when already aborted");
        },
        uploadChunk: async () => {
          throw new Error("must not upload when already aborted");
        },
      }),
    (err) => err instanceof SuzakuApiError && err.code === "ABORTED",
  );

  // L4: Mid-batch cancel preserves partial succeeded/failed counts on ABORTED error.
  const midController = new AbortController();
  await assert.rejects(
    () =>
      runBatchSavePipeline({
        items: items.slice(0, 4),
        useBrowserDownload: true,
        fetchConcurrency: 1,
        uploadConcurrency: 1,
        maxChunkItems: 1,
        signal: midController.signal,
        fetchMedia: async (_url, { index }) => {
          if (index === 1) {
            midController.abort();
          }
          return "data:image/png;base64,iVBORw0KGgo=";
        },
        uploadChunk: async (chunkItems) => ({
          results: chunkItems.map((_, i) => ({ index: i, status: "success", data: { id: "saved" } })),
        }),
      }),
    (err) =>
      err instanceof SuzakuApiError &&
      err.code === "ABORTED" &&
      err.partialOutcome?.succeeded === 1 &&
      err.partialOutcome?.total === 4 &&
      err.params?.succeeded === 1,
  );
});

// ---------- Finding 2: Filtered Batch Save selection & i18n completeness ----------

test("Batch Save never uploads hidden filtered-out items and None clears hidden selections", () => {
  const scanned = [
    { url: "https://example.com/big-1.jpg", kind: "image", width: 1200, height: 800, selected: true },
    { url: "https://example.com/small-1.jpg", kind: "image", width: 120, height: 120, selected: true },
    { url: "https://example.com/med-1.jpg", kind: "image", width: 600, height: 400, selected: true },
    { url: "https://example.com/clip-1.mp4", kind: "video", width: 1920, height: 1080, selected: true },
  ];

  // Filter to images >= 500px: only big-1 and med-1 are visible
  const filter = { typeFilter: "image", minEdge: 500 };
  assert.deepEqual(
    filterBatchItems(scanned, filter).map((i) => i.url),
    ["https://example.com/big-1.jpg", "https://example.com/med-1.jpg"],
  );

  // Uploadable items MUST exclude hidden small-1.jpg and hidden clip-1.mp4 even though selected=true
  const uploadable = getUploadableBatchItems(scanned, filter);
  assert.deepEqual(
    uploadable.map((i) => i.url),
    ["https://example.com/big-1.jpg", "https://example.com/med-1.jpg"],
  );

  const counts = getBatchSelectionCounts(scanned, filter);
  assert.deepEqual(counts, {
    total: 4,
    images: 3,
    videos: 1,
    visible: 2,
    visibleSelected: 2,
    hiddenSelected: 2,
    isFiltered: true,
  });

  // Clicking "None" clears ALL items (including hidden ones) so hidden items never linger
  applyBatchSelectionAction(scanned, filter, false);
  assert.equal(scanned.some((i) => i.selected), false, "None must clear both visible and hidden selections");
  assert.equal(getUploadableBatchItems(scanned, filter).length, 0);
  assert.equal(getUploadableBatchItems(scanned, { typeFilter: "all", minEdge: 0 }).length, 0);

  // Clicking "All" while filtered selects ONLY currently visible items
  applyBatchSelectionAction(scanned, filter, true);
  assert.deepEqual(
    scanned.filter((i) => i.selected).map((i) => i.url),
    ["https://example.com/big-1.jpg", "https://example.com/med-1.jpg"],
  );

  // Switching to videos filter now shows 0 selected and uploads nothing
  assert.equal(getUploadableBatchItems(scanned, { typeFilter: "video", minEdge: 0 }).length, 0);
});

test("i18n dictionary provides every Batch Save and UI key with matching placeholders across en, ja, zh, and de", () => {
  const enMessages = getRawMessagesForLanguage("en");
  const enKeys = Object.keys(enMessages).sort();

  const requiredBatchKeys = [
    "action.batchSave",
    "batch.rescan",
    "batch.filterAll",
    "batch.filterImages",
    "batch.filterVideos",
    "batch.sizeFilterLabel",
    "batch.sizeAny",
    "batch.selectAll",
    "batch.selectNone",
    "batch.folderLabel",
    "batch.folderRoot",
    "batch.newFolder",
    "batch.newFolderTitle",
    "batch.tagsPlaceholder",
    "batch.summary",
    "batch.summaryFiltered",
    "batch.saveSelected",
    "batch.saving",
    "batch.savingCount",
    "batch.emptyPage",
    "batch.emptyFiltered",
    "batch.skippedBlobVideos",
    "batch.resultSaved",
    "batch.resultDuplicate",
    "batch.resultError",
    "batch.statusSaved",
    "batch.statusSavedWithFailures",
    "batch.errNoActiveTab",
    "batch.errHttpOnly",
    "batch.errScanFailed",
    "batch.errSaveFailed",
    "batch.folderCreated",
    "batch.errCreateFolder",
    "batch.videoLabel",
  ];
  for (const key of requiredBatchKeys) {
    assert.ok(enKeys.includes(key), `missing required i18n key in en: ${key}`);
  }

  const extractPlaceholders = (str) => [...String(str).matchAll(/\{(\w+)\}/g)].map((m) => m[1]).sort();

  assert.deepEqual([...SUPPORTED_I18N_LANGS], ["en", "ja", "zh", "de"]);
  for (const lang of SUPPORTED_I18N_LANGS) {
    const dict = getRawMessagesForLanguage(lang);
    for (const key of enKeys) {
      assert.equal(
        typeof dict[key],
        "string",
        `missing i18n key "${key}" in language "${lang}"`,
      );
      assert.ok(
        dict[key].trim().length > 0,
        `empty i18n value for "${key}" in language "${lang}"`,
      );
      assert.deepEqual(
        extractPlaceholders(dict[key]),
        extractPlaceholders(enMessages[key]),
        `placeholder mismatch for "${key}" in language "${lang}"`,
      );
    }
  }

  // Verify interpolated output in non-English locales is properly localized
  assert.equal(t("ja", "batch.saveSelected", { count: 7 }), "選択項目を保存 (7)");
  assert.equal(t("zh", "batch.saveSelected", { count: 7 }), "保存已选 (7)");
  assert.equal(t("de", "batch.saveSelected", { count: 7 }), "Auswahl speichern (7)");
  assert.equal(
    t("ja", "batch.statusSavedWithFailures", { succeeded: 8, total: 10, failed: 2 }),
    "8/10件を保存しました（2件失敗）。",
  );
  assert.equal(
    t("de", "batch.summaryFiltered", { selected: 3, visible: 5, total: 12 }),
    "3 von 5 angezeigten ausgewählt (12 gesamt)",
  );
});
