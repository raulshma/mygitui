import { describe, expect, it } from "vitest";
import { TransferPacer, paceDelayMs } from "./pacer";

describe("paceDelayMs (pure pacing core, mirrors Rust throttle_delay)", () => {
  it("never waits when unlimited or nothing sent", () => {
    expect(paceDelayMs(0, 1_000_000, 0)).toBe(0);
    expect(paceDelayMs(0, 0, 1_000)).toBe(0);
  });

  it("charges the full first-chunk budget from a cold window", () => {
    expect(paceDelayMs(0, 1_000, 1_000)).toBe(1_000);
    expect(paceDelayMs(0, 500, 1_000)).toBe(500);
  });

  it("counts elapsed window time against the budget", () => {
    expect(paceDelayMs(600, 1_000, 1_000)).toBe(400);
    expect(paceDelayMs(5_000, 1_000, 1_000)).toBe(0);
  });
});

describe("TransferPacer", () => {
  function fakeClock() {
    let now = 0;
    const sleeps: number[] = [];
    return {
      sleeps,
      advance: (ms: number) => {
        now += ms;
      },
      deps: {
        now: () => now,
        sleep: async (ms: number) => {
          sleeps.push(ms);
          now += ms;
        },
      },
    };
  }

  it("unlimited rate never sleeps", async () => {
    const clock = fakeClock();
    const pacer = new TransferPacer(clock.deps);
    await pacer.throttle(1_000_000, 0, () => true);
    expect(clock.sleeps).toEqual([]);
  });

  it("paces cumulative chunks to the budget (1000 B/s)", async () => {
    const clock = fakeClock();
    const pacer = new TransferPacer(clock.deps);
    // First 500 B at 1000 B/s → 500 ms of slices (10 × 50 ms).
    await pacer.throttle(500, 1_000, () => true);
    expect(clock.sleeps).toHaveLength(10);
    expect(clock.sleeps.every((s) => s === 50)).toBe(true);
    // Window already spent 500 ms; next 500 B needs another 500 ms.
    await pacer.throttle(500, 1_000, () => true);
    expect(clock.sleeps).toHaveLength(20);
  });

  it("stops sleeping early when shouldContinue flips false (cancel/pause)", async () => {
    const clock = fakeClock();
    const pacer = new TransferPacer(clock.deps);
    let cont = true;
    const stopAfterTwo = () => {
      if (clock.sleeps.length >= 2) cont = false;
      return cont;
    };
    await pacer.throttle(10_000, 1_000, stopAfterTwo);
    expect(clock.sleeps.length).toBeLessThanOrEqual(3);
  });

  it("reset restarts the window (post-pause: no banked burst credit)", async () => {
    const clock = fakeClock();
    const pacer = new TransferPacer(clock.deps);
    await pacer.throttle(500, 1_000, () => true); // spends 500 ms, banks nothing
    clock.advance(60_000); // a long pause would bank 60 s of credit…
    pacer.reset(); // …but reset discards it: next chunk pays full pace
    const before = clock.sleeps.length;
    await pacer.throttle(500, 1_000, () => true);
    expect(clock.sleeps.length - before).toBe(10);
  });
});
