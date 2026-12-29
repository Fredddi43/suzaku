import {
  LOCAL_SERVER_CANDIDATES,
  MAX_BATCH_SIZE,
  buildAddBookmarkPayload,
  buildAddFromUrlPayload,
  buildAddFromUrlsPayload,
  buildCreateFolderPayload,
  chunkBatchItems,
  isLoopbackServerUrl,
  normalizeServerUrl,
  normalizeSettings,
  redactSecret,
} from "./suzaku-core.js";

export const DEFAULT_UPLOAD_CONCURRENCY = 3;

export class SuzakuApiError extends Error {
  constructor(message, { status = 0, code = "HTTP_ERROR", params = null } = {}) {
    super(message);
    this.name = "SuzakuApiError";
    this.status = status;
    this.code = code;
    this.params = params;
  }
}

export function isFatalBatchError(error) {
  return (
    error instanceof SuzakuApiError &&
    (error.status === 401 ||
      error.status === 403 ||
      error.status === 423 ||
      error.status === 0)
  );
}

function classifyStatusCode(status) {
  if (status === 401) return "AUTH_REQUIRED";
  if (status === 403) return "FORBIDDEN";
  if (status === 413) return "PAYLOAD_TOO_LARGE";
  if (status === 415) return "UNSUPPORTED_MEDIA";
  if (status === 423) return "READ_ONLY";
  return "HTTP_ERROR";
}

function extractErrorMessage(body, status, token) {
  const raw =
    (body && typeof body === "object" && (body.error || body.message)) ||
    `Request failed with HTTP ${status}`;
  return redactSecret(String(raw), token);
}

/**
 * Minimal fetch client for `phoenixd` extension-allowed routes:
 * `/health`, `/api/library/info`, `/api/folder/list`, `/api/folder/create`,
 * `/api/item/addFromURL`, `/api/item/addFromURLs`, and `/api/item/addBookmark`.
 *
 * When `allowTokenless` is `true` and the normalized `serverUrl` is a loopback address, requests
 * omit the `Authorization` header (matching `phoenixd`'s zero-config local extension policy).
 * Remote / non-loopback servers always require an access code.
 */
export class SuzakuClient {
  constructor({
    serverUrl,
    token = "",
    allowTokenless = false,
    fetchImpl = globalThis.fetch,
  } = {}) {
    this.baseUrl = normalizeServerUrl(serverUrl);
    this.token = typeof token === "string" ? token.trim() : "";
    this.allowTokenless = Boolean(allowTokenless) && isLoopbackServerUrl(this.baseUrl);
    // Browser fetch is a method of Window or WorkerGlobalScope. Calling it with
    // the client as its receiver throws "Illegal invocation" before any request.
    this.fetchImpl = fetchImpl.bind(globalThis);
  }

  async _request(path, { method = "GET", body, requireAuth = true, signal } = {}) {
    const canSendTokenless = this.allowTokenless && !this.token;
    if (requireAuth && !this.token && !canSendTokenless) {
      throw new SuzakuApiError("Access code is not configured.", {
        status: 401,
        code: "AUTH_REQUIRED",
        params: { reason: "missing" },
      });
    }
    const headers = {};
    if (this.token && requireAuth) {
      headers.Authorization = `Bearer ${this.token}`;
    }
    let serializedBody;
    if (body !== undefined) {
      headers["Content-Type"] = "application/json";
      serializedBody = JSON.stringify(body);
    }

    let response;
    try {
      const fetchInit = {
        method,
        headers,
        body: serializedBody,
        credentials: "omit",
      };
      if (signal) {
        fetchInit.signal = signal;
      }
      response = await this.fetchImpl(`${this.baseUrl}${path}`, fetchInit);
    } catch (error) {
      if (signal?.aborted || error?.name === "AbortError") {
        throw new SuzakuApiError("Request cancelled.", {
          status: 0,
          code: "ABORTED",
        });
      }
      const detail = redactSecret(error?.message || "Network error", this.token);
      throw new SuzakuApiError(`Cannot reach Suzaku at ${this.baseUrl}: ${detail}`, {
        status: 0,
        code: "NETWORK_ERROR",
      });
    }

    let parsed = null;
    try {
      parsed = await response.json();
    } catch {
      parsed = null;
    }

    if (!response.ok) {
      const code = classifyStatusCode(response.status);
      const message = extractErrorMessage(parsed, response.status, this.token);
      const params = code === "AUTH_REQUIRED" ? { reason: "invalid" } : null;
      throw new SuzakuApiError(message, { status: response.status, code, params });
    }
    return parsed;
  }

  async checkHealth({ signal } = {}) {
    const data = await this._request("/health", { method: "GET", requireAuth: false, signal });
    if (!data || data.ok !== true) {
      throw new SuzakuApiError("Unexpected /health response from server.", {
        status: 502,
        code: "INVALID_RESPONSE",
      });
    }
    return data;
  }

  async getLibraryInfo() {
    const envelope = await this._request("/api/library/info", { method: "GET", requireAuth: true });
    if (!envelope || envelope.status !== "success" || !envelope.data) {
      throw new SuzakuApiError("Unexpected /api/library/info response.", {
        status: 502,
        code: "INVALID_RESPONSE",
      });
    }
    return envelope.data;
  }

  async listFolders() {
    const envelope = await this._request("/api/folder/list", { method: "GET", requireAuth: true });
    if (!envelope || envelope.status !== "success" || !Array.isArray(envelope.data)) {
      throw new SuzakuApiError("Unexpected /api/folder/list response.", {
        status: 502,
        code: "INVALID_RESPONSE",
      });
    }
    return envelope.data;
  }

  async createFolder({ folderName, parent } = {}) {
    const payload = buildCreateFolderPayload({ folderName, parent });
    const envelope = await this._request("/api/folder/create", {
      method: "POST",
      body: payload,
      requireAuth: true,
    });
    if (!envelope || envelope.status !== "success" || !envelope.data) {
      throw new SuzakuApiError("Unexpected /api/folder/create response.", {
        status: 502,
        code: "INVALID_RESPONSE",
      });
    }
    return envelope.data;
  }

  async addFromUrl(item) {
    const payload = buildAddFromUrlPayload(item);
    const envelope = await this._request("/api/item/addFromURL", {
      method: "POST",
      body: payload,
      requireAuth: true,
    });
    if (!envelope || envelope.status !== "success") {
      throw new SuzakuApiError("Unexpected /api/item/addFromURL response.", {
        status: 502,
        code: "INVALID_RESPONSE",
      });
    }
    return envelope.data;
  }

  async addBookmark(bookmark) {
    const payload = buildAddBookmarkPayload(bookmark);
    const envelope = await this._request("/api/item/addBookmark", {
      method: "POST",
      body: payload,
      requireAuth: true,
    });
    if (!envelope || envelope.status !== "success") {
      throw new SuzakuApiError("Unexpected /api/item/addBookmark response.", {
        status: 502,
        code: "INVALID_RESPONSE",
      });
    }
    return envelope.data;
  }

  /**
   * Submits an arbitrary number of media URLs in bounded-concurrency chunks of at most 100 items
   * (`phoenixd`'s `MAX_URL_BATCH`), preserving per-item success/error feedback across chunks and
   * aborting remaining chunks immediately on fatal auth/read-only/network/abort errors.
   */
  async addFromUrls(
    items,
    {
      folderId,
      maxBatchSize = MAX_BATCH_SIZE,
      maxConcurrency = DEFAULT_UPLOAD_CONCURRENCY,
      signal,
      onChunkProgress,
    } = {},
  ) {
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

    const rawChunks = chunkBatchItems(items, maxBatchSize);
    const chunks = [];
    let runningOffset = 0;
    for (let i = 0; i < rawChunks.length; i += 1) {
      chunks.push({
        chunkIndex: i,
        startOffset: runningOffset,
        chunk: rawChunks[i],
      });
      runningOffset += rawChunks[i].length;
    }

    const concurrency = Math.max(
      1,
      Math.min(chunks.length, Math.floor(maxConcurrency) || DEFAULT_UPLOAD_CONCURRENCY),
    );
    const batchAbort = new AbortController();
    const onExternalAbort = () => {
      batchAbort.abort(signal?.reason);
    };
    if (signal) {
      signal.addEventListener("abort", onExternalAbort, { once: true });
    }

    const results = new Array(items.length);
    let succeeded = 0;
    let failed = 0;
    let completedChunks = 0;
    let completedItems = 0;
    let nextCursor = 0;
    let fatalError = null;

    const runWorker = async () => {
      while (!fatalError && !batchAbort.signal.aborted) {
        const cursor = nextCursor;
        if (cursor >= chunks.length) {
          break;
        }
        nextCursor += 1;

        const { startOffset, chunk } = chunks[cursor];
        const payload = buildAddFromUrlsPayload(chunk, { folderId });
        let envelope;
        try {
          envelope = await this._request("/api/item/addFromURLs", {
            method: "POST",
            body: payload,
            requireAuth: true,
            signal: batchAbort.signal,
          });
        } catch (error) {
          if (signal?.aborted) {
            if (!fatalError) {
              fatalError = new SuzakuApiError("Batch capture cancelled.", {
                status: 0,
                code: "ABORTED",
              });
            }
            batchAbort.abort(fatalError);
            break;
          }
          if (fatalError) {
            break;
          }
          if (isFatalBatchError(error)) {
            fatalError = error;
            batchAbort.abort(error);
            break;
          }
          const message = redactSecret(error?.message || "Batch request failed", this.token);
          for (let i = 0; i < chunk.length; i += 1) {
            results[startOffset + i] = {
              index: startOffset + i,
              status: "error",
              error: message,
            };
            failed += 1;
          }
          completedChunks += 1;
          completedItems += chunk.length;
          if (typeof onChunkProgress === "function") {
            onChunkProgress({
              chunkIndex: completedChunks,
              totalChunks: chunks.length,
              completed: completedItems,
              total: items.length,
            });
          }
          continue;
        }

        if (fatalError || batchAbort.signal.aborted) {
          break;
        }

        const entries = Array.isArray(envelope?.data) ? envelope.data : [];
        for (let i = 0; i < chunk.length; i += 1) {
          const entry = entries.find((candidate) => candidate && candidate.index === i) ?? entries[i];
          if (entry && entry.status === "success") {
            results[startOffset + i] = {
              index: startOffset + i,
              status: "success",
              data: entry.data ?? null,
            };
            succeeded += 1;
          } else {
            results[startOffset + i] = {
              index: startOffset + i,
              status: "error",
              error: redactSecret(entry?.error || "Capture failed", this.token),
            };
            failed += 1;
          }
        }
        completedChunks += 1;
        completedItems += chunk.length;
        if (typeof onChunkProgress === "function") {
          onChunkProgress({
            chunkIndex: completedChunks,
            totalChunks: chunks.length,
            completed: completedItems,
            total: items.length,
          });
        }
      }
    };

    try {
      const workers = Array.from({ length: concurrency }, () => runWorker());
      await Promise.all(workers);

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
}

/**
 * Probes local loopback Suzaku daemon endpoints (`http://127.0.0.1:47120`, falling back to
 * `http://localhost:47120`) and returns the first healthy `{ serverUrl, health, client }`.
 */
export async function detectLocalServer({
  fetchImpl = globalThis.fetch,
  candidates = LOCAL_SERVER_CANDIDATES,
  timeoutMs = 2500,
} = {}) {
  let lastError = null;
  for (const candidate of candidates) {
    const client = new SuzakuClient({
      serverUrl: candidate,
      token: "",
      allowTokenless: true,
      fetchImpl,
    });
    const controller = typeof AbortController === "function" ? new AbortController() : null;
    const timer =
      controller && timeoutMs > 0
        ? setTimeout(() => {
            controller.abort();
          }, timeoutMs)
        : null;
    try {
      const health = await client.checkHealth({ signal: controller?.signal });
      return { serverUrl: client.baseUrl, health, client };
    } catch (error) {
      lastError = error;
    } finally {
      if (timer !== null) {
        clearTimeout(timer);
      }
    }
  }
  throw new SuzakuApiError(
    "Start Suzaku Desktop to connect (local daemon not reachable on port 47120).",
    {
      status: lastError?.status ?? 0,
      code: "LOCAL_OFFLINE",
    },
  );
}

/**
 * Resolves a ready-to-use `{ client, serverUrl, mode, health }` for the user's current settings:
 * - `"local"` mode: auto-detects `127.0.0.1:47120` -> `localhost:47120` with zero config.
 * - `"remote"` mode: uses configured `serverUrl` + `token` (requiring auth on `/api/*`).
 */
export async function resolveClientForSettings(settings, { fetchImpl = globalThis.fetch } = {}) {
  const normalized = normalizeSettings(settings);
  if (normalized.connectionMode === "local") {
    const detected = await detectLocalServer({ fetchImpl });
    return {
      mode: "local",
      serverUrl: detected.serverUrl,
      health: detected.health,
      client: detected.client,
    };
  }

  const client = new SuzakuClient({
    serverUrl: normalized.serverUrl,
    token: normalized.token,
    allowTokenless: false,
    fetchImpl,
  });
  const health = await client.checkHealth();
  return {
    mode: "remote",
    serverUrl: client.baseUrl,
    health,
    client,
  };
}
