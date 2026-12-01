/**
 * Multi-repository batch execution engine for the Repository Overview.
 *
 * Runs built-in git maintenance / sync operations (VS Code-style Sync:
 * fetch --prune + fast-forward pull, Fetch, Pull, Push, Git Prune, Git GC,
 * Worktree Prune, Pack Refs, Commit Graph, Fsck) and user-defined custom
 * shell commands across any selection of repositories with bounded concurrency.
 *
 * Session policy:
 * - Repos that already have a live `repoId` (open tabs or warmed Overview rows)
 *   reuse that session directly without closing it afterwards.
 * - Summary-tier repos open a transient backend session for the duration of
 *   their single action and close it in `finally`, so batching across 30 repos
 *   never leaks 30 persistent file watchers.
 *
 * Pure TypeScript with injectable IPC seams (`BatchDeps`) for deterministic
 * unit testing in `overviewBatch.test.ts`.
 */

import {
  actionCancel,
  actionRun,
  closeRepo,
  maintenanceRun,
  openRepo,
  remoteRepoOpen,
  repoStatus,
  worktreePrune,
} from "$lib/ipc/client";
import { onActionOutput } from "$lib/events/repoEvents";
import type { ActionOutputEvent, RepoId, RepoStatus } from "$lib/ipc/types";
import {
  fetchDefaultRemote,
  netStatsSummary,
  pullCurrentBranch,
  pushCurrentBranch,
  syncSkipMessage,
  type SyncOutcome,
} from "$lib/git/sync";
import { parseSshUri } from "$lib/stores/tabs.svelte";
import { describeError } from "$lib/errors";

/** Max concurrent repo operations per batch run. */
export const BATCH_CONCURRENCY = 3;

/** Max stdout/stderr lines captured per repo for custom shell actions. */
const MAX_CAPTURE_LINES = 300;

export type BuiltinBatchActionId =
  | "sync"
  | "fetch"
  | "pull"
  | "push"
  | "prune"
  | "gc"
  | "worktree-prune"
  | "pack-refs"
  | "commit-graph"
  | "fsck";

export interface BuiltinBatchActionDef {
  id: BuiltinBatchActionId;
  label: string;
  shortLabel: string;
  description: string;
  category: "sync" | "maintenance";
  /** Shown directly on the toolbar vs inside the "More" dropdown. */
  primary?: boolean;
}

export const BUILTIN_BATCH_ACTIONS: readonly BuiltinBatchActionDef[] = [
  {
    id: "sync",
    label: "Sync (Fetch & Pull)",
    shortLabel: "Sync",
    description: "Fetch with --prune and fast-forward pull incoming commits",
    category: "sync",
    primary: true,
  },
  {
    id: "fetch",
    label: "Fetch (--prune)",
    shortLabel: "Fetch",
    description: "Fetch from primary remote and prune deleted remote refs",
    category: "sync",
    primary: true,
  },
  {
    id: "pull",
    label: "Pull (Fast-forward)",
    shortLabel: "Pull",
    description: "Fast-forward pull the current branch from primary remote",
    category: "sync",
    primary: true,
  },
  {
    id: "push",
    label: "Push ahead branches",
    shortLabel: "Push",
    description: "Push branches that have local commits ahead of upstream",
    category: "sync",
  },
  {
    id: "prune",
    label: "Git Prune",
    shortLabel: "Prune",
    description: "Prune unreachable objects from the object database (git prune)",
    category: "maintenance",
    primary: true,
  },
  {
    id: "gc",
    label: "Git GC",
    shortLabel: "GC",
    description: "Garbage-collect and repack repository objects (git gc)",
    category: "maintenance",
  },
  {
    id: "worktree-prune",
    label: "Prune Worktrees",
    shortLabel: "Prune Worktrees",
    description: "Remove stale worktree administrative files (git worktree prune)",
    category: "maintenance",
  },
  {
    id: "pack-refs",
    label: "Pack Refs",
    shortLabel: "Pack Refs",
    description: "Pack loose branch and tag references (git pack-refs)",
    category: "maintenance",
  },
  {
    id: "commit-graph",
    label: "Commit Graph",
    shortLabel: "Commit Graph",
    description: "Write/refresh the git commit-graph cache",
    category: "maintenance",
  },
  {
    id: "fsck",
    label: "Verify Objects (fsck)",
    shortLabel: "Verify (fsck)",
    description: "Check object database integrity (git fsck)",
    category: "maintenance",
  },
];

export function builtinBatchAction(id: BuiltinBatchActionId): BuiltinBatchActionDef {
  return BUILTIN_BATCH_ACTIONS.find((a) => a.id === id) ?? BUILTIN_BATCH_ACTIONS[0]!;
}

export type BatchActionSpec =
  | { kind: "builtin"; id: BuiltinBatchActionId; label: string }
  | { kind: "custom"; id?: string; name: string; command: string };

export function specLabel(spec: BatchActionSpec): string {
  return spec.kind === "builtin" ? spec.label : spec.name;
}

export interface BatchTarget {
  root: string;
  name: string;
  /** Live repo id if already open or warmed; null triggers a transient open. */
  repoId: RepoId | null;
  branch: string | null;
  ahead: number;
  behind: number;
}

export type BatchItemStatus =
  | "queued"
  | "running"
  | "done"
  | "skipped"
  | "failed"
  | "cancelled";

export interface BatchItemResult {
  root: string;
  name: string;
  status: BatchItemStatus;
  message: string;
  output?: string;
  durationMs?: number;
}

export interface BatchRunSummary {
  total: number;
  succeeded: number;
  skipped: number;
  failed: number;
  cancelled: number;
}

export interface BatchCallbacks {
  onItemUpdate(item: BatchItemResult): void;
  /** Invoked after each repo settles so the Overview can refresh that row. */
  onRepoSettled?(root: string): Promise<void> | void;
}

/** Injectable backend operations (unit tests inject lightweight fakes). */
export interface BatchDeps {
  open(root: string): Promise<RepoId>;
  close(repoId: RepoId): Promise<void>;
  status(repoId: RepoId): Promise<RepoStatus>;
  fetch(repoId: RepoId, prune: boolean): Promise<SyncOutcome>;
  pull(repoId: RepoId, branch: string | null | undefined): Promise<SyncOutcome>;
  push(repoId: RepoId, branch: string | null | undefined): Promise<SyncOutcome>;
  maintenance(repoId: RepoId, op: string): Promise<string>;
  worktreePrune(repoId: RepoId): Promise<number>;
  actionRun(repoId: RepoId, name: string, command: string): Promise<string>;
  actionCancel(runId: string): Promise<boolean>;
  onActionOutput(cb: (event: ActionOutputEvent) => void): () => void;
  now(): number;
}

const defaultDeps: BatchDeps = {
  open: async (root: string) => {
    const remote = parseSshUri(root);
    if (remote) {
      const info = await remoteRepoOpen(remote.deviceId, remote.path);
      return info.repo_id;
    }
    const info = await openRepo(root);
    return info.repo_id;
  },
  close: closeRepo,
  status: (repoId) => repoStatus(repoId),
  fetch: (repoId, prune) => fetchDefaultRemote(repoId, prune),
  pull: (repoId, branch) => pullCurrentBranch(repoId, branch),
  push: (repoId, branch) => pushCurrentBranch(repoId, branch),
  maintenance: maintenanceRun,
  worktreePrune,
  actionRun,
  actionCancel,
  onActionOutput,
  now: () => Date.now(),
};

export interface BatchRunHandle {
  promise: Promise<BatchRunSummary>;
  cancel(): void;
}

/** Runs one custom shell command on `repoId` and resolves when `done: true` lands. */
function runCustomOnRepo(
  repoId: RepoId,
  name: string,
  command: string,
  deps: BatchDeps,
  activeRunIds: Set<string>,
  isCancelled: () => boolean,
): Promise<{ status: "done" | "failed" | "cancelled"; message: string; output?: string }> {
  return new Promise((resolve) => {
    const lines: string[] = [];
    let dropped = 0;
    let targetRunId: string | null = null;
    const earlyEvents: ActionOutputEvent[] = [];
    let settled = false;

    const finish = (result: {
      status: "done" | "failed" | "cancelled";
      message: string;
      output?: string;
    }) => {
      if (settled) return;
      settled = true;
      unregister();
      if (targetRunId !== null) activeRunIds.delete(targetRunId);
      resolve(result);
    };

    const handleEvent = (event: ActionOutputEvent) => {
      if (event.line) {
        if (lines.length >= MAX_CAPTURE_LINES) {
          lines.shift();
          dropped += 1;
        }
        lines.push(event.line);
      }
      if (!event.done) return;
      const prefix = dropped > 0 ? `… (${dropped} earlier lines omitted)\n` : "";
      const output = lines.length > 0 ? prefix + lines.join("\n") : undefined;
      if (event.outcome === "cancelled" || isCancelled()) {
        finish({ status: "cancelled", message: "Cancelled", output });
      } else if (event.exit_code === 0) {
        finish({ status: "done", message: "Exited 0", output });
      } else {
        const code = event.exit_code ?? "error";
        finish({ status: "failed", message: `Exited with code ${code}`, output });
      }
    };

    // Subscribe BEFORE launching `actionRun` so fast commands never race past
    // the listener before `targetRunId` resolves.
    const unregister = deps.onActionOutput((event) => {
      if (targetRunId === null) {
        earlyEvents.push(event);
        return;
      }
      if (event.run_id !== targetRunId) return;
      handleEvent(event);
    });

    deps
      .actionRun(repoId, name, command)
      .then((runId) => {
        targetRunId = runId;
        activeRunIds.add(runId);
        if (isCancelled()) {
          void deps.actionCancel(runId).catch(() => false);
        }
        for (const buffered of earlyEvents) {
          if (buffered.run_id === runId) handleEvent(buffered);
        }
        earlyEvents.length = 0;
      })
      .catch((err: unknown) => {
        finish({ status: "failed", message: describeError(err) });
      });
  });
}

async function executeOne(
  target: BatchTarget,
  spec: BatchActionSpec,
  deps: BatchDeps,
  activeRunIds: Set<string>,
  isCancelled: () => boolean,
): Promise<Omit<BatchItemResult, "root" | "name" | "durationMs">> {
  let repoId = target.repoId;
  let transient = false;
  if (repoId === null) {
    repoId = await deps.open(target.root);
    transient = true;
  }

  try {
    if (isCancelled()) {
      return { status: "cancelled", message: "Cancelled" };
    }

    if (spec.kind === "custom") {
      return await runCustomOnRepo(
        repoId,
        spec.name,
        spec.command,
        deps,
        activeRunIds,
        isCancelled,
      );
    }

    switch (spec.id) {
      case "sync": {
        const fetched = await deps.fetch(repoId, true);
        if (fetched.kind === "skipped") {
          return {
            status: "skipped",
            message: syncSkipMessage(fetched.reason, "fetch"),
          };
        }
        if (isCancelled()) {
          return { status: "cancelled", message: "Cancelled after fetch" };
        }
        const live = await deps.status(repoId);
        const branch = live.detached ? null : live.branch;
        if (!branch) {
          return {
            status: "done",
            message: `Fetched ${fetched.remote} (${netStatsSummary(fetched.stats)}) · detached HEAD`,
          };
        }
        if (live.behind > 0) {
          const pulled = await deps.pull(repoId, branch);
          if (pulled.kind === "skipped") {
            return {
              status: "done",
              message: `Fetched ${fetched.remote} (${netStatsSummary(fetched.stats)}) · pull skipped`,
            };
          }
          return {
            status: "done",
            message: `Fetched ${fetched.remote} · Pulled ${pulled.remote}/${branch} (${netStatsSummary(pulled.stats)})`,
          };
        }
        const aheadNote = live.ahead > 0 ? ` · ↑${live.ahead} ahead` : "";
        return {
          status: "done",
          message: `Synced ${fetched.remote} (${netStatsSummary(fetched.stats)})${aheadNote}`,
        };
      }

      case "fetch": {
        const fetched = await deps.fetch(repoId, true);
        if (fetched.kind === "skipped") {
          return {
            status: "skipped",
            message: syncSkipMessage(fetched.reason, "fetch"),
          };
        }
        return {
          status: "done",
          message: `Fetched ${fetched.remote} (${netStatsSummary(fetched.stats)})`,
        };
      }

      case "pull": {
        const live = await deps.status(repoId);
        const branch = live.detached ? null : (live.branch ?? target.branch);
        const pulled = await deps.pull(repoId, branch);
        if (pulled.kind === "skipped") {
          return {
            status: "skipped",
            message: syncSkipMessage(pulled.reason, "pull"),
          };
        }
        return {
          status: "done",
          message: `Pulled ${pulled.remote}/${branch} (${netStatsSummary(pulled.stats)})`,
        };
      }

      case "push": {
        const live = await deps.status(repoId);
        const branch = live.detached ? null : (live.branch ?? target.branch);
        if (!branch) {
          return { status: "skipped", message: syncSkipMessage("no-branch", "push") };
        }
        if (live.ahead === 0) {
          return { status: "skipped", message: "Nothing to push (0 commits ahead)" };
        }
        const pushed = await deps.push(repoId, branch);
        if (pushed.kind === "skipped") {
          return {
            status: "skipped",
            message: syncSkipMessage(pushed.reason, "push"),
          };
        }
        return {
          status: "done",
          message: `Pushed ${branch} to ${pushed.remote} (${netStatsSummary(pushed.stats)})`,
        };
      }

      case "prune":
      case "gc":
      case "pack-refs":
      case "commit-graph":
      case "fsck": {
        const opMap: Record<"prune" | "gc" | "pack-refs" | "commit-graph" | "fsck", string> = {
          prune: "prune",
          gc: "gc",
          "pack-refs": "pack_refs",
          "commit-graph": "commit_graph",
          fsck: "fsck",
        };
        const out = await deps.maintenance(repoId, opMap[spec.id]);
        const trimmed = out.trim();
        return {
          status: "done",
          message: trimmed === "" ? "Completed" : trimmed.split("\n")[0]!.slice(0, 120),
          ...(trimmed !== "" ? { output: trimmed } : {}),
        };
      }

      case "worktree-prune": {
        const pruned = await deps.worktreePrune(repoId);
        return {
          status: "done",
          message:
            pruned === 0
              ? "No stale worktrees"
              : `Pruned ${pruned} stale worktree${pruned === 1 ? "" : "s"}`,
        };
      }
      default: {
        const exhaustive: never = spec;
        return { status: "failed", message: `Unknown action: ${String(exhaustive)}` };
      }
    }
  } finally {
    if (transient) {
      await deps.close(repoId).catch(() => {});
    }
  }
}

/**
 * Starts a concurrency-capped batch run across `targets`. Emits per-repo
 * status updates through `callbacks.onItemUpdate` and resolves with totals.
 */
export function runBatchAction(
  targets: readonly BatchTarget[],
  spec: BatchActionSpec,
  callbacks: BatchCallbacks,
  depsOverride: Partial<BatchDeps> = {},
  concurrency: number = BATCH_CONCURRENCY,
): BatchRunHandle {
  const deps: BatchDeps = { ...defaultDeps, ...depsOverride };
  let cancelled = false;
  const activeRunIds = new Set<string>();

  const summary: BatchRunSummary = {
    total: targets.length,
    succeeded: 0,
    skipped: 0,
    failed: 0,
    cancelled: 0,
  };

  for (const target of targets) {
    callbacks.onItemUpdate({
      root: target.root,
      name: target.name,
      status: "queued",
      message: "Queued",
    });
  }

  let cursor = 0;
  const take = (): BatchTarget | null =>
    cursor < targets.length ? targets[cursor++]! : null;

  const worker = async (): Promise<void> => {
    for (;;) {
      const target = take();
      if (target === null) return;
      if (cancelled) {
        summary.cancelled += 1;
        callbacks.onItemUpdate({
          root: target.root,
          name: target.name,
          status: "cancelled",
          message: "Cancelled",
        });
        continue;
      }

      const started = deps.now();
      callbacks.onItemUpdate({
        root: target.root,
        name: target.name,
        status: "running",
        message: "Running…",
      });

      let outcome: Omit<BatchItemResult, "root" | "name" | "durationMs">;
      try {
        outcome = await executeOne(
          target,
          spec,
          deps,
          activeRunIds,
          () => cancelled,
        );
      } catch (err: unknown) {
        outcome = { status: "failed", message: describeError(err) };
      }

      const durationMs = Math.max(0, deps.now() - started);
      if (outcome.status === "done") summary.succeeded += 1;
      else if (outcome.status === "skipped") summary.skipped += 1;
      else if (outcome.status === "cancelled") summary.cancelled += 1;
      else summary.failed += 1;

      callbacks.onItemUpdate({
        root: target.root,
        name: target.name,
        durationMs,
        ...outcome,
      });

      try {
        await callbacks.onRepoSettled?.(target.root);
      } catch {
        // Row refresh failure must not abort the remaining batch.
      }
    }
  };

  const workers = Math.min(Math.max(1, concurrency), Math.max(1, targets.length));
  const promise = Promise.all(Array.from({ length: workers }, worker)).then(
    () => summary,
  );

  return {
    promise,
    cancel() {
      cancelled = true;
      for (const runId of activeRunIds) {
        void deps.actionCancel(runId).catch(() => false);
      }
    },
  };
}
