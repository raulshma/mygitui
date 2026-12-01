import { describe, expect, it, vi } from "vitest";
import type { ActionOutputEvent, NetStats, RepoStatus } from "$lib/ipc/types";
import {
  runBatchAction,
  type BatchDeps,
  type BatchItemResult,
  type BatchTarget,
} from "./overviewBatch";

const EMPTY_STATS: NetStats = {
  received_bytes: 0,
  objects: 0,
  updated_refs: [],
};

function makeStatus(patch: Partial<RepoStatus> = {}): RepoStatus {
  return {
    branch: "main",
    head: "abcdef1",
    detached: false,
    ahead: 0,
    behind: 0,
    entries: [],
    merging: false,
    rebasing: false,
    sequencer: false,
    bisecting: false,
    ...patch,
  };
}

function makeDeps(overrides: Partial<BatchDeps> = {}): {
  deps: BatchDeps;
  emitAction: (ev: ActionOutputEvent) => void;
  opened: string[];
  closed: string[];
} {
  const listeners = new Set<(ev: ActionOutputEvent) => void>();
  const opened: string[] = [];
  const closed: string[] = [];
  let idSeq = 0;

  const deps: BatchDeps = {
    open: vi.fn(async (root: string) => {
      opened.push(root);
      return `temp-${++idSeq}`;
    }),
    close: vi.fn(async (repoId: string) => {
      closed.push(repoId);
    }),
    status: vi.fn(async () => makeStatus()),
    fetch: vi.fn(async () => ({ kind: "done" as const, remote: "origin", stats: EMPTY_STATS })),
    pull: vi.fn(async () => ({ kind: "done" as const, remote: "origin", stats: EMPTY_STATS })),
    push: vi.fn(async () => ({ kind: "done" as const, remote: "origin", stats: EMPTY_STATS })),
    maintenance: vi.fn(async () => ""),
    worktreePrune: vi.fn(async () => 0),
    actionRun: vi.fn(async () => `run-${++idSeq}`),
    actionCancel: vi.fn(async () => true),
    onActionOutput: (cb) => {
      listeners.add(cb);
      return () => listeners.delete(cb);
    },
    now: () => 1000,
    ...overrides,
  };

  return {
    deps,
    emitAction: (ev) => {
      for (const cb of listeners) cb(ev);
    },
    opened,
    closed,
  };
}

const TARGETS: BatchTarget[] = [
  { root: "/repos/open-one", name: "open-one", repoId: "live-1", branch: "main", ahead: 0, behind: 2 },
  { root: "/repos/summary-two", name: "summary-two", repoId: null, branch: "dev", ahead: 1, behind: 0 },
];

describe("runBatchAction", () => {
  it("sync fetches with --prune, pulls only repos that are behind, and closes transient sessions", async () => {
    const { deps, opened, closed } = makeDeps({
      status: vi.fn(async (repoId: string) =>
        repoId === "live-1"
          ? makeStatus({ branch: "main", behind: 2, ahead: 0 })
          : makeStatus({ branch: "dev", behind: 0, ahead: 1 }),
      ),
    });

    const settled: string[] = [];
    const latest = new Map<string, BatchItemResult>();

    const handle = runBatchAction(
      TARGETS,
      { kind: "builtin", id: "sync", label: "Sync (Fetch & Pull)" },
      {
        onItemUpdate: (item) => latest.set(item.root, item),
        onRepoSettled: (root) => {
          settled.push(root);
        },
      },
      deps,
    );

    const summary = await handle.promise;
    expect(summary).toEqual({ total: 2, succeeded: 2, skipped: 0, failed: 0, cancelled: 0 });
    expect(deps.fetch).toHaveBeenCalledWith("live-1", true);
    expect(deps.fetch).toHaveBeenCalledWith("temp-1", true);
    // Only live-1 was behind, so only live-1 pulled.
    expect(deps.pull).toHaveBeenCalledTimes(1);
    expect(deps.pull).toHaveBeenCalledWith("live-1", "main");
    // Open tab session is NOT closed; summary-tier transient session IS closed.
    expect(opened).toEqual(["/repos/summary-two"]);
    expect(closed).toEqual(["temp-1"]);
    expect(latest.get("/repos/summary-two")?.message).toContain("↑1 ahead");
    expect(settled.sort()).toEqual(["/repos/open-one", "/repos/summary-two"]);
  });

  it("skips repos without a remote cleanly during fetch/sync", async () => {
    const { deps } = makeDeps({
      fetch: vi.fn(async () => ({ kind: "skipped" as const, reason: "no-remote" as const })),
    });
    const latest = new Map<string, BatchItemResult>();
    const summary = await runBatchAction(
      [TARGETS[0]!],
      { kind: "builtin", id: "fetch", label: "Fetch (--prune)" },
      { onItemUpdate: (item) => latest.set(item.root, item) },
      deps,
    ).promise;

    expect(summary).toEqual({ total: 1, succeeded: 0, skipped: 1, failed: 0, cancelled: 0 });
    expect(latest.get("/repos/open-one")?.status).toBe("skipped");
  });

  it("runs git prune and git worktree prune via backend maintenance/worktree IPC", async () => {
    const { deps } = makeDeps({
      maintenance: vi.fn(async () => "Pruning objects done\n"),
      worktreePrune: vi.fn(async () => 2),
    });
    const latest = new Map<string, BatchItemResult>();

    const pruneSummary = await runBatchAction(
      [TARGETS[0]!],
      { kind: "builtin", id: "prune", label: "Git Prune" },
      { onItemUpdate: (item) => latest.set(item.root, item) },
      deps,
    ).promise;
    expect(pruneSummary.succeeded).toBe(1);
    expect(deps.maintenance).toHaveBeenCalledWith("live-1", "prune");
    expect(latest.get("/repos/open-one")?.output).toBe("Pruning objects done");

    const wtSummary = await runBatchAction(
      [TARGETS[0]!],
      { kind: "builtin", id: "worktree-prune", label: "Prune Worktrees" },
      { onItemUpdate: (item) => latest.set(item.root, item) },
      deps,
    ).promise;
    expect(wtSummary.succeeded).toBe(1);
    expect(latest.get("/repos/open-one")?.message).toBe("Pruned 2 stale worktrees");
  });

  it("executes custom shell actions across repos, captures output, and records exit failures", async () => {
    const { deps, emitAction } = makeDeps({
      actionRun: vi.fn(async (repoId: string) => {
        const runId = `custom-${repoId}`;
        queueMicrotask(() => {
          if (repoId === "live-1") {
            emitAction({ run_id: runId, repo_id: repoId, name: "Status", line: "M a.ts", done: false, exit_code: null, outcome: null });
            emitAction({ run_id: runId, repo_id: repoId, name: "Status", line: "", done: true, exit_code: 0, outcome: "completed" });
          } else {
            emitAction({ run_id: runId, repo_id: repoId, name: "Status", line: "fatal: oops", done: false, exit_code: null, outcome: null });
            emitAction({ run_id: runId, repo_id: repoId, name: "Status", line: "", done: true, exit_code: 128, outcome: "failed" });
          }
        });
        return runId;
      }),
    });

    const latest = new Map<string, BatchItemResult>();
    const summary = await runBatchAction(
      TARGETS,
      { kind: "custom", name: "Status", command: "git status -s" },
      { onItemUpdate: (item) => latest.set(item.root, item) },
      deps,
    ).promise;

    expect(summary).toEqual({ total: 2, succeeded: 1, skipped: 0, failed: 1, cancelled: 0 });
    expect(latest.get("/repos/open-one")?.output).toBe("M a.ts");
    expect(latest.get("/repos/summary-two")?.status).toBe("failed");
    expect(latest.get("/repos/summary-two")?.message).toContain("128");
    expect(latest.get("/repos/summary-two")?.output).toBe("fatal: oops");
  });
});
