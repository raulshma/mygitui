# LAN/Android release checklist and evidence

Status of the eight milestones in
[12-lan-and-mobile-plan.md](../spec/multi-machine/12-lan-and-mobile-plan.md).
"Verified" means runtime evidence from this development line (named
below); anything else is explicitly open. Never mark an unexecuted
check as passed.

| # | Milestone | Status | Evidence / blocker |
| --- | --- | --- | --- |
| 1 | Host networking, security, permissions | Verified | `cargo test --lib -- host::` 121 passed (final sweep) incl. grant ladder, repo scope, live revocation over real TCP/WSS, TLS SANs |
| 2 | Pairing + Remote Access | Verified slice | Host suite 110 passed at landing; Remote Access card, QR challenge (single-use, 5 min), mDNS discovery; desktop pairing UX + Android QR preview pipeline live on device (presented-code decode open — see M5) |
| 3 | Browser + PWA | Verified | `MYGITUI_REQUIRE_DAEMON=1 playwright test e2e/browser-daemon.spec.ts` 5/5 (pair+session, UI opens a repo through the in-app Host folder picker — a silent no-op before this fix, manifest/SW/cache over HTTPS, offline relaunch, daemon-restart reconnect); CI builds the daemon and fails on skip. Final sweep rerun with `e2e/mobile-layout.spec.ts`: 7 passed, 1 flaky (the UI open-repo test passed on retry) |
| 4 | Adaptive interface | Verified slice | `e2e/mobile-layout.spec.ts` 3/3 at 390px touch / 834px tablet / phone→desktop resize + pre-existing `stacked_layout`/`diff-responsive`/`issues-responsive`. Touch gestures implemented: swipe-right stage/unstage, swipe-left row actions, long-press context menu (StatusPanel rows, touch/pen only), pull-to-refresh (Changes + History), Android hardware-back routing — intent recognizers unit-tested (`src/lib/gestures/`). Overview short-viewport single-column scroll added after a POCO-found defect (stats header squeezed the list scrollport to ~95px, stranding Devices/Hosts); `mobile-layout` now asserts Devices reachability + no horizontal blowout at 390×844 (4/4). Pinch-to-text-size implemented (shared persisted scale, clamp 0.7–2.2; editor live via `--editor-font-size`, diff commit-only geometry rebuild) with unit tests (`pinch.test.ts`, `pinchScale.test.ts`) and on-device verification on the POCO (0.7 → 1.4 persisted across a synthetic two-pointer gesture on the diff viewport); the device pass caught and fixed an `onUp` ordering bug that committed the 0.7 minimum for every pinch (final scale now captured before the pointer leaves the map). Dedicated mobile GitHub journey added: `e2e/mobile-github.spec.ts` (390px touch: forge tab by tap → PR list → PR detail with `<details>` body expand → no horizontal overflow) passes |
| 5 | Android app | Partial | Debug APKs build and verify (`aapt2`: `com.raulshma.mygitui` 0.8.0, minSdk 29, arm64 + x86_64; share/shortcut manifest slice; deep-link routing for pair/shortcut/share incl. Kotlin share forwarding (content URIs copied to a cache inbox, frontend imports into the active repo) and the unit-tested frontend router). **On-device verification (POCO F1, LineageOS/Android 15, wireless ADB):** release APK install + launch ✓; debug build exercised mDNS discovery → fingerprint compare (`A448-6B22-15A4-515D`) → `pair-code` pairing (Host records `grant=viewer`) → opened `fixtures/basic` on the paired Host (Status shows `notes.txt`, History lists fixture commits) → Home/background drop + retry reconnect without re-pairing. Device-found defects fixed and re-verified on device: Machine-Files Back trap (`backNav` `close-machine-files`, unit-tested), Overview phone scrollport squeeze (`@media(max-height:900px)` single-column scroll, e2e reachability test), Android Host/Client data-dir EROFS (shell app-data-dir injection in `lib.rs` setup), remote repo-not-open after Host restart (remote opens now record heal roots/sessions like the local proxy), pinch commit ordering (see M4), and two ACL traps (below). Android-native surfaces exercised on the POCO: QR scanner activity launches with a live CameraX preview + ML Kit analysis (theme fixed to AppCompat descendants `QrScanTheme`/`FilePickTheme`; `camera-camera2` implementation added) — decoding a presented code remains unverifiable from this setup (the phone camera cannot see its own screen; deep-link routing is the fallback evidence); SAF picker launches and renders the system DocumentsUI, and the full pick round-trip is verified (picked file copied byte-exact to `cache/pick-inbox`, imported into the active repo over the relay lane — needs a Full grant; see M7); notification permission dialog shown by the OS and granted, `post_notification` lands in `dumpsys notification` with title/body intact, `set_mode active` starts the `ConnectionService` foreground service (service record in dumpsys), widget provider `StatusWidget` registered with `update_state` returning `updated:true` (home-screen pinning itself is a launcher interaction, unverified), share intent (`ACTION_SEND` text) routes through `MainActivity` into the AI-assistant sheet (text prefill sits behind the AI-disabled state for the fixture repo), app-lock `authenticate` settles immediately with `unavailable:true, code:11` (no credential enrolled) and the prompt path now runs on the main thread (background-thread show left the invoke unsettled — fixed with `runOnUiThread` + settle-on-error). ACL mechanism corrected: the five bridge plugins are now declared as inlined plugins in `build.rs` (`InlinedPlugin` + `AllowAllCommands`), minting per-plugin manifests (`<name>:default` in the capability). The earlier app-permission TOML created an `__app-acl__` manifest, flipping Tauri's `has_app_acl` strict mode and rejecting every app command without an explicit allow (`remote_poll_set_paused`, then `host_open_session`) — device-verified fixed by the inlined-plugin move; the TOML and its capability entries are gone. (Emulator path remains blocked on the dev host's missing KVM group; the physical POCO supersedes it for the flows above.) Signed release pipeline verified locally with a throwaway keystore: universal release APK + AAB build and verify (`apksigner verify` exit 0, signer cert SHA-256 matching the keystore fingerprint; `jarsigner -verify` "jar verified"; `aapt2` badging `com.raulshma.mygitui` 0.8.0/versionCode 8000, minSdk 29, targetSdk 37). The generated template ships no signing config and `TAURI_ANDROID_*` env vars alone leave artifacts unsigned (verified), so a guarded `signingConfigs` block reading `gen/android/keystore.properties` was added to `app/build.gradle.kts`, and the secrets-gated `android-release-signed` CI job inserts the same block idempotently; the throwaway key was deleted after verification. Production signing still needs the external (user-held) release keystore + `ANDROID_KEYSTORE_*` secrets — not executed here. SAF file picker, home-screen status widget, and biometric app lock are compile-verified in the rebuilt debug APK and exercised on device as far as recorded above (picker → cache-inbox → `mygitui://share` import lane unit-tested TS-side; widget provider registered; lock prompt path thread-fixed). QR camera scanning (CameraX + ML Kit `QrScanActivity` → `mygitui://pair` deep-link routing) runs live on device; presented-code decode unverifiable from this setup. Background/notifications slice (`BackgroundPlugin` + `ConnectionService` foreground service) verified on device (permission grant, posted notification in dumpsys, service record under active mode); mode picker in Remote Access settings, unit-tested TS pref layer. Also fixed en route: `arboard` (added for M7 clipboard) broke the Android target; now desktop-target-gated with honest stubs on Android/iOS |
| 6 | Session continuity | Partial | Verified: browser auto-reconnect/reattach (M3), configurable AI approval timeout with 5-min remote default (unit-tested), Host-owned transfers/terminals survive disconnect (pre-existing engine), encrypted offline cache end-to-end (AES-GCM + TTL + per-repo clear + crypto-shred on clear-all, disabled by default; opt-in toggle + clear control in Remote Access settings; completed history walks cached and replayed stale-marked with an "Offline copy · cached <time>" badge when the Host is unreachable, unit-tested). Follow-device (Q22, unit-tested): opt-in toggle publishes the active remote tab's checkout path via `presence.set` (throttled/deduped) and mirrors other Clients' `presence.changed` focus on both transports — WsClient (browser bundle) and the desktop/Android event bridge (`mgp-presence-changed`, mapping tested) — repo-granularity, loop-safe. Per-file focus granularity added: publishers report the active editor file (`focusedFile` passthrough, daemon-e2e-verified), followers queue a pending-file-open on the tab that RepoView consumes. Restart recovery drilled at SessionManager level (`restart_restores_unsaved_buffers`: persisted Session + unsaved buffers resurrect across a fresh manager on the same data dir, stale edit locks released). Client-side forget/unpair (Q63): paired-Host card gains Forget — removes the local `hosts.json` record, drops the live connection/session bookkeeping (Local Host refused), and crypto-shreds the offline cache; Host-side record survives until revoked there. Browser-client forget (Q63, unit-tested): Remote Access card offers Forget in the browser bundle — deletes the IDB/localStorage pairing identity, shreds the offline cache, reloads into re-pair. Device-verified on the POCO: Home/background drops the Host connection (History keeps cached rows under a "connection closed" banner); retry on foreground reconnects without re-pairing; Android background modes/notifications exercised (see M5); Host-restart recovery on the remote path (repo reopens after daemon restart via the heal lane, "4 commits" after retry); full restart-recovery drill with unsaved state — an unsaved editor buffer typed on device persisted to the Host Session buffer (600ms-debounced `editor.writeBuffer`), the app process was force-stopped, and relaunch seeded the editor from the Host buffer (`# basic fixture` + marker line, dirty). The drill first failed (buffers were process-memory only; FileEditor never called the Host buffer ops) — fixed by wiring FileEditor to `editor.acquireLock`/`editor.writeBuffer` for paired-Host tabs (`editorBufferSync.ts`, seed gated on buffer base == disk sha, unit-tested) |
| 7 | Transfers + background | Partial | Verified: checksum verify-before-land, partial resume, pause/cancel (pre-existing engine tests); per-transfer bandwidth limits end-to-end on Rust lanes (unit tests + tray UI) and the browser host→host streaming lane (TS pacer mirroring the Rust throttle, unit-tested). SAF pick round-trip device-verified (see M5): picker → `cache/pick-inbox` copy (569078 B, exact) → shared-file import lands the file in the active repo. Requires a Full grant — sessionless machine writes are Full-classified in the ladder (Developer gets `forbidden_access`); a daemon pre-check bug that refused the relay finish for Full-grant Clients holding an Observer session was fixed (`conn_allows_full` exemption, e2e regression in `tcp_ws_pairing_then_paired_session`). ADB-from-Android protocol slice done: `host.adb*` sessionless daemon ops (Full-gated, ladder-tested) behind the explicit Remote ADB opt-in (default off, owner toggle in Remote Access settings, `adb_remote_disabled` refusal otherwise) with typed client wrappers and an ADB-panel target-Host switch (store routes snapshot/history/ops to the remote client; deploy/logcat stay local-only with toasts; unit-tested). Clipboard lane verified at unit level: explicit Host text read/write sessionless ops (Full-gated, headless-safe errors; Rust round-trip/error test) + HostsPanel actions (frontend parser/read-helper tests) |
| 8 | Performance, security, packaging | Partial | Guide set delivered; measured pass recorded below (status/handshake, live-sync event latency, terminal echo, discovery and cached-navigation all met on loopback/host LAN). 100k web fixture run recorded below: bounded log paths verified (stream + chunked collect; legacy whole-walk collect now fails honestly at the 16 MiB frame cap instead of hanging). Protocol version-skew drill verified (`protocol_version_skew_e2e`: future major refused, previous major/minor-skew accepted). Open: Android fixture run (blocked with M5), platform matrix (Win/macOS/iOS-browser/ChromeOS) |

## Performance targets

Measured on a 4-core dev workstation (warm caches, loopback LAN
conditions): criterion benches in `--quick` mode (release profile),
browser timings against a debug-profile daemon with headless
Chromium. Single runs unless noted; the cold-history bench ran
while other builds contended for CPU, so treat it as an upper bound.

| Measurement | Target | Measured | Verdict |
| --- | --- | --- | --- |
| Initial status, basic fixture | ≤ 2 s | cold open+status (500-file synthetic repo) 2.3 ms median; status 500 files/200 modified 1.3 ms; `git status` CLI on checked-in fixtures 0.01–0.08 s | Met |
| Trusted reconnection | ≤ 2 s | pair submit → WS ack 0.37 s (browser probe); spec E2E proves refresh + daemon-restart reconnect (budgets generous, not a tight measurement) | Handshake met; full UI restore unmeasured cleanly |
| Host discovery | ≤ 3 s | First announcement response 0.62 s after daemon start (isolated veth LAN in a netns) and ~0.8 s on the dev host's real LAN with `adb` sharing UDP 5353 via reuse; full SRV/TXT/A records captured on the wire | Met — it was not environmental: mdns-sd 0.13 rejected the `_mygitui._tcp` type (missing `.local.` suffix) on both announce and browse, and the service carried no addresses; both fixed (see probe findings) |
| Live state synchronization | ≤ 300 ms | External repo change → `git.changed` event received in page: 203–210 ms across repeated runs (loopback); dominated by the ~200 ms watcher coalesce floor, not transport | Met on loopback |
| Terminal input response | ≤ 100 ms | `pty_write` → marker echo in `terminal.output` event: 43–47 ms (3 samples, loopback, real PTY + Full grant) | Met on loopback |
| Cached screen navigation | ≤ 200 ms | In-page click→content timing in the real browser UI (debug daemon, headless Chromium, 30-commit repo): warm Status↔Files switches 5–7 ms, warm History re-show 37.5 ms, cold first Files mount 43–91 ms across two runs (MutationObserver around the real button click) | Met |

Probe findings recorded while measuring (both fixed or noted):
- Frame session field spelling mismatch (TS `sessionId` vs Rust
  `session_id`) silently dropped the browser frame session, failing
  Driver-gated ops (`pty_create`) closed for browser Clients. Fixed:
  daemon accepts both spellings on read (serialized form unchanged);
  TS normalizes event `session_id` → `sessionId`. Regression tests on
  both sides; browser-daemon E2E still 4/4.
- `mygitui host admin grant` against a RUNNING daemon originally
  wrote only the pairing file while the daemon served grants from
  memory (applies at restart). Fixed: the pairing store live-reloads
  `clients.json` when its fingerprint changes (unit-tested grant +
  revoke visibility across two store instances).

- LAN discovery never announced before the mDNS fix: mdns-sd 0.13
  `check_domain_suffix` rejects `_mygitui._tcp` (it requires the
  trailing-dot `_mygitui._tcp.local.`) on both `register` and
  `browse`, the `ServiceInfo` carried an empty address set with
  addr-auto off (no A records), and every failure was swallowed by
  `.ok()?` — three sessions of "adb owns UDP 5353" theorizing
  followed. Fixed with one shared `MDNS_SERVICE_TYPE` constant,
  primary-LAN addresses + `enable_addr_auto()`, and per-stage
  warn/info logging in `announce_mdns` (construction unit-tested).
  Measured after: ~0.6–0.8 s daemon-start → first browse response
  on both an isolated veth LAN and the dev host's real LAN (adb's
  reuse-bound 5353 sockets coexist fine).

- The browser Client could not open any repository through its UI:
  `pickFolder()` returns null outside Tauri (Overview "Add folder…"
  and the tab-strip "+" silently no-opped), and even with a path the
  first `repo_open` was refused `forbidden_role` because paired
  connections attach as Observer until a Session exists while the
  WsClient only attached the Session afterwards. Fixed with an
  in-app Host-path picker dialog (Overview and tab-strip now share
  App's promise-based `pickFolderForUi`) and session-open-first in
  `MgpWsClient.request("repo_open")`. Regression coverage: maintained
  browser-daemon e2e (UI picker → tab → History) + wsTransport
  ordering test. Known cosmetic remainder: the Overview Devices
  section still shows desktop-only load errors in the browser bundle.

- Oversized framed responses were silently dropped by the
  connection writers (size-capped encode), hanging the client on a
  frame id that never arrived — a whole-history collect at 100k
  commits (~46 MB) hit exactly this. Fixed at both seams:
  `send_response` answers `frame_too_large` instead of queueing an
  unencodable frame (unit-tested), the Rust client refuses oversized
  requests up front, and log collect gained cursor-resumed chunking
  (`after` + `page_budget`, default 200 pages) so framed transports
  deliver histories in ≤16 MiB envelopes; the browser transport
  rides the incremental `log.pages` stream.

Related engine datapoint: cold first history page (fresh engine,
full topo build over a generated 100k-commit history, then page 1)
1.36 s median — warm-cache paging is the `log_250k` bench's domain
and remains to be recorded hardware-for-hardware. 100k web runs
(generated fast-import repo, 38 MiB pack, real paired browser
Client over WSS, debug-profile daemon): open 47 ms, repo_status
1.5–6.5 ms, daemon RSS 71 MiB idle / 97 MiB paired / 107 MiB after
open+status. The original unbounded collect walk grew daemon RSS to
~1,052 MiB; after the fixes (incremental text assembly, raw-JSON
responses with no Value tree, chunked/streamed delivery): legacy
whole-walk collect peaks at 313 MiB and fails honestly with
`frame_too_large` (45.7 MB response > 16 MiB cap), chunked collect
delivers all 100,000 commits in 11 chunks peaking at 267 MiB, and
the `log.pages` stream delivers 200 pages in ~4.8 s with first page
at ~28–49 ms and RSS flat across repeated walks (267→269 MiB — the
retained remainder is libgit2 pack caches + allocator arenas, not
per-walk growth). Android fixture run stays blocked with M5.

## Phone shell, Host discovery, remote Host setup, AI on a chosen Host (2026-12)

"Automated" below means the Tauri mock in headless Chromium. A Poco
wireless pass after the automated runs covered, on a real phone
against a real Host: mDNS discovery finding the Host, pairing with
matching fingerprint, the folder picker opening at the Host home,
`basic` opening over the relay, the per-Host AI routing showing in
the assistant header, and System Back popping correctly. It did not
cover a real SSH setup-wizard run or an actual AI turn end to end —
those stay in the Open column below, as do the predictive-back and
Android-permission items.

| Area | Automated evidence | Open — needs a device or a second machine |
| --- | --- | --- |
| Phone shell + System Back (ADR 0017) | `e2e/phone-shell.spec.ts` 8/8: seven at 390×844 with an Android UA and touch (tab bar, detail screens, sheets flush with the bottom edge, floating layers above the bar, menus, change rows), where Back is delivered through the mocked `plugin:app` listener the app registers with `onBackButtonPress` — root screens call `move_to_back`, a detail pops, a sheet closes, a repository returns to the library; the eighth runs a phone-sized browser tab with no Tauri mock, where the history sentinel gives `history.back()` the same routing — a detail pops, a sheet closes, a root stays put with the sentinel re-armed. `backNav.test.ts` 22. The pass found and fixed two defects that only a Back press reveals: the listener was registered with the global event API, which never receives the press, and the always-mounted toaster counted as an open overlay, so Back never left the current screen. (`e2e/mobile-layout.spec.ts` is now 4 tests: the 390px case with a mouse is a narrow desktop window and expects the desktop layout.) | Predictive-back animation, `move_to_back` at the root, the local-network permission dialog on Android 17+. The Kotlin `ShellPlugin`/`LanPlugin` are compile-verified only |
| Host discovery (ADR 0018) | Rust `host::discovery` 13 tests (address order, reachable-first probing, fingerprint-gated endpoint refresh that never widens a transport, browse events); `hostDiscovery.svelte.test.ts` 14, `lan.test.ts` 10 | The browse and the paired-Host address follow on a real LAN, including a Host that changes address; the permission flow on Android 17+ (the device evidence in M5 is Android 15 and predates this pass) |
| Remote Host setup wizard | Rust `host::assist` 5 tests; `setupSteps.test.ts` 5, `pairingFlow.test.ts` 13 (QR fingerprint mismatch refuses before confirming) | Not exercised against a real SSH machine: one full run (install → Remote Access → autostart → pair as owner) plus the wrong-architecture and firewalled-port paths |
| AI on a chosen Host (ADR 0019) | Rust `host::ai_proxy` 12 tests (request validation, incremental body decoder, dropped headers); `hostTunnel.test.ts` 15, `aiTargets.svelte.test.ts` 15 | Not run end to end across two machines: the assistant on Host B driven from Client A, and the Viewer/Developer refusal shown in the picker |

`lan` and `shell` are declared like the other bridge plugins (inlined
in `build.rs`, seven in all), each with its generated `<name>:default`
entry in the capability. Gates at the end of the pass: `svelte-check`
0 errors, 0 warnings; `vitest` 291 files / 4108 tests; Playwright 144
passed; Rust fmt, clippy `-D warnings`, 1350 unit + 1 integration
test. (Post-merge note: the Windows clippy job was red on Unix-only
test helpers in `ai_proxy.rs`/`daemon.rs`/`opencode.rs` missing
`#[cfg(unix)]` gates; gating them is the fix, CI re-run pending.)

## User documentation

- [Android app](android.md)
- [Browser and PWA](browser-pwa.md)
- [LAN and firewall](lan-firewall.md)
- [Pairing and permissions](pairing-permissions.md)
- [Security and privacy](security-privacy.md)
- [Headless Host](headless-host.md)

## To close the release

1. Exercise the remaining Android-native surfaces on the POCO and
   record results in M5. Done so far: launch/discovery/pairing/repo
   flows, QR preview pipeline, SAF pick round-trip (byte-exact
   import into the repo, Full grant required), notification
   permission + posting, background service, widget provider,
   share routing, app-lock settle, pinch commit. Still open:
   decode of a presented QR code (needs a second screen/camera),
   home-screen widget pinning, app-lock prompt with an enrolled
   credential.
2. Create the release keystore outside the repo and set the
   `ANDROID_KEYSTORE_*` secrets; the `android-release-signed`
   workflow job then builds the signed arm64 APK only
   (`app-arm64-release.apk`; pipeline verified locally — see M5)
   for publication from GitHub Releases.
3. Run the fixture performance pass (basic, commits-100k,
   files-scale) on Android emulator/device and browser; fill the
   target table with measured values and conditions.
4. Desktop regression pass with Remote Access disabled (layouts,
   shortcuts, themes, AI) and an upgrade drill from the pre-grant
   build (legacy pairings suspend, local access preserved).
   Evidence in hand: `cargo test --lib -- host::` 121 passed incl.
   `legacy_pairing_without_grant_is_suspended_until_reviewed`;
   desktop-viewport Playwright subset green (smoke/theme/
   workspace_layout/stacked_layout — 13 passed + smoke rerun 7/7;
   two cold-start flakes passed on retry). The desktop binary GUI
   walk itself could not run in this environment (no display or
   Xvfb available) and remains to be executed on a display machine.
5. Run the 2026-12 pass above on a device and, where a second machine
   is named, with one: phone shell and System Back, discovery and the
   paired-Host address follow, one real remote Host setup, the
   assistant on a chosen Host.
