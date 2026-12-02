/**
 * Unit tests for the `floating` overlay action (`$lib/components/overlay/floating`).
 */

import { afterEach, describe, expect, it, vi } from "vitest";
import { floating } from "./floating";

function mockRect(rect: Partial<DOMRect>): DOMRect {
  return {
    x: rect.left ?? 0,
    y: rect.top ?? 0,
    left: rect.left ?? 0,
    top: rect.top ?? 0,
    right: rect.right ?? (rect.left ?? 0) + (rect.width ?? 0),
    bottom: rect.bottom ?? (rect.top ?? 0) + (rect.height ?? 0),
    width: rect.width ?? 0,
    height: rect.height ?? 0,
    toJSON: () => ({}),
  };
}

function setupElements() {
  const anchor = document.createElement("button");
  const node = document.createElement("div");
  document.body.appendChild(anchor);
  anchor.appendChild(node);

  const anchorRect = vi
    .spyOn(anchor, "getBoundingClientRect")
    .mockReturnValue(mockRect({ left: 100, top: 200, width: 80, height: 24 }));
  const nodeRect = vi
    .spyOn(node, "getBoundingClientRect")
    .mockReturnValue(mockRect({ left: 0, top: 0, width: 120, height: 60 }));

  return { anchor, node, anchorRect, nodeRect };
}

afterEach(() => {
  document.body.innerHTML = "";
  vi.restoreAllMocks();
});

describe("floating", () => {
  it("places synchronously on mount and moves the node to body", () => {
    const { anchor, node, anchorRect } = setupElements();
    const action = floating(node, { anchor, gap: 4, margin: 8 });
    try {
      expect(node.parentElement).toBe(document.body);
      expect(node.style.visibility).toBe("visible");
      expect(node.style.top).toBe("228px"); // 200 + 24 + 4
      expect(node.style.left).toBe("100px");
      expect(anchorRect).toHaveBeenCalledTimes(1);
    } finally {
      action.destroy();
    }
  });

  it("bails out of update() when options are shallow-equal without reflowing or scheduling rAF", () => {
    const rafSpy = vi.spyOn(window, "requestAnimationFrame").mockReturnValue(42);
    const { anchor, node, anchorRect, nodeRect } = setupElements();
    const action = floating(node, {
      anchor,
      above: false,
      alignEnd: true,
      gap: 6,
      margin: 10,
    });
    try {
      anchorRect.mockClear();
      nodeRect.mockClear();

      // Fresh object literal with identical fields (typical Svelte parent re-render).
      action.update({
        anchor,
        above: false,
        alignEnd: true,
        gap: 6,
        margin: 10,
      });

      expect(anchorRect).not.toHaveBeenCalled();
      expect(nodeRect).not.toHaveBeenCalled();
      expect(rafSpy).not.toHaveBeenCalled();
    } finally {
      action.destroy();
    }
  });

  it("schedules via rAF when an option actually changes and cancels on destroy", () => {
    let scheduled: FrameRequestCallback | null = null;
    const rafSpy = vi
      .spyOn(window, "requestAnimationFrame")
      .mockImplementation((cb) => {
        scheduled = cb;
        return 7;
      });
    const cancelSpy = vi.spyOn(window, "cancelAnimationFrame");

    const { anchor, node, anchorRect } = setupElements();
    const action = floating(node, { anchor, gap: 4 });
    anchorRect.mockClear();

    // Option change schedules rAF rather than synchronously measuring.
    action.update({ anchor, gap: 12 });
    expect(rafSpy).toHaveBeenCalledTimes(1);
    expect(anchorRect).not.toHaveBeenCalled();

    // Flush the frame: node repositions with the new gap.
    scheduled!(0);
    expect(anchorRect).toHaveBeenCalledTimes(1);
    expect(node.style.top).toBe("236px"); // 200 + 24 + 12

    // Pending update cancelled on destroy.
    action.update({ anchor, above: true, gap: 12 });
    expect(rafSpy).toHaveBeenCalledTimes(2);
    action.destroy();
    expect(cancelSpy).toHaveBeenCalledWith(7);
  });

  it("registers and removes the scroll listener with capture and passive options", () => {
    const addSpy = vi.spyOn(window, "addEventListener");
    const removeSpy = vi.spyOn(window, "removeEventListener");
    const { anchor, node } = setupElements();

    const action = floating(node, { anchor });
    const scrollAdd = addSpy.mock.calls.find(([type]) => type === "scroll");
    expect(scrollAdd?.[2]).toEqual({ capture: true, passive: true });

    action.destroy();
    const scrollRemove = removeSpy.mock.calls.find(([type]) => type === "scroll");
    expect(scrollRemove?.[1]).toBe(scrollAdd?.[1]);
    expect(scrollRemove?.[2]).toEqual({ capture: true, passive: true });
  });
});
