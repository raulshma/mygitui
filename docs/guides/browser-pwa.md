# Browser and PWA Client

Any modern browser can use a Host directly — nothing to install.

## Open and pair

1. On the computer, enable **Remote Access** in the Hosts panel
   (default port 9410).
2. Browse to `https://<host-address>:9410` (the Remote Access card
   lists the exact addresses, including the `.local` hostname).
3. Accept the Host's self-signed certificate (below), then enter the
   six-digit pairing code shown on the Host side (desktop Hosts panel,
   or `mygitui host admin pair-code`).
4. The Host owner reviews the new Client in the Remote Access card.
   New pairings are **Viewer** until granted more in
   [Pairing and permissions](pairing-permissions.md).

A browser Client only ever talks to the Host that served it. Paired
identities persist in the browser, so refreshes and Host restarts
reconnect without re-pairing.

## Certificate trust and the PWA

The Host serves a self-signed TLS certificate covering `localhost`,
the machine hostname, and its LAN address. Browsers require this:

- **Page access:** accept the certificate warning once per browser.
- **Installable PWA / offline shell:** Chromium-family browsers only
  register a service worker on a *trusted* origin — with an untrusted
  self-signed cert the app still works as a normal page, but install
  and offline relaunch stay unavailable. To enable them, trust the
  Host certificate in your OS/browser certificate store (export it
  from the Host), or use the Android app, which pins the Host
  fingerprint at pairing time instead.

When installable, the in-app install chip offers installation; a
waiting Host update offers Reload instead of swapping code silently.
The service worker caches only the app shell and static assets —
repository data is never put in that cache (see
[Security and privacy](security-privacy.md)).

## Current limits

- Officially supported: current and previous major versions of
  Chrome, Edge, Firefox, and Safari, with capability detection where
  browsers differ (install prompts, storage).
- If the Host's IP changes, a bookmarked browser URL stops working
  (browser identity is origin-bound); use the `.local` hostname or
  re-pair at the new address. The Android app rediscovers by pinned
  identity instead.
