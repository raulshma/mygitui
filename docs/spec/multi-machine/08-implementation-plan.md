# Multi-machine specification — 08 Implementation work packages & test gates

Engineering sequence only (release ships complete per §00.6). Each WP lands behind the existing test gates: `npm run test`, `npm run check`, `cargo fmt/clippy -D warnings`, `cargo test` (3-OS CI), Playwright smoke, pre-push hook. Property tests follow existing conventions (`prop_assume!`, committed regression seeds).

## WP0 — Service extraction refactor (no behaviour change)

Extract EngineService/WorkspaceService/ForgeService trait surfaces from `ipc/*.rs` handlers; Tauri handlers become thin adapters over them for the *local* path; `RemoteGitEngine` behind fallback adapter (§01.1). Exit: full existing suite green on all 3 OSes; no FE changes.

## WP1 — MGP core + Local Host unification

Framing/Hello/capability negotiation (§02.1–2.3), local-socket transport, daemon skeleton (identity, stores §03.8, lockfile), SessionManager open/attach/detach/close with Tier-1/Tier-2 durability (§03.2/3.3), event log + resume (§03.4). Desktop app becomes Local-Host Client (supervisor §05.4.3; migration §06.3). Exit: desktop app fully functional against Local Host daemon; `cargo test` protocol round-trip + resume-gap property tests.

## WP2 — Daemon-hosted execution parity

PTY registry + streams (§02.4), OpQueue Host-side, watcher broadcast, autofetch/forge-poll timers, host opencode + AI jobs/chat/approvals (§03.6), credential prompts (§07.5). Exit: parity §04 classes D rows for execution surfaces; approval broadcast test (2 Clients, observer refusal).

## WP3 — Pairing + SSH transport + mDNS

KeyStore/pairing records/ceremony (§07.2–3), Broker (§02.4.3), assisted install wizard (§05.4.1), discovery (§02.4.6), Add-Host/Hosts UI (unified tabs, Hosts view §03.9). Exit: two-machine LAN pairing end-to-end (CI containers + manual matrix); changed-key hard-block tests.

## WP4 — Direct TCP/WSS + browser Client

TLS listener + WS (§02.4.2), web build served by daemon (§05.5), wsTransport (§01.5), capability labelling (§04.6), in-app Host path picker (§04.1.1). Exit: browser drives full §04 D set; Playwright browser-client smoke on Linux host.

## WP5 — Parity completion

Editors/mergetool streaming (§04.2/§1: temp staging, save-back, conflict flows, VS Code `--remote` with `sshAlias`), clone-to-Host, archive/bundle destinations, Overview-for-unopened-Host, buffer locks (§03.7) with conflict dialog. Exit: §04 table fully green incl. previously-remote-unsupported features (stash rename, rebase reword/`exec`, per-ref reflog).

## WP6 — Relay

Relay binary mode + control protocol (§02.4.5), Noise tunnel (§07.4), desktop Relay transport + endpoint fallback order. Exit: NAT-simulated topology test (containers, Relay-only path); impersonation-failure test (wrong pinned key); metadata-only assertion test (relay corpus scan).

## WP7 — Migration & settings

Wizard (§06.2), local auto-migration (§06.3), settings export revision (§06.5), fallback labelling + upgrade affordances (§04.7). Exit: fixture-based migration tests from a seeded pre-multi-machine profile; rollback test.

## WP8 — Hardening & release gates

Version-skew matrix tests (N/N−1 both roles, §02.1), crash/restart durability tests (daemon kill mid-terminal/mid-edit), watcher-soak extension to daemon (RSS gate precedent), security review pass over §07 (pairing lockout, prompt injection via Host names, path traversal in picker/streaming temp staging), per-OS autostart verification in CI VMs (LaunchAgent/systemd-user units present; Windows task w/o stored password), packaging (signed manifest, sidecar embedding, headless artifacts), docs: `contracts.md` gains MGP operation registry section generated from the same registry as Tauri commands; `state-machines.md` gains Session/Host/pairing machines; README feature/roadmap update.

## Test matrix (release gate)

Evidence record (which cells are runtime-verified vs compile-only vs
unavailable, and the descope decisions outstanding): `09-verification-matrix.md`.

Hosts × Clients: Host {Linux, macOS, Windows} × Client {Linux, macOS, Windows desktop, browser} over transports {local, SSH, TCP/WSS, Relay} — full cross-product required for D-class features; labelled-exclusion cells (§04.6: browser×{SSH,Relay}) asserted as graceful-labelled, not merely untested. Two-Client Session tests (Driver+Observer, approvals race, editor lock contention, disconnect/reattach mid-run) on at least one Host OS per release.
