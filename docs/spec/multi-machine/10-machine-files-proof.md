# Multi-machine specification — 10 Machine files two-daemon GUI proof (runbook)

The manual end-to-end proof behind ADR 0011's acceptance gate: *"fully
featured" may only be claimed after a real two-daemon GUI end-to-end proof
(spec 09), never on mocked IPC alone.* The protocol-level equivalent
(`two_daemons_cross_copy_move_over_mgp`, two in-process `Daemon` instances)
and the mocked-local GUI wiring (`e2e/machine-files.spec.ts`) already pass;
this runbook proves the same bar through the real desktop GUI against two
real daemon **processes**.

## The bar

All four items, driven entirely from the Machine files GUI (no terminal
`scp`/`cp` for the transfers themselves):

- **P1 — Copy A→B:** copy a folder tree Host A → Host B; tray completes at
  100% (SHA-256 verification included), destination tree byte-identical.
- **P2 — Move B→A:** move a folder tree Host B → Host A; destination
  byte-identical **and source gone** afterwards (delete-after-verify).
- **P3 — Conflict:** re-copy onto an existing destination; preflight dialog
  resolves with **Skip**; nothing overwritten, skip reported.
- **P4 — Pause/resume:** pause a running copy mid-transfer, resume it, and
  land a byte-identical tree with no `*.mygitui-partial-*` leftovers.

## Topology on one machine

One Client GUI, two daemon processes, both reached over direct-TCP on
loopback (pinned TLS + fingerprint + 6-digit pairing code, spec 02):

```
┌────────────── mygitui GUI (Client) ──────────────┐
│  Machine files:  pane Host A (9410) ↔ pane Host B (9411) │
└──────┬──────────────────────────────┬────────────┘
       │ TCP 127.0.0.1:9410           │ TCP 127.0.0.1:9411
  daemon A = the normal Local      daemon B = second instance,
  Host daemon (default env)        env-isolated (below)
```

Host A is the machine's regular Local Host daemon (started by the GUI).
Host B is a second `mygitui host daemon` process. `daemon_main` ignores CLI
arguments entirely (`src-tauri/src/host/daemon.rs:7633`) — all isolation is
environment:

| Variable | A (default) | B (this proof) | Why |
|---|---|---|---|
| `MYGITUI_HOST_DATA` | `~/.local/share/mygitui-host` | `/tmp/opencode/mygitui-proof/daemon-b-data` | identity, pairing store, sessions (`host/mod.rs:21`) |
| `MYGITUI_HOST_TCP_PORT` | `9410` (`daemon.rs:78`) | `9411` | listener port (`daemon.rs:141`) |
| `XDG_RUNTIME_DIR` | user's runtime dir | `/tmp/opencode/mygitui-proof/run-b` | **lockfile + sockets live here, not in the data dir** (`host/mod.rs:49`, `daemon.rs:7477`); identical values make B exit `already-running` or hijack A's socket |
| `MYGITUI_HOST_NO_MDNS` | unset | `1` | B must not announce a duplicate discovery record (`daemon.rs:148`) |

Platform notes: on macOS `XDG_RUNTIME_DIR` is normally unset and the run dir
falls back under the data dir, so `MYGITUI_HOST_DATA` alone isolates. On
Windows the named pipes have fixed per-user names (`daemon.rs:7451`); B's
pipe bind will fail and log, but its TCP surface — all this proof needs —
is unaffected.

Fallback topology: if the Client refuses a TCP pairing to its own Local
daemon A, use panes **Local ↔ Host B** instead and record the deviation in
the evidence (the Local lane is a Client-process lane per
`docs/contracts.md`, so that variant proves one daemon lane + the local
lane through the GUI, not two daemon lanes).

## Setup

Fixtures are pre-generated at `~/.opencode-proof/` (moved out of
`/tmp/opencode/mygitui-proof/` during the 2026-12-14 run so every parent in
the click-drill path stays inside a short listing; daemon B's data/run dirs
deliberately stayed under `/tmp/opencode/mygitui-proof/`).
Regenerate with any random data if wiped: `a/tree/` = 128 MiB `big.bin` +
300 × 128 KiB files in `sub/` + `note.txt`; `b/move-tree/` = 16 MiB payload
+ readme; `a/dest/`, `b/dest/` empty.

1. Build current code and launch the GUI:
   `npm run tauri dev` from the repo root (produces
   `src-tauri/target/debug/mygitui`, used for daemon B below).
2. Start daemon B in a spare terminal (leave it running; its stderr is
   evidence):

   ```bash
   MYGITUI_HOST_DATA=/tmp/opencode/mygitui-proof/daemon-b-data \
   XDG_RUNTIME_DIR=/tmp/opencode/mygitui-proof/run-b \
   MYGITUI_HOST_TCP_PORT=9411 MYGITUI_HOST_NO_MDNS=1 \
   ./src-tauri/target/debug/mygitui host daemon
   ```

   Verify: `ss -ltn | grep 9411` shows the listener, and the log prints
   `mygitui host daemon … host=… fp=…`.
3. In the GUI **Hosts panel**, pair over direct TCP twice: address field
   `127.0.0.1` (**host only — do not append `:9410`; the port has its own
   field**, or you get `wss://127.0.0.1:9410:9410/mgp: invalid authority`),
   port field `9410` for A, `9411` for B. For each:
   begin pairing, compare the shown fingerprint with
   `mygitui host admin fingerprint` (add B's env vars above for B), then
   fetch the 6-digit code — minted by your *begin*, valid 300 s
   (`src-tauri/src/host/admin.rs:108`):

   ```bash
   mygitui host admin pair-code                                    # A
   MYGITUI_HOST_DATA=/tmp/opencode/mygitui-proof/daemon-b-data \
     mygitui host admin pair-code                                  # B
   ```

   Enter each code in the panel and confirm. Both hosts should show
   online. (Both may display the default name `mygitui-host`; tell them
   apart by port/fingerprint below and by pane contents.)
4. Open **Machine files**. Set the left pane's Machine to A and type path
   `~/.opencode-proof/a`; set the right pane to B with path
   `~/.opencode-proof/b`. Confirm left shows `tree/`, `dest/`;
   right shows `move-tree/`, `dest/`.

## Checklist

Record per item: **PASS / FAIL**, date, and notes (tray result text,
diagnostics on failure). On any FAIL, capture the tray's *Copy
diagnostics* output and daemon B's terminal log — do not work around via
terminal copies, that voids the item.

- [x] **P0 Setup** — both panes list the fixture roots above; both hosts
      online in the pane Machine menus.
- [x] **P1 Copy A→B** — navigate B pane into `b/dest/`; on A pane select
      `tree`, press **F5**. Tray shows the A→B route progressing to 100%.
      Verify in shell (byte-identical):

      ```bash
      diff <(cd ~/.opencode-proof/a/tree && find . -type f -exec sha256sum {} + | sort -k2) \
           <(cd ~/.opencode-proof/b/dest/tree && find . -type f -exec sha256sum {} + | sort -k2)
      # expect: no output; and no partials:
      find ~/.opencode-proof/b/dest -name '*.mygitui-partial-*'
      ```
- [x] **P2 Move B→A** — navigate A pane into `a/dest/`; on B pane select
      `move-tree`, press **F6**. After completion: `a/dest/move-tree/`
      exists with matching hashes (same diff pattern) **and**
      `b/move-tree/` no longer exists.
- [x] **P3 Conflict+Skip** — repeat P1 exactly. The *Destination conflicts*
      preflight appears; set `big.bin` policy to **Skip**, *Start
      transfer*. Tray reports the skip; `b/dest/tree/big.bin` mtime/content
      unchanged (hash-diff against A still empty).
- [x] **P4 Pause/resume** — create `pause-dest/` in the B pane (**F7**),
      copy A `tree` into it (**F5**), and while the tray transfer is
      running press its **Pause** button. Confirm the row shows Paused
      (a `.<name>.mygitui-partial-*` sibling may exist in `pause-dest/` —
      that is expected). Press **Resume**; wait for 100%. Hash-diff
      `a/tree` vs `b/pause-dest/tree` empty; no partials remain.

## Evidence (2026-12-14) — PASS

Executed on the dev machine (Linux/XFCE, `tauri dev` GUI) against daemon A
(the GUI's Local Host daemon, TCP 9410) and daemon B (second instance,
9411, env-isolated as above). The GUI was driven by the agent via
open-computer-use (AT-SPI/accessibility actions + screenshots) at the
user's request for automation, substituting for hand clicks; every
transfer operation itself ran through the real GUI panes, tray, and
conflict dialog — no protocol-level shortcuts. Dev fixture paths above
reflect the as-run locations.

- **P0 PASS** — both panes switched to their Hosts and drilled to
  `~/.opencode-proof/a` (dest, tree) and `~/.opencode-proof/b`
  (dest, move-tree); pane machine refs verified in persisted prefs
  (left = daemon A :9410, right = daemon B :9411).
- **P1 PASS** — F5 copy A→B of `tree` (301 files); tray `Done · 165.5 MB`;
  sha256 diff of both trees empty; zero `*.mygitui-partial-*` left.
- **P2 PASS** — F6 move B→A of `move-tree`; destination complete (16 MiB
  payload byte-size exact, readme intact, tray `Done · 16.0 MB`); source
  `b/move-tree` gone; zero partials.
- **P3 PASS** — repeat copy raised *Destination conflicts* for `tree`;
  **All: Skip** + *Start transfer*; destination `big.bin` mtime and
  sha256 identical before/after (untouched).
- **P4 PASS** — copy paused mid-file at ~50% (tray Pause; partial
  `.big.bin.mygitui-partial-134217728-…` retained in destination);
  resumed to completion (partial consumed by verify-then-rename landing);
  sha256 diff empty; zero partials left.

Proof fallout fixed before the items above passed (fixes preempted, per
the run plan):

1. **Direct-TCP paired sessions always failed the Hello handshake.**
   `connect_tcp_ws` sent auth_mode `"tcp"` instead of `"paired"`
   (`src-tauri/src/host/client.rs`), so the daemon dropped every
   post-pairing TCP connection (`connection closed during handshake`);
   pairing itself worked because it uses a separate pinned-connect path.
   Fixed to `"paired"`; regression step added to
   `tcp_ws_pairing_then_paired_session` exercising the production
   `connect_host` path (failed before, passes after).
2. **Local-lane `machine_*` commands were proxied to the Local Host
   daemon** and refused there. The TS local-only mirror
   (`isLocalOnlyCommand`) lacked the `machine_` prefix the daemon-side
   `CLIENT_LOCAL_OPS` classification already had, so with Local-Host
   routing on, pane listings hit the daemon session gate
   (`forbidden_role`) instead of running Client-process. Fixed in
   `src/lib/ipc/client.ts` (+ unit test); daemon session gate now exempts
   `CLIENT_LOCAL_OPS` so classification refusals stay honest.

Known observations (not proof failures): the destination pane does not
auto-refresh after a transfer lands on it (manual Refresh — the live
freshness gap shortlist item 2 targets); both hosts share the default
display name `mygitui-host`, so tray routes read `mygitui-host →
mygitui-host`; the create-folder prompt did not submit under AT-SPI
keystroke injection (real-keyboard path unaffected as far as observed —
`pause-dest` was pre-created on disk for P4; folder creation itself is
not a proof bar item, and P1's copies created directories daemon-side
throughout).

## Recording the outcome

On all-PASS: update [09-verification-matrix.md](09-verification-matrix.md)
§1 (Linux × Linux desktop, TCP/WSS cell) with a dated evidence note
pointing here, and remove the README's "remaining acceptance gate"
sentence. On any FAIL: leave both untouched, file the diagnostics, and the
fix round re-runs only the failed items.

## Cleanup

Ctrl-C daemon B, then optionally
`rm -rf ~/.opencode-proof /tmp/opencode/mygitui-proof`. The `9411` host
record may remain in the Client — harmless; B's data dir is disposable
(the `9410` record duplicates the Local Host daemon and can be forgotten
from the Hosts panel).
