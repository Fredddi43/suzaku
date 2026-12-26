import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import test from 'node:test';

const read = (path) => readFileSync(new URL(path, import.meta.url), 'utf8');
const html = read('../index.html');
const readme = read('../../README.md');
const site = 'https://fredddi43.github.io/suzaku/';
const source = site + 'altstore-source.json';
const repo = 'https://github.com/Fredddi43/suzaku';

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
  assert.match(html, /data-release="windows"[^>]*>\s*<span><strong>Windows installer/);
  assert.match(html, /data-release="windows-portable"[^>]*>Windows portable ZIP/);
});

test('desktop badges link to unique installer panels and show the public installation commands', () => {
  for (const id of ['linux', 'homebrew', 'flatpak', 'chocolatey', 'apt']) {
    const svg = read('../assets/install/' + id + '.svg');
    assert.doesNotMatch(svg, /<script|<image|<foreignObject|href=/i);
    assert.ok(readme.includes('href="' + site + '#' + id + '"><img src="website/assets/install/' + id + '.svg"'));
    assert.ok(html.includes('href="#' + id + '"><img src="./assets/install/' + id + '.svg"'));
    assert.equal(html.split('id="' + id + '" class="package-panel"').length, 2);
  }
  for (const command of [
    'brew tap fredddi43/suzaku ' + repo + '.git', 'brew install --cask fredddi43/suzaku/suzaku',
    'choco install suzaku --source .', 'flatpak install --user ' + site + 'suzaku.flatpakref',
    'sudo apt install suzaku', 'curl -fsSLO ' + site + 'suzaku.sources',
  ]) {
    assert.ok(html.includes(command), command);
    assert.ok(read('../../docs/guides/getting-started.md').includes(command), command);
  }
  assert.equal(html.match(/data-action="copy-package"/g)?.length, 4);
});
