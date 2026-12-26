// One verified mailbox serves every project. Route and Turnstile action must agree,
// including when several projects share a GitHub Pages origin.
const VERIFY = 'https://challenges.cloudflare.com/turnstile/v0/siteverify';
const MAX_BYTES = 32 * 1024;

async function readSubmission(request) {
  // A streaming request can omit Content-Length. Bound it before parsing JSON.
  if (Number(request.headers.get('Content-Length')) > MAX_BYTES) return;
  const bytes = new Uint8Array(MAX_BYTES);
  let size = 0;
  for await (const chunk of request.body) {
    if (size + chunk.length > MAX_BYTES) return;
    bytes.set(chunk, size);
    size += chunk.length;
  }
  return JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(bytes.subarray(0, size)));
}

function validEmail(email) {
  if (typeof email !== 'string' || email.length > 254 || /[\s,;<>]/.test(email)) return false;
  const [local, domain, extra] = email.split('@');
  return extra === undefined && !!domain && local.length <= 64 &&
    /^[a-z0-9!#$%&'*+/=?^_`{|}~-]+(?:\.[a-z0-9!#$%&'*+/=?^_`{|}~-]+)*$/i.test(local) &&
    domain.includes('.') && domain.split('.').every(label =>
      /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/i.test(label));
}

export async function handleContact(request, env, verify = fetch) {
  const { pathname } = new URL(request.url);
  const id = /^\/v1\/([a-z0-9-]{1,24})$/.exec(pathname)?.[1];
  if (!id || !Object.hasOwn(env.PROJECTS, id)) return new Response(null, { status: 404 });
  const project = env.PROJECTS[id];
  const origin = request.headers.get('Origin');
  if (!origin || origin !== project.origin) return new Response(null, { status: 403 });

  const headers = {
    'Access-Control-Allow-Origin': origin,
    'Cache-Control': 'no-store',
    Vary: 'Origin',
  };
  const respond = (status, extra) => new Response(null, { status, headers: { ...headers, ...extra } });
  if (request.method === 'OPTIONS') {
    return respond(204, {
      'Access-Control-Allow-Methods': 'POST',
      'Access-Control-Allow-Headers': 'Content-Type',
      'Access-Control-Max-Age': '600',
    });
  }
  if (request.method !== 'POST') return respond(405, { Allow: 'POST, OPTIONS' });
  if (request.headers.get('Content-Type')?.split(';')[0].trim().toLowerCase() !== 'application/json') {
    return respond(415);
  }
  const ip = request.headers.get('CF-Connecting-IP');
  try {
    const limit = await env.LIMITER.limit({ key: ip || 'unknown' });
    if (!limit.success) return respond(429, { 'Retry-After': '60' });
  } catch {
    return respond(503);
  }

  let data;
  try {
    data = await readSubmission(request);
  } catch {
    return respond(400);
  }
  if (data === undefined) return respond(413);
  if (!data || typeof data !== 'object' || Array.isArray(data)) return respond(400);
  const { email, message, token } = data;
  if (Object.keys(data).length !== 3 || !validEmail(email) ||
      typeof message !== 'string' || !message.trim() || message.length > 4000 ||
      typeof token !== 'string' || !token.trim() || token.length > 2048) {
    return respond(400);
  }

  try {
    const result = await verify(VERIFY, {
      method: 'POST',
      body: new URLSearchParams({ secret: env.TURNSTILE_SECRET, response: token, ...(ip && { remoteip: ip }) }),
      signal: AbortSignal.timeout(10000),
    });
    if (!result.ok) return respond(503);
    const check = await result.json();
    if (check.success !== true || check.hostname !== new URL(origin).hostname ||
        check.action !== `contact_${id}`) return respond(403);

    // Only a validated single address is allowed in Reply-To. All user text is plain text.
    await env.MAIL.send({
      to: env.CONTACT_TO,
      from: env.CONTACT_FROM,
      replyTo: email,
      subject: `[${project.name}] Website contact`,
      text: `Reply to: ${email}\n\n${message.trim()}`,
    });
    return respond(204);
  } catch {
    // Provider exceptions can include addresses or message content.
    return respond(503);
  }
}

export default {
  fetch(request, env) {
    return handleContact(request, env);
  },
};
