/**
 * Shared Suzaku Plugin Registry & Website Validation Helpers.
 *
 * Single source of truth imported by both the Node.js plugin registry builder
 * (`scripts/build_plugin_registry.mjs`) and browser website modules
 * (`website/src/plugins-directory.mjs`, `website/src/demo-ui.mjs`).
 *
 * Zero Node-only dependencies so GitHub Pages serves it directly as an ES module.
 */

export const MAX_URL_LENGTH = 512;

export const ALLOWED_CATEGORIES = Object.freeze([
  'AI & Tagging',
  'Media & Formats',
  'Workflow',
  'Themes & UI',
  'Integrations',
]);

export const ALLOWED_CAPABILITIES = Object.freeze([
  'ThemeOverride',
  'ToolbarAction',
  'InspectorPanel',
  'ContextMenu',
  'AutoTagger',
  'BatchMacro',
  'CommandHook',
  'WasmModule',
  'DeviceControl',
  'RunnerPanel',
]);

export const ALLOWED_PERMISSIONS = Object.freeze([
  'library:read',
  'library:write',
  'tags:write',
  'folders:write',
  'metadata:read',
  'metadata:write',
  'export:files',
  'clipboard:write',
  'theme:override',
  'ui:panel',
  'ui:toolbar',
  'network:local',
  'network:https',
  'process:exec',
  'wasm:sandbox',
]);

/** Built-in plugin IDs shipped inside Suzaku Desktop (empty: Suzaku ships zero bundled plugins). */
export const RESERVED_BUILTIN_IDS = Object.freeze([]);

const ID_REGEX = /^[a-z0-9][a-z0-9_-]{0,63}$/;
const REPO_SLUG_REGEX = /^[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+$/;
const BRANCH_REGEX = /^[A-Za-z0-9._][A-Za-z0-9._/-]{0,127}$/;
const LOOPBACK_HOSTS = new Set(['localhost', '127.0.0.1', '[::1]']);

export function escapeHtml(value) {
  return String(value ?? '')
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;');
}

export function isValidPluginId(id) {
  if (typeof id !== 'string') return false;
  return ID_REGEX.test(id);
}

export function isValidRepoSlug(repo) {
  if (typeof repo !== 'string' || repo.length < 3 || repo.length > 200) return false;
  if (!REPO_SLUG_REGEX.test(repo)) return false;
  const [owner, name] = repo.split('/');
  for (const seg of [owner, name]) {
    if (
      !seg ||
      seg === '.' ||
      seg === '..' ||
      seg.includes('..') ||
      seg.startsWith('.') ||
      seg.startsWith('-') ||
      seg.endsWith('.')
    ) {
      return false;
    }
  }
  if (name.toLowerCase().endsWith('.git')) return false;
  return true;
}

export const isValidGitHubRepo = isValidRepoSlug;

export function isSafeHttpsUrl(raw, maxLen = MAX_URL_LENGTH) {
  if (typeof raw !== 'string') return false;
  const trimmed = raw.trim();
  if (!trimmed || trimmed.length > maxLen) return false;
  if (/[\s\u0000-\u001f\u007f]/.test(trimmed)) return false;
  let parsed;
  try {
    parsed = new URL(trimmed);
  } catch {
    return false;
  }
  return (
    parsed.protocol === 'https:' &&
    Boolean(parsed.hostname) &&
    !parsed.username &&
    !parsed.password
  );
}

export function isSafeLocalFeedUrl(raw, maxLen = MAX_URL_LENGTH) {
  if (isSafeHttpsUrl(raw, maxLen)) return true;
  if (typeof raw !== 'string') return false;
  const trimmed = raw.trim();
  if (!trimmed || trimmed.length > maxLen) return false;
  if (/[\s\u0000-\u001f\u007f]/.test(trimmed)) return false;
  try {
    const parsed = new URL(trimmed);
    return (
      parsed.protocol === 'http:' &&
      LOOPBACK_HOSTS.has(parsed.hostname.toLowerCase()) &&
      !parsed.username &&
      !parsed.password
    );
  } catch {
    return false;
  }
}

export function safeGitHubRepoUrl(repo) {
  if (!isValidRepoSlug(repo)) return '';
  const candidate = `https://github.com/${repo}`;
  return isSafeHttpsUrl(candidate) ? candidate : '';
}

export function isSafeManifestPath(raw) {
  if (typeof raw !== 'string') return false;
  if (!raw || raw.length > 256) return false;
  if (raw.startsWith('/') || raw.startsWith('\\') || raw.includes('\\') || raw.includes(':')) {
    return false;
  }
  if (/[\u0000-\u001f\u007f\s]/.test(raw)) return false;
  if (!raw.toLowerCase().endsWith('.json')) return false;
  const segments = raw.split('/');
  return segments.every(
    (seg) =>
      seg.length > 0 &&
      seg !== '.' &&
      seg !== '..' &&
      /^[A-Za-z0-9._-]+$/.test(seg),
  );
}

export function isSafeBranchName(raw) {
  if (typeof raw !== 'string') return false;
  if (/[\s\u0000-\u001f\u007f]/.test(raw)) return false;
  if (!BRANCH_REGEX.test(raw)) return false;
  if (raw.includes('..') || raw.includes('//') || raw.endsWith('/') || raw.endsWith('.')) {
    return false;
  }
  const segments = raw.split('/');
  return segments.every(
    (seg) =>
      seg.length > 0 &&
      seg !== '.' &&
      seg !== '..' &&
      !seg.startsWith('-') &&
      !seg.startsWith('.'),
  );
}
