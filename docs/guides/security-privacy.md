# Security and privacy model

Short version: your code stays on your computers, remote access is
off until you turn it on, everything remote is encrypted and
permission-checked on the Host, and there is no telemetry.

## Boundaries

- **LAN-only by default:** listeners bind only after explicit
  enablement; no accounts, no cloud relay required, no port
  forwarding is set up for you. VPN addresses (Tailscale/WireGuard)
  work as ordinary reachable addresses.
- **Encryption + pinning:** Host↔Client traffic is TLS (WSS). The
  Host has a pinned identity fingerprint; Android pairing verifies it
  cryptographically. Browsers rely on their certificate store (see
  [Browser and PWA](browser-pwa.md)).
- **Least privilege:** per-Client grants (Viewer default), optional
  repository scoping, live revocation — see
  [Pairing and permissions](pairing-permissions.md). A Viewer cannot
  mutate, and a repo-scoped Client cannot escape its roots even via
  sessionless file operations.
- **Sensitive operations** (force push, hard reset, deletes, security
  settings) require the applicable grant plus confirmation UX;
  Full access is still your OS user's privileges — treat a Full
  grant like handing over the keyboard.

## Data handling

- **No telemetry/ads/crash reporting.** Diagnostics stay local
  (`mygitui host admin export-logs` writes a file you choose to share).
  External network calls happen only for features you configure
  (e.g. GitHub, AI providers, updates you approve).
- **Offline:** closing/disconnecting a Client never stops Host work;
  terminals and jobs persist Host-side and reattach. The PWA service
  worker caches only the app shell — never repository data. An
  opt-in encrypted repository cache is planned, not yet shipped;
  until then, offline Clients show the shell without repo data.
- **AI approvals:** unanswered asks auto-reject (never
  auto-approve) — 5 min default for Browser/Android Clients, 2 min on
  desktop, configurable in AI settings. Expired asks can be requested
  again.

## Known gaps (tracked, not hidden)

- Full persistent audit history (30-day searchable log) is planned;
  today the Remote Access card + pairing store show current state.
- Android app locking (biometric) and encrypted offline repo cache
  are planned M5/M6 items; see the
  [Release checklist](release-checklist.md) for exact status per
  milestone.
