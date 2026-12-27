import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import {
  DEFAULT_SOURCE_DIR,
  REPO_ROOT,
  assertSafeRelativePath,
  buildSafariManifest,
  listManifestReferencedFiles,
  resolveXcodeResourcesOutDir,
  syncSafariExtensionResources,
} from './sync_safari_extension_resources.mjs';
import {
  assertSafeRelativePath as sharedAssertSafeRelativePath,
  listManifestReferencedFiles as sharedListManifestReferencedFiles,
  transformMv3Manifest,
} from './lib/mv3_manifest.mjs';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const SYNC_SCRIPT = path.join(__dirname, 'sync_safari_extension_resources.mjs');

function makeTempDir() {
  return fs.mkdtempSync(path.join(os.tmpdir(), 'suzaku-safari-sync-'));
}

function copySourceTree(destDir) {
  fs.mkdirSync(path.join(destDir, 'lib'), { recursive: true });
  fs.mkdirSync(path.join(destDir, 'icons'), { recursive: true });
  fs.copyFileSync(path.join(DEFAULT_SOURCE_DIR, 'manifest.json'), path.join(destDir, 'manifest.json'));
  for (const f of ['popup.html', 'tokens.css', 'popup.css', 'popup.js', 'content.js', 'background.js']) {
    fs.copyFileSync(path.join(DEFAULT_SOURCE_DIR, f), path.join(destDir, f));
  }
  for (const sub of ['lib', 'icons']) {
    for (const name of fs.readdirSync(path.join(DEFAULT_SOURCE_DIR, sub))) {
      fs.copyFileSync(path.join(DEFAULT_SOURCE_DIR, sub, name), path.join(destDir, sub, name));
    }
  }
}

test('buildSafariManifest strips Chrome/Firefox-only keys and keeps service_worker module', () => {
  const raw = JSON.parse(fs.readFileSync(path.join(DEFAULT_SOURCE_DIR, 'manifest.json'), 'utf8'));
  const rawBefore = JSON.stringify(raw);
  const safari = buildSafariManifest(raw);

  // Source manifest object is not mutated
  assert.equal(JSON.stringify(raw), rawBefore);

  assert.equal(safari.manifest_version, 3);
  assert.equal(safari.name, 'Suzaku Clipper');
  assert.equal(safari.minimum_chrome_version, undefined);
  assert.equal(safari.browser_specific_settings, undefined);
  assert.deepEqual(safari.background, {
    service_worker: 'background.js',
    type: 'module',
  });
  assert.equal('scripts' in safari.background, false);
  assert.equal('minimum_chrome_version' in safari, false);
  assert.equal('browser_specific_settings' in safari, false);
});

test('syncSafariExtensionResources packages clean Safari MV3 files and preserves Xcode bundle files', () => {
  const outDir = makeTempDir();
  try {
    // Pre-populate Xcode-managed files that must NOT be deleted or modified
    fs.writeFileSync(path.join(outDir, 'Info.plist'), '<plist/>', 'utf8');
    fs.writeFileSync(path.join(outDir, 'PrivacyInfo.xcprivacy'), '<plist/>', 'utf8');
    fs.writeFileSync(path.join(outDir, 'embedded.mobileprovision'), 'profile-bytes', 'utf8');
    fs.writeFileSync(path.join(outDir, 'SuzakuSafari'), Buffer.from([0xcf, 0xfa, 0xed, 0xfe]));
    fs.mkdirSync(path.join(outDir, '_CodeSignature'), { recursive: true });
    fs.writeFileSync(path.join(outDir, '_CodeSignature', 'CodeResources'), '<plist/>', 'utf8');

    // Pre-populate a stale file inside lib/ that SHOULD be cleaned
    fs.mkdirSync(path.join(outDir, 'lib'), { recursive: true });
    fs.writeFileSync(path.join(outDir, 'lib', 'stale-old-file.js'), '// stale', 'utf8');

    const result = syncSafariExtensionResources({ outDir });

    // Xcode-managed files and signing artifacts preserved
    assert.equal(fs.readFileSync(path.join(outDir, 'Info.plist'), 'utf8'), '<plist/>');
    assert.equal(fs.readFileSync(path.join(outDir, 'PrivacyInfo.xcprivacy'), 'utf8'), '<plist/>');
    assert.equal(fs.readFileSync(path.join(outDir, 'embedded.mobileprovision'), 'utf8'), 'profile-bytes');
    assert.deepEqual(fs.readFileSync(path.join(outDir, 'SuzakuSafari')), Buffer.from([0xcf, 0xfa, 0xed, 0xfe]));
    assert.equal(fs.readFileSync(path.join(outDir, '_CodeSignature', 'CodeResources'), 'utf8'), '<plist/>');

    // Stale lib file removed
    assert.equal(fs.existsSync(path.join(outDir, 'lib', 'stale-old-file.js')), false);

    // Non-runtime files excluded
    for (const excluded of ['tests', 'package.json', 'README.md', 'node_modules']) {
      assert.equal(fs.existsSync(path.join(outDir, excluded)), false, `${excluded} must not be copied`);
    }

    // Required files present
    for (const expected of [
      'manifest.json',
      'popup.html',
      'tokens.css',
      'popup.css',
      'popup.js',
      'content.js',
      'background.js',
      'lib/client.js',
      'lib/theme-tokens.js',
      'lib/popup-a11y.js',
      'lib/webext.js',
      'lib/suzaku-core.js',
      'icons/icon-16.png',
      'icons/icon-32.png',
      'icons/icon-48.png',
      'icons/icon-128.png',
    ]) {
      assert.equal(fs.existsSync(path.join(outDir, expected)), true, `missing ${expected}`);
    }

    // Written manifest.json has zero Chrome/Firefox-only keys and all referenced files exist
    const writtenManifest = JSON.parse(fs.readFileSync(path.join(outDir, 'manifest.json'), 'utf8'));
    assert.equal('minimum_chrome_version' in writtenManifest, false);
    assert.equal('browser_specific_settings' in writtenManifest, false);
    assert.deepEqual(writtenManifest.background, {
      service_worker: 'background.js',
      type: 'module',
    });
    for (const ref of listManifestReferencedFiles(writtenManifest)) {
      assert.equal(fs.existsSync(path.join(outDir, ref)), true, `referenced file missing: ${ref}`);
    }
    assert.ok(result.files.includes('manifest.json'));
  } finally {
    fs.rmSync(outDir, { recursive: true, force: true });
  }
});

test('CLI supports Xcode TARGET_BUILD_DIR + UNLOCALIZED_RESOURCES_FOLDER_PATH environment fallback', () => {
  const buildDir = makeTempDir();
  try {
    const relResPath = 'SuzakuSafari.appex';
    const stdout = execFileSync(process.execPath, [SYNC_SCRIPT], {
      env: {
        ...process.env,
        TARGET_BUILD_DIR: buildDir,
        UNLOCALIZED_RESOURCES_FOLDER_PATH: relResPath,
      },
      encoding: 'utf8',
    });
    assert.match(stdout, /Synced \d+ Safari Web Extension resource\(s\)/);
    const manifest = JSON.parse(
      fs.readFileSync(path.join(buildDir, relResPath, 'manifest.json'), 'utf8'),
    );
    assert.equal(manifest.manifest_version, 3);
    assert.equal('minimum_chrome_version' in manifest, false);
    assert.equal('browser_specific_settings' in manifest, false);
    assert.deepEqual(manifest.background, {
      service_worker: 'background.js',
      type: 'module',
    });
  } finally {
    fs.rmSync(buildDir, { recursive: true, force: true });
  }
});

test('CLI executes when invoked through a symlinked parent path (macOS /tmp -> /private/tmp regression)', () => {
  const tmpDir = makeTempDir();
  try {
    const symlinkRepo = path.join(tmpDir, 'repo-link');
    fs.symlinkSync(REPO_ROOT, symlinkRepo, 'dir');
    const outDir = path.join(tmpDir, 'out');
    const symlinkedScript = path.join(symlinkRepo, 'scripts', 'sync_safari_extension_resources.mjs');

    const stdout = execFileSync(process.execPath, [symlinkedScript, '--out', outDir], {
      encoding: 'utf8',
    });
    assert.match(stdout, /Synced \d+ Safari Web Extension resource\(s\)/);
    assert.equal(fs.existsSync(path.join(outDir, 'manifest.json')), true);
    assert.equal(fs.existsSync(path.join(outDir, 'background.js')), true);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test('syncSafariExtensionResources rejects symlinks in sourceDir and outDir', () => {
  const tmpDir = makeTempDir();
  try {
    const decoyFile = path.join(tmpDir, 'decoy.txt');
    const decoyDir = path.join(tmpDir, 'decoy-dir');
    fs.writeFileSync(decoyFile, 'decoy', 'utf8');
    fs.mkdirSync(decoyDir, { recursive: true });

    // 1. Source manifest.json symlink
    const srcManifestLink = path.join(tmpDir, 'src-manifest-link');
    copySourceTree(srcManifestLink);
    fs.unlinkSync(path.join(srcManifestLink, 'manifest.json'));
    fs.symlinkSync(decoyFile, path.join(srcManifestLink, 'manifest.json'));
    assert.throws(
      () => syncSafariExtensionResources({ sourceDir: srcManifestLink, outDir: path.join(tmpDir, 'out-1') }),
      /symlink/i,
    );

    // 2. Source ROOT_FILES symlink (background.js)
    const srcRootLink = path.join(tmpDir, 'src-root-link');
    copySourceTree(srcRootLink);
    fs.unlinkSync(path.join(srcRootLink, 'background.js'));
    fs.symlinkSync(decoyFile, path.join(srcRootLink, 'background.js'));
    assert.throws(
      () => syncSafariExtensionResources({ sourceDir: srcRootLink, outDir: path.join(tmpDir, 'out-2') }),
      /symlink/i,
    );

    // 3. Source subdir symlink (lib/)
    const srcSubdirLink = path.join(tmpDir, 'src-subdir-link');
    copySourceTree(srcSubdirLink);
    fs.rmSync(path.join(srcSubdirLink, 'lib'), { recursive: true, force: true });
    fs.symlinkSync(decoyDir, path.join(srcSubdirLink, 'lib'), 'dir');
    assert.throws(
      () => syncSafariExtensionResources({ sourceDir: srcSubdirLink, outDir: path.join(tmpDir, 'out-3') }),
      /symlink/i,
    );

    // 4. Source entry symlink inside lib/ (must reject, not silently skip)
    const srcEntryLink = path.join(tmpDir, 'src-entry-link');
    copySourceTree(srcEntryLink);
    fs.symlinkSync(decoyFile, path.join(srcEntryLink, 'lib', 'evil.js'));
    assert.throws(
      () => syncSafariExtensionResources({ sourceDir: srcEntryLink, outDir: path.join(tmpDir, 'out-4') }),
      /symlink/i,
    );

    // 5. Destination targetSubdir symlink (outDir/lib)
    const outSubdirLink = path.join(tmpDir, 'out-subdir-link');
    fs.mkdirSync(outSubdirLink, { recursive: true });
    fs.symlinkSync(decoyDir, path.join(outSubdirLink, 'lib'), 'dir');
    assert.throws(
      () => syncSafariExtensionResources({ outDir: outSubdirLink }),
      /symlink/i,
    );

    // 6. Destination output file symlink (outDir/background.js)
    const outFileLink = path.join(tmpDir, 'out-file-link');
    fs.mkdirSync(outFileLink, { recursive: true });
    fs.symlinkSync(decoyFile, path.join(outFileLink, 'background.js'));
    assert.throws(
      () => syncSafariExtensionResources({ outDir: outFileLink }),
      /symlink/i,
    );

    // 7. Destination output manifest.json symlink
    const outManifestLink = path.join(tmpDir, 'out-manifest-link');
    fs.mkdirSync(outManifestLink, { recursive: true });
    fs.symlinkSync(decoyFile, path.join(outManifestLink, 'manifest.json'));
    assert.throws(
      () => syncSafariExtensionResources({ outDir: outManifestLink }),
      /symlink/i,
    );
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test('rejects path traversal, absolute paths, and backslashes in env and manifest paths', () => {
  const tmpDir = makeTempDir();
  try {
    for (const badRel of ['../escape', 'foo/../../escape', '/etc/passwd', 'foo\\bar', 'foo//bar', './foo']) {
      assert.throws(
        () =>
          resolveXcodeResourcesOutDir({
            TARGET_BUILD_DIR: tmpDir,
            UNLOCALIZED_RESOURCES_FOLDER_PATH: badRel,
          }),
        /unsafe|relative/i,
        `expected rejection for UNLOCALIZED_RESOURCES_FOLDER_PATH=${badRel}`,
      );
    }

    // Manifest referencing traversal path
    const badSrc = path.join(tmpDir, 'bad-manifest-src');
    copySourceTree(badSrc);
    const manifest = JSON.parse(fs.readFileSync(path.join(badSrc, 'manifest.json'), 'utf8'));
    manifest.action.default_popup = '../secret.html';
    fs.writeFileSync(path.join(badSrc, 'manifest.json'), JSON.stringify(manifest), 'utf8');
    assert.throws(
      () => syncSafariExtensionResources({ sourceDir: badSrc, outDir: path.join(tmpDir, 'out') }),
      /unsafe/i,
    );
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test('buildSafariManifest rejects invalid manifests', () => {
  assert.throws(() => buildSafariManifest(null), /JSON object/);
  assert.throws(() => buildSafariManifest({ manifest_version: 2 }), /manifest_version 3/);
  assert.throws(
    () =>
      buildSafariManifest({
        manifest_version: 3,
        name: 'Test',
        version: '0.1.0',
        background: { scripts: ['background.js'], type: 'module' },
      }),
    /service_worker/,
  );

  // Reuses the shared MV3 manifest helper rather than duplicating logic
  assert.equal(listManifestReferencedFiles, sharedListManifestReferencedFiles);
  assert.equal(assertSafeRelativePath, sharedAssertSafeRelativePath);
  const raw = JSON.parse(fs.readFileSync(path.join(DEFAULT_SOURCE_DIR, 'manifest.json'), 'utf8'));
  assert.deepEqual(buildSafariManifest(raw), transformMv3Manifest(raw, 'safari'));
});
