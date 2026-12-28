/**
 * Pure model for the reset dialog's pushed-commit awareness (no Svelte, no
 * IPC imports beyond types — fully tested).
 *
 * A right-click reset targets a commit the user picked in history. Before
 * confirming, the dialog needs to know what that reset will do to the
 * branch and — critically — which of the commits it removes are already on
 * a remote: a reset NEVER removes commits from the remote, so a soft/hard
 * reset over pushed work silently strands it locally (the branch and its
 * upstream diverge; the next push needs force, the next pull merges the
 * "removed" commits back in).
 *
 * `computeResetPlan` turns gathered facts into the plan the dialog renders
 * and gates on; `gatherResetFacts` collects those facts over an injectable
 * `ipc` object so the pure parts run in tests without mocking modules.
 */

import type {
  BranchInfo,
  CommitInfo,
  LogFilter,
  LogPage,
  RemoteContains,
  ResetKind,
} from "$lib/ipc/types";
import { resetIsDestructive } from "./safetyModel";

/** What a reset will do to the branch, at the commit level. */
export type ResetPlanKind = "noop" | "forward" | "undo" | "diverged";

/** Facts gathered per dialog-open (see {@link gatherResetFacts}). */
export interface ResetFacts {
  /** HEAD commit sha; `null` when unborn/unknown. */
  head: string | null;
  /** Checked-out branch name; `null` = detached HEAD (or lookup failed). */
  branch: string | null;
  /** The target's canonical commit sha; `null` when it does not resolve. */
  targetSha: string | null;
  /** The target's own commit (display spare); `null` when unresolved. */
  targetInfo: CommitInfo | null;
  /** merge-base(head, target) === target — `null` = unknown. */
  targetIsAncestorOfHead: boolean | null;
  /** merge-base(head, target) === head — `null` = unknown. */
  headIsAncestorOfTarget: boolean | null;
  /** Commits the reset removes (`target..head`), newest first. */
  removed: CommitInfo[];
  /** True when the removed list hit the fetch cap (more may exist). */
  removedTruncated: boolean;
  /** Commits a forward reset gains (`head..target`) — count only. */
  forward: CommitInfo[];
  forwardTruncated: boolean;
  /** Containment row per queried sha (see `repo_remote_contains`). */
  contained: Map<string, RemoteContains>;
}

/** Plan the dialog renders and gates its confirm button on. */
export interface ResetPlan {
  kind: ResetPlanKind;
  removedCount: number;
  /** Removed commits at least one remote holds (they survive the reset). */
  pushedCount: number;
  /** Union of remotes holding removed commits, sorted. */
  pushedRemotes: string[];
  /** True when ANY input was unverifiable — the UI assumes "pushed". */
  unknown: boolean;
  touchesPushed: boolean;
  /** Ack checkbox required (pushed work touched, or unknown). */
  requiresAck: boolean;
  /** Type-to-confirm required (pushed work + destructive mode). */
  requiresPhrase: boolean;
  destructive: boolean;
  /** Phrase to type; the branch name, or "reset" when detached. */
  confirmPhrase: string | null;
}

/** Per-spec plan input: plain data, no IPC handles. */
export interface ResetPlanInput {
  head: string | null;
  target: string;
  /** null = unknown (merge-base failed / unrelated). */
  targetIsAncestorOfHead: boolean | null;
  headIsAncestorOfTarget: boolean | null;
  removed: CommitInfo[];
  /** Containment rows by sha; a MISSING row means "never checked". */
  contained: Map<string, RemoteContains>;
  branch: string | null;
  dirtyPaths: number;
  mode: ResetKind;
  removedTruncated: boolean;
}

/**
 * Hard cap of the whole removed-range fetch: 200 commits shown plus one
 * overflow row that flips `removedTruncated` (backend `LogFilter.limit`).
 */
export const REMOVED_RANGE_LIMIT = 201;

/** Backend per-call cap of `repo_remote_contains`. */
export const CONTAINS_CALL_CAP = 64;

/** IPC surface `gatherResetFacts` needs — injectable for unit tests. */
export interface ResetPlanIpc {
  mergeBase(repoId: string, a: string, b: string): Promise<string | null>;
  /** One capped log walk, pages accumulated (resolves when it ends). */
  logCommits(repoId: string, filter: LogFilter): Promise<LogPage>;
  remoteContains(repoId: string, shas: string[]): Promise<RemoteContains[]>;
  branches(repoId: string): Promise<BranchInfo[]>;
}

/**
 * Gathers everything the plan needs for `target` (any commit-ish; the
 * canonical sha comes back in `targetSha`). Throws when a load-bearing
 * fetch fails — the caller shows a notice and falls back to the cautious
 * plan. Containment is queried for the target plus the (deduped) removed
 * commits in ONE call capped at 64 shas; removed commits beyond the cap
 * stay unqueried and read as unknown downstream (big resets say "couldn't
 * verify" instead of silently under-reporting pushed work).
 */
export async function gatherResetFacts(
  repoId: string,
  target: string,
  ipc: ResetPlanIpc,
): Promise<ResetFacts> {
  const [headPage, targetPage, branchList] = await Promise.all([
    // `refs: ["HEAD"]` + limit 1: a single-commit lookup — HEAD's sha on
    // every lane (branch lists cannot answer for a detached HEAD).
    ipc.logCommits(repoId, {
      regex: false,
      refs: ["HEAD"],
      follow: false,
      limit: 1,
    }),
    ipc.logCommits(repoId, {
      regex: false,
      refs: [target],
      follow: false,
      limit: 1,
    }),
    ipc.branches(repoId),
  ]);
  const head = headPage.commits[0]?.sha ?? null;
  const targetInfo = targetPage.commits[0] ?? null;
  const targetSha = targetInfo?.sha ?? null;
  const branch = branchList.find((b) => b.is_head)?.name ?? null;

  // Ancestry off the merge base: base === target ⇒ target sits under HEAD
  // (undo direction); base === head ⇒ HEAD under target (forward). A null
  // base (unrelated histories) or a failed call leaves both unknown.
  let targetIsAncestorOfHead: boolean | null = null;
  let headIsAncestorOfTarget: boolean | null = null;
  if (head !== null && targetSha !== null) {
    const base = await ipc
      .mergeBase(repoId, head, targetSha)
      .catch(() => null);
    if (base !== null) {
      targetIsAncestorOfHead = base === targetSha;
      headIsAncestorOfTarget = base === head;
    }
  }

  // The removed range `target..head` — everything the branch loses. Not a
  // no-op and not a pure forward move ⇒ fetch (diverged removes the
  // HEAD-only side too, so its count is wanted just as much).
  let removed: CommitInfo[] = [];
  let removedTruncated = false;
  if (
    head !== null &&
    targetSha !== null &&
    head !== targetSha &&
    headIsAncestorOfTarget !== true
  ) {
    const page = await ipc.logCommits(repoId, {
      regex: false,
      refs: [head],
      follow: false,
      exclude_refs: [targetSha],
      limit: REMOVED_RANGE_LIMIT,
    });
    removed = page.commits;
    removedTruncated = removed.length >= REMOVED_RANGE_LIMIT;
  }

  // A forward reset gains `head..target`; only the COUNT is rendered
  // ("moves the branch forward N commits — no commits are removed"), but
  // it comes from the same capped walk shape.
  let forward: CommitInfo[] = [];
  let forwardTruncated = false;
  if (
    head !== null &&
    targetSha !== null &&
    head !== targetSha &&
    headIsAncestorOfTarget === true
  ) {
    const page = await ipc.logCommits(repoId, {
      regex: false,
      refs: [targetSha],
      follow: false,
      exclude_refs: [head],
      limit: REMOVED_RANGE_LIMIT,
    });
    forward = page.commits;
    forwardTruncated = forward.length >= REMOVED_RANGE_LIMIT;
  }

  const contained = new Map<string, RemoteContains>();
  if (targetSha !== null) {
    const shas = [...new Set([targetSha, ...removed.map((c) => c.sha)])].slice(
      0,
      CONTAINS_CALL_CAP,
    );
    try {
      for (const row of await ipc.remoteContains(repoId, shas)) {
        contained.set(row.sha, row);
      }
    } catch {
      // Whole check failed: leave the map empty — every row reads as
      // unknown downstream, which is the cautious direction.
    }
  }

  return {
    head,
    branch,
    targetSha,
    targetInfo,
    targetIsAncestorOfHead,
    headIsAncestorOfTarget,
    removed,
    removedTruncated,
    forward,
    forwardTruncated,
    contained,
  };
}

/**
 * The plan for a reset, from gathered facts. Rules:
 * - kind: noop (target === head) | forward (HEAD under target) |
 *   undo (target under HEAD) | diverged (neither, or either unknown).
 * - pushed = a remote-tracking ref reaches the commit; those commits are
 *   NOT removed by the reset — the remote keeps them.
 * - unknown: any unverifiable input (missing containment row, `unknown`
 *   row, unknown ancestry). The UI must assume pushed.
 * - requiresAck: pushed work touched — OR unknown (can't prove it isn't).
 *   A checkbox, any mode: even a soft reset strands pushed work locally.
 * - requiresPhrase: type-to-confirm, only when pushed work + a destructive
 *   mode (hard/keep/merge) meet.
 */
export function computeResetPlan(input: ResetPlanInput): ResetPlan {
  const { head, target } = input;
  const kind: ResetPlanKind =
    head !== null && target === head
      ? "noop"
      : input.headIsAncestorOfTarget === true
        ? "forward"
        : input.targetIsAncestorOfHead === true
          ? "undo"
          : "diverged";

  let pushedCount = 0;
  const pushedRemoteSet = new Set<string>();
  // Unknown until proven otherwise: ancestry nulls mean the whole shape of
  // the reset (and thus the removed set) was never established.
  let unknown =
    input.targetIsAncestorOfHead === null ||
    input.headIsAncestorOfTarget === null;
  for (const commit of input.removed) {
    const row = input.contained.get(commit.sha);
    if (row === undefined || row.unknown) unknown = true;
    if (row !== undefined && row.remotes.length > 0) {
      pushedCount += 1;
      for (const name of row.remotes) pushedRemoteSet.add(name);
    }
  }

  const pushedRemotes = [...pushedRemoteSet].sort();
  const touchesPushed = pushedCount > 0;
  const destructive = resetIsDestructive(input.mode);
  // Unknown ⇒ maybe pushed ⇒ the ack is the cautious path (this is the
  // fallback the dialog leans on when gathering failed outright).
  const requiresAck = touchesPushed || unknown;
  const requiresPhrase = touchesPushed && destructive;
  return {
    kind,
    removedCount: input.removed.length,
    pushedCount,
    pushedRemotes,
    unknown,
    touchesPushed,
    requiresAck,
    requiresPhrase,
    destructive,
    confirmPhrase: input.branch ?? "reset",
  };
}

/**
 * The cautious plan for a failed gather: nothing verified, everything
 * unknown, ack required. The dialog pairs it with a one-line notice.
 */
export function cautiousResetPlan(mode: ResetKind): ResetPlan {
  return computeResetPlan({
    head: null,
    target: "",
    targetIsAncestorOfHead: null,
    headIsAncestorOfTarget: null,
    removed: [],
    contained: new Map(),
    branch: null,
    dirtyPaths: 0,
    mode,
    removedTruncated: false,
  });
}
