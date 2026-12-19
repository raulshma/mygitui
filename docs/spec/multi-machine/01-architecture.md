# Multi-machine specification — 01 Architecture

## 1. Process model

```
Desktop Client (machine A)                Host (machine B)
┌─────────────────────────────┐           ┌──────────────────────────────┐
│ Svelte frontend             │           │ Host daemon (as user B)      │
│   │ Tauri invoke (existing) │           │  ├─ EngineService (git2+CLI) │
│ Rust: ProtocolClient ───────┼── MGP ───▶│  ├─ WorkspaceService (files) │
│   (transport pool, pinning) │  over any │  ├─ SessionManager / EventLog│
│ Tauri commands (adapters)   │  transport│  ├─ PtyRegistry, JobQueue    │
│                             │           │  ├─ Watcher (notify)         │
│ Local daemon supervisor ────┼─ local ──▶│  ├─ opencode serve (child)   │
│ (ensures Local Host daemon) │  socket   │  ├─ Forge (gh on B)          │
└─────────────────────────────┘           │  └─ Stores (JSON/JSONL, §03) │
                                          └──────────────────────────────┘
Browser Client (anywhere)                          ▲ stdio via sshd
┌─────────────────────────────┐   Broker proxy ────┘   (mygitui host broker)
│ Svelte web bundle (WSS)     │── MGP/WSS ──▶ daemon TCP listener
└─────────────────────────────┘
Desktop Client ── WSS+Noise ──▶ Relay ── opaque ──▶ Host daemon (outbound)
```

### 1.1 Service extraction (prerequisite refactor)

Today each `src-tauri/src/ipc/*.rs` handler branches `handle.remote()` between the local libgit2 engine and the SSH porcelain engine. The daemon design collapses this: engine/workspace/forge/PTY/action code is refactored behind a transport-free **EngineService** trait surface (the existing `engine/m3`/`m12` trait objects in `repo/mod.rs` are the seed), consumed by three thin adapters:

1. **Daemon adapter** — serves EngineService over MGP (§02). This is the sole remote path going forward.
2. **Desktop shim** — the Tauri app's `invoke` handlers become clients of the *Local Host daemon* over the machine-local socket (ADR 0007), using the same EngineService DTOs (`src/lib/ipc/gen/*.ts`, ts-rs). The frontend `Transport` interface in `src/lib/ipc/client.ts` gains a Tauri-leg implementation preserved verbatim, so UI code changes are additive (host/session commands), not a rewrite.
3. **Legacy fallback adapter** — the existing `RemoteGitEngine` (SSH porcelain) remains only behind the Device fallback surface (§06.4), receives bugfixes during migration window, and gains no new features.

Payloads: every existing operation in `docs/contracts.md` (M1–M13 command lists) maps 1:1 to an MGP `op` invocation (§02.4) carrying identical DTOs. The wire registry does not fork.

### 1.2 Daemon internals

- One daemon process per Host user; refuses second instance via socket-bind/lockfile in the run dir (§05.2).
- Per-Checkout `RepoHandle`-equivalent owned by SessionManager, with the existing per-repo serial `OpQueue` (`src-tauri/src/ops.rs`) now correctly Host-side: mutation serialization across all attached Clients is therefore structural, closing today's per-client-process race.
- Read lane + mutation lane per Checkout as today; generation counters become daemon-owned and broadcast in `git.changed` events (§03.3).
- Watcher: existing `RepoWatcher` (`notify`, gitignore-aware) runs on the Host; remote polling (`remote/polling.rs`) exists only in the legacy fallback.
- opencode: daemon manages one `opencode serve` child per Host (today's single-slot managed server moves from Client process to daemon), addressed per-Checkout by working directory — ADR 0001's premise now holds for remote Checkouts. AI jobs, chat threads, and tool approvals become Session state (§03.6); the FE approval UI (today `src/lib/ai/agenticRun.svelte.ts`) renders daemon-broadcast prompts.
- Forge: `gh` executed by the daemon with the Host user's binary/auth (today's remote behaviour becomes the only behaviour).
- Signing/hooks/credentials: daemon inherits the Host user's git config, ssh-agent, keyring, credential helpers (ADR 0004) — operations sign as the Host user regardless of which Client invoked them. Labelled Host-local in the parity matrix (§04).

### 1.3 Listen/serve surface of the daemon

| Surface | Audience | Auth |
|---|---|---|
| Machine-local socket (Unix socket / Windows named pipe) | Broker; Local Host desktop shim on same machine | OS perms (`0600` / user ACL) |
| TCP listener :9410, TLS 1.3, WebSocket upgrade | Desktop, Android and browser Clients (direct, opt-in listener) | pinned-cert TLS + Pairing keys (§07) |
| mDNS announcement `_mygitui._tcp` | LAN Clients when Remote Access and discovery are enabled | unauthenticated metadata only (hostname, fingerprint, protocol version; disable-able) |
| Outbound Relay connection | Desktop Clients via Relay | pinned keys, Noise E2E (§02.6) |

No other listeners. The Host serves the web application and installation assets before Pairing. Require authentication and authorization for Host data and operations beyond the handshake and Pairing flow (§02.2).

### 1.4 Client-side architecture (desktop)

- **Transport pool**: per paired Host, one active MGP connection; candidate Endpoints stored at pairing, tried in order TCP → SSH → Relay, re-tried with backoff (existing device watchdog timings: 1/2/5/10 s → 30 s cap). Mid-Session transport switch = new connection + `Resume` (§03.4); Session survives on Host.
- **Identity/KeyStore**: Client Ed25519 keypair (§07.2); pairing records persisted in app-data `hosts.json` (supersedes `remote/devices.json` for daemon Hosts; Devices remain for fallback).
- **Local Host supervisor**: on launch, desktop app ensures its Local Host daemon runs (connect-or-spawn detached; registration per §05.4). If a standalone daemon is already running (service-registered), the app attaches to it — never spawns a second.
- **Event fan-out**: ProtocolClient events are re-emitted to the frontend over existing Tauri event channels (`repo-changed`, `pty-output`, `op-progress`, … names preserved), so panels/terminal stores work unchanged for remote Sessions.

### 1.5 Browser Client architecture

- Bundle: same Svelte app, Vite web build without Tauri APIs. The `Transport` interface gets a WebSocket MGP implementation (`src/lib/ipc/wsTransport.ts`): `WSS` to daemon listener (only transport; §04), `invoke`-shaped facade over MGP ops.
- Serving: daemon serves the bundle from its own installation assets (§05.5) at `https://<host>:9410/` — the Host you pair with is the bundle's trust anchor (ADR 0003 consequence). No CDN, no Relay-served JS.
- Feature detection gates Client-local capabilities (popouts, OS dialogs, keyring, clipboard files, deep links, updater, external-editor launch): absent ⇒ labelled degradation per §04, never a stubbed Tauri call (§01.1's `isTauri()` guards are replaced by capability checks).
- Per-Client preferences persist in browser storage keyed by daemon origin (accepted fragmentation, §00/ADR 0002); Session state is Host-side and unaffected.

### 1.6 Repository/engine placement decision

The daemon embeds the engine code from `src-tauri/src/engine/` + `workspace.rs` + `cli.rs` (git CLI where libgit2 cannot: signing, hooks, maintenance, rebase `exec`). `RemoteGitEngine`'s porcelain parsers (`remote/parsers.rs`) are *not* reused by the daemon; they survive only in the fallback adapter. POSIX-only assumptions in the daemon are lifted: path handling is native per Host OS (the current remote engine's POSIX-sh quoting exists solely in the fallback).
