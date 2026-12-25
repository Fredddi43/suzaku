#!/usr/bin/env node
/**
 * Suzaku Browser Extension Packager & Store Publisher (Chrome Web Store v2, Firefox AMO v5,
 * Microsoft Edge Add-ons Publish API v1.1).
 *
 * Zero external dependencies — uses Node.js 24 built-ins only (`node:crypto`, `node:zlib`,
 * `node:fs`, `node:path`, global `fetch`, `FormData`, `Blob`).
 *
 * Usage:
 *   node scripts/publish_extensions.mjs --package-only --out <dir>
 *   node scripts/publish_extensions.mjs --dry-run --store chrome|firefox|edge|all [--out <dir>] [--submit]
 *   node scripts/publish_extensions.mjs --publish --store chrome|firefox|edge|all [--out <dir>] [--submit]
 */

import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import zlib from 'node:zlib';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);

export const REPO_ROOT = path.resolve(__dirname, '..');
export const DEFAULT_EXTENSION_DIR = path.join(REPO_ROOT, 'extensions', 'browser');
export const CHROME_ZIP_NAME = 'suzaku-clipper-chrome.zip';
export const FIREFOX_ZIP_NAME = 'suzaku-clipper-firefox.zip';

export const VALID_STORES = Object.freeze(['chrome', 'firefox', 'edge']);
export const EXCLUDED_TOP_LEVEL = new Set([
  'tests',
  'node_modules',
  'package.json',
  'package-lock.json',
  'README.md',
]);

const CWS_OAUTH_SCOPE = 'https://www.googleapis.com/auth/chromewebstore';
const CWS_DEFAULT_TOKEN_URI = 'https://oauth2.googleapis.com/token';
const CWS_UPLOAD_ORIGIN = 'https://chromewebstore.googleapis.com';
const CWS_API_ORIGIN = 'https://chromewebstore.googleapis.com';
const AMO_API_ORIGIN = 'https://addons.mozilla.org';
const EDGE_API_ORIGIN = 'https://api.addons.microsoftedge.microsoft.com';

const DEFAULT_POLL_INTERVAL_MS = 3_000;
const DEFAULT_MAX_POLL_ATTEMPTS = 40;

// ---- Secret Redaction ----------------------------------------------------------------------

const SECRET_PATTERNS = [
  /-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----/g,
  /\b(Bearer|JWT|ApiKey)\s+[A-Za-z0-9._~+/=-]{8,}/gi,
  /"private_key"\s*:\s*"[^"]*"/gi,
  /"access_token"\s*:\s*"[^"]*"/gi,
];

/**
 * Redacts known secret values and common credential/key formats from any error or log string.
 */
export function redactSecrets(text, secrets = []) {
  let out = String(text ?? '');
  const uniqueSecrets = [...new Set(secrets.filter((s) => typeof s === 'string' && s.length >= 6))];
  uniqueSecrets.sort((a, b) => b.length - a.length);
  for (const secret of uniqueSecrets) {
    out = out.split(secret).join('[REDACTED]');
    const escaped = JSON.stringify(secret).slice(1, -1);
    if (escaped !== secret && escaped.length >= 6) {
      out = out.split(escaped).join('[REDACTED]');
    }
  }
  for (const pattern of SECRET_PATTERNS) {
    out = out.replace(pattern, (match, scheme) => {
      if (scheme) {
        return `${scheme} [REDACTED]`;
      }
      if (match.startsWith('"private_key"')) {
        return '"private_key":"[REDACTED]"';
      }
      if (match.startsWith('"access_token"')) {
        return '"access_token":"[REDACTED]"';
      }
      return '[REDACTED]';
    });
  }
  return out;
}

// ---- Manifest Transformation ---------------------------------------------------------------

/**
 * Builds a clean store-specific MV3 manifest without mutating the source object.
 * - `chrome` (Chrome & Edge): strips `background.scripts` and `browser_specific_settings`.
 * - `firefox` (AMO): strips `background.service_worker` and `minimum_chrome_version`.
 */
export function buildStoreManifest(rawManifest, target) {
  if (!rawManifest || typeof rawManifest !== 'object' || Array.isArray(rawManifest)) {
    throw new Error('manifest.json must be a JSON object');
  }
  if (rawManifest.manifest_version !== 3) {
    throw new Error(`Expected manifest_version 3, got ${rawManifest.manifest_version}`);
  }
  if (typeof rawManifest.name !== 'string' || !rawManifest.name.trim()) {
    throw new Error('manifest.json must declare a non-empty name');
  }
  if (typeof rawManifest.version !== 'string' || !/^\d+(\.\d+){0,3}$/.test(rawManifest.version)) {
    throw new Error(`manifest.json version is invalid: ${rawManifest.version}`);
  }

  const manifest = structuredClone(rawManifest);

  if (target === 'chrome') {
    if (manifest.background && typeof manifest.background === 'object') {
      delete manifest.background.scripts;
    }
    delete manifest.browser_specific_settings;

    if (typeof manifest.background?.service_worker !== 'string' || !manifest.background.service_worker) {
      throw new Error('Chrome/Edge manifest requires background.service_worker');
    }
    return manifest;
  }

  if (target === 'firefox') {
    if (manifest.background && typeof manifest.background === 'object') {
      delete manifest.background.service_worker;
    }
    delete manifest.minimum_chrome_version;

    if (!Array.isArray(manifest.background?.scripts) || manifest.background.scripts.length === 0) {
      throw new Error('Firefox manifest requires non-empty background.scripts');
    }
    if (typeof manifest.browser_specific_settings?.gecko?.id !== 'string' || !manifest.browser_specific_settings.gecko.id.trim()) {
      throw new Error('Firefox manifest requires browser_specific_settings.gecko.id');
    }
    return manifest;
  }

  throw new Error(`Unsupported manifest target: ${target}`);
}

export function listManifestReferencedFiles(manifest) {
  const refs = new Set();
  if (manifest.action?.default_popup) refs.add(manifest.action.default_popup);
  if (manifest.background?.service_worker) refs.add(manifest.background.service_worker);
  for (const script of manifest.background?.scripts ?? []) {
    refs.add(script);
  }
  for (const cs of manifest.content_scripts ?? []) {
    for (const js of cs.js ?? []) refs.add(js);
    for (const css of cs.css ?? []) refs.add(css);
  }
  for (const war of manifest.web_accessible_resources ?? []) {
    for (const res of war.resources ?? []) {
      if (!res.includes('*')) refs.add(res);
    }
  }
  for (const icon of Object.values(manifest.icons ?? {})) refs.add(icon);
  for (const icon of Object.values(manifest.action?.default_icon ?? {})) refs.add(icon);
  return [...refs].sort();
}

// ---- Deterministic Zero-Dependency ZIP Writer & Reader -------------------------------------

const CRC32_TABLE = (() => {
  const table = new Uint32Array(256);
  for (let i = 0; i < 256; i++) {
    let c = i;
    for (let k = 0; k < 8; k++) {
      c = (c & 1) !== 0 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    }
    table[i] = c >>> 0;
  }
  return table;
})();

export function crc32(buffer) {
  let crc = 0xffffffff;
  for (let i = 0; i < buffer.length; i++) {
    crc = CRC32_TABLE[(crc ^ buffer[i]) & 0xff] ^ (crc >>> 8);
  }
  return (crc ^ 0xffffffff) >>> 0;
}

/**
 * Creates a standard deterministic ZIP archive from `{ name, data }` entries using
 * `node:zlib` raw deflate (method 8) or store (method 0) when smaller.
 */
export function createDeterministicZip(entries) {
  const sorted = [...entries].sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
  const localParts = [];
  const centralParts = [];
  let offset = 0;

  // Fixed DOS timestamp: 1980-01-01 00:00:00 for bit-for-bit reproducible builds.
  const dosTime = 0x0000;
  const dosDate = 0x0021;
  const flags = 0x0800; // UTF-8 filename encoding
  const seenNames = new Set();

  for (const entry of sorted) {
    if (
      typeof entry.name !== 'string' ||
      !entry.name ||
      entry.name.startsWith('/') ||
      entry.name.includes('\\') ||
      entry.name.split('/').some((seg) => seg === '' || seg === '.' || seg === '..')
    ) {
      throw new Error(`Unsafe zip entry path: ${entry.name}`);
    }
    if (seenNames.has(entry.name)) {
      throw new Error(`Duplicate zip entry path: ${entry.name}`);
    }
    seenNames.add(entry.name);
    const nameBuf = Buffer.from(entry.name, 'utf8');
    const rawData = Buffer.isBuffer(entry.data) ? entry.data : Buffer.from(entry.data);
    const checksum = crc32(rawData);
    const deflated = zlib.deflateRawSync(rawData, { level: 9 });
    const useDeflate = deflated.length < rawData.length;
    const payload = useDeflate ? deflated : rawData;
    const method = useDeflate ? 8 : 0;

    const localHeader = Buffer.alloc(30);
    localHeader.writeUInt32LE(0x04034b50, 0); // Local file header signature
    localHeader.writeUInt16LE(20, 4); // Version needed to extract (2.0)
    localHeader.writeUInt16LE(flags, 6);
    localHeader.writeUInt16LE(method, 8);
    localHeader.writeUInt16LE(dosTime, 10);
    localHeader.writeUInt16LE(dosDate, 12);
    localHeader.writeUInt32LE(checksum, 14);
    localHeader.writeUInt32LE(payload.length, 18);
    localHeader.writeUInt32LE(rawData.length, 22);
    localHeader.writeUInt16LE(nameBuf.length, 26);
    localHeader.writeUInt16LE(0, 28); // Extra field length

    localParts.push(localHeader, nameBuf, payload);

    const centralHeader = Buffer.alloc(46);
    centralHeader.writeUInt32LE(0x02014b50, 0); // Central directory signature
    centralHeader.writeUInt16LE(0x0314, 4); // Version made by (Unix, 2.0)
    centralHeader.writeUInt16LE(20, 6); // Version needed to extract
    centralHeader.writeUInt16LE(flags, 8);
    centralHeader.writeUInt16LE(method, 10);
    centralHeader.writeUInt16LE(dosTime, 12);
    centralHeader.writeUInt16LE(dosDate, 14);
    centralHeader.writeUInt32LE(checksum, 16);
    centralHeader.writeUInt32LE(payload.length, 20);
    centralHeader.writeUInt32LE(rawData.length, 24);
    centralHeader.writeUInt16LE(nameBuf.length, 28);
    centralHeader.writeUInt16LE(0, 30); // Extra length
    centralHeader.writeUInt16LE(0, 32); // Comment length
    centralHeader.writeUInt16LE(0, 34); // Disk number
    centralHeader.writeUInt16LE(0, 36); // Internal attrs
    centralHeader.writeUInt32LE((0o100644 << 16) >>> 0, 38); // Regular file rw-r--r--
    centralHeader.writeUInt32LE(offset, 42);

    centralParts.push(centralHeader, nameBuf);
    offset += localHeader.length + nameBuf.length + payload.length;
  }

  const centralDirSize = centralParts.reduce((sum, buf) => sum + buf.length, 0);
  const eocd = Buffer.alloc(22);
  eocd.writeUInt32LE(0x06054b50, 0); // EOCD signature
  eocd.writeUInt16LE(0, 4); // Disk number
  eocd.writeUInt16LE(0, 6); // Central dir start disk
  eocd.writeUInt16LE(sorted.length, 8);
  eocd.writeUInt16LE(sorted.length, 10);
  eocd.writeUInt32LE(centralDirSize, 12);
  eocd.writeUInt32LE(offset, 16);
  eocd.writeUInt16LE(0, 20); // Comment length

  return Buffer.concat([...localParts, ...centralParts, eocd]);
}

/**
 * Reads all file entries from a standard ZIP buffer into a `Map<string, Buffer>` and verifies CRC-32.
 */
export function readZipEntries(zipBuffer) {
  const buf = Buffer.isBuffer(zipBuffer) ? zipBuffer : Buffer.from(zipBuffer);
  let eocdOffset = -1;
  for (let i = buf.length - 22; i >= Math.max(0, buf.length - 65557); i--) {
    if (buf.readUInt32LE(i) === 0x06054b50) {
      eocdOffset = i;
      break;
    }
  }
  if (eocdOffset < 0) {
    throw new Error('Invalid ZIP: End of Central Directory record not found');
  }

  const entryCount = buf.readUInt16LE(eocdOffset + 10);
  let cdOffset = buf.readUInt32LE(eocdOffset + 16);
  const files = new Map();

  for (let i = 0; i < entryCount; i++) {
    if (buf.readUInt32LE(cdOffset) !== 0x02014b50) {
      throw new Error('Invalid ZIP: corrupt central directory header');
    }
    const method = buf.readUInt16LE(cdOffset + 10);
    const expectedCrc = buf.readUInt32LE(cdOffset + 16);
    const compSize = buf.readUInt32LE(cdOffset + 20);
    const uncompSize = buf.readUInt32LE(cdOffset + 24);
    const nameLen = buf.readUInt16LE(cdOffset + 28);
    const extraLen = buf.readUInt16LE(cdOffset + 30);
    const commentLen = buf.readUInt16LE(cdOffset + 32);
    const localHeaderOffset = buf.readUInt32LE(cdOffset + 42);
    const name = buf.subarray(cdOffset + 46, cdOffset + 46 + nameLen).toString('utf8');

    if (buf.readUInt32LE(localHeaderOffset) !== 0x04034b50) {
      throw new Error(`Invalid ZIP: corrupt local header for ${name}`);
    }
    const localNameLen = buf.readUInt16LE(localHeaderOffset + 26);
    const localExtraLen = buf.readUInt16LE(localHeaderOffset + 28);
    const dataStart = localHeaderOffset + 30 + localNameLen + localExtraLen;
    const compData = buf.subarray(dataStart, dataStart + compSize);

    let data;
    if (method === 0) {
      data = Buffer.from(compData);
    } else if (method === 8) {
      data = zlib.inflateRawSync(compData);
    } else {
      throw new Error(`Unsupported ZIP compression method ${method} for ${name}`);
    }

    if (data.length !== uncompSize) {
      throw new Error(`ZIP size mismatch for ${name}: got ${data.length}, expected ${uncompSize}`);
    }
    if (crc32(data) !== expectedCrc) {
      throw new Error(`ZIP CRC-32 mismatch for ${name}`);
    }
    files.set(name, data);
    cdOffset += 46 + nameLen + extraLen + commentLen;
  }

  return files;
}

// ---- Extension Packaging -------------------------------------------------------------------

export function collectExtensionFiles(extDir) {
  const collected = [];

  function walk(currentDir, relPrefix) {
    const entries = fs.readdirSync(currentDir, { withFileTypes: true });
    entries.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));

    for (const entry of entries) {
      if (entry.name.startsWith('.')) continue;
      if (relPrefix === '' && EXCLUDED_TOP_LEVEL.has(entry.name)) continue;

      const absPath = path.join(currentDir, entry.name);
      const relPath = relPrefix ? `${relPrefix}/${entry.name}` : entry.name;

      if (entry.isSymbolicLink()) {
        throw new Error(`Refusing to package symlink inside extension directory: ${relPath}`);
      }
      if (entry.isDirectory()) {
        walk(absPath, relPath);
      } else if (entry.isFile()) {
        if (entry.name.endsWith('.map')) continue;
        collected.push({ relPath, absPath });
      }
    }
  }

  walk(extDir, '');
  return collected;
}

/**
 * Packages both `suzaku-clipper-chrome.zip` (Chrome & Edge) and `suzaku-clipper-firefox.zip`
 * (Firefox AMO) into `outDir` and validates all manifest-referenced assets.
 */
export function packageExtensions({ extDir = DEFAULT_EXTENSION_DIR, outDir }) {
  if (!outDir) {
    throw new Error('--out <dir> is required');
  }
  const manifestPath = path.join(extDir, 'manifest.json');
  if (!fs.existsSync(manifestPath)) {
    throw new Error(`manifest.json not found in ${extDir}`);
  }
  const rawManifest = JSON.parse(fs.readFileSync(manifestPath, 'utf8'));
  const files = collectExtensionFiles(extDir);
  const nonManifestFiles = files.filter((f) => f.relPath !== 'manifest.json');
  const fileSet = new Set(nonManifestFiles.map((f) => f.relPath));

  fs.mkdirSync(outDir, { recursive: true });

  const buildOne = (target, zipName) => {
    const manifest = buildStoreManifest(rawManifest, target);
    for (const ref of listManifestReferencedFiles(manifest)) {
      if (!fileSet.has(ref)) {
        throw new Error(`${target} manifest references missing file: ${ref}`);
      }
    }

    const zipEntries = [
      { name: 'manifest.json', data: Buffer.from(`${JSON.stringify(manifest, null, 2)}\n`, 'utf8') },
      ...nonManifestFiles.map((f) => ({
        name: f.relPath,
        data: fs.readFileSync(f.absPath),
      })),
    ];
    const zipBuffer = createDeterministicZip(zipEntries);
    const zipPath = path.join(outDir, zipName);
    fs.writeFileSync(zipPath, zipBuffer);

    return {
      zipPath,
      zipName,
      manifest,
      fileCount: zipEntries.length,
      bytes: zipBuffer.length,
      sha256: crypto.createHash('sha256').update(zipBuffer).digest('hex'),
    };
  };

  const chrome = buildOne('chrome', CHROME_ZIP_NAME);
  const firefox = buildOne('firefox', FIREFOX_ZIP_NAME);

  return {
    version: rawManifest.version,
    chrome,
    firefox,
  };
}

// ---- Cryptographic Token Signing (Zero External Deps) --------------------------------------

export function base64UrlEncode(input) {
  const buf = Buffer.isBuffer(input) ? input : Buffer.from(input, 'utf8');
  return buf.toString('base64').replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/g, '');
}

/**
 * Mints a signed RS256 OAuth2 JWT assertion for a Google Service Account (Chrome Web Store v2).
 */
export function mintGoogleServiceAccountJwt(
  serviceAccount,
  { scope = CWS_OAUTH_SCOPE, nowSec = Math.floor(Date.now() / 1000), lifetimeSec = 3600 } = {},
) {
  if (!serviceAccount || typeof serviceAccount !== 'object') {
    throw new Error('Google Service Account credentials must be a JSON object');
  }
  if (typeof serviceAccount.client_email !== 'string' || !serviceAccount.client_email.includes('@')) {
    throw new Error('Google Service Account JSON is missing a valid client_email');
  }
  if (typeof serviceAccount.private_key !== 'string' || !serviceAccount.private_key.includes('PRIVATE KEY')) {
    throw new Error('Google Service Account JSON is missing a valid private_key');
  }

  const tokenUri = serviceAccount.token_uri || CWS_DEFAULT_TOKEN_URI;
  const header = { alg: 'RS256', typ: 'JWT' };
  if (serviceAccount.private_key_id) {
    header.kid = serviceAccount.private_key_id;
  }
  const payload = {
    iss: serviceAccount.client_email,
    scope,
    aud: tokenUri,
    iat: nowSec,
    exp: nowSec + lifetimeSec,
  };

  const signingInput = `${base64UrlEncode(JSON.stringify(header))}.${base64UrlEncode(JSON.stringify(payload))}`;
  const signer = crypto.createSign('RSA-SHA256');
  signer.update(signingInput);
  signer.end();
  const signature = signer.sign(serviceAccount.private_key);
  return `${signingInput}.${base64UrlEncode(signature)}`;
}

/**
 * Mints an HS256 JWT for Firefox Add-ons (AMO) API v5.
 */
export function mintAmoJwt({
  issuer,
  secret,
  nowSec = Math.floor(Date.now() / 1000),
  lifetimeSec = 240,
  jti = crypto.randomBytes(16).toString('hex'),
}) {
  if (typeof issuer !== 'string' || !issuer.trim()) {
    throw new Error('AMO_JWT_ISSUER must be a non-empty string');
  }
  if (typeof secret !== 'string' || !secret.trim()) {
    throw new Error('AMO_JWT_SECRET must be a non-empty string');
  }

  const boundedLifetime = Math.max(10, Math.min(300, lifetimeSec));
  const header = { alg: 'HS256', typ: 'JWT' };
  const payload = {
    iss: issuer,
    jti,
    iat: nowSec,
    exp: nowSec + boundedLifetime,
  };

  const signingInput = `${base64UrlEncode(JSON.stringify(header))}.${base64UrlEncode(JSON.stringify(payload))}`;
  const signature = crypto.createHmac('sha256', secret).update(signingInput).digest();
  return `${signingInput}.${base64UrlEncode(signature)}`;
}

// ---- Store Config & Dry-Run Planning -------------------------------------------------------

function loadChromeServiceAccount(env) {
  if (env.CWS_SA_JSON && env.CWS_SA_JSON.trim()) {
    let parsed;
    try {
      parsed = JSON.parse(env.CWS_SA_JSON);
    } catch {
      throw new Error('CWS_SA_JSON is not valid JSON');
    }
    return { serviceAccount: parsed, rawSecrets: [env.CWS_SA_JSON, parsed.private_key].filter(Boolean) };
  }
  if (env.CWS_SA_KEY_PATH && env.CWS_SA_KEY_PATH.trim()) {
    const raw = fs.readFileSync(env.CWS_SA_KEY_PATH.trim(), 'utf8');
    let parsed;
    try {
      parsed = JSON.parse(raw);
    } catch {
      throw new Error(`Service account key file at CWS_SA_KEY_PATH is not valid JSON`);
    }
    return { serviceAccount: parsed, rawSecrets: [raw, parsed.private_key].filter(Boolean) };
  }
  return null;
}

export function resolveStores(storeArg) {
  if (storeArg === 'all') return [...VALID_STORES];
  if (VALID_STORES.includes(storeArg)) return [storeArg];
  throw new Error(`Invalid --store value "${storeArg}". Expected one of: chrome, firefox, edge, all`);
}

export function buildStorePlan(store, { env = process.env, packages, submit = false }) {
  if (store === 'chrome') {
    const missingEnv = [];
    const publisherId = env.CWS_PUBLISHER_ID?.trim() || '';
    const itemId = env.CWS_ITEM_ID?.trim() || '';
    const hasSa = Boolean(env.CWS_SA_JSON?.trim() || env.CWS_SA_KEY_PATH?.trim());
    if (!publisherId) missingEnv.push('CWS_PUBLISHER_ID');
    if (!itemId) missingEnv.push('CWS_ITEM_ID');
    if (!hasSa) missingEnv.push('CWS_SA_JSON (or CWS_SA_KEY_PATH)');

    let credentialError = null;
    if (hasSa) {
      try {
        const loaded = loadChromeServiceAccount(env);
        if (!loaded?.serviceAccount?.client_email || !loaded?.serviceAccount?.private_key) {
          credentialError = 'Chrome service account JSON must contain client_email and private_key';
        }
      } catch (err) {
        credentialError = redactSecrets(err.message, [env.CWS_SA_JSON]);
      }
    }

    const pub = publisherId || '<CWS_PUBLISHER_ID>';
    const item = itemId || '<CWS_ITEM_ID>';
    const endpoints = [
      `POST ${CWS_DEFAULT_TOKEN_URI}`,
      `POST ${CWS_UPLOAD_ORIGIN}/upload/v2/publishers/${encodeURIComponent(pub)}/items/${encodeURIComponent(item)}:upload`,
      `GET ${CWS_API_ORIGIN}/v2/publishers/${encodeURIComponent(pub)}/items/${encodeURIComponent(item)}:fetchStatus`,
    ];
    if (submit) {
      endpoints.push(
        `POST ${CWS_API_ORIGIN}/v2/publishers/${encodeURIComponent(pub)}/items/${encodeURIComponent(item)}:publish`,
      );
    }

    return {
      store: 'chrome',
      package: packages.chrome,
      missingEnv,
      credentialError,
      endpoints,
      submit,
    };
  }

  if (store === 'firefox') {
    const missingEnv = [];
    if (!env.AMO_JWT_ISSUER?.trim()) missingEnv.push('AMO_JWT_ISSUER');
    if (!env.AMO_JWT_SECRET?.trim()) missingEnv.push('AMO_JWT_SECRET');

    const addonId = env.AMO_ADDON_ID?.trim() || packages.firefox.manifest.browser_specific_settings.gecko.id;
    const endpoints = [
      `POST ${AMO_API_ORIGIN}/api/v5/addons/upload/`,
      `GET ${AMO_API_ORIGIN}/api/v5/addons/upload/<upload_uuid>/`,
    ];
    if (submit) {
      endpoints.push(
        `POST ${AMO_API_ORIGIN}/api/v5/addons/addon/${encodeURIComponent(addonId)}/versions/`,
      );
    }

    return {
      store: 'firefox',
      package: packages.firefox,
      missingEnv,
      credentialError: null,
      endpoints,
      submit,
    };
  }

  if (store === 'edge') {
    const missingEnv = [];
    // EDGE_PRODUCT_ID is the Partner Center Product ID 128-bit GUID (not the 12-char Store ID or 32-char CRX ID).
    const productId = env.EDGE_PRODUCT_ID?.trim() || '';
    if (!productId) missingEnv.push('EDGE_PRODUCT_ID');
    if (!env.EDGE_CLIENT_ID?.trim()) missingEnv.push('EDGE_CLIENT_ID');
    if (!env.EDGE_API_KEY?.trim()) missingEnv.push('EDGE_API_KEY');

    const prod = productId || '<EDGE_PRODUCT_ID>';
    const endpoints = [
      `POST ${EDGE_API_ORIGIN}/v1/products/${encodeURIComponent(prod)}/submissions/draft/package`,
      `GET ${EDGE_API_ORIGIN}/v1/products/${encodeURIComponent(prod)}/submissions/draft/package/operations/<operation_id>`,
    ];
    if (submit) {
      endpoints.push(
        `POST ${EDGE_API_ORIGIN}/v1/products/${encodeURIComponent(prod)}/submissions`,
        `GET ${EDGE_API_ORIGIN}/v1/products/${encodeURIComponent(prod)}/submissions/operations/<operation_id>`,
      );
    }

    return {
      store: 'edge',
      package: packages.chrome,
      missingEnv,
      credentialError: null,
      endpoints,
      submit,
    };
  }

  throw new Error(`Unknown store: ${store}`);
}

// ---- HTTP Helpers --------------------------------------------------------------------------

async function readSafeText(res, secrets) {
  try {
    const text = await res.text();
    return redactSecrets(text.slice(0, 600), secrets);
  } catch {
    return '';
  }
}

async function defaultSleep(ms) {
  await new Promise((resolve) => setTimeout(resolve, ms));
}

function extractOperationId(locationHeader) {
  if (!locationHeader || typeof locationHeader !== 'string') {
    throw new Error('Edge API response is missing Location header with operation ID');
  }
  const trimmed = locationHeader.trim().replace(/\/+$/, '');
  const idx = trimmed.lastIndexOf('/');
  const opId = idx >= 0 ? trimmed.slice(idx + 1) : trimmed;
  if (!opId) {
    throw new Error('Edge API Location header did not contain an operation ID');
  }
  return opId;
}

// ---- Store API Implementations -------------------------------------------------------------

export async function publishChrome({
  zipPath,
  env = process.env,
  submit = false,
  fetchImpl = fetch,
  sleepImpl = defaultSleep,
  pollIntervalMs = DEFAULT_POLL_INTERVAL_MS,
  maxPollAttempts = DEFAULT_MAX_POLL_ATTEMPTS,
}) {
  const publisherId = env.CWS_PUBLISHER_ID?.trim();
  const itemId = env.CWS_ITEM_ID?.trim();
  const loaded = loadChromeServiceAccount(env);
  if (!publisherId || !itemId || !loaded) {
    throw new Error('Missing Chrome Web Store credentials (CWS_PUBLISHER_ID, CWS_ITEM_ID, CWS_SA_JSON/CWS_SA_KEY_PATH)');
  }

  const secrets = [...loaded.rawSecrets];
  const { serviceAccount } = loaded;
  const tokenUri = serviceAccount.token_uri || CWS_DEFAULT_TOKEN_URI;

  try {
    const assertion = mintGoogleServiceAccountJwt(serviceAccount);
    secrets.push(assertion);

    const tokenRes = await fetchImpl(tokenUri, {
      method: 'POST',
      headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
      body: new URLSearchParams({
        grant_type: 'urn:ietf:params:oauth:grant-type:jwt-bearer',
        assertion,
      }).toString(),
    });
    if (!tokenRes.ok) {
      const body = await readSafeText(tokenRes, secrets);
      throw new Error(`Chrome OAuth2 token exchange failed (${tokenRes.status}): ${body}`);
    }
    const tokenData = await tokenRes.json();
    const accessToken = tokenData?.access_token;
    if (!accessToken) {
      throw new Error('Chrome OAuth2 token response did not include access_token');
    }
    secrets.push(accessToken);

    const authHeaders = { Authorization: `Bearer ${accessToken}` };
    const zipBytes = fs.readFileSync(zipPath);
    const uploadUrl = `${CWS_UPLOAD_ORIGIN}/upload/v2/publishers/${encodeURIComponent(publisherId)}/items/${encodeURIComponent(itemId)}:upload`;
    const uploadRes = await fetchImpl(uploadUrl, {
      method: 'POST',
      headers: {
        ...authHeaders,
        'Content-Type': 'application/zip',
      },
      body: zipBytes,
    });
    if (!uploadRes.ok) {
      const body = await readSafeText(uploadRes, secrets);
      throw new Error(`Chrome Web Store upload failed (${uploadRes.status}): ${body}`);
    }
    const uploadResult = await uploadRes.json();
    let uploadState = uploadResult?.uploadState || 'UPLOAD_STATE_UNSPECIFIED';

    if (uploadState === 'FAILED' || uploadState === 'NOT_FOUND') {
      throw new Error(`Chrome Web Store upload entered terminal failure state: ${uploadState}`);
    }

    if (uploadState !== 'SUCCEEDED') {
      if (uploadState !== 'IN_PROGRESS' && uploadState !== 'UPLOAD_STATE_UNSPECIFIED') {
        throw new Error(`Chrome Web Store upload returned unexpected state: ${uploadState}`);
      }
      const statusUrl = `${CWS_API_ORIGIN}/v2/publishers/${encodeURIComponent(publisherId)}/items/${encodeURIComponent(itemId)}:fetchStatus`;
      for (let attempt = 0; attempt < maxPollAttempts; attempt++) {
        const statusRes = await fetchImpl(statusUrl, {
          method: 'GET',
          headers: authHeaders,
        });
        if (!statusRes.ok) {
          const body = await readSafeText(statusRes, secrets);
          throw new Error(`Chrome Web Store fetchStatus failed (${statusRes.status}): ${body}`);
        }
        const statusResult = await statusRes.json();
        uploadState = statusResult?.lastAsyncUploadState || statusResult?.uploadState || uploadState;
        if (uploadState === 'SUCCEEDED') break;
        if (uploadState === 'FAILED' || uploadState === 'NOT_FOUND') {
          throw new Error(`Chrome Web Store upload entered terminal failure state: ${uploadState}`);
        }
        if (attempt + 1 < maxPollAttempts) {
          await sleepImpl(pollIntervalMs);
        }
      }
    }
    if (uploadState !== 'SUCCEEDED') {
      throw new Error(`Chrome Web Store upload did not reach SUCCEEDED (last state: ${uploadState})`);
    }

    let publishResult = null;
    if (submit) {
      const publishUrl = `${CWS_API_ORIGIN}/v2/publishers/${encodeURIComponent(publisherId)}/items/${encodeURIComponent(itemId)}:publish`;
      const publishRes = await fetchImpl(publishUrl, {
        method: 'POST',
        headers: {
          ...authHeaders,
          'Content-Type': 'application/json',
        },
        body: JSON.stringify({}),
      });
      if (!publishRes.ok) {
        const body = await readSafeText(publishRes, secrets);
        throw new Error(`Chrome Web Store publish failed (${publishRes.status}): ${body}`);
      }
      publishResult = await publishRes.json();
    }

    return {
      store: 'chrome',
      uploaded: true,
      submitted: Boolean(submit),
      crxVersion: uploadResult?.crxVersion ?? null,
      uploadState,
      publishState: publishResult?.state ?? null,
    };
  } catch (err) {
    throw new Error(redactSecrets(err?.message || String(err), secrets));
  }
}

export async function publishFirefox({
  zipPath,
  manifest,
  env = process.env,
  submit = false,
  fetchImpl = fetch,
  sleepImpl = defaultSleep,
  pollIntervalMs = DEFAULT_POLL_INTERVAL_MS,
  maxPollAttempts = DEFAULT_MAX_POLL_ATTEMPTS,
}) {
  const issuer = env.AMO_JWT_ISSUER?.trim();
  const secret = env.AMO_JWT_SECRET?.trim();
  if (!issuer || !secret) {
    throw new Error('Missing Firefox AMO credentials (AMO_JWT_ISSUER, AMO_JWT_SECRET)');
  }

  const addonId = env.AMO_ADDON_ID?.trim() || manifest?.browser_specific_settings?.gecko?.id;
  if (!addonId) {
    throw new Error('Firefox AMO add-on ID not found in AMO_ADDON_ID or manifest');
  }
  const channel = env.AMO_CHANNEL?.trim() || 'listed';
  const secrets = [secret];

  const authHeader = () => {
    const token = mintAmoJwt({ issuer, secret });
    secrets.push(token);
    return { Authorization: `JWT ${token}` };
  };

  try {
    const zipBytes = fs.readFileSync(zipPath);
    const form = new FormData();
    form.set('channel', channel);
    form.set('upload', new Blob([zipBytes], { type: 'application/zip' }), path.basename(zipPath));

    const uploadRes = await fetchImpl(`${AMO_API_ORIGIN}/api/v5/addons/upload/`, {
      method: 'POST',
      headers: authHeader(),
      body: form,
    });
    if (!uploadRes.ok) {
      const body = await readSafeText(uploadRes, secrets);
      throw new Error(`Firefox AMO upload failed (${uploadRes.status}): ${body}`);
    }
    const uploadData = await uploadRes.json();
    const uuid = uploadData?.uuid;
    if (!uuid) {
      throw new Error('Firefox AMO upload response missing uuid');
    }

    let validation = uploadData;
    const pollUrl = `${AMO_API_ORIGIN}/api/v5/addons/upload/${encodeURIComponent(uuid)}/`;
    for (let attempt = 0; attempt < maxPollAttempts && !validation?.processed; attempt++) {
      if (attempt > 0) {
        await sleepImpl(pollIntervalMs);
      }
      const pollRes = await fetchImpl(pollUrl, {
        method: 'GET',
        headers: authHeader(),
      });
      if (!pollRes.ok) {
        const body = await readSafeText(pollRes, secrets);
        throw new Error(`Firefox AMO validation poll failed (${pollRes.status}): ${body}`);
      }
      validation = await pollRes.json();
    }

    if (!validation?.processed) {
      throw new Error(`Firefox AMO upload ${uuid} did not finish processing in time`);
    }
    if (!validation?.valid) {
      const summary = redactSecrets(JSON.stringify(validation?.validation ?? {}), secrets);
      throw new Error(`Firefox AMO validation failed for upload ${uuid}: ${summary}`);
    }

    let versionResult = null;
    if (submit) {
      const versionBody = { upload: uuid };
      if (env.AMO_LICENSE?.trim()) {
        versionBody.license = env.AMO_LICENSE.trim();
      }
      const versionUrl = `${AMO_API_ORIGIN}/api/v5/addons/addon/${encodeURIComponent(addonId)}/versions/`;
      const versionRes = await fetchImpl(versionUrl, {
        method: 'POST',
        headers: {
          ...authHeader(),
          'Content-Type': 'application/json',
        },
        body: JSON.stringify(versionBody),
      });
      if (!versionRes.ok) {
        const body = await readSafeText(versionRes, secrets);
        throw new Error(`Firefox AMO version submission failed (${versionRes.status}): ${body}`);
      }
      versionResult = await versionRes.json();
    }

    return {
      store: 'firefox',
      uploaded: true,
      submitted: Boolean(submit),
      uploadUuid: uuid,
      version: versionResult?.version ?? manifest?.version ?? null,
    };
  } catch (err) {
    throw new Error(redactSecrets(err?.message || String(err), secrets));
  }
}

export async function publishEdge({
  zipPath,
  env = process.env,
  submit = false,
  fetchImpl = fetch,
  sleepImpl = defaultSleep,
  pollIntervalMs = DEFAULT_POLL_INTERVAL_MS,
  maxPollAttempts = DEFAULT_MAX_POLL_ATTEMPTS,
}) {
  const productId = env.EDGE_PRODUCT_ID?.trim();
  const clientId = env.EDGE_CLIENT_ID?.trim();
  const apiKey = env.EDGE_API_KEY?.trim();
  if (!productId || !clientId || !apiKey) {
    throw new Error('Missing Microsoft Edge Add-ons credentials (EDGE_PRODUCT_ID, EDGE_CLIENT_ID, EDGE_API_KEY)');
  }

  const secrets = [apiKey];
  const authHeaders = {
    Authorization: `ApiKey ${apiKey}`,
    'X-ClientID': clientId,
  };

  const pollOperation = async (url, label) => {
    let lastStatus = 'InProgress';
    for (let attempt = 0; attempt < maxPollAttempts; attempt++) {
      const res = await fetchImpl(url, { method: 'GET', headers: authHeaders });
      if (!res.ok) {
        const body = await readSafeText(res, secrets);
        throw new Error(`Edge ${label} status poll failed (${res.status}): ${body}`);
      }
      const data = await res.json();
      lastStatus = data?.status || lastStatus;
      if (lastStatus === 'Succeeded') return data;
      if (lastStatus === 'Failed') {
        const detail = redactSecrets(JSON.stringify(data?.errors ?? data?.message ?? data), secrets);
        throw new Error(`Edge ${label} operation failed: ${detail}`);
      }
      if (attempt + 1 < maxPollAttempts) {
        await sleepImpl(pollIntervalMs);
      }
    }
    throw new Error(`Edge ${label} operation did not finish (last status: ${lastStatus})`);
  };

  try {
    const zipBytes = fs.readFileSync(zipPath);
    const uploadUrl = `${EDGE_API_ORIGIN}/v1/products/${encodeURIComponent(productId)}/submissions/draft/package`;
    const uploadRes = await fetchImpl(uploadUrl, {
      method: 'POST',
      headers: {
        ...authHeaders,
        'Content-Type': 'application/zip',
      },
      body: zipBytes,
    });
    if (!uploadRes.ok) {
      const body = await readSafeText(uploadRes, secrets);
      throw new Error(`Edge draft package upload failed (${uploadRes.status}): ${body}`);
    }
    const uploadOpId = extractOperationId(uploadRes.headers.get('location'));
    const uploadStatusUrl = `${EDGE_API_ORIGIN}/v1/products/${encodeURIComponent(productId)}/submissions/draft/package/operations/${encodeURIComponent(uploadOpId)}`;
    await pollOperation(uploadStatusUrl, 'package upload');

    let publishOpId = null;
    if (submit) {
      const submitUrl = `${EDGE_API_ORIGIN}/v1/products/${encodeURIComponent(productId)}/submissions`;
      const submitRes = await fetchImpl(submitUrl, {
        method: 'POST',
        headers: {
          ...authHeaders,
          'Content-Type': 'application/json',
        },
        body: JSON.stringify({
          notes: env.EDGE_SUBMISSION_NOTES?.trim() || 'Automated submission from Suzaku release pipeline.',
        }),
      });
      if (!submitRes.ok) {
        const body = await readSafeText(submitRes, secrets);
        throw new Error(`Edge review submission failed (${submitRes.status}): ${body}`);
      }
      publishOpId = extractOperationId(submitRes.headers.get('location'));
      const publishStatusUrl = `${EDGE_API_ORIGIN}/v1/products/${encodeURIComponent(productId)}/submissions/operations/${encodeURIComponent(publishOpId)}`;
      await pollOperation(publishStatusUrl, 'submission');
    }

    return {
      store: 'edge',
      uploaded: true,
      submitted: Boolean(submit),
      uploadOperationId: uploadOpId,
      publishOperationId: publishOpId,
    };
  } catch (err) {
    throw new Error(redactSecrets(err?.message || String(err), secrets));
  }
}

// ---- CLI -----------------------------------------------------------------------------------

export function collectStoreEnvSecrets(env = process.env) {
  const secrets = [];
  for (const [key, val] of Object.entries(env)) {
    if (typeof val !== 'string' || !val) continue;
    if (/^(CWS|AMO|EDGE)_/.test(key)) {
      secrets.push(val);
      if (key === 'CWS_SA_JSON') {
        try {
          const parsed = JSON.parse(val);
          if (typeof parsed?.private_key === 'string' && parsed.private_key) {
            secrets.push(parsed.private_key);
          }
        } catch {
          // Ignore malformed JSON; raw value is already queued for redaction.
        }
      }
    }
  }
  return secrets;
}

export function parseArgs(argv) {
  const opts = {
    mode: null,
    store: 'all',
    outDir: null,
    extDir: DEFAULT_EXTENSION_DIR,
    submit: false,
    help: false,
  };

  const setMode = (mode) => {
    if (opts.mode && opts.mode !== mode) {
      throw new Error(`Conflicting mode flags: --${opts.mode} and --${mode}`);
    }
    opts.mode = mode;
  };

  const readFlagValue = (flag, index) => {
    const val = argv[index + 1];
    if (val === undefined || val === '' || val.startsWith('-')) {
      throw new Error(`Missing value for ${flag}`);
    }
    return val;
  };

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === '--help' || arg === '-h') {
      opts.help = true;
    } else if (arg === '--package-only') {
      setMode('package-only');
    } else if (arg === '--dry-run') {
      setMode('dry-run');
    } else if (arg === '--publish') {
      setMode('publish');
    } else if (arg === '--submit') {
      opts.submit = true;
    } else if (arg === '--store') {
      opts.store = readFlagValue(arg, i);
      i++;
    } else if (arg === '--out') {
      opts.outDir = readFlagValue(arg, i);
      i++;
    } else if (arg === '--ext-dir') {
      opts.extDir = readFlagValue(arg, i);
      i++;
    } else {
      throw new Error(`Unknown argument: ${arg}`);
    }
  }

  return opts;
}

function usageText() {
  return [
    'Usage:',
    '  node scripts/publish_extensions.mjs --package-only --out <dir>',
    '  node scripts/publish_extensions.mjs --dry-run --store chrome|firefox|edge|all [--out <dir>] [--submit]',
    '  node scripts/publish_extensions.mjs --publish --store chrome|firefox|edge|all [--out <dir>] [--submit]',
    '',
    'Options:',
    '  --package-only        Package Chrome/Edge and Firefox zips locally (zero network calls)',
    '  --dry-run             Package, validate manifests & env vars, print target endpoints without uploading',
    '  --publish             Upload draft package to selected store(s)',
    '  --submit              Trigger store review submission (used with --publish or --dry-run)',
    '  --store <target>      chrome | firefox | edge | all (default: all)',
    '  --out <dir>           Output directory for packaged .zip archives (required with --package-only)',
    '  --ext-dir <dir>       Source extension directory (default: extensions/browser)',
  ].join('\n');
}

export async function runCli(argv, { env = process.env, fetchImpl = fetch, log = console.log, errLog = console.error } = {}) {
  const opts = parseArgs(argv);
  if (opts.help || !opts.mode) {
    log(usageText());
    return opts.help ? 0 : 2;
  }

  if (opts.mode === 'package-only' && !opts.outDir) {
    throw new Error('--package-only requires --out <dir>');
  }

  let tempDir = null;
  const outDir = opts.outDir || (tempDir = fs.mkdtempSync(path.join(os.tmpdir(), 'suzaku-ext-pkg-')));

  try {
    const packages = packageExtensions({ extDir: opts.extDir, outDir });
    log(
      `Packaged Suzaku Clipper v${packages.version}:\n` +
        `  - ${packages.chrome.zipName} (${packages.chrome.fileCount} files, ${packages.chrome.bytes} bytes, sha256=${packages.chrome.sha256})\n` +
        `  - ${packages.firefox.zipName} (${packages.firefox.fileCount} files, ${packages.firefox.bytes} bytes, sha256=${packages.firefox.sha256})`,
    );

    if (opts.mode === 'package-only') {
      return 0;
    }

    const stores = resolveStores(opts.store);
    const plans = stores.map((store) => buildStorePlan(store, { env, packages, submit: opts.submit }));

    let hasConfigError = false;
    for (const plan of plans) {
      log(`\n[${plan.store}] ${opts.mode === 'dry-run' ? 'DRY RUN' : 'PUBLISH'} (submit=${plan.submit})`);
      log(`  Archive: ${plan.package.zipName} (${plan.package.bytes} bytes)`);
      log('  Endpoints:');
      for (const ep of plan.endpoints) {
        log(`    ${ep}`);
      }
      if (plan.missingEnv.length > 0) {
        hasConfigError = true;
        errLog(`  Missing required env vars for ${plan.store}: ${plan.missingEnv.join(', ')}`);
      }
      if (plan.credentialError) {
        hasConfigError = true;
        errLog(`  Invalid credential configuration for ${plan.store}: ${plan.credentialError}`);
      }
    }

    if (hasConfigError) {
      return 1;
    }

    if (opts.mode === 'dry-run') {
      log('\nDry run complete: manifests, archives, and required credentials validated. No network calls made.');
      return 0;
    }

    for (const plan of plans) {
      let result;
      if (plan.store === 'chrome') {
        result = await publishChrome({ zipPath: plan.package.zipPath, env, submit: opts.submit, fetchImpl });
      } else if (plan.store === 'firefox') {
        result = await publishFirefox({
          zipPath: plan.package.zipPath,
          manifest: plan.package.manifest,
          env,
          submit: opts.submit,
          fetchImpl,
        });
      } else if (plan.store === 'edge') {
        result = await publishEdge({ zipPath: plan.package.zipPath, env, submit: opts.submit, fetchImpl });
      }
      log(`[${plan.store}] OK: ${JSON.stringify(result)}`);
    }

    return 0;
  } finally {
    if (tempDir) {
      fs.rmSync(tempDir, { recursive: true, force: true });
    }
  }
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === __filename;
if (isMain) {
  runCli(process.argv.slice(2))
    .then((code) => {
      process.exitCode = code;
    })
    .catch((err) => {
      console.error(redactSecrets(err?.message || String(err), collectStoreEnvSecrets(process.env)));
      process.exitCode = 1;
    });
}
