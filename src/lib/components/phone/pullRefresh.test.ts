import { describe, expect, it, vi } from "vitest";
import {
  MAX_DRAG_PX,
  RESTING_PX,
  THRESHOLD_PX,
  dragOffset,
  pullArmed,
  pullRefresh,
} from "./pullRefresh";

/** A scroller with the two children the action addresses. */
function fixture(): { scroller: HTMLElement; content: HTMLElement; indicator: HTMLElement } {
  const scroller = document.createElement("div");
  const content = document.createElement("div");
  content.setAttribute("data-pull-content", "");
  const indicator = document.createElement("span");
  indicator.setAttribute("data-pull-indicator", "");
  scroller.append(indicator, content);
  document.body.append(scroller);
  return { scroller, content, indicator };
}

function touch(element: Element, type: string, clientY: number): void {
  // Only `clientY` is read; jsdom's TouchEventInit otherwise wants a full Touch.
  const touches = (type === "touchend" ? [] : [{ clientY }]) as unknown as Touch[];
  element.dispatchEvent(new TouchEvent(type, { touches }));
}

/** Lets every microtask queued by a settled refresh run. */
function settle(): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, 0));
}

describe("pull-to-refresh maths", () => {
  it("does not move until the finger travels", () => {
    expect(dragOffset(0)).toBe(0);
    expect(dragOffset(-40)).toBe(0);
    expect(dragOffset(THRESHOLD_PX)).toBe(THRESHOLD_PX / 2);
  });

  it("follows at half speed from the first pixel, without a jump", () => {
    expect(dragOffset(2)).toBe(1);
    expect(dragOffset(30)).toBe(15);
    // A pixel more never moves the content more than half a pixel.
    for (const distance of [1, 36, THRESHOLD_PX - 1, THRESHOLD_PX, THRESHOLD_PX + 1, 150]) {
      expect(dragOffset(distance + 1) - dragOffset(distance)).toBeLessThanOrEqual(0.5);
    }
  });

  it("resists past the threshold and caps out", () => {
    expect(dragOffset(THRESHOLD_PX + 40)).toBe(THRESHOLD_PX / 2 + 10);
    expect(dragOffset(10_000)).toBe(MAX_DRAG_PX);
    expect(pullArmed(THRESHOLD_PX - 1)).toBe(false);
    expect(pullArmed(THRESHOLD_PX)).toBe(true);
  });
});

describe("pullRefresh action", () => {
  it("refreshes after an armed pull and rests while it runs", async () => {
    const { scroller, content, indicator } = fixture();
    let release!: () => void;
    const refresh = vi.fn(() => new Promise<void>((resolve) => (release = resolve)));
    const action = pullRefresh(scroller, { refresh });

    touch(scroller, "touchstart", 100);
    touch(scroller, "touchmove", 100 + THRESHOLD_PX + 20);
    expect(indicator.hasAttribute("data-armed")).toBe(true);
    touch(scroller, "touchend", 0);

    expect(refresh).toHaveBeenCalledTimes(1);
    expect(indicator.hasAttribute("data-refreshing")).toBe(true);
    expect(content.style.transform).toBe(`translateY(${RESTING_PX}px)`);

    release();
    await settle();
    expect(indicator.hasAttribute("data-refreshing")).toBe(false);
    expect(content.style.transform).toBe("translateY(0px)");
    action.destroy();
    scroller.remove();
  });

  it("puts the list back when the refresh fails, and recovers for the next pull", async () => {
    const { scroller, content, indicator } = fixture();
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const refresh = vi
      .fn<() => Promise<void>>()
      .mockRejectedValueOnce(new Error("offline"))
      .mockResolvedValue(undefined);
    const action = pullRefresh(scroller, { refresh });

    touch(scroller, "touchstart", 100);
    touch(scroller, "touchmove", 100 + THRESHOLD_PX);
    touch(scroller, "touchend", 0);
    await settle();

    expect(warn).toHaveBeenCalledTimes(1);
    expect(indicator.hasAttribute("data-refreshing")).toBe(false);
    expect(content.style.transform).toBe("translateY(0px)");

    // A second pull is a normal pull again.
    touch(scroller, "touchstart", 100);
    touch(scroller, "touchmove", 100 + THRESHOLD_PX);
    touch(scroller, "touchend", 0);
    await settle();
    expect(refresh).toHaveBeenCalledTimes(2);
    expect(indicator.hasAttribute("data-refreshing")).toBe(false);
    warn.mockRestore();
    action.destroy();
    scroller.remove();
  });

  it("does not start a pull while a refresh is running or when disabled", async () => {
    const { scroller, content } = fixture();
    let release!: () => void;
    const refresh = vi.fn(() => new Promise<void>((resolve) => (release = resolve)));
    const action = pullRefresh(scroller, { refresh });

    touch(scroller, "touchstart", 100);
    touch(scroller, "touchmove", 100 + THRESHOLD_PX);
    touch(scroller, "touchend", 0);
    expect(refresh).toHaveBeenCalledTimes(1);
    expect(content.style.transform).toBe(`translateY(${RESTING_PX}px)`);

    // The list stays at rest: a new drag must not move it.
    touch(scroller, "touchstart", 100);
    touch(scroller, "touchmove", 300);
    expect(content.style.transform).toBe(`translateY(${RESTING_PX}px)`);
    touch(scroller, "touchend", 0);
    expect(refresh).toHaveBeenCalledTimes(1);
    release();
    await settle();

    action.update({ refresh, disabled: true });
    touch(scroller, "touchstart", 100);
    touch(scroller, "touchmove", 300);
    touch(scroller, "touchend", 0);
    expect(refresh).toHaveBeenCalledTimes(1);
    action.destroy();
    scroller.remove();
  });

  it("springs back without refreshing for a short pull", () => {
    const { scroller, content } = fixture();
    const refresh = vi.fn();
    const action = pullRefresh(scroller, { refresh });

    touch(scroller, "touchstart", 100);
    touch(scroller, "touchmove", 130);
    expect(content.style.transform).toBe(`translateY(${dragOffset(30)}px)`);
    touch(scroller, "touchend", 0);

    expect(refresh).not.toHaveBeenCalled();
    expect(content.style.transform).toBe("translateY(0px)");
    action.destroy();
    scroller.remove();
  });

  it("ignores a pull that does not start at the top", () => {
    const { scroller, content } = fixture();
    const refresh = vi.fn();
    const action = pullRefresh(scroller, { refresh });
    Object.defineProperty(scroller, "scrollTop", { value: 40, configurable: true });

    touch(scroller, "touchstart", 100);
    touch(scroller, "touchmove", 300);
    expect(content.style.transform).toBe("");
    touch(scroller, "touchend", 0);
    expect(refresh).not.toHaveBeenCalled();
    action.destroy();
    scroller.remove();
  });
});
