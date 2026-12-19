# Multi-machine specification — 00 Overview

Status: normative design specification implementing [ADR 0002](../../adr/0002-paired-host-daemon-owns-sessions.md)–[ADR 0008](../../adr/0008-single-multi-mode-binary.md) and [ADR 0011](../../adr/0011-machine-files-screen.md) (Machine files) and the terms in [GLOSSARY.md](../../../GLOSSARY.md). Where this spec and `docs/contracts.md` both speak, `contracts.md` remains the registry of existing operation payloads; this spec defines the transport, session, and trust machinery around them.

## 1. Purpose

mygitui becomes usable across machines T3-Code-style: repository execution and live working state live on the machine that holds the Checkout (its **Host**), and any paired **Client** — desktop app, Android app or browser — attaches to that **Session**, detaches, and reattaches from another machine without losing tabs, terminals, jobs, chats, or unsaved editor buffers. One release, no phased tiers: desktop, Android and browser Clients; SSH-carried, direct-TCP, and Relay transports; Windows/macOS/Linux Hosts; assisted and manual daemon installation; LAN discovery. Explicitly out: native iOS apps, a vendor-operated cloud/account system, push infrastructure, per-user RBAC on Hosts, replica sync of clones.

[ADR 0014](../../adr/0014-android-and-web-clients.md) extends this original release scope to include the Android app and installable web app. See [LAN and mobile requirements](11-lan-and-mobile.md).

## 2. Vocabulary (binding)

Host, Local Host, Host daemon, Client, Machine, Machine files, Repository, Tab, Checkout, Session, Device (legacy SSH endpoint), Pairing, Relay, Driver, Observer — as defined in `GLOSSARY.md` (Multi-machine and UI sections). Additional spec-only terms:

- **Endpoint**: one way to reach a Host — `{transport: "local" | "ssh" | "tcp" | "relay", address fields…}`. A paired Host may expose several; a desktop Client tries them in the order TCP → SSH → Relay (Local always first on its own machine). Browser Clients connect directly to their serving Host. Android supports direct LAN and private VPN connections.
- **Broker**: the short-lived process an SSH exec channel runs on the Host (`mygitui host broker`); it ensures the daemon is running and proxies stdio frames to the daemon's machine-local socket.
- **Event log**: per-Session append-only sequenced record (§03) used for resume, notifications, and presence.

## 3. Identity model (summary; §07 normative)

| Identity | Minted by | Form | Stored |
|---|---|---|---|
| HostId | Host daemon, first run | UUIDv4 (`host_<uuid>`) | daemon data dir |
| Host identity key | Host daemon | Ed25519 (signing/pairing) + ECDSA P-256 (TLS) | daemon data dir, `0600` |
| Host fingerprint | derived | SHA-256(SPKI of Ed25519 key), hex, grouped `XXXX-XXXX-…` (16 hex chars shown) | shown at pairing, pinned by Client |
| ClientId | each Client install/browser profile | UUIDv4 | desktop: OS keyring (fallback app-data file `0600`); browser: IndexedDB (non-extractable WebCrypto key) |
| SessionId | Host daemon | UUIDv4 | daemon Session store |
| CheckoutId | Host daemon, per canonical path | UUIDv4 in daemon Checkout registry | daemon data dir |
| RepoHandle id | daemon, per connection | existing ephemeral `<millis>-<pid>-<counter>` | memory only; never crosses the wire as identity |

Clients address a Checkout by the scoped ref `{ hostId, checkoutId }` (legacy Devices: `{ deviceId, path }`); the Host fingerprint lives in the Client's pinned `PairedHost` record, rechecked at connect, not in the ref. Above the ref sits the **Repository** key — the normalized canonical remote (`host/owner/repo`) computed by the Host daemon per Checkout (ADR 0009; for legacy Device Checkouts, derived Client-side from the remotes read over the Device session and cached per root — ADR 0009 Phase 2) — by which Clients group the same repository's Checkouts across Hosts into one entry and one Tab. Paths travel inside Session-open requests, never as cross-Host identity. This replaces today's `ssh://<device-uuid>/<path>` root-as-identity scheme (and supersedes the earlier `CheckoutRef { hostId, hostFingerprint, checkoutId }` form).

## 4. Component map

An Android Client packaged with Tauri v2, one multi-mode desktop binary (`mygitui`, ADR 0008) plus the web frontend bundle:

- **Desktop app** (Tauri): unchanged entry (`src/main.rs` → `lib::run()`), gains subcommand parsing before Tauri init for `host …` / `relay serve` modes. Its Rust process contains a **protocol Client** (§01) that proxies all repo operations to Host daemons; the Svelte frontend keeps using Tauri `invoke` (plus new host/session commands).
- **Machine files screen** (ADR 0011): a top-level, Session-independent dual-pane file manager addressing every configured **Machine** within the applicable Access grant. Host filesystem operations execute sessionless on the Host daemon as the daemon user (mutations require grant authorization, Observers remain read-only); Device panes execute over SFTP; cross-Machine transfers are orchestrated by the Client process (staging, queueing, SHA-256 verification, durable pause/resume partials) over the Host file relay / SFTP lanes. The browser Client gets paired-Host panes only (browse/preview/edit, same-Host transfers); cross-Machine, Local Host, and Device lanes are desktop-only and labelled at point of use (§04 §2/§6).
- **Host daemon** (`mygitui host daemon`): headless server process running as the Host user (ADR 0004). Owns Checkouts, Sessions, event logs, PTYs, job queue, watcher, opencode server, forge, and stores. Serves: machine-local socket, TCP/WSS listener, Broker stdio; announces mDNS.
- **Broker** (`mygitui host broker`): per-SSH-connection proxy (§02.5).
- **Relay** (`mygitui relay serve`): standalone rendezvous server (§02.6, §07.4). Self-hosted by the user on a public VPS; dumb pipe.
- **Browser Client**: the same Svelte frontend built as a web bundle, served by the daemon over its WSS endpoint (§01.3), speaking the protocol directly from TypeScript.

## 5. Constants (defaults; §05 covers OS variance)

| Constant | Value |
|---|---|
| Protocol | `MGP/1` (`major=1, minor=0` at first release) |
| Direct TCP/WSS port | Disabled by default. When enabled, `9410` (configurable; `0` disables listener) |
| mDNS service | `_mygitui._tcp` |
| Pairing code | 6 digits, TTL 300 s, single-use, lockout after 5 failed attempts |
| Control frame max | 16 MiB; stream data chunk 256 KiB |
| Event log retention | 20,000 events or 64 MiB per Session, whichever first (§03.4) |
| Terminal scrollback retained | 512 KiB per terminal |
| Remote AI approval expiry | Configurable, five minutes by default. Reject on expiry and allow a fresh request. |
| Protocol acceptance | peer major ∈ {N, N−1}; minor via capability negotiation (§02.3) |

## 6. Reading order

01 architecture/processes → 02 wire protocol/transports/pairing flows → 03 Sessions/event log/presence/editors → 04 parity matrix (release gate) → 05 platform lifecycle/install/packaging → 06 migration from Devices → 07 security normative → 08 implementation work packages & test gates. Implementation order in §08 is engineering sequence only; the release requires §04 plus the [LAN and mobile release plan](12-lan-and-mobile-plan.md).
