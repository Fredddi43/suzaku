#!/usr/bin/env node
/**
 * Suzaku Community Plugin Registry Validator & Auto-Populating Catalog Builder.
 *
 * Usage:
 *   node scripts/build_plugin_registry.mjs --validate
 *   node scripts/build_plugin_registry.mjs --build [--offline | --fetch-github] [--out website/plugins-source.json]
 *
 * Zero external dependencies — runs with standard Node.js built-ins only.
 */

import { createHash } from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import {
  ALLOWED_CAPABILITIES,
  ALLOWED_CATEGORIES,
  ALLOWED_PERMISSIONS,
  MAX_URL_LENGTH,
  RESERVED_BUILTIN_IDS,
  isSafeBranchName,
  isSafeHttpsUrl,
  isSafeManifestPath,
  isValidGitHubRepo,
  isValidPluginId,
} from '../website/src/plugin-validation.mjs';

export {
  ALLOWED_CAPABILITIES,
  ALLOWED_CATEGORIES,
  ALLOWED_PERMISSIONS,
  MAX_URL_LENGTH,
  RESERVED_BUILTIN_IDS,
  isSafeBranchName,
  isSafeHttpsUrl,
  isSafeManifestPath,
  isValidGitHubRepo,
  isValidPluginId,
};

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
export const REPO_ROOT = path.resolve(__dirname, '..');
export const DEFAULT_REGISTRY_DIR = path.join(REPO_ROOT, 'registry', 'plugins');
export const DEFAULT_OUTPUT_PATH = path.join(REPO_ROOT, 'website', 'plugins-source.json');

export const CATALOG_SCHEMA_VERSION = 1;
export const CATALOG_NAME = 'Suzaku Community Registry';
export const CATALOG_DESCRIPTION =
  'Community-submitted plugins for Suzaku, automatically indexed from GitHub.';
export const CATALOG_HOMEPAGE = 'https://fredddi43.github.io/suzaku/plugins.html';

export const MAX_CATALOG_ENTRIES = 500;
export const MAX_CATALOG_BYTES = 2 * 1024 * 1024;
export const MAX_MANIFEST_BYTES = 1024 * 1024;
export const MAX_API_RESPONSE_BYTES = 2 * 1024 * 1024;

export const ALLOWED_ENTRY_KEYS = new Set([
  'id',
  'repo',
  'name',
  'summary',
  'category',
  'tags',
  'capabilities',
  'permissions',
  'author',
  'version',
  'homepage',
  'manifestPath',
  'branch',
  'minSuzakuVersion',
  'license',
  'verified',
  'featured',
  'starterTemplate',
  'updatedAt',
]);

const TAG_REGEX = /^[a-z0-9][a-z0-9-]{0,31}$/;
const SEMVER_REGEX = /^[0-9]+\.[0-9]+\.[0-9]+([+-][A-Za-z0-9._-]+)?$/;
const ISO_DATE_REGEX = /^\d{4}-\d{2}-\d{2}(T\d{2}:\d{2}:\d{2}(\.\d+)?Z)?$/;
const SHA256_REGEX = /^[0-9a-f]{64}$/i;

const CATEGORY_SET = new Set(ALLOWED_CATEGORIES);
const CAPABILITY_SET = new Set(ALLOWED_CAPABILITIES);
const PERMISSION_SET = new Set(ALLOWED_PERMISSIONS);
const RESERVED_ID_SET = new Set(RESERVED_BUILTIN_IDS);

/**
 * Validates a single parsed submission entry (and optionally checks filename alignment).
 * Returns an array of human-readable error strings (empty array means valid).
 */
export function validateEntry(entry, filename = null) {
  const errors = [];

  if (!entry || typeof entry !== 'object' || Array.isArray(entry)) {
    return ['Entry must be a JSON object'];
  }

  for (const key of Object.keys(entry)) {
    if (!ALLOWED_ENTRY_KEYS.has(key)) {
      errors.push(`Unknown property "${key}" is not allowed by registry/schema.json`);
    }
  }

  // id
  if (!isValidPluginId(entry.id)) {
    errors.push(
      `Invalid "id" (${JSON.stringify(entry.id)}): must match ^[a-z0-9][a-z0-9_-]{0,63}$ (lowercase ASCII letters, digits, "-" and "_" only)`,
    );
  } else {
    if (RESERVED_ID_SET.has(entry.id)) {
      errors.push(`Plugin id "${entry.id}" is reserved for a built-in Suzaku plugin`);
    }
    if (filename !== null) {
      const expected = `${entry.id}.json`;
      if (path.basename(filename) !== expected) {
        errors.push(`Filename "${path.basename(filename)}" must match id "${expected}"`);
      }
    }
  }

  // repo
  if (!isValidGitHubRepo(entry.repo)) {
    errors.push(
      `Invalid "repo" (${JSON.stringify(entry.repo)}): must be a GitHub "owner/repo" slug`,
    );
  }

  // name
  if (
    typeof entry.name !== 'string' ||
    entry.name.trim().length < 2 ||
    entry.name.length > 120
  ) {
    errors.push('Field "name" must be a string of 2..120 characters');
  }

  // summary
  if (
    typeof entry.summary !== 'string' ||
    entry.summary.trim().length < 10 ||
    entry.summary.length > 400
  ) {
    errors.push('Field "summary" must be a string of 10..400 characters');
  }

  // category
  if (typeof entry.category !== 'string' || !CATEGORY_SET.has(entry.category)) {
    errors.push(
      `Invalid "category" (${JSON.stringify(entry.category)}): expected one of ${ALLOWED_CATEGORIES.join(', ')}`,
    );
  }

  // tags
  if (!Array.isArray(entry.tags) || entry.tags.length < 1 || entry.tags.length > 10) {
    errors.push('Field "tags" must be an array of 1..10 lowercase tag strings');
  } else {
    const seen = new Set();
    for (const tag of entry.tags) {
      if (typeof tag !== 'string' || !TAG_REGEX.test(tag)) {
        errors.push(`Invalid tag ${JSON.stringify(tag)}: must match ^[a-z0-9][a-z0-9-]{0,31}$`);
      } else if (seen.has(tag)) {
        errors.push(`Duplicate tag "${tag}"`);
      } else {
        seen.add(tag);
      }
    }
  }

  // capabilities
  if (
    !Array.isArray(entry.capabilities) ||
    entry.capabilities.length < 1 ||
    entry.capabilities.length > 16
  ) {
    errors.push('Field "capabilities" must be an array of 1..16 capability identifiers');
  } else {
    const seen = new Set();
    for (const cap of entry.capabilities) {
      if (typeof cap !== 'string' || !CAPABILITY_SET.has(cap)) {
        errors.push(`Unknown capability ${JSON.stringify(cap)}`);
      } else if (seen.has(cap)) {
        errors.push(`Duplicate capability "${cap}"`);
      } else {
        seen.add(cap);
      }
    }
  }

  // permissions
  if (!Array.isArray(entry.permissions) || entry.permissions.length > 32) {
    errors.push('Field "permissions" must be an array of 0..32 permission identifiers');
  } else {
    const seen = new Set();
    for (const perm of entry.permissions) {
      if (typeof perm !== 'string' || !PERMISSION_SET.has(perm)) {
        errors.push(`Unknown permission ${JSON.stringify(perm)}`);
      } else if (seen.has(perm)) {
        errors.push(`Duplicate permission "${perm}"`);
      } else {
        seen.add(perm);
      }
    }
  }

  // Optional fields
  if (entry.author !== undefined) {
    if (
      typeof entry.author !== 'string' ||
      entry.author.trim().length < 1 ||
      entry.author.length > 120
    ) {
      errors.push('Optional field "author" must be a string of 1..120 characters');
    }
  }

  if (entry.version !== undefined) {
    if (
      typeof entry.version !== 'string' ||
      entry.version.length > 64 ||
      !SEMVER_REGEX.test(entry.version)
    ) {
      errors.push(`Optional field "version" must be a valid SemVer string (got ${JSON.stringify(entry.version)})`);
    }
  }

  if (entry.homepage !== undefined) {
    if (!isSafeHttpsUrl(entry.homepage, 512)) {
      errors.push(`Optional field "homepage" must be a safe https:// URL (got ${JSON.stringify(entry.homepage)})`);
    }
  }

  if (entry.manifestPath !== undefined) {
    if (!isSafeManifestPath(entry.manifestPath)) {
      errors.push(
        `Optional field "manifestPath" must be a safe relative .json path without ".." (got ${JSON.stringify(entry.manifestPath)})`,
      );
    }
  }

  if (entry.branch !== undefined) {
    if (!isSafeBranchName(entry.branch)) {
      errors.push(`Optional field "branch" is not a safe git branch name (got ${JSON.stringify(entry.branch)})`);
    }
  }

  if (entry.minSuzakuVersion !== undefined) {
    if (
      typeof entry.minSuzakuVersion !== 'string' ||
      entry.minSuzakuVersion.length > 64 ||
      !SEMVER_REGEX.test(entry.minSuzakuVersion)
    ) {
      errors.push('Optional field "minSuzakuVersion" must be a valid SemVer string');
    }
  }

  if (entry.license !== undefined) {
    if (
      typeof entry.license !== 'string' ||
      entry.license.trim().length < 1 ||
      entry.license.length > 64
    ) {
      errors.push('Optional field "license" must be a non-empty SPDX string (<= 64 chars)');
    }
  }

  for (const boolField of ['verified', 'featured', 'starterTemplate']) {
    if (entry[boolField] !== undefined && typeof entry[boolField] !== 'boolean') {
      errors.push(`Optional field "${boolField}" must be a boolean`);
    }
  }

  if (entry.updatedAt !== undefined) {
    if (
      typeof entry.updatedAt !== 'string' ||
      !ISO_DATE_REGEX.test(entry.updatedAt) ||
      Number.isNaN(Date.parse(entry.updatedAt))
    ) {
      errors.push('Optional field "updatedAt" must be a valid ISO-8601 UTC date or timestamp');
    }
  }

  return errors;
}

/**
 * Reads and validates every submission JSON file in `registryDir`.
 * Runs completely offline with zero network access.
 */
export function validateRegistryDir(registryDir = DEFAULT_REGISTRY_DIR) {
  const errors = [];
  const entries = [];

  if (!fs.existsSync(registryDir)) {
    return { valid: false, entries: [], errors: [`Registry directory does not exist: ${registryDir}`] };
  }

  const stat = fs.lstatSync(registryDir);
  if (!stat.isDirectory() || stat.isSymbolicLink()) {
    return { valid: false, entries: [], errors: [`Registry path is not a regular directory: ${registryDir}`] };
  }

  const names = fs.readdirSync(registryDir).sort();
  const seenIds = new Map();

  for (const name of names) {
    if (name === '.gitkeep') continue;
    const fullPath = path.join(registryDir, name);
    const entryStat = fs.lstatSync(fullPath);

    if (entryStat.isSymbolicLink()) {
      errors.push(`${name}: symlinks are not allowed in registry/plugins/`);
      continue;
    }
    if (!entryStat.isFile()) {
      errors.push(`${name}: unexpected directory or non-regular file in registry/plugins/`);
      continue;
    }
    if (!name.endsWith('.json')) {
      errors.push(`${name}: only .json submission files are allowed in registry/plugins/`);
      continue;
    }
    if (entryStat.size > 64 * 1024) {
      errors.push(`${name}: submission file exceeds 64 KiB limit`);
      continue;
    }

    let parsed;
    try {
      const raw = fs.readFileSync(fullPath, 'utf8');
      parsed = JSON.parse(raw);
    } catch (err) {
      errors.push(`${name}: invalid JSON (${err.message})`);
      continue;
    }

    const fileErrors = validateEntry(parsed, name);
    for (const msg of fileErrors) {
      errors.push(`${name}: ${msg}`);
    }

    if (typeof parsed?.id === 'string') {
      const lowered = parsed.id.toLowerCase();
      if (seenIds.has(lowered)) {
        errors.push(`${name}: duplicate plugin id "${parsed.id}" (already defined in ${seenIds.get(lowered)})`);
      } else {
        seenIds.set(lowered, name);
      }
    }

    if (fileErrors.length === 0) {
      entries.push(parsed);
    }
  }

  if (entries.length > MAX_CATALOG_ENTRIES) {
    errors.push(`Registry contains ${entries.length} entries (maximum is ${MAX_CATALOG_ENTRIES})`);
  }

  return {
    valid: errors.length === 0,
    entries,
    errors,
  };
}

function encodePathSegments(relPath) {
  return relPath
    .split('/')
    .map((seg) => encodeURIComponent(seg))
    .join('/');
}

export function buildRawManifestUrl(repo, branch, manifestPath) {
  const [owner, name] = repo.split('/');
  const cleanBranch = isSafeBranchName(branch) ? branch : 'main';
  const cleanManifest = isSafeManifestPath(manifestPath) ? manifestPath : 'plugin.json';
  return `https://raw.githubusercontent.com/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/${encodePathSegments(cleanBranch)}/${encodePathSegments(cleanManifest)}`;
}

export function normalizeReleaseVersion(tagName) {
  if (typeof tagName !== 'string') return null;
  if (/[\u0000-\u001f\u007f]/.test(tagName)) return null;
  const trimmed = tagName.trim();
  if (!trimmed || /\s/.test(trimmed)) return null;
  const cleaned = trimmed.replace(/^v(?=\d)/i, '');
  if (!cleaned || cleaned.length > 64) return null;
  return cleaned;
}

export function computeSha256Hex(input) {
  return createHash('sha256').update(input).digest('hex');
}

function normalizeIsoTimestamp(value, fallbackIso) {
  if (typeof value !== 'string' || !value.trim()) return fallbackIso;
  const ms = Date.parse(value);
  if (Number.isNaN(ms)) return fallbackIso;
  return new Date(ms).toISOString();
}

/**
 * Pure merge helper combining a validated submission entry with optional GitHub metadata
 * (repo object, latest release object, and fetched raw manifest bytes/JSON).
 */
export function mergeGitHubMetadata(
  entry,
  githubData = null,
  generatedAt = new Date().toISOString(),
) {
  const [repoOwner] = entry.repo.split('/');
  const repoMeta = githubData?.repoMeta ?? null;
  const latestRelease = githubData?.latestRelease ?? null;
  const manifestRaw = githubData?.manifestRaw ?? null;
  const manifestJson = githubData?.manifestJson ?? null;

  const defaultBranch =
    typeof repoMeta?.default_branch === 'string' && isSafeBranchName(repoMeta.default_branch)
      ? repoMeta.default_branch
      : entry.branch || 'main';

  const manifestPath = entry.manifestPath || 'plugin.json';
  const manifestUrl = buildRawManifestUrl(entry.repo, defaultBranch, manifestPath);

  // Only trust fetched manifest metadata if its `id` matches (or is omitted).
  let trustedManifest = null;
  let sha256 = null;
  if (manifestJson && typeof manifestJson === 'object' && !Array.isArray(manifestJson)) {
    const manifestId = manifestJson.id;
    if (manifestId === undefined || manifestId === entry.id) {
      trustedManifest = manifestJson;
      if (manifestRaw !== null && manifestRaw !== undefined) {
        const digest = computeSha256Hex(manifestRaw);
        if (SHA256_REGEX.test(digest)) {
          sha256 = digest;
        }
      }
    }
  }

  const releaseVersion = normalizeReleaseVersion(latestRelease?.tag_name);
  const manifestVersion =
    typeof trustedManifest?.version === 'string' &&
    trustedManifest.version.trim().length > 0 &&
    trustedManifest.version.trim().length <= 64
      ? trustedManifest.version.trim()
      : null;

  const version = releaseVersion || manifestVersion || entry.version || '0.1.0';

  const description =
    (typeof entry.summary === 'string' && entry.summary.trim()) ||
    (typeof trustedManifest?.description === 'string' && trustedManifest.description.trim()) ||
    (typeof repoMeta?.description === 'string' && repoMeta.description.trim()) ||
    '';

  const author =
    (typeof entry.author === 'string' && entry.author.trim()) ||
    (typeof trustedManifest?.author === 'string' && trustedManifest.author.trim()) ||
    (typeof repoMeta?.owner?.login === 'string' && repoMeta.owner.login.trim()) ||
    repoOwner;

  const repoHomepage =
    typeof repoMeta?.homepage === 'string' && isSafeHttpsUrl(repoMeta.homepage, 512)
      ? repoMeta.homepage.trim()
      : null;
  const homepage = entry.homepage || repoHomepage || `https://github.com/${entry.repo}`;

  const stars =
    typeof repoMeta?.stargazers_count === 'number' && Number.isFinite(repoMeta.stargazers_count)
      ? Math.max(0, Math.floor(repoMeta.stargazers_count))
      : 0;

  const rawUpdatedAt =
    latestRelease?.published_at ||
    repoMeta?.pushed_at ||
    repoMeta?.updated_at ||
    entry.updatedAt ||
    null;
  const updatedAt = rawUpdatedAt ? normalizeIsoTimestamp(rawUpdatedAt, null) : null;

  const license =
    entry.license ||
    (typeof repoMeta?.license?.spdx_id === 'string' &&
    repoMeta.license.spdx_id !== 'NOASSERTION'
      ? repoMeta.license.spdx_id
      : undefined);

  const catalogEntry = {
    id: entry.id,
    name: entry.name.trim(),
    version,
    description,
    author,
    repo: entry.repo,
    homepage,
    category: entry.category,
    tags: [...entry.tags],
    capabilities: [...entry.capabilities],
    permissions: [...entry.permissions],
    stars,
    ...(updatedAt ? { updatedAt } : {}),
    manifestUrl,
    manifest_url: manifestUrl,
    ...(sha256 ? { sha256 } : {}),
    ...(entry.minSuzakuVersion ? { min_suzaku_version: entry.minSuzakuVersion } : {}),
    ...(license ? { license } : {}),
    verified: Boolean(entry.verified),
    featured: Boolean(entry.featured),
    starterTemplate: Boolean(entry.starterTemplate),
  };

  return catalogEntry;
}

function hasAllowedResponseOrigin(res, expectedPrefix) {
  if (!res || typeof res.url !== 'string' || res.url.length === 0) {
    return true;
  }
  return res.url.startsWith(expectedPrefix);
}

/**
 * Reads a Fetch Response body with a strict streaming byte cap (`maxBytes`) and optional
 * `AbortSignal`, checking Content-Length early and aborting/canceling if more than `maxBytes`
 * bytes arrive or the signal aborts mid-stream.
 */
export async function readBoundedResponseBytes(res, maxBytes, signal = null) {
  if (signal?.aborted) {
    await res.body?.cancel?.().catch(() => {});
    throw signal.reason instanceof Error
      ? signal.reason
      : new Error('Response body read aborted');
  }

  const contentLengthHeader = res.headers?.get?.('content-length');
  if (contentLengthHeader) {
    const declared = Number.parseInt(contentLengthHeader, 10);
    if (Number.isFinite(declared) && declared > maxBytes) {
      await res.body?.cancel?.().catch(() => {});
      return { ok: false, reason: 'size-limit', buffer: null };
    }
  }

  if (res.body && typeof res.body.getReader === 'function') {
    const reader = res.body.getReader();
    const chunks = [];
    let total = 0;

    let onAbort = null;
    const abortPromise = signal
      ? new Promise((_, reject) => {
          onAbort = () => {
            reject(
              signal.reason instanceof Error
                ? signal.reason
                : new Error('Response body read timed out'),
            );
            void reader.cancel('aborted').catch(() => {});
          };
          if (signal.aborted) {
            onAbort();
          } else {
            signal.addEventListener('abort', onAbort, { once: true });
          }
        })
      : null;

    try {
      while (true) {
        const readStep = abortPromise
          ? Promise.race([reader.read(), abortPromise])
          : reader.read();
        const { done, value } = await readStep;
        if (signal?.aborted) {
          throw signal.reason instanceof Error
            ? signal.reason
            : new Error('Response body read timed out');
        }
        if (done) break;
        const chunk = value instanceof Uint8Array ? value : Buffer.from(value);
        total += chunk.byteLength;
        if (total > maxBytes) {
          await reader.cancel('response-size-limit-exceeded').catch(() => {});
          return { ok: false, reason: 'size-limit', buffer: null };
        }
        chunks.push(chunk);
      }
      if (signal?.aborted) {
        throw signal.reason instanceof Error
          ? signal.reason
          : new Error('Response body read timed out');
      }
      return { ok: true, reason: null, buffer: Buffer.concat(chunks, total) };
    } finally {
      if (signal && onAbort) {
        signal.removeEventListener('abort', onAbort);
      }
      reader.releaseLock?.();
    }
  }

  const arrayBufPromise = res.arrayBuffer();
  const arrayBuf = signal
    ? await Promise.race([
        arrayBufPromise,
        new Promise((_, reject) => {
          const onAbort = () =>
            reject(
              signal.reason instanceof Error
                ? signal.reason
                : new Error('Response body read timed out'),
            );
          if (signal.aborted) onAbort();
          else signal.addEventListener('abort', onAbort, { once: true });
        }),
      ])
    : await arrayBufPromise;
  const buf = Buffer.from(arrayBuf);
  if (buf.byteLength > maxBytes) {
    return { ok: false, reason: 'size-limit', buffer: null };
  }
  return { ok: true, reason: null, buffer: buf };
}

/**
 * Fetches `url` and consumes its body under a single `AbortController` timeout spanning
 * both response headers and streaming body reads. Also verifies final `res.url` stays on
 * `expectedOriginPrefix` and enforces `maxBytes`.
 */
export async function fetchBoundedWithTimeout(
  fetchImpl,
  url,
  { headers = {}, timeoutMs = 10_000, maxBytes, expectedOriginPrefix } = {},
) {
  const controller = new AbortController();
  const timer = setTimeout(
    () => controller.abort(new Error(`Request timed out after ${timeoutMs}ms`)),
    timeoutMs,
  );
  try {
    const res = await fetchImpl(url, { headers, signal: controller.signal });
    if (expectedOriginPrefix && !hasAllowedResponseOrigin(res, expectedOriginPrefix)) {
      await res.body?.cancel?.().catch(() => {});
      return { ok: false, status: res.status, url: res.url, reason: 'redirect-origin', buffer: null };
    }
    if (!res.ok) {
      await res.body?.cancel?.().catch(() => {});
      return { ok: false, status: res.status, url: res.url, reason: 'http-status', buffer: null };
    }
    const bounded = await readBoundedResponseBytes(res, maxBytes, controller.signal);
    if (!bounded.ok) {
      return { ok: false, status: res.status, url: res.url, reason: bounded.reason, buffer: null };
    }
    return { ok: true, status: res.status, url: res.url, reason: null, buffer: bounded.buffer };
  } finally {
    clearTimeout(timer);
  }
}

/**
 * Fetches GitHub repo metadata, latest release, and raw plugin.json manifest for an entry.
 * Uses `repoCache` to avoid duplicate API requests when multiple plugins live in one monorepo.
 * Never throws on 404/403/429/network errors — returns partial or null data with warnings.
 */
export async function fetchGitHubMetadataForEntry(
  entry,
  {
    fetchImpl = globalThis.fetch,
    githubToken = process.env.GITHUB_TOKEN || '',
    repoCache = new Map(),
    timeoutMs = 10_000,
    onWarning = (msg) => process.stderr.write(`[plugin-registry] warn: ${msg}\n`),
  } = {},
) {
  if (typeof fetchImpl !== 'function') {
    onWarning(`No fetch implementation available for ${entry.id}; using offline metadata.`);
    return null;
  }

  const apiHeaders = {
    Accept: 'application/vnd.github+json',
    'User-Agent': 'suzaku-plugin-registry-builder',
    'X-GitHub-Api-Version': '2022-11-28',
  };
  if (githubToken) {
    apiHeaders.Authorization = `Bearer ${githubToken}`;
  }

  const [owner, repoName] = entry.repo.split('/');
  let repoBundle = repoCache.get(entry.repo);

  if (!repoBundle) {
    repoBundle = { repoMeta: null, latestRelease: null, rateLimited: false };

    try {
      const repoUrl = `https://api.github.com/repos/${encodeURIComponent(owner)}/${encodeURIComponent(repoName)}`;
      const res = await fetchBoundedWithTimeout(fetchImpl, repoUrl, {
        headers: apiHeaders,
        timeoutMs,
        maxBytes: MAX_API_RESPONSE_BYTES,
        expectedOriginPrefix: 'https://api.github.com/',
      });
      if (res.reason === 'redirect-origin') {
        onWarning(`GitHub repo fetch redirected off api.github.com (${res.url}) for ${entry.repo}; ignoring.`);
      } else if (res.status === 403 || res.status === 429) {
        repoBundle.rateLimited = true;
        onWarning(`GitHub API rate-limited (${res.status}) for ${entry.repo}; falling back to submission metadata.`);
      } else if (res.reason === 'size-limit') {
        onWarning(`GitHub repo response exceeds size cap for ${entry.repo}; ignoring.`);
      } else if (res.ok) {
        repoBundle.repoMeta = JSON.parse(res.buffer.toString('utf8'));
      } else {
        onWarning(`GitHub repo fetch returned HTTP ${res.status} for ${entry.repo}.`);
      }
    } catch (err) {
      onWarning(`GitHub repo fetch failed for ${entry.repo}: ${err.message}`);
    }

    if (!repoBundle.rateLimited && repoBundle.repoMeta) {
      try {
        const relUrl = `https://api.github.com/repos/${encodeURIComponent(owner)}/${encodeURIComponent(repoName)}/releases/latest`;
        const res = await fetchBoundedWithTimeout(fetchImpl, relUrl, {
          headers: apiHeaders,
          timeoutMs,
          maxBytes: MAX_API_RESPONSE_BYTES,
          expectedOriginPrefix: 'https://api.github.com/',
        });
        if (res.reason === 'redirect-origin') {
          onWarning(`GitHub release fetch redirected off api.github.com (${res.url}) for ${entry.repo}; ignoring.`);
        } else if (res.status === 403 || res.status === 429) {
          repoBundle.rateLimited = true;
          onWarning(`GitHub releases API rate-limited (${res.status}) for ${entry.repo}.`);
        } else if (res.reason === 'size-limit') {
          onWarning(`GitHub release response exceeds size cap for ${entry.repo}; ignoring.`);
        } else if (res.ok) {
          repoBundle.latestRelease = JSON.parse(res.buffer.toString('utf8'));
        }
        // 404 simply means no published release yet — not an error.
      } catch (err) {
        onWarning(`GitHub release fetch failed for ${entry.repo}: ${err.message}`);
      }
    }

    repoCache.set(entry.repo, repoBundle);
  }

  const branch =
    typeof repoBundle.repoMeta?.default_branch === 'string' &&
    isSafeBranchName(repoBundle.repoMeta.default_branch)
      ? repoBundle.repoMeta.default_branch
      : entry.branch || 'main';
  const manifestPath = entry.manifestPath || 'plugin.json';
  const rawUrl = buildRawManifestUrl(entry.repo, branch, manifestPath);

  let manifestRaw = null;
  let manifestJson = null;

  try {
    const rawHeaders = { 'User-Agent': 'suzaku-plugin-registry-builder' };
    const res = await fetchBoundedWithTimeout(fetchImpl, rawUrl, {
      headers: rawHeaders,
      timeoutMs,
      maxBytes: MAX_MANIFEST_BYTES,
      expectedOriginPrefix: 'https://raw.githubusercontent.com/',
    });
    if (res.reason === 'redirect-origin') {
      onWarning(`Raw manifest fetch redirected off raw.githubusercontent.com (${res.url}) for ${entry.id}; ignoring.`);
    } else if (res.reason === 'size-limit') {
      onWarning(`Manifest at ${rawUrl} exceeds 1 MiB limit; ignoring.`);
    } else if (res.ok) {
      const buf = res.buffer;
      const text = buf.toString('utf8');
      const parsed = JSON.parse(text);
      if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
        if (parsed.id !== undefined && parsed.id !== entry.id) {
          onWarning(
            `Manifest at ${rawUrl} has mismatched id "${parsed.id}" (expected "${entry.id}"); ignoring remote manifest.`,
          );
        } else {
          manifestRaw = buf;
          manifestJson = parsed;
        }
      }
    } else if (res.status !== 404) {
      onWarning(`Raw manifest fetch returned HTTP ${res.status} for ${rawUrl}.`);
    }
  } catch (err) {
    onWarning(`Raw manifest fetch failed for ${rawUrl}: ${err.message}`);
  }

  return {
    repoMeta: repoBundle.repoMeta,
    latestRelease: repoBundle.latestRelease,
    manifestRaw,
    manifestJson,
  };
}

/**
 * Validates all entries in `registryDir`, optionally enriches via GitHub, and produces the
 * Suzaku Multi-Source Plugin Store JSON catalog object.
 */
export async function buildCatalog({
  registryDir = DEFAULT_REGISTRY_DIR,
  fetchGitHub = false,
  githubToken = process.env.GITHUB_TOKEN || '',
  fetchImpl = globalThis.fetch,
  generatedAt = new Date().toISOString(),
  onWarning,
} = {}) {
  const validation = validateRegistryDir(registryDir);
  if (!validation.valid) {
    const err = new Error(
      `Registry validation failed with ${validation.errors.length} error(s):\n- ${validation.errors.join('\n- ')}`,
    );
    err.validationErrors = validation.errors;
    throw err;
  }

  const repoCache = new Map();
  const plugins = [];

  for (const entry of validation.entries) {
    let githubData = null;
    if (fetchGitHub) {
      githubData = await fetchGitHubMetadataForEntry(entry, {
        fetchImpl,
        githubToken,
        repoCache,
        onWarning,
      });
    }
    plugins.push(mergeGitHubMetadata(entry, githubData, generatedAt));
  }

  // Deterministic ordering: featured first, verified next, stars descending, then id ascending.
  plugins.sort((a, b) => {
    if (a.featured !== b.featured) return a.featured ? -1 : 1;
    if (a.verified !== b.verified) return a.verified ? -1 : 1;
    if (a.stars !== b.stars) return b.stars - a.stars;
    return a.id.localeCompare(b.id);
  });

  const catalog = {
    version: CATALOG_SCHEMA_VERSION,
    name: CATALOG_NAME,
    description: CATALOG_DESCRIPTION,
    homepage: CATALOG_HOMEPAGE,
    generatedAt,
    plugins,
  };

  const serialized = `${JSON.stringify(catalog, null, 2)}\n`;
  if (Buffer.byteLength(serialized, 'utf8') > MAX_CATALOG_BYTES) {
    throw new Error(`Generated catalog exceeds the ${MAX_CATALOG_BYTES} byte limit`);
  }

  return { catalog, serialized };
}

export function syncHtmlEmbeddedFallback(htmlPath, catalog) {
  if (!fs.existsSync(htmlPath)) return false;
  const html = fs.readFileSync(htmlPath, 'utf8');
  const startMarker = '<script id="plugins-source-fallback" type="application/json">';
  const endMarker = '</script>';
  const startIdx = html.indexOf(startMarker);
  if (startIdx === -1) return false;
  const contentStart = startIdx + startMarker.length;
  const endIdx = html.indexOf(endMarker, contentStart);
  if (endIdx === -1) return false;

  // Escape '<' to '\u003c' so embedded JSON can never close the script tag.
  const safeJson = JSON.stringify(catalog, null, 2).replace(/</g, '\\u003c');
  const updated = `${html.slice(0, contentStart)}\n${safeJson}\n  ${html.slice(endIdx)}`;
  fs.writeFileSync(htmlPath, updated, 'utf8');
  return true;
}

function parseCliArgs(argv) {
  const opts = {
    validate: false,
    build: false,
    fetchGitHub: false,
    offline: false,
    registryDir: DEFAULT_REGISTRY_DIR,
    outPath: DEFAULT_OUTPUT_PATH,
    generatedAt: null,
    syncHtmlPath: null,
  };

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    switch (arg) {
      case '--validate':
        opts.validate = true;
        break;
      case '--build':
        opts.build = true;
        break;
      case '--fetch-github':
        opts.fetchGitHub = true;
        break;
      case '--offline':
        opts.offline = true;
        break;
      case '--registry-dir':
        opts.registryDir = path.resolve(argv[++i] || '');
        break;
      case '--out':
        opts.outPath = path.resolve(argv[++i] || '');
        break;
      case '--generated-at':
        opts.generatedAt = argv[++i] || null;
        break;
      case '--sync-html': {
        const next = argv[i + 1];
        if (next && !next.startsWith('-')) {
          opts.syncHtmlPath = path.resolve(argv[++i]);
        } else {
          opts.syncHtmlPath = path.join(REPO_ROOT, 'website', 'plugins.html');
        }
        break;
      }
      case '--help':
      case '-h':
        process.stdout.write(
          [
            'Usage: node scripts/build_plugin_registry.mjs [options]',
            '',
            'Options:',
            '  --validate               Validate registry/plugins/*.json offline (zero network calls)',
            '  --build                  Build website/plugins-source.json from registry/plugins/*.json',
            '  --fetch-github           Enrich catalog entries from GitHub API & raw plugin.json',
            '  --offline                Disable GitHub API calls (default unless --fetch-github)',
            '  --registry-dir <path>    Override registry/plugins directory',
            '  --out <path>             Override output JSON path (default website/plugins-source.json)',
            '  --generated-at <iso>     Override generatedAt ISO timestamp',
            '  --sync-html [path]       Also update embedded JSON fallback inside plugins.html',
            '',
          ].join('\n'),
        );
        process.exit(0);
      default:
        throw new Error(`Unknown CLI argument: ${arg}`);
    }
  }

  if (!opts.validate && !opts.build) {
    opts.validate = true;
  }
  if (opts.offline) {
    opts.fetchGitHub = false;
  }
  return opts;
}

export async function main(argv = process.argv.slice(2)) {
  const opts = parseCliArgs(argv);

  if (opts.validate && !opts.build) {
    const result = validateRegistryDir(opts.registryDir);
    if (!result.valid) {
      process.stderr.write(
        `Plugin registry validation failed (${result.errors.length} error(s)):\n` +
          result.errors.map((e) => `  - ${e}`).join('\n') +
          '\n',
      );
      process.exitCode = 1;
      return;
    }
    process.stdout.write(
      `Validated ${result.entries.length} plugin registry entries in ${path.relative(REPO_ROOT, opts.registryDir) || opts.registryDir} (offline).\n`,
    );
    return;
  }

  if (opts.build) {
    const generatedAt = opts.generatedAt || new Date().toISOString();
    const { catalog, serialized } = await buildCatalog({
      registryDir: opts.registryDir,
      fetchGitHub: opts.fetchGitHub,
      generatedAt,
    });
    fs.mkdirSync(path.dirname(opts.outPath), { recursive: true });
    fs.writeFileSync(opts.outPath, serialized, 'utf8');
    if (opts.syncHtmlPath) {
      const synced = syncHtmlEmbeddedFallback(opts.syncHtmlPath, catalog);
      if (!synced) {
        throw new Error(
          `Failed to sync embedded fallback JSON in ${opts.syncHtmlPath}: file or <script id="plugins-source-fallback"> marker not found`,
        );
      }
    }
    process.stdout.write(
      `Built ${path.relative(REPO_ROOT, opts.outPath) || opts.outPath} with ${catalog.plugins.length} plugin(s) (fetchGitHub=${opts.fetchGitHub}).\n`,
    );
  }
}

const isDirectRun =
  process.argv[1] && path.resolve(process.argv[1]) === path.resolve(__filename);

if (isDirectRun) {
  main().catch((err) => {
    process.stderr.write(`${err.message}\n`);
    process.exitCode = 1;
  });
}
