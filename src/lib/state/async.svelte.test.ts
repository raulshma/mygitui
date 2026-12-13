/**
 * Tests for the shared async-data machine (`$lib/state/async.svelte`):
 * state transitions, refresh-over-ready `previous` handling, stale-run
 * drops, and reset invalidation.
 */
import { describe, expect, it } from "vitest";
import { flushSync } from "svelte";
import { AsyncMap } from "./async.svelte";

describe("AsyncMap", () => {
  it("reads unknown keys as idle", () => {
    const map = new AsyncMap<number>();
    expect(map.get("k")).toEqual({ state: "idle" });
  });

  it("lands a successful run as ready", async () => {
    const map = new AsyncMap<number>();
    const value = await map.run("k", () => Promise.resolve(7));
    expect(value).toBe(7);
    expect(map.get("k")).toEqual({ state: "ready", data: 7 });
  });

  it("lands a failed run as error with the described message", async () => {
    const map = new AsyncMap<number>();
    const value = await map.run("k", () => Promise.reject(new Error("boom")));
    expect(value).toBeNull();
    expect(map.get("k")).toEqual({
      state: "error",
      message: "boom",
      previous: null,
    });
  });

  it("keeps ready data as previous while a refresh is in flight", async () => {
    const map = new AsyncMap<number>();
    await map.run("k", () => Promise.resolve(1));
    let release!: (v: number) => void;
    const inFlight = map.run(
      "k",
      () => new Promise<number>((r) => (release = r)),
    );
    expect(map.get("k")).toEqual({ state: "loading", previous: 1 });
    release(2);
    expect(await inFlight).toBe(2);
    expect(map.get("k")).toEqual({ state: "ready", data: 2 });
  });

  it("keeps previous data visible when a refresh fails", async () => {
    const map = new AsyncMap<number>();
    await map.run("k", () => Promise.resolve(1));
    await map.run("k", () => Promise.reject(new Error("nope")));
    expect(map.get("k")).toEqual({
      state: "error",
      message: "nope",
      previous: 1,
    });
  });

  it("keeps a failed refresh's previous data in flight on the retry", async () => {
    const map = new AsyncMap<number>();
    await map.run("k", () => Promise.resolve(1));
    await map.run("k", () => Promise.reject(new Error("nope")));
    expect(map.get("k")).toEqual({
      state: "error",
      message: "nope",
      previous: 1,
    });
    // A visible retry after the error must not blank the stale data: the
    // loading flip carries the error entry's previous along.
    let release!: (v: number) => void;
    const inFlight = map.run(
      "k",
      () => new Promise<number>((r) => (release = r)),
    );
    expect(map.get("k")).toEqual({ state: "loading", previous: 1 });
    release(2);
    expect(await inFlight).toBe(2);
    expect(map.get("k")).toEqual({ state: "ready", data: 2 });
  });

  it("clears a previous error the moment a new run starts", async () => {
    const map = new AsyncMap<number>();
    await map.run("k", () => Promise.reject(new Error("first")));
    let release!: (v: number) => void;
    const inFlight = map.run(
      "k",
      () => new Promise<number>((r) => (release = r)),
    );
    expect(map.get("k")).toEqual({ state: "loading", previous: null });
    release(3);
    await inFlight;
    expect(map.get("k")).toEqual({ state: "ready", data: 3 });
  });

  it("coalesces concurrent ensure calls into one in-flight request", async () => {
    const map = new AsyncMap<number>();
    let release!: (value: number) => void;
    let calls = 0;
    const first = map.ensure("k", () => {
      calls += 1;
      return new Promise<number>((resolve) => (release = resolve));
    }, 1_000);
    const second = map.ensure("k", () => {
      calls += 1;
      return Promise.resolve(8);
    }, 1_000);
    expect(calls).toBe(1);
    release(7);
    await expect(first).resolves.toBe(7);
    await expect(second).resolves.toBe(7);
    expect(map.get("k")).toEqual({ state: "ready", data: 7 });
  });

  it("drops a superseded run: its result never lands and it resolves null", async () => {
    const map = new AsyncMap<number>();
    let releaseA!: (v: number) => void;
    const a = map.run("k", () => new Promise<number>((r) => (releaseA = r)));
    const b = await map.run("k", () => Promise.resolve(2));
    expect(b).toBe(2);
    expect(map.get("k")).toEqual({ state: "ready", data: 2 });
    releaseA(1);
    expect(await a).toBeNull();
    expect(map.get("k")).toEqual({ state: "ready", data: 2 });
  });

  it("reset drops the entry and invalidates an in-flight run", async () => {
    const map = new AsyncMap<number>();
    await map.run("k", () => Promise.resolve(1));
    let release!: (v: number) => void;
    const inFlight = map.run(
      "k",
      () => new Promise<number>((r) => (release = r)),
    );
    map.reset("k");
    expect(map.get("k")).toEqual({ state: "idle" });
    release(9);
    expect(await inFlight).toBeNull();
    expect(map.get("k")).toEqual({ state: "idle" });
  });

  it("silent runs keep the visible entry while in flight", async () => {
    const map = new AsyncMap<number>();
    await map.run("k", () => Promise.resolve(1));
    let release!: (v: number) => void;
    const inFlight = map.run(
      "k",
      () => new Promise<number>((r) => (release = r)),
      { silent: true },
    );
    expect(map.get("k")).toEqual({ state: "ready", data: 1 });
    release(2);
    expect(await inFlight).toBe(2);
    expect(map.get("k")).toEqual({ state: "ready", data: 2 });
  });

  it("a silent failure keeps ready data visible under the error", async () => {
    const map = new AsyncMap<number>();
    await map.run("k", () => Promise.resolve(1));
    await map.run("k", () => Promise.reject(new Error("background")), {
      silent: true,
    });
    expect(map.get("k")).toEqual({
      state: "error",
      message: "background",
      previous: 1,
    });
  });

  it("onError observes a failure without changing the landed state", async () => {
    const map = new AsyncMap<number>();
    const seen: unknown[] = [];
    await map.run("k", () => Promise.reject(new Error("boom")), {
      onError: (err) => seen.push(err),
    });
    expect(seen).toHaveLength(1);
    expect(map.get("k")).toEqual({
      state: "error",
      message: "boom",
      previous: null,
    });
  });

  it("set writes a ready entry directly", () => {
    const map = new AsyncMap<number>();
    map.set("k", 5);
    expect(map.get("k")).toEqual({ state: "ready", data: 5 });
  });

  it("resetPrefix drops matching entries and invalidates their runs", async () => {
    const map = new AsyncMap<number>();
    map.set("r1:1:a", 1);
    map.set("r1:1:b", 2);
    map.set("r1:2:a", 3);
    let release!: (v: number) => void;
    const inFlight = map.run(
      "r1:1:b",
      () => new Promise<number>((r) => (release = r)),
    );
    map.resetPrefix("r1:1:");
    expect(map.get("r1:1:a")).toEqual({ state: "idle" });
    expect(map.get("r1:1:b")).toEqual({ state: "idle" });
    expect(map.get("r1:2:a")).toEqual({ state: "ready", data: 3 });
    release(9);
    expect(await inFlight).toBeNull();
  });

  it("resetPrefix invalidates a silent in-flight run on a previously idle key", async () => {
    const map = new AsyncMap<number>();
    let release!: (v: number) => void;
    const inFlight = map.run(
      "r1:1:silent",
      () => new Promise<number>((r) => (release = r)),
      { silent: true },
    );
    // Silent run on an idle key has no #entries slot yet, only #inflight/#seqs.
    expect(map.get("r1:1:silent")).toEqual({ state: "idle" });

    map.resetPrefix("r1:1:");
    release(42);
    expect(await inFlight).toBeNull();
    expect(map.get("r1:1:silent")).toEqual({ state: "idle" });
  });

  it("resetPrefix drops the TTL clock: ensure re-fetches a re-added subtree", async () => {
    const map = new AsyncMap<number>();
    let calls = 0;
    const fetch = (): Promise<number> => {
      calls += 1;
      return Promise.resolve(1);
    };
    await map.ensure("r1:a", fetch, 60_000);
    map.resetPrefix("r1:");
    // The dropped subtree must not resolve from the stale readyAt clock.
    await map.ensure("r1:a", fetch, 60_000);
    expect(calls).toBe(2);
  });

  it("an equals match skips the write and keeps the entry identity", async () => {
    const map = new AsyncMap<{ n: number }>();
    const first = { n: 1 };
    await map.run("k", () => Promise.resolve(first));
    let reads = 0;
    const dispose = $effect.root(() => {
      $effect(() => {
        map.get("k");
        reads += 1;
      });
    });
    flushSync();
    try {
      expect(reads).toBe(1);
      // Unchanged SILENT refresh: zero reactive writes, the landed object
      // is returned (not the fresh lookalike).
      const untouched = await map.run("k", () => Promise.resolve({ n: 1 }), {
        silent: true,
        equals: (a, b) => a.n === b.n,
      });
      expect(untouched).toBe(first);
      const landed = map.get("k");
      expect(landed.state === "ready" ? landed.data : null).toBe(first);
      flushSync();
      expect(reads).toBe(1);
      // A changed value still writes through.
      const changed = await map.run("k", () => Promise.resolve({ n: 2 }), {
        silent: true,
        equals: (a, b) => a.n === b.n,
      });
      expect(changed).toEqual({ n: 2 });
      flushSync();
      expect(reads).toBe(2);
      // Unchanged VISIBLE refresh: the loading flip resolves with the
      // previous object, so identity survives the refresh too.
      const before = map.get("k");
      const visible = await map.run("k", () => Promise.resolve({ n: 2 }), {
        equals: (a, b) => a.n === b.n,
      });
      flushSync();
      expect(map.get("k").state).toBe("ready");
      expect(visible).toBe(before.state === "ready" ? before.data : null);
    } finally {
      dispose();
    }
  });

  it("an in-flight run keeps the seq counter alive across a reset", async () => {
    // Regression: pruning the counter while a run is still in flight would
    // let the stale run's seq collide with a fresh run's re-minted seq.
    const map = new AsyncMap<number>();
    let releaseStale!: (v: number) => void;
    const stale = map.run(
      "k",
      () => new Promise<number>((r) => (releaseStale = r)),
    );
    map.reset("k");
    let releaseFresh!: (v: number) => void;
    const fresh = map.run(
      "k",
      () => new Promise<number>((r) => (releaseFresh = r)),
    );
    releaseStale(7); // the stale run settles LAST-but-one
    expect(await stale).toBeNull();
    releaseFresh(8);
    expect(await fresh).toBe(8);
    expect(map.get("k")).toEqual({ state: "ready", data: 8 });
  });
});
