/**
 * Shared network verbs for repository sync entry points.
 *
 * The header quick actions and the command palette both fetch/pull/push, so
 * remote selection and option construction live here exactly once. The
 * module is plain TypeScript: it reads no UI state, which keeps the mapping
 * testable and lets each surface phrase progress/success for its own context.
 *
 * Two cross-cutting behaviors live here so every surface gets them without
 * per-caller wiring:
 * - an in-flight guard ({@link dedupeSync}) so overlapping surfaces cannot
 *   queue duplicate syncs for one repo behind the backend's serial queue;
 * - diverged pull/push recovery: a diverged failure toasts the SAME
 *   "<Verb> failed: …" message the caller (and the op store) are about to
 *   toast — the toast coalescer's echo window merges byte-identical
 *   messages and keeps the freshest action, so one toast carries
 *   "Pull with rebase" / "Pull with merge" / "Push with lease" buttons.
 *   Errors still reject to the caller unchanged.
 *
 * Preconditions are returned as {@link SyncOutcome} skips instead of thrown
 * errors: "no remote configured" / "detached HEAD" are ordinary repo states,
 * not failures. Backend/network errors still reject and belong to the caller.
 *
 * Background auto-fetch calls the IPC client directly
 * (`stores/autofetch.svelte.ts`), so it neither enters nor is blocked by
 * this guard; its own per-repo tracking stays authoritative there.
 */

import {
  describeError,
  isDivergedPullError,
  isDivergedPushError,
} from "$lib/errors";
import { fetchRepo, pullRepo, pushRepo } from "$lib/ipc/client";
import type {
  FetchOptions,
  NetStats,
  PullOptions,
  PushOptions,
  RemoteInfo,
  RepoId,
} from "$lib/ipc/types";
import { remotesFor } from "$lib/stores/refs.svelte";
import { toast, type ToastAction } from "$lib/toast";

/** The three sync verbs the quick actions expose. */
export type SyncVerb = "fetch" | "pull" | "push";

/** A sync that ran to completion. */
export interface SyncDone {
  kind: "done";
  /** Remote that was used (the repo's primary remote). */
  remote: string;
  stats: NetStats;
}

/** Why a sync was not attempted. */
export type SyncSkipReason = "no-remote" | "no-branch";

/** A sync that was skipped before touching the network. */
export interface SyncSkipped {
  kind: "skipped";
  reason: SyncSkipReason;
}

/** Result of a sync attempt: completed or precondition-skipped. */
export type SyncOutcome = SyncDone | SyncSkipped;

/**
 * Quick fetches prune deleted remote refs, matching the Remotes panel's
 * default (the palette's plain fetch command passes `false` explicitly).
 */
export const QUICK_FETCH_PRUNE = true;

/**
 * Picks the remote quick actions target: `origin` when configured, else the
 * first remote. `null` means the repo has no remote at all.
 */
export function primaryRemoteName(
  configured: readonly RemoteInfo[],
): string | null {
  return (
    (configured.find((remote) => remote.name === "origin") ?? configured[0])
      ?.name ?? null
  );
}

/** Fetch options for one remote (`refs: []` = every ref). */
export function fetchOptions(remote: string, prune: boolean): FetchOptions {
  return { remote, prune, refs: [], depth: null };
}

/** How a diverged pull is reconciled: ff-only (safe default), rebase, merge. */
export type PullMode = "ff" | "rebase" | "merge";

/**
 * Pull options for one mode. `ff` is the safe default (fast-forward only,
 * no rebase); `merge` is the backend default (merge, favoring ff);
 * `rebase` replays local commits onto the fetched tip.
 */
export function pullOptions(
  remote: string,
  branch: string,
  mode: PullMode = "ff",
): PullOptions {
  return {
    remote,
    branch,
    ff_only: mode === "ff",
    rebase: mode === "rebase",
  };
}

/**
 * Single-branch push options. Plain by default: no force, no upstream
 * changes, no deletes/tags.
 *
 * A requested force is sent as force-with-lease, never plain force: the
 * backend leases a branch ref only when the remote still matches the
 * last-fetched tracking ref (src-tauri/src/engine/netops.rs
 * `lease_expectation`). The lease MUST ride alone (`force: false`): on the
 * default-branch push lane a `+` refspec silently cancels the lease
 * (netops.rs push_impl_ext), the CLI-lane flag builder would emit both
 * flags (cli.rs `build_push_args`), and the remote engine gives plain
 * force precedence over the lease (remote/engine.rs `push`). Lease-only
 * is the combination every backend lease path/test constructs.
 */
export function pushOptions(
  remote: string,
  branch: string,
  force = false,
): PushOptions {
  return {
    remote,
    branch,
    force: false,
    force_with_lease: force,
    set_upstream: false,
    refs: [],
    tags: false,
    delete: false,
    atomic: false,
  };
}

/** Resolves the repo's primary remote name, or `null` when none is set. */
export async function primaryRemote(repoId: RepoId): Promise<string | null> {
  return primaryRemoteName(await remotesFor(repoId));
}

// -- in-flight guard -----------------------------------------------------------

/**
 * Promises of syncs currently running, keyed by repo + verb + variant
 * (fetch prune flag, pull mode, push force flag — variants change the
 * operation, so they are distinct families; plain verbs are distinct too:
 * a pull deduped onto a fetch would report the wrong verb to its caller).
 * Callers already await, so a duplicate call returns the SAME promise
 * instead of issuing a second IPC behind the backend's serial queue.
 * Entries clear on settle (success or failure), identity-checked so a
 * finishing run never evicts a newer one.
 */
const inFlight = new Map<string, Promise<SyncOutcome>>();

function dedupeSync(
  key: string,
  run: () => Promise<SyncOutcome>,
): Promise<SyncOutcome> {
  const existing = inFlight.get(key);
  if (existing !== undefined) return existing;
  const promise = run();
  inFlight.set(key, promise);
  const clear = (): void => {
    if (inFlight.get(key) === promise) inFlight.delete(key);
  };
  void promise.then(clear, clear);
  return promise;
}

// -- diverged recovery -----------------------------------------------------------

const VERB_LABELS: Record<SyncVerb, string> = {
  fetch: "Fetch",
  pull: "Pull",
  push: "Push",
};

/**
 * The failure line every surface toasts for a rejected sync
 * ("Pull failed: …" — header, status bar, op store, palette). The
 * recovery toast MUST use this byte-identical text: the toast coalescer
 * merges identical message+kind within its echo window and keeps the
 * freshest action, so the caller's own toast and this one become a
 * single toast carrying the recovery buttons.
 */
export function syncFailureMessage(verb: SyncVerb, err: unknown): string {
  return `${VERB_LABELS[verb]} failed: ${describeError(err)}`;
}

/** Runs a recovery pull from a toast button; toasts its own outcome. */
async function runPullRecovery(
  repoId: RepoId,
  branch: string,
  mode: PullMode,
): Promise<void> {
  try {
    const outcome = await pullCurrentBranch(repoId, branch, mode);
    if (outcome.kind === "skipped") {
      toast(syncSkipMessage(outcome.reason, "pull"), { kind: "error" });
      return;
    }
    toast(syncSuccessMessage("pull", outcome, branch), { kind: "success" });
  } catch (err) {
    // A pull that fails diverged again already offered fresh recovery
    // actions from inside pullCurrentBranch (same message, coalesced);
    // this line covers every other failure shape byte-identically.
    toast(syncFailureMessage("pull", err), { kind: "error" });
  }
}

/** Runs a recovery (lease) push from a toast button; toasts its outcome. */
async function runPushRecovery(repoId: RepoId, branch: string): Promise<void> {
  try {
    const outcome = await pushCurrentBranch(repoId, branch, true);
    if (outcome.kind === "skipped") {
      toast(syncSkipMessage(outcome.reason, "push"), { kind: "error" });
      return;
    }
    toast(syncSuccessMessage("push", outcome, branch), { kind: "success" });
  } catch (err) {
    toast(syncFailureMessage("push", err), { kind: "error" });
  }
}

/**
 * Offers recovery actions for a diverged failure, then lets the caller
 * toast/rethrow as usual. Pull offers the modes the failed attempt did
 * not use; push offers force-with-lease unless the attempt already leased.
 */
function offerDivergedRecovery(
  verb: "pull" | "push",
  repoId: RepoId,
  branch: string,
  attempted: PullMode | boolean,
  err: unknown,
): void {
  const message = syncFailureMessage(verb, err);
  if (verb === "pull" && isDivergedPullError(err)) {
    const actions: ToastAction[] = [];
    if (attempted !== "rebase") {
      actions.push({
        label: "Pull with rebase",
        run: () => void runPullRecovery(repoId, branch, "rebase"),
      });
    }
    if (attempted !== "merge") {
      actions.push({
        label: "Pull with merge",
        run: () => void runPullRecovery(repoId, branch, "merge"),
      });
    }
    if (actions.length > 0) toast(message, { kind: "error", actions });
  } else if (
    verb === "push" &&
    attempted === false &&
    isDivergedPushError(err)
  ) {
    toast(message, {
      kind: "error",
      action: {
        label: "Push with lease",
        run: () => void runPushRecovery(repoId, branch),
      },
    });
  }
}

/**
 * Offers the diverged-push lease recovery for a DIRECT `pushRepo` failure
 * on surfaces that bypass {@link pushCurrentBranch} (branch ops, the
 * Remote Panel — task 1.17): toasts the byte-identical sync failure line
 * ("Push failed: …") carrying a "Push with lease" action. Returns whether
 * it offered (false when the attempt already leased or the error isn't a
 * diverged-push rejection) so callers can fall back to their own failure
 * toast instead of double-toasting.
 */
export function offerPushLeaseRecovery(
  repoId: RepoId,
  branch: string,
  attemptedLease: boolean,
  err: unknown,
): boolean {
  if (attemptedLease || !isDivergedPushError(err)) return false;
  offerDivergedRecovery("push", repoId, branch, false, err);
  return true;
}

/**
 * Fetches the repo's primary remote. Skips with `no-remote` instead of
 * erroring when the repository has no remote configured. Concurrent
 * calls for the same repo/prune share one network operation.
 */
export function fetchDefaultRemote(
  repoId: RepoId,
  prune: boolean = QUICK_FETCH_PRUNE,
): Promise<SyncOutcome> {
  return dedupeSync(`${repoId}\u0000fetch\u0000${String(prune)}`, async () => {
    const remote = await primaryRemote(repoId);
    if (remote === null) return { kind: "skipped", reason: "no-remote" };
    const stats = await fetchRepo(repoId, fetchOptions(remote, prune));
    return { kind: "done", remote, stats };
  });
}

/**
 * Pulls `branch` from the repo's primary remote (ff-only by default;
 * `mode` selects rebase/merge reconciliation). Detached HEAD / an
 * unknown branch and a missing remote are returned as skips. A diverged
 * ff-only failure offers rebase/merge recovery on the failure toast
 * (see the module doc) and still rejects. Concurrent calls for the
 * same repo/mode share one network operation.
 */
export function pullCurrentBranch(
  repoId: RepoId,
  branch: string | null | undefined,
  mode: PullMode = "ff",
): Promise<SyncOutcome> {
  return dedupeSync(`${repoId}\u0000pull\u0000${mode}`, async () => {
    if (!branch) return { kind: "skipped", reason: "no-branch" };
    const remote = await primaryRemote(repoId);
    if (remote === null) return { kind: "skipped", reason: "no-remote" };
    try {
      const stats = await pullRepo(repoId, pullOptions(remote, branch, mode));
      return { kind: "done", remote, stats };
    } catch (err) {
      offerDivergedRecovery("pull", repoId, branch, mode, err);
      throw err;
    }
  });
}

/**
 * Pushes `branch` to the repo's primary remote. Detached HEAD / an unknown
 * branch and a missing remote are returned as skips. `force` requests a
 * force-with-lease push (see {@link pushOptions}); the default is a plain
 * push. A non-fast-forward rejection offers "Push with lease" recovery
 * on the failure toast (see the module doc) and still rejects.
 * Concurrent calls for the same repo/force flag share one operation.
 */
export function pushCurrentBranch(
  repoId: RepoId,
  branch: string | null | undefined,
  force = false,
): Promise<SyncOutcome> {
  return dedupeSync(`${repoId}\u0000push\u0000${String(force)}`, async () => {
    if (!branch) return { kind: "skipped", reason: "no-branch" };
    const remote = await primaryRemote(repoId);
    if (remote === null) return { kind: "skipped", reason: "no-remote" };
    try {
      const stats = await pushRepo(repoId, pushOptions(remote, branch, force));
      return { kind: "done", remote, stats };
    } catch (err) {
      offerDivergedRecovery("push", repoId, branch, force, err);
      throw err;
    }
  });
}

/** "up to date" / "1 ref updated" / "3 refs updated" for a completed sync. */
export function netStatsSummary(stats: NetStats): string {
  const count = stats.updated_refs.length;
  if (count === 0) return "up to date";
  return `${count} ref${count === 1 ? "" : "s"} updated`;
}

/**
 * Success toast text for a completed sync. `branch` is only used by
 * pull/push; fetch names just the remote.
 */
export function syncSuccessMessage(
  verb: SyncVerb,
  done: SyncDone,
  branch: string | null = null,
): string {
  const refs = netStatsSummary(done.stats);
  switch (verb) {
    case "fetch":
      return `Fetched ${done.remote} (${refs})`;
    case "pull":
      return `Pulled ${branch ? `${done.remote}/${branch}` : done.remote} (${refs})`;
    case "push":
      return `Pushed ${branch ? `${branch} to ` : ""}${done.remote} (${refs})`;
  }
}

/** Human-readable reason when a sync was skipped before any network I/O. */
export function syncSkipMessage(
  reason: SyncSkipReason,
  verb: SyncVerb,
): string {
  return reason === "no-remote"
    ? "No remote configured for this repository"
    : `No current branch to ${verb}`;
}
