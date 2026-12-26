// Manual deployment, separate from GitHub Pages. Keep the private bindings in
// memory so neither the public checkout nor a generated config contains them.
import { readFile } from 'node:fs/promises';
import projects from './projects.json' with { type: 'json' };

export function metadata({ CONTACT_TO, CONTACT_FROM, TURNSTILE_SECRET }) {
  if (!CONTACT_TO || !CONTACT_FROM || !TURNSTILE_SECRET) {
    throw new Error('Set CONTACT_TO, CONTACT_FROM and TURNSTILE_SECRET.');
  }
  for (const [id, { name, origin }] of Object.entries(projects)) {
    if (!/^[a-z0-9-]{1,24}$/.test(id) || !name || /[\r\n]/.test(name) ||
        !origin.startsWith('https://') || new URL(origin).origin !== origin) {
      throw new Error(`Invalid contact project: ${id}`);
    }
  }
  return {
    main_module: 'worker.mjs',
    compatibility_date: '2026-12-01',
    observability: { enabled: false },
    limits: { cpu_ms: 10 },
    bindings: [
      { type: 'json', name: 'PROJECTS', json: projects },
      { type: 'plain_text', name: 'CONTACT_FROM', text: CONTACT_FROM },
      { type: 'secret_text', name: 'CONTACT_TO', text: CONTACT_TO },
      { type: 'secret_text', name: 'TURNSTILE_SECRET', text: TURNSTILE_SECRET },
      {
        type: 'send_email', name: 'MAIL',
        destination_address: CONTACT_TO, allowed_sender_addresses: [CONTACT_FROM],
      },
      {
        type: 'ratelimit', name: 'LIMITER', namespace_id: '77310624',
        simple: { limit: 5, period: 60 },
      },
    ],
  };
}

if (import.meta.main) {
  const { CLOUDFLARE_ACCOUNT_ID: account, CLOUDFLARE_API_TOKEN: token } = process.env;
  if (!/^[0-9a-f]{32}$/.test(account ?? '') || !token) {
    throw new Error('Set CLOUDFLARE_ACCOUNT_ID and CLOUDFLARE_API_TOKEN.');
  }
  const body = new FormData();
  body.set('metadata', JSON.stringify(metadata(process.env)));
  const source = await readFile(new URL('./worker.mjs', import.meta.url));
  body.set('worker.mjs', new Blob([source], { type: 'application/javascript+module' }), 'worker.mjs');
  const response = await fetch(`https://api.cloudflare.com/client/v4/accounts/${account}/workers/scripts/project-contact`, {
    method: 'PUT', headers: { Authorization: `Bearer ${token}` }, body, redirect: 'error',
  });
  const result = await response.json();
  if (!response.ok || !result.success) {
    // Never print Cloudflare's response body. Diagnostics may include binding values.
    throw new Error(`Worker upload failed (HTTP ${response.status}, codes ${result.errors?.map(e => e.code)})`);
  }
  console.log('Uploaded project-contact for', Object.keys(projects).join(', '));
}
