/**
 * Unit tests for the stats store (`$lib/stats/statsStore.svelte`). The IPC
 * client is fully mocked (`vi.mock`) — no Tauri runtime is touched.
 */

import { beforeEach, describe, expect, it, vi } from "vitest";
import { commitActivity, contributorStats } from "$lib/ipc/client";
import type { DayCount } from "$lib/ipc/client";
import { DEFAULT_MAX_DAYS, StatsStore, statsStore } from "./statsStore.svelte";

vi.mock("$lib/ipc/client", () => ({
  commitActivity: vi.fn(),
  contributorStats: vi.fn(),
}));

const mockActivity = vi.mocked(commitActivity);
const mockContributors = vi.mocked(contributorStats);

/** Deferred promise controls (assert intermediate loading states). */
function deferred<T>(): { promise: Promise<T>; resolve: (v: T) => void } {
  let resolve!: (v: T) => void;
  const promise = new Promise<T>((res) => (resolve = res));
  return { promise, resolve };
}

const ACTIVITY: DayCount[] = [
  { day: "2026-10-06", count: 3 },
  { day: "2026-10-07", count: 1 },
];

const CONTRIBUTORS = [
  {
    name: "Alice",
    email: "alice@acme.dev",
    count: 3,
    first_day: "2026-10-06",
    last_day: "2026-10-07",
  },
];

describe("StatsStore", () => {
  beforeEach(() => {
    mockActivity.mockReset();
    mockContributors.mockReset();
    statsStore.clearAll();
  });

  it("starts empty and loads both rollups into the entry", async () => {
    const store = new StatsStore();
    mockActivity.mockResolvedValue(ACTIVITY);
    mockContributors.mockResolvedValue(CONTRIBUTORS);

    await store.load("r1");

    expect(mockActivity).toHaveBeenCalledWith("r1", DEFAULT_MAX_DAYS, null);
    expect(mockContributors).toHaveBeenCalledWith("r1", DEFAULT_MAX_DAYS);
    expect(store.entry("r1")).toMatchObject({
      activity: ACTIVITY,
      contributors: CONTRIBUTORS,
      loading: false,
      error: null,
      author: null,
      maxDays: DEFAULT_MAX_DAYS,
    });
    // $state proxies deep-clone assignments: compare structurally.
    expect(store.activity("r1")).toEqual(ACTIVITY);
    expect(store.contributors("r1")).toEqual(CONTRIBUTORS);
  });

  it("surfaces the loading flag while in flight", async () => {
    const store = new StatsStore();
    const gate = deferred<DayCount[]>();
    mockActivity.mockReturnValue(gate.promise);
    mockContributors.mockResolvedValue([]);

    const pending = store.load("r1");
    expect(store.isLoading("r1")).toBe(true);
    gate.resolve([]);
    await pending;
    expect(store.isLoading("r1")).toBe(false);
  });

  it("forwards a trimmed author filter and records it on the entry", async () => {
    const store = new StatsStore();
    mockActivity.mockResolvedValue([]);
    mockContributors.mockResolvedValue([]);

    await store.load("r1", { author: "  alice  ", maxDays: 30 });

    expect(mockActivity).toHaveBeenCalledWith("r1", 30, "alice");
    expect(store.entry("r1")).toMatchObject({ author: "alice", maxDays: 30 });
  });

  it("treats a blank author as no filter and clamps the window", async () => {
    const store = new StatsStore();
    mockActivity.mockResolvedValue([]);
    mockContributors.mockResolvedValue([]);

    await store.load("r1", { author: "   ", maxDays: 0 });

    expect(mockActivity).toHaveBeenCalledWith("r1", 1, null);
    expect(store.entry("r1").author).toBeNull();
  });

  it("keeps previous data and stores the error on failure", async () => {
    const store = new StatsStore();
    mockActivity.mockResolvedValue(ACTIVITY);
    mockContributors.mockResolvedValue(CONTRIBUTORS);
    await store.load("r1");

    mockActivity.mockRejectedValue(new Error("repo not open"));
    mockContributors.mockRejectedValue("boom");
    await store.load("r1", { author: "alice" });

    expect(store.entry("r1")).toMatchObject({
      activity: ACTIVITY,
      contributors: CONTRIBUTORS,
      loading: false,
      error: "repo not open",
      author: "alice",
    });
  });

  it("reuses the cached contributors when the window is unchanged", async () => {
    const store = new StatsStore();
    mockActivity.mockResolvedValue(ACTIVITY);
    mockContributors.mockResolvedValue(CONTRIBUTORS);
    await store.load("r1");

    // An author edit with the SAME window: only the activity re-fetches
    // (contributor rollups ignore the author filter).
    const activity2: DayCount[] = [{ day: "2026-10-08", count: 7 }];
    mockActivity.mockResolvedValue(activity2);
    await store.load("r1", { author: "alice" });
    expect(mockContributors).toHaveBeenCalledTimes(1);
    expect(store.entry("r1")).toMatchObject({
      activity: activity2,
      contributors: CONTRIBUTORS,
      author: "alice",
      maxDays: DEFAULT_MAX_DAYS,
      error: null,
    });

    // A DIFFERENT window re-fetches the rollups with it.
    await store.load("r1", { author: "alice", maxDays: 30 });
    expect(mockContributors).toHaveBeenCalledTimes(2);
    expect(mockContributors).toHaveBeenLastCalledWith("r1", 30);
  });

  it("a re-filter after a failed rollup load reuses the (kept) contributors", async () => {
    const store = new StatsStore();
    mockActivity.mockResolvedValue(ACTIVITY);
    mockContributors.mockResolvedValue(CONTRIBUTORS);
    await store.load("r1");

    // First re-filter fails on the activity only: the previous data (and the
    // cached-contributors coverage) stays intact.
    mockActivity.mockRejectedValueOnce(new Error("git blew up"));
    await store.load("r1", { author: "alice" });
    expect(store.entry("r1").error).toBe("git blew up");

    // The next attempt reuses the contributors again (no re-fetch).
    mockActivity.mockResolvedValue([]);
    await store.load("r1", { author: "bob" });
    expect(mockContributors).toHaveBeenCalledTimes(1);
    expect(store.contributors("r1")).toEqual(CONTRIBUTORS);
  });

  it("drops a superseded load: rapid author edits cannot land out of order", async () => {
    const store = new StatsStore();
    const gate = deferred<DayCount[]>();
    let resolved = 0;
    mockActivity.mockImplementation(() => {
      resolved += 1;
      return resolved === 1 ? gate.promise : Promise.resolve([{ day: "2026-01-01", count: 2 }]);
    });
    mockContributors.mockResolvedValue([]);

    const first = store.load("r1", { author: "a" });
    const second = store.load("r1", { author: "b" });
    gate.resolve([{ day: "2026-02-02", count: 1 }]);
    await Promise.all([first, second]);

    // The slow "a" response must not overwrite the newer "b" load.
    expect(store.entry("r1")).toMatchObject({ author: "b", error: null });
    expect(store.activity("r1")).toEqual([{ day: "2026-01-01", count: 2 }]);
    expect(store.isLoading("r1")).toBe(false);
  });

  it("dedupes identical in-flight loads", async () => {
    const store = new StatsStore();
    const gate = deferred<DayCount[]>();
    mockActivity.mockReturnValue(gate.promise);
    mockContributors.mockResolvedValue([]);

    const a = store.load("r1");
    const b = store.load("r1");
    expect(a).toBe(b);
    expect(mockActivity).toHaveBeenCalledTimes(1);

    // A different filter is a different key: not deduped.
    void store.load("r1", { author: "alice" });
    expect(mockActivity).toHaveBeenCalledTimes(2);

    gate.resolve([]);
    await Promise.all([a, b]);
  });

  it("clear drops the repo entry", async () => {
    const store = new StatsStore();
    mockActivity.mockResolvedValue([]);
    mockContributors.mockResolvedValue([]);
    await store.load("r1");

    store.clear("r1");
    expect(store.entry("r1").activity).toEqual([]);
    expect(store.isLoading("r1")).toBe(false);
    // The coverage marker goes with the entry: the next load re-fetches
    // both rollups (not the cached-contributors shortcut).
    await store.load("r1");
    expect(mockContributors).toHaveBeenCalledTimes(2);
  });

  it("does not reuse a superseded in-flight promise on rapid A -> B -> A filter flip", async () => {
    const store = new StatsStore();
    const gateA1 = deferred<DayCount[]>();
    const gateB = deferred<DayCount[]>();
    const gateA2 = deferred<DayCount[]>();
    let calls = 0;
    mockActivity.mockImplementation(() => {
      calls += 1;
      if (calls === 1) return gateA1.promise;
      if (calls === 2) return gateB.promise;
      return gateA2.promise;
    });
    mockContributors.mockResolvedValue(CONTRIBUTORS);

    const pA1 = store.load("r1", { author: "alice" });
    const pB = store.load("r1", { author: "bob" });
    const pA2 = store.load("r1", { author: "alice" });

    // A2 must not coalesce onto stale A1 (whose seq was superseded by B).
    expect(pA2).not.toBe(pA1);
    expect(mockActivity).toHaveBeenCalledTimes(3);

    // Resolve stale A1 and B first; A2 is still in flight and must remain loading.
    gateA1.resolve([{ day: "2026-01-01", count: 1 }]);
    gateB.resolve([{ day: "2026-01-02", count: 2 }]);
    await Promise.all([pA1, pB]);
    expect(store.isLoading("r1")).toBe(true);

    // Resolving A2 lands the fresh data and clears loading.
    const freshA: DayCount[] = [{ day: "2026-01-03", count: 9 }];
    gateA2.resolve(freshA);
    await pA2;
    expect(store.isLoading("r1")).toBe(false);
    expect(store.entry("r1")).toMatchObject({
      author: "alice",
      activity: freshA,
      error: null,
    });
  });

  it("clear prunes in-flight entry so load -> clear -> load starts a fresh request", async () => {
    const store = new StatsStore();
    const gate1 = deferred<DayCount[]>();
    const gate2 = deferred<DayCount[]>();
    mockActivity.mockReturnValueOnce(gate1.promise).mockReturnValueOnce(gate2.promise);
    mockContributors.mockResolvedValue(CONTRIBUTORS);

    const first = store.load("r1");
    store.clear("r1");
    const second = store.load("r1");

    expect(second).not.toBe(first);
    expect(mockActivity).toHaveBeenCalledTimes(2);

    // Old request settling after clear must not land or wipe the new in-flight entry.
    gate1.resolve([{ day: "2026-01-01", count: 1 }]);
    await first;
    expect(store.isLoading("r1")).toBe(true);

    const fresh: DayCount[] = [{ day: "2026-02-02", count: 5 }];
    gate2.resolve(fresh);
    await second;
    expect(store.isLoading("r1")).toBe(false);
    expect(store.activity("r1")).toEqual(fresh);
  });
});