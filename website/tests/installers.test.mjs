import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {readFileSync} from 'node:fs';
import test from 'node:test';
import { initDownload, suggestedDownload } from '../src/landing.mjs';

const read = (path) => readFileSync(new URL(path, import.meta.url), 'utf8');
const html = read('../index.html');
const readme = read('../../README.md');
const site = 'https://fredddi43.github.io/suzaku/';
const source = site + 'altstore-source.json';
const repo = 'https://github.com/Fredddi43/suzaku';
const storeInstaller = 'https://get.microsoft.com/installer/download/9NDL6WX7CZ6B';
const storeListing = 'https://apps.microsoft.com/detail/9NDL6WX7CZ6B';
const chromeListing = 'https://chromewebstore.google.com/detail/suzaku-clipper/fllbbkeecmpkjfdpfjkbaklhfclpebhn';

test('downloads precede the screenshot on GitHub and the optional browser preview on Pages', () => {
  const beforeScreenshot = readme.split('docs/screenshots/')[0];
  const hero = html.match(/<section class="hero"[\s\S]*?<\/section>/)[0];
  assert.match(hero, /id="hero-download" class="btn btn-primary [^"]+" href="#downloads"/);
  assert.doesNotMatch(html.split('id="downloads"')[0], /href="#demo"|jump-demo/);
  assert.ok(html.indexOf('id="downloads"') < html.indexOf('id="why-suzaku"'));
  assert.match(html, /id="contribute"[\s\S]*<details id="demo" class="demo-section">/);
  const buttons = /<a href="([^"]+)"><img src="website\/assets\/install\/download-([a-z-]+)\.svg"/g;
  const top = [...beforeScreenshot.split('**Suzaku Clipper**')[0].matchAll(buttons)].map(([, href, name]) => [name, href]);
  const downloads = [...readme.split('## Downloads\n')[1].matchAll(buttons)].map(([, href, name]) => [name, href]);
  assert.deepEqual(downloads, top);
  assert.deepEqual(top.map(([name]) => name), ['microsoft-store', 'app-store', 'windows', 'macos', 'linux', 'ios', 'android']);
  const direct = Object.fromEntries(top);
  assert.equal(direct['microsoft-store'], storeInstaller);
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
    const image = 'src="./' + file + '"';
    const store = name === 'app-store' || name === 'microsoft-store';
    const icon = store ? image : '<use href="./' + file + '#mark"/>';
    if (!store) assert.match(badge, /id="mark"/);
    const platform = name === 'linux' ? 'linux-appimage' : name;
    const target = store
      ? 'href="' + direct[name] + '"'
      : 'data-release="' + platform + '" href="' + repo + '/releases"';
    for (const [section, mark] of [[hero, icon], [cards, icon], [more, image]]) {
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

test('official stores lead each download group and precede the standalone files', () => {
  for (const group of [readme.split('docs/screenshots/')[0], readme.split('## Downloads\n')[1]]) {
    const row = group.match(/<p align="center">([\s\S]*?)<\/p>/)[1];
    assert.match(row, /download-microsoft-store\.svg" width="294"/);
    assert.match(row, /download-app-store\.svg" width="240"/);
    assert.equal(row.match(/<a /g).length, 2);
  }
  for (const id of ['hero-platforms', 'direct-downloads']) {
    const group = html.split('<nav class="' + id + '"')[1].split('</nav>')[0];
    const first = group.split('data-release=')[0];
    assert.ok(first.includes(storeInstaller));
    assert.ok(first.includes('https://apps.apple.com/app/id6844010636'));
  }
  for (const id of ['microsoft-store-download', 'app-store-download']) {
    assert.match(html, new RegExp('</h3>\\s*<a id="' + id + '"'));
  }
});

test('store availability and Windows signing guidance stay current across download surfaces', () => {
  const storeBadge = read('../assets/install/download-app-store.svg');
  const windowsBadge = read('../assets/install/download-windows.svg');
  // Unmodified https://developer.apple.com/assets/elements/badges/download-on-the-app-store.svg
  assert.equal(createHash('sha256').update(storeBadge).digest('hex'),
    'a26fc5b38380272c92e9019a2eb8b45542a66814b3e2b203772db8904b9fb99f');
  assert.doesNotMatch(storeBadge + html, /in review|opens after approval|seeking code signing/i);
  assert.doesNotMatch(windowsBadge, /unsigned/i);
  for (const page of [html, readme]) {
    assert.doesNotMatch(page, /App Store[^<\n]*in review/i);
    assert.doesNotMatch(page, /unsigned|unknown publisher|smartscreen/i);
    assert.ok(page.includes(storeListing));
    assert.ok(page.includes(storeInstaller));
    assert.ok(page.includes('winget install --id 9NDL6WX7CZ6B --source msstore --exact'));
    assert.ok(page.includes(chromeListing));
    assert.ok(page.includes(repo + '"') || page.includes('](' + repo + ')'));
  }
});

test('Windows promotes Microsoft’s signed installer independently of the GitHub MSI', () => {
  const listing = {
    href: html.match(/id="hero-microsoft-store"[^>]*href="([^"]+)"/)[1],
    setAttribute(name, value) { this[name] = value; },
  };
  const primary = { replaceWith(item) { this.replacement = item; } };
  const all = { hidden: true };
  const detail = {};
  initDownload({
    getElementById: id => ({
      'hero-download': primary, 'hero-microsoft-store': listing, 'download-detail': detail,
    })[id],
    querySelector: selector => selector === '[data-all-downloads]' ? all : null,
  }, { platform: 'Win32' });
  assert.equal(primary.replacement, listing);
  assert.equal(listing.href, storeInstaller);
  assert.equal(listing['aria-describedby'], 'download-detail');
  assert.match(detail.textContent, /Microsoft-signed Store installer/);
  assert.equal(all.hidden, false);
  // Microsoft’s official en-us dark badge, with LF line endings.
  assert.equal(createHash('sha256').update(read('../assets/install/download-microsoft-store.svg')).digest('hex'),
    'e7e6f8b2df6b51d5343f86000b387b176145efb0ab82e2ef1954cc04f922e21e');
});

test('iOS recommends the App Store independently of the sideloaded IPA release', () => {
  const listing = {
    href: html.match(/id="hero-app-store"[^>]*href="([^"]+)"/)[1],
    setAttribute(name, value) { this[name] = value; },
  };
  const primary = { replaceWith(item) { this.replacement = item; } };
  const all = { hidden: true };
  const detail = {};
  const card = { parentElement: { prepend: item => assert.equal(item, card) } };
  const doc = {
    getElementById: id => ({
      'hero-download': primary, 'ios-downloads': card, 'hero-app-store': listing, 'download-detail': detail,
    })[id],
    querySelector: selector => selector === '[data-all-downloads]' ? all : null,
  };
  initDownload(doc, { platform: 'MacIntel', maxTouchPoints: 5 });
  assert.equal(primary.replacement, listing);
  assert.equal(listing.href, 'https://apps.apple.com/app/id6844010636');
  assert.equal(listing['aria-describedby'], 'download-detail');
  assert.match(detail.textContent, /\$3\.99.*Free IPA/);
  assert.equal(all.hidden, false);
  assert.doesNotMatch(suggestedDownload({ platform: 'Win32' })[2], /unsigned|unknown publisher/i);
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

test('a missing mobile card does not break the chooser or the official iPhone badge', () => {
  const primary = { href: '#downloads', replaceWith(item) { this.replacement = item; } };
  const all = { hidden: true };
  const nodes = { 'hero-download': primary, 'download-detail': {} };
  const doc = {
    getElementById: id => nodes[id],
    querySelector: selector => selector === '[data-all-downloads]' ? all : null,
  };
  const phone = { userAgent: 'iPhone' };
  initDownload(doc, phone);
  initDownload(doc, { userAgent: 'Android' });
  assert.equal(primary.href, '#downloads');
  assert.equal(primary.replacement, undefined);
  assert.ok(all.hidden);

  const badge = { setAttribute() {} };
  nodes['hero-app-store'] = badge;
  initDownload(doc, phone);
  assert.equal(primary.replacement, badge);
  assert.ok(!all.hidden);
});

test('Clipper badges link directly to the published stores on Pages and GitHub', () => {
  const listing = 'https://microsoftedge.microsoft.com/addons/detail/clmdefoepemipoogookdoacbpbpbcjid';
  const firefoxListing = 'https://addons.mozilla.org/en-US/firefox/addon/suzaku-clipper/';
  const clipper = html.split('<nav class="clipper-install-links"')[1].split('</nav>')[0];
  assert.match(clipper, /Safari · iPhone &amp; iPad/);
  for (const [group, prefix] of [
    [clipper, './'],
    [readme.split('**Suzaku Clipper**')[1].split('</p>')[0], 'website/'],
    [read('../../extensions/browser/README.md').split('## Features')[0], '../../website/'],
  ]) {
    for (const [url, image] of [
      [chromeListing, 'chrome-web-store.png'],
      [listing, 'edge-add-ons.png'],
      [firefoxListing, 'firefox-add-ons.png'],
      ['https://apps.apple.com/app/id6844010636', 'download-app-store.svg'],
    ]) {
      const link = group.split('href="' + url + '">')[1]?.split('</a>')[0];
      assert.ok(link?.includes('src="' + prefix + 'assets/install/' + image + '"'), image);
    }
  }
  // Mozilla Extension Workshop's original 172 × 60 Get the Add-on badge.
  const firefoxBadge = readFileSync(new URL('../assets/install/firefox-add-ons.png', import.meta.url));
  assert.equal(createHash('sha256').update(firefoxBadge).digest('hex'),
    '5a0f222e5f9f0ef025f969c38bee064dd05206bde1ccaca978ae136bf441b74e');
  // English_Get it from Microsoft Edge.png from microsoft/MicrosoftEdge-Extensions.
  const edgeBadge = readFileSync(new URL('../assets/install/edge-add-ons.png', import.meta.url));
  assert.equal(createHash('sha256').update(edgeBadge).digest('hex'),
    'aec0b32d7f8e658b7d2b226be5b1befffdcc43cbe9334882e4e3d3ace40dc458');
  for (const page of [readme, read('../../extensions/browser/README.md'), read('../../docs/guides/mobile-and-extensions.md')]) {
    assert.ok(page.includes('](' + listing + ')'));
    assert.ok(page.includes('](' + chromeListing + ')'));
    assert.ok(page.includes('](' + firefoxListing + ')'));
    assert.doesNotMatch(page, /(?:Chrome Web Store|Firefox Add-ons|AMO).*in review/i);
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
  const links = [...readme.matchAll(/\[(Windows MSI|Portable ZIP)\]\(([^)]+)\)/g)];
  assert.deepEqual(links.map(([,label,url]) => [label, url]), [
    ['Windows MSI', repo + '/releases/latest/download/suzaku-windows-x86_64.msi'],
    ['Portable ZIP', repo + '/releases/latest/download/suzaku-windows-x86_64.zip'],
  ]);
  assert.match(html, /data-release="windows"[^>]*>\s*(?:<svg[^>]*>.*?<\/svg>\s*)?<span><strong>Windows MSI/);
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
  assert.equal(html.match(/data-action="copy-package"/g)?.length, 7);
});
