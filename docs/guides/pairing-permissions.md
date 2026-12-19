# Pairing and permissions

Pairing proves *which device* it is (per-device key + Host
fingerprint pinning, ADR 0003). The Access grant decides *what it may
do*. Grants are stored per Client on the Host and enforced Host-side
on every operation, including indirect paths (Git hooks, actions, AI
tools) — reconnecting never widens a grant.

## Grant presets

| Capability | Viewer | Developer | Full |
| --- | --- | --- | --- |
| History, diffs, read files | ✓ | ✓ | ✓ |
| Edit files, Git mutations, AI conversations | — | ✓ | ✓ |
| Terminals, arbitrary Host paths, machine admin | — | — | ✓ |

- **New pairings start as Viewer.** The Host owner raises (or scopes)
  the grant in the desktop Remote Access card, or from the CLI:
  `mygitui host admin grant <clientId> <viewer|developer|full>`.
- **Repository scope:** a grant can be limited to selected
  repositories; scoped Clients are confined to those Checkout roots
  (canonicalized, fail-closed) and can never receive Full/shell
  access.
- **Expiry and unattended access** are per-grant fields set at
  approval time; expired grants disconnect live connections.
- The trusted local desktop Client is exempt by design (same OS
  user) — the ladder applies to remote Clients.

## Upgrades and legacy pairings

Pairings created before grants existed have **no grant**. On upgrade
they keep their identity but are **suspended** — remote operations are
refused until the owner reviews and assigns a grant (card or
`host admin grant`, above). A missing grant never silently becomes
Viewer or Full. Local desktop access is unaffected.

## Revoke

- Per device: Remote Access card, or `mygitui host admin revoke <clientId>`.
- Revocation is live: already-connected sockets are re-checked per
  frame and cut immediately, not just refused next login.
- "Revoke all" removes every remote pairing while keeping local
  desktop access. Re-pairing after revocation is a fresh ceremony.

## QR pairing

The desktop can mint a one-time pairing payload
(`mygitui://pair?host=…&fp=…&challenge=…`): single-use, five-minute
expiry, bound to the scanning Client's key at `pair.begin`. Host
approval is still required and the Client still lands as Viewer.
