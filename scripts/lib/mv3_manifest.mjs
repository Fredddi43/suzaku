/**
 * Shared Manifest V3 validation, safe relative path verification, manifest transformation,
 * and referenced-asset enumeration used by both browser store packaging
 * (`scripts/publish_extensions.mjs`) and Safari Web Extension resource syncing
 * (`scripts/sync_safari_extension_resources.mjs`).
 *
 * Zero external dependencies — Node.js built-ins only.
 */

import path from 'node:path';

export const MV3_MANIFEST_TARGETS = Object.freeze(['chrome', 'firefox', 'safari']);

/**
 * Validates that a relative path contains no traversal (`..`, `.`), backslashes,
 * empty segments, or leading slash / drive root.
 */
export function assertSafeRelativePath(relPath, label = 'Path') {
  if (typeof relPath !== 'string' || !relPath.trim()) {
    throw new Error(`${label} must be a non-empty relative path`);
  }
  if (path.isAbsolute(relPath) || relPath.startsWith('/') || relPath.includes('\\')) {
    throw new Error(`${label} must be a safe POSIX relative path (got ${JSON.stringify(relPath)})`);
  }
  const segments = relPath.split('/');
  if (segments.some((seg) => seg === '' || seg === '.' || seg === '..')) {
    throw new Error(`${label} contains unsafe path segment (got ${JSON.stringify(relPath)})`);
  }
}

/**
 * Validates core MV3 manifest invariants (`manifest_version === 3`, non-empty `name`,
 * Chrome/Firefox/Safari-compatible numeric `version`).
 */
export function validateMv3Manifest(rawManifest) {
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
}

/**
 * Validates and deep-clones an MV3 manifest without mutating the source object.
 */
export function cloneValidatedMv3Manifest(rawManifest) {
  validateMv3Manifest(rawManifest);
  return structuredClone(rawManifest);
}

/**
 * Builds a clean target-specific MV3 manifest without mutating the source object.
 * - `chrome` (Chrome & Edge): strips `background.scripts` and `browser_specific_settings`.
 * - `firefox` (AMO): strips `background.service_worker` and `minimum_chrome_version`.
 * - `safari` (Safari Web Extension): strips `minimum_chrome_version`,
 *   `browser_specific_settings`, and `background.scripts`, and requires
 *   `background: { service_worker, type: "module" }`.
 */
export function transformMv3Manifest(rawManifest, target) {
  const manifest = cloneValidatedMv3Manifest(rawManifest);

  if (target === 'chrome') {
    if (manifest.background && typeof manifest.background === 'object' && !Array.isArray(manifest.background)) {
      delete manifest.background.scripts;
    }
    delete manifest.browser_specific_settings;

    if (typeof manifest.background?.service_worker !== 'string' || !manifest.background.service_worker.trim()) {
      throw new Error('Chrome/Edge manifest requires background.service_worker');
    }
    return manifest;
  }

  // The unpacked manifest targets Chromium, where access to all HTTP pages
  // suppresses the extension Origin on local reads. Preserve the existing
  // automatic HTTP content scripts and loopback grants in the other packages.
  if (target === 'firefox' || target === 'safari') {
    const collector = manifest.content_scripts?.find(cs => cs.js?.includes('content.js'));
    if (collector && !collector.matches.includes('http://*/*')) {
      collector.matches.unshift('http://*/*');
    }
    manifest.host_permissions ??= ['http://127.0.0.1/*', 'http://localhost/*'];
  }

  if (target === 'firefox') {
    if (manifest.background && typeof manifest.background === 'object' && !Array.isArray(manifest.background)) {
      delete manifest.background.service_worker;
    }
    delete manifest.minimum_chrome_version;

    if (!Array.isArray(manifest.background?.scripts) || manifest.background.scripts.length === 0) {
      throw new Error('Firefox manifest requires non-empty background.scripts');
    }
    if (
      typeof manifest.browser_specific_settings?.gecko?.id !== 'string' ||
      !manifest.browser_specific_settings.gecko.id.trim()
    ) {
      throw new Error('Firefox manifest requires browser_specific_settings.gecko.id');
    }
    return manifest;
  }

  if (target === 'safari') {
    delete manifest.minimum_chrome_version;
    delete manifest.browser_specific_settings;

    if (!manifest.background || typeof manifest.background !== 'object' || Array.isArray(manifest.background)) {
      throw new Error('Safari MV3 manifest requires a background object');
    }
    delete manifest.background.scripts;

    if (typeof manifest.background.service_worker !== 'string' || !manifest.background.service_worker.trim()) {
      throw new Error('Safari MV3 manifest requires background.service_worker');
    }
    if (manifest.background.type !== 'module') {
      throw new Error(`Safari MV3 manifest requires background.type === "module" (got ${manifest.background.type})`);
    }
    return manifest;
  }

  throw new Error(`Unsupported manifest target: ${target}`);
}

/**
 * Lists all sorted, deduplicated relative file paths referenced by an MV3 manifest.
 */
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

/**
 * Validates that every file referenced by `manifest` is a safe POSIX relative path
 * and exists in `availableFileSet`.
 */
export function assertManifestReferencesExist(manifest, availableFileSet, targetLabel = 'manifest') {
  for (const ref of listManifestReferencedFiles(manifest)) {
    assertSafeRelativePath(ref, 'Manifest referenced file');
    if (!availableFileSet.has(ref)) {
      throw new Error(`${targetLabel} references missing file: ${ref}`);
    }
  }
}
