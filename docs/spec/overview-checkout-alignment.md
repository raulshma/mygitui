# Overview — Multi-Checkout Operations: Checkout Alignment (single complete release)

Status: decided in grilling Round 1 (final round; no phased subset). Vocabulary: `GLOSSARY.md`
(**Repository**, **Checkout**, **Source Checkout**, **Target Checkout**, **Checkout alignment**,
**Alignment run**, **Safety bundle**, **Host**, **Local Host**, **Device**, **Library**).
Decision record: `docs/adr/0013-checkout-alignment-client-orchestrated.md` (amends ADR 0009 as
noted in §11). This spec is the build contract: everything below ships in one release.

## 1. Problem and shape

Today Overview batch acts on one representative **Checkout** per **Repository**; sibling
Checkouts on other **Hosts**/**Devices** are badges with no probed branch/HEAD/dirty state, batch
has no confirmation, and no persisted audit. **Checkout alignment** closes that gap: for each
selected Repository the user chooses that Repository's **Source Checkout**, and the Client makes
the selected **Target Checkout**s match it in the facets chosen for the run.

The feature is one engine — **plan → safety phase → execution → verify → audit** — with operation
modes (§9) sharing the same probe, wizard, bundle, progress, and audit machinery. Alignment is
the primary mode; the other modes are in the same release, not follow-ups.

Orchestration is Client-side only (ADR 0002/0009): each command routes to the owning
**Host daemon** (`protocol_request`, sessionless where the daemon offers it) or over SSH for a
**Device**. There is no daemon-to-daemon protocol and no synced Repository registry.

## 2. Selection model and Source Checkout picking

- Alignment requires an **explicit selection**. The existing batch default "0 selected = all
  visible rows" does **not** apply to any multi-Checkout operation.
- Collapsed rows keep today's badges (`this machine`, `minipc`, `SSH Device`, `+N more`).
  Expanding a row shows one **sibling sub-row per Checkout**: Host/Device label, path, online /
  connected state, last-seen time when offline, and — once probed — branch, HEAD short oid,
  dirty counts (staged / unstaged / untracked / conflicts), ahead/behind vs its upstream, and
  relation to the chosen Source Checkout (§4). Each sub-row has its own checkbox.
- Entry points:
  1. Row-level: expand a Repository, pick a sibling, **Align siblings to this Checkout**.
  2. Batch bar: **Align selected…** — opens the wizard with every selected Repository. Each
     Repository gets its **own Source Checkout picker** (default: the Repository's current
     representative Checkout), because different Repositories are freshest on different
     machines. A convenience **"Use the same Host/Device as source for all where available"**
     action fills the pickers but remains per-Repository editable; Repositories lacking a
     Checkout on that Host/Device show a blocked picker state, never a silent substitution.
  3. `0 selected` + Align → the wizard opens with an empty-state instruction to select rows
     (no implicit all-rows run).
- "Root repo" in user language is the **Source Checkout**, not a filesystem root: pickers label
  it `Align to · <Host/Device label> · <path> · <branch> @ <oid>` after probing.

## 3. Wizard flow (checks → configure → confirm → confirm again)

Clicking the action never mutates anything. It opens a modal wizard:

1. **Checks.** Read-only probe runs with live progress (§4). The step ends in a banner:
   `N targets ready · M blocked · K warnings`. Blocked items stay listed with their reason and
   a remediation hint (e.g. "Connect Device", "Host offline — last seen 2d ago"); the user may
   exclude them or continue without them. Nothing proceeds on stale cache: an unreachable
   target cannot be mutated anyway, so it is blocked, not guessed at.
2. **Configure.** The plan table (§5) plus run-wide facet/strategy controls (§6–§8). Defaults
   are pre-selected (§10) but every control is user-changeable, globally and per item.
3. **Confirm #1 — Review.** Footer button **Review run…** opens a summary modal: counts by
   outcome (ff / branch-switch / reset / merge / rebase / stash-only / skipped / blocked),
   every destructive item named, Safety bundle destination, transports that will fire
   (push-source, bundle relay), and unbundled destructive items if the user unticked bundles.
4. **Confirm #2 — Start.** The modal repeats the destructive summary and requires an
   explicit acknowledgement checkbox — wording names what will actually happen in this run
   (e.g. "I understand 3 targets will be reset to the source HEAD and their target-only commits
   will exist only in their Safety bundles and preservation branches") — then
   **Start alignment run**. Both confirmations are recorded in the audit with timestamps.
   There is no keyboard shortcut or settings toggle that skips either confirmation.
5. **Execution.** Live progress (§10); the wizard closes into the run panel / Overview.
6. **Report.** Per-target outcome, verify result (§6), links to bundles, stashes, preservation
   branches, and the persisted audit record (§10) with JSON/Markdown export.

## 4. Probe (preflight checks)

For every Source and Target Checkout, read-only, before any confirmation:

- Identity: canonical grouping key matches the Repository (a mismatched Checkout is blocked —
  alignment must never mutate a different Repository that happens to share a folder name).
- Reachability: Host online (paired daemon) / Device connected (SSH) / Local Host daemon.
  Probe lane per kind: Local & paired Hosts use sessionless daemon ops where available
  (`repo_summary` already exists daemon-side); Devices probe over the existing SSH session and
  only while connected (wizard offers **Connect**; Overview never auto-connects a Device).
  Offline/disconnected = blocked item with last-seen time.
- State: branch (or detached oid), HEAD oid, ahead/behind vs upstream, dirty counts
  (staged / unstaged / untracked / conflicted, via the existing `countsFromEntries` rules),
  in-progress operation (merging / rebasing / sequencer / bisecting ⇒ blocked until resolved),
  bare repository ⇒ blocked, `index.lock` present ⇒ warning + blocked mutation.
- Relation of target HEAD to source HEAD (both directions): `aligned`, `ff` (source ahead,
  same branch), `branch-switch` (clean, different branch), `target-ahead`, `diverged`,
  `target-only-commits`, `detached`, `source-oid-unreachable` (decided after the post-bundle
  fetch, §7 — the plan marks it `unreachable (pending fetch)` when the source oid is not an
  ancestor-descendant known locally).
- Submodules: initialized state, dirty submodules, HEADs vs superproject-recorded.
- Linked worktrees: listed; a target whose branch is checked out in a linked worktree, or with
  a dirty linked worktree, is blocked for branch-switch/reset items with the worktree named
  (user can include each linked worktree as its own target item in a later run step — the plan
  names them, it does not silently include them).
- Source Checkout state: same probe; source dirty / source ahead of its upstream / source
  detached are **warnings with facet consequences** (§6), never silent exclusions.
- Capability badges per item: `Host daemon` (full: streaming bundle relay, cancellable where
  the lane supports it), `Local Host`, `Device (SSH)` (step-level progress only, bundle bytes
  streamed to the Client, no in-flight cancellation — stated in the plan, not discovered
  mid-run), `Host offline (blocked)`, `Device disconnected (blocked)`.
- Disk/host pressure: where Host resources are known, warn (don't block) when free disk is low
  relative to a bundle estimate; the secure-location writability check (§8) is a hard preflight.

An optional **Fetch before planning** checkbox (default on) refreshes remote-tracking refs
during the probe so ahead/behind and reachability are current. Fetching is non-mutating to the
worktree; Safety bundles are still taken from the pre-run state before any *mutating* step (§8).

## 5. Plan table

One row per (Repository, Target Checkout): source label, target label, before-state
(branch @ oid, dirty, ahead/behind), relation (§4), chosen strategy (§6), dirty resolution
(§7), facets applied (§6), bundle destination + included/excluded, capability badge, and
per-item override controls. A run-level **"apply to all remaining items"** sets a control for
every row not individually overridden. Post-fetch reclassification (§7) can move a row to
`blocked — strategy no longer valid` and pauses that row for a fresh confirm; it never
silently widens a mutation.

## 6. State facets (user-selectable, per run and per item)

All facets default as marked; every facet is a checkbox in Configure. Unselected facets are
left exactly as they are on the target.

| Facet | Default | Semantics |
|---|---|---|
| Checked-out branch | on | Target checks out the source's branch name. Missing local branch is created at the source oid with upstream set to the source branch's upstream. `Detach at source oid instead of branch` is a per-item alternative. |
| HEAD commit | on | Target HEAD becomes the exact source oid, via the chosen strategy (§7 divergence). |
| Push source first | off | If the source is ahead of its upstream (or has no upstream — then the item requires a remote choice), push the source branch (plain push; force-with-lease only via its own per-item opt-in) before targets fetch. Never silent. |
| Source commit transport | on (strategy picker) | When the source oid is unreachable from a target after fetch: `Push source` (above), `Bundle relay` (§7), or `Skip target`. Picker per run/per item. |
| Commit dirty source | off | Offers to commit the source's dirty work first (message prefilled `mygitui: source wip for alignment <run-id>`, editable; staged/unstaged/untracked selection mirrors the existing stash-push form defaults). The resulting commit is then ordinary HEAD state. Off ⇒ source worktree is untouched and excluded, with a plan warning naming the dirty counts. |
| Transfer source stashes | off | Source stash entries (selectable individually) are transferred as stash commits via bundle (`refs/mygitui-align/stash/<run-id>/<n>`) and stored on the target with `git stash store`, named `mygitui-align <run-id> source-stash-<n>`. Never applied automatically. This + commit-dirty-source are the only facets that move uncommitted-derived state, and only on explicit opt-in (ADR 0013). |
| Submodules | on | `init` + `update` the target's submodules to the recorded pointers after HEAD moves; `checkout source submodule HEADs` (diverging from recorded pointers) is a separate opt-in. Dirty submodules follow the target's dirty resolution (§7). |
| Tags | fetch on; align off | Fetch tags (default). `Align tags`: push source tags missing on the target's remote path, and — only under its own destructive opt-in — delete target tags absent on the source. |
| Other local branches | off | Create target-local branches that exist on the source (at source oids), fast-forward those that exist on both. Deleting target-only local branches is a separate destructive opt-in, bundle-gated like reset. |
| Remotes config | off | Add source remotes missing on the target (name + URL). Overwriting an existing remote URL is a separate opt-in that warns when the name maps to a different URL. |
| Ignored / env files | off | Relay the source's ignored env files to the target under the existing clone caps (200 files / 1 MiB, daemon- and Client-enforced): `.env*`, `.envrc`, `.dev.vars*`. Preview lists filenames (never contents). Never-overwrite is default; overwrite is its own opt-in. Full ignored-tree copy is not offered (secrets/size). |
| Target stashes | on (leave) | Default leaves the target's stash stack untouched. `Snapshot target stashes into Safety bundle` (§8) is opt-in. Stash transfer *from* the source is the facet above. |

Excluded always (no facet): Session state (buffers, terminals, jobs, chats), editor locks,
and any live worktree movement between machines. See §11.

## 7. Strategies: divergence, dirty targets, unreachable source

### Divergence (per target; default per relation)

- `aligned` → no mutation (still reported; bundle skipped unless forced on — §8).
- `ff` → fast-forward only. Failure ⇒ item failed, others continue.
- `branch-switch` (clean) → checkout source branch (created per §6 if missing).
- `target-ahead` / `diverged` / `target-only-commits` → user picks per item:
  - **Skip** (default).
  - **Merge** source into the target's branch (merge commit; conflict ⇒ item
    `needs-attention`, worktree left mid-merge for the user, never auto-aborted).
  - **Rebase** target-only commits onto the source oid (conflict ⇒ `needs-attention`, rebase
    left in progress, never auto-aborted).
  - **Reset --hard** to the source oid. Bundle-gated (§8) and preservation-gated: a
    `mygitui-preserve/<run-id>/<target-label>` branch at the pre-reset HEAD is created first
    (default on, untickable only with the destructive acknowledgement naming it).
  - **Reset --soft (keep worktree)** → move HEAD to source oid, keep the target-only diff as
    staged/uncommitted changes for review. Preservation branch still created by default.
  - **Merge/rebase dry-run** checkbox previews conflicts in the plan phase (via `merge-tree`
    where available) and annotates the row; it never mutates.

### Dirty targets (per target; wizard forces a choice when any target is dirty)

Preselect **Stash tracked + untracked, reapply after**. Options, combinable via the same
controls the single-repo Stash panel already exposes:

- **Abort item** — dirty target is skipped (counts as blocked-with-reason in the report).
- **Stash, reapply after** — `stash push` with message `mygitui-align <run-id> <repo> @<host>`
  (searchable later), include-untracked checkbox (default on, matching today's TS wrapper
  default), include-ignored checkbox (default off; plan warns on size when on). Reapply is a
  real `stash pop` attempt immediately after that target aligns: clean ⇒ pop drops the stash;
  conflict ⇒ stash is **kept**, conflict markers left in place, item reported
  `needs-attention` with one-click actions in the report: *Open diff*, *Keep conflicts*,
  *Restore worktree from stash* (discard conflicts, stash kept), *Drop stash* (its own
  confirm). A failed reapply never drops the stash and never auto-resolves.
- **Stash only (don't reapply)** — same stash controls; the report lists the stash ref per
  target with Open-in-Repository actions.
- **Commit-and-preserve** (the "better option") — commit the dirty worktree (tracked +
  optionally untracked, message editable, prefilled `mygitui: pre-alignment wip <run-id>`)
  onto the preservation branch, align, then leave the WIP commit reachable for cherry-pick;
  optionally cherry-pick it back after alignment (conflict ⇒ same `needs-attention` handling,
  commit still on the preservation branch).
- **Quarantine conflicting untracked** — when untracked files would be overwritten by the
  source state, move just those files to `<target>/.mygitui-align-conflicts/<run-id>/`
  (listed in the audit) instead of stashing everything; tracked-dirty still needs one of the
  modes above.
- **Archive dirty worktree first** (add-on checkbox for any stash mode) — zip the dirty paths
  to the secure location beside the Safety bundle before stashing.
- Source-dirty is never resolved by target modes: it is governed by the §6 source facets.

### Unreachable source oid (after fetch)

Resolution order is the user's picker (§6): **Push source first** (requires source upstream or
an explicit remote+branch choice in the plan), **Bundle relay** — Client creates
`git bundle create <tmp> <source-oid>` on the source lane (all refs when `bundle --all` is
selected for transfer), streams it through the Client (Host file relay / SSH stream / local
path), target fetches it into `refs/mygitui-align/<run-id>` and the strategy then operates on
that oid; the transfer bundle is kept in the run's artifact folder and hashed in the audit —
or **Skip**. If the chosen resolution fails, the item is blocked with the failing step named.

## 8. Safety bundles and secure location

- A **Safety bundle** (`git bundle create --all`, plus `refs/stash/*` when the stash-snapshot
  facet is on, plus HEAD) is taken for every target that will be mutated, in a dedicated
  **safety phase that completes before any mutation of that target** (bundle → stash/preserve
  → mutate → reapply → verify). Bundles are taken from the probed pre-run state. If a bundle
  fails or fails verification (`git bundle verify` on the creating lane), that target is
  excluded before mutation; other targets proceed.
- Default **on** for any mutating target; the user may untick per run or per item, in which
  case Confirm #2 lists those items as unbundled destructive operations by name. Already-aligned
  no-op targets get no bundle unless forced.
- Destination: the **secure location** is a user-chosen Client folder (setting, preflight-checked
  for existence/writability; picker in the wizard). Per-run layout:
  `<secure>/mygitui-align/<run-id>/<repository>@<target-label>.bundle` + `<same>.manifest.json`
  (repository, target host/path, branch, oid, dirty counts, stash list, created-at, run-id,
  bundle SHA-256). Final artifacts live on the Client uniformly across Local Host / paired Host /
  Device lanes (remote bundles are streamed back through the Client; a per-target on-Host
  destination is an advanced per-run option for Host targets, labelled as living on that Host).
- UI copy always says **refs bundle**, never "backup": it does not contain the working tree,
  untracked, or ignored files. Dirty safety is the stash/archive facets (§7).
- Retention: bundles are never auto-deleted. The audit links to them; Run history offers
  reveal/open and a confirmed delete. An optional retention-days setting only *offers*
  cleanup of expired bundles after a run; it never deletes silently.

## 9. Other operation modes (same release, same engine)

All modes reuse probe → configure → double-confirm → safety phase → live progress → verify →
audit. Each is selectable in the batch bar's **Multi-Checkout operations** menu alongside
Alignment. Existing batch verbs keep working per selected sibling sub-row (a selected row with
no expanded siblings acts on the representative, as today).

1. **Align to remote** — every selected Checkout (not just representatives) ff-pulls its
   upstream; diverged items use the §7 strategy picker. (Today's Sync, per-Checkout.)
2. **Fleet health check** — probe-only mode: full §4 report for all siblings, exportable,
   no mutations, single confirmation suffices (recorded in its audit).
3. **Publish then converge** — push every selected Checkout that is ahead (push options
   per item; force-with-lease only by explicit opt-in), fetch all, then align all to their
   remotes or to per-Repository Source Checkouts (§2 pickers).
4. **Clone missing siblings** — for selected Repositories, clone to the Hosts/Devices lacking
   a Checkout (destination picker per missing target, adopt-if-same-key, env-relay facet with
   existing caps), optionally followed in the same run by alignment of the new Checkout.
5. **Fleet branch operations** — switch every selected Checkout of a Repository to a chosen
   branch, or create that branch at a chosen oid (source oid offered), under the §7 dirty and
   bundle rules.
6. **Fleet stash operations** — list stashes across all selected Checkouts; stash-now (all
   dirty modes from §7), apply/pop selected entries, drop (own confirm, stash-snapshot bundle
   first).
7. **Fleet bundle / backup** — Safety-bundle-only run for selected Checkouts (all siblings or
   representatives), with verification and manifests, no mutations.
8. **Tag propagation** — the §6 tag facets as a standalone mode (fetch/push/delete-tags with
   the same destructive confirmations).
9. **Maintenance per sibling** — existing batch maintenance (GC, prune worktrees, pack-refs,
   commit-graph, fsck, unreachable-object prune) applies to selected sibling sub-rows, not
   only representatives, under the existing per-repo result reporting.

Custom commands remain representative-scoped as today; multi-Checkout modes do not run custom
shell across machines (recorded as an explicit non-goal, §11).

## 10. Execution, progress, audit, settings

- **Execution order per target:** safety bundle → fetch/transport resolution (§7) → source
  pre-steps once per Repository (push-source / commit-source) → stash-or-preserve → branch/HEAD
  mutation (strategy) → submodule/tag/branch/remote/env facets → stash reapply (if chosen) →
  **verify**: re-probe and assert every *selected* facet matches the source (branch, oid,
  submodule HEADs, tags present); mismatch ⇒ item `verify-failed` with the differing facet
  named. Post-fetch reclassification that worsens an item pauses only that item (§5).
- **Concurrency:** bounded pool across targets (default 3, setting 1–5, `sequential` toggle);
  steps within one target and the once-per-Repository source pre-steps are strictly serial.
  **Stop-on-first-failure** checkbox (default off: failures are isolated per target).
- **Pause/cancel:** pause takes effect between targets; cancel checkpoints between steps.
  In-flight network/exec ops are not individually cancellable on lanes that don't support it
  (Device lane always; Host lane where the daemon op lacks run-id cancellation) — the plan
  badges and the run panel say so. Paused/cancelled runs still write their audit record and
  offer **Resume remaining items** (re-probes first; strategies reconfirmed if state changed).
- **Rollback:** a failed mutation step attempts in-item restore to the recorded pre-run HEAD
  using the preservation branch/stash when safe (clean required; target still at the
  attempted state), and reports the outcome — never automatic across targets. The finished
  report offers per-item **Roll back this target** (reset to before-oid + restore stash),
  gated on its own confirm. Rollback is impossible after a stash was popped-and-dropped
  cleanly; the button then explains why and points at the Safety bundle.
- **Live progress:** run panel + per-sub-row live status (today only `running` renders):
  current step name per target, overall settled/total + % bar, ok/skipped/failed/
  needs-attention/blocked counts, per-step durations, expandable command output (bounded,
  as custom commands today), Pause/Cancel. Completion writes one summary toast, as today.
- **Audit (persisted):** Client-side, survives dismiss/restart (today's `activeRun` is
  in-memory and OpStore is a 25-deep per-repo ring — neither is the audit). One JSON record per
  run under the Client app-data dir (`checkout-alignment-runs/<run-id>.json`; history list is
  derived by scanning that folder — no new database). Contents: schema version, run-id,
  mode, start/end, both confirmation timestamps, every facet/strategy/dirty choice (run-level
  and per-item overrides), frozen source snapshot per Repository (host label/id, path, branch,
  oid, dirty counts), per-target before/after snapshots, ordered step log
  `{phase, action, startedAt, endedAt, outcome, detail, outputTail}`, artifacts (bundle paths,
  manifests, SHA-256s, transfer bundles, conflict-quarantine paths, worktree archives),
  stashes created/applied/kept/dropped, preservation branches, verify results, pause/cancel/
  rollback events, errors. Run history lives in Overview with **Export JSON** and
  **Export Markdown report**; records are kept until the user deletes them (no silent cap —
  a storage-size warning appears in history past a configurable threshold). Dirty filenames and
  stash messages are recorded; env/ignored file *contents* never are. Optional per-run
  checkbox **Leave a copy of the report on each target** writes `<run-id>.md` into the
  target's `.git/mygitui-align/` (default off).
- **Settings:** `alignment.secureBundleDir` (unset ⇒ wizard picker required before Confirm #1),
  `alignment.concurrency` (3), `alignment.sequential` (off), `alignment.stopOnFailure` (off),
  `alignment.bundleByDefault` (on), `alignment.leaveReportOnTarget` (off),
  `alignment.auditRetentionDays` (0 = keep; only offers bundle cleanup prompts),
  `alignment.auditWarnBytes`. All Client-side.

## 11. Non-goals and ADR 0009 boundary

No daemon-to-daemon protocol, no synced Repository registry, no moving Sessions (buffers,
terminals, jobs, chats) or live worktrees between machines, no auto-connecting Devices from
Overview enumeration, no custom-shell multi-Checkout runs, no full ignored-tree copying.
ADR 0009's "uncommitted work never moves between Hosts" is amended exactly as ADR 0013 states:
uncommitted-*derived* state (a commit the user explicitly makes on the source, stash commits)
may be relayed by the Client under opt-in facets; live worktree movement remains impossible.

## 12. Acceptance criteria (test matrix)

- Engine: phase ordering (bundle verifies before mutation; mutation blocked on bundle failure);
  post-fetch reclassification pauses rather than widens; per-Repository different Source
  Checkouts in one run; 0-selected Align is a no-op with guidance; stop-on-failure and
  sequential modes.
- Strategies: ff, branch-switch (create-missing), merge/rebase conflict leaves state +
  `needs-attention`, reset-hard gated on bundle+preservation branch, reset-soft keeps diff,
  dry-run conflict annotation.
- Dirty: stash tracked/+untracked/+ignored combos, reapply clean pops, reapply conflict keeps
  stash + report actions work, stash-only skips reapply, commit-and-preserve + cherry-pick
  conflict, untracked quarantine paths audited, worktree archive hashed in audit.
- Transport: source ahead ⇒ push-source path; source oid on no remote ⇒ bundle relay reaches
  target and hashes match; skip path; Device source/dest lanes stream and report step-level.
- Facets: submodules (recorded + source HEADs), tags fetch/push/delete-gating, other-branches
  create/ff/delete-gating, remotes add/overwrite-gating, env relay caps + never-overwrite +
  filename-only audit, source stash transfer lands unapplied.
- Safety/audit: secure-location preflight blocks Confirm #1; per-run folder + manifest +
  SHA-256 verified; unticking bundles requires named acknowledgement; run record survives
  restart, exports JSON/Markdown, history delete works; double-confirm timestamps present;
  health-check mode single-confirm recorded.
- Lanes: offline Host and disconnected Device blocked with reasons; grouping-disabled mode
  still plans by canonical key with a warning; linked-worktree and in-progress-operation
  targets blocked as specified; identity-mismatch Checkout blocked.
- UI/e2e: sibling sub-rows selectable with probed state; wizard step gating (no Start before
  both confirms); live per-step progress, pause/resume, cancel-between-steps; report actions
  (open bundle folder, open stash, rollback) end-to-end on a two-Checkout fixture.
