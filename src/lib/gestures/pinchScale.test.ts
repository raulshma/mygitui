import { describe, expect, it, vi } from "vitest";
import { pinchScale } from "./pinchScale";

function setup(baseScale = 1) {
  const node = document.createElement("div");
  const onScale = vi.fn();
  const onCommit = vi.fn();
  const action = pinchScale(node, {
    getBaseScale: () => baseScale,
    onScale,
    onCommit,
  });
  const pe = (type: string, id: number, x: number, pointerType = "touch") =>
    node.dispatchEvent(
      new PointerEvent(type, {
        pointerId: id,
        clientX: x,
        clientY: 0,
        bubbles: true,
        pointerType,
      }),
    );
  return { node, onScale, onCommit, action, pe };
}

describe("pinchScale action", () => {
  it("reports live scale on move and commits the final ratio on release", () => {
    const { onScale, onCommit, pe } = setup(1);
    pe("pointerdown", 1, 0);
    pe("pointerdown", 2, 100);
    pe("pointermove", 2, 160);
    expect(onScale).toHaveBeenLastCalledWith(1.6);
    pe("pointerup", 2, 160);
    // Regression: the final scale must be captured before the pointer
    // leaves the map — after deletion distance() is 0 and every commit
    // clamped to the minimum (device-verified on POCO).
    expect(onCommit).toHaveBeenCalledWith(1.6);
    pe("pointerup", 1, 0);
    expect(onCommit).toHaveBeenCalledTimes(1);
  });

  it("commits the clamped inward ratio against the gesture base", () => {
    const { onCommit, pe } = setup(1.2);
    pe("pointerdown", 1, 0);
    pe("pointerdown", 2, 100);
    pe("pointermove", 2, 50);
    pe("pointerup", 2, 50);
    expect(onCommit).toHaveBeenCalledWith(0.7);
  });

  it("ignores mouse pointers and single-pointer taps", () => {
    const { onScale, onCommit, pe } = setup(1);
    pe("pointerdown", 1, 0, "mouse");
    pe("pointerdown", 2, 100, "mouse");
    pe("pointermove", 2, 200, "mouse");
    pe("pointerup", 2, 200, "mouse");
    pe("pointerup", 1, 0, "mouse");
    expect(onScale).not.toHaveBeenCalled();
    expect(onCommit).not.toHaveBeenCalled();

    pe("pointerdown", 3, 10);
    pe("pointerup", 3, 10);
    expect(onCommit).not.toHaveBeenCalled();
  });
});
