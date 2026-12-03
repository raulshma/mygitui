import { cleanup, fireEvent, render } from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, describe, expect, it, vi } from "vitest";
import OverlayScrollbar from "./OverlayScrollbar.svelte";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

function makeViewport(metrics: {
  clientHeight: number;
  scrollHeight: number;
  scrollTop?: number;
}) {
  const el = document.createElement("div");
  let scrollTop = metrics.scrollTop ?? 0;
  Object.defineProperty(el, "clientHeight", {
    configurable: true,
    get: () => metrics.clientHeight,
  });
  Object.defineProperty(el, "scrollHeight", {
    configurable: true,
    get: () => metrics.scrollHeight,
  });
  Object.defineProperty(el, "scrollTop", {
    configurable: true,
    get: () => scrollTop,
    set: (value: number) => {
      scrollTop = value;
    },
  });
  document.body.appendChild(el);
  return {
    el,
    setScrollHeight(next: number) {
      metrics.scrollHeight = next;
    },
    getScrollTop() {
      return scrollTop;
    },
  };
}

describe("OverlayScrollbar", () => {
  it("stays unrendered when the viewport does not overflow", async () => {
    const vp = makeViewport({ clientHeight: 200, scrollHeight: 180 });
    const { container } = render(OverlayScrollbar, { viewport: vp.el });
    await tick();

    expect(container.querySelector(".overlay-scrollbar")).toBeNull();
    vp.el.remove();
  });

  it("renders a proportional thumb, reveals on hover/scroll, and fades after idle", async () => {
    vi.useFakeTimers();
    const vp = makeViewport({ clientHeight: 200, scrollHeight: 800, scrollTop: 0 });
    const { container } = render(OverlayScrollbar, { viewport: vp.el });
    await tick();

    const track = container.querySelector<HTMLElement>(".overlay-scrollbar")!;
    const thumb = container.querySelector<HTMLElement>(".overlay-scrollbar-thumb")!;
    expect(track).not.toBeNull();
    // Hidden while idle so it never clutters the list edge.
    expect(track.className).toContain("opacity-0");
    // Track height = 200 - 4 = 196; thumb = round((200/800) * 196) = 49px.
    expect(thumb.style.height).toBe("49px");

    await fireEvent.pointerEnter(vp.el);
    await tick();
    expect(track.className).toContain("opacity-100");

    await fireEvent.pointerLeave(vp.el);
    await tick();
    expect(track.className).toContain("opacity-0");

    // Scrolling reveals the thumb and updates its vertical offset, then hides after idle.
    vp.el.scrollTop = 300;
    await fireEvent.scroll(vp.el);
    await tick();
    expect(track.className).toContain("opacity-100");
    // scrollTop 300 / maxScroll 600 = 0.5; maxThumbTop = 196 - 49 = 147 -> 73.5px.
    expect(thumb.style.transform).toBe("translateY(73.5px)");

    vi.advanceTimersByTime(1000);
    await tick();
    expect(track.className).toContain("opacity-0");

    vp.el.remove();
  });

  it("updates viewport.scrollTop when dragging the thumb", async () => {
    const vp = makeViewport({ clientHeight: 200, scrollHeight: 800, scrollTop: 0 });
    const { container } = render(OverlayScrollbar, { viewport: vp.el });
    await tick();

    await fireEvent.pointerEnter(vp.el);
    await tick();

    const thumb = container.querySelector<HTMLElement>(".overlay-scrollbar-thumb")!;
    await fireEvent.pointerDown(thumb, { button: 0, clientY: 100, pointerId: 1 });
    await fireEvent.pointerMove(window, { clientY: 149, pointerId: 1 });
    await tick();

    // deltaY = 49, maxThumbTop = 147 (1/3 of track), maxScroll = 600 -> 200px.
    expect(vp.getScrollTop()).toBeCloseTo(200, 1);

    await fireEvent.pointerUp(window, { pointerId: 1 });
    vp.el.remove();
  });
});
