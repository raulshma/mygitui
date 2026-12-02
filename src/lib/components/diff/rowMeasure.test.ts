import { afterEach, describe, expect, it, vi } from "vitest";

describe("observeRowMeasure", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
    vi.resetModules();
  });

  it("caches .txt refs at attach and reads borderBoxSize without offsetHeight", async () => {
    const observed: Element[] = [];
    const unobserved: Element[] = [];
    let callback: ResizeObserverCallback | null = null;

    class MockRO {
      constructor(cb: ResizeObserverCallback) {
        callback = cb;
      }
      observe(el: Element) {
        observed.push(el);
      }
      unobserve(el: Element) {
        unobserved.push(el);
      }
      disconnect() {}
    }
    vi.stubGlobal("ResizeObserver", MockRO);

    const { observeRowMeasure } = await import("./rowMeasure");

    const row = document.createElement("div");
    const leftTxt = document.createElement("span");
    leftTxt.className = "txt";
    const rightTxt = document.createElement("span");
    rightTxt.className = "txt";
    row.append(leftTxt, rightTxt);

    const qsaSpy = vi.spyOn(row, "querySelectorAll");
    const reports: number[] = [];
    const stop = observeRowMeasure(row, (h) => reports.push(h));

    expect(qsaSpy).toHaveBeenCalledTimes(1);
    expect(observed).toEqual([row, leftTxt, rightTxt]);

    // Fire ResizeObserver with borderBoxSize on both .txt spans
    callback!(
      [
        {
          target: leftTxt,
          borderBoxSize: [{ blockSize: 40, inlineSize: 100 }],
          contentRect: { height: 20 } as DOMRectReadOnly,
        } as unknown as ResizeObserverEntry,
        {
          target: rightTxt,
          borderBoxSize: [{ blockSize: 60, inlineSize: 100 }],
          contentRect: { height: 20 } as DOMRectReadOnly,
        } as unknown as ResizeObserverEntry,
      ],
      {} as ResizeObserver,
    );

    // Must not re-query DOM and must report max borderBoxSize blockSize
    expect(qsaSpy).toHaveBeenCalledTimes(1);
    expect(reports).toEqual([60]);

    // Fallback to contentRect.height when borderBoxSize is absent
    callback!(
      [
        {
          target: rightTxt,
          contentRect: { height: 80 } as DOMRectReadOnly,
        } as unknown as ResizeObserverEntry,
      ],
      {} as ResizeObserver,
    );
    expect(reports).toEqual([60, 80]);

    stop();
    expect(unobserved).toEqual([row, leftTxt, rightTxt]);
  });

  it("re-attach observes newly added .txt spans and stops reporting removed ones", async () => {
    const observed: Element[] = [];
    const unobserved: Element[] = [];
    let callback: ResizeObserverCallback | null = null;

    class MockRO {
      constructor(cb: ResizeObserverCallback) {
        callback = cb;
      }
      observe(el: Element) {
        observed.push(el);
      }
      unobserve(el: Element) {
        unobserved.push(el);
      }
      disconnect() {}
    }
    vi.stubGlobal("ResizeObserver", MockRO);

    const { observeRowMeasure } = await import("./rowMeasure");

    const row = document.createElement("div");
    const leftTxt = document.createElement("span");
    leftTxt.className = "txt";
    row.append(leftTxt);

    const reports: number[] = [];
    const stop1 = observeRowMeasure(row, (h) => reports.push(h));
    expect(observed).toEqual([row, leftTxt]);

    // Simulate a pair row replacing its left half with a right half: detach,
    // mutate DOM, and re-attach.
    stop1();
    expect(unobserved).toEqual([row, leftTxt]);

    leftTxt.remove();
    const rightTxt = document.createElement("span");
    rightTxt.className = "txt";
    row.append(rightTxt);

    observed.length = 0;
    const stop2 = observeRowMeasure(row, (h) => reports.push(h));
    expect(observed).toEqual([row, rightTxt]);

    // Stale notification for the removed left span must be ignored.
    callback!(
      [
        {
          target: leftTxt,
          borderBoxSize: [{ blockSize: 120, inlineSize: 100 }],
          contentRect: { height: 120 } as DOMRectReadOnly,
        } as unknown as ResizeObserverEntry,
      ],
      {} as ResizeObserver,
    );
    expect(reports).toEqual([]);

    // Notification for the newly mounted right span reports its height.
    callback!(
      [
        {
          target: rightTxt,
          borderBoxSize: [{ blockSize: 72, inlineSize: 100 }],
          contentRect: { height: 72 } as DOMRectReadOnly,
        } as unknown as ResizeObserverEntry,
      ],
      {} as ResizeObserver,
    );
    expect(reports).toEqual([72]);

    stop2();
  });
});
