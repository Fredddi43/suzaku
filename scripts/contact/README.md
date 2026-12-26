# Shared contact form

GitHub Pages serves the website. A separate Cloudflare Worker named
`project-contact` forwards contact messages to one verified inbox. The browser
provides an email address for replies, plain text and a Turnstile token. Only
the Worker sets the sender, recipient and project name in the subject.

## Add a project

1. Add an entry to [projects.json](projects.json). For a project whose homepage
   is `https://example.org/gallery/`, the entry is
   `"gallery": { "name": "Gallery", "origin": "https://example.org" }`.
   Use the exact HTTPS origin without a path or trailing slash. IDs accept up
   to 24 lowercase letters, digits or hyphens.
2. Add the hostname to the **Project contact forms** managed Turnstile widget
   if it is new. Keep the existing hostnames. Deploy the updated Worker.
3. Copy the `#contact` section in [index.html](../../website/index.html) and
   [contact.mjs](../../website/src/contact.mjs) into the other site. Load the
   module with `<script type="module" src="./src/contact.mjs"></script>`.
   Keep the same public widget site key. Change the form action to
   `https://project-contact.fredddi43.workers.dev/v1/gallery`. Adjust the copy,
   styles and privacy link for that project.
4. Check the new page and the existing form. Turnstile loads on submission.
   The module derives the action `contact_gallery` from the URL. The Worker
   checks the origin, the verified hostname and the action before sending.
   Projects sharing a Pages origin also share its browser trust boundary.

## Deployment

Deploy from a trusted checkout with Node.js 24. The Pages workflow never
needs access to Cloudflare. Set the following in the deployment environment
without writing them to the website or repository.

| Variable | Purpose |
| --- | --- |
| `CLOUDFLARE_ACCOUNT_ID` | Account that owns the Worker |
| `CLOUDFLARE_API_TOKEN` | Worker script edit permission for this account |
| `CONTACT_FROM` | Fixed sender on a domain enabled for Cloudflare Email Sending |
| `CONTACT_TO` | Single verified Cloudflare destination address |
| `TURNSTILE_SECRET` | Private key paired with the form’s public Turnstile site key |

Run these commands from the repository root.

```sh
node --test scripts/test_contact.mjs website/tests/contact.test.mjs
node scripts/contact/deploy.mjs
```

The upload replaces the code, bindings and project list on `project-contact`.
The email binding restricts delivery to the configured sender and inbox.
For a first deployment, enable the Worker's `workers.dev` address in
Cloudflare and use that hostname in each form. Preview URLs can stay off.
Redeploy after rotating secrets or changing the list of projects.

## Verification

The tests simulate Turnstile and email delivery. For browser tests, use
[Cloudflare’s test keys](https://developers.cloudflare.com/turnstile/troubleshooting/testing/)
with local test bindings. Keep the production widget and mailbox out of
automated submissions. The form retains the draft on failure and resets
only after the mail binding accepts a request. A successful request returns
HTTP 204. The rate limiter allows approximately five attempts per minute per
IP address at each Cloudflare location across all projects.
