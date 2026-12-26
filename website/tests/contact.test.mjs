import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { initContactForm } from '../src/contact.mjs';

const read = file => readFileSync(new URL(file, import.meta.url), 'utf8');
const html = read('../index.html');
const action = html.match(/<form id="contact-form"[^>]*action="([^"]+)"/)?.[1];

test('plugin directory directly follows the six hero links and Contact is reachable on every page', () => {
  const hero = html.match(/<nav class="hero-platforms"[^>]*>([\s\S]*?)<\/nav>\s*<a class="hero-plugins" href="\.\/plugins\.html">/);
  assert.equal(hero?.[1].match(/<a /g).length, 6);
  for (const [page, href] of [[html, '#contact'], [read('../plugins.html'), './index.html#contact'],
    [read('../privacy.html'), './index.html#contact']]) {
    for (const area of ['nav-links', 'mobile-nav-drawer', 'footer-links']) {
      assert.ok(page.split(`class="${area}"`)[1].split('</nav>')[0].includes(`href="${href}"`), area);
    }
  }
  assert.equal(action, 'https://project-contact.fredddi43.workers.dev/v1/suzaku');
  assert.match(html, /data-sitekey="0x[\w-]+"/);
  assert.doesNotMatch(html, /<script[^>]+challenges\.cloudflare\.com/);
  assert.match(html, /<input id="contact-email" type="email" name="email" autocomplete="email"/);
  assert.match(html, /<textarea id="contact-message"[^>]*maxlength="4000" required/);
  assert.match(html, /data-contact-status role="status" aria-live="polite"/);
  assert.match(read('../privacy.html'), /Turnstile[\s\S]*Gmail/);
});

function formFixture(getToken, send) {
  const submit = { disabled: false };
  const label = { textContent: 'Send message' };
  const status = { dataset: {} };
  const email = { value: 'alex@example.org' };
  const message = {
    value: '  A question\n写真  ',
    setCustomValidity(text) { this.validationMessage = text; },
    reportValidity() { this.reported = true; },
  };
  const events = {};
  const form = {
    hidden: true, action, elements: { email, message },
    reset() { message.value = ''; email.value = ''; },
    addEventListener(event, handler) { events[event] = handler; },
    querySelector(selector) {
      return { 'button[type="submit"]': submit, '[data-submit-label]': label, '[data-contact-status]': status }[selector];
    },
  };
  initContactForm(form, getToken, send);
  assert.equal(form.hidden, false);
  return { submit, email, message, status, label, input: events.input, post: () => events.submit({ preventDefault() {} }) };
}

test('checks only on submit, blocks concurrent sends and clears only an accepted message', async () => {
  const tokens = [];
  const requests = [];
  const form = formFixture(() => new Promise(resolve => tokens.push(resolve)), async (url, options) => {
    requests.push([url, options]);
    return { status: 204 };
  });
  form.input();
  assert.equal(tokens.length, 0);
  const pending = form.post();
  await form.post();
  assert.equal(form.submit.disabled, true);
  assert.equal(form.message.readOnly, true);
  assert.equal(requests.length, 0);
  assert.equal(tokens.length, 1);
  tokens[0]('checked');
  await pending;
  assert.equal(requests.length, 1);
  const [[url, options]] = requests;
  assert.equal(url, action);
  assert.equal(options.method, 'POST');
  assert.equal(options.credentials, 'omit');
  assert.deepEqual(JSON.parse(options.body), { email: 'alex@example.org', message: 'A question\n写真', token: 'checked' });
  assert.equal(form.message.value, '');
  assert.equal(form.email.value, '');
  assert.equal(form.status.dataset.state, 'sent');
  assert.equal(form.label.textContent, 'Send message');
  assert.equal(form.submit.disabled, false);
});

test('invalid input, blocked captcha and failed delivery retain the draft for retry', async () => {
  let calls = 0;
  const blocked = formFixture(async () => { throw new Error('offline'); }, () => { calls++; });
  blocked.message.value = '   ';
  await blocked.post();
  assert.equal(blocked.message.reported, true);
  blocked.message.value = 'Try again';
  blocked.input();
  assert.equal(blocked.message.validationMessage, '');
  await blocked.post();
  assert.equal(calls, 0);
  assert.equal(blocked.message.value, 'Try again');
  assert.equal(blocked.submit.disabled, false);
  assert.equal(blocked.status.dataset.state, 'error');

  for (const status of [400, 403, 413, 429, 503, 200, null]) {
    const form = formFixture(async () => 'checked', async () => {
      if (status === null) throw new Error('connection lost');
      return { status };
    });
    await form.post();
    assert.equal(form.email.value, 'alex@example.org');
    assert.equal(form.message.value, '  A question\n写真  ');
    assert.equal(form.status.dataset.state, 'error');
    if (status === 429) assert.match(form.status.textContent, /minute/);
    assert.equal(form.submit.disabled, false);
    assert.equal(form.message.readOnly, false);
    form.input();
    assert.equal(form.status.textContent, '');
  }
});
