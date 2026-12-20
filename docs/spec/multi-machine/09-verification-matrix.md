# Multi-machine specification — 09 Verification matrix (evidence record)

Records what was actually executed against the spec 08 test matrix, as of
this implementation. Cells are marked:

- **runtime** — executed end-to-end in the listed environment.
- **compile** — type-checked for the target only; no runtime available in
  the development environment.
- **unavailable** — no hardware/OS in the development environment; needs a
  runner on that OS or an explicit descope decision (see §3).

## 1. Host × Client × Transport evidence

| Host | Client | Local socket | SSH (Broker) | TCP/WSS | Relay (Noise) |
|---|---|---|---|---|---|
| Linux | Linux desktop (Tauri command path) | **runtime** — invoke-level `mgp_local_request_invoke_e2e` through the real Tauri IPC stack on the mock runtime; **GUI-level**: real app binary under Xvfb driven by tauri-driver/WebDriver (`e2e/gui-proxy/` harness): `host_ensure_local` + `mgp_local_request` repo_open/create/write/stage/commit/status through the daemon and a bridged `repo-changed` event delivered to a JS listener — `GUI E2E PASS` (WebDriver-attached target; screenshot confirms the window renders). Svelte mount + UI-driven repo-open were **not** asserted in-container despite extensive attempts: the webview renders first paint (1400×900 window titled `mygitui`, splash screenshot verified on both trixie and noble images) but then freezes — pixel-identical frames at 20s/40s/60s+ across Xvfb (software GL/llvmpipe, DMABUF renderer disabled, WebKit sandbox disabled) and weston-headless (no seat/EGL in-container). Module JS does not progress to mount in either compositor, while the same binary's JS executes normally via WebDriver evaluation once navigated (IPC + event delivery proven there, `GUI E2E PASS`). Second-instance argv forwarding verified rc=0 with a session bus. Credible cause: container WebKit compositor stall (no GPU/DMABUF path), not app asset/CSP failure (assets embedded match dist; CSP allows 'self'; WebProcess alive). A GPU-capable runner or a developer desktop is needed for pixel-level mount proof. This is a container-compositor limitation, not an app asset/CSP failure (assets embedded match dist; CSP allows 'self'). core-level `local_proxy_open_commit_and_bridged_event`; direct-socket binary smoke | **runtime** — docker `sshd` container: Broker channel hello/session/status + pairing ceremony (`SSH SMOKE PASS`) | **runtime** — `tcp_ws_pairing_then_paired_session` (pin capture, pair.begin/confirm, paired challenge) | **runtime** — `relay_end_to_end_paired_session` incl. two concurrent clients on one control socket |
| Linux | Browser (Chromium) | n/a (browser has no local socket) | excluded by design (labelled, ADR 0003) | **runtime** — Playwright `e2e/browser-daemon.spec.ts`: embedded bundle over TLS, prompt pairing with Host-displayed code, `session.open`+`repo_status` over WSS | excluded by design (labelled) |
| Linux | macOS/Windows desktop | **unavailable** (no such machines here; protocol is OS-neutral — same binaries exercised via Linux desktop path) | unavailable | unavailable | unavailable |
| macOS | any | **unavailable** — no macOS runner; daemon code is cfg-gated shared paths (LaunchAgent plist generation compiled on Linux only insofar as the cfg branches type-check under their own cfg) | unavailable | unavailable | unavailable |
| Windows | any | **compile** — `cargo check --target x86_64-pc-windows-gnu` clean (named-pipe listener + Broker client + autostart schtasks code); no runtime | compile (same check covers the broker) | compile | compile |

Daemon-side protocol/session/pairing/relay behaviour is additionally covered
by 1115+ Rust unit/E2E tests (framing, resume-gap, editor locks, approval
race, Noise impersonation, pairing lockout) run on Linux.

**Machine files two-daemon GUI proof (ADR 0011 gate) — PASS 2026-12-14:**
Linux desktop GUI against two real daemon processes on one machine
(Local Host daemon :9410 ↔ env-isolated second instance :9411, both panes
as paired Hosts): GUI-driven copy (301 files, sha256-identical), move with
verified source deletion, conflict preflight resolved Skip (destination
mtime/hash untouched), and mid-file pause/resume with partial retention
and byte-identical landing. Evidence and runbook:
[10-machine-files-proof.md](10-machine-files-proof.md). The run also fixed
two bugs it exposed — direct-TCP paired sessions always failing the Hello
handshake (auth_mode `"tcp"` vs `"paired"` in `connect_tcp_ws`, with a
production-path regression step in `tcp_ws_pairing_then_paired_session`),
and Local-lane `machine_*` commands being proxied to the Local Host daemon
instead of staying Client-process.

## 2. Known partials (labelled in UI/contracts, not silent)

- Stream-as-request ops (`repo_log_stream` etc.) return `{"pages": [...]}` with
  graph `rows` laid out daemon-side via `graph::types::layout_page` (same
  builder as the desktop stream; verified in `extended_dispatch_ops_e2e`).
  The browser transport instead rides the `log.pages` StreamOpen stream
  (incremental `{"page": …}` StreamData frames, grant-checked at open and
  re-checked between pages, 200-page budget; verified in
  `log_pages_stream_e2e` + the 100k browser probe), and the collect path
  serializes pages incrementally instead of retaining a Value tree.
- `op_cancel` is preemptible where the engine cooperates: registered
  per-op tokens (`dop-*`, emitted in `op.progress` started/done pairs) abort
  log walks between/within pages (`log_for_consumer` cancel closure), the
  `log.pages` stream (StreamClose sets its token), and clones (child kill).
  Net ops (fetch/pull/push) check the token at dispatch boundaries only —
  libgit2 transfer callbacks offer no abort channel.
- AI job execution is daemon-hosted (`ai.job.run`): the daemon starts its
  opencode serve, creates a session, gathers Host-side context, prompts over
  loopback HTTP (async prompt + message polling, `503 service_starting`
  retry), and records the answer to Tier-1 chat + job state. Verified with a
  **live round-trip** against a stub OpenAI-compatible provider in the noble
  container (`AI JOB PASS`: job `done`, assistant chat appended); the
  no-provider failure boundary is covered by
  `ai_job_run_blocking_reports_serve_failure_without_provider`. The op is
  Full-classified and refused for a Developer or repository-restricted
  grant (`running_ai_on_the_host_is_full_only`).
- Streams are owned by their connection and limited to the kinds the
  daemon serves: a connection that ends takes its in-flight streams with
  it (`a_stream_belongs_to_the_connection_that_opened_it`), and any
  other `streamKind` — `transfer` included, so no Client reads Host
  files by path through a stream — closes with `unknown stream kind`
  (`the_transfer_stream_is_not_served`). `ai.http` is open to an
  unrestricted Full grant only (`ai_http_needs_an_unrestricted_full_grant`).
- Assisted install is implemented backend-side (probe/push/verify/autostart)
  behind the multi-step `HostSetupWizard` screen (probe → confirm →
  install → pair; the Device-row entry opens that wizard, it is not a
  single-confirm flow).
- Desktop proxy is default-on with transport-failure fallback to the
  in-process engine; the Tauri GUI itself was not click-tested headlessly
  (command-level E2E covers the exact `mgp_local_request` core).

## 3. Descope decisions

**Approved by the user on 2026-12-12: full descope of the Windows/macOS
runtime cells for this release.** The release gate for this release is the
Linux runtime matrix (§1) plus the Windows compile check; macOS runtime and
macOS/Windows desktop-client runtime cells are descoped and may be upgraded
later by adding CI runners (windows-latest / macos-latest) without protocol
changes. The evidence statuses in §1 are unchanged by this decision.

The following spec-08 matrix cells cannot be produced in this development
environment and need either CI runners on those OSes or an explicit descope:

1. **Windows runtime host** (named-pipe listener/Broker, logon task) —
   compile-verified only.
2. **macOS runtime host** (LaunchAgent, socket perms) — not even
   target-compile-verified here.
3. **macOS/Windows desktop Clients** against any Host — protocol-identical
   to the verified Linux desktop path, but unexecuted.

With the approval above, the release gate for this release reads:
**Linux runtime-verified across all four transports; Windows
compile-verified; macOS descoped (unverified).**
