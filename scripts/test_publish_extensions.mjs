import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';

import {
  CHROME_ZIP_NAME,
  DEFAULT_EXTENSION_DIR,
  FIREFOX_ZIP_NAME,
  assertSafeRelativePath,
  buildStoreManifest,
  collectStoreEnvSecrets,
  createDeterministicZip,
  listManifestReferencedFiles,
  mintAmoJwt,
  mintGoogleServiceAccountJwt,
  packageExtensions,
  parseArgs,
  publishChrome,
  publishEdge,
  publishFirefox,
  readZipEntries,
  redactSecrets,
  runCli,
} from './publish_extensions.mjs';
import {
  assertSafeRelativePath as sharedAssertSafeRelativePath,
  listManifestReferencedFiles as sharedListManifestReferencedFiles,
  transformMv3Manifest,
  validateMv3Manifest,
} from './lib/mv3_manifest.mjs';

const TEST_EDGE_PRODUCT_GUID = '11111111-2222-3333-4444-555555555555';

function makeTempDir(prefix = 'suzaku-ext-test-') {
  return fs.mkdtempSync(path.join(os.tmpdir(), prefix));
}

function makeTestRsaServiceAccount() {
  const { publicKey, privateKey } = crypto.generateKeyPairSync('rsa', {
    modulusLength: 2048,
    publicKeyEncoding: { type: 'spki', format: 'pem' },
    privateKeyEncoding: { type: 'pkcs8', format: 'pem' },
  });
  return {
    publicKey,
    serviceAccount: {
      type: 'service_account',
      project_id: 'suzaku-test-project',
      private_key_id: 'test-key-id-01',
      private_key: privateKey,
      client_email: 'publisher@suzaku-test-project.iam.gserviceaccount.com',
      token_uri: 'https://oauth2.googleapis.com/token',
    },
  };
}

test('buildStoreManifest strips Firefox-only keys for Chrome/Edge and Chrome-only keys for Firefox without mutating source', () => {
  const raw = JSON.parse(fs.readFileSync(path.join(DEFAULT_EXTENSION_DIR, 'manifest.json'), 'utf8'));
  const snapshot = JSON.stringify(raw);

  const chrome = buildStoreManifest(raw, 'chrome');
  assert.equal(chrome.manifest_version, 3);
  assert.equal(chrome.background.service_worker, 'background.js');
  assert.equal('scripts' in chrome.background, false);
  assert.equal('browser_specific_settings' in chrome, false);
  assert.equal(chrome.minimum_chrome_version, '121');
  assert.deepEqual(chrome.host_permissions ?? [], []);
  assert.deepEqual(chrome.content_scripts[0].matches, ['https://*/*']);
  for (const target of ['firefox', 'safari']) {
    const manifest = transformMv3Manifest(raw, target);
    assert.deepEqual(manifest.host_permissions, ['http://127.0.0.1/*', 'http://localhost/*']);
    assert.deepEqual(manifest.content_scripts[0].matches, ['http://*/*', 'https://*/*']);
  }

  const firefox = buildStoreManifest(raw, 'firefox');
  assert.equal(firefox.manifest_version, 3);
  assert.deepEqual(firefox.background.scripts, ['background.js']);
  assert.equal('service_worker' in firefox.background, false);
  assert.equal('minimum_chrome_version' in firefox, false);
  assert.equal(firefox.browser_specific_settings.gecko.id, 'suzaku-clipper@suzaku.local');
  assert.equal(firefox.browser_specific_settings.gecko.strict_min_version, '128.0');

  // Original object untouched
  assert.equal(JSON.stringify(raw), snapshot);

  // Shared helper is reused (no duplicated implementations)
  assert.equal(listManifestReferencedFiles, sharedListManifestReferencedFiles);
  assert.equal(assertSafeRelativePath, sharedAssertSafeRelativePath);
  assert.throws(() => buildStoreManifest(raw, 'safari'), /Unsupported manifest target/);
  assert.throws(() => validateMv3Manifest({ manifest_version: 2 }), /manifest_version 3/);
  assert.throws(() => transformMv3Manifest(raw, 'unknown'), /Unsupported manifest target/);
});

test('packageExtensions rejects unsafe traversal paths referenced in manifest.json', () => {
  const srcDir = makeTempDir('suzaku-ext-bad-manifest-');
  const outDir = makeTempDir('suzaku-ext-bad-out-');
  try {
    fs.cpSync(DEFAULT_EXTENSION_DIR, srcDir, { recursive: true });
    const manifestPath = path.join(srcDir, 'manifest.json');
    const manifest = JSON.parse(fs.readFileSync(manifestPath, 'utf8'));
    manifest.action.default_popup = '../escape.html';
    fs.writeFileSync(manifestPath, JSON.stringify(manifest), 'utf8');

    assert.throws(
      () => packageExtensions({ extDir: srcDir, outDir }),
      /unsafe/i,
    );
  } finally {
    fs.rmSync(srcDir, { recursive: true, force: true });
    fs.rmSync(outDir, { recursive: true, force: true });
  }
});

test('packageExtensions creates deterministic clean zips excluding tests, package.json, README.md, and dotfiles', () => {
  const outDir = makeTempDir();
  const outDir2 = makeTempDir();
  try {
    const first = packageExtensions({ extDir: DEFAULT_EXTENSION_DIR, outDir });
    const second = packageExtensions({ extDir: DEFAULT_EXTENSION_DIR, outDir: outDir2 });

    assert.equal(first.chrome.zipName, CHROME_ZIP_NAME);
    assert.equal(first.firefox.zipName, FIREFOX_ZIP_NAME);
    assert.equal(first.chrome.sha256, second.chrome.sha256, 'chrome zip must be deterministic');
    assert.equal(first.firefox.sha256, second.firefox.sha256, 'firefox zip must be deterministic');

    const chromeEntries = readZipEntries(fs.readFileSync(first.chrome.zipPath));
    const firefoxEntries = readZipEntries(fs.readFileSync(first.firefox.zipPath));

    for (const [label, map] of [
      ['chrome', chromeEntries],
      ['firefox', firefoxEntries],
    ]) {
      const names = [...map.keys()];
      assert.ok(names.includes('manifest.json'), `${label}: missing manifest.json`);
      assert.ok(names.includes('background.js'), `${label}: missing background.js`);
      assert.ok(names.includes('content.js'), `${label}: missing content.js`);
      assert.ok(names.includes('popup.html'), `${label}: missing popup.html`);
      assert.ok(names.includes('icons/icon-128.png'), `${label}: missing icons/icon-128.png`);
      assert.ok(names.includes('lib/client.js'), `${label}: missing lib/client.js`);

      for (const name of names) {
        assert.equal(name.startsWith('tests/'), false, `${label}: tests/ must be excluded (${name})`);
        assert.notEqual(name, 'package.json', `${label}: package.json must be excluded`);
        assert.notEqual(name, 'README.md', `${label}: README.md must be excluded`);
        assert.equal(
          name.split('/').some((seg) => seg.startsWith('.')),
          false,
          `${label}: dotfiles must be excluded (${name})`,
        );
      }
    }

    const chromeManifest = JSON.parse(chromeEntries.get('manifest.json').toString('utf8'));
    assert.equal('scripts' in chromeManifest.background, false);
    assert.equal('browser_specific_settings' in chromeManifest, false);

    const firefoxManifest = JSON.parse(firefoxEntries.get('manifest.json').toString('utf8'));
    assert.equal('service_worker' in firefoxManifest.background, false);
    assert.equal('minimum_chrome_version' in firefoxManifest, false);
    assert.deepEqual(firefoxManifest.background.scripts, ['background.js']);
  } finally {
    fs.rmSync(outDir, { recursive: true, force: true });
    fs.rmSync(outDir2, { recursive: true, force: true });
  }
});

test('createDeterministicZip round-trips both stored and deflated entries and rejects unsafe or duplicate paths', () => {
  const entries = [
    { name: 'small.txt', data: Buffer.from('hi') },
    { name: 'dir/compressible.json', data: Buffer.from('{"a":1}\n'.repeat(200)) },
  ];
  const zip = createDeterministicZip(entries);
  const parsed = readZipEntries(zip);
  assert.deepEqual([...parsed.keys()], ['dir/compressible.json', 'small.txt']);
  assert.equal(parsed.get('small.txt').toString('utf8'), 'hi');
  assert.equal(parsed.get('dir/compressible.json').toString('utf8'), '{"a":1}\n'.repeat(200));

  assert.throws(() => createDeterministicZip([{ name: 'dir\\evil.js', data: Buffer.from('x') }]), /Unsafe zip entry path/);
  assert.throws(() => createDeterministicZip([{ name: '../evil.js', data: Buffer.from('x') }]), /Unsafe zip entry path/);
  assert.throws(() => createDeterministicZip([{ name: '/abs.js', data: Buffer.from('x') }]), /Unsafe zip entry path/);
  assert.throws(
    () =>
      createDeterministicZip([
        { name: 'dup.js', data: Buffer.from('1') },
        { name: 'dup.js', data: Buffer.from('2') },
      ]),
    /Duplicate zip entry path/,
  );
});

test('mintGoogleServiceAccountJwt generates a valid RS256 JWT verifiable with the public key', () => {
  const { publicKey, serviceAccount } = makeTestRsaServiceAccount();
  const jwt = mintGoogleServiceAccountJwt(serviceAccount, { nowSec: 1_700_000_000, lifetimeSec: 1800 });

  const parts = jwt.split('.');
  assert.equal(parts.length, 3);
  const header = JSON.parse(Buffer.from(parts[0], 'base64url').toString('utf8'));
  const payload = JSON.parse(Buffer.from(parts[1], 'base64url').toString('utf8'));
  assert.deepEqual(header, { alg: 'RS256', typ: 'JWT', kid: 'test-key-id-01' });
  assert.equal(payload.iss, serviceAccount.client_email);
  assert.equal(payload.aud, 'https://oauth2.googleapis.com/token');
  assert.equal(payload.scope, 'https://www.googleapis.com/auth/chromewebstore');
  assert.equal(payload.iat, 1_700_000_000);
  assert.equal(payload.exp, 1_700_001_800);

  const verifier = crypto.createVerify('RSA-SHA256');
  verifier.update(`${parts[0]}.${parts[1]}`);
  verifier.end();
  assert.equal(verifier.verify(publicKey, Buffer.from(parts[2], 'base64url')), true);
});

test('mintAmoJwt generates a valid HS256 JWT with bounded lifetime', () => {
  const secret = 'amo-test-secret-value-123456';
  const jwt = mintAmoJwt({
    issuer: 'user:12345:678',
    secret,
    nowSec: 1_700_000_000,
    lifetimeSec: 999, // capped to 300s by AMO spec
    jti: 'fixed-jti-hex',
  });

  const parts = jwt.split('.');
  assert.equal(parts.length, 3);
  const header = JSON.parse(Buffer.from(parts[0], 'base64url').toString('utf8'));
  const payload = JSON.parse(Buffer.from(parts[1], 'base64url').toString('utf8'));
  assert.deepEqual(header, { alg: 'HS256', typ: 'JWT' });
  assert.deepEqual(payload, {
    iss: 'user:12345:678',
    jti: 'fixed-jti-hex',
    iat: 1_700_000_000,
    exp: 1_700_000_300,
  });

  const expectedSig = crypto.createHmac('sha256', secret).update(`${parts[0]}.${parts[1]}`).digest('base64url');
  assert.equal(parts[2], expectedSig);
});

test('--dry-run validates required env vars, prints exact target endpoints, never leaks secrets, and makes zero network calls', async () => {
  const { serviceAccount } = makeTestRsaServiceAccount();
  const outDir = makeTempDir();
  const saJson = JSON.stringify(serviceAccount);
  const amoSecret = 'super-secret-amo-key-9999';
  const edgeKey = 'super-secret-edge-api-key-8888';

  const failFetch = () => {
    throw new Error('Network call must not happen during --dry-run');
  };

  try {
    // Missing env vars -> exits 1 with clear missing variable names
    const missingLogs = [];
    const missingErrs = [];
    const missingCode = await runCli(['--dry-run', '--store', 'all', '--out', outDir], {
      env: {},
      fetchImpl: failFetch,
      log: (msg) => missingLogs.push(msg),
      errLog: (msg) => missingErrs.push(msg),
    });
    assert.equal(missingCode, 1);
    const errText = missingErrs.join('\n');
    assert.match(errText, /CWS_PUBLISHER_ID/);
    assert.match(errText, /AMO_JWT_ISSUER/);
    assert.match(errText, /EDGE_API_KEY/);

    // Complete env vars -> exits 0, prints exact endpoints, never echoes secrets
    const okLogs = [];
    const okErrs = [];
    const okCode = await runCli(['--dry-run', '--store', 'all', '--out', outDir, '--submit'], {
      env: {
        CWS_PUBLISHER_ID: 'pub-123',
        CWS_ITEM_ID: 'fllbbkeecmpkjfdpfjkbaklhfclpebhn',
        CWS_SA_JSON: saJson,
        AMO_JWT_ISSUER: 'user:42:99',
        AMO_JWT_SECRET: amoSecret,
        EDGE_PRODUCT_ID: TEST_EDGE_PRODUCT_GUID,
        EDGE_CLIENT_ID: 'edge-client-id',
        EDGE_API_KEY: edgeKey,
      },
      fetchImpl: failFetch,
      log: (msg) => okLogs.push(msg),
      errLog: (msg) => okErrs.push(msg),
    });
    assert.equal(okCode, 0);
    assert.equal(okErrs.length, 0);

    const output = okLogs.join('\n');
    assert.match(output, /chromewebstore\.googleapis\.com\/upload\/v2\/publishers\/pub-123\/items\/fllbbkeecmpkjfdpfjkbaklhfclpebhn:upload\b/);
    assert.equal(output.includes(':uploadMedia'), false, 'must use CWS v2 :upload endpoint, not :uploadMedia');
    assert.match(output, /chromewebstore\.googleapis\.com\/v2\/publishers\/pub-123\/items\/fllbbkeecmpkjfdpfjkbaklhfclpebhn:publish/);
    assert.match(output, /addons\.mozilla\.org\/api\/v5\/addons\/upload\//);
    assert.match(
      output,
      new RegExp(`api\\.addons\\.microsoftedge\\.microsoft\\.com/v1/products/${TEST_EDGE_PRODUCT_GUID}/submissions/draft/package`),
    );

    // Zero secret leakage
    assert.equal(output.includes(amoSecret), false);
    assert.equal(output.includes(edgeKey), false);
    assert.equal(output.includes('BEGIN PRIVATE KEY'), false);
  } finally {
    fs.rmSync(outDir, { recursive: true, force: true });
  }
});

test('redactSecrets scrubs raw secrets, PEM keys, and Authorization header tokens', () => {
  const { serviceAccount } = makeTestRsaServiceAccount();
  const sampleError =
    `Upstream error: Bearer ya29.secret_access_token_xyz, ` +
    `ApiKey edge-secret-key-987654, JWT eyJhbGciOiJIUzI1NiJ9.payload.sig, ` +
    `key=${serviceAccount.private_key}`;

  const redacted = redactSecrets(sampleError, ['ya29.secret_access_token_xyz', 'edge-secret-key-987654']);
  assert.equal(redacted.includes('ya29.secret_access_token_xyz'), false);
  assert.equal(redacted.includes('edge-secret-key-987654'), false);
  assert.equal(redacted.includes('BEGIN PRIVATE KEY'), false);
  assert.equal(redacted.includes('eyJhbGciOiJIUzI1NiJ9'), false);
  assert.match(redacted, /\[REDACTED\]/);
});

test('parseArgs and runCli reject conflicting mode flags, missing flag values, and --package-only without --out', async () => {
  assert.throws(() => parseArgs(['--dry-run', '--publish']), /Conflicting mode flags/);
  assert.throws(() => parseArgs(['--package-only', '--dry-run']), /Conflicting mode flags/);
  assert.throws(() => parseArgs(['--store']), /Missing value for --store/);
  assert.throws(() => parseArgs(['--out', '--dry-run']), /Missing value for --out/);
  assert.throws(() => parseArgs(['--ext-dir']), /Missing value for --ext-dir/);

  await assert.rejects(() => runCli(['--package-only']), /--package-only requires --out/);

  const envSecrets = collectStoreEnvSecrets({
    PWD: '/workspace/suzaku-project',
    HOME: '/home/builder',
    AMO_JWT_SECRET: 'amo-secret-only-123',
    EDGE_API_KEY: 'edge-key-only-456',
  });
  const msg = redactSecrets('Failed in /workspace/suzaku-project with amo-secret-only-123', envSecrets);
  assert.match(msg, /\/workspace\/suzaku-project/, 'benign PWD path must remain readable');
  assert.equal(msg.includes('amo-secret-only-123'), false, 'store secret must be redacted');
});

test('publishChrome short-circuits synchronous SUCCEEDED and FAILED without calling :fetchStatus', async () => {
  const { serviceAccount } = makeTestRsaServiceAccount();
  const outDir = makeTempDir();
  const noSleep = async () => {};

  try {
    const pkgs = packageExtensions({ extDir: DEFAULT_EXTENSION_DIR, outDir });
    const env = {
      CWS_PUBLISHER_ID: 'pub-sync',
      CWS_ITEM_ID: 'item-sync',
      CWS_SA_JSON: JSON.stringify(serviceAccount),
    };

    // Synchronous SUCCEEDED must NOT call :fetchStatus
    const syncOkCalls = [];
    const syncOkFetch = async (url, init) => {
      syncOkCalls.push({ url, method: init.method });
      if (url.includes('oauth2.googleapis.com/token')) {
        return new Response(JSON.stringify({ access_token: 'sync-bearer-token-123' }), { status: 200 });
      }
      if (url.endsWith(':upload')) {
        return new Response(JSON.stringify({ crxVersion: '0.2.0', uploadState: 'SUCCEEDED' }), { status: 200 });
      }
      if (url.endsWith(':fetchStatus')) {
        throw new Error(':fetchStatus must not be called after synchronous SUCCEEDED');
      }
      throw new Error(`Unexpected URL: ${url}`);
    };

    const okRes = await publishChrome({
      zipPath: pkgs.chrome.zipPath,
      env,
      submit: false,
      fetchImpl: syncOkFetch,
      sleepImpl: noSleep,
    });
    assert.equal(okRes.uploaded, true);
    assert.equal(okRes.uploadState, 'SUCCEEDED');
    assert.equal(syncOkCalls.some((c) => c.url.endsWith(':fetchStatus')), false);

    // Synchronous FAILED must throw immediately without calling :fetchStatus
    const syncFailCalls = [];
    const syncFailFetch = async (url, init) => {
      syncFailCalls.push({ url, method: init.method });
      if (url.includes('oauth2.googleapis.com/token')) {
        return new Response(JSON.stringify({ access_token: 'sync-bearer-token-456' }), { status: 200 });
      }
      if (url.endsWith(':upload')) {
        return new Response(JSON.stringify({ uploadState: 'FAILED' }), { status: 200 });
      }
      if (url.endsWith(':fetchStatus')) {
        throw new Error(':fetchStatus must not be called after immediate FAILED');
      }
      throw new Error(`Unexpected URL: ${url}`);
    };

    await assert.rejects(
      () =>
        publishChrome({
          zipPath: pkgs.chrome.zipPath,
          env,
          submit: false,
          fetchImpl: syncFailFetch,
          sleepImpl: noSleep,
        }),
      /terminal failure state: FAILED/,
    );
    assert.equal(syncFailCalls.some((c) => c.url.endsWith(':fetchStatus')), false);
  } finally {
    fs.rmSync(outDir, { recursive: true, force: true });
  }
});

test('publishChrome, publishFirefox, and publishEdge honor draft-only vs --submit and redact secrets on errors', async () => {
  const { serviceAccount } = makeTestRsaServiceAccount();
  const outDir = makeTempDir();
  const noSleep = async () => {};

  try {
    const pkgs = packageExtensions({ extDir: DEFAULT_EXTENSION_DIR, outDir });

    // Chrome draft upload (submit=false must NOT call :publish)
    const chromeCalls = [];
    const chromeFetch = async (url, init) => {
      chromeCalls.push({ url, method: init.method });
      if (url.includes('oauth2.googleapis.com/token')) {
        return new Response(JSON.stringify({ access_token: 'cws-bearer-secret-token-123' }), { status: 200 });
      }
      if (url.endsWith(':upload')) {
        return new Response(JSON.stringify({ crxVersion: pkgs.version, uploadState: 'IN_PROGRESS' }), { status: 200 });
      }
      if (url.endsWith(':fetchStatus')) {
        return new Response(JSON.stringify({ lastAsyncUploadState: 'SUCCEEDED' }), { status: 200 });
      }
      if (url.endsWith(':publish')) {
        return new Response(JSON.stringify({ state: 'PENDING_REVIEW' }), { status: 200 });
      }
      throw new Error(`Unexpected URL: ${url}`);
    };

    const cwsDraft = await publishChrome({
      zipPath: pkgs.chrome.zipPath,
      env: {
        CWS_PUBLISHER_ID: 'pub-1',
        CWS_ITEM_ID: 'item-1',
        CWS_SA_JSON: JSON.stringify(serviceAccount),
      },
      submit: false,
      fetchImpl: chromeFetch,
      sleepImpl: noSleep,
    });
    assert.equal(cwsDraft.uploaded, true);
    assert.equal(cwsDraft.submitted, false);
    assert.equal(chromeCalls.some((c) => c.url.endsWith(':publish')), false);

    const cwsSubmit = await publishChrome({
      zipPath: pkgs.chrome.zipPath,
      env: {
        CWS_PUBLISHER_ID: 'pub-1',
        CWS_ITEM_ID: 'item-1',
        CWS_SA_JSON: JSON.stringify(serviceAccount),
      },
      submit: true,
      fetchImpl: chromeFetch,
      sleepImpl: noSleep,
    });
    assert.equal(cwsSubmit.submitted, true);
    assert.equal(cwsSubmit.publishState, 'PENDING_REVIEW');
    assert.equal(chromeCalls.some((c) => c.url.endsWith(':publish')), true);
    assert.equal(chromeCalls.some((c) => c.url.endsWith(':cancelSubmission')), false);
    await assert.rejects(publishChrome({
      zipPath: pkgs.chrome.zipPath,
      env: { CWS_PUBLISHER_ID: 'pub-1', CWS_ITEM_ID: 'item-1', CWS_SA_JSON: JSON.stringify(serviceAccount) },
      submit: true,
      fetchImpl: (url, init) => url.endsWith(':publish')
        ? Response.json({ state: 'REJECTED' }) : chromeFetch(url, init),
      sleepImpl: noSleep,
    }), /Chrome did not accept the submission/);

    // Firefox draft vs submit
    const amoCalls = [];
    const amoFetch = async (url, init) => {
      amoCalls.push({ url, method: init.method });
      if (url.endsWith('/api/v5/addons/upload/') && init.method === 'POST') {
        return new Response(JSON.stringify({ uuid: 'upload-uuid-1', processed: false }), { status: 201 });
      }
      if (url.endsWith('/api/v5/addons/upload/upload-uuid-1/') && init.method === 'GET') {
        return new Response(JSON.stringify({ uuid: 'upload-uuid-1', processed: true, valid: true }), { status: 200 });
      }
      if (url.includes('/versions/') && init.method === 'POST') {
        return new Response(JSON.stringify({ version: pkgs.version }), { status: 201 });
      }
      throw new Error(`Unexpected AMO URL: ${url}`);
    };

    const amoDraft = await publishFirefox({
      zipPath: pkgs.firefox.zipPath,
      manifest: pkgs.firefox.manifest,
      env: { AMO_JWT_ISSUER: 'user:1:2', AMO_JWT_SECRET: 'amo-secret-value-xyz' },
      submit: false,
      fetchImpl: amoFetch,
      sleepImpl: noSleep,
    });
    assert.equal(amoDraft.uploaded, true);
    assert.equal(amoDraft.submitted, false);
    assert.equal(amoCalls.some((c) => c.url.includes('/versions/')), false);

    const amoSubmit = await publishFirefox({
      zipPath: pkgs.firefox.zipPath,
      manifest: pkgs.firefox.manifest,
      env: { AMO_JWT_ISSUER: 'user:1:2', AMO_JWT_SECRET: 'amo-secret-value-xyz' },
      submit: true,
      fetchImpl: amoFetch,
      sleepImpl: noSleep,
    });
    assert.equal(amoSubmit.uploaded, true);
    assert.equal(amoSubmit.submitted, true);
    assert.equal(amoCalls.some((c) => c.url.includes('/versions/')), true);
    assert.equal(amoCalls.some((c) => c.method === 'DELETE'), false);
    await assert.rejects(publishFirefox({
      zipPath: pkgs.firefox.zipPath,
      manifest: pkgs.firefox.manifest,
      env: { AMO_JWT_ISSUER: 'user:1:2', AMO_JWT_SECRET: 'amo-secret-value-xyz' },
      submit: true,
      fetchImpl: (url, init) => url.includes('/versions/')
        ? Response.json({ version: '0.0.0' }) : amoFetch(url, init),
      sleepImpl: noSleep,
    }), /Firefox did not accept the requested version/);

    // Edge draft + submit happy path
    const edgeCalls = [];
    const edgeFetch = async (url, init) => {
      edgeCalls.push({ url, method: init.method, headers: init.headers });
      if (url.endsWith('/submissions/draft/package') && init.method === 'POST') {
        return new Response(null, { status: 202, headers: { Location: 'op-upload-123' } });
      }
      if (url.endsWith('/submissions/draft/package/operations/op-upload-123') && init.method === 'GET') {
        return new Response(JSON.stringify({ status: 'Succeeded' }), { status: 200 });
      }
      if (url.endsWith('/submissions') && init.method === 'POST') {
        return new Response(null, { status: 202, headers: { Location: '/operations/op-publish-456' } });
      }
      if (url.endsWith('/submissions/operations/op-publish-456') && init.method === 'GET') {
        return new Response(JSON.stringify({ status: 'Succeeded' }), { status: 200 });
      }
      throw new Error(`Unexpected Edge URL: ${url}`);
    };

    const edgeRes = await publishEdge({
      zipPath: pkgs.chrome.zipPath,
      env: { EDGE_PRODUCT_ID: TEST_EDGE_PRODUCT_GUID, EDGE_CLIENT_ID: 'client-1', EDGE_API_KEY: 'edge-key-ok-123' },
      submit: true,
      fetchImpl: edgeFetch,
      sleepImpl: noSleep,
    });
    assert.equal(edgeRes.uploaded, true);
    assert.equal(edgeRes.submitted, true);
    assert.equal(edgeRes.uploadOperationId, 'op-upload-123');
    assert.equal(edgeRes.publishOperationId, 'op-publish-456');
    assert.equal(edgeCalls[0].headers['X-ClientID'], 'client-1');
    assert.equal(edgeCalls[0].headers.Authorization, 'ApiKey edge-key-ok-123');
    await assert.rejects(publishEdge({
      zipPath: pkgs.chrome.zipPath,
      env: { EDGE_PRODUCT_ID: TEST_EDGE_PRODUCT_GUID, EDGE_CLIENT_ID: 'client-1', EDGE_API_KEY: 'edge-key-ok-123' },
      submit: true,
      fetchImpl: (url, init) => url.endsWith('/submissions/operations/op-publish-456')
        ? Response.json({ status: 'Failed', errorCode: 'InProgressSubmission' }) : edgeFetch(url, init),
      sleepImpl: noSleep,
    }), /InProgressSubmission.*Retry the release job/);

    // Edge error redaction test
    const edgeApiKey = 'edge-very-secret-key-abc123';
    const failingEdgeFetch = async () =>
      new Response(`Rejected request for ApiKey ${edgeApiKey}`, { status: 401 });

    await assert.rejects(
      () =>
        publishEdge({
          zipPath: pkgs.chrome.zipPath,
          env: { EDGE_PRODUCT_ID: TEST_EDGE_PRODUCT_GUID, EDGE_CLIENT_ID: 'client-1', EDGE_API_KEY: edgeApiKey },
          submit: false,
          fetchImpl: failingEdgeFetch,
          sleepImpl: noSleep,
        }),
      (err) => {
        assert.equal(err.message.includes(edgeApiKey), false, 'Edge API key must be redacted from error');
        assert.match(err.message, /\[REDACTED\]/);
        return true;
      },
    );
  } finally {
    fs.rmSync(outDir, { recursive: true, force: true });
  }
});
