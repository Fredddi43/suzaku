/**
 * Unit & integration tests for the Suzaku Community Plugin Registry:
 * - Schema & security validation (offline)
 * - Path traversal, symlink, reserved ID, and duplicate ID rejection
 * - Offline PluginSourceCatalog JSON generation
 * - Mocked GitHub API & raw manifest SHA-256 enrichment + graceful fallback
 * - Website directory search, category filter, sort, deep-link, and escaping logic
 *
 * Run with: node --test scripts/test_plugin_registry.mjs
 */

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';

import {
  DEFAULT_REGISTRY_DIR,
  MAX_CATALOG_BYTES,
  buildCatalog,
  computeSha256Hex,
  fetchBoundedWithTimeout,
  isSafeBranchName,
  isValidGitHubRepo,
  isValidPluginId,
  main as runRegistryCli,
  mergeGitHubMetadata,
  normalizeReleaseVersion,
  readBoundedResponseBytes,
  syncHtmlEmbeddedFallback,
  validateEntry,
  validateRegistryDir,
} from './build_plugin_registry.mjs';

import {
  CATEGORIES,
  DEFAULT_SOURCE_URL,
  buildDeepLink,
  escapeHtml,
  filterAndSortPlugins,
  getCategoryCounts,
  isSafeHttpsUrl,
  isSafeLocalFeedUrl,
  isValidRepoSlug,
  normalizeCatalog,
  resolveSourceFeedUrl,
  safeGitHubRepoUrl,
} from '../website/src/plugins-directory.mjs';

function makeValidEntry(overrides = {}) {
  return {
    id: 'sample-plugin',
    repo: 'example-org/suzaku-sample-plugin',
    name: 'Sample Plugin',
    summary: 'Adds clean sample reference tooling to Suzaku Desktop.',
    category: 'Workflow',
    tags: ['sample', 'workflow'],
    capabilities: ['ToolbarAction', 'WasmModule'],
    permissions: ['library:read', 'wasm:sandbox'],
    author: 'Example Author',
    version: '1.0.0',
    homepage: 'https://github.com/example-org/suzaku-sample-plugin',
    manifestPath: 'plugin.json',
    branch: 'main',
    license: 'MIT',
    updatedAt: '2026-12-20T00:00:00Z',
    ...overrides,
  };
}

function withTempDir(fn) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'suzaku-registry-test-'));
  try {
    return fn(dir);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

test('seeded registry/plugins directory passes offline validation', () => {
  const res = validateRegistryDir(DEFAULT_REGISTRY_DIR);
  assert.equal(res.valid, true, `Expected valid registry, got errors: ${res.errors.join('; ')}`);
  assert.equal(res.entries.length, 14, `Expected all 14 real suzaku-plugins entries, got ${res.entries.length}`);

  const ids = new Set(res.entries.map((e) => e.id));
  assert.equal(ids.size, res.entries.length, 'Plugin IDs must be unique');
  for (const required of [
    'batch-curation-macros',
    'batch-tag-cleanup',
    'catppuccin-mocha-theme',
    'color-mood-filters',
    'comfyui-prompt-extractor',
    'comfyui-prompt-tagger',
    'curation-sprint',
    'funscript',
    'library-stats-exporter',
    'nord-arctic-theme',
    'quick-triage-macros',
    'solarized-studio-theme',
    'tokyo-night-theme',
    'wd3-auto-tagger',
  ]) {
    assert.ok(ids.has(required), `Expected real plugin "${required}" to be indexed`);
  }
  for (const removed of [
    'ai-caption-helper',
    'batch-watermarker',
    'color-harmony-theme',
    'creative-app-bridge',
    'eagle-bridge-sync',
    'exif-inspector-pro',
    'library-migration-helper',
    'obs-reference-overlay',
    'palette-exporter',
  ]) {
    assert.equal(ids.has(removed), false, `Obsolete placeholder "${removed}" must not be indexed`);
  }
});

test('validateEntry rejects invalid IDs, path traversal, and filename mismatch while allowing unbundled official IDs', () => {
  const badIds = [
    '',
    'UPPERCASE',
    '-leading-dash',
    '.leading-dot',
    'trailing-dot.',
    'org.my-plugin',
    'foo..bar',
    '../escape',
    'dir/sub',
    'a'.repeat(65),
  ];
  for (const id of badIds) {
    assert.equal(isValidPluginId(id), false, `Expected isValidPluginId("${id}") to be false`);
    const errs = validateEntry(makeValidEntry({ id }));
    assert.ok(errs.length > 0, `Expected id "${id}" to be rejected`);
  }
  assert.equal(isValidPluginId('valid_plugin-01'), true);

  // Previously bundled official plugins are unbundled and allowed in the registry
  for (const officialId of ['wd3-auto-tagger', 'funscript', 'comfyui-prompt-extractor', 'batch-curation-macros']) {
    const errs = validateEntry(makeValidEntry({ id: officialId }), `${officialId}.json`);
    assert.deepEqual(errs, [], `Expected unbundled official plugin id "${officialId}" to be valid`);
  }

  // Filename mismatch
  const mismatchErrs = validateEntry(makeValidEntry({ id: 'sample-plugin' }), 'other-name.json');
  assert.ok(mismatchErrs.some((e) => e.includes('must match id')));
});

test('validateEntry rejects unsafe URLs, manifest paths, repos, unknown keys, and bad enums', () => {
  assert.ok(validateEntry(makeValidEntry({ repo: 'no-slash' })).length > 0);
  assert.ok(validateEntry(makeValidEntry({ repo: 'a/b/c' })).length > 0);
  assert.ok(validateEntry(makeValidEntry({ repo: '../evil' })).length > 0);
  assert.ok(validateEntry(makeValidEntry({ repo: '-owner/repo' })).length > 0);
  assert.ok(validateEntry(makeValidEntry({ repo: '.owner/repo' })).length > 0);
  assert.ok(validateEntry(makeValidEntry({ repo: 'owner/.repo' })).length > 0);
  assert.ok(validateEntry(makeValidEntry({ repo: 'owner/foo..bar' })).length > 0);
  assert.ok(validateEntry(makeValidEntry({ repo: 'owner/repo.git' })).length > 0);

  assert.equal(isValidGitHubRepo('Fredddi43/suzaku-plugins'), true);
  assert.equal(isValidGitHubRepo('owner/repo.git'), false);
  assert.equal(isValidGitHubRepo('.hidden/repo'), false);
  assert.equal(isValidGitHubRepo('owner/foo..bar'), false);

  assert.ok(validateEntry(makeValidEntry({ homepage: 'http://insecure.example' })).length > 0);
  assert.ok(validateEntry(makeValidEntry({ homepage: 'javascript:alert(1)' })).length > 0);
  assert.ok(validateEntry(makeValidEntry({ homepage: 'https://user:pass@example.com' })).length > 0);

  assert.ok(validateEntry(makeValidEntry({ manifestPath: '/abs/plugin.json' })).length > 0);
  assert.ok(validateEntry(makeValidEntry({ manifestPath: '../plugin.json' })).length > 0);
  assert.ok(validateEntry(makeValidEntry({ manifestPath: 'sub\\plugin.json' })).length > 0);
  assert.ok(validateEntry(makeValidEntry({ manifestPath: 'plugin.txt' })).length > 0);

  assert.ok(validateEntry(makeValidEntry({ branch: '../main' })).length > 0);
  assert.ok(validateEntry(makeValidEntry({ branch: '-dash' })).length > 0);
  assert.equal(isSafeBranchName('main'), true);
  assert.equal(isSafeBranchName('release/v1.0'), true);
  assert.equal(isSafeBranchName('foo/./bar'), false);
  assert.equal(isSafeBranchName('foo/-bar'), false);
  assert.equal(isSafeBranchName('foo/.hidden'), false);
  assert.equal(isSafeBranchName('main\n'), false);

  assert.equal(normalizeReleaseVersion('v1.2.3'), '1.2.3');
  assert.equal(normalizeReleaseVersion('1.2.3-rc.1'), '1.2.3-rc.1');
  assert.equal(normalizeReleaseVersion('v1.2.3\ninjected'), null);
  assert.equal(normalizeReleaseVersion('v1.2.3\r\n'), null);
  assert.equal(normalizeReleaseVersion('v1.2.3\x00'), null);
  assert.equal(normalizeReleaseVersion('v1.2.3 beta'), null);

  assert.ok(validateEntry(makeValidEntry({ category: 'Unknown Category' })).length > 0);
  assert.ok(validateEntry(makeValidEntry({ capabilities: ['FakeCapability'] })).length > 0);
  assert.ok(validateEntry(makeValidEntry({ permissions: ['root:all'] })).length > 0);
  assert.ok(validateEntry(makeValidEntry({ tags: ['dup', 'dup'] })).length > 0);
  assert.ok(validateEntry(makeValidEntry({ unexpectedField: true })).length > 0);
});

test('validateRegistryDir rejects duplicate IDs, non-JSON files, and symlinks', () => {
  withTempDir((dir) => {
    const a = makeValidEntry({ id: 'alpha-tool' });
    const b = makeValidEntry({ id: 'alpha-tool', name: 'Duplicate Alpha' });
    fs.writeFileSync(path.join(dir, 'alpha-tool.json'), JSON.stringify(a));
    fs.writeFileSync(path.join(dir, 'alpha-dup.json'), JSON.stringify(b));
    fs.writeFileSync(path.join(dir, 'notes.txt'), 'not allowed');
    fs.symlinkSync(path.join(dir, 'alpha-tool.json'), path.join(dir, 'linked.json'));

    const res = validateRegistryDir(dir);
    assert.equal(res.valid, false);
    assert.ok(res.errors.some((e) => e.includes('duplicate plugin id')));
    assert.ok(res.errors.some((e) => e.includes('only .json submission files')));
    assert.ok(res.errors.some((e) => e.includes('symlinks are not allowed')));
  });
});

test('offline buildCatalog produces a valid Suzaku PluginSourceCatalog JSON', async () => {
  const generatedAt = '2026-12-24T00:00:00.000Z';
  const { catalog, serialized } = await buildCatalog({
    registryDir: DEFAULT_REGISTRY_DIR,
    fetchGitHub: false,
    generatedAt,
  });

  assert.equal(catalog.version, 1);
  assert.equal(catalog.name, 'Suzaku Community Registry');
  assert.equal(catalog.generatedAt, generatedAt);
  assert.ok(catalog.homepage.startsWith('https://'));
  assert.ok(Buffer.byteLength(serialized, 'utf8') < MAX_CATALOG_BYTES);
  assert.ok(catalog.plugins.length >= 6);

  for (const plugin of catalog.plugins) {
    assert.ok(plugin.id);
    assert.ok(plugin.name);
    assert.ok(plugin.version);
    assert.ok(plugin.manifestUrl.startsWith('https://raw.githubusercontent.com/'));
    assert.equal(plugin.manifest_url, plugin.manifestUrl);
    // Offline build must omit sha256 rather than writing an invalid empty string
    assert.equal(plugin.sha256, undefined);
    assert.ok(CATEGORIES.includes(plugin.category));
  }
});

test('mocked GitHub fetch enriches metadata, computes SHA-256, caches monorepo calls, and handles fallbacks', async () => {
  await withTempDir(async (dir) => {
    const pluginA = makeValidEntry({
      id: 'mono-one',
      repo: 'acme/suzaku-kit',
      manifestPath: 'plugins/one/plugin.json',
      version: '0.1.0',
      license: undefined,
    });
    const pluginB = makeValidEntry({
      id: 'mono-two',
      repo: 'acme/suzaku-kit',
      manifestPath: 'plugins/two/plugin.json',
      version: '0.2.0',
    });
    const pluginRateLimited = makeValidEntry({
      id: 'rate-limited',
      repo: 'busy/plugin',
      version: '1.3.0',
    });
    const pluginMismatch = makeValidEntry({
      id: 'mismatch-manifest',
      repo: 'spoof/plugin',
      version: '0.5.0',
    });

    for (const p of [pluginA, pluginB, pluginRateLimited, pluginMismatch]) {
      fs.writeFileSync(path.join(dir, `${p.id}.json`), JSON.stringify(p));
    }

    const manifestOneRaw = JSON.stringify({
      id: 'mono-one',
      name: 'Mono One',
      version: '1.4.0',
      author: 'Acme Studio',
      description: 'Manifest description',
    });
    const manifestTwoRaw = JSON.stringify({
      id: 'mono-two',
      name: 'Mono Two',
      version: '1.4.0',
    });
    const mismatchRaw = JSON.stringify({
      id: 'wrong-id',
      name: 'Spoofed',
      version: '9.9.9',
    });

    const calledUrls = [];
    const mockFetch = async (url) => {
      calledUrls.push(url);
      if (url === 'https://api.github.com/repos/acme/suzaku-kit') {
        return new Response(
          JSON.stringify({
            stargazers_count: 142,
            default_branch: 'trunk',
            pushed_at: '2026-12-23T12:34:56Z',
            license: { spdx_id: 'Apache-2.0' },
            owner: { login: 'acme' },
          }),
          { status: 200 },
        );
      }
      if (url === 'https://api.github.com/repos/acme/suzaku-kit/releases/latest') {
        return new Response(
          JSON.stringify({
            tag_name: 'v1.5.2',
            published_at: '2026-12-24T01:00:00Z',
          }),
          { status: 200 },
        );
      }
      if (url === 'https://raw.githubusercontent.com/acme/suzaku-kit/trunk/plugins/one/plugin.json') {
        return new Response(manifestOneRaw, { status: 200 });
      }
      if (url === 'https://raw.githubusercontent.com/acme/suzaku-kit/trunk/plugins/two/plugin.json') {
        return new Response(manifestTwoRaw, { status: 200 });
      }
      if (url === 'https://api.github.com/repos/busy/plugin') {
        return new Response('rate limit exceeded', { status: 429 });
      }
      if (url === 'https://raw.githubusercontent.com/busy/plugin/main/plugin.json') {
        return new Response('not found', { status: 404 });
      }
      if (url === 'https://api.github.com/repos/spoof/plugin') {
        return new Response(JSON.stringify({ stargazers_count: 5, default_branch: 'main' }), {
          status: 200,
        });
      }
      if (url === 'https://api.github.com/repos/spoof/plugin/releases/latest') {
        return new Response('not found', { status: 404 });
      }
      if (url === 'https://raw.githubusercontent.com/spoof/plugin/main/plugin.json') {
        return new Response(mismatchRaw, { status: 200 });
      }
      return new Response('not found', { status: 404 });
    };

    const warnings = [];
    const { catalog } = await buildCatalog({
      registryDir: dir,
      fetchGitHub: true,
      fetchImpl: mockFetch,
      generatedAt: '2026-12-24T02:00:00.000Z',
      onWarning: (msg) => warnings.push(msg),
    });

    // Repo API for acme/suzaku-kit should only be called once despite 2 plugins sharing it
    const repoApiHits = calledUrls.filter(
      (u) => u === 'https://api.github.com/repos/acme/suzaku-kit',
    );
    assert.equal(repoApiHits.length, 1);

    const byId = Object.fromEntries(catalog.plugins.map((p) => [p.id, p]));

    assert.equal(byId['mono-one'].stars, 142);
    assert.equal(byId['mono-one'].version, '1.5.2');
    assert.equal(byId['mono-one'].license, 'Apache-2.0');
    assert.equal(byId['mono-one'].updatedAt, '2026-12-24T01:00:00.000Z');
    assert.equal(
      byId['mono-one'].manifestUrl,
      'https://raw.githubusercontent.com/acme/suzaku-kit/trunk/plugins/one/plugin.json',
    );
    assert.equal(byId['mono-one'].sha256, computeSha256Hex(Buffer.from(manifestOneRaw, 'utf8')));

    assert.equal(byId['mono-two'].stars, 142);
    assert.equal(byId['mono-two'].sha256, computeSha256Hex(Buffer.from(manifestTwoRaw, 'utf8')));

    // Graceful rate-limit fallback keeps submission metadata
    assert.equal(byId['rate-limited'].version, '1.3.0');
    assert.equal(byId['rate-limited'].stars, 0);
    assert.equal(byId['rate-limited'].sha256, undefined);
    assert.ok(warnings.some((w) => w.includes('rate-limited')));

    // Mismatched manifest id must not overwrite version or produce a sha256
    assert.equal(byId['mismatch-manifest'].version, '0.5.0');
    assert.equal(byId['mismatch-manifest'].sha256, undefined);
    assert.ok(warnings.some((w) => w.includes('mismatched id')));
  });
});

test('mergeGitHubMetadata rejects unsafe homepage and preserves omitted updatedAt', () => {
  const entry = makeValidEntry({ homepage: undefined, updatedAt: undefined });
  const merged = mergeGitHubMetadata(
    entry,
    {
      repoMeta: { homepage: 'javascript:alert(1)', stargazers_count: 10 },
    },
    '2026-12-24T00:00:00.000Z',
  );
  assert.equal(merged.homepage, `https://github.com/${entry.repo}`);
  assert.equal(merged.updatedAt, undefined, 'Missing updatedAt must not be overwritten with generatedAt');
});

test('readBoundedResponseBytes enforces Content-Length and streaming size caps', async () => {
  // Content-Length early rejection
  const clRes = new Response('short', {
    status: 200,
    headers: { 'content-length': '2048' },
  });
  const clOut = await readBoundedResponseBytes(clRes, 1024);
  assert.equal(clOut.ok, false);
  assert.equal(clOut.reason, 'size-limit');

  // Streaming chunked rejection without Content-Length
  let pulls = 0;
  const stream = new ReadableStream({
    pull(controller) {
      pulls += 1;
      controller.enqueue(new Uint8Array(64));
      if (pulls >= 10) controller.close();
    },
  });
  const streamRes = new Response(stream, { status: 200 });
  const streamOut = await readBoundedResponseBytes(streamRes, 100);
  assert.equal(streamOut.ok, false);
  assert.equal(streamOut.reason, 'size-limit');
  assert.ok(pulls < 10, `Expected streaming reader to abort early, pulled ${pulls} chunks`);
});

test('fetchGitHubMetadataForEntry rejects responses redirected off allowed GitHub origins', async () => {
  await withTempDir(async (dir) => {
    const entry = makeValidEntry({ id: 'redirect-test', repo: 'acme/redirect-repo', updatedAt: undefined });
    fs.writeFileSync(path.join(dir, `${entry.id}.json`), JSON.stringify(entry));

    const mockFetch = async () => {
      const res = new Response(JSON.stringify({ id: 'redirect-test', version: '9.9.9', stargazers_count: 999 }), {
        status: 200,
      });
      Object.defineProperty(res, 'url', { value: 'https://evil.example/hijacked.json' });
      return res;
    };

    const warnings = [];
    const { catalog } = await buildCatalog({
      registryDir: dir,
      fetchGitHub: true,
      fetchImpl: mockFetch,
      generatedAt: '2026-12-24T00:00:00.000Z',
      onWarning: (w) => warnings.push(w),
    });

    assert.equal(catalog.plugins[0].stars, 0);
    assert.equal(catalog.plugins[0].version, '1.0.0');
    assert.equal(catalog.plugins[0].sha256, undefined);
    assert.equal(catalog.plugins[0].updatedAt, undefined);
    assert.ok(warnings.some((w) => w.includes('redirected off')));
  });
});

test('fetchBoundedWithTimeout aborts a stalled body stream within timeoutMs', async () => {
  let streamCancelled = false;
  const stalledFetch = async () => {
    const stream = new ReadableStream({
      start(controller) {
        controller.enqueue(new Uint8Array([123])); // initial chunk, then stalls indefinitely
      },
      pull() {
        return new Promise(() => {});
      },
      cancel() {
        streamCancelled = true;
      },
    });
    return new Response(stream, { status: 200 });
  };

  const startedAt = Date.now();
  await assert.rejects(
    () =>
      fetchBoundedWithTimeout(stalledFetch, 'https://raw.githubusercontent.com/acme/repo/main/plugin.json', {
        timeoutMs: 60,
        maxBytes: 1024,
        expectedOriginPrefix: 'https://raw.githubusercontent.com/',
      }),
    /timed out/i,
  );
  const elapsedMs = Date.now() - startedAt;
  assert.ok(elapsedMs < 1000, `Expected stalled stream to abort quickly, took ${elapsedMs}ms`);
  assert.equal(streamCancelled, true, 'Expected stalled stream reader to be cancelled on timeout');
});

test('CLI --sync-html fails loudly when target file or marker is missing', async () => {
  await withTempDir(async (dir) => {
    const outPath = path.join(dir, 'out.json');
    const missingHtml = path.join(dir, 'does-not-exist.html');
    await assert.rejects(
      () =>
        runRegistryCli([
          '--build',
          '--offline',
          '--out',
          outPath,
          '--sync-html',
          missingHtml,
        ]),
      /Failed to sync embedded fallback JSON/,
    );

    const noMarkerHtml = path.join(dir, 'no-marker.html');
    fs.writeFileSync(noMarkerHtml, '<html><body>No fallback script here</body></html>');
    await assert.rejects(
      () =>
        runRegistryCli([
          '--build',
          '--offline',
          '--out',
          outPath,
          '--sync-html',
          noMarkerHtml,
        ]),
      /Failed to sync embedded fallback JSON/,
    );
  });
});

test('syncHtmlEmbeddedFallback escapes script closing tags safely', () => {
  withTempDir((dir) => {
    const htmlPath = path.join(dir, 'plugins.html');
    fs.writeFileSync(
      htmlPath,
      '<html><body><script id="plugins-source-fallback" type="application/json">{}</script></body></html>',
    );
    const synced = syncHtmlEmbeddedFallback(htmlPath, {
      version: 1,
      name: 'Test </script><script>alert(1)</script>',
      plugins: [],
    });
    assert.equal(synced, true);
    const out = fs.readFileSync(htmlPath, 'utf8');
    assert.ok(!out.includes('</script><script>alert(1)'));
    assert.ok(out.includes('\\u003c/script>'));
  });
});

test('website directory search, category filter, sort, counts, deep-link, and escaping work correctly', () => {
  const catalog = normalizeCatalog({
    version: 1,
    name: 'Test Catalog',
    generatedAt: '2026-12-24T00:00:00Z',
    plugins: [
      {
        id: 'zeta-theme',
        name: 'Zeta Darkroom Theme',
        version: '1.0.0',
        description: 'Minimal neutral darkroom colors.',
        author: 'Studio A',
        repo: 'org/zeta',
        category: 'Themes & UI',
        tags: ['theme', 'darkroom'],
        capabilities: ['ThemeOverride'],
        permissions: ['theme:override'],
        stars: 12,
        updatedAt: '2026-12-20T00:00:00Z',
        manifest_url: 'https://raw.githubusercontent.com/org/zeta/main/plugin.json',
        featured: false,
        verified: true,
      },
      {
        id: 'alpha-wasm',
        name: 'Alpha Palette Exporter',
        version: '2.0.0',
        description: 'Exports perceptual OKLab swatches.',
        author: 'Studio B',
        repo: 'org/alpha',
        category: 'Media & Formats',
        tags: ['oklab', 'palette'],
        capabilities: ['WasmModule', 'ToolbarAction'],
        permissions: ['library:read', 'export:files'],
        stars: 95,
        updatedAt: '2026-12-23T00:00:00Z',
        manifestUrl: 'https://raw.githubusercontent.com/org/alpha/main/plugin.json',
        featured: true,
        verified: true,
      },
      {
        id: 'beta-ai',
        name: 'Beta AI Captioner',
        version: '1.2.0',
        description: 'Local Ollama caption generator.',
        author: 'Community Dev',
        repo: 'dev/beta-ai',
        category: 'AI & Tagging',
        tags: ['ollama', 'captions'],
        capabilities: ['AutoTagger'],
        permissions: ['network:local'],
        stars: 40,
        updatedAt: '2026-12-24T00:00:00Z',
        manifestUrl: 'https://raw.githubusercontent.com/dev/beta-ai/main/plugin.json',
        featured: false,
        verified: false,
      },
    ],
  });

  // Normalized manifestUrl from snake_case manifest_url
  assert.equal(
    catalog.plugins[0].manifestUrl,
    'https://raw.githubusercontent.com/org/zeta/main/plugin.json',
  );

  // Featured sort: featured -> verified -> stars -> name
  const featured = filterAndSortPlugins(catalog.plugins, { sort: 'featured' });
  assert.deepEqual(
    featured.map((p) => p.id),
    ['alpha-wasm', 'zeta-theme', 'beta-ai'],
  );

  // Stars sort
  const byStars = filterAndSortPlugins(catalog.plugins, { sort: 'stars' });
  assert.deepEqual(
    byStars.map((p) => p.id),
    ['alpha-wasm', 'beta-ai', 'zeta-theme'],
  );

  // Recently updated sort
  const byUpdated = filterAndSortPlugins(catalog.plugins, { sort: 'updated' });
  assert.deepEqual(
    byUpdated.map((p) => p.id),
    ['beta-ai', 'alpha-wasm', 'zeta-theme'],
  );

  // A–Z sort
  const byAz = filterAndSortPlugins(catalog.plugins, { sort: 'az' });
  assert.deepEqual(
    byAz.map((p) => p.id),
    ['alpha-wasm', 'beta-ai', 'zeta-theme'],
  );

  // Category filter
  const aiOnly = filterAndSortPlugins(catalog.plugins, { category: 'AI & Tagging' });
  assert.deepEqual(
    aiOnly.map((p) => p.id),
    ['beta-ai'],
  );

  // Multi-token search across tags, capability labels, and permissions
  const wasmSearch = filterAndSortPlugins(catalog.plugins, { query: 'wasm oklab' });
  assert.deepEqual(
    wasmSearch.map((p) => p.id),
    ['alpha-wasm'],
  );

  const permSearch = filterAndSortPlugins(catalog.plugins, { query: 'network:local' });
  assert.deepEqual(
    permSearch.map((p) => p.id),
    ['beta-ai'],
  );

  // Category counts reflect current search query
  const counts = getCategoryCounts(catalog.plugins, 'ollama');
  assert.equal(counts.All, 1);
  assert.equal(counts['AI & Tagging'], 1);
  assert.equal(counts['Media & Formats'], 0);

  // Strict HTTPS-only external link validation, credential rejection & 512-char length cap
  assert.equal(isSafeHttpsUrl('https://github.com/Fredddi43/suzaku'), true);
  assert.equal(isSafeHttpsUrl(`https://example.com/${'a'.repeat(500)}`), false);
  assert.equal(isSafeHttpsUrl('http://example.com/plugins-source.json'), false);
  assert.equal(isSafeHttpsUrl('http://127.0.0.1:8080/plugins-source.json'), false);
  assert.equal(isSafeHttpsUrl('https://user:pass@example.com/plugin.json'), false);
  assert.equal(isSafeHttpsUrl('javascript:alert(1)'), false);

  // Local feed helper allows loopback http:// ONLY for local dev, rejecting non-loopback http:// and credentials
  assert.equal(isSafeLocalFeedUrl('https://example.com/plugins-source.json'), true);
  assert.equal(isSafeLocalFeedUrl('http://127.0.0.1:8080/plugins-source.json'), true);
  assert.equal(isSafeLocalFeedUrl('http://localhost:8080/plugins-source.json'), true);
  assert.equal(isSafeLocalFeedUrl('http://example.com/plugins-source.json'), false);
  assert.equal(isSafeLocalFeedUrl('http://user:pass@127.0.0.1:8080/plugins-source.json'), false);
  assert.equal(isSafeLocalFeedUrl('https://user:pass@example.com/plugins-source.json'), false);

  // Repo slug validation in browser directory
  assert.equal(isValidRepoSlug('Fredddi43/suzaku-plugins'), true);
  assert.equal(safeGitHubRepoUrl('Fredddi43/suzaku-plugins'), 'https://github.com/Fredddi43/suzaku-plugins');
  assert.equal(safeGitHubRepoUrl('evil/repo.git'), '');
  assert.equal(safeGitHubRepoUrl('../evil'), '');
  assert.equal(safeGitHubRepoUrl('user:pass@evil.com/repo'), '');

  // Deep-link generation and unsafe URL sanitization
  assert.equal(
    buildDeepLink('https://example.com/plugins-source.json'),
    'suzaku://add-plugin-source?url=https%3A%2F%2Fexample.com%2Fplugins-source.json',
  );
  assert.equal(
    buildDeepLink('http://example.com/plugins-source.json'),
    `suzaku://add-plugin-source?url=${encodeURIComponent(DEFAULT_SOURCE_URL)}`,
  );
  assert.equal(
    buildDeepLink('https://user:pass@example.com/plugins-source.json'),
    `suzaku://add-plugin-source?url=${encodeURIComponent(DEFAULT_SOURCE_URL)}`,
  );
  assert.equal(
    buildDeepLink('javascript:alert(1)'),
    `suzaku://add-plugin-source?url=${encodeURIComponent(DEFAULT_SOURCE_URL)}`,
  );

  // Source feed URL resolution for https, loopback http, external http, and file://
  assert.equal(
    resolveSourceFeedUrl({ protocol: 'https:', href: 'https://example.org/app/plugins.html' }),
    'https://example.org/app/plugins-source.json',
  );
  assert.equal(
    resolveSourceFeedUrl({ protocol: 'http:', href: 'http://127.0.0.1:4173/plugins.html' }),
    'http://127.0.0.1:4173/plugins-source.json',
  );
  assert.equal(
    resolveSourceFeedUrl({ protocol: 'http:', href: 'http://insecure.example/plugins.html' }),
    DEFAULT_SOURCE_URL,
  );
  assert.equal(
    resolveSourceFeedUrl({ protocol: 'file:', href: 'file:///tmp/plugins.html' }),
    DEFAULT_SOURCE_URL,
  );

  // XSS HTML escaping
  assert.equal(
    escapeHtml(`<img src="x" onerror='alert(1)'> &`),
    '&lt;img src=&quot;x&quot; onerror=&#39;alert(1)&#39;&gt; &amp;',
  );
});
