# Multi-machine specification — 03 Sessions, event log, presence, editors

## 1. Session definition (normative restatement)

A Session is the Host-owned live working state bound to exactly one Checkout: per-Client tabs and layout, terminals, running ops/jobs, AI chat threads and bindings, editor buffers and locks, presence roster, pending approvals, and the event log. Sessions are created by the daemon on first `session.open` for a Checkout and are **not** 1:1 with Clients: many Clients attach; the Session persists across all of them and across Client disconnects. There is at most one live Session per Checkout per Host.

## 2. Lifecycle

States: `live` (≥1 attached Client or running work) → `detached` (0 Clients, persisted state + optionally running work) → closed. Transitions:

- `session.open{path|checkoutId}`: resolves/registers Checkout (canonical path; daemon Checkout registry §03.8) → returns existing live/detached Session or creates new → caller auto-attaches.
- `session.attach`: adds presence entry (§5); returns full snapshot (§4) + current `seq`.
- `session.detach` (or transport drop): removes presence; releases that Client's editor locks (§7); Session → `detached`. Running terminals/jobs/approvals continue.
- `session.close{force}`: any authorized Driver. Refuses with `session_busy` (blocker list: terminals, running ops, pending approvals, held edit locks by others) unless `force:true`. Close kills PTYs/jobs, cancels opencode runs for the Checkout, deletes event log and Tier-2 ephemeral state (§03.8), marks Tier-1 record closed (retained 30 days for accidental-close recovery via `session.open` on same Checkout resurrecting Tier-1 only, then purged).
- Daemon restart/reboot: live processes die; Tier-1 record persists; next `session.open` rehydrates Tier-1 into a fresh live Session (§4 durability). No auto-expiry otherwise.

## 3. Event log

### 3.1 Record

Append-only per Session, sequenced `seq: u64` monotonic from 1, never reused:

```json
{"seq": 1042, "ts": "2026-…Z", "kind": "terminal.output", "data": {"terminalId": "…", "chunkB64": "…"}}
```

Kinds: `git.changed` (watcher; mirrors today's `repo-changed` payload), `op.progress`, `op.log`, `terminal.output`, `terminal.exit`, `action.output`, `job.updated`, `approval.raised`, `approval.resolved`, `chat.message`, `buffer.updated`, `buffer.lock`, `buffer.saved`, `presence.changed`, `session.meta`, `forge.snapshot`, `error.raised`. Every attached Client receives Events live; every Event is appended before broadcast (write-ahead: disk flush per append batch ≤250 ms coalescing for terminal output, immediate for approvals/chat/buffer).

### 3.2 Storage

`<hostData>/sessions/<sessionId>/events.jsonl` + `session.json` (Tier-1, §4). Bridge-written fsync per batch as above. Corrupt trailing line on recovery = truncate at last valid seq, log warning (daemon already keeps `<data>/logs/`).

### 3.3 Snapshot (§4) contents

`session.json` Tier-1: `{sessionId, checkoutId, createdAt, tabs:[{clientId, root-ish CheckoutRef, workspace layout blob, scrolls, openFiles[], historyPrefs…}], chat:{threads…}, ai:{opencodeBindings per thread}, autofetch:{perCheckout cadence}, forgeRemoteOverride, bookmarks/layouts per Checkout}` — i.e. precisely today's per-root localStorage family (`mygitui.session`, `mygitui.workspace.<root>`, `mygitui.ai.chat(.sessions)`, `mygitui.autofetch`, …) re-homed Host-side per Session, keyed by CheckoutId instead of root strings (§06 migration maps keys).

Restore tabs, navigation, layout and scroll positions independently for each Client. Only explicit Follow device mode mirrors navigation, subject to the following Client’s permissions. See [LAN and mobile continuity](11-lan-and-mobile.md#session-continuity).

### 3.4 Resume & retention

Client keeps `lastSeq` per Session. `session.resume{afterSeq}` ⇒ replay `seq > afterSeq` in order, then live. Retention: last **20,000 events or 64 MiB** per Session; pruning drops oldest and writes `snapshotCheckpoint{seq}` into `session.json` (Tier-1 always current, so snapshot resync is always sufficient). If `afterSeq < oldestRetained−1` ⇒ `error.code=resume_gap` ⇒ Client requests fresh snapshot via `session.attach` (full Tier-1 + terminal scrollback replay as synthetic `terminal.output` from ring buffers). Terminal scrollback ring: 512 KiB per terminal, in-memory + included in snapshot on demand.

### 3.5 Presence & roles

Roster entry: `{clientId, clientName, role: Driver|Observer, attachedAt, focusedPath?, transport}`. Broadcast `presence.changed` on any change. Read-only grants attach as Observer. Grants permitting Session changes may attach as Driver within their scope. `presence.set{role}` may downgrade self to Observer (upgrade requires being Driver already — i.e. cannot self-promote from Observer in same attachment; reattachment remains subject to the current grant). Observer restrictions enforced daemon-side (mutating ops ⇒ `error.code=unauthenticated`-class `forbidden_role` [add to §02.3 registry]); UI hides/disables accordingly. Approval answers accepted only from authorized Drivers.

### 3.6 Work hosted in Sessions

- **Terminals**: daemon PTY registry per Session (max 8/Session as today's local cap, per-Host ceiling 32). Reattach = same PTY, scrollback replay, lossless across Client switches. Kill on Session close only.
- **Ops/jobs**: per-Checkout OpQueue (§01.2); progress/log as Events; cancel via op id (existing cancellation semantics).
- **AI**: jobs and chat threads Session-owned. Daemon runs opencode (one server per Host, per-Checkout directory; §01.2) and OpenRouter calls (Host-configured key, §07.5). Agentic tool approvals ⇒ `approval.raised` broadcast to authorized Drivers; first `approval.respond` wins, attributed `byClient` in event + audit log entry in Session store. Single-shot context gathering runs daemon-side via EngineService (replacing FE IPC gathering), so browser Clients get identical behaviour. Job history/activity aggregates (today `mygitui.ai.activity`, cap 200) become Session Tier-1. Tool policy (`toolPolicy.ts` rules, ADR 0001) is injected by daemon at run creation — policy definitions sync Client→Host at pairing and on change (non-secret config; secrets per §07.5).
- **Autofetch/forge polls**: daemon timers per Checkout (today's FE `PollScheduler` lanes move Host-side); results as Events. Closing all Clients stops nothing.

### 3.7 Editor buffers & locks

Per Session, buffers keyed by Checkout-relative POSIX path: `{bufferId, path, contentB64, baseVersion:{mtimeNs, sha256}, updatedBy, updatedAt}` persisted in `buffers/<bufferId>.json` (Tier-1). Rules:

- `editor.acquireLock` — exclusive per buffer. Free ⇒ grant (event `buffer.lock` with holder name); held by other Driver ⇒ `editor_locked{holder}` and caller opens read-only live view (receives `buffer.updated`).
- Holder edits in Client; autosave-to-daemon (`editor.writeBuffer{baseVersion}`) debounced 300 ms; daemon checks file still matches `baseVersion` (sha256 of on-disk content re-read — stronger than today's mtime guard) else `buffer_conflict` ⇒ UI conflict dialog (reload file / overwrite via explicit force-save op).
- Explicit Save = writeBuffer + file write through WorkspaceService (atomic write as today) + update baseVersion + broadcast `buffer.saved`.
- Detach/close Client ⇒ its locks released (`buffer.lock{holder:null}`), buffers persist. External file changes (terminal, other tool) detected by watcher + pre-save hash check.
- Simultaneous co-typing: excluded by lock (ADR 0005); read-only viewers see updates ≤300 ms latency.

### 3.8 Daemon stores layout (per Host user)

```
<hostData>/                     §05.2 per-OS base
  identity/ {hostkey.ed25519(.pub), tls.ecdsa.pem/.key, host.json{hostId,displayName}}
  pairing/  {clients.json}      paired Client allowlist (§07)
  checkouts.json                CheckoutId registry {path, displayName, lastOpened}
  sessions/<sessionId>/ {session.json, events.jsonl, buffers/, approvals.json}
  logs/                         daemon log (existing diagnostics conventions)
  run/      {host.sock | pipe name, daemon-<tag>.lock, daemon-<tag>.state}
            <tag> = hash of the Host data dir. The lockfile holds the
            daemon's pid; the state file what it was started as
            {build, port, announceMdns}. Both are removed when the daemon
            stops; a registration naming a dead or foreign process is not
            one (an untagged daemon.lock from an older build is still read)
```

All JSON stores written atomically (tmp+rename, as today's `devices.json` handling); `0600` on identity/pairing (contain secrets-adjacent trust material; pairing records hold public keys only).

### 3.9 Notifications

Daemon Events are the single source. Desktop shim raises OS notifications for `approval.raised`/job-complete when its window unfocused (existing Tauri notification path); browser Client uses Notification API (permission-gated, direct origin). No Client attached ⇒ no push (by design, Round 5 Q4); pending approvals remain visible in Hosts view (§01.4) on next attach.
