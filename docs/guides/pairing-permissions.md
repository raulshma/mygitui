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
- **Running the assistant on this machine takes Full.** Its opencode
  runs with the Host user's privileges, so *Where AI runs* offers this
  machine only to Clients holding an unrestricted Full grant; Viewer,
  Developer and repository-limited Clients see it in the list with
  that reason (ADR 0015, 0019).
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

## Pairing by code

A six-digit code is for first contact, and it is trust on first use:
the Client shows the fingerprint the Host presented, and the code is
only worth typing once it matches the one on the Host's own screen.
Everything after that is pinned — the Client keeps the Host's key and
the certificate it presented, and a machine that later presents another
one is refused without asking.

## QR pairing

The desktop can mint a one-time pairing payload
(`mygitui://pair?host=…&port=…&fp=…&challenge=…&pin=…`): single-use, five-minute
expiry, bound to the scanning Client's key at `pair.begin`. Minting it
is the owner's approval — there is no second confirmation — and the
Client still lands as Viewer; raise it with the card or
`host admin grant`. The payload carries the Host's fingerprint and the
pin of its TLS certificate. The app dials pinned to that certificate,
refuses to send the challenge if the machine at that address presents a
different fingerprint, and so does not confirm either. (A QR from an
older Host has no `pin`: the fingerprint is still checked, the dial is
not pinned.)

The device that sets a Host up through the remote setup wizard
([Headless Host](headless-host.md)) pairs the same way, with a challenge
minted over the SSH session, and — being the owner who installed the
Host — is granted Full on it. The machine answering on the network must
present the key and certificate that SSH reported, or pairing is refused.

In every flow, the Host's final answer counts only when it is the
presenting machine's own: signed by the key behind the fingerprint that
was shown, and naming this Client and that Host.
