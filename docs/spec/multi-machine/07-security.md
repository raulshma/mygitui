# Multi-machine specification — 07 Security (normative)

## 1. Trust boundaries

- **Pairing authenticates the Client.** New remote Clients default to Viewer. The Host owner may explicitly assign Developer, Full access or a custom grant during approval. Enforce the [Access grant](11-lan-and-mobile.md#access-grants) on every request and event, including sessionless operations. A Session role can only narrow that grant.
- **Host user = root of trust on the Host.** The daemon runs as that user (ADR 0004); its data dir is that user's. Anyone with the Host user's credentials already owns the Host.
- **Relay = untrusted for content, trusted only for liveness.** Sees: rendezvous IDs, connection timing/sizes, IP addresses. Sees never: repo contents, terminal output, credentials, file names in transit (all inside Noise tunnel §4).
- **LAN observers** (mDNS) see: Host hostname, fingerprint, protocol version when announcement enabled (disable-able).

## 2. Keys

### 2.1 Host identity

Ed25519 signing key (pairing records, Noise static key) + ECDSA P-256 TLS key, generated first run into `<hostData>/identity/` (`0600`; Windows: user-profile ACLs). Fingerprint = first 16 hex chars of SHA-256(SPKI(Ed25519 pub)) displayed grouped `XXXX-XXXX-XXXX-XXXX`. Rotation = new HostId (re-pair required); no in-place rotation in this release.

### 2.2 Client identity

Ed25519 keypair per desktop install (OS keyring where available, else app-data file `0600`) / per browser origin+profile (WebCrypto non-extractable, IndexedDB). Loss = new ClientId = re-pair (§03.5 roster shows it as a new device). ClientId is a UUID; display `clientName` is unauthenticated metadata set at pairing, editable Host-side, used for attribution only.

### 2.3 Pairing records

Host `pairing/clients.json`: `{clientId, name, pubkeyB64, pairedAt, lastSeenAt, mode: "pinned"|"local", sshAlias?}` — public keys only, no secrets ever. Client `hosts.json`: `{hostId, displayName, fingerprint, endpoints[], hostPubkeyB64, tlsSpkiPin?, pairedAt}`.

## 3. Pairing protocol

Prereqs per transport §02.5. Ceremony (all transports):

1. Client → `pair.begin{clientId, name, pubkey}` (authenticated channel: SSH session, pinned-TLS WSS, or Noise tunnel validated against user-supplied fingerprint).
2. Host mints 6-digit code (CSPRNG), stores hash(code+clientId) with 300 s expiry, ≥5 failed confirms ⇒ pair-lock 15 min + audit log; displays code via Host admin CLI/GUI/log line labelled with Client name. Code is bound to the *requesting* ClientId — a code cannot pair a different key.
3. Host verifies the submitted code or the [single-use Android QR challenge](11-lan-and-mobile.md#network-configuration-and-trust), including expiry and attempt limits. Require explicit Host approval of the requesting Client and its permissions before persisting the grant. The Host returns a signed record `{hostId, fingerprint, pubkey}`.
4. Client pins Host pubkey (+ TLS SPKI on TCP transport) and writes `hosts.json`. Subsequent connections: Hello `auth.mode=paired` + challenge-response (Host nonce signed by Client Ed25519) before any op beyond §02.2.

Notes: (a) SSH transport: SSH auth gets you a channel, pairing still required — stolen SSH password alone cannot drive the daemon UI/API without a paired key *or* running commands via SSH itself (pre-existing SSH-equivalent power, accepted and documented). (b) Browser first-load: guide trust setup using the Host-displayed fingerprint and independent browser or OS certificate controls before relying on the served app. (c) Local Host: no code (same-user socket), record `mode:"local"`.

Revocation: `pair.revoke` with Host administrator approval or admin CLI; removes record, drops that Client's live connections, audit-logs. Host key change (fingerprint mismatch) = hard fail everywhere until re-pair (mirrors today's changed-host-key hard block).

## 4. Relay cryptography

- RendezvousId = lowercase base32(SHA-256(HostEd25519Pub)[..16]) — derivable by anyone who knows the public key (i.e. pairers); no account DB.
- Tunnel: Noise Protocol `Noise_XX_25519_Ed25519_AESGCM_SHA256` (snow crate) with static keys = identity keys, pinned from pairing records. Relay forwards opaque messages; failed handshake (wrong pinned key) reveals nothing to Relay beyond a failed connId.
  - *Implementation note:* snow's parser accepts the 5-segment pattern name (`Noise_XX_25519_AESGCM_SHA256`); the Ed25519 static identity keys are converted to their X25519 counterparts (SHA-512-derived scalar + birational public-key map, `host/relay.rs::ed_seed_to_x25519_priv` / `ed_pub_to_x25519_pub`), preserving the same pinned trust material. Pure Noise XX authenticates statics via DH (no signatures); the peer-binding check compares the *transmitted* static against the pin after the handshake (`verify_pinned`).
- Relay DoS posture: per-IP connection/registration rate limits, connId single-use introduction; a malicious Relay can refuse/drop/delay — availability only, never confidentiality/integrity.
- Host outbound connection is persistent with backoff; Client-initiated rendezvous waits for Host presence (bounded 30 s, then `host_offline` with last-seen from pairing record).

## 5. Credentials & prompts

Locality rule (ADR 0002): secrets are stored only where used. Host-stored: git signing/credential helpers (Host user's own stores), `gh` auth, opencode/OpenRouter keys (daemon-side keyring entries `mygitui-host:<kind>`), SSH-transport passwords remain **Client** keyring (they authenticate Client→Host, never stored on Host by us). Flows:

- **Credential prompt** (git HTTPS, signing passphrase, missing provider key): daemon raises `creds.request{kind, promptId}` Event to authorized attached Drivers; answer transits the authenticated channel once, is used in-memory (or written to the *Host's* store if user checks "store on Host" — default for provider keys, default-off for git passwords which go to Host credential helper via normal git plumbing instead of our store), and is never logged.
- **Tool approvals** are not credentials but are security decisions: broadcast to authorized Drivers only, first-answer-wins, attributed + audit-logged in Session store (`approvals.json`: run, tool, decision, byClient, ts). Tool policy defaults inherit ADR 0001 (push denied, secret-file reads ask).
- **Observer** Clients receive no prompts and cannot answer (§03.5).

## 6. Transport-specific requirements recap

Direct TCP: TLS 1.3 only, pinned SPKI (desktop), user-trusted cert (browser), no plaintext fallback listener. SSH: existing russh flows + known-hosts TOFU/hard-block on change; broker runs only as SSH-authenticated user. Local socket: `0600`/user ACL; daemon refuses socket connections when run-dir perms are group/world-accessible (warn + tighten where possible). mDNS: metadata-only, disable-able.

## 7. Audit & logging

Daemon logs (existing <data>/logs conventions): pairing events (begin/confirm/revoke/lockout), auth failures (rate-limited sampling), approval decisions (in Session store), admin actions. Secrets never logged (existing `redact_credentials` precedents in diagnostics apply). Client-side: pairing/pin changes logged in app diagnostics log.

Maintain searchable Host audit history for 30 days by default with configurable retention. Record timestamp, Client identity and outcome for pairing, revocation, connection changes, permission changes, Git mutations, file modifications and transfers, terminal creation, AI approval decisions, destructive operations and failed authentication. Exclude secrets, terminal contents and file contents.

Keep diagnostics local with explicit redacted export. No mandatory analytics, telemetry, advertising or external crash reporting. Contact external services only for enabled integrations or requested functionality.

## 8. Known accepted risks (labelled in UI/docs)

Unrestricted terminal access grants execution as the Host user. Relay metadata exposure. Browser profile clear loses Client identity (re-pair). Fingerprint comparison depends on user attention (mitigated: side-by-side display, code ceremony). Logged-off Windows/macOS Host = offline (availability, documented §05.3).

## 9. Remote safeguards

Apply additional confirmation even to Full access. Allow configuration within these safeguards.

| Operation | Required check |
| --- | --- |
| Force push | Confirm remote and branch |
| Hard reset | Confirm affected changes |
| Repository deletion | Type the repository name |
| Host file deletion | Confirm paths and size |
| Privileged actions or security changes | Reauthenticate |
| Revoke other Clients | Obtain Host administrator approval |

Block restricted Clients from sensitive files by default, including environment files, private keys, credential stores, signing keys and tokens. Require explicit authorization for sensitive access.

**Disable remote access** immediately disconnects remote Clients, stops network listeners and discovery, and refuses new remote connections while keeping local desktop operation available. Permanent revocation of all pairings is a separate action.
