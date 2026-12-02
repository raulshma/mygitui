/**
 * VirtualList component tests (jsdom, no real layout): windowing math with
 * a stubbed viewport, programmatic scrollToIndex, snippet passthrough
 * (item + flat index), aria passthrough and the empty window. A test host
 * (VirtualList.test.host.svelte) supplies the snippets and delegates the
 * instance's scroll API — snippet props are not buildable from plain JS.
 */
import { cleanup, render } from "@testing-library/svelte";
import { afterEach, describe, expect, it, vi } from "vitest";
import { tick } from "svelte";
import VirtualListHost from "./VirtualList.test.host.svelte";
import type { TestItem } from "./VirtualList.test.host.svelte";

function items(count: number): TestItem[] {
  return Array.from({ length: count }, (_, i) => ({ id: `item-${i}` }));
}

async function flushFrame(): Promise<void> {
  await new Promise<void>((resolve) => requestAnimationFrame(() => resolve()));
  await tick();
}

/**
 * Stubs the scroller's layout box (jsdom has none). The scroll dispatch
 * re-runs the tracker with the stubbed metrics — the ResizeObserver stub
 * never fires, so the scroll listener is the only update path in tests.
 */
function stubScroller(scroller: HTMLElement, height: number): void {
  let scrollTop = 0;
  Object.defineProperty(scroller, "clientHeight", {
    configurable: true,
    value: height,
  });
  Object.defineProperty(scroller, "scrollTop", {
    configurable: true,
    get: () => scrollTop,
    set: (value: number) => {
      scrollTop = value;
      scroller.dispatchEvent(new Event("scroll"));
    },
  });
  // The ResizeObserver stub never fires; a scroll dispatch is the only way
  // to re-run the tracker with the stubbed metrics after mount.
  scroller.dispatchEvent(new Event("scroll"));
}

let capturedResizeCb: ResizeObserverCallback | null = null;
class CapturingResizeObserver {
  constructor(cb: ResizeObserverCallback) {
    capturedResizeCb = cb;
  }
  observe() {}
  unobserve() {}
  disconnect() {}
}

afterEach(cleanup);

describe("VirtualList", () => {
  it("renders a window of rows (plus overscan), not the whole list", async () => {
    const { component } = render(VirtualListHost, {
      items: items(1000),
      rowHeight: 24,
      overscan: 2,
    });
    stubScroller(component.scroller() as HTMLElement, 240); // 10 rows visible
    await flushFrame();

    const scroller = component.scroller() as HTMLElement;
    const rows = scroller.querySelectorAll<HTMLElement>(".vl-row");
    expect(rows.length).toBeGreaterThan(10);
    expect(rows.length).toBeLessThan(30);
    // First row mounts at the top offset; the window carries the total height.
    expect(rows[0]!.style.top).toBe("0px");
    expect(scroller.querySelector<HTMLElement>(".vl-rows")!.style.height).toBe(
      `${1000 * 24}px`,
    );
    expect(scroller.querySelector<HTMLElement>(".test-row")!.textContent).toContain(
      "item-0",
    );
  });

  it("windows shift with the scroll offset (spacer + absolute rows)", async () => {
    const { component } = render(VirtualListHost, {
      items: items(1000),
      rowHeight: 24,
      overscan: 0,
    });
    const scroller = component.scroller() as HTMLElement;
    stubScroller(scroller, 240);
    scroller.scrollTop = 24 * 100; // scrolled 100 rows down
    await flushFrame();

    const first = scroller.querySelector<HTMLElement>(".vl-row");
    expect(first!.style.top).toBe(`${24 * 100}px`);
    expect(first!.textContent).toContain("item-100");
  });

  it("passes the flat index to the row snippet", async () => {
    const { component } = render(VirtualListHost, { items: items(5) });
    const scroller = component.scroller() as HTMLElement;
    stubScroller(scroller, 240);
    await tick();
    const rows = [...scroller.querySelectorAll<HTMLElement>(".test-row")];
    expect(rows.map((row) => row.dataset.index)).toEqual(
      rows.map((_, index) => String(index)),
    );
    expect(rows.map((row) => row.dataset.id)).toEqual(
      rows.map((_, index) => `item-${index}`),
    );
  });

  it("applies aria role/label to the row container", async () => {
    const { component } = render(VirtualListHost, {
      items: items(5),
      ariaRole: "list",
      ariaLabel: "Test rows",
    });
    const container = component
      .scroller()!
      .querySelector<HTMLElement>(".vl-rows");
    expect(container!.getAttribute("role")).toBe("list");
    expect(container!.getAttribute("aria-label")).toBe("Test rows");
  });

  it("spreads scrollerProps onto the scrolling viewport", async () => {
    const { component } = render(VirtualListHost, {
      items: items(5),
      scrollerProps: { role: "tree", "aria-label": "Files", tabindex: 0 },
    });
    const scroller = component.scroller()!;
    expect(scroller.getAttribute("role")).toBe("tree");
    expect(scroller.getAttribute("aria-label")).toBe("Files");
    expect(scroller.getAttribute("tabindex")).toBe("0");
  });

  it("renders no rows when items are empty (total height 0)", async () => {
    const { component } = render(VirtualListHost, { items: [] });
    const scroller = component.scroller() as HTMLElement;
    await tick();
    expect(scroller.querySelectorAll(".vl-row").length).toBe(0);
    expect(scroller.querySelector<HTMLElement>(".vl-rows")!.style.height).toBe(
      "0px",
    );
  });

  it("scrollToIndex clamps to the valid range and aligns nearest/center", async () => {
    const { component } = render(VirtualListHost, { items: items(100) });
    const scroller = component.scroller() as HTMLElement;
    stubScroller(scroller, 240); // 10 rows visible

    // Row 0 already visible → no movement.
    component.scrollToIndex(0);
    expect(scroller.scrollTop).toBe(0);
    // Row 50 far below → lands on the bottom edge.
    component.scrollToIndex(50);
    expect(scroller.scrollTop).toBe(50 * 24 + 24 - 240);
    // Row 11 now above the window → lands on the top edge.
    component.scrollToIndex(11);
    expect(scroller.scrollTop).toBe(11 * 24);
    // Center alignment positions the row mid-viewport regardless.
    component.scrollToIndex(10, "center");
    expect(scroller.scrollTop).toBe(10 * 24 + 12 - 120);
    // Out-of-range indexes clamp to the ends.
    component.scrollToIndex(-5);
    expect(scroller.scrollTop).toBe(0);
    component.scrollToIndex(999, "nearest");
    expect(scroller.scrollTop).toBe(99 * 24 + 24 - 240); // clamped to last row
  });

  it("viewportSize/viewportScrollTop reflect the tracked scroller", async () => {
    const { component } = render(VirtualListHost, { items: items(10) });
    const scroller = component.scroller() as HTMLElement;
    stubScroller(scroller, 320);
    scroller.scrollTop = 96;
    expect(component.viewportSize()).toBe(320);
    expect(component.viewportScrollTop()).toBe(96);
    expect(component.scroller()).toBe(scroller);
  });

  it("coalesces multiple scroll events in a frame and cancels pending rAF on unmount", async () => {
    const callbacks: FrameRequestCallback[] = [];
    const rafSpy = vi
      .spyOn(globalThis, "requestAnimationFrame")
      .mockImplementation((cb) => {
        callbacks.push(cb);
        return callbacks.length;
      });
    const cancelSpy = vi
      .spyOn(globalThis, "cancelAnimationFrame")
      .mockImplementation(() => {});
    try {
      const { component, unmount } = render(VirtualListHost, {
        items: items(1000),
        rowHeight: 24,
        overscan: 0,
      });
      const scroller = component.scroller() as HTMLElement;
      stubScroller(scroller, 240);
      // Multiple scroll events before the frame fires only schedule one rAF.
      scroller.scrollTop = 24 * 10;
      scroller.scrollTop = 24 * 50;
      expect(rafSpy).toHaveBeenCalledTimes(1);

      callbacks[0]!(0);
      await tick();
      expect(scroller.querySelector<HTMLElement>(".vl-row")!.textContent).toContain(
        "item-50",
      );

      // Schedule another rAF and unmount before it fires.
      scroller.scrollTop = 24 * 60;
      expect(rafSpy).toHaveBeenCalledTimes(2);
      unmount();
      expect(cancelSpy).toHaveBeenCalledWith(2);
    } finally {
      rafSpy.mockRestore();
      cancelSpy.mockRestore();
    }
  });

  it("scrollToIndex updates the visible window synchronously without waiting for rAF", async () => {
    const rafSpy = vi
      .spyOn(globalThis, "requestAnimationFrame")
      .mockImplementation(() => 1);
    const cancelSpy = vi
      .spyOn(globalThis, "cancelAnimationFrame")
      .mockImplementation(() => {});
    try {
      const { component } = render(VirtualListHost, {
        items: items(1000),
        rowHeight: 24,
        overscan: 0,
      });
      const scroller = component.scroller() as HTMLElement;
      stubScroller(scroller, 240);
      component.scrollToIndex(200, "center");
      await tick();
      const first = scroller.querySelector<HTMLElement>(".vl-row");
      expect(first).not.toBeNull();
      expect(first!.textContent).toContain("item-195");
    } finally {
      rafSpy.mockRestore();
      cancelSpy.mockRestore();
    }
  });

  it("refreshes scrollTop via ResizeObserver when hide/show resets node.scrollTop to 0", async () => {
    capturedResizeCb = null;
    vi.stubGlobal("ResizeObserver", CapturingResizeObserver);

    try {
      const { component } = render(VirtualListHost, {
        items: items(1000),
        rowHeight: 24,
        overscan: 0,
      });
      const scroller = component.scroller() as HTMLElement;
      let currentScrollTop = 0;
      let currentClientHeight = 240;
      Object.defineProperty(scroller, "clientHeight", {
        configurable: true,
        get: () => currentClientHeight,
      });
      Object.defineProperty(scroller, "scrollTop", {
        configurable: true,
        get: () => currentScrollTop,
        set: (value: number) => {
          currentScrollTop = value;
        },
      });

      // Scroll deeply into the list.
      currentScrollTop = 24 * 100;
      scroller.dispatchEvent(new Event("scroll"));
      await flushFrame();
      expect(scroller.querySelector<HTMLElement>(".vl-row")!.textContent).toContain(
        "item-100",
      );

      // Simulate display: none → display: block: browser resets scrollTop to 0
      // without firing a scroll event, and ResizeObserver fires on show.
      currentClientHeight = 0;
      currentScrollTop = 0;
      capturedResizeCb!([], {} as ResizeObserver);
      await tick();

      currentClientHeight = 240;
      capturedResizeCb!([], {} as ResizeObserver);
      await tick();

      const first = scroller.querySelector<HTMLElement>(".vl-row");
      expect(first).not.toBeNull();
      expect(first!.style.top).toBe("0px");
      expect(first!.textContent).toContain("item-0");
    } finally {
      vi.unstubAllGlobals();
    }
  });
});
