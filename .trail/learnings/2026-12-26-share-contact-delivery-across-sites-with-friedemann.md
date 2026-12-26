---
title: Share contact delivery across sites with a single verified inbox
author: Friedemann
date: 2026-12-26
branch: site/contact-and-plugins
touches:
  - website/index.html
  - website/src/contact.mjs
  - scripts/contact/projects.json
  - scripts/contact/worker.mjs
  - scripts/contact/deploy.mjs
---

## Decided
GitHub Pages hosts the static site. Keep the six direct download links together and place Browse plugins immediately below them. Each contact form uses a project ID from its endpoint. Add sites in scripts/contact/projects.json and the managed Turnstile hostname list, then deploy the Worker separately. The verified destination and sender are locked by the mail binding.

## Tried and ruled out
Several Pages projects can share a hostname, so hostname checks alone cannot identify a project. Check the verified Turnstile action as well. Keep the widget off the page until Send to avoid contacting the service while browsing.

## Watch out
Use the compact Turnstile widget when the form has less than 300 pixels of space. Test with the provider’s dummy widget and a simulated mailbox. Keep live addresses and secrets out of the published site and logs.
