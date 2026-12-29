/**
 * Task 1.1: the lazy status-counts store — batching, debounce,
 * per-entry signature pruning across status snapshots, and the pure
 * formatting/summing helpers the Status rows and CommitBar totals use.
 */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { runRepoEvictors } from "$lib/state/repoEvictors";
import type { FileCounts, RepoStatus, StatusEntry } from "$lib/ipc/types";

const mocks = vi.hoisted(() => ({
  repoStatusCounts: vi.fn(),
}));

vi.mock("$lib/ipc/client", () => ({ repoStatusCounts: mocks.repoStatusCounts }));

import {
  STATUS_COUNTS_BATCH,
  STATUS_COUNTS_DEBOUNCE_MS,
  countsFor,
  ensure,
  formatSideCounts,
  isCountableEntry,
  pathsForEntries,
  resetStatusCountsCache,
  sumSideCounts,
} from "./statusCounts.svelte";

function entry(
  path: string,
  index: StatusEntry["index"] = "unmodified",
  worktree: StatusEntry["worktree"] = "modified",
  old_path: string | null = null,
): StatusEntry {
  return { path, old_path, index, worktree };
}

function status(entries: StatusEntry[]): RepoStatus {
  return {
    branch: "main",
    head: "abc123",
    detached: false,
    ahead: 0,
    behind: 0,
    merging: false,
    rebasing: false,
    sequencer: false,
    bisecting: false,
    entries,
  };
}

function row(path: string): FileCounts {
  if (path === "bin.dat") {
    return {
      path,
      index_additions: null,
      index_deletions: null,
      worktree_additions: null,
      worktree_deletions: null,
    };
  }
  return {
    path,
    index_additions: 1,
    index_deletions: 0,
    worktree_additions: 2,
    worktree_deletions: 1,
  };
}

beforeEach(() => {
  vi.useFakeTimers();
  resetStatusCountsCache();
  mocks.repoStatusCounts.mockReset();
  mocks.repoStatusCounts.mockImplementation((_repoId: string, paths: string[]) =>
    Promise.resolve(paths.map(row)),
  );
});

afterEach(() => {
  resetStatusCountsCache();
  vi.useRealTimers();
});

describe("counts helpers (pure)", () => {
  it("isCountableEntry skips ignored-only and conflicted entries", () => {
    expect(isCountableEntry(entry("a.txt"))).toBe(true);
    expect(isCountableEntry(entry("a.txt", "modified", "unmodified"))).toBe(true);
    expect(isCountableEntry(entry("a.txt", "unmodified", "untracked"))).toBe(true);
    expect(isCountableEntry(entry("a.txt", "unmodified", "ignored"))).toBe(false);
    expect(isCountableEntry(entry("a.txt", "ignored", "ignored"))).toBe(false);
    expect(isCountableEntry(entry("a.txt", "conflicted", "conflicted"))).toBe(false);
    expect(isCountableEntry(entry("a.txt", "unmodified", "unmodified"))).toBe(false);
  });

  it("pathsForEntries includes rename old_path and dedupes", () => {
    const entries = [
      entry("new.txt", "renamed", "unmodified", "old.txt"),
      entry("a.txt"),
      entry("b.txt", "unmodified", "ignored"),
    ];
    expect(pathsForEntries(entries)).toEqual(["new.txt", "old.txt", "a.txt"]);
  });

  it("formatSideCounts renders +A −D, bin, and null while unloaded", () => {
    const text = row("a.txt");
    const bin = row("bin.dat");
    expect(formatSideCounts(text, "index")).toBe("+1 −0");
    expect(formatSideCounts(text, "worktree")).toBe("+2 −1");
    expect(formatSideCounts(bin, "worktree")).toBe("bin");
    expect(formatSideCounts(undefined, "worktree")).toBeNull();
    expect(formatSideCounts(text, "ignored")).toBeNull();
  });

  it("sumSideCounts sums loaded sides and counts binaries apart", () => {
    const sum = sumSideCounts(
      [row("a.txt"), row("bin.dat"), undefined, { ...row("c.txt"), index_additions: 3 }],
      "index",
    );
    expect(sum).toEqual({ additions: 4, deletions: 0, binaries: 1, loaded: 3 });
  });
});

describe("ensure (fetch scheduling)", () => {
  it("debounces, then fetches and caches counts by repo+path", async () => {
    ensure("r1", status([entry("a.txt"), entry("bin.dat")]));
    expect(mocks.repoStatusCounts).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(STATUS_COUNTS_DEBOUNCE_MS - 1);
    expect(mocks.repoStatusCounts).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    expect(mocks.repoStatusCounts).toHaveBeenCalledTimes(1);
    expect(mocks.repoStatusCounts).toHaveBeenCalledWith("r1", ["a.txt", "bin.dat"]);
    expect(countsFor("r1", "a.txt")?.worktree_additions).toBe(2);
    expect(countsFor("r1", "bin.dat")?.worktree_additions).toBeNull();
    // Other repos never see r1's cache.
    expect(countsFor("r2", "a.txt")).toBeUndefined();
  });

  it("batches at STATUS_COUNTS_BATCH paths per call", async () => {
    const entries = Array.from({ length: STATUS_COUNTS_BATCH + 5 }, (_, i) =>
      entry(`f${i}.txt`),
    );
    ensure("r1", status(entries));
    await vi.advanceTimersByTimeAsync(STATUS_COUNTS_DEBOUNCE_MS);
    expect(mocks.repoStatusCounts).toHaveBeenCalledTimes(2);
    expect(mocks.repoStatusCounts.mock.calls[0][1]).toHaveLength(STATUS_COUNTS_BATCH);
    expect(mocks.repoStatusCounts.mock.calls[1][1]).toHaveLength(5);
    expect(countsFor("r1", `f${STATUS_COUNTS_BATCH + 4}.txt`)).toBeDefined();
  });

  it("a new status object with unchanged entries keeps cached counts", async () => {
    const entries = [entry("a.txt")];
    ensure("r1", status(entries));
    await vi.advanceTimersByTimeAsync(STATUS_COUNTS_DEBOUNCE_MS);
    expect(countsFor("r1", "a.txt")).toBeDefined();
    expect(mocks.repoStatusCounts).toHaveBeenCalledTimes(1);

    // Same entries, NEW snapshot object: signatures unchanged, so the
    // cached counts carry over — no blanking wave, no refetch.
    ensure("r1", status(entries));
    expect(countsFor("r1", "a.txt")).toBeDefined();
    await vi.advanceTimersByTimeAsync(STATUS_COUNTS_DEBOUNCE_MS * 2);
    expect(mocks.repoStatusCounts).toHaveBeenCalledTimes(1);
  });

  it("prunes only the changed/removed entries' counts on a new snapshot", async () => {
    ensure("r1", status([entry("a.txt"), entry("b.txt"), entry("c.txt")]));
    await vi.advanceTimersByTimeAsync(STATUS_COUNTS_DEBOUNCE_MS);
    expect(mocks.repoStatusCounts).toHaveBeenCalledTimes(1);

    // a.txt flips kind (signature change), b.txt is unchanged,
    // c.txt vanished from the status entirely.
    ensure(
      "r1",
      status([entry("a.txt", "added", "unmodified"), entry("b.txt")]),
    );
    // Changed + removed drop immediately; unchanged keeps its counts.
    expect(countsFor("r1", "a.txt")).toBeUndefined();
    expect(countsFor("r1", "b.txt")).toBeDefined();
    expect(countsFor("r1", "c.txt")).toBeUndefined();

    await vi.advanceTimersByTimeAsync(STATUS_COUNTS_DEBOUNCE_MS);
    // Only the changed path refetches.
    expect(mocks.repoStatusCounts).toHaveBeenCalledTimes(2);
    expect(mocks.repoStatusCounts.mock.calls[1][1]).toEqual(["a.txt"]);
    expect(countsFor("r1", "a.txt")).toBeDefined();
  });

  it("re-ensuring the same snapshot with a warm cache fetches nothing", async () => {
    const snap = status([entry("a.txt")]);
    ensure("r1", snap);
    await vi.advanceTimersByTimeAsync(STATUS_COUNTS_DEBOUNCE_MS);
    ensure("r1", snap);
    await vi.advanceTimersByTimeAsync(STATUS_COUNTS_DEBOUNCE_MS * 2);
    expect(mocks.repoStatusCounts).toHaveBeenCalledTimes(1);
  });

  it("a failed batch is swallowed and retried on the next ensure", async () => {
    mocks.repoStatusCounts.mockRejectedValueOnce(new Error("boom"));
    const snap = status([entry("a.txt")]);
    ensure("r1", snap);
    await vi.advanceTimersByTimeAsync(STATUS_COUNTS_DEBOUNCE_MS);
    expect(countsFor("r1", "a.txt")).toBeUndefined();

    // Next status snapshot (new generation) retries the fetch.
    ensure("r1", status([entry("a.txt")]));
    await vi.advanceTimersByTimeAsync(STATUS_COUNTS_DEBOUNCE_MS);
    expect(mocks.repoStatusCounts).toHaveBeenCalledTimes(2);
    expect(countsFor("r1", "a.txt")).toBeDefined();
  });

  it("ignores null status and repos without countable entries", async () => {
    ensure("r1", null);
    ensure("", status([entry("a.txt")]));
    ensure("r1", status([entry("x.log", "unmodified", "ignored")]));
    await vi.advanceTimersByTimeAsync(STATUS_COUNTS_DEBOUNCE_MS * 2);
    expect(mocks.repoStatusCounts).not.toHaveBeenCalled();
  });

  it("with explicit entries, only those entries are queued (windowed lazy rule)", async () => {
    const snap = status([entry("a.txt"), entry("b.txt"), entry("c.txt")]);
    ensure("r1", snap, [snap.entries[1]!]);
    await vi.advanceTimersByTimeAsync(STATUS_COUNTS_DEBOUNCE_MS);
    expect(mocks.repoStatusCounts).toHaveBeenCalledTimes(1);
    expect(mocks.repoStatusCounts).toHaveBeenCalledWith("r1", ["b.txt"]);
    expect(countsFor("r1", "b.txt")).toBeDefined();
    expect(countsFor("r1", "a.txt")).toBeUndefined();

    // Widening the window queues the rest under the same generation.
    ensure("r1", snap, snap.entries);
    await vi.advanceTimersByTimeAsync(STATUS_COUNTS_DEBOUNCE_MS);
    expect(countsFor("r1", "a.txt")).toBeDefined();
    expect(countsFor("r1", "c.txt")).toBeDefined();
  });

  it("queues overlapping windows and rename sources once without scanning offscreen entries", async () => {
    const readPath = vi.fn(() => "offscreen");
    const offscreen = { ...entry("offscreen"), get path() { return readPath(); } };
    const renamed = entry("new", "renamed", "unmodified", "old");
    const visible = entry("visible");
    const snap = status([offscreen, renamed, visible]);
    ensure("r1", snap, [renamed]);
    ensure("r1", snap, [renamed, visible]);
    await vi.advanceTimersByTimeAsync(STATUS_COUNTS_DEBOUNCE_MS);
    expect(readPath).not.toHaveBeenCalled();
    expect(mocks.repoStatusCounts).toHaveBeenCalledExactlyOnceWith("r1", [
      "new", "old", "visible",
    ]);
  });

  it("releases closed repos and ignores late batches even when the id is reused", async () => {
    const snap = status([entry("cached")]);
    ensure("r1", snap);
    ensure("r2", snap);
    await vi.advanceTimersByTimeAsync(STATUS_COUNTS_DEBOUNCE_MS);
    const late = Promise.withResolvers<FileCounts[]>();
    mocks.repoStatusCounts.mockReturnValueOnce(late.promise);
    const pending = status([entry("cached"), entry("late"), entry("queued")]);
    ensure("r1", pending, [pending.entries[1]!]);
    await vi.advanceTimersByTimeAsync(STATUS_COUNTS_DEBOUNCE_MS);
    ensure("r1", pending, [pending.entries[2]!]);
    runRepoEvictors("r1");
    expect(countsFor("r1", "cached")).toBeUndefined();
    expect(countsFor("r2", "cached")).toBeDefined();
    ensure("r1", status([entry("fresh")]));
    late.resolve([row("late")]);
    await vi.advanceTimersByTimeAsync(STATUS_COUNTS_DEBOUNCE_MS);
    expect(countsFor("r1", "late")).toBeUndefined();
    expect(countsFor("r1", "queued")).toBeUndefined();
    expect(countsFor("r1", "fresh")).toBeDefined();
  });

  it("a null counts resolution degrades to no counts instead of throwing", async () => {
    // Regression: an unmocked repo_status_counts resolves null in some
    // harnesses; runRound used to throw on rows.length and surface as
    // an unhandled rejection (broke 57 e2e specs' error tracking).
    mocks.repoStatusCounts.mockResolvedValueOnce(
      null as unknown as FileCounts[],
    );
    const snap = status([entry("a.txt")]);
    ensure("r1", snap);
    await vi.advanceTimersByTimeAsync(STATUS_COUNTS_DEBOUNCE_MS);
    expect(countsFor("r1", "a.txt")).toBeUndefined();

    // The next generation retries and caches normally.
    ensure("r1", status([entry("a.txt")]));
    await vi.advanceTimersByTimeAsync(STATUS_COUNTS_DEBOUNCE_MS);
    expect(countsFor("r1", "a.txt")).toBeDefined();
  });

  it("tolerates mock-shaped statuses without an entries array", async () => {
    const broken = {
      ...status([entry("a.txt")]),
      entries: undefined as unknown as StatusEntry[],
    };
    ensure("r1", broken);
    await vi.advanceTimersByTimeAsync(STATUS_COUNTS_DEBOUNCE_MS * 2);
    expect(mocks.repoStatusCounts).not.toHaveBeenCalled();
  });
});
