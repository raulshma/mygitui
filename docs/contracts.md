# IPC Contract Registry

Source of truth for Tauri command names, payloads, channels, and events.
Lane agents extend additively; breaking changes go through the orchestrator.
Types: Rust `src-tauri/src/engine/types.rs` is the single source; TS shapes
are GENERATED from it (see "Type single-sourcing" below).

## Commands (M1)

| Command | Args | Returns | Notes |
|---|---|---|---|
| `repo_open` | `path: string` | `RepoInfo` | opens repo, starts watcher, new tab |
| `repo_close` | `repo_id: string` | `void` | stops watcher, drops caches |
| `repo_status` | `repo_id: string, paths?: string[], include_ignored?: boolean` | `RepoStatus` (gained additive `bisecting: bool` — a `BISECT_LOG` search no longer reads as "clean"; both engines share one precedence function, `engine/in_progress.rs`). `paths` (repo-relative, from a watcher batch's `paths`) gates an incremental refresh: only those pathspecs are rescanned and merged into a cached full snapshot keyed by the repo generation. Absent/empty `paths` is a full request served from that cache with no scan when the watcher dirty tracker is `Clean` and the snapshot is at the current generation (task 2.1 — tab activation of an untouched repo); a `Paths`/`Full` dirty tracker, any generation move (stale/absent cache), git-dir paths (`.git/…` — index churn can restage everything), or >200 touched paths otherwise fall back to a full rescan. Same shape and path-sorted entry order either way; remote repos always rescan fully (they bypass the local cache entirely in `ipc/status.rs`). Entries now also carry `Ignored` rows (worktree kind `ignored`, index `unmodified`) for gitignored paths — ignored directories collapse to one entry (`recurse_ignored_dirs` stays off), and `ChangeKind` gained the additive `typechanged` value (file ↔ symlink/gitlink type change; was folded into `modified`). Consumers folding entries into change counts must treat `ignored` as "not a change"; `repo_summary` filters ignored entries out before counting/listing. Additive `include_ignored` (task 1.7): `false` drops ignored-only entries backend-side (local: filtered from the cached snapshot on the way out; remote: `--ignored` omitted from the status exec) — the tab store sends it from the Status panel's persisted show-ignored toggle on every refresh; omitted/`true` includes them | |
| `repo_status_counts` | `repo_id: string, paths: string[]` | `FileCounts[]` (task 1.1) | Lazy per-file `+`/`−` counts, deliberately NOT part of `repo_status` (status stays diff-free). `index_*` = HEAD→index, `worktree_*` = index→workdir (untracked files count as pure additions); a side is `null` for binary files, `0` when the side has no delta. Two pathspec-restricted diffs (`diff_tree_to_index` + `diff_index_to_workdir` with rename detection mirroring status), so cost tracks the requested paths only. Caps: max 500 paths per call (backend rejects above) — the FE batches at 200, debounced, cached per (repo, path, status generation); rename callers pass `old_path` alongside the new path so pairing sees both sides; results return in request order. Remote: composed from the two numstat diffs over the same path list |
| `repo_diff` | `repo_id, old: DiffSide, new: DiffSide, query?: DiffQuery` | `FileDiff[]` | small/medium diffs |
| `repo_diff_stream` | `repo_id, old, new, query?: DiffQuery, consumer_id?: string, channel: Channel<FileDiff[]>` | `void` | pages of ~50 files; carries a per-consumer stream slot (cancels per page) |
| `repo_diff_stream_cancel` | `repo_id, consumer_id?: string` | `boolean` | explicit cancel of one consumer's diff stream slot (omitted consumer → `"default"`); `true` when a slot existed and was cancelled; the stream stops building patches at the next page boundary. FE: `cancelDiffStream(repoId, consumerId?)` in `src/lib/ipc/client.ts`, called fire-and-forget from `RepoView.cancelDiffStream` (`"repo-diff"`) and PopoutDiff cleanup (`"popout-diff"`) |
| `repo_log_stream` | `repo_id, filter: LogFilter, consumer_id?: string, channel: Channel<LogPage>` | `void` | pages of 500; see LogPage. Additive `filter.limit?: number \| null` (`#[serde(default)]`): a hard cap on the whole stream — the page stops at the cap WITHOUT a `next_cursor` (the stream ends there; a resumed page yields nothing), and the engine walks lazily up to the cap instead of materialising the head set's full topological order. `limit: 1` + `refs: [sha]` is a single-commit lookup (parent-commit probes). `null`/`0` = uncapped (default) |
| `repo_blame` | `repo_id, path: string, from?: string` | `BlameLine[]` | |
| `repo_refs` | `repo_id` | `[string, string][]` | ref name → sha |
| `repo_file_history` | `repo_id, path: string, consumer_id?: string, channel: Channel<LogPage>` | `void` | follow renames |
| `repo_commit_message` | `repo_id, sha: string` | `string \| null` | full commit message on demand (log pages carry only `summary`); `null` when `sha` does not resolve to a commit; trailing newline trimmed |
| `repo_remote_contains` | `repo_id, shas: string[]` | `RemoteContains[]` | per sha, the remotes whose remote-tracking refs reach it (`git branch -r --contains` semantics, `engine/pushed.rs`); ≤64 shas per call, results in request order; `unknown: true` marks an incomplete check (ancestry walk cap hit, missing object, failed lane command) so consumers take the cautious "assume pushed" path — drives the reset dialog's pushed-commit awareness |

`LogPage = { commits: CommitInfo[]; rows: GraphRow[]; next_cursor: string | null; generation: number }`

`CommitInfo` carries `summary` (first message line) but NOT the full
message — full bodies dominated the page payload. Commit detail and similar
surfaces fetch the body on demand via `repo_commit_message`.

`DiffSide::Commit(<oid>)` naming git's well-known empty-tree oid
(`4b825dc642cb6eb9a060e54bf8d69288fbee4904`) resolves to the empty tree
rather than failing to peel to a commit; when the repo's odb does not carry
that object yet it is materialized (`treebuilder(None)` write) first. This
is how a root commit's diff (`CommitDetail`: empty tree → sha, every file
added) and merge-commit per-parent diffs (chosen `parents[i]` → sha; the
selector lives in CommitDetail's action row) stream through the existing
`repo_diff`/`repo_diff_stream` sides — no contract change, just a side
value the backend now resolves.

`DiffQuery` (tasks 1.8/1.9, additive; absent = defaults): `paths` (prefix
filter), legacy `ignore_whitespace: bool` (deprecated), `whitespace?:
WhitespaceMode`, `context_lines?: number`. `WhitespaceMode` is
`"all" | "ignore_all" | "ignore_at_eol" | "ignore_space_change" |
"ignore_blank_lines"`; an explicit `whitespace` wins over the legacy bool
(`true` → `ignore_all`, `-w` parity), mapping 1:1 to libgit2 `DiffOptions`
flags locally and to `--ignore-all-space` / `--ignore-space-at-eol` /
`--ignore-space-change` / `--ignore-blank-lines` remotely.
`context_lines: null`/absent = engine default (3), else `-U<n>` /
`DiffOptions::context_lines`. The FE threads the toolbar's persisted
`diffPrefs.wsMode`/`contextLines` through `streamDiff` on EVERY streaming
host (RepoView via the `diff-prefs-changed` bus event, CommitDetail and
PopoutDiff via reactive reads in their streaming effects).

Streaming rules: every stream carries a `generation` number; when repo state
changes the backend bumps the generation and clients discard stale pages.
A generation bump does NOT truncate an in-flight walk (workdir churn would
otherwise kill and restart the log on every file save); freshness comes
from clients restarting on significant `repo-changed` events
(`head_moved`/`full`). Slots are PER-CONSUMER: each stream command takes
`consumer_id` (absent → `"default"`) and a new request for the same
repo+kind+consumer cancels and replaces only that consumer's previous
stream (new view wins within a consumer); other consumers are unaffected —
e.g. the main history view and a popout commit detail never cancel each
other. Per kind (`log`, `file_history`, `diff`) the repo keeps at most 4
installed consumers; beyond that the OLDEST consumer's token is evicted
(cancelled). Cancel = drop the channel (backend detects closed channel), a
new request with the same kind+consumer as above, or (diff streams) an
explicit `repo_diff_stream_cancel` call for that consumer. The remote log walk
fetches in pages of 500 (one SSH round-trip per page, cancel checks
between pages) under a hard cap of 100 000 fetched commits — reaching the
cap ends the walk as exhausted (`next_cursor: null`).
The stream command's promise resolves only when the walk ENDS (exhausted,
superseded, cancelled, or engine error → rejection) — never at request
acceptance; only an exhausted walk emits a final `next_cursor: null` page
(empty repos included). Exhaustion is proven by that PAGE, not by the
resolve: Tauri delivers channel payloads over 8 KB through an async fetch
round-trip, so the promise routinely resolves while the last page(s) are
still in flight. Clients settle on accepting the null-cursor page and treat
a resolve without it as a truncation only after a grace window with no
further page delivery (then restart, with backoff).

The `generation` counter is per backend walk lineage, not global: the
desktop `RepoHandle` keeps one, the Host daemon keeps its own per process,
and a reopened handle starts over — so a daemon restart, a Local-Host
proxy fallback to the in-process engine, or a handle re-open can deliver a
FRESH walk whose first page carries a LOWER generation than the stream it
replaced. A generation is therefore comparable only within one stream:
clients gate pages against the highest value seen in THAT stream and
re-baseline the gate on each new stream's first page (the FE history store
does — `HistoryStore.#genSynced`). A lower first page is newer state, never
stale; treating it as stale froze the history after a Host daemon restart.

## Commands (M0, already live)

`secrets_get(key) -> Option<string>`, `secrets_set(key, value)`, `secrets_delete(key)`

## Events (backend → frontend)

| Event | Payload | Meaning |
|---|---|---|
| `cli-args` | `string[]` | second instance launched with args (argv[0] = the executable's own path, stripped backend-side) |
| `repo-changed` | `{ repo_id, paths: string[], head_moved: bool, full: bool }` | watcher fired; `full=true` → resync everything. Two sources share the payload: the FS watcher, and the op queue itself — every ref-affecting mutation announces a synthetic batch (`paths: []`, `head_moved: true`, `full: true`) the moment it finishes (`RepoHandle::mutation_notifier`, wired by `ipc::mutation_announcer`; worktree-only kinds like stage/discard/write_file do not), so freshness never depends on the watcher noticing the ref/index write. `head_moved` means HEAD **or any ref** was written — `is_head_move_rel` fires for every path under `.git/refs/` (a stash, a tag or a fetch sets it too); a consumer that needs "HEAD advanced" compares the `RepoStatus.head` sha before and after. For Host / Local-Host proxy lanes the bridge re-keys daemon events through the repo-id alias map (`host_commands.rs`), so events keep arriving under the ids the frontend knows after a daemon restart |
| `repo-watch-state` | `{ repo_id, alive: bool, mode: "recommended" \| "poll" \| "dead" }` | local watcher health transitions, emitted on state CHANGE only (never per event): poll fallback engaged (`alive=true, mode="poll"` — the recommended backend failed its restart budget and a ~2s directory-scan PollWatcher with `compare_contents` took over, feeding the same `repo-changed` pipeline), transparent upgrade back to the recommended backend (re-probed every ~60s while polling; `alive=true, mode="recommended"`), death after even the poll fallback failed (`alive=false, mode="dead"`, watcher thread exited), and revival on repo reopen (`alive=true, mode="recommended"`, emitted by `repo_open` when it replaces a dead watcher). A fresh open starts alive/recommended and emits nothing. Rust: `watcher::RepoWatchStateEvent` (ts-rs) |

## Type single-sourcing (ts-rs)

Wire format is **snake_case end to end** (values pass through verbatim — no
camelCase conversion anywhere). TS types are not hand-mirrored:

1. Every serializable IPC type in Rust carries `derive(TS)` (ts-rs 12,
   `serde-compat`). Sources: `src-tauri/src/engine/types.rs` (core model)
   plus the payload types declared next to their commands/events
   (`forge.rs`, `pty.rs`, `engine/stats.rs`, `ops.rs`, `search.rs`, `auth.rs`,
   `actions.rs`, `watcher.rs`, `editors.rs`, `opencode.rs`,
   `diagnostics.rs`, `graph/types.rs`, `ipc_commands.rs`, `adb.rs`,
   `remote/{actions,commands,prompts,transport}.rs`).
2. `cargo test export_bindings` (wrapped as `npm run gen:types`) regenerates
   one file per type into `src/lib/ipc/gen/<RustTypeName>.ts` (destination
   pinned by `TS_RS_EXPORT_DIR` in `src-tauri/.cargo/config.toml`; generated
   files are committed by design).
3. `src/lib/ipc/types.ts` is the stable FE import point: it re-exports the
   generated files under the FE names (Rust `PtyOutput` → TS
   `PtyOutputEvent`, `AppEntry` → `EditorApp`, `AuthRequestEvent` →
   `AuthRequest`, `ActionOutput` → `ActionOutputEvent`,
   `CloneProgress` → `CloneProgressEvent`, `ForgeError` → `ForgeFailure`)
   and keeps only FE-only helper types below the re-exports, marked
   `// FE-only:`.
4. Gate: CI regenerates the bindings and fails on
   `git diff -- src/lib/ipc/gen`; `hooks/pre-push` runs the same check.
   `Option<T>` maps to `T | null` (required property); fields the FE omits
   when constructing requests are annotated `#[ts(optional = nullable)]` in
   Rust. `src/lib/ipc/client.ts` provides typed wrappers; UI never calls
   `invoke` directly.

## Errors

Commands keep returning `Result<T, String>` (changing ~140 signatures is not
worth the churn), so errors cross the boundary as strings with TWO shapes,
distinguished by the FE:

1. **Structured envelope** (engine-originated failures — the bulk: git
   operations, net ops, CLI/maintenance lanes) — a single-line JSON string:

   ```
   {"mygitui_error":1, "code":"engine", "message":"git error: …", "detail":null}
   ```

   `mygitui_error` is the version marker (always `1`; the FE's detection
   key — JSON without it stays raw text). `code` is the `ErrCode` enum
   (snake_case): `cancelled`, `engine` (git2/libgit2), `cli` (git CLI
   failures), `invalid` (bad input/path/args), `not_found`, `unsupported`,
   `timeout`, `forge` (pass-through detail), `io`, `unknown`. `message` is
   human text carrying the raw git/CLI wording, so the FE's
   `describeGitError` heuristics keep enriching generic codes. `detail` is
   structured context when the source has one (`null` for engine mappings
   in this pass). `EngineError::code()` maps variants to codes and
   `ipc/mod.rs` serializes the envelope. The `Cli` variant wraps CLI failures via
   `EngineError::cli`, which routes the cancellation sentinel to the
   cancelled code. Rust types: `ErrCode`, `IpcErrorEnvelope` (ts-rs →
   `src/lib/ipc/gen/`).

2. **Raw string** (misc commands until migrated: `.map_err(|e|
   e.to_string())` formatters, queue-rejection/panic strings, unclassified
   remote-device errors) — passed through verbatim; the FE falls back to its text
   heuristics (`describeGitError` + loose `/cancel/i` matching).

FE normalization: `toIpcError` (client.ts) detects the marker via
`parseIpcErrorEnvelope` and builds `IpcError { command, message, code?,
detail?, recovery?, args? }`. Raw strings have no code. `ipcErrorText` renders either
shape as human text (display points never show envelope JSON). The forge
commands keep their existing structured path (`ForgeError {kind, message,
url}` object rejection → `ForgeIpcError`).

### Git failure recovery

The optional `recovery` field carries a `RecoveryPlan`. For example, a commit
with no staged changes can return this plan.

```json
{
  "kind": "nothing_to_commit",
  "evidence": [],
  "actions": [
    {
      "action": { "retry_with": { "overrides": { "allow_empty": true } } },
      "destructive": false
    }
  ]
}
```

`engine/failure.rs` prefers a typed engine diagnosis, then libgit2's error
code and class, then Git output. It collects repository facts on failure.
SSH device failures use Git output and the supplied operation target. The
daemon keeps the protocol error code and readable message and carries the
envelope in `ResponseErr.detail` for desktop and browser clients.

The client retains the original arguments locally for replay. The recovery
dialog collects missing inputs and asks for confirmation before destructive
actions. A stale lease offers a fetch so the user can inspect new commits.
A confirmed push with a known tracking OID sends it as `lease_expected`.
All actions use the regular repository command route and its permissions.
Unknown actions are ignored. Older clients can still display the message.

**Cancellation**: the op-cancel path is the envelope with `code:
"cancelled"` — produced by `IpcErrorEnvelope::cancelled()` (op queue's
queued-not-started skip) and `netops::cancelled_err` → `EngineError::
Cancelled` (cooperative cancellation, incl. the CLI lanes' sentinel via
`EngineError::cli`). The op queue's classifier `OpOutcome::for_error`
(ops.rs, single comparison site) classifies BOTH the envelope and the
legacy bare word `"cancelled"` (`ops::CANCELLED_ERR`) for one release; the
FE's `isCancellationError` (ops.svelte.ts) mirrors that split — envelope
code wins, bare/loose legacy text stays accepted, envelope-shaped-but-
invalid strings never match loosely.

## Commands (M2 — mutations)

All run through the per-repo serial op queue; mutations and net ops stream
progress on the `op-progress` event (reads run silently — they emit no
events). Arg keys snake_case (commands use `rename_all`).

| Command | Args | Returns |
|---|---|---|
| `stage` | `repo_id, request: StageRequest` | `void` — `targets` apply in the `unstage` direction, then additive `also_unstage` (absent = empty) in the opposite direction, in one op-queue slot (task 0.14: a mixed selection is a single request). Failure stops at the first failing sub-batch and the error states how many targets landed (`applied N of M targets; failed at <path>: …`); earlier targets stay applied. Single-target requests keep the original error text. Additive `whitespace?: WhitespaceMode` + `context_lines?: number` (tasks 1.8/1.9, absent = `all`/default): the render options the displayed diff was built with — `diffcore` recomputes the source diff with the same options so hunk indices/fingerprints match the render (a ws/context-filtered hunk staging against a default recomputation would mismatch/reject); the remote lane verifies the same fingerprint spec against its recomputed `git diff` patch (staged `HEAD`→index patch source for unstage) and rejects on mismatch |
| `stage_all` | `repo_id, unstage: bool` | `void` |
| `commit` | `repo_id, options: CommitOptions` | `String` (new sha) — additive `options.paths?: string[] \| null` (task 1.2, absent/`null`/empty = commit the index as-is): when non-empty, those repo-relative paths are pre-staged (workdir → index, deletions included, escape-validated before anything is touched) inside the same op-queue slot BEFORE the commit, and before the hooks/signing CLI-routing decision — so the CLI lane commits the just-staged index with hooks and signing really running (single op, no separate stage call). A pre-stage failure aborts the commit (earlier paths in the list stay staged, reported via the usual landed-count error). Paths already staged in the index ride along (commit always commits the whole index). The remote lane pre-stages through its own stage primitive in the same queued mutation |
| `signing_info` | `repo_id` | `SigningInfo` |
| `hooks_list` | `repo_id` | `HookInfo[]` |
| `branches` | `repo_id` | `BranchInfo[]` |
| `branch_create` | `repo_id, name, from?, checkout: bool` | `void` |
| `branch_switch` | `repo_id, name, force: bool` | `void` |
| `commit_checkout` | `repo_id, sha` | `void` — detach HEAD at the commit (`git checkout --detach`); workdir+index forced, so the FE guards with `guard_checkpoint("pre-checkout")` first |
| `branch_is_merged` | `repo_id, name, into` | `bool` |
| `branch_delete` | `repo_id, name, force: bool` | `void` |
| `branch_rename` | `repo_id, old, new` | `void` |
| `tag_create` | `repo_id, name, target?, message?` | `void` |
| `tag_delete` | `repo_id, name` | `void` |
| `remotes` | `repo_id` | `RemoteInfo[]` |
| `remote_add` / `remote_remove` | `repo_id, name [, url]` | `void` |
| `remote_set_url` | `repo_id, name, url, push: bool` | `void` |
| `fetch` | `repo_id, options: FetchOptions` | `NetStats` |
| `pull` | `repo_id, options: PullOptions` | `NetStats` |
| `push` | `repo_id, options: PushOptions` | `NetStats` |
| `auth_respond` | `op_id: string, username?, password?, store: bool` | `void` |

## Events (M2)

| Event | Payload | Meaning |
|---|---|---|
| `op-progress` | `{ repo_id, op_id, kind, message, pct: number \| null, done: bool, error: string \| null, outcome: "completed" \| "cancelled" \| "failed" \| null }` | op-queue progress for mutations and net ops: throttled updates plus a final `done` event on success or failure (failures toast FE-side). `outcome` is set on the final event only (`null` on intermediate progress): `cancelled` is reserved for ops aborted through `op_cancel` (classified by `OpOutcome::for_error`: the error envelope with `code: "cancelled"` — see Errors — plus the legacy bare sentinel `ops::CANCELLED_ERR` = "cancelled" for one release); `failed` covers every other error. `error` carries the wire form (structured envelope for engine-originated failures, raw string for misc lanes); `message` is always human text (envelope errors contribute their `message`). Queue-dispatched reads (`status`, `refs`, `blame`, `diff`, …) emit nothing — their errors return through the command. Kinds: `stage`, `commit`, `branch`, `checkout`, `merge`, `rebase`, `bisect`, `stash`, `worktree`, `checkpoint`, `submodule`, `discard`, `clean`, `fetch`, `pull`, `push`, `maintenance`, `archive`, `sparse`, `lfs` (tags report as `branch`, remote config ops as `fetch`). `branch`/`checkout` ops that update the workdir (branch switch/create-with-checkout, remote-branch checkout, `commit_checkout`, `reset` hard) emit throttled intermediate progress from libgit2's checkout callback: message = phase (`"checkout"` or `"reset"`), `pct` = processed/total paths (`null` until a total is known) |
| `op-log` | `{ repo_id, op_id, kind, line }` | raw, unthrottled child output while an op runs; currently streams commit/signing hooks and the `push` CLI fallback (pre-push hook present). The FE keeps the newest session per repo and renders it in the workspace output strip. |
| `auth-request` | `{ op_id, repo_id, url, kind: "https-user" \| "https-pass" \| "ssh-passphrase", prompt }` | engine needs credentials; FE shows dialog, answers via `auth_respond` |

Commit and push route through the sanitized git CLI when hooks make libgit2
unusable: any runnable `pre-commit` / `prepare-commit-msg` / `commit-msg`
(or signing) for `commit`, and `pre-push` for `push`. Both stream the child's
stdout/stderr lines on `op-log` so hooks are visible in the app. Hook
discovery honors `core.hooksPath` (husky, pre-commit, worktree `hooks/`
dirs); a relative path resolves against the worktree root, as git does.

## Commands (M3 — power + safety)

Same op-queue + op-progress machinery as M2. All `#[tauri::command(rename_all = "snake_case")]`.

| Command | Args | Returns |
|---|---|---|
| `merge_branch` | `repo_id, ref_name, opts: MergeOptions` (incl. additive `ff_only?`, `message?`) | `MergeResult` |
| `merge_abort` | `repo_id` | `void` |
| `conflicts` | `repo_id` | `ConflictFile[]` |
| `conflict_resolve` | `repo_id, path, resolution, custom_content_b64?: string (base64, STANDARD with padding — the editor's file bytes; same encoding as `repo_write_file`'s `content_b64`)` | `void` |
| `cherry_pick` | `repo_id, shas: string[]` | `MergeResult` |
| `revert` | `repo_id, shas: string[]` | `MergeResult` |
| `sequencer_abort` | `repo_id` | `void` (aborts in-progress cherry-pick/revert state) |
| `reset` | `repo_id, kind: "soft" \| "mixed" \| "hard" \| "keep" \| "merge", to` | `void` (no backend checkpoint — the destructive kinds hard/keep/merge are guarded by the ResetDialog's `guard_checkpoint` before invoking; keep/merge run via the git CLI) |
| `rebase_start` | `repo_id, plan: RebaseStep[], onto?: string` | `RebaseState` |
| `rebase_state` | `repo_id` | `RebaseState` |
| `rebase_continue` / `rebase_abort` | `repo_id` | `RebaseState` / `void` |
| `stash_list` | `repo_id` | `StashInfo[]` |
| `stash_push` | `repo_id, message?, keep_index, include_untracked` | `void` |
| `stash_apply` / `stash_drop` | `repo_id, index` (+`pop: bool` for apply) | `void` |
| `stash_branch` | `repo_id, name, index` | `void` |
| `worktrees` | `repo_id` | `WorktreeInfo[]` |
| `worktree_add` | `repo_id, path, branch?, new_branch?` | `void` |
| `worktree_remove` | `repo_id, name, force` | `void` |
| `reflog` | `repo_id, name?` | `ReflogEntry[]` |
| `checkpoint_create` | `repo_id, reason` | `CheckpointInfo` |
| `checkpoints` | `repo_id` | `CheckpointInfo[]` |
| `checkpoint_restore` | `repo_id, id` | `void` (new checkpoint of current state first) |
| `checkpoint_gc` | `repo_id, older_than_days` | `u32` (count removed) |
| `ops_preview` | `repo_id, kind: "reset_hard" \| "clean" \| "checkout_force" \| "branch_delete", params` | `PreviewInfo` |

`PreviewInfo = { kind: string; summary: string; files: { path: string; change: string }[] }`
(dangerous ops: FE calls `ops_preview` → dialog → `guard_checkpoint` → confirm → op).

Checkpoints live at `refs/mygitui/checkpoints/<ts>-<reason>`; worktree state is a stash-style
2-parent commit; GC default 30 days; restore = reset soft to checkpoint + apply worktree blob.

## Commands (M4 — housekeeping)

| Command | Args | Returns |
|---|---|---|
| `submodules` | `repo_id` | `SubmoduleInfo[]` |
| `submodule_update` | `repo_id, path, init: bool, recursive: bool` | `void` (op queue, kind `submodule`) |
| `submodule_sync` | `repo_id, path?` (empty = all) | `void` |
| `gitignore_add` | `repo_id, pattern` | `void` (appends to .gitignore, creates if missing) |
| `gitignore_templates` | — | `{name, description, patterns: string}[]` (curated builtin list) |
| `repo_clean` | `repo_id, paths: string[], checkpoint_reason: string` | `u32` (count removed; checkpoint auto-created first) |
| `action_run` | `repo_id, name, command` | `run_id: string` (streams `action-output` events) |
| `action_cancel` | `run_id` | `void` |

## Events (M4)

| Event | Payload |
|---|---|
| `action-output` | `{ run_id, repo_id, name, line, done: bool, exit_code: number \| null, outcome: "completed" \| "cancelled" \| "failed" \| null }` — `outcome` is set on the final event only (`null` while running): `cancelled` is reserved for runs aborted through `action_cancel` (exit_code stays `-1` there, so events predating the field still classify via the code) |
| `action-output-batch` | `ActionOutput[]` — additive batched wire transport for non-done `action-output` lines (flushed every 16 ms or at ≥64 lines, and strictly before the terminal `done: true` event on `action-output`); FE listeners accept both `action-output-batch` and per-line `action-output` |

Custom actions config lives FE-side (localStorage `mygitui.actions`), scope global or per-repo.
Layout presets FE-side (localStorage `mygitui.layouts` + per-repo overlay `mygitui.layouts.<root>`).
Status-panel tree state FE-side (localStorage `mygitui.status.collapsed.<root>`, versioned
envelope, parse-and-drop, debounced writes): per-repo collapsed sections and accordions
(Staged/Changes headers, the repository accordion in submodule mode, per-submodule
accordions + sections), so the list reopens the way it was left.

**Spawn environment (login-shell overlay, `src-tauri/src/shell_env.rs`)**: a GUI-launched
app has no shell profile in its environment (nvm's PATH, SDKMAN_DIR, cargo's bin, … are
missing), so user-facing spawns that should behave "like in a terminal" overlay the
resolved login-shell environment: `action_run` children and `open_with` editor/custom
spawns. Resolution runs once (warm-up thread at boot): `$SHELL` as a login+interactive
shell prints `/usr/bin/env -0` between markers, bounded by a timeout; any failure (no
`$SHELL`, shells rejecting `-i`, garbage) or Windows degrades to `None` and spawns keep
their previous environment. Overlay, not replace: spawns that sanitize first
(`env_clear()` allowlist) apply the overlay *after* the sanitize.

Gitignore quick-add: `gitignore_templates` ships a curated builtin list (Node,
Rust, Python, C++, Go, Java, macOS, Windows, VS Code, JetBrains, Svelte, Vite,
Terraform, Unreal, Unity); `patterns` is one newline-joined `.gitignore`
snippet, applied line-by-line via `gitignore_add` (idempotent exact-line
append at the repo root; single-line patterns only).

## Commands (M5 — embedded terminal)

Backend: `src-tauri/src/pty.rs` (portable-pty; ConPTY on Windows). One
process-global `PtyRegistry` (tauri-managed state) owns every session; ids
are `pty-<counter hex>`.

ConPTY handshake: conhost opens every session with a cursor-position probe
(`ESC[6n`) and withholds child output until it is answered. The backend
answers the probe and strips it from `pty-output` — the FE never sees it
and must NOT reply to it (a stray cursor report would pollute shell input).

| Command | Args | Returns | Notes |
|---|---|---|---|
| `pty_create` | `repo_id, rows?: u16, cols?: u16` | `session_id: string` | spawns an interactive shell in a fresh pty with cwd = repo root (rows/cols default 24/80; open repo required — no app-cwd sessions) |
| `pty_write` | `session_id, data: string` | `void` | frontend keystrokes/paste to the shell |
| `pty_resize` | `session_id, rows: u16, cols: u16` | `void` | panel size changed; informs the kernel winsize |
| `pty_kill` | `session_id` | `void` (error if unknown/gone) | kills the shell, unregisters; `pty-exit` still fires |

Shell discovery: Windows prefers `pwsh.exe` → `powershell.exe` → `cmd.exe`
(PATH probe); unix uses `$SHELL` → `bash` → `/bin/sh`, spawned with
`TERM=xterm-256color` on top of the inherited env.

## Events (M5)

| Event | Payload | Meaning |
|---|---|---|
| `pty-output` | `{ session_id, data: string }` | terminal bytes, lossy UTF-8, coalesced into ≤1 event per 16 ms window (256 KiB/event cap, surplus split across consecutive events — never dropped) |
| `pty-exit` | `{ session_id, code: number }` | final event of a session; `code` is the real exit code (`1` on signal/kill); the session is unregistered before it fires |

Lifecycle: at most 8 concurrent sessions (`pty_create` rejects past the
cap); a session that exits on its own unregisters itself. Sessions are NOT
killed backend-side on repo close — the FE must `pty_kill` each terminal
panel's session when its tab closes; as a backstop `run()`'s
`RunEvent::Exit` handler calls the registry's `kill_all()` so every
remaining shell dies on app exit (Tauri does not drop managed state, so a
`Drop`-based backstop would never fire).

## Commands (M6 — forge / gh-assisted GitHub flow)

All GitHub interaction shells out to the user's `gh` CLI (JSON mode) with the
repo workdir as cwd — mygitui stores no GitHub tokens; `gh` brings its own
auth. Processes run argv-array-only (no shell), streams drained concurrently,
hard timeout with kill on exceed: `--version` 3 s, `auth status` 10 s,
`pr list` / `run list` / `run view` 60 s, `pr checks` 30 s, `run logs` 120 s,
and PR/workflow mutations 120 s. Commands run on `spawn_blocking` (no
op-queue membership — long ops with their own timeouts, no event stream).
Logic: `src-tauri/src/forge.rs`; tests: `forge_tests.rs`.

| Command | Args | Returns | Notes |
|---|---|---|---|
| `forge_status` | `repo_id?` | `ForgeStatus` | `gh --version` + `gh auth status`; without `repo_id` (and for local repos) on this machine, for a device repo on the DEVICE over SSH (the device's own gh auth feeds the same host cache) |
| `forge_context` | `repo_id` | `ForgeContext` | owner/repo from `origin` URL parse + current branch |
| `pr_create` | `repo_id, base, title, body, draft: bool` | `PrCreated` | `gh pr create --base --title --body-file <tmp> [--draft]`; rejection is structured `ForgeError` |
| `pr_list` | `repo_id, state_filter?: "open"\|"closed"\|"merged"\|"all"` | `PrInfo[]` | `gh pr list --state <state> --json … --limit 50`; blank → `open` |
| `pr_checks` | `repo_id, number` | `CheckInfo[]` | `gh pr checks <n> --json name,state,bucket`; table fallback (✓/✗/- rows) for older gh |
| `pr_merge` | `repo_id, number, method: "merge"\|"squash"\|"rebase", delete_branch, auto` | `string` | `gh pr merge <n> --<method> [--delete-branch] [--auto]`; rejection is `ForgeError` |
| `pr_close` | `repo_id, number, comment: string \| null` | `string` | `gh pr close <n> [--comment …]` |
| `pr_reopen` | `repo_id, number, comment: string \| null` | `string` | `gh pr reopen <n> [--comment …]` |
| `pr_ready` | `repo_id, number, ready: bool` | `string` | `gh pr ready <n>`; `ready=false` adds `--undo` (draft) |
| `pr_checkout` | `repo_id, number` | `string` | `gh pr checkout <n>` |
| `pr_comment` | `repo_id, number, body` | `string` | `gh pr comment <n> --body-file <tmp>` |
| `pr_review` | `repo_id, number, action: "approve"\|"request-changes"\|"comment", body` | `string` | `gh pr review <n> --approve\|--request-changes\|--comment [--body-file <tmp>]` |
| `workflow_runs` | `repo_id, limit?: u32, branch?: string, status_filter?: string, workflow?: string` | `WorkflowRun[]` | `gh run list --json … --limit <1–100>` (default 30) + optional `--branch` / `--status` / `--workflow`; newest first |
| `workflow_run_detail` | `repo_id, run_id: u64` | `WorkflowRunDetail` | `gh run view <id> --json …,jobs` |
| `workflow_run_logs` | `repo_id, run_id: u64, job_id?: u64, failed_only: bool` | `string` | `gh run view <id> [--job <id>] --log`; `--log-failed` when `failed_only`; output capped at 1.5M chars |
| `workflow_run_cancel` | `repo_id, run_id: u64` | `string` | `gh run cancel <id>` |
| `workflow_run_rerun` | `repo_id, run_id: u64, failed_only: bool` | `string` | `gh run rerun <id> [--failed]` |
| `workflow_dispatch` | `repo_id, workflow, git_ref, inputs: WorkflowInput[]` | `string` | `gh workflow run <workflow> --ref <git_ref> --raw-field key=value…` |
| `workflow_list` | `repo_id` | `WorkflowInfo[]` | `gh workflow list --all --json id,name,path,state` (disabled workflows included) |

Types (generated to `src/lib/ipc/gen/`, re-exported by `src/lib/ipc/types.ts`):

```
ForgeStatus  = { available: bool, version: string, authed: bool }
ForgeContext = { owner, repo, branch, remote_url }
PrCreated    = { url, number }
PrInfo       = { number, title, head_ref_name, base_ref_name,
                 state: "OPEN"|"MERGED"|"CLOSED", is_draft: bool, url,
                 created_at, updated_at, merged_at, closed_at: string | null,
                 author, body, additions, deletions, changed_files,
                 review_decision, mergeable, labels: string[] }
CheckInfo    = { name, state: "pass"|"fail"|"pending"|"skipping" }
WorkflowRun  = { database_id, number, name, display_title, event,
                 head_branch, head_sha, status, conclusion, url,
                 created_at, updated_at, started_at: string | null,
                 attempt, workflow_database_id }
WorkflowStep = { number, name, status, conclusion,
                 started_at, completed_at: string | null }
WorkflowJob  = { database_id, name, status, conclusion,
                 started_at, completed_at: string | null, url,
                 steps: WorkflowStep[] }
WorkflowRunDetail = { run: WorkflowRun, jobs: WorkflowJob[] }
WorkflowInfo = { id, name, path, state }
WorkflowInput = { key, value }
ForgeError   = { kind: "NoGh"|"NotAuthed"|"AlreadyExists"|"Other", message, url: string | null }
```

`pr_create` rejects with `ForgeError` (serialized object, not a string):
`NoGh` = gh missing from PATH; `NotAuthed` = auth markers in gh output
(run `gh auth login`); `AlreadyExists` = a PR exists for the branch —
`url` carries the existing PR's URL when one is parseable. Remote URL
parsing accepts `https://github.com/o/r(.git)`, `git@github.com:o/r.git`,
`ssh|git://…github.com/o/r(.git)` (host matched case-insensitively, `www.`
stripped); non-GitHub remotes fail `forge_context` with an explanatory
error and the FE panel explains the gh flow is unavailable.

### M6 FE contracts (orchestrator notes)

- **Mounting**: `ForgePanel.svelte` takes `{ repoId }` and needs a
  `PanelId` registry entry to be placeable — add `"forge"` to the `PanelId`
  union + `PANEL_META` (`src/lib/layout/layoutModel.ts`, read-only for this
  lane) + a `RepoView.svelte` snippet + `TREE_PANELS` membership.
- **AI event contract** (CreatePrDialog prefill, independent of H1's
  commit-message contract — reconcile names if H1 shipped a different pair):
  - dialog **emits** `ai-generate-pr` via the typed UI bus
    (`$lib/palette/events`; document-scoped — was a raw `window`
    CustomEvent):
    `detail = { repoId: string, commits: [{ sha, summary }] }` (up to 10
    recent commits, may be empty);
  - dialog **listens** for `ai-pr-result` on the typed UI bus:
    `detail = { subject: string, body: string }` fills the title/body
    fields (user typing clears the pending state);
  - RepoView **emits** `ai-pr-error` on the typed UI bus when the generation
    fails (added post-M12): `detail = { message: string }` — the
    dialog clears its "Waiting for AI…" pending state and shows the
    message inline (retry / manual fill).
- **Open in browser** goes through `@tauri-apps/plugin-opener`'s JS API
  (`openUrl`), guarded outside Tauri — no Rust command needed.
- **Actions tab**: the panel's "Pull requests" / "Actions" tab switch keeps
  the gh banner/context gate; the Actions tab lazily loads `workflow_runs` +
  `workflow_list` on first activation (and per repo). Run rows show state,
  title, branch, event, attempt, age and duration; expanding a row loads
  `workflow_run_detail` and renders jobs/steps. Logs open inline (whole run,
  one job, or `--log-failed`) with copy/close. Active runs offer Cancel,
  completed runs offer Rerun / Rerun failed, and dispatch is a
  `workflow_dispatch` dialog with raw `key=value` inputs (blank lines and `#`
  comments skipped; duplicate or `=`-less lines are rejected before invoking
  gh). `workflow_list --all` feeds the filter and dialog; only `active`
  workflows are dispatchable.

## Commands (project/script detection)

`project_detect` maps one open repository to its runnable scripts; the
Actions panel caches the result per repo and runs the commands through the
existing `action_run` stream. The scan is bounded (root + immediate children,
plus declared Node/Cargo workspace members) and never walks vendor/build
directories. Commands are written to run from the repository root using
project flags (`--prefix`, `--project`, `--manifest-path`, `-C`) so the
action runner's cwd does not need to change. Logic:
`src-tauri/src/projects.rs`; tests are in the same module.

| Command | Args | Returns | Notes |
|---|---|---|---|
| `project_detect` | `repo_id` | `ProjectInfo[]` | Detects Node/JS/TS, Rust, Python, .NET, Android/Gradle, Go, Ruby, PHP/Composer, and Makefile targets |

```
ProjectInfo   = { kind, name, path, detected_from: string[], scripts: ProjectScript[] }
ProjectScript = { id, label, command, kind: "run"|"watch"|"test"|"build"|"lint"|"install",
                  watch: bool }
```

`path` is repository-relative and `"."` for the root. `watch: true` marks a
long-lived command (dev server / `--watch` / Gradle `--continuous`); the UI
labels it as a watcher. Detection is best-effort: missing tools (`cargo
watch`, `pytest`, …) are reported by the runner like any other action.

## Commands (M7 — contribution statistics)

Queued reads on the per-repo op queue (`enqueue_read`, no generation bump).
Logic: `src-tauri/src/engine/stats.rs` (inherent `*_impl` methods on
`Libgit2Engine`, reached through the `GitEngineM12` forwarding hosted in
`trash.rs`); tests: `engine/stats_tests.rs`.

| Command | Args | Returns | Notes |
|---|---|---|---|
| `commit_activity` | `repo_id, max_days: u32, author?: string` | `DayCount[]` | commits per local day, day ascending; zero days omitted |
| `contributor_stats` | `repo_id, max_days: u32` | `Contributor[]` | per-author rollups, count descending |

```
DayCount    = { day: string,        // "YYYY-MM-DD", committer local date
                count: number }
Contributor = { name, email, count: number,
                first_day: string,      // "YYYY-MM-DD"
                last_day: string }
```

Walk semantics (both commands): every commit reachable from
`refs/heads/*`, `refs/remotes/*`, `refs/tags/*` or HEAD (revwalk-deduped —
shared history counts once). Internal `refs/mygitui/*` namespaces
(checkpoint snapshots) are deliberately NOT pushed and never count as
activity. Window is committer time in `[now - max_days, now]`; buckets use
the committer timestamp plus its recorded UTC offset ("local date").
`author` on `commit_activity` is a case-insensitive substring matched
against the author name OR email (blank/None = no filter). Contributor
identity is the exact `(name, email)` pair. The walk caps at 100k commits
per call. TS mirrors live in `src/lib/ipc/client.ts` (`DayCount`,
`Contributor`, `commitActivity`, `contributorStats`).

### M7 FE contracts (lane I1)

- **Stats panel**: `PanelId "stats"` (registry + `PANEL_META` + default
  left tab group, placed before `terminal`); `StatsPanel.svelte` takes
  `{ repoId, root }` and hosts:
  - the heatmap grid (GitHub-style: weeks × 7 weekday rows, 53 columns,
    last column ends today; a real `<table>` with per-cell
    `aria-label="N commits on DATE"`, intensity via `--m3-primary`
    `color-mix` buckets over quartile thresholds of the nonzero counts),
  - summary cards (commits, active days, avg per active day, current +
    longest streaks — an idle today defers the current streak to
    yesterday, GitHub semantics),
  - an author filter (datalist from the contributor rollups → re-fetch
    `commit_activity` with the author substring),
  - the contributor list (name, count bar, active range),
  - the **"Colors…" popover** — the editor for branch color rules. It was
    placed in StatsPanel by design (simplest single home for M7's
    settings-ish UI).
- **Branch color rules**: per-repo localStorage
  `mygitui.branchcolors.<root>` = `[{ pattern, color }]` (array order =
  match priority). Pattern grammar: `feature/*` prefix, `*-hotfix` suffix,
  `main` exact, `*` catch-all; case-sensitive. `branchColorForRefs(refs,
  rules)` matches SHORT ref decoration names ("main", "origin/main");
  `HEAD -> …` decorations never match; first matching rule wins. Store +
  pure matcher: `src/lib/stats/branchColors.svelte.ts`.
- **Commit bookmarks**: per-repo localStorage
  `mygitui.bookmarks.<root>` = `[{ sha, label }]`. Store:
  `src/lib/components/graph/bookmarks.svelte.ts`
  (`add`/`remove`/`list`/`toggle`/`shas`; injectable storage). M7 ships
  the store + graph display only — creation UI is intentionally out of
  scope (display-only decorations).
- **GraphCanvas additive props** (beyond the B2 contract):
  `bookmarks?: ReadonlySet<string>` (shas → small dashed ring marker on
  the node, same geometry as the HEAD ring but dashed) and
  `branchColors?: (refs: string[]) => string | null` (resolved per drawn
  row against the row commit's `refs`; a hit recolors that row's node +
  outgoing edges instead of the lane palette). `render.ts` threads both
  through `DrawParams` as the additive optional fields
  `bookmarks` / `colorOverrides` (`Map<rowIndex, color>`).
- **Wiring**: `RepoView` hydrates both per-root stores in an `$effect`
  (never inside `$derived`, like the layout overlays) and passes
  `bookmarks`/`branchColors` into `HistoryView` (additive optional props)
  → `GraphCanvas`. Popout history windows omit the props (safe:
  decorations are optional).

---

## M9 — Complete git core (engine + UI)

### Engine additions (all mirrored in `src/lib/ipc/types.ts`)

- **`MergeOptions`** `{ no_ff, squash, no_commit, favor, ff_only?, message? }` — `favor` is
  `none | ours | theirs` (git `-X` file favor). `merge_branch(repo_id,
  ref_name, opts)` replaces the old `no_ff: bool` arg. `ff_only` (`--ff-only`,
  serde-default `false`) fails non-fast-forward merges from the pure merge
  analysis before the worktree/index is touched (up-to-date stays a no-op);
  `message` is the merge dialog's edited commit message — blank/`null` falls
  back to the generated default (`Merge branch '<name>'`), and on the
  conflicted/`--no-commit`/`--squash` paths it seeds `MERGE_MSG`/`SQUASH_MSG`. New
  `MergeOutcome` values: `squashed` (result staged + `SQUASH_MSG`
  written, NO merge state — the next commit is a normal 1-parent
  commit, also when the squash merge conflicted) and `no_commit`
  (clean merge, MERGE_HEAD stays — the finishing commit goes through
  the normal commit path).
- **Commit during a merge**: the finishing commit now takes MERGE_HEAD
  as its second parent and consumes the merge state
  (MERGE_HEAD/MERGE_MSG/MERGE_MODE via `cleanup_state`).
  `RepoStatus::merging` drops. Amend during a merge is rejected.
- **Pull `--rebase` (diverged)**: replays the local-only commits onto
  the fetched tip through the custom rebase engine. A conflict pauses
  in rebase state — `RepoStatus::rebasing` (the custom rebase state
  file is now visible to status + conflict-source detection) and the
  FE rebase monitor/conflict editor drive it; abort restores the
  pre-pull state.
- **`PushOptions`** gains `force_with_lease` (refuses without a
  tracking ref — the tracking ref IS the lease value), `refs: string[]`
  (explicit refs, bare names allowed; multi-ref push), `tags: true`
  (`--tags`), `delete: true` (delete the remote refs named in `refs`;
  `NetStats.updated_refs` reports `"(deleted)"` as the new value).
- **`tag_list`** → `TagInfo[]` `{ name, sha, target, annotated, tagger?,
  message? }` (`sha` = the ref's direct target: the tag object for
  annotated, the commit for lightweight). **`tag_create_signed`**
  creates signed annotated tags via the git CLI (`git tag -s`,
  sanitized env, message via `-F` file).
- **`remote_branches`** → `RemoteBranchInfo[]` `{ remote, name, sha,
  tracked_by? }` (HEAD refs skipped). **`branch_checkout_remote`**
  creates + checks out a local branch tracking `<remote>/<name>`
  with upstream configured; returns the local name; errors when it
  already exists.
- **`discard`** `{ targets: StageTarget[], whitespace?, context_lines? }`
  — `git checkout --` on steroids: whole file = index+workdir back to HEAD
  (or deleted when not in HEAD); hunk/line targets = workdir-only line
  surgery (the index is untouched; libgit2 `apply(WorkDir)` cannot be used
  because its preimage is the index). A checkpoint is created BEFORE any
  side effect (same ordering rule as `repo_clean`). Additive
  `whitespace?: WhitespaceMode` / `context_lines?: number` (tasks 1.8/1.9,
  absent = defaults) carry the render options for the same
  fingerprint/index integrity as `stage`.
- **Regex log filter**: `LogFilter.regex` is live (Rust `regex` crate,
  compiled once per query; invalid patterns → `Invalid`).
- **Diff Index→Commit** side pair is implemented (index materialized
  to a throwaway tree; old side = Index).
- **`mergetool_info`** → `MergetoolInfo` `{ tool?, gui_tool? }` (git
  config); **`mergetool_run(repo_id, path, tool?)`** launches
  `git mergetool --no-prompt` for one path — deliberately NOT on the
  op queue (interactive, minutes-long; watcher still fires). The
  built-in 3-way editor stays the default.
- **`gitignore_apply_template(repo_id, name)`** — appends a builtin
  template's patterns (idempotent per line) under a `# <name>` header
  in one write.

### Frontend

- **Typed event bus**: `src/lib/palette/events.ts` (`emitUiEvent` /
  `onUiEvent`) — replaces the dead CustomEvent wiring hints. Panels
  subscribe in `$effect`s: RepoView (`focus-panel`, `open-conflicts`,
  `conflicts-recheck`), HistoryView (`history-*`,
  `history-select-commit`, `commit-action`), BranchPanel
  (`branches-focus-*`, `branches-cleanup`), DiffViewer
  (`diff-toggle-mode`).
- **Global context menu**: `src/lib/components/menu/contextMenu.svelte.ts`
  (`show`/`hide`/`move`, keyboard-accessible) + `ContextMenu.svelte`
  (mounted once in App.svelte). Menus: history commits (cherry-pick,
  revert, rebase-from-here, bookmark, copy), changed files (file
  history, blame), status rows (stage/unstage/discard/ignore/file
  history/open diff), branches (switch/merge/push/upstream/rename/
  reset/delete/copy), reflog entries (copy/show/reset/branch).
- **MergeDialog** (`src/lib/components/merge/`) — ff policy, squash,
  --no-commit, -X favor; wired from BranchPanel rows + context menu.
- **TagsSection** (in BranchPanel) — list/create (lightweight,
  annotated, signed)/delete/push-tags.
- **SubmodulePanel is registered** (PanelId `submodules`).
- **FileHistoryView** — popout `?panel=filehistory&repo=<id>&path=`
  (rename-following walk via `HistoryStore({ follow: true })`);
  opened from changed-file menus/buttons.
- **CommitDetail** (`src/lib/components/panels/CommitDetail.svelte`) —
  the commit detail pane shared by HistoryView and its own popout
  `?panel=commitdetail&repo=<id>&sha=<full sha>` ("Pop out" in the
  detail header; `PopoutCommitDetail` self-wires the `CommitInfo`
  fetch via a one-root log walk, parent clicks retarget the window;
  the bookmark star stays hidden in popouts — bookmarks persist per
  worktree root, which only the main window knows). The full message
  body loads on demand via `repo_commit_message` (log pages carry only
  `summary`).
- **Hunk actions in DiffViewer** — optional `repoId` +
  `hunkStaging` ("stage"|"unstage") + `hunkDiscard` props; RepoView's
  working-copy pane enables them only when the shown file has no
  staged changes (head→worktree hunks must coincide with the
  index→workdir hunks the backend targets).
- **Branch cleanup wizard** — "Clean merged…" scans
  `branch_is_merged` into HEAD, checkbox list, batch delete.
- **Reflog recovery** — reset-to (ResetDialog) / branch-from-here
  (PromptDialog) / show-in-history; BlameView sha-click selects the
  commit in history (stale M2 toast removed).
- **Bookmark UI** — context-menu toggle on history commits
  (`mygitui.bookmarks.<root>`); the M7 "display-only" note is
  obsolete.
- **Regex filter checkbox is live** in the history filter bar
  (`HistoryFilterFields.regex`).
- **ConfirmDialog / PromptDialog**
  (`src/lib/components/safety/`) replace every `window.confirm` /
  `window.prompt` (stash drop, remote/worktree removal, layout
  save-as, aborts, GC, merged-delete).
- **GitignoreGallery** — template gallery dialog from the StatusPanel
  toolbar ("Templates…").
- Palette: `branches.clean-merged` command added; PopoutPanel
  extended with `filehistory`.

---

## M10 — Power git (bisect, describe, autosquash, exec, pickaxe, remote branches)

### Engine (`<gitdir>/mygitui/bisect.json` persistence; probe = first-parent
walk midpoint, known-bad tip excluded)

- **`bisect_start(repo_id, bad?, good?)`** → `BisectState` — HEAD detaches
  onto the first probe (bad defaults to HEAD; guards: same good/bad,
  unknown refs, double start). **`bisect_state`** → `BisectState`
  (`active: false` singleton when none). **`bisect_mark(mark)`**
  (`good|bad|skip`) → next `BisectState` — moves the good/bad bound or
  adds to `skipped`, checks out the next midpoint; when
  `remaining === 0` the `bad` tip IS the first bad commit (the bisect
  stays active until `bisect_reset` for inspection).
  **`bisect_reset`** restores the original branch/HEAD and removes the
  state file. `BisectState` = `{ active, bad, good?, current?, remaining,
  skipped[], orig_head, orig_branch? }`.
- **`describe(repo_id, spec)`** — `git describe --tags` (libgit2
  `Object::describe`); falls back to the 7-char sha when no tag is
  reachable.
- **`autosquash_plan(repo_id, base)`** → `RebaseStep[]` — `fixup!` /
  `squash!` commits in `base..HEAD` moved right after their (subject-
  matched) targets, as `fixup`/`squash` steps; everything else `pick`.
  Feeds `rebase_start` unchanged.
- **Rebase `exec` action** — `RebaseStep { action: "exec", new_message:
  <command> }` runs in the workdir (`sh -c` / `cmd /c`, sanitized env).
  A failing exec pauses the rebase: `RebaseState.paused_for_exec` +
  `exec_error` (new additive fields); `rebase_continue` RE-RUNS the
  failed step (git semantics); validation demands a non-empty command;
  plans of only exec steps require `onto`.
- **Pickaxe**: `LogFilter.pickaxe` (optional) — `-S` semantics (corrected
  task 1.14): a commit matches when its patch changes the needle's
  occurrence COUNT (non-overlapping occurrences in `+` lines vs `-` lines
  differ; a pure line move does not match). `-G` (`pickaxe_regex`) applies
  per `+`/`-` line individually (trailing newline stripped), not over the
  concatenated patch buffer. Mirrored: `HistoryFilterFields.pickaxe` + the
  History filter-bar "Changes containing… (-S)" input.
- **History filter parity batch 1** (task 1.13, additive `LogFilter`
  fields, all `Option` + `#[serde(default)]` so omitted = pre-1.13
  behaviour): `first_parent` (`--first-parent`; prunes non-first edges in
  the topo DAG build and is part of the topo-order cache key together with
  `exclude_refs`), `merge_mode: "all"|"merges"|"no_merges"` (`MergeMode`
  enum, `--merges`/`--no-merges`; post-cache parent-count predicate),
  `exclude_refs` (`^ref` roots hidden via revwalk `hide`; cache-keyed),
  `invert_grep`, `committer` (case-insensitive `Name <email>` substring),
  `author_date` (date bounds compare author time instead of committer
  time; remote post-filters client-side since git `--since`/`--until` are
  committer-clock), `regex_case_insensitive` (`-i` for the regex text
  search). The FE range input converts `A..B` → roots `[B]` + hide `[A]`
  and `A...B` → roots `[A,B]` + hide the merge base resolved via
  `repo_merge_base` on submit (`rangeBaseSha`, persisted). Inline regex
  validation in the popover is a JS `RegExp` heuristic — JS/Rust-regex
  syntax differ slightly, the backend remains the final arbiter.

### Frontend

- **BisectBanner** (`src/lib/components/bisect/`) — mounted in RepoView
  under the conflict banner. Inactive: "Bisect…" launcher → start form
  (bad prefills HEAD). Active: probe sha, remaining count, Good/Bad/Skip
  marks, Reset; on completion the bad tip gets "Show in history" (typed
  bus). Palette: `bisect.start` → `bisect-open-start` event.
- **Describe** line in the history commit-detail meta (lazy per
  selection, decorative failures swallowed).
- **RebasePlanner "Autosquash" button** (visible when a base is set) —
  replaces the plan rows with `autosquash_plan` output, summaries
  preserved by sha lookup.
- **RemotePanel "Branches" toggle per remote** — lists
  `remote_branches()` with per-branch Checkout (tracking local branch;
  hidden when already tracked) and Delete (push `:refs/heads/<name>`).

---

## M11 (cont.) — maintenance/sparse/LFS/archive, syntax highlighting, i18n

### Backend (`src-tauri/src/maintenance.rs`; sanitized CLI layer)

- **`repo_health(repo_id)`** → `RepoHealth` `{ git_size_bytes,
  worktree_size_bytes, loose_objects, packed_objects?, pack_files,
  has_commit_graph, commit_graph_bytes, packed_refs, last_gc? }` — pure fs
  walk (bounded depth 3). `last_gc` is the mtime of `<gitdir>/gc.log`
  (git writes it only on gc warnings) — null for cleanly maintained
  repos, not a true "last gc ran" timestamp.
- **`maintenance_run(repo_id, op)`** — op queue; `gc` (`git gc --auto`),
  `prune`, `commit_graph` (`git commit-graph write --reachable
  --split=replace` — revwalk acceleration; the Health panel surfaces a
  "none — write one" hint when absent), `pack_refs` (`--all --prune`),
  `count_objects` (parses `count-objects -v`).
- **`archive(repo_id, spec, format, destination)`** — `git archive`;
  formats `zip|tar|tar.gz`; metacharacter guard on spec/destination.
- **`sparse_info` / `sparse_apply(repo_id, patterns, add)`** — cone-mode
  `git sparse-checkout`; empty pattern list = `disable` (full checkout).
- **`lfs_status`** → `LfsStatus` `{ installed, version?, tracked_patterns }`
  (`git lfs version` probe + `filter=lfs` patterns from tracked
  `.gitattributes`); **`lfs_run(subcommand)`** — `pull|push|fetch|install`
  only (allowlist).
- **`clone_blobless(url, destination, depth?, run_id?)`** — `git clone
  --filter=blob:none` CLI path (libgit2 cannot filter-promote), run through
  the token-polled streaming runner: stderr progress lines stream as the
  same `clone-progress` events as `repo_clone` (parsed
  `Receiving objects`/`Resolving deltas` counts; byte counter carried when
  git prints one). Additive `run_id` (same role as `repo_clone`'s) echoes
  in every event and keys cancellation: `clone_cancel(run_id)` kills the
  CLI child and the command resolves with the shared `"cancelled"` error.
  A failed/cancelled clone removes the partial destination it created
  (a pre-existing empty dir keeps the dir, loses only git-created
  children).
- **Pickaxe budget**: `-S` page requests scan at most
  `LOG_CURSOR_SCAN_LIMIT` (100k) commits per page (~2.6 ms/commit measured
  on the bench fixture — `git log -S` is inherently expensive; the budget
  keeps huge repos responsive and the stream cancellable). On exhaustion a
  page returns the last examined commit as `next_cursor`, so the stream
  resumes in a fresh page — nothing beyond the budget is silently dropped.

### Frontend

- **RepoPanel** (PanelId `health`, label "Repo") — health facts grid +
  maintenance buttons + archive export (save-file picker) + sparse pattern
  editor + LFS section (install guidance when the binary is absent).
- **HistoryView commit context menu**: "Export archive…".
- **CloneDialog**: blobless (`--filter=blob:none`) checkbox.
- **Syntax highlighting** (`src/lib/diff/highlight.ts`, Shiki, lazy
  singleton + on-demand grammars): the virtualized render path never
  awaits — `cachedTokens` is synchronous; background parses bump a version
  counter (`onTokensLanded`) that repaints the visible window. Line cache
  keyed (scheme, lang, text), capped 20k entries, 800-char line cap,
  permanent plain-text degrade on any failure. Replaces word-level
  highlights for tokenized lines. `rowModel` gained a parallel
  `fileIndexes` array (row → owning file) — additive, no row shape change.
- **i18n groundwork** (`src/lib/i18n/`): `t(key, vars)` with `{placeholder}`
  interpolation, English catalog seeded (panels/actions/dialogs/toasts/
  states), fallback chain active→English→key, `setLocale` with unknown-
  locale guard. Applying more strings is mechanical; `Intl` keeps owning
  dates/numbers.
- **Benches** (`refs` group): `tag_list_500_commits` ≈ 1.75 ms,
  `describe_head` ≈ 3.7 ms, `log_pickaxe_substring` ≈ 1.3 s/500-commit
  full walk (budgeted as above).

## M12 — gap closure: safety, verification, infra gates

Additive contracts only; all commands take `repo_id` unless noted.

| Command | Args → Result | Notes |
| --- | --- | --- |
| `commit_signature` | `sha` → `CommitSignature` | `{signed, kind: "gpg"\|"ssh"\|null, valid: bool\|null, detail}`. Verified via `git verify-commit` (CLI route) so gpg/ssh-agent match terminal behavior; `valid: null` = signed but no key / no `gpg.ssh.allowedSignersFile`. |
| `branch_trash_list` | → `[BranchTrashEntry]` | Entries from `refs/mygitui/trash/*`, newest first: `{id, name, sha, deleted_at}`. `branch_delete` now snapshots the tip here before deleting. |
| `branch_trash_restore` | `id`, `new_name?` → `string` | Recreates the branch (optionally renamed) at the trashed sha; returns the branch name. Errors when the name exists and no `new_name`. Trash entries are cleaned by checkpoint GC (30d). |
| `worktree_prune` | → `u32` | `git worktree prune`; returns pruned count. `worktrees` now also lists the main worktree (`is_main: true`) and prune stale admin files itself. |
| `bisect_log` | → `[BisectLogEntry]` | `{mark, sha, at}` oldest first; also mirrored into `BisectState.log`. |
| `op_cancel` | `op_id` → `bool` | Best-effort cancel of a queued/running mutation. Queued → dropped; running → stops at the next cooperative checkpoint (long libgit2 ops check between steps). Returns false when already finished. |
| `cli_args_initial` | → `[string]` | argv captured at first launch (`mygitui <path>`), consumed once; second-launch args keep arriving via the `cli-args` event. |
| `opencode_detect` | → `OpencodeDetection` | `{installed, path, version, major}` — PATH × PATHEXT scan (never cached) + `opencode --version` (4s timeout, sanitized env). Binary discovery augments the process PATH with, in order: the login shell's PATH (`shell_env::shell_path`), the Windows registry PATH (user + machine, re-read fresh — a running daemon's environment is frozen at spawn), and well-known install dirs (npm/bun/cargo/homebrew/`~/.opencode/bin`/…). A GUI/daemon process's minimal frozen PATH alone misses exactly these installs. |
| `opencode_serve_status` | → `OpencodeServeState` | `{running, url, port, error, password?}` of the app-managed `opencode serve` child; reaps a child that exited. Starts nothing. `password` is the generated `OPENCODE_PASSWORD` of a running 2.x server (`null`/absent on 1.x) — and is always `null` in the answer to a remote Client (a non-`local` connection): that value opens the Host's opencode without the grant ladder, so a remote Client reaches the server only through the `ai.http` stream. |
| `opencode_serve_start` | → `OpencodeServeState` | Idempotent: returns the live server or spawns on a free 127.0.0.1 port (ready = TCP connect; ≤30s wait). The child runs from a neutral local directory — never the workspace: Windows RedirectionGuard (`ProcessRedirectionTrustPolicy`, inherited by children through e.g. an MSI in-app update or an OpenSSH session) refuses traversal through non-admin-created junctions/symlinks with ERROR_UNTRUSTED_MOUNT_POINT (448), and workspaces are addressed per request anyway (`location.directory` on 2.x, `x-opencode-directory` on 1.x, t3-style). At GUI startup a process with an inherited enforced policy relaunches once through the desktop shell before Tauri/single-instance starts (`redirection_guard`; temp-stamp loop guard, `MYGITUI_SKIP_RG_RELAUNCH` opts out). Candidates (`%SystemRoot%\System32`, `%SystemRoot%`, `C:\` on Windows; OS temp dir, `/` elsewhere) are tried in order and another is attempted only on that untrusted-mount refusal. Path resolution uses `canonicalize` when allowed and falls back to a component-wise `symlink_metadata` + `read_link` walk that resolves reparse points without traversing them (`reparse`, so it also works under RedirectionGuard): the spawned binary is the final resolved executable (npm `%dp0%`/pnpm `%~dp0` `.cmd`/`.bat` and Scoop `.shim` targets unwrapped), home/config/temp env roots (`HOME`/`USERPROFILE`/`APPDATA`/`LOCALAPPDATA`/`ALLUSERSPROFILE`/`TEMP`/`TMP`/`TMPDIR`, opencode-only `XDG_DATA_HOME`/`XDG_STATE_HOME`/`XDG_CACHE_HOME`, consistent `HOMEDRIVE`/`HOMEPATH`) and absolute Windows PATH entries pass resolved, and candidate scans resolve before statting — a last attempt retries the literal PATH hit; the final error explains the RedirectionGuard refusal (reopen from the Start menu/shortcut after an in-app update, plain local install/config path, or Attach mode). Older Clients may still send `cwd`/`force_cwd`; they are ignored. Non-1.x CLIs get a generated `OPENCODE_PASSWORD` (1.x carries none); a 2.x `server password <secret>` stdout line (secret at end-of-line) overwrites it as fallback — the announced secret is authoritative when the server ignored the env var. Spawn environment: the sanitized allowlist plus a PATH-only augmentation (binary's directory prepended over the login-shell PATH) — deliberately NOT the full login-shell overlay (`open_with`/`action_run` keep that): opencode children stay sanitized so profile-exported secrets are not re-admitted. Error copy names the fix ("not found on PATH — install opencode…"). |
| `opencode_serve_stop` | → `OpencodeServeState` | Kills (tree-kill on Windows) and reaps the managed server; no-op when none runs. |
| `detect_editors` | → `EditorApp[]` | Probes PATH + well-known install locations for common editors (VS Code family, Cursor, Windsurf, Zed, Sublime, Notepad++, JetBrains via Toolbox/standalone scans). `EditorApp = {id, name, path}`; the platform file manager (`id: "explorer"`) is always first. No subprocesses; not cached. |
| `open_with` | `repo_root`, `app_id`, `device_id?`, `remote_authority?` → `void` | Spawns the app id resolved through a fresh `detect_editors` probe (frontend-supplied paths are never spawned) with the repository root as the working folder; Notepad++ passes `-openFoldersAsWorkspace`, macOS goes through `open [-a <app>]`. With `device_id` (legacy Device) or additive `remote_authority` (paired Host: `[user@]host[:port]` or SSH alias derived from the Host record's endpoint) the path is remote-side: only the VS Code family spawns, with a single `--folder-uri vscode-remote://ssh-remote+<authority>/<percent-encoded path>` argument (NOT `--remote <authority> <path>` — current VS Code treats that path as local and the remote window fails with ``The "path" argument must be of type string. Received undefined``); other detected apps reject with a named error. Editor launches are Client-local (`LOCAL_ONLY_COMMANDS`, daemon `CLIENT_LOCAL_OPS`) — a browser Client reaching a Host daemon never spawns editors on the wrong machine. The FE disables detected apps with no SSH authority instead of launching locally against a `host://` URI. Environment: the sanitized allowlist (same as git spawns — GUI apps keep SYSTEMROOT/USERPROFILE/APPDATA/LOCALAPPDATA/PATH/HOME/TMP) overlaid with the resolved login-shell environment (see **Spawn environment** above — profile entries like nvm's PATH that a GUI launch misses; the overlay runs after the sanitize and degrades to the sanitized set when resolution fails). |
| `open_with_custom` | `repo_root`, `app_id`, `name`, `command` → `void` | Opens the repository root with a user-defined command. The frontend sends the full spec per launch (`app_id`/`name` are log context only); nothing is persisted backend-side. Same spawn environment as `open_with`; failures log a warning and reject. |
| `open_popout` | `label`, `query`, `title` → `void` | Creates (or focuses, when `label` exists) a popout webview window: `query` is the window's own `?panel=…&repo=…` URL query joined onto the app origin. Built Rust-side instead of via core `create-webview-window` so the main window's `additionalBrowserArgs` are copied — WebView2 rejects a second webview environment on the same user data folder (0x8007139F). 960×680 (min 420×300), splash background; created hidden and shown by the app's page-load hook at final size (the window-state plugin restores the saved geometry right after creation, and showing before that would visibly re-layout); the capability set covers `popout-*` labels. |
| `updater_relaunch` | → `void` | Exits and relaunches the process (`AppHandle::restart`) after an update install — on macOS/Linux the app keeps running until this is invoked; the invoke never resolves because the webview goes away first. |

Shape changes (additive, mirrored in `src/lib/ipc/types.ts`):
- `LogFilter.pickaxe_regex` — pickaxe `-G` (patch regex) alongside `-S`.
- `RepoHealth.fsck_dangling` / `fsck_samples` — filled from the `<gitdir>/mygitui/fsck.json` cache written by `maintenance_run(op: "fsck")` (the op parses `git fsck --no-progress --dangling` on both streams and caches count + up to 10 sample shas).
- `WorktreeInfo.is_main`; `MergetoolInfo.path` / `cmd` (mergetool.<tool> introspection).
- `CommitSignature`, `SignatureKind`, `BranchTrashEntry`, `BisectLogEntry` (new types).

Platform:
- Dynamic color: `os_accent_color` (Windows DWM registry accent → seed) + `mygitui.seed` localStorage override (palette: "Appearance: Set/Reset accent seed color…"); resolution order override → OS accent → baseline.
- opencode managed serve (M12): `opencode_detect` (PATH × PATHEXT scan, never cached — misses re-scan so fresh installs are found; `--version` probe → `{installed, path, version, major}`), `opencode_serve_status/start/stop` over the `OpenCodeServerRegistry` (one app-owned `opencode serve --hostname 127.0.0.1 --port <free>` child; ready = TCP connect succeeds; stdout `… listening on http://…` parsed when announced; `run()`'s `RunEvent::Exit` handler calls `registry.stop()` → `taskkill /T` tree-kill — Tauri does NOT drop managed state on exit, a registry `Drop` alone would not fire); the child runs from a neutral trusted directory (never the workspace — Windows untrusted-mount refusals on junctioned/redirected paths cannot break startup; neutral candidates are retried only on that refusal; GUI startup relaunches once through the desktop shell when RedirectionGuard was inherited, and path resolution falls back to a non-traversing reparse walk) and workspace roots travel per request (frontend `normalizeDirectory` → v2 `location.directory` / v1 `x-opencode-directory`; Host daemon AI jobs add `location.directory` to `POST /api/session`, mirroring that same normalization). Frontend resolution (`resolveOpencode`): `opencodeEnabled === false` → disabled (no probe, no spawn), else `opencodeMode` — managed (default; attach when a legacy manual `opencodeUrl` exists and no mode is set) → provider asks the registry for the URL and lazily starts the server; attach keeps strict autodiscovery (manual URL → `127.0.0.1:4096`, either generation; a 401/403 counts as `unauthorized` only with a JSON body, otherwise the candidate is skipped). Both server generations are supported (t3-style probe routing: `/api/info` JSON `{version, pid}` → v2 via `@opencode/client` temp-session prompt + `/api/event` wait with ask-then-reject tool permissions, 3-min generation timeout with session interrupt, and session removal afterwards; `model.list` + bounded `provider.list` catalog; `/global/health` JSON `{healthy, version}` → v1 via `@opencode-ai/sdk` sync prompt with per-repo reused sessions). Outside Tauri managed degrades to attach.
- AI startup probe: the `AiStore` singleton runs `supervisor.checkAll()` once at construction (real app only, not tests/browser) — the health chip reflects reality immediately; managed mode spawns the server through that probe. Fallback gating is total when `allowFallback === false`: `ensureReady` never probes or calls the alternate backend, `checkAll`/retry loops never probe it (no stray managed-server spawns or API calls), agentic runs refuse outright unless OpenCode is the preferred backend (single-shot then serves on the preferred backend), and the AI settings auto-load of model lists covers only backends the configuration may use (manual per-section refresh remains available).
- opencode SSE: `subscribeOpencodeEvents` resolves the auth password once and uses it for both strict discovery and the stream — `GET /event` (1.x) or `/api/event` (2.x) (fetch-based, basic-auth with the managed 2.x password when managed) and feeds the supervisor's `noteTransportEvent` — transport liveness refreshes `lastCheck`; a down backend re-probes instead of trusting the stream. Retry stays with the supervisor. The base URL resolves through the provider's `connection()` so managed-mode random ports work.
- Deep links: `mygitui://open?path=<abs>` — `tauri-plugin-deep-link`, schemes in `tauri.conf.json`, frontend router `src/lib/entry/deeplink.ts` (same open-repo-tab path as `cli-args`).
- First-launch argv: `CliArgs` state captured in `run()`, served by `cli_args_initial`.
- Updater: release workflow overlays `plugins.updater` (pubkey + GitHub latest.json endpoint) only when the `TAURI_UPDATER_PUBKEY` secret exists; signing env vars always wired (`TAURI_SIGNING_PRIVATE_KEY[_PASSWORD]`).
- Nightly: criterion `--baseline nightly` compare (fails on regression) + `examples/soak.rs` real RSS soak (250MB gate, monotonic-growth detector, `SOAK_MINUTES`).
- Fixtures: `signed` (ssh-keygen + `gpg.format=ssh` signed commits + allowed_signers), `detached` (detached HEAD mid-history), `files-100k` (`--files N` scale knob).

Quality gates:
- `prop_tests.rs`: proptest roundtrips — hunk-apply selection and checkpoint restore over randomized worktree states.
- Benches added: `cold/open_plus_status`, `diff/synthetic_10k_hunks`, `search/log_filter_regex_page`, `history/file_history_page`, `bisect/mark_step`.
- Playwright smoke (SPA-level, mocked `__TAURI_INTERNALS__`): app boot → open repo → stage → commit dialog.

## Additive wire changes — state-machine wave (2026-11)

Registry: `docs/state-machines.md`. These extend the wire additively; no
existing field changed meaning.

- **`ActionOutput.outcome`** (`action-output` done events, local and
  remote runners) — `ActionRunOutcome` enum `completed | cancelled |
  failed`, `null` on non-final events. Cancelled runs no longer classify
  as "failed" (both used to be `exit_code: Some(-1)`).
- **`repo_clone(url, destination, depth?, run_id?)`** — new optional
  FE-minted correlation argument, echoed in every `clone-progress` event's
  `run_id` (`CloneProgress` gained `run_id: Option<String>`). `run_id` is
  the strict multi-clone discriminator (URLs repeat; run ids do not —
  sequential same-URL clones from different windows can no longer
  cross-match); `null` keeps URL-keyed matching for callers predating the
  argument. The `clone-progress` payload is `{url, received, total,
  objects, run_id}`; the blobless CLI path emits the same events (parsed
  from its stderr progress — see the `clone_blobless` row).
- **`clone_cancel(run_id)` → `boolean`** (clone lane, off the op queue —
  no repository exists yet, so `op_cancel` cannot reach a clone): flips
  the run's registered cancel token; `true` when a live clone was
  signalled. The git2 lane polls it in the transfer-progress callback
  (returning `false` aborts the transfer); the blobless CLI lane polls it
  in the streaming wait (kills the child). Either way the clone command
  resolves with the shared `"cancelled"` error and the partial
  destination the clone created is removed. Unknown/finished run ids are
  `false`, never an error (mirrors `action_cancel`).
- **`DeviceProfile.auto_connect`** (`devices.json` + `device_add` /
  `device_update` input, `DeviceInput.auto_connect: Option<bool>`, `None` =
  off) — opt-in per-device connect-at-launch. `#[serde(default)]` keeps
  pre-field store files parsing (the whole-file load is all-or-nothing; a
  required field would silently wipe every saved device). The FE runs a
  background connect loop for flagged devices once the launch registry
  load lands (backend backoff schedule 1/2/5/10 s cap 30 s; cancelled by a
  manual disconnect, device removal, or an auth/host-key prompt — the user
  owns the connect then). The backend watchdog's own reconnect still owns
  sessions that drop after connecting.
- **`DeviceProfile.poll_secs`** — per-device repo-change poll interval
  (seconds) consumed by the remote poller. Clamped to 2–300 on write
  (`sanitize_profile`) and read (`DeviceStore` load): a sub-2s interval
  would hammer the SSH session, and a typo'd day-scale value would leave
  the tab silently stale. `#[serde(default)]` (default = `DEFAULT_POLL_SECS`
  = 5) keeps pre-field store files parsing instead of wiping them;
  `DeviceInput.poll_secs: Option<u32>` (`None` = default) round-trips
  through `device_add` / `device_update`, and `remote_repo_open` starts the
  poller with the persisted value.
- **`DeviceProfile.color`** — custom color for the device's remote (cloud)
  icon in the repository tab header row (`TabStrip`), as `#rrggbb`;
  `None` = follow the theme tint. Normalized on write (`sanitize_profile`)
  and read (store load) by `normalize_device_color`: `#rgb` expands,
  case/whitespace canonicalize, anything else drops to `None` so a broken
  style value can never reach the strip. `#[serde(default)]` keeps
  pre-field store files parsing with the theme default instead of wiping
  them; `DeviceInput.color: Option<String>` (`None` = theme) round-trips
  through `device_add` / `device_update` (the add/edit dialog and the
  device-detail quick picker are the FE writers; `deviceInputFromProfile`
  carries it so unrelated saves don't clear it). The tab row and repo
  header print no device text: a remote tab's tooltip/accessible name and
  context menu spell out `<name> (<user>@<host>:<port>) — <status>` over
  the `ssh://` root on demand, the repo header's info-button popover
  carries the same identity (`Device:` + `user@host:port` + root; the
  `ssh://` authority is the device id, never a host — the profile lookup
  replaces the old authority parse, which remains the unknown-device
  fallback), and the status-bar footer persistently names the active
  repo's device as a `<name> · <host/IP>` chip beside its connection
  status word.
- **Remote-device status re-sync at launch (FE)** — `remoteDevices.load()`
  now lands before session restore starts dialing, and re-runs once
  restore settles; a `device-status` event for a device the list doesn't
  know yet schedules a debounced `device_list` re-sync instead of being
  dropped (the backend only emits on change, so a dropped event pinned a
  stale "disconnected" chip until the next reload). No wire shape changed.

## Diagnostics (file log + report)

Logic: `src-tauri/src/diagnostics.rs` (tests inline).

**File logging**: the tracing subscriber (built in `setup`, where the app
handle can resolve the app data dir) layers a rotating file sink next to
the stderr layer: plain formatted lines (targets kept) to
`<app-data>/logs/mygitui.log` — the same app-data root the remote device
store persists under — rotated on write at 5 MiB into `mygitui.log.1`
(replacing the previous generation, so at most current + one previous
exist). Both layers share ONE env filter (`RUST_LOG` wins, `info` by
default). A log dir that cannot be opened disables the file layer for the
session instead of surfacing errors; the resolved path is pinned at init
and reported by `diagnostics_bundle`.

| Command | Args → Result | Notes |
| --- | --- | --- |
| `diagnostics_bundle` | `repo_id?: RepoId` → `DiagnosticsReport` | Support snapshot for bug reports. `DiagnosticsReport = { app_version, os, arch, repos: RepoDiagnostics[], pty_sessions, op_panics, remote_device_ids: string[], log_path, log_tail: string[] }`; `RepoDiagnostics = { repo_id, root, remote, device_id, watch_mode: "recommended" \| "poll" \| "dead" \| null, op_queue_depth }`. `repo_id` scopes `repos` to that repo (error when not open); absent → every open repo. There is no backend-side op-log ring (`EventSink` forwards `op-log` to the FE and keeps no history) — recent backend warnings/errors are covered by `log_tail` (last 50 lines, oldest first); `op_panics` counts ops caught panicking in the op queue since launch; `remote_device_ids` lists devices with a live pooled session. The tail read runs on the blocking pool (≤ 5 MiB file). New types: `DiagnosticsReport`, `RepoDiagnostics` (ts-rs). |

## Commands (workspace files — file browser / viewer / editor)

Workdir filesystem operations backing the Files panel, the file
viewer/editor, and quick-open. Logic: `src-tauri/src/workspace.rs`; tests:
`workspace_tests.rs`. Every `path` argument is workdir-relative with
forward slashes and validated (absolute forms, `..` components, Windows
prefixes, and anything escaping the root reject). Mutating commands run on
the per-repo op queue (serialized, generation-bumping — the watcher-driven
`repo-changed` → `refreshStatus` pipeline refreshes the UI for free) and
refuse paths inside `.git`; `repo_delete_entry` additionally refuses
submodule checkouts (dirs with their own `.git`) and snapshots a
checkpoint BEFORE deleting (undoable from the Undo panel, same ordering
rule as discard/repo_clean).

| Command | Args | Returns | Notes |
|---|---|---|---|
| `repo_read_file` | `repo_id, path` | raw bytes (`tauri::ipc::Response` — the webview receives an `ArrayBuffer`, not a JSON number array) | Raw bytes of one workdir file; backs the conflict editor's marker preview and file/workspace previews. Path validated like every workspace command; a missing file resolves to empty content ("no preview written"); a non-regular file rejects; files above the 32 MiB preview cap reject instead of freezing the bridge. On the Host-daemon lane a whole read above the 8 MiB single-response budget rejects with error code `too_large`; the FE then assembles the same content (≤ the cap) from `repo_read_range` chunks. |
| `repo_list_dir` | `repo_id, path, include_ignored: bool` | `DirListing` | One directory level. Bounded (`ignore::WalkBuilder` max_depth 1), gitignore-aware (`.gitignore` chain + `.git/info/exclude` + global excludes; the `include_ignored` toggle turns every filter off), dirs-first natural sort, `.git` never listed. Directories that are gitlink entries in the index surface as `kind: "submodule"`. Capped at 5000 entries with `truncated: true` (error-free truncation). |
| `repo_stat_file` | `repo_id, path` | `FileMeta` | Size, content classification (ADR 0020: the shared content-first `FileKind` classifier — magic bytes first, then content sniffers, extension as hint only; see the ADR 0020 section), `readonly`, `mtime_ms` (epoch millis), `mime`, and for symlinks `link_target` + `target_path` (set only when the whole chain resolves inside the workdir) — the FE decides how to open a file before transferring bytes, and the editor's save compares mtimes. |
| `repo_write_file` | `repo_id, path, content_b64: string (base64), expected_mtime: number \| null` | `FileMeta` | The editor's save. `content_b64` is base64 (STANDARD, with padding): the FE encodes the bytes once and the bridge carries a compact string instead of a JSON number array (~7-8 bytes per byte of file). `expected_mtime` guard: when set, it must equal the file's current mtime (or the file must be missing with `0` = create), otherwise a "changed on disk" conflict error rejects the write and the FE offers reload/overwrite. Writes are atomic (temp file + rename in the same dir), parent dirs created on demand. `null` overwrites unconditionally (tooling only — the editor always sends an mtime). |
| `repo_create_entry` | `repo_id, path, kind: "file"\|"dir"` | `void` | Creates with parent dirs; errors when the path exists. |
| `repo_rename_entry` | `repo_id, path, new_path` | `void` | Renames/moves within the worktree; errors when source is missing or target exists. |
| `repo_delete_entry` | `repo_id, path` | `CheckpointInfo` | Checkpoint first (reason `delete <path>`), then remove — file or directory tree. |
| `repo_file_index` | `repo_id` | `FileIndex` | Flat gitignore-respecting parallel walk of the workdir for quick-open (Ctrl+P); `.git` skipped; capped at 50k entries with `truncated: true`. Sizes are not collected (paths only). |
| `repo_search` | `repo_id, search_id, query: SearchQuery` | `SearchResponse` | Repository-wide text search behind the Search panel (Ctrl+Shift+F). One-shot, bounded and cancellable: local lane runs a gitignore-aware parallel worktree walk (`ignore`) + Rust `regex`; legacy Device lane runs `git grep -n -z -I --untracked` as a pre-filter (Rust regex translated to POSIX ERE — ASCII class semantics; lookaround/Unicode-property/`(?x)` patterns reject) and maps candidate lines through the same Rust matcher, which decides matches and ranges; paired-Host lane dispatches the same body in the daemon off the frame loop. Local/daemon lanes skip files >2 MiB and binaries (NUL sniff); the legacy lane relies on `git grep -I` for binaries (no size filter) but applies the same caps while parsing. Caps 200 matches/file and 5000 total (`truncated`, also set when a walk/parse tail is unreadable), returns natural-sorted repo-relative paths, previews cropped to 240 UTF-16 units (ellipses included) with match ranges/`column`/`length` for open-at-match. `search_id` keys cancellation; superseded requests yield partial results with `cancelled: true` (the legacy lane cannot interrupt the remote `git grep` itself, but never starts an already-cancelled exec and returns its parsed results flagged). Empty pattern returns an empty response; invalid regex/include/exclude rejects on every lane (glob brace alternation expands to separate pathspecs on the legacy lane). |
| `repo_search_cancel` | `repo_id, search_id` | `bool` | Best-effort cancellation of an in-flight `repo_search`; `true` when a live token was found. FE sends a fresh `search_id` per request and cancels the previous one on debounce supersede/clear/unmount. |

```
DirEntryKind   = "file" | "dir" | "symlink" | "submodule"
DirEntryInfo   = { name, path, kind: DirEntryKind, size: number | null }
DirListing     = { path, entries: DirEntryInfo[], truncated: bool }
FileKind       = "text" | "markdown" | "image" | "svg" | "pdf" | "audio" | "video"
                 | "font" | "archive" | "symlink" | "binary" | "other"   (ADR 0020)
FileMeta       = { path, size, kind: FileKind, readonly: bool, mtime_ms,
                   mime?: string | null, link_target?: string | null,
                   target_path?: string | null }
FileIndexEntry = { path, is_dir, size: number | null }   // size always null in V1
FileIndex      = { entries: FileIndexEntry[], truncated: bool }
NewEntryKind   = "file" | "dir"
SearchQuery    = { pattern, case_sensitive, whole_word, regex, include: string[], exclude: string[] }
SearchRange    = { start, end }                 // UTF-16 offsets relative to preview text
SearchLineMatch = { line, text, ranges: SearchRange[], column, length }
SearchFileResult = { path, matches: SearchLineMatch[], match_count }   // match_count = occurrences in file incl. cropped-out (sums to total_matches)
SearchResponse = { files: SearchFileResult[], total_matches, scanned_files, truncated, cancelled }
```

Frontend (FE contracts): FilesPanel + FileWorkspace lazily imported as the
`files` panel / center workspace; SearchPanel lazily imported as the
`search` panel (Ctrl+Shift+F), persisting recent queries and its
toggles/include/exclude fields locally (`searchPrefs`). Opening a file emits the typed UI event
`files-open-path` (detail `{ repoId, path, line?, column?, length? }`)
handled by RepoView; the optional 1-based line + 0-based UTF-16
column/length reveal the match in the editor (selection/scroll/focus).
Quick-open (`files.quickOpen`, Ctrl+P) opens the same event without a
location. TS wrappers live in `src/lib/ipc/client.ts`; types regenerate
via `npm run gen:types`.

---

## Commands (file transfers — repo copy/import/export + inter-host relay)

Streaming file/directory copies backing Files panel copy/paste (logic:
`src-tauri/src/file_transfer.rs`). All lanes stream throttled
`file-transfer-progress` events (`FileTransferProgress`, ts-rs generated)
and register cancel tokens by `transfer_id` (`file_transfer_cancel` →
`bool`; the FE cancel routes Host-daemon → Client-process → Local-daemon
in that order). `FileTransferProgress` carries the additive
`dest_dir` (repo-relative for repo destinations, `""` = root; absolute
for machine-folder exports) and `created_paths` (planned
post-conflict-resolution destination entries, populated from the
transferring phase on) — the Files view renders pending destination
rows from them while bytes land. `FileTransferResult` =
`{ created_paths: string[], cancelled: bool }`; `ConflictPolicy` =
`"rename" | "overwrite" | "skip"` (rename rule: `a.txt` → `a copy.txt`,
directories never split: `v1.0` → `v1.0 copy`).

| Command | Args | Returns | Notes |
|---|---|---|---|
| `repo_copy_entries` | `source_repo_id, source_paths, dest_repo_id, dest_dir, transfer_id, conflict_policy` | `FileTransferResult` | within/between repos on one daemon (local↔local, SFTP lanes for remote ends); `dest_dir` repo-relative |
| `repo_import_entries` | `repo_id, sources, dest_dir, transfer_id, conflict_policy` | `FileTransferResult` | `sources` are absolute paths on the machine running the command; `dest_dir` repo-relative |
| `repo_export_entries` | `repo_id, paths, dest_dir, transfer_id, conflict_policy` | `FileTransferResult` | `paths` repo-relative; `dest_dir` absolute on the command's machine |
| `repo_check_transfer_conflicts` | `repo_id?, dest_dir, names, absolute_dest_dir?` | `string[]` | conflicting destination names only; `absolute_dest_dir` checks a machine folder without opening a repo (conflict policy must run on the machine that will write) |
| `file_transfer_cancel` | `transfer_id` | `bool` | cooperative: the running lane stops at the next chunk/file boundary and cleans up partial outputs |
| `file_transfer_set_paused` | `transfer_id, paused: bool` | `bool` | ADR 0011: parks/resumes the engine byte loops between chunks (partial output retained while paused); registered in the Client process and, for daemon-owned transfers, via the daemon's `file_transfer_set_paused` op arm |
| `staging_cleanup_dir` | `path` | `void` | Client-local: removes one `mygitui-paste-*` staging dir under the OS temp dir; refuses any other path |
| `host_relay_export` | `host_id, source_paths, dest_dir, transfer_id, conflict_policy, skip_git?, event_repo_id?, event_dest_dir?, event_created_paths?, event_direction?, pct_offset?, pct_scale?, emit_terminal?` | `FileTransferResult` (absolute Client `created_paths`) | **Client-local** (`LOCAL_ONLY_COMMANDS` + daemon `CLIENT_LOCAL_OPS` — never proxied): the Client process streams absolute Host paths to a Client-local dir over the Host file relay (below). The `event_*`/`pct_*`/`emit_terminal` shaping opts re-address/scale progress for two-leg staged pastes (see `transform_relay_event`, `host_commands.rs`) |
| `host_relay_import` | `host_id, sources, dest_abs_dir, dest_dir_rel, transfer_id, conflict_policy, event_*…` (same shaping opts) | `FileTransferResult` (`created_paths` repo-relative under `dest_dir_rel`) | Client-local relay import into a paired Host's absolute directory. Both relay commands reject honestly when the Host daemon lacks the `host.fileRelay.v1` capability ("update the app on that Host") and when invoked from a browser Client (no Client filesystem to stage through) |

**Host file relay** (capability `host.fileRelay.v1`, sessionless daemon
ops — paired-Client trusted, same class as `host.listDir`): `host.scanPaths`
`{paths, skipGit}` → recursive manifest `{path, isDir, size, mode?}[]`
(.git skipped on request, symlink-to-file followed, 50k-entry cap);
`host.readFileChunk` `{path, offset, length}` → `{dataB64, totalBytes}`
(1 MiB/op cap); `host.writeFileChunk` `{path, offset, dataB64,
createParents, truncate, mode?}` → `{}` (offset write; partial files
cleaned up by the engine on cancel/error); `host.removePath` `{path,
recursive}` → `{removed}` (refuses roots and `.git` paths). Cross-machine
pastes stage through a Client temp dir: leg A (device SFTP export / Host
relay export) scales 0–50% of the one destination transfer, leg B
50–100%; local in-place sources skip staging (single full-range leg).
Same-machine transfers never use the relay — they run on the one daemon
that holds both ends.

---

## Commands (machine files — dual-pane multi-machine file manager, ADR 0011)

Arbitrary-absolute-path filesystem operations backing the Machine files screen (`src/lib/machines/*`, `src-tauri/src/machine_files.rs`). Three lanes share one FE surface (`MachineRef` = `{kind:"local"}` / `{kind:"host",hostId}` / `{kind:"device",deviceId}`): Local + legacy Device run as **Client-process Tauri commands** (`machine_*`, target payload `{kind:"local"}` / `{kind:"device",deviceId}`; Device paths are absolute POSIX, lexically normalized); paired Hosts run as **sessionless daemon ops** (below). Browser Clients get Host panes only — Local/Device lanes and cross-Machine staging are desktop-only and labelled as such in the UI. Paths are opaque per-Machine strings (target-OS separators); paths are absolute-only and lexically normalized (`.`/`..` resolved, never above the root) — the whole filesystem is browsable on every lane (pane Home/Up/breadcrumb navigation reaches the filesystem root: `/`, drive roots, UNC shares). Recursive FE walks (search, verify) cap depth (64) and entries and dedupe enqueued paths, so symlinked-dir loops fail fast with a partial-result note instead of expanding forever; copy orchestration failures are recorded as failed entries (never thrown past the pane) and post-transfer pane reloads are generation-guarded so they cannot clobber a newer navigation. Transfer engines write `.<name>.mygitui-partial-<size>-<mtime_ms>` temp siblings beside each destination and rename into place on completion (ADR 0011): explicit cancel deletes the partial, pause/error/process-death retains it, and a retry with the same source size+mtime resumes from its length; listings and copy planners filter partial names out. Listings are uncapped (the UI virtualizes); reads cap at 32 MiB. (`truncated` stays in the wire shape for compatibility and is always false.) Mutations refuse the filesystem root; Checkout-specific protections (`.git` internals, checkpoint-backed delete) are Client-enforced via known Checkout roots, and repo delete routing reuses `repo_delete_entry` when the path is inside an open Checkout.

| Command | Args | Returns | Notes |
|---|---|---|---|
| `machine_home_dir` | `target` | `string` | `""`/`"~"` list resolution target (`$HOME`/`%USERPROFILE%` local; cached SSH `$HOME` device) |
| `machine_list_dir` | `target, path` | `MachineDirListing` | One level; dirs-first; entries carry size/mtime/mode/owner/group/link_target/readonly (symlinks reported, not followed) |
| `machine_stat` | `target, path` | `MachineEntryInfo` | `symlink_metadata` semantics (link itself stat'd) |
| `machine_read_file` | `target, path` | raw bytes | Editor/preview reads; regular files only, 32 MiB cap |
| `machine_read_range` | `target, path, offset: u64, length (≤ 4 MiB, clamped)` | raw bytes | Bounded slice of a Machine file at any offset (the hex fallback's page unit and the only read for over-cap content); empty at/past EOF. On the Host lane the same bytes come from the sessionless `host.readFileChunk` op (≤ 1 MiB a call) |
| `machine_write_file` | `target, path, content_b64, expected_mtime_ms: number\|null, mode: number\|null` | `MachineEntryInfo` | Atomic temp-sibling + rename; mtime guard (`0` = create-only, `null` = unconditional); mode preserved/applied where supported |
| `machine_create_entry` | `target, path, kind: "file"\|"dir"` | `void` | Parents created; existing path errors |
| `machine_rename_entry` | `target, path, new_path, overwrite: bool` | `void` | Folder destinations never overwritten; cross-filesystem errors surface (Client falls back to copy+delete) |
| `machine_delete_entry` | `target, path, recursive: bool` | `void` | Symlinks unlink themselves; non-empty folders require `recursive` |
| `machine_hash_file` | `target, path` | `string` (hex) | Streaming SHA-256 (Client-side verification after staged copies) |
| `machine_chmod` | `target, path, mode: number, recursive: bool` | `number` | POSIX modes (Unix local/daemon; SFTP `set_metadata` with preserved type bits on Device); Windows applies the read-only bit only. Symlinks skipped when recursive |
| `machine_set_readonly` | `target, path, readonly: bool, recursive: bool` | `number` | All platforms |
| `machine_acl_list` / `machine_acl_apply` / `machine_acl_remove` | `target, path[, principal, rights, deny, recursive]` | `MachineAclEntry[]` / `number` | Windows `icacls` lanes; POSIX Devices refuse with a labelled error |
| `machine_copy_local` / `machine_upload_to_device` / `machine_download_from_device` / `machine_copy_device_to_device` | absolute sources/dest dirs + `transfer_id, conflict_policy, repo_id, direction` (device copy: src/dst device ids + absolute paths) | `FileTransferResult` | Path-based adapters over the transfer engines above (Device lanes run with remote root `/`); progress/cancel/pause per the transfer sections. Host legs use `host_relay_export`/`host_relay_import` (absolute paths) |
| `machine_archive_create` / `machine_archive_extract` / `machine_archive_list` | local absolute sources/archive/dest + `transfer_id, repo_id` (create adds `format: "zip"\|"tar"\|"tar.gz"`) | `FileTransferResult` / `MachineArchiveEntry[]` | Client-local archive engine (zip/tar/flate2; `zip`/`tar`/`flate2` promoted to direct deps). Extract is safety-checked per entry (traversal/absolute/link-escape entries collected as errors, nothing written outside the destination); progress + pause/cancel via the transfer registry. Remote Machines stage through Client temp via the copy lanes (`$lib/machines/client`) |

**Daemon ops** (capability `host.machineFiles.v1`, sessionless — paired trust class like `host.fileRelay.v1`): `host.machineHomeDir` → `{path}`; `host.machineListDir`/`host.machineStat` → the `Machine*` DTOs above (serde shapes); `host.machineCreateEntry` `{path, kind}`; `host.machineRename` `{path, newPath, overwrite}`; `host.machineDelete` `{path, recursive}` (refuses `.git` basenames, like `host.removePath`); `host.machineCommitWrite` `{tempPath, destPath, expectedMtimeMs, mode}` → stat DTO (editor atomic landing for chunk-written temp files: mtime guard + rename-replace + mode); `host.machineHash` → `{sha256}`; `host.machineChmod`/`host.machineSetReadonly` → `{changed}`; `host.machineAclList`/`host.machineAclApply`/`host.machineAclRemove` (Windows daemons; other OSes error labelled). Read-only ops (`machineHomeDir/ListDir/Stat/Hash`) are exempt in `is_mutating_op`; mutating ops are sessionless but refuse **Observer-only** Clients (attached as Observer in some Session and Driver in none) via the dispatch pre-check — no-Session paired Clients keep the relay-style trust. Older daemons without the capability degrade to an explicit "update the Host" error, never a raw unknown-op. Editor reads on Hosts chunk-loop the existing `host.readFileChunk` (1 MiB/op); writes chunk into a temp sibling via `host.writeFileChunk` and land via `host.machineCommitWrite`.

---

## Commands (Android mini menu — desktop-local ADB)

Native mini-mode backend (`src-tauri/src/adb.rs`): the footer Android menu's daemon/device operations against **this machine's** adb server + attached Android targets. All twelve commands are **Client-local** (`adb_*` prefix in `LOCAL_ONLY_COMMANDS` — never proxied to a daemon, unavailable to browser Clients). Two lanes: wire host queries (`host:version`/`host:devices-l`/`host:connect`/`host:kill` over TCP — no process spawn, no autostart side effect, so a stopped daemon never reads as running) and CLI argv (never a shell; timeout-bounded, output-capped) for what the wire cannot express. Serials/addresses/pairing codes are validated before use (serial charset, `host[:port]`, exactly 6 digits). Every mutating op records a history entry (ring cap 50: `{label, response, duration_ms, failed}`); logcat and install-&-launch deliberately run FE-side through the M4 action runner, not here. Payload types are ts-rs single-sourced (`gen/Adb{Snapshot,Target,DeviceState,Transport,CommandResult,HistoryEntry}.ts`).

| Command | Args | Returns | Notes |
|---|---|---|---|
| `adb_snapshot` | — | `AdbSnapshot` | `{available, adb_path, endpoint, daemon_running, latency_ms, devices, scrcpy_running}`; devices-l round-trip times the latency; getprop metadata cached per serial (cold misses enrich ≤4 parallel shells/snapshot) |
| `adb_history` | — | `AdbHistoryEntry[]` | recorded ops, oldest first |
| `adb_daemon_start` | — | `AdbCommandResult` | CLI `start-server` (10 s) |
| `adb_daemon_restart` | — | `AdbCommandResult` | `host:kill` then start-server, sequentially; two history entries |
| `adb_daemon_kill` | — | `AdbCommandResult` | wire `host:kill`; no-op success when already stopped |
| `adb_connect` | `address` | `AdbCommandResult` | wire `host:connect:<address>`; `failed` reply text = failed |
| `adb_pair` | `address, code` | `AdbCommandResult` | CLI `adb pair` (20 s; SPAKE/TLS is CLI-only) |
| `adb_tcpip` | `serial` | `AdbCommandResult` | CLI `tcpip 5555` |
| `adb_reboot` | `serial` | `AdbCommandResult` | CLI `reboot` (the wire service hangs up as the device drops) |
| `adb_prompt_rsa` | `serial` | `AdbCommandResult` | CLI `shell getprop ro.build.version.sdk`; an `unauthorized` failure IS the prompt being triggered |
| `adb_scrcpy_start` | `serial` | `AdbCommandResult` | detached `scrcpy -s <serial> --video-bit-rate 8M --max-fps 60 --stay-awake`, tracked by serial backend-side; missing binary errors with an install hint |
| `adb_scrcpy_stop` | `serial` | `AdbCommandResult` | kills the tracked child |

---

## Commands (remote devices — SSH projects)

Remote (SSH) device registry, connection lifecycle, prompt answering,
remote filesystem browsing, and the remote twin of `repo_open`. The remote
machine is the source of truth: every read/write and git command executes
on the device; nothing is synced locally. Logic:
`src-tauri/src/remote/` (`commands.rs` device CRUD/prompts/browse,
`transport.rs` russh session pool, `engine.rs` git-over-SSH,
`workspace.rs` SFTP, `term.rs` remote shell, `actions.rs` remote action
runs, `polling.rs` change polling). Secrets live only in the OS keyring;
host keys are TOFU-pinned (`<app-data>/remote/known-hosts.json`) and a
changed key blocks the connection until explicitly re-confirmed. Every
interpolated path/ref passes the unit-tested POSIX quoting helper
(`remote/quoting.rs`). Auth: password or key file (+passphrase).
Every SSH exec lane errors when the channel ends without an exit
status or by signal — a server that never reports one fails the
command instead of passing as exit 0.

| Command | Args | Returns | Notes |
|---|---|---|---|
| `device_list` | — | `DeviceInfo[]` | registered devices + live status |
| `device_add` | `input: DeviceInput` | `DeviceInfo` | registers; secrets write-once into the keyring |
| `device_update` | `input: DeviceInput` (`input.id` selects) | `DeviceInfo` | `None` secrets = leave stored ones |
| `device_remove` | `device_id` | `void` | drops session, deletes profile + keyring secrets |
| `device_connect` | `device_id` | `DeviceStatus` | dials + auths; surfacing host-key/auth prompts as events |
| `device_disconnect` | `device_id` | `void` | idle; ops reconnect on demand |
| `device_status` | `device_id` | `DeviceStatus` | one-shot status probe (`"disconnected" \| "connecting" \| "connected"`) |
| `device_perf_sample` | `device_id, path?` | `HostResources` | footer perf for legacy Devices: one bounded SSH exec (`/proc/stat` 1 s CPU delta or macOS `top`, `/proc/meminfo`/`vm_stat`, `df` for the checkout volume) parsed into the same typed `HostResources` shape as the daemon `host.resources` op (ts-rs: `gen/HostResources.ts`); pressure graded by the daemon's pure graders with prev level `None` (no PSI/hysteresis on this lane); a failed probe errors — never fabricated numbers |
| `device_test` | `input: DeviceInput` | `string` (probe output) | Test-connection button; nothing persisted (unsaved ids clean their keyring entries up) |
| `device_hostkey_respond` | `request_id, accept: bool` | `void` | answers a `hostkey-request` |
| `device_auth_respond` | `request_id, password?, store: bool` | `void` | answers a `device-auth-request` |
| `device_forget_host_key` | `device_id` | `bool` | unpins the host key (next connect re-prompts) |
| `device_host_key` | `device_id` | `KnownHostKey \| null` | the pinned key for the detail view |
| `device_browse_dir` | `device_id, path` (`""`/`"~"` = home) | `DirListing` | SFTP listing; entries carry absolute POSIX paths |
| `device_clone_checkout` | `device_id, url, destination, repository_key?, files?[{path, contentB64}]` | `{path, adopted, relayed, relaySkipped, relayError}` | clone-on-target onto a legacy Device: SSH-exec `git clone` (adopt/refuse classification mirrors `host.cloneCheckout`), env relay over SFTP under the same caps; no progress/cancel in this lane |
| `device_scan_repos` | `device_id, root?` (default home) | `DeviceRepoCandidate[]` | depth-limited `.git` scan, dependency/build dirs skipped, capped 200 |
| `remote_repo_open` | `device_id, path` | `RepoInfo` (`device_id` set) | opens the remote repo as a project tab; starts the poller at the device's `poll_secs` |
| `remote_poll_set_paused` | `paused: bool` | `void` | pause/resume every remote repo poller (FE mirrors `visibilitychange` — polling is "paused when tab hidden") |
| `rshell_create` | `repo_id, rows?, cols?` | `session_id: string` | remote shell over a pty'd exec channel (remote project required); the shell starts in the repo root on the device (the channel execs `cd <root> && exec "${SHELL:-/bin/sh}"` after the pty request instead of a plain shell request) |
| `rshell_write` | `session_id, data: string` | `void` | keystrokes/paste to the remote shell |
| `rshell_resize` | `session_id, rows: u16, cols: u16` | `void` | pty window-change |
| `rshell_kill` | `session_id` | `void` | closes the channel (remote shell dies) |

`DeviceInfo = { profile: DeviceProfile, status: DeviceStatus }`,
`DeviceStatus = "disconnected" | "connecting" | "connected"` (typed enum
end to end — the Rust `DeviceStatus` serializes snake_case, so the wire
values are unchanged),
`DeviceRepoCandidate = { path, name }` — ts-rs generated to
`src/lib/ipc/gen/`, re-exported by `src/lib/ipc/types.ts`.

Remote repos share the local command surface (`repo_*`, M2–M4, workspace
files, `action_run`) — commands dispatch per-handle to the remote engine
over the same DTO types (`RepoInfo.device_id` marks a remote project).
Filesystem-scan commands run on the device too: `project_detect` takes one
bounded `find` snapshot over exec plus manifest reads over SFTP and feeds
the same detectors as local repos (`remote/projects.rs`), and
`maintenance_run` covers the same op set (`gc`, `prune`, `commit_graph`,
`pack_refs`, `count_objects`, `fsck`) with matching summaries.
Remote network ops report `NetStats` from git's final transfer-progress
line (the CLI prints no end-of-transfer summary). Raw output streams
(`action-output`, op-log passthrough) redact credential-prompt-ish lines
backend-side before emission.

## Events (remote devices)

| Event | Payload | Meaning |
|---|---|---|
| `device-status` | `{ device_id, status: "disconnected" \| "connecting" \| "connected" }` | connection transitions of one device (DeviceStatusEvent) |
| `hostkey-request` | `{ request_id, device_id, host, port, algo, fingerprint, status: "unknown" \| "changed", pinned_fingerprint: string \| null }` | TOFU prompt; answered via `device_hostkey_respond`; `changed` blocks until explicit re-confirm |
| `device-auth-request` | `{ request_id, device_id, kind: "device-password" \| "ssh-passphrase", prompt }` | missing credential prompt; answered via `device_auth_respond`; backend waits up to 120 s |

`rshell_*` sessions reuse the local `pty-output` / `pty-exit` events,
keyed by the `rshell_create` session id. The shell starts in the repo's
workdir on the device (`remote.root`, quoted via `remote/quoting.rs`) so
`rshell_write` keystrokes land in a shell already at the repo root —
mirroring the local PTY, which starts in the repo dir. Remote action runs reuse
`action_run` / `action_cancel` and stream `action-output` (M4 contract).

## M13 — AI platform integration (frontend-only: job engine, streaming, registry, assistant, six new features)

Everything AI becomes observable, interruptible, and switch-off-able. The
AI platform itself is frontend-only: no new IPC commands, CSP entries or
dependencies — the AI HTTP already happens in the webview (`openrouter.ai`
+ localhost are CSP-allowed) and every data source the new features need
already has IPC commands. (The same stage also lands unrelated work that
carries its own contracts above: the login-shell spawn environment
(`shell_env.rs`, **Spawn environment** + the `open_with` row) and the
status tree collapse prefs (`mygitui.status.collapsed.<root>`).)

**Job engine** (`src/lib/ai/jobs.svelte.ts`): every AI run — feature or
chat — becomes an `AiJob` with the lifecycle
`queued → gathering → prompting → generating(streaming) → parsing → done | cancelled | error`
(see state-machines.md). `AiStore.run()` mints the job; feature buttons,
the status bar and the floating assistant all read the same store. Jobs
and history records also carry the repo `root` (minted by the caller;
`null` on records persisted before root tracking) — the status pill keys
runs by root.

**Status bar contract (anti-twitch preserved)**: one row per active job in
the fixed-height bar's middle section, alongside op rows: pulsing sparkle,
feature label, repo name for background tabs, phase message, elapsed
(1s-ticker), and a per-row Cancel (abort → the provider rejects → the
runner reports `cancelled`). Rows render only when AI is enabled AND
`config.statusBar !== false`. Clicking a row's main segment emits the
typed bus event `ai-open-activity` with `{repoId, jobId}` (the floating
host opens that repo's panel on its Activity tab, record highlighted).

**Streaming capability** (optional, feature-detected like `connection?`):
`AiProvider.generateStream?(req, onDelta): Promise<AiResult>`. OpenRouter
uses the SDK's `streamText` (`textStream` chunks); opencode v2 feeds the
existing SSE subscription's `session.text.ended` parts as deltas and reads
usage from `session.execution.succeeded`; opencode v1 falls back to
one-shot (full text as a single delta). `ConnectionSupervisor.generateStream`
mirrors `generate`'s ready/fallback/status semantics exactly. `AiResult`
gains `usage?: AiUsage {inputTokens?, outputTokens?, totalTokens?, costUsd?}`
read defensively; every result footer renders
`via <model> · <backend> · 4s · 1.2k tokens` (`src/lib/ai/usage.ts`).
`onDelta` contract: append chunks (v2 parts are incremental segments,
joined with `\n` in the final text; cumulative-update events are ignored
to avoid duplication).

**Feature registry** (`src/lib/ai/registry.ts`): one `AiFeatureDef` per
feature (title, button label, icon, keywords, streaming preference).
Adding feature #N = a `FeatureKind` member (types.ts) + prompt
builder/parser/`runFeature` case (features.ts) + a registry entry + one
UI call site. The registry drives the palette `ai.*` commands, AI
settings' per-feature toggles, status-bar/Activity labels, and the gates.
Prompt builders stay pure and unit-tested; the M13 runners take
pre-gathered context via `FeatureCtx` (their call sites own the data).

**Master switch + toggles** (`AiConfig` in `mygitui.ai`, parse-and-drop):
`enabled?: boolean` (opt-out, default on) hides every AI affordance
(feature buttons, health chip, palette `ai.*` commands, status-bar rows,
the floating assistant button), refuses runs (`AiError` kind `opt-in`),
and cancels all in-flight jobs.
`features?: Record<string, AiFeatureMode>` gates per feature (keys are
`FeatureKind`s; parse-and-drop normalizes each entry through
`parseFeatureMode` — legacy booleans upgrade in place, absent = `"auto"`).
`statusBar?: boolean` hides the rows without disabling AI.
`assistantPill?: AssistantPillConfig` selects the floating assistant's
status-pill segments (`elapsed`, `toolUsage`, `streamPreview`,
`reasoningPreview`, `tokens`; absent fields resolve to the Standard
preset — elapsed + tool usage — via `resolveAssistantPillConfig`;
Minimal/Standard/Verbose presets bulk-set them in Settings → AI →
"Floating assistant"). Approval/error pill states always override.
`chatRuntimeMode?: "approval-required" | "auto-accept-edits" | "full-access"`
(absent = approval-required) shapes agentic chat session rules
(`sessionRules` in `toolPolicy.ts`: named build/plan agent, base asks,
saved grants, preserved agent path rules; ADR 0001 amendment). The Settings
hub's AI section and AiSettings render the switches; the `ai.settings`
palette command stays visible when AI is off (the way back in).

**New localStorage keys** (versioned envelope, `$lib/state/persist`):
- `mygitui.ai.activity` — finished-job history ring (cap 200; response
  text capped 20k, prompt previews 2k; never contains secrets — prompts
  are git data + instructions only).
- `mygitui.ai.chat` — assistant threads keyed by repo ROOT (repo ids are
  per-launch; roots survive restarts), capped 60 messages/thread,
  20k characters/message (either role), 20 roots (oldest-inserted drop).
  Messages are plain data + model output; parse-and-drop validation.

**Typed UI bus events** (existing map, `src/lib/palette/events.ts`):
- `ai-show-result { title, text, meta? }` — App owns the shared result
  dialog (AiResultDialog). Headless runs (palette commands, history-menu
  explain, blame-line explain) route their output here so the result
  surfaces no matter which panel is open.
- `ai-open-activity { repoId?, jobId? }` — status-bar AI rows deep-link
  into the floating assistant's Activity tab (job history + usage
  aggregates today/7d/per feature), bound to the clicked job's repo with
  the record highlighted; fields optional for legacy emitters.
- `assistant-toggle` — toggles the floating assistant (the
  `assistant.toggle` palette command, Ctrl+Alt+A). Legacy
  `focus-panel { panel: "assistant" }` emissions are rerouted here by
  RepoView.
- `op-history-open { repoId }` — opens the status bar's recent-operations
  popover for a repo (emitted by the quick-targets dialog's
  last-operation footer; the status bar owns the popover and anchor).

**Floating assistant** (ADR 0012; formerly the `assistant` layout panel +
the Overview chat rail, both deleted): an app-level host
(`FloatingAssistant.svelte`, main window only, hidden on Machine files
and with no repo context) anchors a button bottom-right above the
footer. Open, it renders the same two-tab panel in a non-modal floating
surface (per-repo instances stay mounted-but-inert keyed by root, so
drafts/scroll/streams survive collapse; binding resolves workspace →
active tab, Overview → first expanded row else last workspace repo, with
a temporary override for pill/status-bar opens of background repos).
Outside pointerdown collapses it — except presses inside a higher layer
(dialogs/menus/portaled popovers/toasts consume them first) — as do
Escape (refocuses the button), the header ✕, and `assistant.toggle`
(Ctrl+Alt+A); outside clicks never move focus. Escape is two-tier: a
panel-scoped handler (a child-claimed, `defaultPrevented` Escape — e.g.
the model picker's cancel — does not collapse) plus a guarded document
backstop for focus that never entered the panel (the panel registers in
the overlay stack at panel tier while open; a higher overlay, a layer
target, or an outside editable — inputs, the diff editor — claims its
own Escape first). On open with no composer (per-repo AI disabled),
focus falls back to the Chat tab instead of being left wherever it was. Collapsed with a chat run
in flight or unseen, the button becomes the **status pill** (priority:
approval with the 120s auto-reject countdown > unread error > running
current repo > running background repo > unread done/cancelled; terminal
pills hold 30s then collapse to a dot; segments per `assistantPill`
above, rotating at 3s, paused on hover/focus, static under reduced
motion; running/error/done states are chat-only, but pending approvals
from ANY agentic job — chat and the diagnose features — pill too,
because the Activity tab now renders live approval cards for any job
(the actionable surface diagnose approvals previously lacked). The
`assistant` PanelId is deleted: saved layouts are migrated at parse by
stripping the panel (`stripAssistantPanels`), rail pins drop it as an
unknown id, and the persisted Overview `chatRailOpen` is dropped on
parse. Toasts lift above the pill and relocate top-right while open.
Two tabs — Chat (per-root
thread, per-mode capability banner, context chips: staged diff (budgeted via
`budgetedDiffText`), recent commits, the center pane's current file,
pasted notes; branch + status incl. untracked always gathered for
single-shot; quick prompts; streaming bubble mirroring the status-bar
job; live agentic progress transcript (deltas, reasoning, tool rows
with input/progress/output tails, steps, live usage, retry/compaction,
shell/skill rows, child-subagent rows) during Tools turns and the
frozen timeline (`ChatMessage.progress`, capped) on finished bubbles;
per-message `model · backend · duration · tokens` footer; cancel)
and Activity (app-wide history). The chat store (`src/lib/ai/chat.svelte.ts`)
keeps its own per-root busy slot — a chat never blocks feature runs —
but respects the master switch and per-repo opt-in, mints `feature:
"chat"` jobs, and persists via the envelope above. Capability is
honest per mode: single-shot answers from gathered context only and
never claims tool use; Tools turns may use repo tools under the chat
runtime mode + approvals. A Tools request no agentic path can serve
degrades to single-shot with a visible persisted note (`degradedNote`:
"Tools unavailable — answered from selected context only" + reason) —
never silently (ADR 0001 amendment; diagnose features keep the
pre-start silent fallback).

**UI call sites (new features)**:

| Feature | Call site(s) | Context sent |
|---|---|---|
| `explain-commit` | CommitDetail toolbar button; HistoryView commit menu ("Explain with AI…", gated) + palette `ai.explain-commit` (headless → result dialog) | commit message + parent0→sha diff (`budgetedDiffText`) |
| `explain-blame` | BlameView per-line context menu (new; right-click a line) | line text + number, blaming commit summary, ±15-line file slice (`repo_read_file`, binary → omitted) |
| `diagnose-workflow` | WorkflowRunView header button (failed runs only) | run metadata (workflow/branch/event/failed jobs) + last 40k chars of the loaded log |
| `diagnose-action` | ActionRunView log header, next to Copy log (failed runs) | action name/command/exit code + last 40k chars of output |
| `conflict-assist` | ConflictEditor per-conflict "AI suggest" button | both conflict sides + the marked file content (8k cap); the parsed suggestion (markers stripped by `parseConflictSuggestion`) lands in the Edit textarea — the user reviews and marks resolved themselves |
| `release-notes` | CommitDetail compare-tab bar (range carries its commits) | range label + selected commits (newest first) + aggregate file stats (`statSummaryText`) |
| `detect-actions` | Actions panel "Detect with AI…" (Detected projects header) | caller-gathered project evidence via `ctx.detectContext` (static-detection summary + root layout + capped manifests + `scripts/` heads + CI workflow `run:` lines, 24k cap; `detectActionsGather.ts`). Strict-JSON proposals are parsed/validated (`parseDetectedActions`) and land in a review dialog — per-row scope (repo/global), duplicates of saved/detected commands pre-unticked — then save as custom actions through one bulk `addDefs` persist |

All six stream where the UI wants it, land in the activity log, and
respect the master + per-feature switches (`detect-actions` is
single-shot structured output: it parses at completion instead of
streaming, and is not agentic-eligible). `CompareResult` gains optional
`commits` (row multi-selections only; plain two-ref compares hide the
release-notes button rather than send an empty commit list).

---

## Multi-machine (MGP/1) — operation registry

The multi-machine design (paired Host daemon owns Checkout Sessions; desktop +
browser Clients; SSH/direct-TCP/Relay transports) is specified in
`docs/spec/multi-machine/` (00 overview · 01 architecture · 02 wire protocol ·
03 sessions · 04 parity matrix · 05 platform lifecycle · 06 migration ·
07 security · 08 implementation plan), under ADRs 0002–0008. All commands
above (M1–M13 payloads) carry over unchanged as MGP `op` invocations
(spec 02.5); the "remote devices" section above describes the legacy SSH
fallback surface, which remains supported and labelled legacy (spec 04.7,
06.4).

**Registry (generated):** `src-tauri/src/mgp_ops.rs` lists every op name
(290 today), regenerated from the Tauri invoke_handler by
`scripts/gen-mgp-ops.sh`. The daemon dispatcher
(`src-tauri/src/host/daemon.rs::dispatch_engine_op` +
`dispatch_engine_op2`) serves every D-class op in the registry — repo
core (status/diff/blame/log, branches/tags/remotes/submodules, merge/
rebase/bisect sequencers, stash/worktrees, checkpoints, notes, stats),
workspace file ops + transfers, clone, health/maintenance/sparse/LFS,
forge/PRs/issues/workflows/notifications, actions/PTY/project-detect,
opencode serve management, and editor detection — plus the full
host/session surface below. Client-local ops (spec 04 classes C/F:
clipboard OS integration, popouts, updater, perf, keyring secrets,
legacy Device/rshell surface, desktop-shim host commands) answer
`capability_missing` with `detail.class="client-local"` and are never
proxied:

| op | params → result |
|---|---|
| `host.info` | — → host identity, endpoints, capabilities |
| `host.listSessions` / `host.listCheckouts` | → live Sessions / Checkout registry |
| `host.rename` | `{displayName}` → persisted Host name |
| `host.listDir` | `{path}` → in-app Host path-picker entries (spec 04.1.1) |
| `host.createDir` | `{path}` → creates the absolute directory on the Host, parents included (spec 04.1.1) |
| `host.resources` | `{path?}` → live Host resources + per-kind pressure levels, per-disk capacities and `severeSince` stamps (sessionless, daemon-sampled every 5 s; ADR 0010, spec 02.5) |
| `host.scanPaths` / `host.readFileChunk` / `host.writeFileChunk` / `host.removePath` | Host file relay (`host.fileRelay.v1`, sessionless; see "file transfers" above): recursive scan (50k cap) + 256 KiB-chunked range read/write (base64 on the wire) + guarded recursive remove. Client-process orchestrated; benign failure modes answer `null`/errors the relay engines classify |
| `pair.begin` / `pair.confirm` / `pair.status` / `pair.revoke` | spec 07.3 ceremony |
| `host.assisted` (Tauri-only) | `host_assisted_probe` / `host_setup_remote` commands (spec 05.4.1) |
| `session.open` / `session.attach` / `session.detach` / `session.close` / `session.resume` | spec 03 lifecycle + event replay |
| `session.updateTier1` | `{sessionId, tier1}` → persisted UI/chat state patch |
| `presence.set` | `{sessionId, role?, focusedPath?}` (Driver/Observer, spec 03.5) |
| `approval.respond` | `{sessionId, approvalId, decision}` first-Driver-wins audit |
| `editor.acquireLock` / `editor.releaseLock` / `editor.writeBuffer` / `editor.saveBuffer` | spec 03.7 buffers + SHA-256 guard |
| `creds.promptAnswer` | `{requestId, value}` credential-prompt answers (spec 07.5) |

Stream commands (`repo_log_stream`, `repo_file_history`,
`repo_diff_stream`) answer as request ops with `{"pages": [...]}` for
non-Tauri transports, except the browser transport's log walks, which
ride the `log.pages` stream (StreamOpen `{streamKind, repo_id, filter}`
/ `{…, path}` for file history; each StreamData carries `{"page":
LogPage}`; StreamClose `{reason: eof|cancelled|error}` ends it —
grant-checked at open and between pages, 200-page budget, client
STREAM_CLOSE cancels). The collect path serializes pages into one text
buffer incrementally (bounded by the serialized payload) rather than
retaining per-page Value trees, ships it as a raw-JSON response (no
Value tree on the daemon), and accepts `after` + `page_budget`
(1..=200, default 200) so framed clients loop cursor-resumed chunks
under the 16 MiB frame cap; a whole-walk collect that exceeds the cap
answers `frame_too_large` instead of being dropped silently. The desktop app can route its Local-Host traffic
through the daemon (`mgp_local_request` Tauri command, toggled in the
Hosts panel; daemon events are bridged back as the usual Tauri events).
The daemon serves the browser bundle embedded at build time
(`build.rs` copies the frontend `dist/` into `$OUT_DIR/web`; filesystem
`<data>/web` and `./dist` remain dev overrides). Streams (`terminal`,
`log.pages`, `ai.http`) ride
StreamOpen/StreamData/StreamClose frames (spec 02.4); any other
`streamKind` — `transfer` included, the file relay being the
`host.scanPaths` … `host.removePath` ops above — closes at once with
`unknown stream kind`.

---

## Phone shell, Host discovery, remote Host setup, AI on a chosen Host (2026-12)

Under ADRs 0017–0019. Everything here is additive except five changes
to what is documented above: `opencode_serve_status` (and
`opencode_serve_start`/`opencode_serve_stop`) answers a remote
Client with `password: null`; the `transfer` stream kind is refused
(`terminal`, `log.pages` and `ai.http` are the kinds served); `ai.job.run`
takes an unrestricted Full grant, like the `ai.http` stream (it runs a
Client-written prompt on the Host with the Host user's privileges);
`host_pair_begin_tcp` takes two optional arguments, described under
*Pairing identity* below; and two commands are renamed —
`host_discover_hosts` is replaced by `host_discovery_start` /
`host_discovery_stop` (a live browse, not one-shot), and
`host_assisted_install` by `host_setup_remote` (which also pairs;
`host_assisted_probe` is unchanged) — so a peer that still sends an
old name gets `capability_missing` and must upgrade.

**Commands** (`host_commands.rs`; every name is an MGP op too, the
client-local ones answering `capability_missing` on the daemon):

| command | params → result |
|---|---|
| `host_discovery_start` / `host_discovery_stop` | — → `{watching, hosts, error?}`; both idempotent, `start` returns the running snapshot. While watching, the events below fire; on Android the browse holds the Wi-Fi multicast lock until `stop` (client-local). The two run one at a time and in call order, so a stop behind a browse that is already ending finishes — lock released — before the next start asks for the lock again. There is no one-shot browse: the live list is this plus the events |
| `host_assisted_probe` | `{device_id}` → `{os, arch, local_binary, local_sha256, install_path, already_installed, installed_path?, installed_sha256?, up_to_date, needs_upgrade, unmanaged_copy, status?}` read over the SSH Device's session. `local_sha256` is the build the wizard would copy; `status` is that machine's `host admin status --json` when its installed binary is this build |
| `host_setup_remote` | `{device_id, expected_sha256, port?, announce_mdns?}` → `{install_path, sha256, fingerprint, host_id, display_name, action, restarted, autostart, port, announce_mdns, version, address, paired, host?, grant?, warnings[]}`. `expected_sha256` is what the probe reported and the user confirmed (a different local build aborts before anything is written); `action` is `installed \| upgraded \| up-to-date`; `grant` is `full` when the Host-owner raise succeeded. `paired: false` keeps the install result and explains in `warnings` |
| `protocol_stream_open` | `{host_id, stream_kind, params, on_event: Channel}` → `{stream_id}`. Each STREAM_DATA payload reaches `on_event` as `{"type":"data", …}` followed by exactly one `{"type":"close","reason":"eof\|cancelled\|error","message"?}` — a dropped connection ends the stream as an error close, never a stall (Tauri-only) |
| `protocol_stream_close` | `{host_id, stream_id}` → `null`; cancels with STREAM_CLOSE |
| `hosts_forget` | `{host_id}` → `{removed}`; drops the pairing record and its cached connections (refuses the Local Host) |
| `host_remote_access_set_adb_enabled` | `{enabled}` → Local-Host `remoteAccess.setAdbEnabled` (Local owner only on the daemon) |

`host_setup_remote` never returns the pairing challenge it minted over
SSH: that value is a credential while it lives (single use, five
minutes), so it stays in the backend and is used only to pair this
Client with the machine that answered on the network.

**Pairing identity.** A fingerprint is a claim — whatever answers at
the address can announce one — so each pairing path carries what it
already knows about the machine into the dial:

- `host_pair_begin_tcp {address, port?, qr_challenge?, expected_fingerprint?, expected_tls_pin?}` → `{started, host_id, fingerprint, display_name, tls_pin}`. With `expected_fingerprint` set, the challenge is sent only once the machine has presented that fingerprint (and, when a public key is known to the caller — the setup wizard, internally — that the key backs it); with `expected_tls_pin` set the dial itself refuses any other certificate.
- `host_pair_confirm_tcp {address, port?, code, expected_fingerprint, tls_pin?}` → `{paired: true, host}`. The Host's answer is kept only when it is the presenting machine's own: its key must be the one the presented fingerprint names, it must name this Client and the presented Host, and it must sign `<clientId>:<hostId>`. Anything else fails with `not paired: …` and nothing is written. The record stores `hostPubkeyB64` and `tlsSpkiPin`.
- **Pairing QR** — `mygitui://pair?host=<address>&port=<port>&fp=<fingerprint>&challenge=<challenge>[&pin=<tlsSpkiPin>]`. `pair.mintQrChallenge` (a same-machine `local` Client only) returns `{challenge, expiresInSecs, tlsPin}` for the Remote Access screen to render; `pin` is left out only when the Host has no certificate yet (empty until a daemon has run there). A payload is refused whole when `host`, `fp` or `challenge` is missing or `pin` is not a 64-hex certificate pin (`parseQrPairingPayload`, Rust twin `parse_qr_pairing_payload`; a missing or unusable `port` falls back to the default), so a QR from an older Host still pairs — the fingerprint is checked, the dial is not pinned.

Where the expectation comes from: a scanned QR carries the Host's fingerprint and TLS pin; the setup wizard reads the public key and pin over its SSH session (`host admin status --json`); first-contact pairing by a six-digit code has neither, so `begin` returns the presented fingerprint and captured pin for the user to compare with the Host's screen, and the same values go into `confirm`. `address` is a hostname or an IP literal — an IPv6 one bare or in brackets, the dial brackets it; anything a URL would read differently (`user@host`, a path, a query) is refused before anything is dialed, in pairing and in every later connection alike.

**Events (backend → frontend):**

- `host-discovered` — payload `DiscoveredHost {host_id, display_name,
  fingerprint, address, port, addresses[], fullname}`; `address` is
  the preferred one (first announced address that accepted a TCP
  connect when the Host announced several), `addresses` all of them,
  preferred first; `fingerprint` is the bare hex announced in TXT.
- `host-lost` `{host_id}` — the Host's last mDNS instance went away.
- `host-endpoint-refreshed` `{host_id, address, port}` — a *paired*
  Host's saved TCP endpoint was re-pointed. Only when the announced
  fingerprint equals the recorded one, the paired record carries a TLS
  pin, and the announced address completed a TLS handshake presenting
  that certificate (an mDNS record is anyone's to send; a paired record
  without a pin is never moved), and only for an existing TCP endpoint
  whose address is a literal IP; hostname endpoints and the transport
  set are never touched. A Host that moved is therefore re-pointed on
  the announcement after it is reachable again, not before.
- `host-discovery-stopped` `{error?}` — the browse ended; `error` is
  set when the app did not ask for it (mDNS socket unavailable).
- `host-setup-progress` `{device_id, step, detail?}` — `step` is one
  of `probing`, `installing`, `upgrading`, `remote_access`, `autostart`,
  `restarting`, `starting`, `pairing`.

**`ai.http` stream** (capability `streams.aihttp.v1`; daemon side
`host/ai_proxy.rs`, Client side `src/lib/ai/hostTunnel.ts`). STREAM_OPEN
params `{streamKind:"ai.http", method, path, headers:[[name, value]],
bodyB64?}`; STREAM_DATA payloads are JSON `{"head": {status, statusText,
headers}}` first, then `{"chunk": "<base64>"}` frames as the body
decodes (SSE arrives unbuffered). Rules: Full-access only — the daemon
refuses non-`local` connections without an unrestricted Full grant with
an error close (`running AI on this machine requires a full access
grant`) and re-checks the grant between body reads; the daemon adds the
opencode serve password itself, and any `Authorization` the Client sent
is dropped, not forwarded; `method`, `path` (origin-form only) and
header names/values are validated against CR/LF/NUL injection; framing
headers (`content-length`, `transfer-encoding`, …) are consumed
daemon-side and stripped from the response head. The opencode SDKs get
a synthetic base URL under `http://mygitui-ai.invalid/<hostId>` and a
`fetch` that replays each request as one such stream, so the Host's
opencode looks like a local one and the serve password never reaches
the Client. Which Hosts can serve: `opencode_detect` (any grant) says
whether opencode is installed there; `opencode_serve_status` reports
the Host's server and `opencode_serve_start` / `opencode_serve_stop`
(both Full-classified) run it there.

**AI machine choice** (`src/lib/ai/aiTargets.svelte.ts`): localStorage
`mygitui.ai.target` (versioned envelope, parse-and-drop) holds
`{default: "auto" | "local" | "host:<hostId>", byRepo: {<repo grouping
key>: <machine>}}`. `"auto"` follows the repository's machine — a Host
tab uses that Host's opencode, a local or legacy SSH-device tab this
device — so a repository opened from another machine is served there
by default. The assistant chip shows the machine in use (`on <label>`,
aria-label `AI runs on <label>`) with a *Where AI runs…* menu; Settings
→ AI → *Where AI runs* sets the default. A machine that cannot be used
is listed with the reason instead of hidden.

**In-app Tauri plugins** (Rust bridge in `src-tauri/src/plugins/`, Kotlin
class in the Android app module; the commands error on desktop and the
frontend wrappers gate on Android first):

| plugin | commands | notes |
|---|---|---|
| `lan` | `plugin:lan\|status`, `plugin:lan\|request`, `plugin:lan\|open_settings` | Android 17 local-network permission (`ACCESS_LOCAL_NETWORK`): `{required, granted, canAsk, shouldExplain}`; `request` resolves once the system dialog closes (a dialog left unanswered for five minutes resolves with the current status instead of waiting forever); `open_settings` → `{opened}`. `multicastLock {acquire}` is Rust-internal (`set_multicast_lock`), not a command: changes are serialized and each is given two seconds before the caller moves on, so a browse that is starting or stopping is never held up by a main thread that stopped answering. Wrapper `src/lib/android/lan.ts` |
| `shell` | `plugin:shell\|move_to_back` | moves the app's task behind the launcher — what System Back does at a root screen (`{moved}`); wrapper `src/lib/android/shell.ts` |

Both are registered in `capabilities/default.json` as `lan:default` /
`shell:default` (generated per-command allow lists).

**System Back (Android).** The press arrives through Tauri's own app
plugin as a *plugin-listener* event: the frontend registers with
`onBackButtonPress` (`plugin:app\|register_listener`), not with the
global event API, and `routeBack` (`src/lib/entry/backNav.ts`) decides
what it does, topmost first: a surface that owns Back, whatever floats
over the content, the open repository, the Machine files screen, a
pushed screen, then the root —
`move_to_back`. The always-mounted toaster is not an overlay.

**Typed UI bus events** (`src/lib/palette/events.ts`, App-owned):
`open-edit-device {deviceId}` and `remove-device {deviceId}` (the
confirmation is App's), `open-machine-files` (screens without a title
bar), `open-host-setup {deviceId?}` (the remote Host setup wizard; no
id → it asks which SSH machine first).

**Settings:** `hostDiscoveryAuto` (appSettings, default `true`) — "Find
Hosts on this network"; off keeps the browse stopped.

**CLI** (`mygitui host admin`): `status [--json]` prints version,
fingerprint, daemon state, effective port, Remote Access and each
Client's grant; as JSON it also carries `hostId`, `displayName`,
`autostart`, `pubkeyB64` (the Host's Ed25519 public key), `tlsSpkiPin`
(empty until a daemon has created the certificate) and `runningDaemon`
— `{build, port, announceMdns}` describing what the running daemon was
started as, or `null` when none runs (or one older than the state file
is); `build` beside it is this binary's, so the two differ while a
daemon started from a previous binary is still up. The remote setup
wizard reads exactly this over SSH: the key and pin are the identity it
then requires from the machine that answers on the network, and a
daemon left on an older build is stopped and started again. `stop`
stops the registered daemon (TERM, KILL after two seconds; a lockfile
naming a process that is not one of our daemons is cleared, never
signalled); `pair-mint` prints a one-time pairing challenge — the
remote setup wizard runs it on the new Host over SSH and pairs the
wizard's device with it; `remote-access <enable|disable|status>
[--port N] [--mdns|--no-mdns]` edits `remote-access.json` (applies at
the next daemon start).

A daemon registers in `<run dir>/daemon-<tag>.lock` (its pid) and
records itself in `daemon-<tag>.state` beside it; `<tag>` is a hash of
the Host data dir, so daemons serving different data dirs do not read
each other's registration. Both are removed when the daemon stops
(Ctrl-C or TERM). A registration left behind by a killed daemon counts
for nothing — it is read only while it names a live process that is one
of our daemons — and is replaced by the next start. An untagged
`daemon.lock` from an older build is still read.

## ADR 0020 — unified File kinds, previews, and diff change metadata (2026-12)

One content-first classifier (`src-tauri/src/filekind.rs`) feeds every
lane — workspace stat/read, local + SSH diffs, Host-daemon reads,
Machine-file stats, and PR blob reads. Verdict order: magic bytes,
then targeted content sniffers (SVG source, font containers, BOM-aware
text — UTF-16 only with a BOM, strict UTF-8 otherwise), then the
extension as a hint (`md|markdown|mdown|mkd|mdx` → Markdown for text).
Above the 32 MiB preview cap only the name is trusted (the shared
over-cap rule), so a huge `.log` never claims editable text it cannot
ship. Unknown kinds serialize as `other` (forward-compatible).

Caps (one set, every lane): preview **32 MiB**; editor **20 MiB**
(FE-side — bigger text gets the Fallback preview with an
"exceeds editor limit" reason); hex pages of 16 KiB to at most 1 MiB
loaded; hex compare only when both sides are ≤ 64 KiB; rendered
Markdown diffs refuse sides over 512 KiB. No streaming in this cut:
media plays from the bounded whole read, and over-cap content is
metadata + a range-read hex prefix + save-a-copy (desktop) /
open-with-system-app (desktop-local lanes only).

| Command | Args | Returns | Notes |
|---|---|---|---|
| `repo_blob_info` | `repo_id, side: DiffSide, path` | `BlobInfo` | The classifier's verdict for one diff side, asked lazily on expand (`{ size, kind: FileKind, mime, link_target? }`); rejects when the side has no such path. A symlink reports itself. |
| `repo_read_range` | `repo_id, side, path, offset: u64, length: u64 (≤ 4 MiB)` | bytes + total size (lane-shaped) | Bounded slice of any-size content (hex paging, Host-lane whole-read assembly). Worktree/Machine/Host sides seek; stored (index/tree) sides stream the slice out of `git cat-file` (the child is killed after the slice — no whole-blob inflate at any size; the capped whole read is the fallback when `git` is unavailable) |
| `export_bytes` | `destination, content_b64` | `void` | The bytes twin of `export_text`: "Save a copy…" for previewed content from any lane (≤ cap). |
| `forge_pr_refs` | `repo_id, number` | `ForgePrRefs` | `{ base_sha, head_sha, merge_base_sha }` — the REST file list is a three-dot diff, so the old side reads at the **merge base**, not the base tip. |
| `forge_pr_blob` | `repo_id, path, previous_path?, base_sha, head_sha, sides?` | `ForgePrBlob` | Both sides of one PR file via `gh api` (`{ oid, size, kind, mime, content_b64 \| null }` per side, `null` = path absent at that ref); content capped at 32 MiB in-process, metadata-only above one MGP frame (5 MiB a side) on the Host lane — those sides read through `forge_pr_blob_range` instead. A symlink side is named by its tree entry mode (walked via the REST trees API for target-sized blobs), kind `symlink`, content = the stored target text. Paths travel as JSON variables, never URL segments. GitLab PR diffs remain unsupported. |
| `forge_pr_blob_range` | `repo_id, path, previous_path?, base_sha, head_sha, side: "base" \| "head", offset: u64, length: u64 (≤ 4 MiB, clamped)` | `ForgePrBlobSide \| null` | One side of one PR file sliced to `[offset, offset + length)` (`size` stays the blob total; `null` = path absent at that ref). The blobs API downloads whole server-side up to 100 MiB, past which the side reports metadata only. Lets the Host lane assemble up to the 32 MiB preview cap from chunks |

`FileDiff` gains additive change-kind metadata (all optional with
serde defaults; a missing `status` keeps the FE's legacy hunk-shape
inference): `status?: ChangeKind`, `old_mode`/`new_mode` (raw git
modes), `old_size`/`new_size`, `old_oid`/`new_oid` (hex, zero =
untracked), `old_link_target`/`link_target`, and
`submodule?: { old_commit, new_commit }`. `MachineEntryInfo` gains
`file_kind?`/`mime?` (stat and single-entry writes; listings omit
them), `StashInfo` gains `base_sha?` (the stash diff's old side), and
`ForgePrFile` gains `previous_filename?`/`sha?`.

FE renderer contract: `$lib/preview/` (`kind` caps/predicates,
`sources` per-surface loaders, `machineSource`, `actions`, `text`,
`markdownImages`) + `$lib/components/preview/` (`SidePreview`,
`FallbackPreview`, `HexView`, `SymlinkCard`, `PdfPreview`,
`FontPreview`). `DiffViewer` takes an optional `sources` prop
(`repoDiffSources` / `prDiffSources`); every host passes one (working
copy, commit detail, compare, overview, popout, stash, remote
compare, PR). Symlinks are never auto-followed: stat/read refuse
targets resolving outside the workdir (every link in the chain,
linked parent directories included, on local, Host, and SSH lanes).
PR sides above the Host lane's one-frame pair budget read and
assemble through `forge_pr_blob_range` slices instead. Markdown previews resolve
side-relative images through the same loaders; worktree-relative
links in a preview open in the File workspace (the editor's inline
preview keeps its click-jump handling). Editable text is strict
UTF-8; UTF-16 BOM text decodes read-only; invalid non-UTF-8 bytes are
`binary`, never lossy-decoded into an editor.

CSP: `media-src 'self' blob:`, `font-src 'self' blob:`, and
`worker-src 'self'` (the bundled pdf.js module worker) in Tauri; the
Host-served Browser Client serves the same policy with the document's
inline boot script hashed in. pdf.js runs its *legacy* build
(scripting has no surface there — no annotation layer is mounted, no
URL fetching: bytes in, canvas out) plus a two-polyfill compat shim
(`Promise.withResolvers`, `Array.prototype.toSpliced`). Recorded
limitations: pdf.js CMap/standard-font/wasm data packs are not
bundled (some CJK/vertical-text PDFs degrade), and HEIC/TIFF/office
documents and archive contents render through the Fallback preview
only.
