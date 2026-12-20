# Multi-machine specification — 02 Wire protocol (MGP/1)

## 1. Framing

All transports carry one framed protocol. Over byte streams (local socket, SSH stdio, Noise tunnel):

```
u32le payload_len ‖ u8 kind ‖ u64 id ‖ payload[payload_len]
```

`payload_len` excludes itself, includes kind+id+payload; max 16 MiB (violation = protocol error, close). Over WebSocket (direct TCP, Relay control-adjacent data plane), each binary message is exactly one frame body (`kind‖id‖payload`, no length prefix).

| kind | name | payload | direction |
|---|---|---|---|
| 0x01 | Hello | JSON handshake (§2.1) | Client → Host, first frame |
| 0x02 | Request | JSON `{op, sessionId?, params}` | Client → Host |
| 0x03 | Response | JSON `{ok:true,result} \| {ok:false,error:{code,message}}` | Host → Client, `id` echoes Request |
| 0x04 | Event | JSON `{seq, sessionId?, kind, data}` (§03.3) | Host → Client(s) |
| 0x05 | StreamOpen | JSON `{streamKind, params}`; `id` = streamId | Client → Host |
| 0x06 | StreamData | raw bytes, ≤256 KiB | bidirectional |
| 0x07 | StreamClose | JSON `{reason}` | bidirectional |
| 0x08/0x09 | Ping/Pong | JSON `{nonce}` | either |
| 0x0A | Resume | JSON `{sessionId, afterSeq}` (§03.4) | Client → Host |

JSON payloads are UTF-8, serde DTOs identical to `docs/contracts.md` types. Responses may stream progress via `Event`s on the same connection; long ops today modelled as Tauri `Channel`s become Streams (§2.4).

## 2. Connection lifecycle

### 2.1 Hello & negotiation

First frame from Client: `{protocol:{major,minor}, clientId, clientName, auth:{mode}}`, modes: `paired` (signed challenge, §07.3), `pairing` (code flow, §07.3), `local` (machine-local socket: OS perms are the auth; still sends clientId). Host replies HelloAck `{protocol, hostId, fingerprint, daemonVersion, capabilities[]}` or closes with `error.code=protocol_version` / `auth_required`. Acceptance window: peer major ∈ {local, local−1}; outside ⇒ refusal with upgrade guidance (Client: app update; Host: assisted upgrade §05.3). After HelloAck in `paired`/`local` mode the connection is authenticated; in `pairing` mode only §2.2's pairing ops are permitted until pairing completes, then the connection upgrades in place.

### 2.2 Operation allowlist pre-auth

`host.info` (fingerprint, version, displayName), `pair.begin`, `pair.confirm`, `pair.status`. Everything else ⇒ `error.code=unauthenticated`.

### 2.3 Capabilities

HelloAck `capabilities[]` strings, e.g. `streams.terminal.v1`, `streams.aihttp.v1`, `editor.stream.v1`, `ai.agentic.v1`, `mdns.v1`, `relay.v1`. Clients gate features on presence and label absence (§04); unknown capabilities ignored.

### 2.4 Streams

Stream kinds: `terminal` (PTY), `action` (custom command run), `op.progress` (long op output, replaces Channel), `log.pages` (commit log/file-history paging), `forge.log` (workflow log tail), `ai.http` (one HTTP request proxied to the daemon-managed opencode serve; below). `StreamOpen{id}` → Host `StreamData*` → `StreamClose{reason: eof|cancelled|error}`. Client cancel = StreamClose; Host aborts underlying work (PTY SIGHUP today-equivalent, exec channel drop, generation-token check between pages as in the current remote log lane commentary — now daemon-side so cancellation actually reaches the work). A stream belongs to the connection that opened it: when the connection ends, what it left in flight is cancelled. File bytes never ride a stream — there is no `transfer` kind (the daemon closes any other `streamKind` with `unknown stream kind`); the file relay is the `host.scanPaths` / `host.readFileChunk` / `host.writeFileChunk` / `host.removePath` ops.

`ai.http` (capability `streams.aihttp.v1`, ADR 0019) is how the assistant runs on a Host the user chose. `params`: `{method, path, headers: [[name, value]], bodyB64?}`. STREAM_DATA payloads are JSON: `{"head": {status, statusText, headers}}`, then `{"chunk": "<base64>"}` frames as the body decodes (SSE unbuffered). Open to an unrestricted Full grant only — a non-`local` connection without one receives `StreamClose{reason: error}` (`running AI on this machine requires a full access grant`) — and the grant is re-checked between body reads. The daemon targets its own loopback opencode serve, adds the serve password itself and drops any `Authorization` the Client sent, so the Client never learns it. `method` (uppercase token), `path` (origin-form, no control characters or spaces) and header names (tokens) and values (no CR/LF/NUL) are validated so nothing can split the request; framing headers are consumed daemon-side and stripped from the response head.

### 2.5 Operation catalog (new surface; existing ops reused)

All ops from `docs/contracts.md` M1–M13 are carried as Request `op` values with identical params/results (mapping table is an implementation artifact generated from the Tauri command registry; parity §04). New ops defined here:

| op | params | result / notes |
|---|---|---|
| `host.info` | — | `{hostId, displayName, fingerprint, daemonVersion, protocol, endpoints[], capabilities[]}` |
| `host.listSessions` | `{includeDetached:true}` | live Sessions w/ presence summary (§03.5) |
| `host.listCheckouts` | — | registered Checkouts `{checkoutId, path, displayName, lastOpened}` |
| `pair.begin` | `{clientId, clientName, pubkeyEd25519, transport}` | starts code or QR ceremony (§07.3) |
| `pair.confirm` | code or QR proof | Host approval required before signing the pairing record |
| `pair.revoke` | `{clientId}` | Host administrator approval to revoke others; self-revocation allowed |
| `host.rename` | `{displayName}` | driver only |
| `session.open` | `{path}` or `{checkoutId}` | creates-or-attaches Session; `{sessionId, checkoutId, snapshot}` (§03.2) |
| `session.attach` | `{sessionId, rolePreference}` | joins presence; `{role, snapshot, afterSeq}` |
| `session.detach` | `{sessionId}` | leaves presence; Session persists |
| `session.close` | `{sessionId, force}` | explicit Close (§03.2); refuses if running work and `!force` → `error.code=session_busy` listing blockers |
| `session.resume` | `{sessionId, afterSeq}` | event replay (§03.4) |
| `presence.set` | `{sessionId, name?, role?, focusedPath?}` | updates roster (§03.5) |
| `approval.respond` | `{approvalId, decision}` | `allow-once \| allow-always-repo \| deny` (existing tool-policy vocabulary) |
| `editor.acquireLock` / `editor.releaseLock` | `{bufferId}` | §03.7 |
| `editor.writeBuffer` | `{bufferId, contentB64, baseVersion}` | version-guarded save |
| `editor.saveBuffer` | `{sessionId, path}` | explicit Save: lock-holder-only, on-disk SHA-256 must match buffer base version else `buffer_conflict` (§03.7) |
| `session.updateTier1` | `{sessionId, tier1}` | Client patches UI-owned Tier-1 slices only (`ui`/`autofetch`/`bookmarks`); `chat`/`ai` keys are stripped (daemon-owned) |
| `ai.chat.append` | `{sessionId, message}` | appends **user-role** messages only; `assistant`/`system` entries are daemon/opencode-produced (§03.6) |
| `ai.job.start` | `{sessionId, runId?, feature}` | creates a `queued` job record |
| `ai.job.update` | `{sessionId, runId, status, detail}` | Clients may set non-terminal status (`queued`/`running`) + detail only; terminal statuses are daemon-owned (`ai.job.run`) |
| `ai.job.run` / `ai.job.cancel` / `ai.context` | (§03.6) | daemon-hosted execution against the daemon-managed opencode serve. `ai.job.run` takes an unrestricted Full grant, for the reason `ai.http` does: the prompt is Client-written and runs on the Host with the Host user's privileges, which no repository-scoped grant can confine |
| `host.listDir` | `{path}` | in-app Host path picker listing (§04.1.1) |
| `host.createDir` | `{path}` | picker "new folder" creation (sessionless, §04.1.1) |
| `host.resources` | `{path?}` | live Host resources + derived pressure (sessionless, ADR 0010): `{sampledAtMs, cpuPercent, cpuCount, memoryUsedBytes, memoryTotalBytes, loadAverageOne, storage{freeBytes,totalBytes,mount} (volume holding `path`, else the daemon data volume), disks[{mount,label,freeBytes,totalBytes}], pressure{cpu,memory,io,disk: none\|elevated\|severe, per-kind severeSinceMs}, os}`; sampled daemon-side every 5 s, capability `host.resources.v1`. Windows reports CPU/IO pressure `none` (no stall signal; gauges live) — labelled, §04 |
| `creds.promptAnswer` | `{requestId, kind, value?}` | answers daemon-raised credential prompts (§07.5) |

## 3. Errors

Existing `contracts.md` error-code registry is reused verbatim inside `Response.error.code`; protocol/transport additions: `protocol_version`, `unauthenticated`, `pairing_expired`, `pairing_locked`, `session_busy`, `session_not_found`, `resume_gap` (event cursor pruned ⇒ snapshot required), `editor_locked` (with holder name), `buffer_conflict` (with current file version), `capability_missing`.

## 4. Transports

### 4.1 Local socket

Unix socket `$XDG_RUNTIME_DIR/mygitui/host.sock` fallback `<dataDir>/run/host.sock` (`0600`); Windows named pipe `\\.\pipe\mygitui-host-<userTag>`. Framing §1 direct. Used by Broker and Local Host shim.

### 4.2 Direct TCP/WSS

Direct LAN access starts disabled. Once enabled, the daemon binds selected private interfaces on configurable port 9410 with TLS 1.3 via rustls. Use a generated certificate covering configured addresses or a supplied trusted certificate. See [network configuration and trust](11-lan-and-mobile.md#network-configuration-and-trust). HTTP upgrade to WebSocket at `/mgp`; `/` serves the web bundle (§01.5); the signed Android APK is available for LAN installation when provided, and unknown paths return 404. Desktop Client: tokio WebSocket client verifying pinned SPKI (TOFU at pairing, hard-fail on change until re-pair). Browser: guided certificate trust setup with out-of-band fingerprint comparison (§07.3). Heartbeat Ping/Pong 30 s.

### 4.3 SSH-carried (Broker)

Client opens russh exec channel: `<brokerPath> host broker` (absolute path recorded at install/pairing; fallback `mygitui`/`mygitui-host` on PATH probe). Broker: connects local socket; if connect fails, spawns daemon detached (`setsid`/`nohup`-equivalent, stdio redirected to log file, double-fork so SSH exit ≠ daemon death), waits ≤5 s for socket, then proxies stdio⇄socket until EOF. SSH layer provides server authentication (existing known-hosts TOFU) and user auth (existing keyring/password/agent-agnostic russh flows); MGP Hello mode `paired` still required — pairing keys authenticate the Client application identity inside the SSH channel (§07.3 note). If broker/binary absent ⇒ Client offers legacy Device fallback (§06.4) — never silently.

### 4.4 Relay data plane

Client connects WSS to Relay `wss://<relay>/v1` (control, §4.5), Host maintains one outbound control connection per configured Relay. After introduction, both sides run Noise XX (§07.4) over Relay-forwarded binary messages (opaque, ≤1 MiB), then MGP frames inside Noise transport messages (chunked ≤65,535 B). Desktop Clients only.

### 4.5 Relay control plane (Relay↔endpoint, not E2E)

JSON over WSS, Relay is untrusted for content but links identities to rendezvous IDs:

```
→ {t:"register", role:"host", rendezvousId, proto:1}
→ {t:"join",     role:"client", rendezvousId, clientId}
Relay → both: {t:"introduce", connId}
then: opaque binary relaying between the two sockets of connId
```

Relay verifies only: rendezvousId format, one live Host per ID (new registration replaces stale), rate limits. It cannot verify pinned keys — endpoints do, in the Noise handshake (impersonation fails signature checks). Relay stores nothing beyond live registrations (§07.4).

### 4.6 Discovery (mDNS)

Daemon announces `_mygitui._tcp.local.` (instance `mygitui-<first 4 hex of fp>`) TXT `{hostId, fp=<fingerprint without dashes>, v=1.0, name=<displayName>}` port 9410, with every non-loopback interface address. Clients browse while their *Find Hosts on this network* setting is on (default) and the app is visible; each resolved instance becomes a candidate `{hostId, displayName, fingerprint, address, port, addresses[], fullname}` — `addresses` preferred first (routable IPv4, link-local IPv4, IPv6, IPv6 link-local) and, when there are several, probed once on the announced port so the one that accepts connections leads. Unpaired entries show name + fingerprint for user recognition. Disable-able daemon setting (`announce=false`), default on. Discovery never auto-pairs: it yields candidates whose identity the pairing ceremony still verifies.

The one thing a browse does to an existing record is follow a moved Host (ADR 0018). An announcement carries the `hostId` of a paired Host *and* the fingerprint recorded for it, the record carries a stored TLS certificate pin, and a live TLS handshake to the announced address presents that pin ⇒ that record's TCP endpoint — only one whose address is a literal IP — is re-pointed to the announced address and port and saved, and the Client emits `host-endpoint-refreshed`. An announcement under a different fingerprint, a hostname endpoint, a paired Host without a TCP endpoint or without a stored pin, or a handshake presenting any other certificate changes nothing, and no transport is ever added. The address was only ever a hint: the connection is authenticated by the pinned key either way.

## 5. Pairing flows (summary; normative crypto §07.3)

1. **Direct TCP**: verify Host identity and connect over WSS. Use a Host-displayed six-digit code or the Android Pairing QR challenge. Require explicit Host approval before exchanging and pinning keys (§07.3).
2. **SSH**: over Broker channel as above; code display identical. (SSH credentials alone never pair — §07.3.)
3. **Relay**: Host already online at Relay with rendezvousId (§07.4); Client enters Relay URL + Host fingerprint (from Host admin output or prior knowledge) + pair code obtained from Host; `pair.begin/confirm` ride the Noise tunnel once the Client has the fingerprint to validate the Host's static key in-handshake.
4. **Local Host**: automatic — same-user socket trust; ClientId registered without code (recorded `mode:"local"`), revocable like any pairing.

## 6. Versioning of this document

MGP major increments only on breaking frame/handshake changes. `minor` adds ops/capabilities/events additively. Daemon and Client ship in the same binary release (ADR 0008) but negotiate independently (§2.1); Relay protocol (`/v1`) versions independently and tolerates any MGP version (§4.5 opacity).
