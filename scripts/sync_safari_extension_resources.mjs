#!/usr/bin/env node
/**
 * Deterministically syncs clean Safari Manifest V3 web resources from `extensions/browser/`
 * into an Xcode Safari Web Extension bundle's resources directory
 * (`${TARGET_BUILD_DIR}/${UNLOCALIZED_RESOURCES_FOLDER_PATH}`).
 *
 * Strips Chrome/Firefox-only manifest keys (`minimum_chrome_version`,
 * `browser_specific_settings`, and `background.scripts`) while keeping
 * `background: { "service_worker": "background.js", "type": "module" }`.
 *
 * Safely leaves Xcode-managed bundle files (`Info.plist`, `PrivacyInfo.xcprivacy`,
 * executable binaries, `_CodeSignature`, `embedded.mobileprovision`, etc.) untouched
 * in the output directory.
 *
 * Zero external dependencies — Node.js 20+ built-ins only.
 *
 * Usage:
 *   node scripts/sync_safari_extension_resources.mjs --out <dir> [--source <dir>]
 */

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import {
  assertManifestReferencesExist,
  assertSafeRelativePath,
  listManifestReferencedFiles,
  transformMv3Manifest,
} from './lib/mv3_manifest.mjs';

export { assertSafeRelativePath, listManifestReferencedFiles };

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);

export const REPO_ROOT = path.resolve(__dirname, '..');
export const DEFAULT_SOURCE_DIR = path.join(REPO_ROOT, 'extensions', 'browser');

export const ROOT_FILES = Object.freeze([
  'popup.html',
  'tokens.css',
  'popup.css',
  'popup.js',
  'content.js',
  'background.js',
]);

export const SYNCED_SUBDIRS = Object.freeze([
  { dir: 'lib', ext: '.js' },
  { dir: 'icons', ext: '.png' },
]);

function lstatOrNull(targetPath) {
  try {
    return fs.lstatSync(targetPath);
  } catch (err) {
    if (err && typeof err === 'object' && 'code' in err && err.code === 'ENOENT') {
      return null;
    }
    throw err;
  }
}

function assertNotSymlink(targetPath, label) {
  const stat = lstatOrNull(targetPath);
  if (stat && stat.isSymbolicLink()) {
    throw new Error(`Refusing to follow symlink for ${label}: ${targetPath}`);
  }
  return stat;
}

/**
 * Builds a clean Safari MV3 manifest object without mutating the source manifest.
 * Strips Chrome/Firefox-only keys (`minimum_chrome_version`, `browser_specific_settings`,
 * `background.scripts`) and enforces `background: { service_worker, type: "module" }`.
 */
export function buildSafariManifest(rawManifest) {
  return transformMv3Manifest(rawManifest, 'safari');
}

/**
 * Collects the sorted list of relative file paths to copy from `sourceDir`
 * (excluding `manifest.json`, which is generated via `buildSafariManifest`).
 * Explicitly rejects any symlinks in `sourceDir`.
 */
export function collectExtensionResources(sourceDir) {
  const srcStat = assertNotSymlink(sourceDir, 'extension source directory');
  if (!srcStat || !srcStat.isDirectory()) {
    throw new Error(`Extension source directory does not exist: ${sourceDir}`);
  }

  const files = [];

  for (const rel of ROOT_FILES) {
    assertSafeRelativePath(rel, 'Root resource');
    const abs = path.join(sourceDir, rel);
    const stat = assertNotSymlink(abs, `source resource ${rel}`);
    if (!stat || !stat.isFile()) {
      throw new Error(`Required extension resource missing: ${abs}`);
    }
    files.push(rel);
  }

  for (const { dir, ext } of SYNCED_SUBDIRS) {
    assertSafeRelativePath(dir, 'Resource subdirectory');
    const absDir = path.join(sourceDir, dir);
    const dirStat = assertNotSymlink(absDir, `source directory ${dir}`);
    if (!dirStat || !dirStat.isDirectory()) {
      throw new Error(`Required extension resource directory missing: ${absDir}`);
    }
    const entries = [];
    for (const entry of fs.readdirSync(absDir, { withFileTypes: true })) {
      if (entry.isSymbolicLink()) {
        throw new Error(`Refusing to copy symlink in extension source: ${path.join(absDir, entry.name)}`);
      }
      if (entry.isFile() && !entry.name.startsWith('.') && entry.name.endsWith(ext)) {
        entries.push(`${dir}/${entry.name}`);
      }
    }
    entries.sort();
    if (entries.length === 0) {
      throw new Error(`No ${ext} files found in ${absDir}`);
    }
    files.push(...entries);
  }

  return files.sort();
}

/**
 * Syncs clean Safari MV3 web resources from `sourceDir` into `outDir`.
 * Returns `{ outDir, manifest, files }`.
 */
export function syncSafariExtensionResources({ sourceDir = DEFAULT_SOURCE_DIR, outDir }) {
  if (!outDir || typeof outDir !== 'string') {
    throw new Error('Output directory (--out) is required');
  }

  const manifestPath = path.join(sourceDir, 'manifest.json');
  const manifestStat = assertNotSymlink(manifestPath, 'source manifest.json');
  if (!manifestStat || !manifestStat.isFile()) {
    throw new Error(`Source manifest.json not found: ${manifestPath}`);
  }
  const rawManifest = JSON.parse(fs.readFileSync(manifestPath, 'utf8'));
  const safariManifest = buildSafariManifest(rawManifest);
  const resourceFiles = collectExtensionResources(sourceDir);
  const resourceSet = new Set(resourceFiles);

  assertManifestReferencesExist(safariManifest, resourceSet, 'Safari manifest');

  const outStat = assertNotSymlink(outDir, 'output directory');
  if (outStat && !outStat.isDirectory()) {
    throw new Error(`Output path is not a directory: ${outDir}`);
  }
  fs.mkdirSync(outDir, { recursive: true });

  // Clean stale files only inside managed subdirectories (`lib/`, `icons/`),
  // never touching Xcode-managed files in `outDir` (Info.plist, PrivacyInfo.xcprivacy, etc.).
  for (const { dir } of SYNCED_SUBDIRS) {
    const targetSubdir = path.join(outDir, dir);
    const subdirStat = assertNotSymlink(targetSubdir, `output subdirectory ${dir}`);
    if (subdirStat && !subdirStat.isDirectory()) {
      throw new Error(`Output subdirectory path is not a directory: ${targetSubdir}`);
    }
    fs.mkdirSync(targetSubdir, { recursive: true });
    const expectedNames = new Set(
      resourceFiles
        .filter((f) => f.startsWith(`${dir}/`))
        .map((f) => f.slice(dir.length + 1)),
    );
    for (const existing of fs.readdirSync(targetSubdir, { withFileTypes: true })) {
      const existingPath = path.join(targetSubdir, existing.name);
      if (existing.isSymbolicLink()) {
        throw new Error(`Refusing to touch symlink in output subdirectory: ${existingPath}`);
      }
      if (!expectedNames.has(existing.name)) {
        fs.rmSync(existingPath, { recursive: true, force: true });
      }
    }
  }

  for (const rel of resourceFiles) {
    const src = path.join(sourceDir, rel);
    const dst = path.join(outDir, rel);
    const dstStat = assertNotSymlink(dst, `output file ${rel}`);
    if (dstStat && dstStat.isDirectory()) {
      throw new Error(`Output file target is a directory: ${dst}`);
    }
    fs.mkdirSync(path.dirname(dst), { recursive: true });
    fs.copyFileSync(src, dst);
  }

  const outManifestPath = path.join(outDir, 'manifest.json');
  const outManifestStat = assertNotSymlink(outManifestPath, 'output manifest.json');
  if (outManifestStat && outManifestStat.isDirectory()) {
    throw new Error(`Output manifest.json target is a directory: ${outManifestPath}`);
  }
  fs.writeFileSync(outManifestPath, `${JSON.stringify(safariManifest, null, 2)}\n`, 'utf8');

  return {
    outDir,
    manifest: safariManifest,
    files: ['manifest.json', ...resourceFiles].sort(),
  };
}

/**
 * Resolves the Xcode environment fallback path (`TARGET_BUILD_DIR` + `UNLOCALIZED_RESOURCES_FOLDER_PATH`)
 * and verifies that the resolved path cannot escape `TARGET_BUILD_DIR`.
 */
export function resolveXcodeResourcesOutDir(env = process.env) {
  const buildDir = env.TARGET_BUILD_DIR;
  const relResPath = env.UNLOCALIZED_RESOURCES_FOLDER_PATH;
  if (!buildDir || !relResPath) {
    return '';
  }
  assertSafeRelativePath(relResPath, 'UNLOCALIZED_RESOURCES_FOLDER_PATH');
  const resolvedBase = path.resolve(buildDir);
  const resolvedOut = path.resolve(resolvedBase, relResPath);
  if (resolvedOut !== resolvedBase && !resolvedOut.startsWith(`${resolvedBase}${path.sep}`)) {
    throw new Error(
      `UNLOCALIZED_RESOURCES_FOLDER_PATH escapes TARGET_BUILD_DIR: ${JSON.stringify(relResPath)}`,
    );
  }
  return resolvedOut;
}

function parseArgs(argv, env = process.env) {
  let sourceDir = DEFAULT_SOURCE_DIR;
  let outDir = '';
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === '--source') {
      if (i + 1 >= argv.length) throw new Error('--source requires a path');
      sourceDir = path.resolve(argv[++i]);
    } else if (arg === '--out') {
      if (i + 1 >= argv.length) throw new Error('--out requires a path');
      outDir = path.resolve(argv[++i]);
    } else if (arg === '-h' || arg === '--help') {
      console.log('Usage: node scripts/sync_safari_extension_resources.mjs --out <dir> [--source <dir>]');
      process.exit(0);
    } else {
      throw new Error(`Unknown argument: ${arg}`);
    }
  }

  if (!outDir) {
    outDir = resolveXcodeResourcesOutDir(env);
  }
  if (!outDir) {
    throw new Error('--out <dir> is required (or set TARGET_BUILD_DIR and UNLOCALIZED_RESOURCES_FOLDER_PATH)');
  }
  return { sourceDir, outDir };
}

function isMainModule() {
  if (!process.argv[1]) return false;
  const resolvedArgv = path.resolve(process.argv[1]);
  if (resolvedArgv === __filename) return true;
  try {
    return fs.realpathSync(resolvedArgv) === fs.realpathSync(__filename);
  } catch {
    return false;
  }
}

if (isMainModule()) {
  try {
    const { sourceDir, outDir } = parseArgs(process.argv.slice(2));
    const result = syncSafariExtensionResources({ sourceDir, outDir });
    console.log(
      `Synced ${result.files.length} Safari Web Extension resource(s) to ${result.outDir}`,
    );
  } catch (err) {
    console.error(`ERROR: ${err instanceof Error ? err.message : String(err)}`);
    process.exit(1);
  }
}
