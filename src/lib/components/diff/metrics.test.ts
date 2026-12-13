import { describe, expect, it } from "vitest";
import {
  GUTTER_PX,
  LINE_NUMBER_MAX_W,
  LINE_NUMBER_MIN_W,
  lineNumberWidth,
  gutterFor,
} from "./metrics";

describe("lineNumberWidth", () => {
  it("sizes to the digits actually shown", () => {
    expect(lineNumberWidth(0)).toBe(LINE_NUMBER_MIN_W);
    expect(lineNumberWidth(9)).toBe(LINE_NUMBER_MIN_W);
    expect(lineNumberWidth(99)).toBeGreaterThanOrEqual(lineNumberWidth(9));
    expect(lineNumberWidth(999)).toBe(3 * 7 + 8);
    expect(lineNumberWidth(9999)).toBe(4 * 7 + 8);
    expect(lineNumberWidth(99999)).toBe(5 * 7 + 8);
  });

  it("never exceeds the widest legacy cell", () => {
    expect(lineNumberWidth(9_999_999)).toBe(LINE_NUMBER_MAX_W);
    expect(lineNumberWidth(123_456_789)).toBe(LINE_NUMBER_MAX_W);
  });
});

describe("gutterFor", () => {
  it("typical 3-digit diff is far more compact than the legacy gutter", () => {
    const gutter = gutterFor(292);
    // Legacy unified was 140px (2×52 + 20 + 16); compact must be ≤ 90px.
    expect(gutter.unified).toBeLessThanOrEqual(90);
    expect(gutter.splitSide).toBeLessThan(gutter.unified);
    expect(gutter.lineNumberW).toBe(lineNumberWidth(292));
  });

  it("widest geometry matches GUTTER_PX", () => {
    const gutter = gutterFor(9_999_999);
    expect(gutter.lineNumberW).toBe(GUTTER_PX.lineNumberW);
    expect(gutter.splitSide).toBe(GUTTER_PX.splitSide);
    expect(gutter.unified).toBe(GUTTER_PX.unified);
  });
});
