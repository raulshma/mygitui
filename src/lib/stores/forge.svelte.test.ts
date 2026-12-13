/**
 * Unit tests for the forge store (`$lib/stores/forge.svelte`). The IPC
 * client is fully mocked (`vi.mock`) — no Tauri runtime is touched.
 */

import { beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync } from "svelte";
import {
  forgeContext,
  forgePrFiles,
  forgePrReviewThreads,
  forgeSnapshot,
  forgeStatus,
  prChecks,
  prCheckout,
  prClose,
  prComment,
  prList,
  prMerge,
  prReady,
  prReopen,
  prReview,
  workflowDispatch,
  workflowList,
  workflowRunCancel,
  workflowRunDetail,
  workflowRunLogs,
  workflowRunRerun,
  workflowRuns,
} from "$lib/ipc/client";
import type {
  ForgeContext,
  ForgePrFile,
  ForgeReviewThread,
  ForgeSnapshot,
  ForgeStatus,
  PrInfo,
  WorkflowInfo,
  WorkflowRun,
  WorkflowRunDetail,
} from "$lib/ipc/client";
import {
  checksKey,
  ForgeStore,
  forgeStore,
  runKey,
  runLogsKey,
} from "$lib/stores/forge.svelte";

vi.mock("$lib/ipc/client", () => ({
  forgeStatus: vi.fn(),
  forgeContext: vi.fn(),
  forgeSnapshot: vi.fn(),
  forgePrFiles: vi.fn(),
  forgePrReviewThreads: vi.fn(),
  prList: vi.fn(),
  prChecks: vi.fn(),
  prMerge: vi.fn(),
  prClose: vi.fn(),
  prReopen: vi.fn(),
  prReady: vi.fn(),
  prCheckout: vi.fn(),
  prComment: vi.fn(),
  prReview: vi.fn(),
  workflowRuns: vi.fn(),
  workflowList: vi.fn(),
  workflowRunDetail: vi.fn(),
  workflowRunLogs: vi.fn(),
  workflowRunCancel: vi.fn(),
  workflowRunRerun: vi.fn(),
  workflowDispatch: vi.fn(),
}));

const mockStatus = vi.mocked(forgeStatus);
const mockContext = vi.mocked(forgeContext);
const mockForgeSnapshot = vi.mocked(forgeSnapshot);
const mockPrFiles = vi.mocked(forgePrFiles);
const mockReviewThreads = vi.mocked(forgePrReviewThreads);
const mockPrList = vi.mocked(prList);
const mockPrChecks = vi.mocked(prChecks);
const mockPrMerge = vi.mocked(prMerge);
const mockPrClose = vi.mocked(prClose);
const mockPrReopen = vi.mocked(prReopen);
const mockPrReady = vi.mocked(prReady);
const mockPrCheckout = vi.mocked(prCheckout);
const mockPrComment = vi.mocked(prComment);
const mockPrReview = vi.mocked(prReview);
const mockRuns = vi.mocked(workflowRuns);
const mockWorkflows = vi.mocked(workflowList);
const mockRunDetail = vi.mocked(workflowRunDetail);
const mockRunLogs = vi.mocked(workflowRunLogs);
const mockRunCancel = vi.mocked(workflowRunCancel);
const mockRunRerun = vi.mocked(workflowRunRerun);
const mockDispatch = vi.mocked(workflowDispatch);

const STATUS: ForgeStatus = { available: true, version: "2.63.3", authed: true };
const CONTEXT: ForgeContext = {
  owner: "acme",
  repo: "widget",
  branch: "feat",
  remote_url: "git@github.com:acme/widget.git",
};

function pr(number: number, head = "feat"): PrInfo {
  return {
    number,
    title: `PR ${number}`,
    head_ref_name: head,
    head_ref_oid: "",
    base_ref_name: "main",
    state: "OPEN",
    is_draft: false,
    url: `https://github.com/acme/widget/pull/${number}`,
    created_at: null,
    updated_at: null,
    merged_at: null,
    closed_at: null,
    author: "",
    body: "",
    additions: 0,
    deletions: 0,
    changed_files: 0,
    review_decision: "",
    mergeable: "MERGEABLE",
    labels: [],
  };
}

function run(id: number, patch: Partial<WorkflowRun> = {}): WorkflowRun {
  return {
    database_id: id,
    number: id,
    name: "CI",
    display_title: `run ${id}`,
    event: "push",
    head_branch: "main",
    head_sha: "abc",
    status: "completed",
    conclusion: "success",
    url: `https://github.com/acme/widget/actions/runs/${id}`,
    created_at: null,
    updated_at: null,
    started_at: null,
    attempt: 1,
    workflow_database_id: 9,
    ...patch,
  };
}

const WORKFLOWS: WorkflowInfo[] = [
  { id: 9, name: "CI", path: ".github/workflows/ci.yml", state: "active" },
];

const DETAIL: WorkflowRunDetail = {
  run: run(101, { conclusion: "failure" }),
  jobs: [
    {
      database_id: 900,
      name: "build",
      status: "completed",
      conclusion: "failure",
      started_at: null,
      completed_at: null,
      url: "https://github.com/acme/widget/actions/runs/101/job/900",
      steps: [],
    },
  ],
};

const PR_FILES: ForgePrFile[] = [
  {
    path: "src/a.ts",
    status: "modified",
    additions: 2,
    deletions: 1,
    patch: "@@ -1 +1 @@\n-old\n+new",
  },
];

const REVIEW_THREADS: ForgeReviewThread[] = [
  {
    id: 5,
    path: "src/a.ts",
    line: 12,
    outdated: false,
    author: "octocat",
    body: "Consider extracting this.",
    created_at: "2026-11-01T10:00:00Z",
    replies: [{ id: 6, author: "hubot", body: "Done.", created_at: null }],
  },
];

/** Minimal snapshot fixture (the hashes are what the equals guard reads). */
function snapshot(hash: number): ForgeSnapshot {
  return {
    branch: "feat",
    head_sha: "abc123",
    pushed: true,
    pr: null,
    head_checks: [],
    pr_head_sha: null,
    pr_head_checks: null,
    run: null,
    hashes: { pr: hash, head_checks: 0, pr_head_checks: 0, run: 0 },
    error: null,
  };
}

beforeEach(() => {
  vi.resetAllMocks();
  mockStatus.mockResolvedValue(STATUS);
  mockContext.mockResolvedValue(CONTEXT);
  mockPrFiles.mockResolvedValue(PR_FILES);
  mockReviewThreads.mockResolvedValue(REVIEW_THREADS);
  mockPrList.mockResolvedValue([pr(1), pr(2)]);
  mockPrChecks.mockResolvedValue([
    { name: "build", state: "pass" },
    { name: "lint", state: "fail" },
  ]);
  mockPrMerge.mockResolvedValue("merged");
  mockPrClose.mockResolvedValue("closed");
  mockPrReopen.mockResolvedValue("reopened");
  mockPrReady.mockResolvedValue("ready");
  mockPrCheckout.mockResolvedValue("checked out");
  mockPrComment.mockResolvedValue("commented");
  mockPrReview.mockResolvedValue("reviewed");
  mockRuns.mockResolvedValue([run(101), run(102, { status: "in_progress", conclusion: "" })]);
  mockWorkflows.mockResolvedValue(WORKFLOWS);
  mockRunDetail.mockResolvedValue(DETAIL);
  mockRunLogs.mockResolvedValue("line 1\nline 2\n");
  mockRunCancel.mockResolvedValue("cancelled");
  mockRunRerun.mockResolvedValue("rerun");
  mockDispatch.mockResolvedValue("dispatched");
});

describe("ForgeStore", () => {
  it("ensure loads status (once), context and prs in parallel", async () => {
    const store = new ForgeStore();
    await store.ensure("r1");
    expect(mockStatus).toHaveBeenCalledTimes(1);
    expect(mockContext).toHaveBeenCalledWith("r1");
    expect(mockPrList).toHaveBeenCalledWith("r1", "open");
    expect(store.status).toEqual(STATUS);
    expect(store.contextFor("r1")).toEqual(CONTEXT);
    expect(store.prsFor("r1")).toHaveLength(2);
    // Second ensure within the TTL resolves from cache: tab switches with
    // the panel mounted don't respawn the `gh` subprocesses. The status
    // stays known regardless.
    await store.ensure("r1");
    expect(mockStatus).toHaveBeenCalledTimes(1);
    expect(mockPrList).toHaveBeenCalledTimes(1);
    expect(store.prsFor("r1")).toHaveLength(2);
  });

  it("ensure re-fetches repo data once the TTL lapses", async () => {
    vi.useFakeTimers();
    try {
      const store = new ForgeStore();
      await store.ensure("r1");
      expect(mockPrList).toHaveBeenCalledTimes(1);
      vi.advanceTimersByTime(ForgeStore.PANEL_ENSURE_TTL_MS + 1);
      await store.ensure("r1");
      expect(mockPrList).toHaveBeenCalledTimes(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it("status failure degrades to unavailable without throwing", async () => {
    mockStatus.mockRejectedValue(new Error("boom"));
    const store = new ForgeStore();
    await store.refreshStatus();
    expect(store.status).toEqual({ available: false, version: "", authed: false });
    expect(store.statusLoading).toBe(false);
  });

  it("context failure lands in contextErrors and clears on success", async () => {
    mockContext.mockRejectedValue(new Error("origin is not a GitHub remote: x"));
    const store = new ForgeStore();
    await store.refreshContext("r1");
    expect(store.contextFor("r1")).toBeNull();
    expect(store.contextErrorFor("r1")).toContain("not a GitHub");
    mockContext.mockResolvedValue(CONTEXT);
    await store.refreshContext("r1");
    expect(store.contextErrorFor("r1")).toBeNull();
  });

  it("pr list failure surfaces an error and clears the loading flag", async () => {
    mockPrList.mockRejectedValueOnce(new Error("gh auth required"));
    const store = new ForgeStore();
    const result = await store.refreshPrs("r1");
    expect(result).toEqual([]);
    expect(store.prsFor("r1")).toEqual([]);
    expect(store.prsErrorFor("r1")).toContain("gh auth required");
    expect(store.prsLoadingFor("r1")).toBe(false);
    // A later success clears the error.
    await store.refreshPrs("r1");
    expect(store.prsErrorFor("r1")).toBeNull();
  });

  it("a failed PR refresh keeps the previously loaded list visible", async () => {
    const store = new ForgeStore();
    await store.refreshPrs("r1");
    mockPrList.mockRejectedValue(new Error("network down"));
    await store.refreshPrs("r1");
    expect(store.prsFor("r1")).toHaveLength(2);
    expect(store.prsErrorFor("r1")).toContain("network down");
  });

  it("checks failure surfaces an error instead of a silent empty list", async () => {
    mockPrChecks.mockRejectedValue(new Error("rate limited"));
    const store = new ForgeStore();
    const result = await store.refreshChecks("r1", 1);
    expect(result).toEqual([]);
    expect(store.checksErrorFor("r1", 1)).toContain("rate limited");
    expect(store.checksFor("r1", 1)).toBeNull();
    expect(store.checksLoadingFor("r1", 1)).toBe(false);
  });

  it("checks are lazy and keyed per repo+number", async () => {
    const store = new ForgeStore();
    expect(store.checksFor("r1", 1)).toBeNull();
    const checks = await store.refreshChecks("r1", 1);
    expect(mockPrChecks).toHaveBeenCalledWith("r1", 1);
    expect(checks).toHaveLength(2);
    expect(store.checksFor("r1", 1)).toEqual([
      { name: "build", state: "pass" },
      { name: "lint", state: "fail" },
    ]);
    expect(store.checksFor("r2", 1)).toBeNull();
    expect(checksKey("r1", 1)).toBe("r1:1");
    expect(store.checksLoadingFor("r1", 1)).toBe(false);
  });

  it("stale responses are dropped (latest seq wins)", async () => {
    let resolveFirst: (value: PrInfo[]) => void = () => {};
    mockPrList.mockImplementationOnce(
      () =>
        new Promise<PrInfo[]>((resolve) => {
          resolveFirst = resolve;
        }),
    );
    const store = new ForgeStore();
    const first = store.refreshPrs("r1");
    const second = store.refreshPrs("r1");
    resolveFirst([pr(99)]);
    await Promise.all([first, second]);
    // The slow first response (stale seq) must not overwrite the second's.
    expect(store.prsFor("r1")).toEqual([pr(1), pr(2)]);
    expect(store.prsLoadingFor("r1")).toBe(false);
  });

  it("afterCreate refreshes context and prs", async () => {
    const store = new ForgeStore();
    await store.afterCreate("r1");
    expect(mockContext).toHaveBeenCalledWith("r1");
    expect(mockPrList).toHaveBeenCalledWith("r1", "open");
  });

  it("stores the PR state filter and reuses it on refresh", async () => {
    const store = new ForgeStore();
    await store.refreshPrs("r1", "all");
    expect(mockPrList).toHaveBeenLastCalledWith("r1", "all");
    expect(store.filterFor("r1")).toBe("all");
    await store.refreshPrs("r1");
    expect(mockPrList).toHaveBeenLastCalledWith("r1", "all");
    expect(store.filterFor("r2")).toBe("open");
  });

  it("merge delegates, clears busy and refreshes list/checks/context", async () => {
    const store = new ForgeStore();
    const result = await store.mergePr("r1", 7, "squash", true, false);
    expect(result).toBe("merged");
    expect(mockPrMerge).toHaveBeenCalledWith("r1", 7, "squash", true, false);
    expect(store.isBusy("r1", 7)).toBe(false);
    expect(mockPrList).toHaveBeenCalledWith("r1", "open");
    expect(mockPrChecks).toHaveBeenCalledWith("r1", 7);
    expect(mockContext).toHaveBeenCalledWith("r1");
  });

  it("comment/review/close/reopen/ready/checkout delegate to their commands", async () => {
    const store = new ForgeStore();
    await store.commentPr("r1", 1, "hello");
    expect(mockPrComment).toHaveBeenCalledWith("r1", 1, "hello");
    await store.reviewPr("r1", 1, "request-changes", "please fix");
    expect(mockPrReview).toHaveBeenCalledWith("r1", 1, "request-changes", "please fix");
    await store.closePr("r1", 1, null);
    expect(mockPrClose).toHaveBeenCalledWith("r1", 1, null);
    await store.reopenPr("r1", 1, "reopening");
    expect(mockPrReopen).toHaveBeenCalledWith("r1", 1, "reopening");
    await store.setDraft("r1", 1, true);
    expect(mockPrReady).toHaveBeenCalledWith("r1", 1, false);
    await store.setDraft("r1", 1, false);
    expect(mockPrReady).toHaveBeenLastCalledWith("r1", 1, true);
    await store.checkoutPr("r1", 1);
    expect(mockPrCheckout).toHaveBeenCalledWith("r1", 1);
  });

  it("marks one PR busy while its action is in flight", async () => {
    let resolveMerge: (value: string) => void = () => {};
    mockPrMerge.mockImplementationOnce(
      () =>
        new Promise<string>((resolve) => {
          resolveMerge = resolve;
        }),
    );
    const store = new ForgeStore();
    const pending = store.mergePr("r1", 3, "merge", false, false);
    expect(store.isBusy("r1", 3)).toBe(true);
    resolveMerge("merged");
    await pending;
    expect(store.isBusy("r1", 3)).toBe(false);
  });

  it("ensureActions loads runs and workflow files", async () => {
    const store = new ForgeStore();
    await store.ensureActions("r1");
    expect(mockRuns).toHaveBeenCalledWith("r1", {});
    expect(mockWorkflows).toHaveBeenCalledWith("r1");
    expect(store.runsFor("r1")).toHaveLength(2);
    expect(store.workflowsFor("r1")).toEqual(WORKFLOWS);
    expect(store.runsLoadingFor("r1")).toBe(false);
    expect(store.workflowsLoadingFor("r1")).toBe(false);
  });

  it("run filters are stored and reused; failures surface as errors", async () => {
    const store = new ForgeStore();
    await store.refreshRuns("r1", { branch: "main", status: "failure" });
    expect(mockRuns).toHaveBeenCalledWith("r1", {
      branch: "main",
      status: "failure",
    });
    expect(store.runFiltersFor("r1")).toEqual({
      branch: "main",
      status: "failure",
    });
    await store.refreshRuns("r1");
    expect(mockRuns).toHaveBeenLastCalledWith("r1", {
      branch: "main",
      status: "failure",
    });

    mockRuns.mockRejectedValueOnce(new Error("gh exploded"));
    const result = await store.refreshRuns("r1");
    expect(result).toEqual([]);
    expect(store.runsErrorFor("r1")).toContain("gh exploded");

    await store.refreshRuns("r1");
    expect(store.runsErrorFor("r1")).toBeNull();
  });

  it("run details and logs are lazy and keyed per run/job", async () => {
    const store = new ForgeStore();
    expect(store.detailFor("r1", 101)).toBeNull();
    expect(await store.loadRunDetail("r1", 101)).toEqual(DETAIL);
    expect(mockRunDetail).toHaveBeenCalledWith("r1", 101);
    expect(store.detailFor("r1", 101)).toEqual(DETAIL);
    expect(store.detailLoadingFor("r1", 101)).toBe(false);
    expect(runKey("r1", 101)).toBe("r1:101");

    const logs = await store.loadRunLogs("r1", 101, 900, true);
    expect(logs).toContain("line 1");
    expect(mockRunLogs).toHaveBeenCalledWith("r1", 101, 900, true);
    expect(store.logsFor("r1", 101, 900, true)).toBe(logs);
    expect(store.logsFor("r1", 101, null, false)).toBeNull();
    expect(runLogsKey("r1", 101, 900, true)).toBe("r1:101:900:failed");
    expect(store.logsLoadingFor("r1", 101, 900, true)).toBe(false);
  });

  it("merges a fresher detail run back into the cached list", async () => {
    const store = new ForgeStore();
    await store.refreshRuns("r1");
    expect(store.runsFor("r1")[0]!.conclusion).toBe("success");
    mockRunDetail.mockResolvedValueOnce({
      ...DETAIL,
      run: run(101, { conclusion: "failure" }),
    });
    await store.loadRunDetail("r1", 101);
    expect(store.runsFor("r1")[0]!.conclusion).toBe("failure");
    expect(store.runsFor("r1")[1]!.database_id).toBe(102);

    // Without a cached list there is nothing to merge and no phantom row.
    const other = new ForgeStore();
    await other.loadRunDetail("r1", 101);
    expect(other.runsFor("r1")).toEqual([]);
  });

  it("silent run refreshes keep the loading flag untouched", async () => {
    let resolveRuns: (value: WorkflowRun[]) => void = () => {};
    mockRuns.mockImplementationOnce(
      () =>
        new Promise<WorkflowRun[]>((resolve) => {
          resolveRuns = resolve;
        }),
    );
    const store = new ForgeStore();
    const pending = store.refreshRuns("r1", {}, true);
    expect(store.runsLoadingFor("r1")).toBe(false);
    resolveRuns([run(101)]);
    await pending;
    expect(store.runsFor("r1")).toHaveLength(1);
    expect(store.runsLoadingFor("r1")).toBe(false);
  });

  it("silent detail/log refreshes keep the previous data visible (no loading flip)", async () => {
    const store = new ForgeStore();
    const firstDetail = await store.loadRunDetail("r1", 101);
    const firstLogs = await store.loadRunLogs("r1", 101);
    expect(firstDetail).toBe(DETAIL);
    expect(firstLogs).toBe("line 1\nline 2\n");

    // The polling lane's shape: silent fetches in flight must not surface
    // as loading, and the readers keep returning the previous payload —
    // the run view never flashes its jobs/log loading states.
    let resolveDetail!: (value: WorkflowRunDetail) => void;
    let resolveLogs!: (value: string) => void;
    mockRunDetail.mockImplementationOnce(
      () => new Promise<WorkflowRunDetail>((resolve) => { resolveDetail = resolve; }),
    );
    mockRunLogs.mockImplementationOnce(
      () => new Promise<string>((resolve) => { resolveLogs = resolve; }),
    );
    const nextDetail: WorkflowRunDetail = {
      ...DETAIL,
      run: run(101, { conclusion: "success" }),
    };
    const pendingDetail = store.loadRunDetail("r1", 101, { silent: true });
    const pendingLogs = store.loadRunLogs("r1", 101, null, false, { silent: true });
    expect(store.detailLoadingFor("r1", 101)).toBe(false);
    expect(store.logsLoadingFor("r1", 101, null, false)).toBe(false);
    expect(store.detailFor("r1", 101)).toBe(firstDetail);
    expect(store.logsFor("r1", 101, null, false)).toBe(firstLogs);

    resolveDetail(nextDetail);
    resolveLogs("line 1\nline 2\nline 3\n");
    expect(await pendingDetail).toBe(nextDetail);
    expect(await pendingLogs).toBe("line 1\nline 2\nline 3\n");
    expect(store.detailFor("r1", 101)).toBe(nextDetail);
    expect(store.logsFor("r1", 101, null, false)).toBe("line 1\nline 2\nline 3\n");
  });

  it("a visible detail/log refresh keeps the previous data on screen while loading", async () => {
    const store = new ForgeStore();
    const firstDetail = await store.loadRunDetail("r1", 101);
    await store.loadRunLogs("r1", 101);

    let resolveDetail!: (value: WorkflowRunDetail) => void;
    let resolveLogs!: (value: string) => void;
    mockRunDetail.mockImplementationOnce(
      () => new Promise<WorkflowRunDetail>((resolve) => { resolveDetail = resolve; }),
    );
    mockRunLogs.mockImplementationOnce(
      () => new Promise<string>((resolve) => { resolveLogs = resolve; }),
    );
    const pendingDetail = store.loadRunDetail("r1", 101);
    const pendingLogs = store.loadRunLogs("r1", 101);
    // The loading flags report the fetch (manual refreshes show their own
    // affordances), but the stale payloads stay readable throughout.
    expect(store.detailLoadingFor("r1", 101)).toBe(true);
    expect(store.logsLoadingFor("r1", 101, null, false)).toBe(true);
    expect(store.detailFor("r1", 101)).toBe(firstDetail);
    expect(store.logsFor("r1", 101, null, false)).toBe("line 1\nline 2\n");

    resolveDetail(DETAIL);
    resolveLogs("fresh\n");
    await Promise.all([pendingDetail, pendingLogs]);
    expect(store.detailLoadingFor("r1", 101)).toBe(false);
    expect(store.logsFor("r1", 101, null, false)).toBe("fresh\n");
  });

  it("an unchanged silent poll keeps the landed detail identity (no reactive write)", async () => {
    const store = new ForgeStore();
    const first = await store.loadRunDetail("r1", 101);
    expect(first).toBe(DETAIL);

    let reads = 0;
    const dispose = $effect.root(() => {
      $effect(() => {
        store.detailFor("r1", 101);
        store.logsFor("r1", 101, null, false);
        reads += 1;
      });
    });
    try {
      flushSync();
      expect(reads).toBe(1);

      // Byte-identical payload, fresh object: the equals guard returns
      // the landed detail and readers do not re-run.
      mockRunDetail.mockResolvedValueOnce(structuredClone(DETAIL));
      const again = await store.loadRunDetail("r1", 101, { silent: true });
      flushSync();
      expect(again).toBe(first);
      expect(store.detailFor("r1", 101)).toBe(first);
      expect(reads).toBe(1);
    } finally {
      dispose();
    }
  });

  it("a failed silent poll keeps the previous detail/logs visible under the error", async () => {
    const store = new ForgeStore();
    const firstDetail = await store.loadRunDetail("r1", 101);
    await store.loadRunLogs("r1", 101);

    mockRunDetail.mockRejectedValueOnce(new Error("poll failed"));
    mockRunLogs.mockRejectedValueOnce(new Error("log poll failed"));
    expect(await store.loadRunDetail("r1", 101, { silent: true })).toBeNull();
    expect(await store.loadRunLogs("r1", 101, null, false, { silent: true })).toBeNull();
    expect(store.detailFor("r1", 101)).toBe(firstDetail);
    expect(store.logsFor("r1", 101, null, false)).toBe("line 1\nline 2\n");
    expect(store.detailErrorFor("r1", 101)).toContain("poll failed");
    expect(store.logsErrorFor("r1", 101, null, false)).toContain("log poll failed");
    expect(store.detailLoadingFor("r1", 101)).toBe(false);
  });

  it("cancel and rerun refresh the list/detail and toggle busy", async () => {
    let resolveCancel: (value: string) => void = () => {};
    mockRunCancel.mockImplementationOnce(
      () =>
        new Promise<string>((resolve) => {
          resolveCancel = resolve;
        }),
    );
    const store = new ForgeStore();
    await store.loadRunLogs("r1", 101);
    const pending = store.cancelRun("r1", 101);
    expect(store.isRunBusy("r1", 101)).toBe(true);
    resolveCancel("cancelled");
    await pending;
    expect(mockRunCancel).toHaveBeenCalledWith("r1", 101);
    expect(mockRuns).toHaveBeenCalledWith("r1", {});
    expect(mockRunDetail).toHaveBeenCalledWith("r1", 101);
    expect(store.isRunBusy("r1", 101)).toBe(false);
    expect(store.logsFor("r1", 101, null, false)).toBeNull();

    await store.rerunRun("r1", 101, true);
    expect(mockRunRerun).toHaveBeenCalledWith("r1", 101, true);
  });

  it("dispatchWorkflow delegates and refreshes runs", async () => {
    const store = new ForgeStore();
    const out = await store.dispatchWorkflow("r1", "ci.yml", "main", [
      { key: "dry_run", value: "true" },
    ]);
    expect(out).toBe("dispatched");
    expect(mockDispatch).toHaveBeenCalledWith("r1", "ci.yml", "main", [
      { key: "dry_run", value: "true" },
    ]);
    expect(mockRuns).toHaveBeenCalledWith("r1", {});
    expect(store.isDispatchBusy("r1")).toBe(false);
  });

  // -- PR-detail depth (E2 §9.4; read-only lazy loads) -----------------------

  it("loadPrFiles caches one PR's changed files per repo+number", async () => {
    const store = new ForgeStore();
    expect(store.prFilesFor("r1", 12)).toBeNull();
    const files = await store.loadPrFiles("r1", 12);
    expect(files).toEqual(PR_FILES);
    expect(mockPrFiles).toHaveBeenCalledWith("r1", 12);
    expect(store.prFilesFor("r1", 12)).toEqual(PR_FILES);
    expect(store.prFilesLoadingFor("r1", 12)).toBe(false);
    // Like the other lazy loads, a re-open re-runs (no TTL); a different
    // PR is a different cache entry.
    await store.loadPrFiles("r1", 12);
    expect(mockPrFiles).toHaveBeenCalledTimes(2);
    await store.loadPrFiles("r1", 13);
    expect(mockPrFiles).toHaveBeenCalledWith("r1", 13);
  });

  it("prFiles failures surface through the error reader", async () => {
    const store = new ForgeStore();
    mockPrFiles.mockRejectedValue(new Error("gh: rate limited") as never);
    await store.loadPrFiles("r1", 12);
    expect(store.prFilesFor("r1", 12)).toBeNull();
    expect(store.prFilesErrorFor("r1", 12)).toBe("gh: rate limited");
  });

  it("loadReviewThreads caches one PR's threads with replies", async () => {
    const store = new ForgeStore();
    expect(store.reviewThreadsFor("r1", 12)).toBeNull();
    const threads = await store.loadReviewThreads("r1", 12);
    expect(threads).toEqual(REVIEW_THREADS);
    expect(mockReviewThreads).toHaveBeenCalledWith("r1", 12);
    expect(store.reviewThreadsFor("r1", 12)).toEqual(REVIEW_THREADS);
    expect(store.reviewThreadsLoadingFor("r1", 12)).toBe(false);
    expect(store.reviewThreadsErrorFor("r1", 12)).toBeNull();
  });

  it("review-thread failures surface through the error reader", async () => {
    const store = new ForgeStore();
    mockReviewThreads.mockRejectedValue(new Error("gh: not found") as never);
    await store.loadReviewThreads("r1", 12);
    expect(store.reviewThreadsFor("r1", 12)).toBeNull();
    expect(store.reviewThreadsErrorFor("r1", 12)).toBe("gh: not found");
  });

  // -- eviction + cache caps (repo closed) -----------------------------------

  it("evict drops every per-repo cache but keeps the shared status", async () => {
    const store = new ForgeStore();
    await store.refreshStatus();
    await store.ensure("r1"); // context + prs
    await store.refreshPrs("r1", "all");
    await store.refreshChecks("r1", 7);
    await store.refreshRuns("r1");
    await store.refreshWorkflows("r1");
    await store.refreshNotifications("r1");
    await store.loadRunDetail("r1", 101);
    await store.loadRunLogs("r1", 101, 900, true);
    await store.loadPrFiles("r1", 7);
    await store.loadReviewThreads("r1", 7);
    mockForgeSnapshot.mockResolvedValue(snapshot(1));
    await store.refreshSnapshot("r1");
    // Another repo's caches are not the closed repo's: they must survive.
    await store.refreshContext("r2");
    await store.refreshPrs("r2");

    store.evict("r1");

    // Machine/device-wide: the shared status probe stays.
    expect(store.status).toEqual(STATUS);
    expect(store.contextFor("r1")).toBeNull();
    expect(store.prsFor("r1")).toEqual([]);
    expect(store.checksFor("r1", 7)).toBeNull();
    expect(store.runsFor("r1")).toEqual([]);
    expect(store.workflowsFor("r1")).toEqual([]);
    expect(store.notificationsFor("r1")).toEqual([]);
    expect(store.detailFor("r1", 101)).toBeNull();
    expect(store.logsFor("r1", 101, 900, true)).toBeNull();
    expect(store.prFilesFor("r1", 7)).toBeNull();
    expect(store.reviewThreadsFor("r1", 7)).toBeNull();
    expect(store.snapshotFor("r1")).toBeNull();
    expect(store.snapshotFetchedAtFor("r1")).toBeNull();
    expect(store.snapshotFailureKindFor("r1")).toBeNull();
    expect(store.filterFor("r1")).toBe("open");
    expect(store.runFiltersFor("r1")).toEqual({});
    expect(store.contextFor("r2")).toEqual(CONTEXT);
    expect(store.prsFor("r2")).toHaveLength(2);
  });

  it("evict clears in-flight action busy flags", async () => {
    let resolveMerge: (value: string) => void = () => {};
    mockPrMerge.mockImplementationOnce(
      () =>
        new Promise<string>((resolve) => {
          resolveMerge = resolve;
        }),
    );
    const store = new ForgeStore();
    const pending = store.mergePr("r1", 3, "squash", false, false);
    expect(store.isBusy("r1", 3)).toBe(true);
    store.evict("r1");
    expect(store.isBusy("r1", 3)).toBe(false);
    resolveMerge("merged");
    await pending;
    expect(store.isBusy("r1", 3)).toBe(false);
  });

  it("caches at most 16 run-log views (LRU)", async () => {
    mockRunLogs.mockImplementation(
      ((_repoId: string, runId: number) => Promise.resolve(`log-${runId}`)) as never,
    );
    const store = new ForgeStore();
    const cap = ForgeStore.LOG_VIEW_CACHE_CAP;
    for (let runId = 1; runId <= cap + 1; runId += 1) {
      await store.loadRunLogs("r1", runId, null, false);
    }
    expect(store.logsFor("r1", 1, null, false)).toBeNull(); // coldest evicted
    expect(store.logsFor("r1", 2, null, false)).toBe("log-2");
    expect(store.logsFor("r1", cap + 1, null, false)).toBe(`log-${cap + 1}`);
    // A re-open re-runs the load (the entry was dropped, not kept stale).
    const calls = mockRunLogs.mock.calls.length;
    await store.loadRunLogs("r1", 1, null, false);
    expect(mockRunLogs.mock.calls.length).toBe(calls + 1);
    expect(store.logsFor("r1", 1, null, false)).toBe("log-1");
  });

  it("cancelRun and rerunRun prune #logsOrder so cleared logs do not consume LOG_VIEW_CACHE_CAP", async () => {
    mockRunLogs.mockImplementation(
      ((_repoId: string, runId: number) => Promise.resolve(`log-${runId}`)) as never,
    );
    const store = new ForgeStore();
    const cap = ForgeStore.LOG_VIEW_CACHE_CAP;

    // Seed views for runs 1 and 2, then cancel run 1 and rerun run 2.
    await store.loadRunLogs("r1", 1, null, false);
    await store.loadRunLogs("r1", 1, 10, true);
    await store.loadRunLogs("r1", 2, null, false);
    await store.cancelRun("r1", 1);
    await store.rerunRun("r1", 2);
    expect(store.logsFor("r1", 1, null, false)).toBeNull();
    expect(store.logsFor("r1", 1, 10, true)).toBeNull();
    expect(store.logsFor("r1", 2, null, false)).toBeNull();

    // Load exactly LOG_VIEW_CACHE_CAP fresh runs: if ghost keys remained in
    // #logsOrder, the oldest fresh runs would be evicted prematurely.
    for (let runId = 100; runId < 100 + cap; runId += 1) {
      await store.loadRunLogs("r1", runId, null, false);
    }
    expect(store.logsFor("r1", 100, null, false)).toBe("log-100");
    expect(store.logsFor("r1", 101, null, false)).toBe("log-101");
    expect(store.logsFor("r1", 100 + cap - 1, null, false)).toBe(`log-${100 + cap - 1}`);
  });

  it("caches at most 16 PR file lists (LRU)", async () => {
    const store = new ForgeStore();
    const cap = ForgeStore.PR_FILES_CACHE_CAP;
    for (let number = 1; number <= cap + 1; number += 1) {
      await store.loadPrFiles("r1", number);
    }
    expect(store.prFilesFor("r1", 1)).toBeNull(); // coldest evicted
    expect(store.prFilesFor("r1", 2)).toEqual(PR_FILES);
    expect(store.prFilesFor("r1", cap + 1)).toEqual(PR_FILES);
  });

  it("ensureStatus dedupes concurrent probes and reuses the TTL window", async () => {
    let release!: () => void;
    mockStatus.mockImplementationOnce(
      () =>
        new Promise<ForgeStatus>((resolve) => {
          release = () => resolve(STATUS);
        }),
    );
    const store = new ForgeStore();
    const a = store.ensureStatus();
    const b = store.ensureStatus();
    expect(mockStatus).toHaveBeenCalledTimes(1);
    release();
    await Promise.all([a, b]);
    expect(store.status).toEqual(STATUS);

    // Within the TTL: cache hit, no second probe.
    await store.ensureStatus();
    expect(mockStatus).toHaveBeenCalledTimes(1);

    vi.useFakeTimers();
    try {
      vi.advanceTimersByTime(ForgeStore.STATUS_ENSURE_TTL_MS + 1);
      await store.ensureStatus();
      expect(mockStatus).toHaveBeenCalledTimes(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it("an unchanged snapshot poll skips reactive writes but moves fetchedAt", async () => {
    vi.useFakeTimers();
    try {
      mockForgeSnapshot.mockResolvedValue(snapshot(1));
      const store = new ForgeStore();
      await store.refreshSnapshot("r1");
      const landed = store.snapshotFor("r1");
      expect(landed).not.toBeNull();

      let reads = 0;
      const dispose = $effect.root(() => {
        $effect(() => {
          store.snapshotStaleFor("r1");
          reads += 1;
        });
      });
      flushSync();
      expect(reads).toBe(1);
      const fetchedAt = store.snapshotFetchedAtFor("r1");

      // Same content (every hash equal): the entry keeps its object
      // identity, no reader re-runs, and the fetched-at clock still moves.
      mockForgeSnapshot.mockResolvedValue(snapshot(1));
      vi.advanceTimersByTime(1_000);
      const again = await store.refreshSnapshot("r1");
      flushSync();
      expect(again).toBe(landed);
      expect(store.snapshotFor("r1")).toBe(landed);
      expect(store.snapshotFetchedAtFor("r1")).toBe((fetchedAt ?? 0) + 1_000);
      expect(reads).toBe(1);

      // Changed content lands as a new object; readers re-run exactly once.
      mockForgeSnapshot.mockResolvedValue(snapshot(2));
      await store.refreshSnapshot("r1");
      flushSync();
      expect(store.snapshotFor("r1")).not.toBe(landed);
      expect(reads).toBe(2);
      dispose();
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("singleton", () => {
  it("exports a shared ForgeStore instance", () => {
    expect(forgeStore).toBeInstanceOf(ForgeStore);
  });
});
