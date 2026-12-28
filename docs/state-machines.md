# State Machine Registry

Every lifecycle in the app — where it lives, how it is encoded, and its
status. Companion to `docs/contracts.md` (which owns the wire shapes; this
file owns the behavior machines that produce and consume them).

Statuses: **explicit** = a typed union / persisted state file, invalid
states unrepresentable — keep it that way. **implicit-ok** = a simple
2-state machine whose nullable/boolean encoding is clear and tested — no
work needed. **fixed** = was implicit, caused (or invited) a real defect,
now explicit or repaired. **follow-up** = still implicit; change is
warranted but not urgent — see the backlog at the bottom.

## Shared primitives (the canonical encodings)

The two machines that kept being re-invented ad hoc now have one tested
home each; new code reaches for these instead of re-encoding:

- **`AsyncData<T>` / `AsyncMap<T>`** — `src/lib/state/async.svelte.ts`.
  One idle/loading/ready/error value per cache key; ready data rides
  along as `previous` across refreshes, and only the newest run's result
  lands (the stale-token guard is built in, so no async callback has to
  remember one). `silent` refreshes keep the visible entry; `set` patches
  a ready entry; `reset`/`resetPrefix` drop subtrees. Canonical for
  archetypes 3 + 4.
- **`DialogState<A>`** — `src/lib/state/dialog.ts`. `{ open: false } |
  ({ open: true } & A)` — a dialog's args travel with its open flag, so
  no open/close site can hand-reset siblings and "open with last run's
  args" is unrepresentable. Canonical for archetype 1 (as applied to
  dialogs).
- **`OverlayStack`** — `src/lib/state/overlays.svelte.ts`. Layered owner
  of "which overlay is on top" (panel < palette < context menu < dialog);
  Escape affordances of stackable overlays defer to it.
- **`loadVersioned`** — `src/lib/state/persist.ts`. The `{ v, data }`
  storage envelope + migration registry; reads accept legacy unversioned
  payloads as v1 and drop versions newer than the registered upgraders.

## Encoding archetypes (the vocabulary)

These are the ways a state machine hides in this codebase. When adding
or reviewing code, match against them — the shared primitives above are
the canonical encodings for the first three:

1. **Nullable-pile mode fields** — "one of N modes" encoded as N parallel
   nullable fields resolved by an if-chain. Every transition must
   hand-reset the siblings; one missed reset is a bug. Rule: **one mode =
   one union, one `$state`** (`DialogState<A>` for dialogs; the
   CenterPane pattern in RepoView for view modes).
2. **String/regex sentinels** — a protocol carried as an untyped string,
   classified by pattern-matching on the other side. Rule: **type the
   wire** (ts-rs enum) and keep exactly one sentinel comparison site.
3. **Parallel loading/error/data triples** — `X` + `XLoading` + `XErrors`
   maps with reachable invalid combos (`loading && error`). Rule: **one
   `AsyncData<T>` per key**; derive what you can, don't co-store.
4. **Hand-rolled transition guards** — stale tokens, edge detectors,
   epoch mirrors, armed/fired toast-once flags. Correct but untyped; every
   async callback must remember the guard. Acceptable when isolated
   (`AsyncMap` when they multiply); consolidate when they spread.
5. **Lifecycle ownership gaps** — nobody kills/cleans up: a session, a
   map entry, a dialog outliving its reason. Rule: **the thing that ends
   the lifecycle unregisters itself** (exit waiter, reader task, done
   event, op cancel, repo close, device disconnect), and every "insert
   before async" needs a failure-path removal.
6. **Missing terminal states** — a two-state machine (`null` / data) with
   no error state, so failure renders as an eternal spinner. Rule: **if a
   fetch can fail permanently, the UI needs a third state** (`AsyncData`
   error carries the stale data forward).

---

## App shell & tabs

| Machine | States | Source of truth | Status |
|---|---|---|---|
| App shell view | `launching → home/recents ⇄ workspace` (+ offline sub-state per tab) | `App.svelte` derives off `tabStore` (`launching = restoring && activeId === null`) | implicit-ok (tested: `tabs.test.ts`) |
| Tab lifecycle | `closed → opening → open ⇄ active` (+ `offline` for remote) | `src/lib/stores/tabs.svelte.ts` (`Tab.id`/`openError`; remote tab id = its `ssh://` URI) | fixed: `openRemoteTab` re-finds the tab after the await — a double-clicked Retry used to `splice(-1, 1, …)` an unrelated tab away. `openHostTab` carries the same rule for `host://` tabs (the stale reference took the strip's LAST tab with it, which also removed the switcher's only Host tab) |
| Machine switch (per tab) | `idle → switching(target) → idle`; attach-first — the new Session/repo opens before the old one is released — and serialized PER TAB: a second pick waits for the first | `tabs.svelte.ts` `switchTabHost` (`#switching` promise map) + `#switchTabHost` (re-checks "still open" after every await and releases the fresh Session otherwise) | fixed: two quick picks raced on stale snapshots (wrong final target, leaked Session), and a tab closed mid-switch was retargeted back into existence |
| Checkout identity attach | `key: null → key: repositoryKey`, only if the tab is still open under the SAME id + root when the lookup lands | `tabs.svelte.ts` `#attachRepositoryIdentity` | fixed: a switch that landed first let the OLD checkout's identity be recorded under the NEW root |
| Machine list load | `loading → loaded \| failed → retrying(backoff 0.5 s → 60 s) → loading` | `HostSwitcher.svelte` (`loadHosts`, `HOSTS_RETRY_MS`) | fixed: one shot at mount — a refused `hostsList()` left the list empty and the switcher chip hidden for the whole session |
| Session restore | `restoring → restored` | `TabStore.restoring` + `restoreSession()`; popouts call `skipRestore()` at startup so `launching` can never wedge | fixed: popouts never ran `restoreSession`, leaving `restoring` true forever — any future popout-side reader wedged (2026-11 wave #13) |
| Terminal teardown | per-repo pty: `absent → starting → live → exited/failed`; teardown = kill + forget | `src/lib/terminal/terminalStore.svelte.ts` (`TerminalStatus` union — explicit); teardown trigger | fixed: `TabStore.closeTab` disposes the repo's terminals (the single close choke point); RepoView unmount stays as backstop. Previously only last-tab unmount disposed — background tab closes leaked shells (M5 contract violation) |
| Status fetch | `unloaded (null) → loaded`, **now also `error`** | `Tab.status` + `Tab.statusError` (`tabs.svelte.ts`); rendered by `StatusPanel` | fixed: a failed first `repo_status` used to spin forever; now an error state with Retry. A failed refresh on a loaded tab still keeps the previous status |

## Center editor (RepoView)

| Machine | States | Source of truth | Status |
|---|---|---|---|
| Center pane mode | `empty \| diff(entry) \| commit(commit) \| compare(result) \| workflowRun(runId) \| actionRun(runId) \| files` | `CenterPane` union, one `$state` in `RepoView.svelte`; per-mode projections are `$derived` | fixed: was six parallel nullables; the repo-switch reset missed three of them, so repo A's file tabs ran IPC against repo B |
| Diff stream | `idle → streaming → loaded` (token-guarded); one stream per SIDES key — the active tab's scope, or its commit pair when pinned | `diffFiles`/`diffLoading`/`diffHunkable` + `diffToken` + `diffStreamKey` in RepoView; key from `diffTabs.ts` `diffSidesKey` | implicit-ok (stale-token pattern; per-repo reset owned by the mode union) |
| Diff tab set | per tab: `live(scope: staged \| unstaged) ⇄ pinned(base → commit)`, then `closed`; a live tab whose file left the status is a commit CANDIDATE until proven | `src/lib/components/panels/diffTabs.ts` (`DiffTab.pinned`, `reconcileDiffTabs` → `candidates`, `commitLandedOn`, `pinDiffTabs`) driven by RepoView `runWatcherDiffRefresh` (fresh status first) | fixed: a committed file's tab closed the moment it left the status. Now the tab stays on `parent → commit` (VS Code keeps the editor open; here it keeps showing the change, labelled committed, read-only) and returns to a live diff when the file changes again; pinned views persist in the workspace session. "Committed" is proven by SHAs — the new HEAD's first parent equals the HEAD the live diff was last streamed against (`liveDiffHead`) — never by `head_moved` (a stash writes a ref too): a stash, reset or checkout closes the tab as before |
| File workspace tabs | `openFiles[]` + `activeFile`, VS Code-style | RepoView (repo-scoped; reset on repo switch) | fixed: the same missed-reset bug kept repo A's open files mounted in repo B |
| Auto-open first change | fires once per repo when `center.kind === "empty"` | RepoView `autoOpenedFor` | fixed: the old guard checked five nullables but not `filesMode`, yanking an open workspace aside |
| History multi-select | `∅ ⇄ multiShas (sha-ordered)` + `anchorSha` for shift-click ranges | `HistoryView.svelte` (`multiShas`, sha-owned like the single select; `selectedShas` feeds cherry-pick/revert) | fixed: was index-based, held alive only by an epoch-mirror effect — a missed mirror let Cherry-pick act on rows the user never picked; the mirror is gone and the selection now survives stream restarts by design (2026-11 wave #11) |

## Dialogs & overlays

| Machine | States | Source of truth | Status |
|---|---|---|---|
| Per-dialog open/args | `closed → open(args) → closed` | `DialogState<A>` (`src/lib/state/dialog.ts`), one `$state` per dialog: `branchOps` controller slots, App add/edit-device, `FilesPanel` prompt/confirm, `HistoryView` planner + sha slots | fixed: was "boolean + N arg fields, reset ad hoc" across ~10 files — an "Add" dialog could pre-fill with a stale device, and a callback lived in `$state` (2026-11 wave #1) |
| Modal stacking / Escape | layered stack (panel < palette < context menu < dialog) | `OverlayStack` (`src/lib/state/overlays.svelte.ts`); palette/context-menu/conflict-editor/floating-assistant register; palette Escape defers to a higher overlay | fixed: was unarbitrated (2026-11 wave #10). Dialog-family Escape stays self-closing — bits-ui paths are focus-scoped and close only themselves |
| Conflict editor busy | `null → resolve(path) \| abort → null` | `ConflictEditor.svelte` (`busyState` tagged union; per-file resolve disables only that file's buttons) | fixed: was `busyPath` doubling as the magic `"::abort"` sentinel (a real path could collide); the armed-abort 4 s timer also leaked past unmount — both repaired (2026-11 wave #8) |
| Confirm/prompt flows | same primitives; danger classification is explicit | `src/lib/components/safety/safetyModel.ts` (`DangerLevel` — explicit, tested) | explicit (model) / fixed (wiring) |
| Reset confirmation gate | `checking → planned(kind: noop \| forward \| undo \| diverged)`; confirm needs an ack checkbox when removed commits are on a remote OR anything is unverified, and a type-to-confirm (branch name) when pushed work meets a destructive mode; gates reset on every target/mode change | `src/lib/components/safety/resetPlan.ts` (`gatherResetFacts`, `computeResetPlan`, `cautiousResetPlan` — pure, tested) + `ResetDialog.svelte`; containment read `repo_remote_contains` (`engine/pushed.rs`: tip → ancestors walk, honest `unknown` on cap/missing object) | explicit (tested); fixed: one "Reset current branch to here…" entry with no pushed-commit awareness — a reset over pushed work stranded commits locally with no warning. History's context menu now offers Soft / Mixed / Hard directly |

## Operations (op queue → FE)

| Machine | States | Source of truth | Status |
|---|---|---|---|
| Op lifecycle | `queued → running → done(completed\|cancelled\|failed)`; queued-cancel skips execution | backend `src-tauri/src/ops.rs` (`OpOutcome::for_error` — one sentinel comparison site, `CANCELLED_ERR`); FE `src/lib/stores/ops.svelte.ts` (`isCancelledOp` prefers the typed `outcome`) | fixed: FE classified cancellation by matching the error string against `/cancel/i`; the wire now carries `OpProgress.outcome` (typed enum), regex kept as fallback only |
| Op cancel UX | `running → cancelling(flag) → done` | `ActiveOp.cancelling` flag, un-flagged by the done event or a failed `op_cancel` | implicit-ok (tested) |
| Hook/CLI log session | `fresh(op_id) → done → dismissed/replaced` | `OpStore.logs` (newest-op-wins per repo) | implicit-ok |
| Auth request → dialog | `pending(null) → showing(request) → answer/dismiss → next queued` | `AuthStore` (`ops.svelte.ts`); correlation key `op_id`. Backend: `op_cancel` wakes the broker waiter, repo close resolves the repo's pending requests (`auth.rs cancel_for_repo`) | fixed: a dialog whose op died without an answer stayed up forever — `OpStore.onOpFinished` retires it; and the handshake thread used to sit out its full 60 s after its op was cancelled / its repo closed (2026-11 wave #4) |
| Clone progress | `idle → cloning(run-id-keyed progress) → done/failed`; hidden clones resurface on reopen | `src/lib/components/CloneDialog.svelte` (mints a run id per clone; `repo_clone` echoes it in every event; stall hint after 45 s of quiet — no auto-cancel) | fixed: matching was URL-keyed (URLs repeat across windows; run ids do not), and the registry overstated the hidden-clone risk — the single session-mounted instance resurfaces fine; corrected 2026-11 wave #5 |

## Terminals & sessions (backend)

| Machine | States | Source of truth | Status |
|---|---|---|---|
| Local pty session | `spawn → output pipeline → exit waiter → unregister → pty-exit` | `src-tauri/src/pty.rs` (cap via `RegistryInner::reserve_slot` RAII reservation) | fixed: cap check and insert were separated by openpty/spawn — two concurrent `pty_create` could overshoot `MAX_SESSIONS`; now one atomic reserve/commit with abort-on-failure |
| Remote shell session | same lifecycle, reader task owns end-of-life | `src-tauri/src/remote/term.rs` (`RegistryInner::finish_session`) | fixed: device-side channel close emitted `pty-exit` but never unregistered — 8 shell exits wedged `rshell_create` until app restart |
| Cursor-probe handshake | conhost probe → answer → stream | `pty.rs` `strip_cursor_probes` (pure, unit-tested) | explicit |

## Devices (remote projects)

| Machine | States | Source of truth | Status |
|---|---|---|---|
| Device connection | `disconnected → connecting → connected` (+ watchdog decay to disconnected) | Rust: `DeviceStatus` enum + `watch` channel (`remote/transport.rs`); wire: typed enum end to end | fixed: the enum was flattened to `String` at every boundary with a `#[ts(type=…)]` annotation holding the union together |
| Dial race | concurrent `session_for` → first insert wins, loser disconnects | `DeviceRegistry::session_for` | fixed: the second caller used to overwrite the first — an authenticated SSH session leaked and two `device-status` streams ran for one device |
| Host-key TOFU | `Unknown → Trusted → Changed → (re-confirm) → Trusted` | `remote/hostkeys.rs` (`HostKeyStatus`, atomic file, tested) | explicit |
| Device prompts | `pending map → emitted event → answered/120s-timeout → resolved`; one FE slot, one shared queue; device disconnect/remove resolves the device's prompts as dismissed | backend `remote/prompts.rs` (`cancel_for_device`); FE `remoteDevices.svelte.ts` (`pendingPrompt` union; `hostkeyPending`/`authPending` are derived views) | fixed: two FE queues could show a host-key and an auth prompt stacked as two modals, and a disconnect left handshake threads sitting out the 120 s (2026-11 wave #4/#9) |
| Remote repo poller | `sleep(5s) → fingerprint compare → generation bump + full resync` | `remote/polling.rs` | implicit-ok (first-tick `head_moved=true` is benign; pause is global by design) |
| FE device status mirror | optimistic write → authoritative `device-status` events always win | `remoteDevices.svelte.ts` (`connect()` completes its optimistic transition only if the status still shows it) | fixed: the connect resolve used to overwrite an authoritative event that arrived mid-await (2026-11 wave #9) |

## Actions (custom command runs)

| Machine | States | Source of truth | Status |
|---|---|---|---|
| Local action run | `register → readers → waiter → set_done → done event`; cancel kills | `src-tauri/src/actions.rs` (`ActionRegistry`) | fixed: reader/waiter thread-spawn failure left a `done=false` entry forever; `abort()` now tears the run down on any post-register failure |
| Remote action run | `insert flag → exec_stream(≤60min) → done event → remove` | `src-tauri/src/remote/actions.rs` | fixed: insert-before-spawn leaked the entry on spawn failure. Run outcome is now typed on the wire (`ActionOutput.outcome`: `completed \| cancelled \| failed`; cancel wins over the transport result) — a cancelled run no longer renders as "failed" (2026-11 wave #6) |

## Repo state watching

| Machine | States | Source of truth | Status |
|---|---|---|---|
| Watcher debounce | `idle → collecting(≤200ms) → emit(batch, generation++)` | `src-tauri/src/watcher.rs` | implicit-ok (generation protocol documented in contracts.md) |
| Watcher liveness | `running → (3 restarts w/ backoff) → dead` | `RepoWatcher.is_dead()`; `RepoManager::open` replaces a dead watcher | fixed: a dead watcher stayed in its slot forever — reopening the repo did not revive it |
| Post-mutation announcement | `op finishes → generation bump → synthetic repo-changed` (ref-affecting kinds only) | `src-tauri/src/ipc/mod.rs` (`kind_moves_refs`, `mutation_announcer`) + `RepoHandle::change_sink` (`repo/mod.rs`) | fixed: freshness depended on the FS watcher noticing the ref/index write — a dead or degraded watcher left history, refs and the open diff stale until an unrelated event or a relaunch |
| Host event bridge ids | daemon `repo_id → frontend repo_id` alias map, consulted at emit time | `src-tauri/src/host_commands.rs` (`repo_aliases`, `emit_for_repo_ids`) | fixed: after a daemon restart the daemon minted new repo ids, so its change events no longer matched the frontend's Host tabs |
| History stream staleness gate | per stream: `unsynced → synced(gate = first page's generation)`; pages below the gate drop | `src/lib/stores/history.svelte.ts` (`#genSynced`) | fixed: one global high-water gate dropped every page after the backend counter restarted lower (Host daemon restart, Local-Host proxy fallback) — the history never updated again until relaunch |
| Git in-progress detection | `clean ⇄ merge / rebase / cherry-pick / revert` (+ independent `bisecting`) | `src-tauri/src/engine/in_progress.rs` — one precedence function (`rebase > cherry-pick > revert > merge`) shared by the local engine, the merge conflict-source label, and the remote state probe; `RepoStatus.bisecting` surfaced (StatusPanel badge) | fixed: the precedence rule was duplicated by hand in `libgit2.rs` and `merge.rs`, and the remote probe had drifted (checked MERGE_HEAD first, mislabeling a remote rebase's conflicts as "merge"); an active bisect was invisible entirely (2026-11 wave #3) |

## Rebase / bisect / merge state

| Machine | States | Source of truth | Status |
|---|---|---|---|
| Custom rebase | `running ⇄ paused_for_edit / paused_for_conflict / paused_for_exec → done/aborted`; persisted before every step | `src-tauri/src/engine/rebase.rs` (`RebaseFileState` at `<gitdir>/mygitui/rebase.json`); FE monitor `src/lib/components/rebase/rebaseStore.svelte.ts` | explicit (backend) / fixed (FE): the monitor's `paused` getter now requires `active` |
| Bisect | `inactive → probing(remaining>0) → complete(remaining===0) → reset`; surfaced in `RepoStatus.bisecting` so the UI never shows "clean" mid-search | `engine/bisect.rs` (`BisectFileState`, archive on reset); FE `BisectBanner` + StatusPanel badge | explicit (backend) / fixed (surfacing) |
| Merge / sequencer | MERGE_HEAD etc. consumed by the finishing commit | `engine/merge.rs` | implicit-ok (tested via merge_tests) |

## Forge (GitHub via gh CLI) & AI

| Machine | States | Source of truth | Status |
|---|---|---|---|
| gh invocation | `spawn → drain → exit \| timeout-kill` (stateless per command) | `src-tauri/src/forge.rs` (`ProcOutcome`, per-class timeouts, tested) | implicit-ok (no run registry — cancellation impossible by design) |
| PR/action tab data | per-key `AsyncData<T>`: `idle → loading(previous) → ready \| error` | `src/lib/stores/forge.svelte.ts` (one `AsyncMap` per target group; `busy`/`runBusy`/`dispatchBusy` action flags stay booleans — implicit-ok) | fixed: was 14 parallel data/loading/error maps + 8 seq-counter maps; `loading && error` was reachable and PR/check fetches had NO error state (silent stale/empty lists). PRs/checks now surface errors, a failed refresh keeps the previous list visible, and a new load clears the error the moment it starts (2026-11 wave #2) |
| Run polling | `loading → live-polling(3.5s, visibility-gated, silent fetches) → finished(one final fetch)` | `WorkflowRunView.svelte` (polls only a seen run; the finished-edge resets per view) | fixed: the `wasActive` edge detector misfired a final fetch on mount of a finished run and across view switches (2026-11 wave #14); poll/final fetches are silent + stale-while-revalidate (`detailFor`/`logsFor` return the previous payload in flight), so a tick refreshes the jobs/log panes in place instead of flashing their loading states |
| AI connection | `unknown → checking → ok/down/unauthenticated` (coalesced probes + jittered backoff) | `src/lib/ai/connection.ts` | explicit (tested) |
| AI commit/PR generation | `idle → generating(busy-guard) → result \| error`; dialog prefill round-trips the typed UI bus **with a 45 s deadline** | `src/lib/ai/ai.svelte.ts`, `CreatePrDialog.svelte` | fixed: with no bridge listening the button stuck on "Waiting…" forever — the deadline turns the wedge into a recoverable error (2026-11 wave) |
| AI job (M13) | `queued → gathering → prompting → generating(streaming) → parsing → done \| cancelled \| error` (terminal states move to a capped persisted history ring; cancel = abort → provider rejects → runner reports `cancelled`, distinguished from the 120s deadline) | `src/lib/ai/jobs.svelte.ts` (`AiJobStore.begin` ticket = the only mutation surface; `ai.svelte.ts run()` drives it) | explicit (tested); status bar, feature buttons and the Activity tab all read this one store |
| Assistant chat turn (M13) | `idle → gathering(context chips, best-effort) → prompting → generating(streaming) → done \| cancelled \| error(+partial text kept)`; per-ROOT thread, own busy slot per root (never blocks feature runs), master-switch + opt-in gated; every failure path (context gather included) reaches exactly one terminal transition, and the 120s deadline reports an honest timeout error — never `cancelled` (a user cancel is distinguished via the job store's cancel-requested flag, runFeature's rule) | `src/lib/ai/chat.svelte.ts` (`ChatStore.send`); threads persist under `mygitui.ai.chat` | explicit (tested); advisory by contract — the assistant never mutates |
| Floating assistant + status pill (ADR 0012) | `icon ⇄ pill ⇄ open`: closed+idle → icon (dot when a terminal chat run is unseen past its 30s pill hold); closed+busy/unseen → pill (approval > unread error > running current > running background > unread done); open →(outside press / Escape / ✕ / toggle)→ icon-or-pill by the same selection; open marks the bound repo's terminal runs seen. Per-repo panel instances persist mounted-but-inert, so collapse never loses a turn | `FloatingAssistant.svelte` + `assistantPill.ts` (pure selection) + `floatingAssistantStore.svelte.ts` (seen/deadline store) | explicit (tested) |
| opencode serve | `empty → starting(≤30s) ⇄ running → stopped` (single slot) | `src-tauri/src/opencode.rs` registry | implicit-ok |

## Persistence (localStorage)

| Machine | States | Source of truth | Status |
|---|---|---|---|
| Per-key parse/store | `unparsed → enveloped {v, data} → migrated → validated (malformed dropped) → debounced last-wins write` | `src/lib/state/persist.ts` (`loadVersioned` + migration registry); `railPins` adopted as the canonical example (legacy lists load as v1 and re-save enveloped) | fixed: no schema versioning existed and the one migration (autofetch's legacy-key heuristic) was a guess — the next shape change migrates instead (2026-11 wave #7) |
| AI activity history + assistant threads (M13) | enveloped `mygitui.ai.activity` (job records, cap 200; response text capped 20k on every terminal path — cancelled/failed streamed partials included) + `mygitui.ai.chat` (threads keyed by repo root, 60 messages, 20k chars/message, 20 roots each-capped); parse-and-drop validators, text caps on write AND parse so a runaway model cannot wedge storage | `src/lib/ai/jobs.svelte.ts`, `src/lib/ai/chat.svelte.ts` | explicit (tested) |
| HTML render preference | per path `source ⇄ preview` (rendered wins, LRU 500 paths) with a persisted default for HTML files; applied by the file viewer and the diff viewer alike | `src/lib/preview/renderedPref.svelte.ts` (`mygitui.preview.rendered`, `mygitui.preview.html-default`); rendering in `HtmlPreview.svelte` / `HtmlDiffCompare.svelte` (sandboxed iframe, no scripts) | explicit (tested) |

## Multi-machine (spec: docs/spec/multi-machine/)

| Machine | States | Source of truth | Status |
|---|---|---|---|
| Session (Host-owned) | `live ⇄ detached → closed`; daemon restart ⇒ Tier-2 dead, Tier-1 rehydrates on next open | `src-tauri/src/host/sessions.rs` (SessionManager; spec 03.2, ADR 0002/0005) | implemented |
| Event-log resume | `attached(seq) → detached(lastSeq) → replay(seq>lastSeq) → live`; pruned cursor ⇒ `resume_gap` → snapshot | `sessions.rs` resume + daemon RESUME frame (authenticated); spec 03.4 | implemented |
| Pairing | `unpaired → code-issued(300s, 5-try lockout) → pinned ⇄ revoked` | `src-tauri/src/host/pairing.rs`, daemon `handle_hello`; spec 07.3, ADR 0003 | implemented |
| Transport selection | `TCP → SSH → Relay` try-order, mid-Session switch via Resume on drop | `src-tauri/src/host/client.rs` `connect_host` + `host_commands.rs` eviction/reconnect-resume; spec 02.4, 01.4 | implemented |
| Editor buffer lock | `free → held(driver) → free` on detach/save-conflict; non-holders read-only live view | `sessions.rs` `acquire_lock`/`write_buffer` (SHA-256 guard); spec 03.7, ADR 0005 | implemented |
| Tool approval (multi-Client) | `raised → answered(first Driver wins, attributed) \| session-closed` | `sessions.rs` `ApprovalStatus`/`respond_approval` (Driver-only); spec 03.6, 07.5 | implemented |

---

## Follow-up backlog

All 14 items from the 2026-11 audit are resolved — each table above names
the wave that fixed it (#1 DialogState, #2 forge triples, #3 in-progress
unification + bisect surfacing, #4 prompt↔lifecycle coupling, #5 clone
run id, #6 actions outcome, #7 storage envelope, #8 conflict-editor busy
union, #9 device mirror + prompt slot, #10 overlay stack, #11 sha-owned
multi-select, #12 remap ownership, #13 popout restore, #14 polling
derivation). The backlog section is kept as a pointer: new machines enter
via the archetypes above, and implicit-ok machines get revisited when
they stop being isolated.

Still `implicit-ok` on purpose (correct, tested, isolated — do not
migrate for uniformity): autofetch's tombstone tokens, `auth.rs`'s
attempts counter, the forge/action busy booleans, App's
`deviceDetailId` view-mode nullable, the palette/switcher open flags,
WorktreePanel/BranchPanel single-fetch loading triples.
