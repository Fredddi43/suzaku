// The contact form is the only feature that needs Turnstile. Load it on submit
// so a visitor can browse the site or spend time writing without a live token.
function loadTurnstile() {
  if (window.turnstile) return Promise.resolve(window.turnstile);
  return new Promise((resolve, reject) => {
    const script = document.createElement('script');
    function fail() {
      clearTimeout(timer);
      script.remove();
      reject(new Error('Turnstile unavailable'));
    }
    const timer = setTimeout(fail, 15000);
    script.src = 'https://challenges.cloudflare.com/turnstile/v0/api.js?render=explicit';
    script.onerror = fail;
    script.onload = () => {
      if (!window.turnstile) return fail();
      clearTimeout(timer);
      resolve(window.turnstile);
    };
    document.head.append(script);
  });
}

async function verify(form) {
  const api = await loadTurnstile();
  const slot = form.querySelector('[data-challenge]');
  const project = new URL(form.action).pathname.split('/').pop();
  let widget, timer;
  try {
    return await new Promise((resolve, reject) => {
      function fail() {
        reject(new Error('Turnstile did not complete'));
        return true;
      }
      timer = setTimeout(fail, 180000);
      widget = api.render(slot, {
        sitekey: form.dataset.sitekey,
        action: `contact_${project}`,
        theme: document.documentElement.dataset.pageTheme || 'auto',
        size: slot.clientWidth < 300 ? 'compact' : 'flexible',
        retry: 'never',
        'response-field': false,
        callback: resolve,
        'error-callback': fail,
        'expired-callback': fail,
        'timeout-callback': fail,
        'unsupported-callback': fail,
        'before-interactive-callback': () => slot.scrollIntoView({ block: 'nearest' }),
      });
      if (widget == null) fail();
    });
  } finally {
    clearTimeout(timer);
    if (widget != null) api.remove(widget);
  }
}

export function initContactForm(form, getToken = verify, send = fetch) {
  const { email, message } = form.elements;
  const submit = form.querySelector('button[type="submit"]');
  const label = form.querySelector('[data-submit-label]');
  const status = form.querySelector('[data-contact-status]');
  const initialLabel = label.textContent;

  function report(state, text) {
    status.dataset.state = state;
    status.textContent = text;
  }
  form.addEventListener('input', () => {
    message.setCustomValidity('');
    if (!submit.disabled) report('', '');
  });
  form.addEventListener('submit', async event => {
    event.preventDefault();
    if (submit.disabled) return;
    if (!message.value.trim()) {
      message.setCustomValidity('Enter a message.');
      message.reportValidity();
      return;
    }

    submit.disabled = email.readOnly = message.readOnly = true;
    label.textContent = 'Checking…';
    report('pending', 'Checking for spam with Cloudflare Turnstile…');
    let verified = false;
    try {
      const token = await getToken(form);
      verified = true;
      label.textContent = 'Sending…';
      report('pending', 'Sending your message…');
      const result = await send(form.action, {
        method: 'POST', headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ email: email.value.trim(), message: message.value.trim(), token }),
        credentials: 'omit', redirect: 'error', signal: AbortSignal.timeout(30000),
      });
      if (result.status === 204) {
        form.reset();
        report('sent', 'Message sent. Thanks for getting in touch!');
      } else if (result.status === 429) {
        report('error', 'Please wait a minute before sending again.');
      } else if (result.status === 400 || result.status === 413) {
        report('error', 'Check your email address and message, then try again.');
      } else if (result.status === 403) {
        report('error', 'The spam check was unsuccessful. Please try again.');
      } else {
        report('error', 'The contact service is unavailable. Please try again later.');
      }
    } catch {
      report('error', verified
        ? 'Delivery couldn’t be confirmed. Check your connection and try again.'
        : 'The spam check couldn’t finish. Allow challenges.cloudflare.com and try again.');
    } finally {
      submit.disabled = email.readOnly = message.readOnly = false;
      label.textContent = initialLabel;
    }
  });
  form.hidden = false;
}

if (typeof document !== 'undefined') {
  const form = document.getElementById('contact-form');
  if (form) {
    initContactForm(form);
    document.getElementById('contact-fallback').hidden = true;
  }
}
