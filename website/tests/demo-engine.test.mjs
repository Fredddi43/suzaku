import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { INITIAL_ITEMS, VAULT_FOLDER_ID, VAULT_PASSCODE } from '../src/catalog.mjs';
import { hasWarmDominantPalette, oklabDistance, paletteMinDistance } from '../src/color.mjs';
import {
  autoArrangeMoodboard,
  computeSimilarityScore,
  createDemoEngine,
  createVideoABState,
  evaluateSmartFolder,
  getOrientation,
  parseQuery,
  videoAdvanceTime,
  videoClearAB,
  videoSetPointA,
  videoSetPointB,
  videoStepFrame,
  videoToggleLoopAB,
} from '../src/demo-engine.mjs';
import { getItemArtDataUrl } from '../src/media-art.mjs';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const WEBSITE_DIR = path.resolve(__dirname, '..');

test('catalog has 12 curated studio WebP items plus 4 locked vault items with valid palettes and assets', () => {
  assert.equal(INITIAL_ITEMS.length, 16);
  const publicItems = INITIAL_ITEMS.filter((i) => i.folderId !== VAULT_FOLDER_ID);
  const vaultItems = INITIAL_ITEMS.filter((i) => i.folderId === VAULT_FOLDER_ID);
  assert.equal(publicItems.length, 12);
  assert.equal(vaultItems.length, 4);

  const videos = INITIAL_ITEMS.filter((i) => i.kind === 'video' || i.kind === 'gif');
  assert.ok(videos.length >= 1, 'expected at least 1 animated video/turntable item');

  const exts = new Set(INITIAL_ITEMS.map((i) => i.ext));
  for (const required of ['JPG', 'PNG', 'WEBP', 'SVG', 'PSD', 'MP4']) {
    assert.ok(exts.has(required), `missing required format ${required}`);
  }

  for (const item of publicItems) {
    assert.ok(item.imageSrc && item.imageSrc.startsWith('./assets/demo/'), `${item.id} must use real curated demo asset`);
    const resolved = path.join(WEBSITE_DIR, item.imageSrc);
    assert.ok(fs.existsSync(resolved), `missing demo asset file: ${item.imageSrc}`);
  }

  for (const item of INITIAL_ITEMS) {
    assert.equal(item.palette.length, 5, `${item.id} must have 5 dominant palette colors`);
    const url = getItemArtDataUrl(item);
    assert.ok(url.startsWith('data:image/svg+xml;charset=utf-8,'), `${item.id} must generate valid fallback SVG data URL`);
  }
});

test('query DSL parses extensions, star operators, tag include/exclude, orientation, kind, fav, and text', () => {
  const parsed = parseQuery('ext:png,svg star>=4 tag:kyoto -tag:industrial orient:portrait is:fav atrium');
  assert.deepEqual(parsed.exts, ['PNG', 'SVG']);
  assert.equal(parsed.minStar, 4);
  assert.deepEqual(parsed.includeTags, ['kyoto']);
  assert.deepEqual(parsed.excludeTags, ['industrial']);
  assert.deepEqual(parsed.orientations, ['portrait']);
  assert.equal(parsed.favoriteOnly, true);
  assert.deepEqual(parsed.terms, ['atrium']);
});

test('demo engine filters accurately with query DSL and facet controls', () => {
  const engine = createDemoEngine();

  // Default accessible items match the 12 curated studio assets (4 vault items hidden)
  assert.equal(engine.getFilteredItems().length, 12);

  engine.state.query = 'ext:svg';
  const svgs = engine.getFilteredItems();
  assert.ok(svgs.length >= 1);
  assert.ok(svgs.every((i) => i.ext === 'SVG'));

  engine.state.query = 'star>=5 tag:kyoto -tag:print';
  const kyoto = engine.getFilteredItems();
  assert.ok(kyoto.length >= 2);
  assert.ok(kyoto.every((i) => i.star >= 5 && i.tags.includes('kyoto') && !i.tags.includes('print')));

  engine.state.query = 'orient:portrait kind:video';
  const vids = engine.getFilteredItems();
  assert.ok(vids.length >= 1);
  assert.ok(vids.every((i) => getOrientation(i) === 'portrait' && (i.kind === 'video' || i.kind === 'gif')));
});

test('OKLab color similarity filtering & Find Similar rank perceptually closest artwork first', () => {
  assert.equal(oklabDistance('#d84827', '#d84827'), 0);
  assert.ok(oklabDistance('#d84827', '#c65240') < oklabDistance('#d84827', '#313849'));
  assert.equal(hasWarmDominantPalette(['#d84827', '#df9b37', '#2f364b']), true);
  assert.equal(hasWarmDominantPalette(['#313849', '#26292c', '#595c61']), false);

  const engine = createDemoEngine();
  engine.state.colorFilter = '#d84827';
  engine.state.sortBy = 'color';
  const terracottaMatches = engine.getFilteredItems();
  assert.ok(terracottaMatches.length >= 2, 'expected multiple warm terracotta matches');
  assert.ok(paletteMinDistance(terracottaMatches[0].palette, '#d84827') < 0.08);
  assert.ok(!terracottaMatches.some((i) => i.id === 'sz-11'));

  engine.clearFilters();
  engine.state.similarToId = 'sz-01';
  const similar = engine.getFilteredItems();
  assert.equal(similar[0].id, 'sz-01');
  assert.ok(similar.length >= 2);
  assert.ok(computeSimilarityScore(engine.getItemById('sz-01'), similar[1]) >= 0.42);
});

test('smart folders evaluate built-in rules and support creating custom live smart folders', () => {
  const engine = createDemoEngine();
  engine.state.activeView = 'smart:sf-top-rated';
  assert.equal(engine.getFilteredItems().length, 12);

  engine.state.activeView = 'smart:sf-portraits';
  const portraits = engine.getFilteredItems();
  assert.equal(portraits.length, 4);
  assert.ok(portraits.every((i) => getOrientation(i) === 'portrait'));

  const bad = engine.createSmartFolder({ name: '   ' });
  assert.equal(bad.ok, false);

  const created = engine.createSmartFolder({
    name: 'Craft & Kyoto',
    minStar: 4,
    tag: 'kyoto',
  });
  assert.equal(created.ok, true);
  assert.equal(engine.state.activeView, `smart:${created.smartFolder.id}`);
  const customItems = engine.getFilteredItems();
  assert.ok(customItems.length >= 3);
  assert.ok(customItems.every((i) => evaluateSmartFolder(i, created.smartFolder.rules)));
});

test('password-locked Client Vault hides items until unlocked with PIN and re-hides cleanly on lock', () => {
  const engine = createDemoEngine();

  assert.equal(engine.state.vaultUnlocked, false);
  assert.equal(engine.getAccessibleItems().some((i) => i.folderId === VAULT_FOLDER_ID), false);
  assert.equal(engine.openViewer('sz-v1'), false);

  const wrong = engine.unlockVault('9999');
  assert.equal(wrong.ok, false);
  assert.equal(engine.state.vaultUnlocked, false);

  const ok = engine.unlockVault(VAULT_PASSCODE);
  assert.equal(ok.ok, true);
  assert.equal(engine.state.vaultUnlocked, true);
  assert.equal(engine.state.activeView, `folder:${VAULT_FOLDER_ID}`);
  assert.equal(engine.getFilteredItems().length, 4);
  assert.equal(engine.openViewer('sz-v1'), true);

  engine.lockVault();
  assert.equal(engine.state.vaultUnlocked, false);
  assert.equal(engine.state.activeView, 'all');
  assert.equal(engine.state.viewer.open, false);
  assert.equal(engine.getAccessibleItems().some((i) => i.folderId === VAULT_FOLDER_ID), false);
});

test('password-locked Client Vault gates Moodboard, Find Similar, and 2-Up Compare with zero leaks', () => {
  const engine = createDemoEngine();
  const baseBoardCount = engine.getCounts().moodboard;

  assert.equal(engine.addToMoodboard('sz-v1'), null);
  assert.equal(engine.openCompare('sz-v1', 'sz-v2'), true);
  assert.notEqual(engine.state.compare.leftId, 'sz-v1');
  assert.notEqual(engine.state.compare.rightId, 'sz-v2');
  engine.state.compare.open = false;

  assert.equal(engine.unlockVault(VAULT_PASSCODE).ok, true);
  const vaultCard = engine.addToMoodboard('sz-v1');
  assert.ok(vaultCard);
  assert.equal(engine.getCounts().moodboard, baseBoardCount + 1);
  assert.equal(engine.getAccessibleMoodboardCards().some((c) => c.itemId === 'sz-v1'), true);

  engine.state.similarToId = 'sz-v1';
  assert.ok(engine.getFilteredItems().some((i) => i.id === 'sz-v1'));

  assert.equal(engine.openCompare('sz-v1', 'sz-01'), true);
  assert.equal(engine.state.compare.leftId, 'sz-v1');

  engine.lockVault();
  assert.equal(engine.state.similarToId, null);
  assert.equal(engine.state.compare.open, false);
  assert.equal(engine.state.compare.leftId, null);
  assert.equal(engine.state.compare.rightId, null);
  assert.equal(engine.getCounts().moodboard, baseBoardCount);
  assert.equal(engine.getAccessibleMoodboardCards().some((c) => c.itemId === 'sz-v1'), false);

  engine.state.similarToId = 'sz-v1';
  const filteredWhileLocked = engine.getFilteredItems();
  assert.equal(filteredWhileLocked.length, 12);
  assert.equal(filteredWhileLocked.some((i) => i.folderId === VAULT_FOLDER_ID), false);
});

test('unified video player A–B repeat state machine handles setA, setB, auto-order, looping, frame step, and clear', () => {
  let v = createVideoABState(12.0, 24);
  v = { ...v, currentTime: 4.0, playing: true };

  v = videoSetPointA(v, 3.0);
  assert.equal(v.pointA, 3.0);
  assert.equal(v.loopAB, false);

  v = videoSetPointB(v, 6.0);
  assert.equal(v.pointA, 3.0);
  assert.equal(v.pointB, 6.0);
  assert.equal(v.loopAB, true);

  v = { ...v, currentTime: 5.8 };
  v = videoAdvanceTime(v, 0.5);
  assert.ok(v.currentTime >= 3.0 && v.currentTime < 6.0, `expected wrapped time in [3,6), got ${v.currentTime}`);

  const beforeStep = v.currentTime;
  v = videoStepFrame(v, 1);
  assert.equal(v.playing, false);
  assert.ok(Math.abs(v.currentTime - (beforeStep + 1 / 24)) < 0.001);

  v = videoSetPointA(v, 8.0);
  v = videoSetPointB(v, 2.0);
  assert.equal(v.pointA, 2.0);
  assert.equal(v.pointB, 8.0);

  v = videoToggleLoopAB(v);
  assert.equal(v.loopAB, false);
  v = videoClearAB(v);
  assert.equal(v.pointA, null);
  assert.equal(v.pointB, null);
  assert.equal(v.loopAB, false);
});

test('PureRef moodboard supports add, move, resize, flags, z-order, lock, and auto-arrange', () => {
  const engine = createDemoEngine();
  const initialCount = engine.state.moodboard.cards.length;
  const added = engine.addToMoodboard('sz-05');
  assert.ok(added);
  assert.equal(engine.state.moodboard.cards.length, initialCount + 1);

  assert.equal(engine.moveMoodboardCard(added.id, 310, 180), true);
  assert.equal(added.x, 310);
  assert.equal(added.y, 180);

  assert.equal(engine.resizeMoodboardCard(added.id, 340, 420), true);
  assert.equal(added.width, 340);
  assert.equal(added.height, 420);

  assert.equal(engine.toggleMoodboardCardFlag(added.id, 'flipH'), true);
  assert.equal(engine.toggleMoodboardCardFlag(added.id, 'grayscale'), true);
  assert.equal(engine.toggleMoodboardCardFlag(added.id, 'locked'), true);
  assert.equal(engine.moveMoodboardCard(added.id, 0, 0), false, 'locked card must not move');

  const arranged = autoArrangeMoodboard(engine.state.moodboard.cards, { columns: 3 });
  assert.equal(arranged.length, engine.state.moodboard.cards.length);
  assert.ok(arranged.every((c) => c.width === 240 && c.x >= 40 && c.y >= 40));

  assert.equal(engine.removeMoodboardCard(added.id), true);
  assert.equal(engine.state.moodboard.cards.length, initialCount);
});

test('2-Up Side-by-Side Compare supports multi-select launch, linked/unlinked zoom, and swap A↔B', () => {
  const engine = createDemoEngine();
  engine.selectItem('sz-01');
  engine.selectItem('sz-02', { multi: true });
  assert.deepEqual(engine.state.selectedIds, ['sz-01', 'sz-02']);

  assert.equal(engine.openCompare(), true);
  assert.equal(engine.state.compare.leftId, 'sz-01');
  assert.equal(engine.state.compare.rightId, 'sz-02');

  engine.setCompareZoom('left', 1.75);
  assert.equal(engine.state.compare.zoomLeft, 1.75);
  assert.equal(engine.state.compare.zoomRight, 1.75);

  engine.state.compare.linkedZoom = false;
  engine.setCompareZoom('right', 2.25);
  assert.equal(engine.state.compare.zoomLeft, 1.75);
  assert.equal(engine.state.compare.zoomRight, 2.25);

  engine.swapCompare();
  assert.equal(engine.state.compare.leftId, 'sz-02');
  assert.equal(engine.state.compare.rightId, 'sz-01');
  assert.equal(engine.state.compare.zoomLeft, 2.25);
  assert.equal(engine.state.compare.zoomRight, 1.75);
});

test('inspector mutations update item name, rating, favorite, tags, notes, and comments live', () => {
  const engine = createDemoEngine();
  engine.updateItem('sz-01', { name: 'Kyoto Atrium Study', star: 4, favorite: false, notes: 'Updated note' });
  const item = engine.getItemById('sz-01');
  assert.equal(item.name, 'Kyoto Atrium Study');
  assert.equal(item.star, 4);
  assert.equal(item.favorite, false);
  assert.equal(item.notes, 'Updated note');

  assert.equal(engine.addTagToItem('sz-01', '#key-art'), true);
  assert.ok(item.tags.includes('key-art'));
  assert.equal(engine.removeTagFromItem('sz-01', 'key-art'), true);
  assert.ok(!item.tags.includes('key-art'));

  const beforeComments = item.comments.length;
  const c = engine.addCommentToItem('sz-01', 'Great warm lighting ratio');
  assert.ok(c);
  assert.equal(item.comments.length, beforeComments + 1);
});

test('website HTML pages have valid structure, zero broken local references, and zero phoenix URLs', () => {
  const pages = ['index.html', 'plugins.html', 'privacy.html'];

  for (const page of pages) {
    const html = fs.readFileSync(path.join(WEBSITE_DIR, page), 'utf8');
    assert.ok(html.includes('<!doctype html>'), `${page}: missing doctype`);
    assert.equal(/eagle\s+clone/i.test(html), false, `${page}: must never contain forbidden phrase`);
    assert.equal(/Fredddi43\/phoenix|github\.io\/phoenix/i.test(html), false, `${page}: must not contain legacy phoenix GitHub/Pages URLs`);

    const refMatches = [...html.matchAll(/(?:href|src)="(\.\/[^"]+)"/g)];
    assert.ok(refMatches.length >= 4, `${page}: expected local asset and page links`);
    for (const [, rel] of refMatches) {
      const [relFile, fragment] = rel.split('#');
      const resolved = path.join(WEBSITE_DIR, relFile);
      assert.ok(fs.existsSync(resolved), `${page}: broken local asset reference: ${rel}`);
      if (fragment && resolved.endsWith('.html')) {
        const targetHtml = fs.readFileSync(resolved, 'utf8');
        assert.ok(
          targetHtml.includes(`id="${fragment}"`),
          `${page}: broken fragment "#${fragment}" in local link ${rel}`,
        );
      }
    }
  }

  const indexHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'index.html'), 'utf8');
  assert.ok(indexHtml.includes('id="suzaku-demo-shell"'), 'missing interactive demo mount point');
  assert.ok(indexHtml.includes('AGPL-3.0'), 'missing AGPL-3.0 open-source license notice');
  assert.ok(
    indexHtml.includes('Eagle is a trademark of its respective owner. Suzaku is an independent open-source project not affiliated with, endorsed by, or sponsored by Eagle.'),
    'missing required Eagle trademark & non-affiliation disclaimer',
  );
  assert.ok(indexHtml.includes('id="clipper"'), 'missing dedicated Browser Clipper section');
  assert.ok(indexHtml.includes('id="mobile"'), 'missing separate Mobile Companion section');
  assert.ok(indexHtml.includes('id="why-suzaku"'), 'missing Why Suzaku & comparison section');
  assert.ok(indexHtml.includes('id="showcase"'), 'missing Real Screenshots showcase section');

  assert.equal(fs.existsSync(path.join(WEBSITE_DIR, 'altstore-source.json')), false, 'must not duplicate altstore-source.json in website/');

  const filesToScan = [
    'index.html',
    'plugins.html',
    'privacy.html',
    'styles.css',
    'src/catalog.mjs',
    'src/color.mjs',
    'src/demo-engine.mjs',
    'src/demo-ui.mjs',
    'src/landing.mjs',
    'src/media-art.mjs',
    'src/plugin-validation.mjs',
    'src/plugins-directory.css',
    'src/plugins-directory.mjs',
    'src/site-chrome.mjs',
  ];
  for (const rel of filesToScan) {
    const content = fs.readFileSync(path.join(WEBSITE_DIR, rel), 'utf8');
    assert.equal(/eagle\s+clone/i.test(content), false, `forbidden phrase found in ${rel}`);
    assert.equal(/Fredddi43\/phoenix|github\.io\/phoenix/i.test(content), false, `legacy phoenix URL found in ${rel}`);
    if (rel.endsWith('.mjs')) {
      const importMatches = [...content.matchAll(/from\s+['"](\.[^'"]+)['"]/g)];
      for (const [, spec] of importMatches) {
        const target = path.resolve(path.dirname(path.join(WEBSITE_DIR, rel)), spec);
        assert.ok(fs.existsSync(target), `broken ES module import "${spec}" in ${rel}`);
      }
    }
  }
});

test('index.html, plugins.html, and privacy.html cross-link cleanly and share identical adaptive icons', () => {
  const indexHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'index.html'), 'utf8');
  const pluginsHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'plugins.html'), 'utf8');
  const privacyHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'privacy.html'), 'utf8');

  const indexHeader = indexHtml.match(/<header\b[\s\S]*?<\/header>/)?.[0] ?? '';
  const indexFooter = indexHtml.match(/<footer\b[\s\S]*?<\/footer>/)?.[0] ?? '';
  const pluginsHeader = pluginsHtml.match(/<header\b[\s\S]*?<\/header>/)?.[0] ?? '';
  const pluginsFooter = pluginsHtml.match(/<footer\b[\s\S]*?<\/footer>/)?.[0] ?? '';

  assert.ok(indexHeader.includes('href="./plugins.html"'));
  assert.ok(indexFooter.includes('href="./plugins.html"'));
  assert.ok(indexFooter.includes('href="./privacy.html"'));
  assert.ok(indexHtml.includes('href="./plugins.html#submit"'));
  assert.ok(pluginsHeader.includes('href="./index.html"'));
  assert.ok(pluginsFooter.includes('href="./index.html"'));
  assert.ok(pluginsFooter.includes('href="./privacy.html"'));

  const requiredIconLinks = [
    '<link rel="icon" type="image/png" sizes="32x32" href="./assets/favicon-32.png" media="(prefers-color-scheme: light)">',
    '<link rel="icon" type="image/png" sizes="32x32" href="./assets/favicon-dark-32.png" media="(prefers-color-scheme: dark)">',
    '<link rel="icon" type="image/png" sizes="192x192" href="./assets/favicon-192.png">',
    '<link rel="apple-touch-icon" sizes="180x180" href="./assets/apple-touch-icon.png">',
  ];
  for (const [name, html] of [
    ['index.html', indexHtml],
    ['plugins.html', pluginsHtml],
    ['privacy.html', privacyHtml],
  ]) {
    for (const tag of requiredIconLinks) {
      assert.ok(html.includes(tag), `${name} missing icon link: ${tag}`);
    }
    assert.ok(html.includes('suzaku-icon-light-64.png'), `${name} missing adaptive light brand icon`);
    assert.ok(html.includes('suzaku-icon-dark-64.png'), `${name} missing adaptive dark brand icon`);
    assert.ok(html.includes('data-theme-toggle'), `${name} missing theme toggle button`);
    assert.ok(html.includes('data-gh-stars'), `${name} missing live GitHub star counter`);
    assert.ok(html.includes('id="hero-motion-toggle"'), `${name} missing bottom-right motion toggle`);
  }
});

test('the homepage links the code signing policy and all pages declare suzaku GitHub Pages canonicals', () => {
  const indexHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'index.html'), 'utf8');
  const pluginsHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'plugins.html'), 'utf8');
  const privacyHtml = fs.readFileSync(path.join(WEBSITE_DIR, 'privacy.html'), 'utf8');
  const policy = 'docs/release/code-signing-policy.md';

  const link = indexHtml.match(/<a href="([^"]+)"[^>]*>Code signing policy<\/a>/);
  assert.equal(link?.[1], `https://github.com/Fredddi43/suzaku/blob/main/${policy}`);
  assert.ok(fs.existsSync(path.resolve(WEBSITE_DIR, '..', policy)));

  assert.ok(indexHtml.includes('<link rel="canonical" href="https://fredddi43.github.io/suzaku/">'));
  assert.ok(pluginsHtml.includes('<link rel="canonical" href="https://fredddi43.github.io/suzaku/plugins.html">'));
  assert.ok(privacyHtml.includes('<link rel="canonical" href="https://fredddi43.github.io/suzaku/privacy.html">'));
});
