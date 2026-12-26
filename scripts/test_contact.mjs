import assert from 'node:assert/strict';
import test from 'node:test';
import { metadata } from './contact/deploy.mjs';
import { handleContact } from './contact/worker.mjs';

const home = 'https://fredddi43.github.io';
const fields = { email: 'alex+art@example.org', message: '  こんにちは\n<example>  ', token: 'proof' };
const config = {
  CONTACT_TO: 'owner@example.org', CONTACT_FROM: 'contact@example.com', TURNSTILE_SECRET: 'stub',
};

function setup() {
  const mail = [];
  const checks = [];
  const limits = [];
  const env = {
    ...config,
    PROJECTS: {
      suzaku: { name: 'Suzaku', origin: home },
      second: { name: 'Another project', origin: 'https://example.org' },
    },
    MAIL: { async send(payload) { mail.push(payload); return { messageId: 'id' }; } },
    LIMITER: { async limit({ key }) { limits.push(key); return { success: true }; } },
  };
  const proof = { success: true, hostname: 'fredddi43.github.io', action: 'contact_suzaku' };
  async function submit({ origin = home, path = '/v1/suzaku', method = 'POST', type = 'application/json',
    body = JSON.stringify(fields), verify = async (url, options) => {
      checks.push([url, options]);
      return Response.json(proof);
    } } = {}) {
    const headers = new Headers({ 'Content-Type': type, 'CF-Connecting-IP': '192.0.2.1' });
    if (origin) headers.set('Origin', origin);
    const request = new Request('https://test.example' + path, {
      headers, method, ...(method === 'POST' && { body, duplex: 'half' }),
    });
    return handleContact(request, env, verify);
  }
  return { submit, proof, mail, checks, limits, env };
}

test('deployment binds the configured sender, single inbox and per-minute limit', () => {
  assert.throws(() => metadata({}));
  const bindings = Object.fromEntries(metadata(config).bindings.map(b => [b.name, b]));
  assert.equal(bindings.PROJECTS.json.suzaku.origin, home);
  assert.equal(bindings.CONTACT_TO.type, 'secret_text');
  assert.equal(bindings.TURNSTILE_SECRET.type, 'secret_text');
  assert.equal(bindings.MAIL.destination_address, bindings.CONTACT_TO.text);
  assert.deepEqual(bindings.MAIL.allowed_sender_addresses, [bindings.CONTACT_FROM.text]);
  assert.deepEqual(bindings.LIMITER.simple, { limit: 5, period: 60 });
});

test('CORS permits only the registered project origin and POST with JSON', async () => {
  const { submit, mail, checks, limits } = setup();
  const preflight = await submit({ method: 'OPTIONS' });
  assert.equal(preflight.status, 204);
  assert.equal(preflight.headers.get('Access-Control-Allow-Origin'), home);
  assert.equal(preflight.headers.get('Access-Control-Allow-Methods'), 'POST');
  assert.equal(preflight.headers.get('Access-Control-Allow-Headers'), 'Content-Type');
  for (const origin of [null, 'null', home + '.example.org', 'http://fredddi43.github.io', 'https://example.org']) {
    for (const method of ['POST', 'OPTIONS']) {
      const result = await submit({ method, origin });
      assert.equal(result.status, 403);
      assert.equal(result.headers.has('Access-Control-Allow-Origin'), false);
    }
  }
  for (const path of ['/', '/v1/constructor', '/v1/unknown', '/v1/suzaku/more']) {
    assert.equal((await submit({ path })).status, 404);
  }
  assert.equal((await submit({ method: 'GET' })).status, 405);
  assert.equal((await submit({ type: 'text/plain' })).status, 415);
  assert.equal(limits.length + checks.length + mail.length, 0);
});

test('only Siteverify success for this hostname and project reaches the mailbox', async () => {
  const { submit, proof, mail, checks, limits } = setup();
  const result = await submit({ type: 'application/json; charset=utf-8' });
  assert.equal(result.status, 204);
  assert.equal(result.headers.get('Access-Control-Allow-Origin'), home);
  assert.equal(result.headers.get('Cache-Control'), 'no-store');
  assert.equal(await result.text(), '');
  assert.deepEqual(limits, ['192.0.2.1']);
  assert.equal(checks.length, 1);
  const [[url, options]] = checks;
  assert.equal(url, 'https://challenges.cloudflare.com/turnstile/v0/siteverify');
  assert.equal(options.method, 'POST');
  assert.deepEqual(Object.fromEntries(options.body), {
    secret: config.TURNSTILE_SECRET, response: fields.token, remoteip: '192.0.2.1',
  });
  assert.deepEqual(mail, [{
    to: config.CONTACT_TO, from: config.CONTACT_FROM, replyTo: fields.email,
    subject: '[Suzaku] Website contact', text: 'Reply to: alex+art@example.org\n\nこんにちは\n<example>',
  }]);
  const second = { path: '/v1/second', origin: 'https://example.org' };
  assert.equal((await submit(second)).status, 403);
  proof.hostname = 'example.org';
  assert.equal((await submit(second)).status, 403);
  proof.action = 'contact_second';
  assert.equal((await submit(second)).status, 204);
  assert.equal(mail.length, 2);
  assert.equal(mail[1].to, config.CONTACT_TO);
  assert.equal(mail[1].subject, '[Another project] Website contact');
});

test('invalid input, headers and oversized requests stop before Siteverify', async () => {
  const { submit, mail, checks } = setup();
  for (const body of ['{', '[]', 'null', 'false', '1', '""', '{}']) {
    assert.equal((await submit({ body })).status, 400);
  }
  for (const override of [
    { token: undefined }, { token: ' ' }, { token: 'a'.repeat(2049) },
    { message: [] }, { message: '\n ' }, { message: 'x'.repeat(4001) },
    { to: 'other@example.com' }, { from: 'elsewhere' }, { project: 'second' }, { subject: 'Spoof' },
    ...[null, ['a@b.com'], 'a@b', 'x@a@example.com', 'a..b@example.com', 'a@-example.org',
      'a@example.com,other@example.com', 'a@example.com\r\nBcc: b@example.com',
      'a@example.com\n', 'a'.repeat(65) + '@example.com'].map(email => ({ email })),
  ]) {
    assert.equal((await submit({ body: JSON.stringify({ ...fields, ...override }) })).status, 400);
  }
  const stream = new ReadableStream({ start(controller) {
    controller.enqueue(new Uint8Array(32000));
    controller.enqueue(new Uint8Array(769));
    controller.close();
  } });
  assert.equal((await submit({ body: stream })).status, 413);
  assert.equal(checks.length + mail.length, 0);
});

test('failed, expired or mismatched verification and service outages never send', async () => {
  const { submit, proof, env, checks, mail } = setup();
  for (const change of [{ success: false }, { success: 'true' }, { hostname: 'localhost' },
    { action: undefined }, { action: 'contact_second' }]) {
    const res = await submit({ verify: async () => Response.json({ ...proof, ...change }) });
    assert.equal(res.status, 403);
  }
  const fail = async () => { throw new Error('private provider detail'); };
  for (const verify of [fail, async () => new Response(null, { status: 500 }), async () => new Response('bad')]) {
    assert.equal((await submit({ verify })).status, 503);
  }
  env.LIMITER.limit = fail;
  assert.equal((await submit()).status, 503);
  env.LIMITER.limit = async () => ({ success: false });
  const limited = await submit();
  assert.equal(limited.status, 429);
  assert.equal(limited.headers.get('Retry-After'), '60');
  assert.equal(checks.length + mail.length, 0);
});

test('delivery errors are recoverable without disclosing provider details', async () => {
  const { submit, env } = setup();
  env.MAIL.send = async () => { throw new Error(config.CONTACT_TO); };
  const res = await submit();
  assert.equal(res.status, 503);
  assert.equal(res.headers.get('Access-Control-Allow-Origin'), home);
  assert.equal(await res.text(), '');
});
