// Pure, bounded-concurrency batch-save pipeline and filtered-selection helpers
// shared by the background service worker, popup UI, and Node tests.

import { DEFAULT_UPLOAD_CONCURRENCY, SuzakuApiError, isFatalBatchError } from "./client.js";
import { MAX_BATCH_SIZE, inferItemName } from "./suzaku-core.js";

export const DEFAULT_FETCH_CONCURRENCY = 5;
export const DEFAULT_BROWSER_DOWNLOAD_CHUNK_ITEMS = 10;
export const DEFAULT_MAX_CHUNK_BYTES = 16 * 1024 * 1024;

// ---------- Batch Filtering & Selection Helpers ----------

/**
 * Returns the subset of scanned batch items matching the active type and minimum-edge filters.
 */
export function filterBatchItems(items, { typeFilter = "all", minEdge = 0 } = {}) {
  if (!Array.isArray(items)) {
    return [];
  }
  const threshold = Number(minEdge) || 0;
  return items.filter((item) => {
    if (!item || typeof item !== "object") return false;
    if (typeFilter !== "all" && item.kind !== typeFilter) return false;
    if (threshold > 0 && Math.max(Number(item.width) || 0, Number(item.height) || 0) < threshold) {
      return false;
    }
    return true;
  });
}

/**
 * Returns ONLY items that are BOTH currently visible under the active filters AND selected.
 * Hidden filtered-out items are never eligible for Batch Save upload.
 */
export function getUploadableBatchItems(items, filter = {}) {
  return filterBatchItems(items, filter).filter((item) => Boolean(item.selected));
}

/**
 * Computes consistent batch counts across all items and currently visible filtered items.
 */
export function getBatchSelectionCounts(items, filter = {}) {
  const all = Array.isArray(items) ? items : [];
  const visible = filterBatchItems(all, filter);
  const images = all.filter((i) => i && i.kind === "image").length;
  const videos = all.filter((i) => i && i.kind === "video").length;
  const visibleSelected = visible.filter((i) => Boolean(i.selected)).length;
  const totalSelected = all.filter((i) => i && Boolean(i.selected)).length;
  return {
    total: all.length,
    images,
    videos,
    visible: visible.length,
    visibleSelected,
    hiddenSelected: Math.max(0, totalSelected - visibleSelected),
    isFiltered: visible.length < all.length,
  };
}

/**
 * Applies a bulk selection action to `items` in place:
 * - `selectAll === true`: selects every currently visible item matching `filter`.
 * - `selectAll === false` ("None"): clears selection across ALL items (visible and hidden)
 *   so hidden filtered-out items can never linger selected.
 */
export function applyBatchSelectionAction(items, filter, selectAll) {
  if (!Array.isArray(items)) return;
  if (selectAll) {
    for (const item of filterBatchItems(items, filter)) {
      item.selected = true;
    }
  } else {
    for (const item of items) {
      if (item && typeof item === "object") {
        item.selected = false;
      }
    }
  }
}

// ---------- Bounded-Concurrency Pipelined Batch Save ----------

function estimatePreparedItemBytes(prepared) {
  const urlLen = typeof prepared.url === "string" ? prepared.url.length : 0;
  const nameLen = typeof prepared.name === "string" ? prepared.name.length : 0;
  const webLen = typeof prepared.website === "string" ? prepared.website.length : 0;
  const refLen = typeof prepared.referer === "string" ? prepared.referer.length : 0;
  const tagsLen = Array.isArray(prepared.tags)
    ? prepared.tags.reduce((acc, tag) => acc + String(tag).length + 4, 0)
    : 0;
  return urlLen + nameLen + webLen + refLen + tagsLen + 256;
}

/**
 * Executes a batch save with:
 * - Bounded concurrent browser-context media fetches (`fetchConcurrency`, default 5)
 * - Pipelined, memory-bounded chunked uploads (`uploadConcurrency`, default 3)
 * - Backpressure so fetch workers pause when upload slots are saturated
 * - Exact original-index result mapping, partial-failure accounting, and fatal/abort propagation.
 */
export async function runBatchSavePipeline({
  items,
  pageUrl = "",
  tags = [],
  folderId,
  useBrowserDownload = false,
  fetchMedia = null,
  client = null,
  uploadChunk = null,
  uploadBatch = null,
  fetchConcurrency = DEFAULT_FETCH_CONCURRENCY,
  uploadConcurrency = DEFAULT_UPLOAD_CONCURRENCY,
  maxChunkItems = null,
  maxChunkBytes = DEFAULT_MAX_CHUNK_BYTES,
  signal = null,
  onProgress = null,
} = {}) {
  if (!Array.isArray(items) || items.length === 0) {
    throw new SuzakuApiError("No items selected for capture.", {
      status: 400,
      code: "BAD_REQUEST",
    });
  }
  if (signal?.aborted) {
    throw new SuzakuApiError("Batch capture cancelled.", {
      status: 0,
      code: "ABORTED",
    });
  }

  const boundedUploadConcurrency = Math.max(
    1,
    Math.floor(uploadConcurrency) || DEFAULT_UPLOAD_CONCURRENCY,
  );

  const executeBatchUpload =
    typeof uploadBatch === "function"
      ? uploadBatch
      : client
        ? (batchItems, opts) => client.addFromUrls(batchItems, opts)
        : null;

  const executeChunkUpload =
    typeof uploadChunk === "function"
      ? uploadChunk
      : client
        ? (chunkItems, opts) =>
            client.addFromUrls(chunkItems, {
              ...opts,
              maxBatchSize: chunkItems.length,
              maxConcurrency: 1,
            })
        : null;

  // Fast path when browser-context downloading is disabled: prepare metadata synchronously and
  // let `addFromUrls` upload chunks with bounded concurrency.
  if (!useBrowserDownload || typeof fetchMedia !== "function") {
    if (!executeBatchUpload && !executeChunkUpload) {
      throw new Error("runBatchSavePipeline requires client, uploadBatch, or uploadChunk.");
    }
    const preparedItems = items.map((item) => ({
      url: item.url,
      name: inferItemName(item.url, item.name || ""),
      website: item.website || pageUrl || "",
      referer: item.referer || pageUrl || "",
      tags,
    }));
    const batchSize = Math.max(
      1,
      Math.min(MAX_BATCH_SIZE, Math.floor(maxChunkItems) || MAX_BATCH_SIZE),
    );
    if (executeBatchUpload) {
      return executeBatchUpload(preparedItems, {
        folderId,
        maxBatchSize: batchSize,
        maxConcurrency: boundedUploadConcurrency,
        signal,
        onChunkProgress:
          typeof onProgress === "function"
            ? (evt) =>
                onProgress({
                  fetched: items.length,
                  uploaded: evt.completed,
                  total: items.length,
                  chunkIndex: evt.chunkIndex,
                  totalChunks: evt.totalChunks,
                })
            : undefined,
      });
    }
  }

  if (!executeChunkUpload) {
    throw new Error("runBatchSavePipeline requires client or uploadChunk.");
  }

  const boundedFetchConcurrency = Math.max(
    1,
    Math.min(items.length, Math.floor(fetchConcurrency) || DEFAULT_FETCH_CONCURRENCY),
  );
  const chunkItemLimit = Math.max(
    1,
    Math.min(MAX_BATCH_SIZE, Math.floor(maxChunkItems) || DEFAULT_BROWSER_DOWNLOAD_CHUNK_ITEMS),
  );
  const chunkByteLimit = Math.max(1024, Math.floor(maxChunkBytes) || DEFAULT_MAX_CHUNK_BYTES);

  const pipelineAbort = new AbortController();
  const onExternalAbort = () => {
    pipelineAbort.abort(signal?.reason);
  };
  if (signal) {
    signal.addEventListener("abort", onExternalAbort, { once: true });
  }

  const results = new Array(items.length);
  let succeeded = 0;
  let failed = 0;
  let fetched = 0;
  let uploaded = 0;
  let fatalError = null;
  let nextItemIndex = 0;

  let pendingBatch = [];
  let pendingBatchBytes = 0;

  let activeUploads = 0;
  const uploadSlotWaiters = [];
  const inflightUploads = new Set();

  const emitProgress = () => {
    if (typeof onProgress === "function") {
      onProgress({
        fetched,
        uploaded,
        succeeded,
        failed,
        total: items.length,
      });
    }
  };

  const acquireUploadSlot = () => {
    if (activeUploads < boundedUploadConcurrency) {
      activeUploads += 1;
      return Promise.resolve();
    }
    return new Promise((resolve) => {
      uploadSlotWaiters.push(resolve);
    });
  };

  const releaseUploadSlot = () => {
    if (uploadSlotWaiters.length > 0) {
      const wake = uploadSlotWaiters.shift();
      wake();
    } else {
      activeUploads = Math.max(0, activeUploads - 1);
    }
  };

  const recordItemFailure = (originalIndex, message) => {
    results[originalIndex] = {
      index: originalIndex,
      status: "error",
      error: message,
    };
    failed += 1;
    uploaded += 1;
  };

  const launchUpload = (batch) => {
    if (!batch || batch.length === 0 || fatalError || pipelineAbort.signal.aborted) {
      releaseUploadSlot();
      return;
    }
    const chunkItems = batch.map((entry) => entry.prepared);
    const task = (async () => {
      try {
        const chunkOutcome = await executeChunkUpload(chunkItems, {
          folderId,
          signal: pipelineAbort.signal,
        });
        const entries = Array.isArray(chunkOutcome?.results) ? chunkOutcome.results : [];
        for (let i = 0; i < batch.length; i += 1) {
          const origIdx = batch[i].originalIndex;
          const entry = entries.find((candidate) => candidate && candidate.index === i) ?? entries[i];
          if (entry && entry.status === "success") {
            results[origIdx] = {
              index: origIdx,
              status: "success",
              data: entry.data ?? null,
            };
            succeeded += 1;
            uploaded += 1;
          } else {
            recordItemFailure(origIdx, entry?.error || "Capture failed");
          }
        }
        emitProgress();
      } catch (error) {
        if (signal?.aborted) {
          if (!fatalError) {
            fatalError = new SuzakuApiError("Batch capture cancelled.", {
              status: 0,
              code: "ABORTED",
            });
          }
          pipelineAbort.abort(fatalError);
        } else if (fatalError) {
          // Another chunk already triggered a fatal abort.
        } else if (isFatalBatchError(error)) {
          fatalError = error;
          pipelineAbort.abort(error);
        } else {
          const message = error?.message || "Batch request failed";
          for (let i = 0; i < batch.length; i += 1) {
            recordItemFailure(batch[i].originalIndex, message);
          }
          emitProgress();
        }
      } finally {
        releaseUploadSlot();
      }
    })();

    inflightUploads.add(task);
    task.finally(() => {
      inflightUploads.delete(task);
    });
  };

  const flushBatch = async (batch) => {
    if (!batch || batch.length === 0 || fatalError || pipelineAbort.signal.aborted) {
      return;
    }
    await acquireUploadSlot();
    launchUpload(batch);
  };

  const runFetchWorker = async () => {
    while (!fatalError && !pipelineAbort.signal.aborted) {
      const idx = nextItemIndex;
      if (idx >= items.length) {
        break;
      }
      nextItemIndex += 1;

      const item = items[idx];
      let url = item.url;
      const name = inferItemName(url, item.name || "");
      const isData = typeof url === "string" && url.slice(0, 5).toLowerCase() === "data:";

      if (useBrowserDownload && typeof fetchMedia === "function" && !isData && item.kind !== "video") {
        try {
          const fetchedDataUrl = await fetchMedia(url, {
            signal: pipelineAbort.signal,
            item,
            index: idx,
          });
          if (fetchedDataUrl) {
            url = fetchedDataUrl;
          }
        } catch (error) {
          if (signal?.aborted || pipelineAbort.signal.aborted) {
            break;
          }
          fetched += 1;
          recordItemFailure(idx, error?.message || "Failed to fetch media in browser.");
          emitProgress();
          continue;
        }
      }

      fetched += 1;
      if (fatalError || pipelineAbort.signal.aborted) {
        break;
      }

      const prepared = {
        url,
        name,
        website: item.website || pageUrl || "",
        referer: item.referer || pageUrl || "",
        tags,
      };
      const itemBytes = estimatePreparedItemBytes(prepared);

      while (pendingBatch.length > 0 && pendingBatchBytes + itemBytes > chunkByteLimit) {
        const overflowBatch = pendingBatch;
        pendingBatch = [];
        pendingBatchBytes = 0;
        await flushBatch(overflowBatch);
        if (fatalError || pipelineAbort.signal.aborted) {
          break;
        }
      }
      if (fatalError || pipelineAbort.signal.aborted) {
        break;
      }

      pendingBatch.push({ originalIndex: idx, prepared });
      pendingBatchBytes += itemBytes;

      if (pendingBatch.length >= chunkItemLimit || pendingBatchBytes >= chunkByteLimit) {
        const readyBatch = pendingBatch;
        pendingBatch = [];
        pendingBatchBytes = 0;
        await flushBatch(readyBatch);
      }
    }
  };

  try {
    const fetchWorkers = Array.from({ length: boundedFetchConcurrency }, () => runFetchWorker());
    await Promise.all(fetchWorkers);

    if (!fatalError && !pipelineAbort.signal.aborted && pendingBatch.length > 0) {
      const tailBatch = pendingBatch;
      pendingBatch = [];
      pendingBatchBytes = 0;
      await flushBatch(tailBatch);
    }

    await Promise.allSettled([...inflightUploads]);

    if (signal?.aborted && !fatalError) {
      const abortErr = new SuzakuApiError("Batch capture cancelled.", {
        status: 0,
        code: "ABORTED",
        params: { succeeded, failed, total: items.length },
      });
      abortErr.partialOutcome = { total: items.length, succeeded, failed, results };
      throw abortErr;
    }
    if (fatalError) {
      if (fatalError instanceof SuzakuApiError && fatalError.code === "ABORTED") {
        fatalError.params = { succeeded, failed, total: items.length };
        fatalError.partialOutcome = { total: items.length, succeeded, failed, results };
      }
      throw fatalError;
    }

    return {
      total: items.length,
      succeeded,
      failed,
      results,
    };
  } finally {
    if (signal) {
      signal.removeEventListener("abort", onExternalAbort);
    }
  }
}
