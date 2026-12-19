import { describe, expect, it } from "vitest";
import {
  LONG_PRESS_MAX_MOVE_PX,
  LONG_PRESS_MS,
  PULL_REFRESH_DISTANCE_PX,
  SWIPE_MAX_DURATION_MS,
  SWIPE_MIN_DISTANCE_PX,
  longPressFired,
  pullIntent,
  swipeIntent,
} from "./swipe";

describe("swipeIntent", () => {
  it("classifies a fast horizontal flick in each direction", () => {
    expect(swipeIntent(120, 4, 200)).toBe("right");
    expect(swipeIntent(-120, -4, 200)).toBe("left");
  });

  it("accepts exactly the minimum distance, rejects one pixel less", () => {
    expect(swipeIntent(SWIPE_MIN_DISTANCE_PX, 0, 100)).toBe("right");
    expect(swipeIntent(SWIPE_MIN_DISTANCE_PX - 1, 0, 100)).toBeNull();
  });

  it("rejects vertical-dominant movement (scrolls)", () => {
    expect(swipeIntent(80, 60, 200)).toBeNull();
    expect(swipeIntent(80, 40, 200)).toBe("right"); // exactly 2x dominance
    expect(swipeIntent(80, 41, 200)).toBeNull();
  });

  it("rejects slow drags beyond the duration budget", () => {
    expect(swipeIntent(200, 0, SWIPE_MAX_DURATION_MS)).toBe("right");
    expect(swipeIntent(200, 0, SWIPE_MAX_DURATION_MS + 1)).toBeNull();
  });

  it("rejects taps and jitter", () => {
    expect(swipeIntent(3, 2, 120)).toBeNull();
    expect(swipeIntent(0, 0, 0)).toBeNull();
  });
});

describe("longPressFired", () => {
  it("fires at the hold threshold with no movement", () => {
    expect(longPressFired(0, LONG_PRESS_MS)).toBe(true);
  });

  it("does not fire early, and cancels once movement exceeds the allowance", () => {
    expect(longPressFired(0, LONG_PRESS_MS - 1)).toBe(false);
    expect(longPressFired(LONG_PRESS_MAX_MOVE_PX, LONG_PRESS_MS)).toBe(true);
    expect(longPressFired(LONG_PRESS_MAX_MOVE_PX + 1, LONG_PRESS_MS)).toBe(false);
  });
});

describe("pullIntent", () => {
  it("fires at the threshold distance from the top", () => {
    expect(pullIntent(PULL_REFRESH_DISTANCE_PX, true)).toBe(true);
    expect(pullIntent(PULL_REFRESH_DISTANCE_PX - 1, true)).toBe(false);
  });

  it("never fires mid-scroll or pulling up", () => {
    expect(pullIntent(200, false)).toBe(false);
    expect(pullIntent(-200, true)).toBe(false);
  });
});
