import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import test from 'node:test';
import { initDownload, suggestedDownload } from '../src/landing.mjs';

const read = (path) => readFileSync(new URL(path, import.meta.url), 'utf8');
const html = read('../index.html');
const readme = read('../../README.md');
const site = 'https://fredddi43.github.io/suzaku/';
const source = site + 'altstore-source.json';
const repo = 'https://github.com/Fredddi43/suzaku';

test('downloads precede the screenshot on GitHub and the optional browser preview on Pages', () => {
  const beforeScreenshot = readme.split('docs/screenshots/')[0];
  const hero = html.match(/<section class="hero"[\s\S]*?<\/section>/)[0];
  assert.match(hero, /id="hero-download" class="btn btn-primary [^"]+" href="#downloads"/);
  assert.doesNotMatch(html.split('id="downloads"')[0], /href="#demo"|jump-demo/);
  assert.ok(html.indexOf('id="downloads"') < html.indexOf('id="why-suzaku"'));
  assert.match(html, /id="contribute"[\s\S]*<details id="demo" class="demo-section">/);
  const buttons = /<a href="([^"]+)"><img src="website\/assets\/install\/download-([a-z-]+)\.svg"/g;
  const top = [...beforeScreenshot.matchAll(buttons)].map(([, href, name]) => [name, href]);
  const downloads = [...readme.split('## Downloads\n')[1].matchAll(buttons)].map(([, href, name]) => [name, href]);
  assert.deepEqual(downloads, top);
  assert.deepEqual(top.map(([name]) => name), ['windows', 'macos', 'linux', 'app-store', 'ios', 'android']);
  const direct = Object.fromEntries(top);
  assert.equal(direct.windows, repo + '/releases/latest/download/suzaku-windows-x86_64.msi');
  assert.equal(direct.linux, repo + '/releases/latest/download/suzaku-linux-x86_64.AppImage');
  assert.equal(direct['app-store'], 'https://apps.apple.com/app/id6844010636');
  for (const [name, extension] of [['macos', '-macos-arm64(?:-unnotarized)?\\.dmg'], ['ios', '\\.ipa'], ['android', '\\.apk']]) {
    const url = new URL(direct[name]);
    assert.equal(url.origin, 'https://github.com');
    assert.match(url.pathname, new RegExp('^/Fredddi43/suzaku/releases/download/v(\\d+\\.\\d+\\.\\d+)/Suzaku-\\1' + extension + '$'));
  }
  const cards = html.split('<div class="download-grid">')[1].split('<section class="package-options"')[0];
  const more = html.split('<nav class="direct-downloads"')[1].split('</nav>')[0];
  for (const [name] of top) {
    const file = 'assets/install/download-' + name + '.svg';
    const badge = read('../' + file);
    assert.doesNotMatch(badge, /<script|<image|<foreignObject|href=/i);
    assert.match(badge, /id="mark"/);
    const icon = '<use href="./' + file + '#mark"/>';
    const platform = name === 'linux' ? 'linux-appimage' : name;
    const target = name === 'app-store'
      ? 'href="' + direct[name] + '"'
      : 'data-release="' + platform + '" href="' + repo + '/releases"';
    for (const [section, mark] of [[hero, icon], [cards, icon], [more, 'src="./' + file + '"']]) {
      const anchors = section.match(/<a [^>]+>[\s\S]*?<\/a>/g).filter(link => link.includes(mark));
      assert.equal(anchors.length, 1, name);
      assert.ok(anchors[0].includes(target), anchors[0]);
      if (name === 'app-store') assert.doesNotMatch(anchors[0], /in review/i);
    }
  }
  const extras = html.split('<div class="extra-downloads">')[1].split('</div>')[0];
  assert.match(extras, /data-release="windows-portable"[^>]+>Windows portable ZIP/);
  assert.match(extras, /data-release="linux-arm-appimage"[^>]+>Linux ARM64 AppImage/);
});

test('store availability and Windows signing guidance stay current across download surfaces', () => {
  const storeBadge = read('../assets/install/download-app-store.svg');
  const windowsBadge = read('../assets/install/download-windows.svg');
  assert.match(storeBadge, /iPhone &amp; iPad/);
  assert.doesNotMatch(storeBadge + html, /in review|opens after approval|seeking code signing/i);
  assert.match(windowsBadge, /Unsigned MSI/);
  for (const page of [html, readme]) {
    assert.doesNotMatch(page, /App Store[^<\n]*in review/i);
    assert.match(page, /MSI and portable EXEs will remain unsigned/);
    assert.match(page, /SmartScreen/);
    assert.ok(page.includes('code-signing-policy.md#verify-a-download'));
    assert.ok(page.includes(repo + '"') || page.includes('](' + repo + ')'));
  }
});

test('iOS recommends the App Store independently of the sideloaded IPA release', () => {
  const href = html.match(/id="app-store-download"[^>]*href="([^"]+)"/)[1];
  const label = {};
  const primary = { href: '#downloads', querySelector: () => label };
  const all = { hidden: true };
  const detail = {};
  const card = { parentElement: { prepend: item => assert.equal(item, card) } };
  const doc = {
    getElementById: id => ({
      'hero-download': primary, 'ios-downloads': card, 'app-store-download': { href }, 'download-detail': detail,
    })[id],
    querySelector: selector => selector === '[data-all-downloads]' ? all : null,
  };
  initDownload(doc, { platform: 'MacIntel', maxTouchPoints: 5 });
  assert.equal(primary.href, 'https://apps.apple.com/app/id6844010636');
  assert.match(label.textContent, /App Store/);
  assert.match(detail.textContent, /\$3\.99.*Free IPA/);
  assert.equal(all.hidden, false);
  assert.match(suggestedDownload({ platform: 'Win32' })[2], /Unsigned.*Unknown publisher/);
});

test('the suggested package distinguishes phone, tablet, desktop and Linux CPU types', () => {
  for (const [device, key] of [
    [{ platform: 'Win32' }, 'windows'],
    [{ platform: 'MacIntel', maxTouchPoints: 0 }, 'macos'],
    [{ platform: 'MacIntel', maxTouchPoints: 5 }, 'ios'],
    [{ userAgent: 'Mozilla/5.0 (iPhone; CPU iPhone OS 18_5 like Mac OS X)' }, 'ios'],
    [{ platform: 'Linux aarch64', userAgent: 'Linux; Android 12' }, 'android'],
    [{ platform: 'Linux x86_64' }, 'linux-appimage'],
    [{ platform: 'Linux arm64' }, 'linux-arm-appimage'],
    [{ platform: 'Linux x86_64', userAgent: 'CrOS x86_64' }, null],
    [{ userAgent: 'Windows Phone 10.0; Android 6.0.1' }, null],
    [{ platform: 'Linux armv7l' }, null], [{}, null],
  ]) {
    assert.equal(suggestedDownload(device)?.[0] ?? null, key);
  }
});

test('only a published package can replace the all-platform fallback', () => {
  const label = {};
  const version = { hidden: true, parentElement: {} };
  const all = { hidden: true };
  const primary = { href: '#downloads', querySelector: () => label };
  const detail = {};
  const file = { getAttribute: () => repo + '/releases' };
  const doc = {
    getElementById: (id) => id === 'hero-download' ? primary : detail,
    querySelector: (selector) => ({
      '[data-release="macos"]': file, '[data-release-version]': version, '[data-all-downloads]': all,
    })[selector],
  };
  const mac = { platform: 'MacIntel' };
  initDownload(doc, mac);
  assert.equal(primary.href, '#downloads');
  assert.ok(all.hidden);
  const url = repo + '/releases/download/v1.2.3/Suzaku-1.2.3-macos-arm64-unnotarized.dmg';
  file.getAttribute = () => url;
  initDownload(doc, mac);
  assert.equal(primary.href, url);
  assert.equal(label.textContent, 'Download for macOS');
  assert.match(detail.textContent, /Apple Silicon.*Unnotarized DMG/);
  assert.equal(version.textContent, 'v1.2.3');
  assert.equal(version.parentElement.href, repo + '/releases/tag/v1.2.3');
  assert.ok(!all.hidden && !version.hidden);
  file.getAttribute = () => url.replace('-unnotarized', '');
  initDownload(doc, mac);
  assert.match(detail.textContent, /Apple Silicon.*Notarized DMG/);
});

test('iPhone and iPadOS hero CTA handles App Store routing and missing DOM elements safely', () => {
  const appStoreUrl = html.match(/id="app-store-download"[^>]*href="([^"]+)"/)[1];
  for (const device of [
    { userAgent: 'Mozilla/5.0 (iPhone; CPU iPhone OS 18_5 like Mac OS X)' },
    { platform: 'MacIntel', maxTouchPoints: 5 },
  ]) {
    const label = { textContent: 'Download Suzaku' };
    const version = { hidden: true, parentElement: {} };
    const all = { hidden: true };
    const primary = { href: '#downloads', querySelector: () => label };
    const detail = { textContent: 'Choose a desktop or mobile version below.' };
    const prepended = [];
    const iosCard = { id: 'ios-downloads', parentElement: { prepend: (el) => prepended.push(el) } };
    let listing = null;
    const doc = {
      getElementById: (id) => ({
        'hero-download': primary,
        'download-detail': detail,
        'ios-downloads': iosCard,
        'app-store-download': listing,
      })[id] ?? null,
      querySelector: (selector) => ({
        '[data-release-version]': version,
        '[data-all-downloads]': all,
      })[selector] ?? null,
    };

    // Missing App Store link keeps #hero-download on #downloads and hides [data-all-downloads]
    initDownload(doc, device);
    assert.deepEqual(prepended, [iosCard]);
    assert.equal(primary.href, '#downloads');
    assert.equal(label.textContent, 'Download Suzaku');
    assert.ok(all.hidden);
    assert.ok(version.hidden);

    // Published App Store listing routes #hero-download to the App Store independently of GitHub releases
    prepended.length = 0;
    listing = { href: appStoreUrl };
    initDownload(doc, device);
    assert.deepEqual(prepended, [iosCard]);
    assert.equal(primary.href, appStoreUrl);
    assert.equal(label.textContent, 'View on the App Store');
    assert.equal(detail.textContent, 'iOS 16+ · $3.99 in the US · Free IPA below');
    assert.ok(version.hidden);
    assert.ok(!all.hidden);

    // Missing #ios-downloads card does not throw
    const docWithoutCard = {
      ...doc,
      getElementById: (id) => ({
        'hero-download': primary,
        'download-detail': detail,
        'app-store-download': listing,
      })[id] ?? null,
    };
    assert.doesNotThrow(() => initDownload(docWithoutCard, device));
  }
});

test('the Edge install links open the same published Clipper listing', () => {
  const listing = 'https://microsoftedge.microsoft.com/addons/detail/clmdefoepemipoogookdoacbpbpbcjid';
  assert.ok(html.includes('href="' + listing + '"'));
  assert.match(html, /Add to Microsoft Edge/);
  for (const page of [readme, read('../../extensions/browser/README.md'), read('../../docs/guides/mobile-and-extensions.md')]) {
    assert.ok(page.includes('](' + listing + ')'));
  }
});

test('README badges reach the same named installer and local badge on Pages', () => {
  for (const name of ['feather', 'sidestore', 'altstore', 'obtainium']) {
    const svg = read('../assets/install/' + name + '.svg');
    assert.match(svg, /<title>Add to /);
    assert.doesNotMatch(svg, /<script|<image|<foreignObject|href=/i);
    assert.ok(readme.includes('href="' + site + '#' + name + '"><img src="website/assets/install/' + name + '.svg"'));
    const tags = html.match(new RegExp('<a id="' + name + '"[^>]*>\\s*<img[^>]+>', 'g'));
    assert.equal(tags?.length, 1);
    assert.ok(tags[0].includes('./assets/install/' + name + '.svg'));
    assert.match(tags[0], /alt="Add to [^"]+"/);
    const url = new URL(tags[0].match(/href="([^"]+)"/)[1]);
    assert.equal(url.protocol, name + ':');
    if (name === 'obtainium') {
      assert.equal(url.host, 'add');
      assert.equal(decodeURIComponent(url.pathname.slice(1)), repo);
    } else {
      assert.equal(url.host, 'source');
      // Feather reads the literal HTTPS string. SideStore and AltStore parse a query item.
      assert.equal(name === 'feather' ? url.pathname.slice(1) : url.searchParams.get('url'), source);
    }
  }
  const header = readme.split('## Why Suzaku?')[0];
  const pluginsLink = header.match(/\[Official plugins ↗\]\(([^)]+)\)/);
  assert.equal(pluginsLink?.[1], 'https://github.com/Fredddi43/suzaku-plugins');
});

test('manual mobile installation uses the same public source, bundle ID and signed APK', () => {
  const app = JSON.parse(read('../../docs/release/obtainium-config.json')).apps[0];
  const ios = JSON.parse(read('../../docs/altstore/altstore-source.json')).apps[0];
  assert.equal(app.id, ios.bundleIdentifier);
  assert.equal(app.id, 'com.lipphardt.suzaku');
  assert.equal(app.url, repo);
  const settings = JSON.parse(app.additionalSettings);
  assert.equal(settings.includePrereleases, false);
  const filter = new RegExp(settings.apkFilterRegEx);
  assert.ok(filter.test('Suzaku-0.1.0.apk'));
  assert.equal(filter.test('Suzaku-0.1.0.ipa'), false);
  assert.ok(html.includes('href="' + source + '"'));
  assert.ok(html.includes(site + 'obtainium-config.json'));
  for (const platform of ['windows', 'windows-portable', 'macos', 'linux', 'ios', 'android']) {
    assert.ok(html.includes('data-release="' + platform + '" href="' + repo + '/releases"'));
  }
});

test('Windows visitors can choose an MSI or the portable ZIP', () => {
  const links = [...readme.matchAll(/\[(Windows installer|Portable ZIP)\]\(([^)]+)\)/g)];
  assert.deepEqual(links.map(([,label,url]) => [label, url]), [
    ['Windows installer', repo + '/releases/latest/download/suzaku-windows-x86_64.msi'],
    ['Portable ZIP', repo + '/releases/latest/download/suzaku-windows-x86_64.zip'],
  ]);
  assert.match(html, /data-release="windows"[^>]*>\s*(?:<svg[^>]*>.*?<\/svg>\s*)?<span><strong>Windows installer/);
  assert.match(html, /data-release="windows-portable"[^>]*>Windows portable ZIP/);
});

test('desktop badges open the setup file or guide on GitHub and matching panels on Pages', () => {
  const installers = {
    linux: 'docs/guides/getting-started.md#linux',
    homebrew: 'docs/guides/getting-started.md#homebrew',
    flatpak: site + 'suzaku.flatpakref',
    apt: site + 'suzaku.sources',
    winget: repo + '/releases/latest/download/suzaku-winget.zip',
    scoop: repo + '/releases/latest/download/suzaku.json',
  };
  for (const id of ['linux', 'homebrew', 'flatpak', 'chocolatey', 'apt', 'winget', 'scoop']) {
    const svg = read('../assets/install/' + id + '.svg');
    assert.doesNotMatch(svg, /<script|<image|<foreignObject|href=/i);
    const target = readme.split('"><img src="website/assets/install/' + id + '.svg"')[0].split('<a href="').at(-1);
    if (id === 'chocolatey') {
      assert.ok(target.startsWith(repo + '/releases/download/'));
      assert.match(target, /\/v(\d+\.\d+\.\d+)\/suzaku\.\1\.nupkg$/);
    } else {
      assert.equal(target, installers[id]);
    }
    assert.ok(html.includes('href="#' + id + '"><img src="./assets/install/' + id + '.svg"'));
    assert.equal(html.split('id="' + id + '" class="package-panel"').length, 2);
  }
  for (const command of [
    'brew tap fredddi43/suzaku ' + repo + '.git', 'brew install --cask fredddi43/suzaku/suzaku',
    'choco install suzaku --source .', 'flatpak install --user ' + site + 'suzaku.flatpakref',
    'scoop install https://raw.githubusercontent.com/Fredddi43/suzaku/main/bucket/suzaku.json', 'scoop update suzaku',
    'Expand-Archive .\\suzaku-winget.zip -DestinationPath .\\suzaku-winget',
    'winget install --manifest .\\suzaku-winget --scope machine --silent', '--scope user',
    'sudo apt install suzaku', 'curl -fsSLO ' + site + 'suzaku.sources',
  ]) {
    assert.ok(html.includes(command), command);
    assert.ok(read('../../docs/guides/getting-started.md').includes(command), command);
  }
  const guide = read('../../docs/guides/getting-started.md');
  assert.ok(guide.includes('scoop bucket add suzaku ' + repo + '.git\nscoop install suzaku/suzaku'));
  assert.equal(html.match(/data-action="copy-package"/g)?.length, 6);
});
