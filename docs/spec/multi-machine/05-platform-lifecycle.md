# Multi-machine specification — 05 Platform lifecycle: install, autostart, packaging

## 1. Binary & roles (ADR 0008)

One binary per OS/arch (`mygitui[.exe]`) with modes:

```
mygitui                                  desktop app (Tauri entry, unchanged)
mygitui host daemon [--local-managed]    Host daemon (§01.2)
mygitui host broker                      SSH stdio proxy (§02.4.3)
mygitui host admin <cmd>                 status [--json], fingerprint, pair-code, pair-mint, stop,
                                         grant/revoke, remote-access, autostart, relay, export-logs
mygitui relay serve [--listen …] [--tlscert/--tlskey …]   Relay (§02.4.5)
```

Desktop installers embed the binary as a Tauri sidecar (Local Host + assisted-install source). Headless installs are the bare binary + per-OS registration (§3). Release artifacts carry SHA-256 sums + signed checksum manifest (existing release pipeline extension).

## 2. Paths (per Host user; ADR 0004)

| | Linux | macOS | Windows |
|---|---|---|---|
| Daemon data | `$XDG_DATA_HOME/mygitui-host` (fallback `~/.local/share/mygitui-host`) | `~/Library/Application Support/mygitui-host` | `%LOCALAPPDATA%\mygitui-host` |
| Run dir (socket/lock) | `$XDG_RUNTIME_DIR/mygitui/` fallback `<data>/run` | `<data>/run` | named pipe `\\.\pipe\mygitui-host-<tag>` |
| Logs | `<data>/logs/mygitui.log` (existing diagnostics conventions) | same pattern | same |
| Assisted-install binary | `~/.local/bin/mygitui` | `~/Library/Application Support/mygitui/bin/mygitui` | `%LOCALAPPDATA%\mygitui\mygitui.exe` |
| Client (pre-existing) | Tauri app-data | Tauri app-data | Tauri app-data |

## 3. Autostart registration (per-user, no admin, no stored passwords)

| OS | Mechanism | Headless behaviour |
|---|---|---|
| macOS | LaunchAgent `~/Library/LaunchAgents/com.mygitui.host.plist` (`RunAtLoad`, `KeepAlive` crash-restart) | starts at login; logged-out = offline (labelled §03.9/§00) |
| Linux | `systemd --user` unit `mygitui-host.service` (`Restart=on-failure`) | assisted install tries `loginctl enable-linger` (sudo prompt if needed) → survives logout; denial ⇒ labelled logged-out-offline |
| Windows | Scheduled Task `mygitui-host`, trigger AtLogOn for current user, `StartWhenAvailable`, restart-on-failure ×3, no stored password (interactive token) | logged-off = offline (labelled); no "run whether logged on" (would store credentials) |

Registration/unregistration via `mygitui host admin autostart enable|disable|status`, invoked by: assisted wizard (§4), desktop app for Local Host (§4.3), manual CLI. Supervisor restart-on-crash is the OS mechanism above (launchd/systemd/task settings), not in-process code.

## 4. Installation flows

### 4.1 Assisted install (Add Host wizard, desktop Client)

1. The user picks a machine already registered as an SSH Device in the app (today's Device form fields: host/port/user/auth incl. keyring-stored password).
2. Client SSHes in (russh, existing host-key TOFU), probes `uname -s/-m`, what `mygitui` is installed there (path, SHA-256, `host admin status --json`) and the SHA-256 of the binary it would install.
3. Client presents, for confirmation: OS/arch, what is installed (nothing, this build, an older build, a build this setup did not install), the Remote Access port and whether to announce over mDNS. Nothing is written before confirmation. The artifact is the desktop app's own `mygitui` binary, so the machine must share the Client's CPU architecture; another architecture, or a foreign install in the way, stops the wizard with manual-install guidance (§4.2).
4. Push binary via SFTP to §2 path (temp name + atomic rename; create dirs; `chmod +x` POSIX), verify remote SHA-256, `host admin remote-access enable --port N [--mdns|--no-mdns]`, `host admin autostart enable` (best-effort, the outcome is labelled), then start the daemon — or restart it when it ran the old binary or an older listener config (its Sessions end) — and wait for `host admin status` to answer on the configured port.
5. Pairing over direct TCP (§02.4.2, §07.3) with a one-time challenge minted over the SSH session (`host admin pair-mint`). The machine answering on the network must present the identity SSH reported — the fingerprint `host admin status --json` returned, backed by that key, over a connection pinned to the TLS certificate it reported — or pairing is refused before the challenge leaves the Client. The wizard's user owns the machine — they just installed the Host over SSH — so the wizard also grants that Client Full (`host admin grant <clientId> full` over SSH). A Host that is installed but not reachable on the network is reported as a success with what is missing; every other device pairs with it from a QR or code as Viewer.
6. A failure at any step stops the wizard with the reason and *Try again*; an unsupported machine or architecture points at manual install (§4.2). Nothing is paired, what was installed stays, and running it again re-checks and continues. The binary in place is replaced only by a copy the Host verified, and a failed transfer removes its temp file.

### 4.2 Manual install (headless-first)

Download artifact → verify checksum → place at §2 path (admin docs give per-OS copy commands) → `mygitui host admin autostart enable` → `mygitui host daemon` (or rely on autostart) → `mygitui host admin pair-code` / `… fingerprint` → enter Relay URL in daemon config if Relay desired (`host admin relay set <url>`, stores endpoint, daemon connects outbound). Works with no display anywhere: codes/fingerprints via CLI stdout.

### 4.3 Local Host (desktop app's own machine)

On first launch the app offers/enables Local Host: registers §3 autostart, ensures daemon running (attach-if-running else spawn detached — app is *not* the daemon's parent; daemon survives app exit), auto-pairs local ClientId (`mode:"local"`). Declining autostart prevents automatic launch at login. A running Host with Remote Access enabled stays available after the desktop window closes. LAN activation is independent of autostart. Standalone service-registered daemon + later app launch ⇒ attach, never duplicate (lockfile/socket §01.2).

### 4.4 Upgrade

Client/daemon major tolerance (§02.1) absorbs skew. Daemon upgrade = re-run §4.1 steps 3–4 as "Upgrade Host daemon" (prompted, checksum-shown, autostart untouched, daemon restarts, Sessions rehydrate Tier-1/Tier-2-degraded per §03.2). Relay self-upgrade: operator replaces binary + restarts (control protocol `/v1` tolerant). Client upgrade: existing Tauri updater (desktop) / new bundle from daemon (browser — automatic on daemon upgrade).

## 5. Serving the web bundle

Daemon serves assets embedded at build time (`build.rs` copies the frontend `dist/` into `$OUT_DIR/web`, served via `include_dir` — a bare copied binary is servable with zero extra files), falling back to `<data>/web/` and `./dist` dev overrides. Cache: immutable hashed assets; `index.html` `no-cache`. Bundle version stamps `daemonVersion` mismatch ⇒ Client hard-refresh prompt (skew impossible by construction §01.5).

## 6. Multiple daemons / conflicts

One daemon per Host data dir (lockfile + socket bind; the lockfile and state file are named for the data dir — §03.8 — so daemons serving different data dirs never read each other's registration; second start prints existing PID/status and exits 0). Two OS users on one machine = two daemons, two HostIds, separate data dirs — supported naturally. Port 9410 busy ⇒ daemon logs, disables TCP surface, Local/SSH paths unaffected, admin status reports it.

## 7. Diagnostics

`host admin status` prints: version, protocol, HostId/fingerprint, endpoints, autostart state, paired Clients (§07), live Sessions. With `--json` it also carries the Host's public key and TLS certificate pin, and `runningDaemon` — the build and LAN listener the running daemon was started with, which differs from the binary's own build while a daemon from a previous binary is still up (§contracts). `host admin export-logs` streams daemon log + store inventory to a Client-chosen path (D-read §04.5). Existing in-app diagnostics (§contracts Diagnostics) gain a Host selector.
