/**
 * Op + auth stores (Svelte 5 runes) — M2 mutation UI state.
 *
 * `OpStore` mirrors the backend's per-repo serial op queue: `op-progress`
 * events are upserted into a repo→ops map (fresh reference per update so
 * rune readers re-run), dropped when `done`, and failures surface as error
 * toasts. A done op also lands in a small per-repo history ring
 * (`history`) — the durable "what ran and how it ended" record the
 * transient toast and op row never gave — which the status bar surfaces
 * through its recent-ops popover. Panels drive spinners / inline progress
 * off `busy()` / `opsFor()`. `cancel(opId)` requests cooperative
 * cancellation via
 * `op_cancel` and flags the op so the strip can spin it; a done event whose
 * error means cancellation toasts as info, not error. Raw hook/CLI output
 * arrives on `op-log` and is kept per repo in `logs` (rendered by
 * `OpLogStrip`) so it survives the op finishing — the event path coalesces
 * lines per repo (~60 ms) into one session write, flushing on the
 * terminal/clear paths.
 *
 * `AuthStore` holds the pending `auth-request` for the modal dialog. The FE
 * flow is: backend pauses a network op and emits `auth-request` → dialog
 * binds to `pending` → user fills it → `answer()` calls `auth_respond` and
 * the backend continues (or `dismiss()` answers empty = cancel). Additional
 * requests queue behind the visible one; `whenAnswered(opId)` lets callers
 * await the dialog result programmatically.
 *
 * Lives in a `.svelte.ts` module because `$state` only compiles there.
 * Backend access goes exclusively through `$lib/ipc/client` (mocked with
 * `vi.mock` in tests).
 */

import {
  authRespond,
  checkpointRestore,
  ipcErrorText,
  opCancel,
  parseIpcErrorEnvelope,
  stage,
} from "$lib/ipc/client";
import { describeError } from "$lib/errors";
import { onAuthRequest, onOpLog, onOpProgress } from "$lib/events/repoEvents";
import type { AuthRequest, OpLog, OpProgress, RepoId } from "$lib/ipc/types";
import { registerRepoEvictor } from "$lib/state/repoEvictors";
import { toast } from "$lib/toast";

/** One in-flight (not yet done) backend op. */
export interface ActiveOp {
  op_id: string;
  kind: string;
  message: string;
  pct: number | null;
  done: boolean;
  error: string | null;
  /**
   * Cancel was requested for this op (`cancel()`); the UI shows a spinner
   * until the done event lands. Flipped back off when the backend reports
   * the op was already gone. Optional so pre-cancel fixtures construct
   * plainly (absent = not cancelling).
   */
  cancelling?: boolean;
}

/** Raw output of the latest logging op in a repo (hooks / CLI fallback). */
export interface OpLogSession {
  op_id: string;
  kind: string;
  lines: string[];
  done: boolean;
  error: string | null;
}

/**
 * Terminal outcome of a completed op as recorded in {@link OpHistoryEntry}
 * — the backend's `OpOutcome` (`completed`/`cancelled`/`failed`) mapped to
 * user-facing vocabulary.
 */
export type OpHistoryOutcome = "succeeded" | "failed" | "cancelled";

/**
 * One COMPLETED op, kept per repo in {@link OpStore.history} so the user
 * can review "what ran and what failed" after the fact (the in-flight op
 * row and the 9 s toast are gone by then).
 */
export interface OpHistoryEntry {
  op_id: string;
  kind: string;
  /** Last progress message the op emitted. */
  message: string;
  outcome: OpHistoryOutcome;
  /** The op's terminal error (`null` unless it failed / was cancelled). */
  error: string | null;
  /** First-seen timestamp (epoch ms; see `OpStore.#firstSeenAt`). */
  started_at: number;
  /** Done-event timestamp (epoch ms). */
  finished_at: number;
}

/**
 * Completed ops kept per repo. 25 is deep enough to cover a working
 * session's ops (auto-fetches included) yet small enough that the ring is
 * trivially bounded and the popover listing it stays scannable — the log
 * strip's `MAX_LOG_LINES` plays the same bounding role for output.
 */
const MAX_HISTORY_PER_REPO = 25;

// ---------------------------------------------------------------------------
// Minimal UI undo (batch B item 41) — a bounded per-repo stack of reversible
// UI actions. Session-only: never persisted, cleared when the repo closes.
// ---------------------------------------------------------------------------

/**
 * One recorded UI action that undo knows how to reverse. Stage/unstage
 * selections invert (the undo stages what was unstaged and vice versa);
 * a discard is NOT invertible, but the backend snapshots a checkpoint
 * first — the entry records "restore checkpoint <id>" and undo calls
 * `checkpoint_restore` with it (the same call the Undo panel makes).
 */
export type UiUndoEntry =
  | {
      kind: "stage";
      /** Paths the original action moved to the index. */
      staged: string[];
      /** Paths the original action moved back to the worktree. */
      unstaged: string[];
      label: string;
    }
  | {
      kind: "checkpoint";
      /** `CheckpointInfo.id` of the discard's pre-discard snapshot. */
      checkpointId: string;
      label: string;
    };

/**
 * Stack depth per repo. Small on purpose: undo is for slipping back from a
 * misclick, not a history browser (the Undo panel covers checkpoints).
 */
export const MAX_UNDO_PER_REPO = 8;

/**
 * The inverse of a stage/unstage action: undo stages what the original
 * unstaged and unstages what it staged (the StageTarget lists the StatusPanel
 * then builds). Pure so tests pin the mapping.
 */
export function invertStageEntry(
  entry: Extract<UiUndoEntry, { kind: "stage" }>,
): { restage: string[]; unstage: string[] } {
  return { restage: [...entry.unstaged], unstage: [...entry.staged] };
}

/** Keep the hook log bounded even when a chatty hook floods the pipe. */
const MAX_LOG_LINES = 500;

/**
 * Op-log coalescing window (ms): `op-log` events arrive one line at a time
 * (a 5,000-line hook output = 5,000 events), and applying each line
 * synchronously re-allocates the session array and re-renders the strip
 * per line. The event path buffers per repo and lands one write per
 * window instead; terminal/clear paths flush synchronously so nothing is
 * lost (see {@link OpStore.applyLogBatch}).
 */
const OP_LOG_FLUSH_MS = 60;

/**
 * A running op with no `done` event after this long is orphaned (its
 * daemon died mid-stream, the connection was evicted, …) and is swept
 * from the status bar instead of stacking forever (QA2-#21). Long
 * legit ops (clone/merge) stream intermediate progress — the sweep
 * keys on first-seen, so raise only if a single op can run longer
 * than this while still legitimately in flight.
 */
export const OP_STALE_MS = 30 * 60_000;

/** Mirrors the backend's prompt timeout (`remote/prompts.rs`: 120 s) — a
 * request older than this can no longer be answered, so its dialog goes. */
export const AUTH_PROMPT_TIMEOUT_MS = 120_000;

/** "fetch" → "Fetch" (fallback for kinds without a friendly label). */
export function kindLabel(kind: string): string {
  const known: Record<string, string> = {
    stage: "Stage",
    stage_all: "Stage",
    commit: "Commit",
    branch: "Branch",
    fetch: "Fetch",
    pull: "Pull",
    push: "Push",
    clone: "Clone",
    // Daemon raw op names (the wrapper's `kind` is the protocol op):
    // friendly forms so the OpStore failure toast byte-matches the
    // caller's own ("Merge abort failed: …" — QA2-#8 coalescing).
    merge_abort: "Merge abort",
    rebase_abort: "Rebase abort",
    sequencer_abort: "Sequencer abort",
  };
  return known[kind] ?? kind.charAt(0).toUpperCase() + kind.slice(1);
}

/**
 * Op kinds that are READS: their failures surface only through the
 * caller's own error handling — never as an OpStore toast or a
 * status-bar chip (QA2-#6/#15/#21). The daemon wrapper no longer emits
 * progress for reads; this set is the defense-in-depth for older/event
 * injection paths. In-process read-lane kinds emit no events at all, so
 * listing them is harmless.
 */
export const READ_OP_KINDS: ReadonlySet<string> = new Set([
  "repo_status",
  "status",
  "repo_status_counts",
  "repo_summary",
  "repo_refs",
  "refs",
  "repo_blame",
  "blame",
  "repo_diff",
  "diff",
  "repo_diff_stream",
  "repo_blob",
  "repo_merge_base",
  "repo_log",
  "repo_log_stream",
  "repo_file_history",
  "repo_read_file",
  "repo_list_dir",
  "repo_stat_file",
  "repo_file_index",
  "repo_search",
  "repo_search_cancel",
  "repo_health",
  "repo_commit_message",
  "branches",
  "tags",
  "tag_list",
  "remotes",
  "remote_branches",
  "stash_list",
  "stash_show",
  "worktrees",
  "submodules",
  "sparse_info",
  "lfs_status",
  "lfs_locks",
  "hooks_list",
  "forge_snapshot",
  "forge_context",
  "forge_status",
  "forge_hosts",
  "commit_signature",
  "describe",
  "signing_info",
  "conflicts",
  "reflog",
  "stats",
  "preview",
]);

/**
 * Whether an op's final error means it was cancelled, not failed. The
 * structured envelope decides when present (`code: "cancelled"` — the
 * engine's cooperative cancellation and the op queue's queued-not-started
 * skip both produce it; see the Errors contract in docs/contracts.md); the
 * legacy bare text "cancelled" and wrapped variants stay accepted for one
 * release (matched loosely, `/cancel/i`).
 *
 * Fallback only — final `op-progress` events carry a typed `outcome`
 * (backend `OpOutcome::for_error`, the single sentinel comparison site);
 * prefer that via {@link isCancelledOp}.
 */
export function isCancellationError(error: string): boolean {
  const envelope = parseIpcErrorEnvelope(error);
  if (envelope) return envelope.code === "cancelled";
  // Envelope-shaped but not valid (no marker etc.): not the sentinel — its
  // JSON text can contain the word "cancelled", which must not match
  // loosely. Prose strings keep the loose legacy matching.
  if (error.startsWith("{")) return false;
  return /cancel/i.test(error);
}

/**
 * Terminal classification of a done event: the backend's typed `outcome`
 * wins; the error-text regex covers events from a backend that predates
 * the field.
 */
export function isCancelledOp(p: OpProgress): boolean {
  if (p.outcome === "cancelled") return true;
  if (p.outcome === "failed") return false;
  return p.error !== null && isCancellationError(p.error);
}

/**
 * History classification of a done event ({@link OpHistoryEntry.outcome}):
 * the backend's typed `outcome` wins (`OpOutcome::for_error` in ops.rs is
 * the single sentinel-comparison site — `completed` means no error at all,
 * `cancelled` is reserved for the op-cancel path, everything else
 * `failed`); the error-text fallback covers events from a backend that
 * predates the field, the same split {@link isCancelledOp} makes for the
 * toast.
 */
export function classifyOutcome(p: OpProgress): OpHistoryOutcome {
  if (p.outcome === "completed") return "succeeded";
  if (p.outcome === "failed") return "failed";
  if (p.outcome === "cancelled") return "cancelled";
  // Legacy (no typed outcome): no error → succeeded, else error text.
  if (p.error === null) return "succeeded";
  return isCancellationError(p.error) ? "cancelled" : "failed";
}

export class OpStore {
  /** Active ops per repo (repos with no ops have no entry). */
  ops: Record<RepoId, ActiveOp[]> = $state({});

  /**
   * Latest op output per repo (hook/CLI lines), kept after completion.
   * `$state.raw`: every writer replaces the record/session wholesale
   * (`applyLog` slices into a fresh array; `#finishLog`/`#recordHistory`
   * build new objects), and a 500-line session would otherwise be
   * deep-proxied and re-walked per rendered line.
   */
  logs: Record<RepoId, OpLogSession> = $state.raw({});

  /**
   * Completed ops per repo, newest first, capped at
   * {@link MAX_HISTORY_PER_REPO} (repos with no history have no entry).
   * The status bar's recent-ops popover renders it; `closeTab` clears a
   * repo's entry with the other per-repo caches. `$state.raw`: writers
   * always replace the array (`[entry, ...old]`, never an in-place push).
   */
  history: Record<RepoId, OpHistoryEntry[]> = $state.raw({});

  /**
   * First-seen timestamp (epoch ms) per in-flight op id. The backend has
   * no op-started event, and progress events may arrive before `pct > 0`,
   * so the FIRST progress event is the best `started_at` approximation
   * history can get. Plain (non-`$state`) map: pure bookkeeping whose only
   * reader is the done path that immediately deletes its entry.
   */
  #firstSeenAt = new Map<string, number>();

  /**
   * Repos dropped by {@link clearRepo} (tab closed) whose late `done`
   * events must not resurrect history. A repo id is tombstoned on forget
   * and un-tombstoned when a genuinely new op starts for it (first
   * non-final progress, or an op-log line from an op that was not in
   * flight at forget time) — see {@link applyProgress}. Plain sets: pure
   * bookkeeping with no reactive reader.
   */
  #forgotten = new Set<RepoId>();
  /**
   * Op ids in flight when their repo was forgotten. Late progress/log
   * events for these ops are dropped outright (they must neither
   * resurrect per-repo state nor un-tombstone the repo); a `done` event
   * for one just retires the id.
   */
  #forgottenOps = new Set<string>();

  /**
   * Buffered `op-log` lines per repo, flushed on a
   * {@link OP_LOG_FLUSH_MS} timer (see {@link applyLogBatch}).
   */
  #logBuffers = new Map<RepoId, OpLog[]>();
  /** One pending flush timer per dirty repo (cleared on flush/stop). */
  #logTimers = new Map<RepoId, ReturnType<typeof setTimeout>>();

  /**
   * Reversible-action stacks per repo, oldest first (pop from the end) and
   * capped at {@link MAX_UNDO_PER_REPO}. Session-only by design — nothing
   * here is persisted, and `clearLogs`/`clearHistory`'s closeTab cleanup
   * drops a repo's stack with it ({@link clearUndo}).
   */
  undoStacks: Record<RepoId, UiUndoEntry[]> = $state({});

  /**
   * Retires the auth dialog for an op that ended without an answer (see
   * {@link AuthStore.notifyOpFinished}). Injectable so tests can drive a
   * local AuthStore instead of the module singleton.
   */
  onOpFinished: (opId: string) => void = (opId) => authStore.notifyOpFinished(opId);

  #unregister: Array<() => void> = [];

  /**
   * Subscribes to `op-progress` + `op-log` events (registration is
   * idempotent; the subscription lifecycle lives in
   * `$lib/events/repoEvents`). Safe to call from every RepoView mount.
   */
  startOpsEvents(): void {
    if (this.#unregister.length > 0) return;
    this.#unregister = [
      onOpProgress((event) => this.applyProgress(event)),
      onOpLog((event) => this.applyLogBatch(event)),
    ];
  }

  /**
   * Applies one progress event: upserts the op, drops it when done (error
   * toasts first). Public so tests / future code can inject progress.
   * Flushes the repo's buffered log lines first — the done path marks the
   * session finished and the stale-clear deletes it, and both must see
   * (and not lose) every line that already arrived.
   */
  /**
   * Drops running entries whose first-seen timestamp is older than
   * {@link OP_STALE_MS} (orphaned by a dead daemon/connection — their
   * `done` will never arrive). Runs on every progress event; the ops
   * map is small, so the scan is effectively free.
   */
  #sweepStaleOps(): void {
    const now = Date.now();
    let changed = false;
    const ops = { ...this.ops };
    for (const [repoId, list] of Object.entries(this.ops)) {
      const kept = list.filter((op) => {
        const first = this.#firstSeenAt.get(op.op_id);
        if (first === undefined || now - first <= OP_STALE_MS) return true;
        this.#firstSeenAt.delete(op.op_id);
        changed = true;
        return false;
      });
      if (kept.length !== list.length) {
        if (kept.length === 0) delete ops[repoId];
        else ops[repoId] = kept;
      }
    }
    if (changed) this.ops = ops;
  }

  applyProgress(p: OpProgress): void {
    this.#sweepStaleOps();
    // Late progress for an op that was in flight when its repo closed:
    // drop it whole — it must not resurrect the ops entry or clear the
    // repo's tombstone (the matching `done` below still retires auth
    // dialogs and is history-guarded in `#recordHistory`).
    if (!p.done && this.#forgottenOps.has(p.op_id)) return;
    // Reads never chip (QA2-#6/#15): the daemon wrapper already stays
    // silent for them; this guards stray/older-daemon events.
    if (!p.done && READ_OP_KINDS.has(p.kind)) return;
    this.#flushLogBuffer(p.repo_id);
    if (p.done) {
      this.#finishLog(p);
      this.#recordHistory(p);
      // An auth dialog waiting on this op must not outlive it: the op
      // ended without an answer (cancelled / failed / dropped), so clear
      // the dialog now instead of showing it until the backend's own 120 s
      // prompt timeout.
      this.onOpFinished(p.op_id);
      if (p.error && !READ_OP_KINDS.has(p.kind)) {
        // A cancellation the user asked for is not a failure: announce it
        // as info so the strip/toast don't read as an error.
        if (isCancelledOp(p)) {
          toast("Cancelled", { kind: "info" });
        } else {
          // `p.error` may be the structured envelope (JSON string) — render
          // its human message (see `ipcErrorText`).
          toast(`${kindLabel(p.kind)} failed: ${ipcErrorText(p.error)}`, {
            kind: "error",
          });
        }
      }
      const remaining = this.ops[p.repo_id] ?? [];
      const kept = remaining.filter((op) => op.op_id !== p.op_id);
      const ops = { ...this.ops };
      if (kept.length === 0) delete ops[p.repo_id];
      else ops[p.repo_id] = kept;
      this.ops = ops;
      return;
    }

    this.#clearStaleLog(p);
    // A live progress event for a non-forgotten op: the repo is in use
    // again (reopened / reused id), so its tombstone comes off.
    this.#forgotten.delete(p.repo_id);
    const list = this.ops[p.repo_id] ?? [];
    const idx = list.findIndex((op) => op.op_id === p.op_id);
    if (idx === -1) this.#firstSeenAt.set(p.op_id, Date.now());
    // Unchanged progress (same kind/message/pct/error — the backend
    // re-emits these during long ops): skip the write entirely so
    // StatusBar/header deriveds don't re-run on every event tick.
    // `cancelling` is carried from the existing entry, so it cannot
    // differ here.
    const prev = idx === -1 ? undefined : list[idx];
    if (
      prev &&
      prev.kind === p.kind &&
      prev.message === p.message &&
      prev.pct === p.pct &&
      prev.error === p.error
    ) {
      return;
    }
    const entry: ActiveOp = {
      op_id: p.op_id,
      kind: p.kind,
      message: p.message,
      pct: p.pct,
      done: false,
      error: p.error,
      cancelling: idx === -1 ? false : list[idx]?.cancelling,
    };
    const next =
      idx === -1
        ? [...list, entry]
        : list.map((op, i) => (i === idx ? entry : op));
    this.ops = { ...this.ops, [p.repo_id]: next };
  }

  /**
   * Appends one raw output line from a hook/CLI op. A line from a different
   * op starts a fresh session (the strip always shows the newest output).
   * Synchronous single-line path — the `op-log` event subscription goes
   * through {@link applyLogBatch} instead.
   */
  applyLog(l: OpLog): void {
    if (this.#forgottenOps.has(l.op_id)) return;
    this.#forgotten.delete(l.repo_id);
    const current = this.logs[l.repo_id];
    const next: OpLogSession =
      current && current.op_id === l.op_id
        ? {
            ...current,
            lines: [...current.lines, l.line].slice(-MAX_LOG_LINES),
          }
        : {
            op_id: l.op_id,
            kind: l.kind,
            lines: [l.line],
            done: false,
            error: null,
          };
    this.logs = { ...this.logs, [l.repo_id]: next };
  }

  /**
   * The `op-log` event entry point: buffers per repo and flushes every
   * {@link OP_LOG_FLUSH_MS} — a flooding hook lands one `logs` write per
   * window instead of one per line. {@link applyProgress} (done /
   * stale-clear), {@link clearLogs} and {@link stop} flush or drop the
   * buffer synchronously, so nothing is lost across a terminal event.
   */
  applyLogBatch(l: OpLog): void {
    if (this.#forgottenOps.has(l.op_id)) return;
    this.#forgotten.delete(l.repo_id);
    const buffered = this.#logBuffers.get(l.repo_id);
    if (buffered !== undefined) {
      buffered.push(l);
    } else {
      this.#logBuffers.set(l.repo_id, [l]);
      this.#logTimers.set(
        l.repo_id,
        setTimeout(() => this.#flushLogBuffer(l.repo_id), OP_LOG_FLUSH_MS),
      );
    }
  }

  /** Applies buffered lines for `repoId` now (tests / flush-on-demand). */
  flushLogBuffer(repoId: RepoId): void {
    this.#flushLogBuffer(repoId);
  }

  /** Applies one repo's buffered batch as a single `logs` write. */
  #flushLogBuffer(repoId: RepoId): void {
    const buffered = this.#logBuffers.get(repoId);
    if (buffered === undefined) return;
    this.#dropLogBuffer(repoId);
    // Merge into ONE write: consecutive same-op lines join the session with
    // a single concat + tail slice; an op change inside the batch starts the
    // fresh session exactly like a solo line would.
    let session = this.logs[repoId] ?? null;
    let start = 0;
    while (start < buffered.length) {
      const first = buffered[start]!;
      if (session === null || session.op_id !== first.op_id) {
        session = {
          op_id: first.op_id,
          kind: first.kind,
          lines: [],
          done: false,
          error: null,
        };
      }
      let end = start + 1;
      while (end < buffered.length && buffered[end]!.op_id === first.op_id) end += 1;
      const lines = [
        ...session.lines,
        ...buffered.slice(start, end).map((line) => line.line),
      ].slice(-MAX_LOG_LINES);
      session = { ...session, lines };
      start = end;
    }
    if (session !== null) {
      this.logs = { ...this.logs, [repoId]: session };
    }
  }

  /** Drops one repo's buffer + timer WITHOUT applying (stop path). */
  #dropLogBuffer(repoId: RepoId): void {
    this.#logBuffers.delete(repoId);
    const timer = this.#logTimers.get(repoId);
    if (timer !== undefined) {
      clearTimeout(timer);
      this.#logTimers.delete(repoId);
    }
  }

  /** Latest log session for a repo, or `null` when nothing logged yet. */
  logsFor(repoId: RepoId): OpLogSession | null {
    return this.logs[repoId] ?? null;
  }

  /**
   * Dismiss the repo's log session (the next hook line starts a new one).
   * Drops any pending buffered lines without applying them so a timer flush
   * cannot resurrect the session or churn `this.logs` unnecessarily.
   */
  clearLogs(repoId: RepoId): void {
    this.#dropLogBuffer(repoId);
    if (this.logs[repoId] === undefined) return;
    const logs = { ...this.logs };
    delete logs[repoId];
    this.logs = logs;
  }

  /** Completed-op history for a repo, newest first (empty array when none). */
  historyFor(repoId: RepoId): OpHistoryEntry[] {
    return this.history[repoId] ?? [];
  }

  // -- Minimal UI undo (see UiUndoEntry) ---------------------------------------

  /** Records one reversible action for a repo (bounded, session-only). */
  pushUndo(repoId: RepoId, entry: UiUndoEntry): void {
    const stack = this.undoStacks[repoId] ?? [];
    const next = [...stack, entry].slice(-MAX_UNDO_PER_REPO);
    this.undoStacks = { ...this.undoStacks, [repoId]: next };
  }

  /** Reversible actions pending for a repo, oldest first (0 when none). */
  undoCount(repoId: RepoId): number {
    return this.undoStacks[repoId]?.length ?? 0;
  }

  /**
   * Pops the newest entry and reverses it: a stage entry re-runs stage with
   * the inverted selections; a checkpoint entry calls `checkpoint_restore`
   * (the backend restores the discard's snapshot and auto-checkpoints the
   * pre-restore state). While ANY op runs for the repo the undo is refused
   * (info toast, stack untouched) — the same mutating guard the panels
   * apply. The caller refreshes the repo status afterwards (ops.svelte
   * must not import the tab store — the tab store imports this module).
   * Returns the popped entry, or `null` when the stack was empty or the
   * undo was refused.
   */
  async runUndo(repoId: RepoId): Promise<UiUndoEntry | null> {
    const stack = this.undoStacks[repoId] ?? [];
    if (stack.length === 0) return null;
    if (this.busy(repoId)) {
      toast("Wait for the running op to finish, then undo again", { kind: "info" });
      return null;
    }
    const entry = stack[stack.length - 1]!;
    this.undoStacks = {
      ...this.undoStacks,
      [repoId]: stack.slice(0, -1),
    };
    try {
      if (entry.kind === "stage") {
        const inverse = invertStageEntry(entry);
        // The backend enqueues both directions under the same "stage" op
        // kind (the StatusPanel flow does exactly this for mixed actions).
        if (inverse.unstage.length > 0) {
          await stage(repoId, {
            targets: inverse.unstage.map((file) => ({ file })),
            unstage: true,
          });
        }
        if (inverse.restage.length > 0) {
          await stage(repoId, {
            targets: inverse.restage.map((file) => ({ file })),
            unstage: false,
          });
        }
      } else {
        await checkpointRestore(repoId, entry.checkpointId);
      }
    } catch (err) {
      toast(`Undo failed: ${describeError(err)}`, { kind: "error" });
      return entry; // consumed even on failure — the state may have moved
    }
    toast(`Undone: ${entry.label}`, { kind: "success" });
    return entry;
  }

  /** Drops a repo's undo stack (repo closed; test helper). */
  clearUndo(repoId: RepoId): void {
    if (!(repoId in this.undoStacks)) return;
    const stacks = { ...this.undoStacks };
    delete stacks[repoId];
    this.undoStacks = stacks;
  }

  /**
   * Drops the repo's completed-op history (the history twin of
   * {@link clearLogs}; `closeTab` calls it so history never outlives its
   * repo id and leaks into the next open of the same path).
   */
  clearHistory(repoId: RepoId): void {
    if (this.history[repoId] === undefined) return;
    const history = { ...this.history };
    delete history[repoId];
    this.history = history;
  }

  /**
   * Drops ALL per-repo op state — in-flight ops, log session (+ pending
   * buffered lines), completed history and the undo stack — and
   * tombstones the repo (see `#forgotten`) so a late `done` event for an
   * op that was running at close cannot resurrect its history entry.
   * Registered with the repo eviction registry below, so `closeTab`
   * drops this store's state through the same fan-out as every other
   * per-repo cache (its explicit `clearLogs`/`clearHistory`/`clearUndo`
   * calls stay as harmless no-ops after this runs).
   */
  clearRepo(repoId: RepoId): void {
    this.#forgotten.add(repoId);
    const active = this.ops[repoId] ?? [];
    for (const op of active) {
      this.#forgottenOps.add(op.op_id);
      this.#firstSeenAt.delete(op.op_id);
    }
    if (active.length > 0) {
      const ops = { ...this.ops };
      delete ops[repoId];
      this.ops = ops;
    }
    this.clearLogs(repoId); // also drops the pending log buffer + timer
    this.clearHistory(repoId);
    this.clearUndo(repoId);
  }

  /** A new op of the same kind discards the previous run's stale output. */
  #clearStaleLog(p: OpProgress): void {
    const current = this.logs[p.repo_id];
    if (!current || current.kind !== p.kind || current.op_id === p.op_id) return;
    this.clearLogs(p.repo_id);
  }

  /** Marks the log session finished when its op completes. */
  #finishLog(p: OpProgress): void {
    const current = this.logs[p.repo_id];
    if (!current || current.op_id !== p.op_id) return;
    this.logs = {
      ...this.logs,
      [p.repo_id]: { ...current, done: true, error: p.error },
    };
  }

  /**
   * Pushes one done op onto the repo's history ring (newest first, capped
   * at {@link MAX_HISTORY_PER_REPO}). `started_at` comes from the first
   * progress event seen for the op; when the done event IS the first one
   * (a store that restarted mid-op, or a fast op whose throttled progress
   * never fired), the entry records a zero duration rather than a wrong
   * one. Classification goes through {@link classifyOutcome}.
   */
  #recordHistory(p: OpProgress): void {
    // Late done event for a closed repo (or an op in flight when it
    // closed): the history entry died with the tab — never resurrect it.
    // A genuinely new op clears the tombstone in `applyProgress` /
    // `applyLog*` before its own done event arrives.
    if (this.#forgotten.has(p.repo_id) || this.#forgottenOps.has(p.op_id)) {
      this.#firstSeenAt.delete(p.op_id);
      this.#forgottenOps.delete(p.op_id);
      return;
    }
    const finishedAt = Date.now();
    const startedAt = this.#firstSeenAt.get(p.op_id) ?? finishedAt;
    this.#firstSeenAt.delete(p.op_id);
    const entry: OpHistoryEntry = {
      op_id: p.op_id,
      kind: p.kind,
      // Display text: the backend's error envelope (JSON string) renders as
      // its human message (`ipcErrorText`); raw strings pass through.
      message: ipcErrorText(p.message),
      outcome: classifyOutcome(p),
      error: p.error === null ? null : ipcErrorText(p.error),
      started_at: startedAt,
      finished_at: finishedAt,
    };
    this.history = {
      ...this.history,
      [p.repo_id]: [entry, ...(this.history[p.repo_id] ?? [])].slice(
        0,
        MAX_HISTORY_PER_REPO,
      ),
    };
  }

  /** Active ops for a repo (empty array when none). */
  opsFor(repoId: RepoId): ActiveOp[] {
    return this.ops[repoId] ?? [];
  }

  /** True while any op (of `kind` when given) runs for the repo. */
  busy(repoId: RepoId, kind?: string): boolean {
    const ops = this.opsFor(repoId);
    return kind === undefined
      ? ops.length > 0
      : ops.some((op) => op.kind === kind);
  }

  /**
   * Requests cancellation of one running op (backend `op_cancel`, M12
   * cooperative cancel — the op stops at its next checkpoint). Flags the op
   * `cancelling` first so the UI spins immediately; a `false` reply (op
   * already finished) or an IPC error un-flags it. Resolves `false` when
   * the op is unknown here.
   */
  async cancel(opId: string): Promise<boolean> {
    const repoId = Object.keys(this.ops).find((repo) =>
      this.ops[repo].some((op) => op.op_id === opId),
    );
    if (repoId === undefined) return false;
    this.#setCancelling(repoId, opId, true);
    try {
      const accepted = await opCancel(repoId, opId);
      if (!accepted) this.#setCancelling(repoId, opId, false);
      return accepted;
    } catch (err) {
      this.#setCancelling(repoId, opId, false);
      toast(`Cancel failed: ${describeError(err)}`, { kind: "error" });
      return false;
    }
  }

  /** Flips one op's `cancelling` flag (no-op when it already finished). */
  #setCancelling(repoId: RepoId, opId: string, cancelling: boolean): void {
    const list = this.ops[repoId] ?? [];
    const idx = list.findIndex((op) => op.op_id === opId);
    if (idx === -1) return;
    this.ops = {
      ...this.ops,
      [repoId]: list.map((op, i) =>
        i === idx ? { ...op, cancelling } : op,
      ),
    };
  }

  /** Deregisters and clears (test helper / teardown). */
  stop(): void {
    for (const unregister of this.#unregister) unregister();
    this.#unregister = [];
    for (const repoId of [...this.#logBuffers.keys()]) this.#dropLogBuffer(repoId);
    this.ops = {};
    this.logs = {};
    this.history = {};
    this.undoStacks = {};
    this.#firstSeenAt.clear();
    this.#forgotten.clear();
    this.#forgottenOps.clear();
  }
}

/** The application-wide op store. */
export const opStore = new OpStore();

// Per-repo cache: registers with the eviction registry so `closeTab`
// (the single choke point) drops all op state for the closed repo —
// including the in-flight ops map the explicit clear* calls never
// touched — and tombstones it against late done-events.
registerRepoEvictor((repoId) => opStore.clearRepo(repoId));

// Standalone function API over the singleton (what components import). --

export function startOpsEvents(): void {
  opStore.startOpsEvents();
}

export function opsFor(repoId: RepoId): ActiveOp[] {
  return opStore.opsFor(repoId);
}

export function busy(repoId: RepoId, kind?: string): boolean {
  return opStore.busy(repoId, kind);
}

/** Requests cancellation of one running op (see `OpStore.cancel`). */
export function cancelOp(opId: string): Promise<boolean> {
  return opStore.cancel(opId);
}

export function opLogsFor(repoId: RepoId): OpLogSession | null {
  return opStore.logsFor(repoId);
}

/** Completed-op history for a repo, newest first (see `OpStore.history`). */
export function opHistoryFor(repoId: RepoId): OpHistoryEntry[] {
  return opStore.historyFor(repoId);
}

export function clearOpLogs(repoId: RepoId): void {
  opStore.clearLogs(repoId);
}

/** Records one reversible UI action (see {@link UiUndoEntry}). */
export function pushUndoAction(repoId: RepoId, entry: UiUndoEntry): void {
  opStore.pushUndo(repoId, entry);
}

/** Reversible actions pending for a repo (see {@link OpStore.undoCount}). */
export function undoCountFor(repoId: RepoId): number {
  return opStore.undoCount(repoId);
}

/**
 * Pops and reverses the newest UI action; the caller refreshes the repo
 * status afterwards (see {@link OpStore.runUndo}).
 */
export function runUndoFor(repoId: RepoId): Promise<UiUndoEntry | null> {
  return opStore.runUndo(repoId);
}

/** Drops a repo's undo stack (repo closed; see {@link OpStore.clearUndo}). */
export function clearUndoFor(repoId: RepoId): void {
  opStore.clearUndo(repoId);
}

// ---------------------------------------------------------------------------
// Auth
// ---------------------------------------------------------------------------

/** Credentials handed back to the backend by the auth dialog. */
export interface AuthAnswerPayload {
  username?: string;
  password?: string;
  /** Persist the credentials in the keyring (default false). */
  store?: boolean;
}

export class AuthStore {
  /** The auth request the dialog is showing, or `null` when none pending. */
  pending: AuthRequest | null = $state(null);

  #queue: AuthRequest[] = [];
  /** op_id → queue arrival (ms), for {@link pruneStale}. */
  #queuedAt = new Map<string, number>();
  #waiters = new Map<string, Array<(answer: AuthAnswerPayload | null) => void>>();
  #unregister: (() => void) | null = null;

  /**
   * Subscribes to `auth-request` events (registration is idempotent; the
   * subscription lifecycle lives in `$lib/events/repoEvents`). Safe to call
   * from every RepoView mount.
   */
  startAuthEvents(): void {
    if (this.#unregister !== null) return;
    this.#unregister = onAuthRequest((request) => this.handleRequest(request));
  }

  /**
   * Registers an incoming request (public for tests): queues it and shows
   * it as soon as no other request is on screen.
   */
  handleRequest(request: AuthRequest): void {
    this.pruneStale();
    this.#queuedAt.set(request.op_id, Date.now());
    this.#queue.push(request);
    if (this.pending === null) this.pending = this.#queue.shift() ?? null;
  }

  /**
   * The op behind an auth request ended without an answer (cancelled,
   * failed, dropped by a closing queue). The dialog for that op must not
   * outlive it: remove it (showing or queued), resolve its waiters with
   * `null`, and surface the next queued request. Without this the dialog
   * stayed on screen forever whenever the op died before answering —
   * until the backend's own 120 s prompt timeout, which only helps the
   * net op, not the FE's dialog state.
   */
  notifyOpFinished(opId: string): void {
    let removed = false;
    if (this.pending?.op_id === opId) {
      this.pending = null;
      removed = true;
    }
    const before = this.#queue.length;
    this.#queue = this.#queue.filter((r) => r.op_id !== opId);
    removed = removed || this.#queue.length !== before;
    if (!removed) return;
    this.#queuedAt.delete(opId);
    this.#resolveWaiters(opId, null);
    if (this.pending === null) this.pending = this.#queue.shift() ?? null;
  }

  /**
   * Drops requests older than {@link AUTH_PROMPT_TIMEOUT_MS} — the backend
   * expires an unanswered prompt after 120 s (remote/prompts.rs), so a
   * dialog showing one can no longer be answered. Called on every event
   * touching the store (same no-timer pattern as RemoteDeviceStore).
   */
  pruneStale(now: number = Date.now()): void {
    for (const [opId, at] of this.#queuedAt) {
      if (now - at > AUTH_PROMPT_TIMEOUT_MS) this.notifyOpFinished(opId);
    }
  }

  /**
   * Resolves when this op's dialog is answered (with the payload) or
   * cancelled (with `null`). Multiple waiters are fine.
   */
  whenAnswered(opId: string): Promise<AuthAnswerPayload | null> {
    return new Promise((resolve) => {
      const list = this.#waiters.get(opId) ?? [];
      list.push(resolve);
      this.#waiters.set(opId, list);
    });
  }

  /**
   * Dialog submit: sends the credentials via `auth_respond` (backend
   * continues the op), resolves waiters, advances to the next queued
   * request. Never throws.
   */
  async answer(payload: AuthAnswerPayload): Promise<void> {
    const request = this.pending;
    if (!request) return;
    this.#advance();
    this.#queuedAt.delete(request.op_id);
    await this.#respond(request, payload);
    this.#resolveWaiters(request.op_id, payload);
  }

  /**
   * Dialog cancel: answers with empty credentials so the backend aborts
   * the op, resolves waiters with `null`, advances the queue. Never throws.
   */
  async dismiss(): Promise<void> {
    const request = this.pending;
    if (!request) return;
    this.#advance();
    this.#queuedAt.delete(request.op_id);
    await this.#respond(request, null);
    this.#resolveWaiters(request.op_id, null);
  }

  /** Deregisters and clears everything (test helper / teardown). */
  stop(): void {
    this.#unregister?.();
    this.#unregister = null;
    this.#queue = [];
    this.#queuedAt.clear();
    this.pending = null;
    this.#resolveWaitersAll(null);
  }

  #advance(): void {
    this.pending = this.#queue.shift() ?? null;
  }

  async #respond(request: AuthRequest, payload: AuthAnswerPayload | null): Promise<void> {
    try {
      await authRespond(
        request.op_id,
        payload?.username,
        payload?.password,
        payload?.store ?? false,
      );
    } catch (err: unknown) {
      toast(`Auth failed: ${describeError(err)}`, { kind: "error" });
    }
  }

  #resolveWaiters(opId: string, value: AuthAnswerPayload | null): void {
    const list = this.#waiters.get(opId);
    if (!list) return;
    this.#waiters.delete(opId);
    for (const resolve of list) resolve(value);
  }

  #resolveWaitersAll(value: AuthAnswerPayload | null): void {
    for (const [opId, list] of this.#waiters) {
      this.#waiters.delete(opId);
      for (const resolve of list) resolve(value);
    }
  }
}

/** The application-wide auth store. */
export const authStore = new AuthStore();

export function startAuthEvents(): void {
  authStore.startAuthEvents();
}
