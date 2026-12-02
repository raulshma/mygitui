import { describe, expect, it, vi } from "vitest";
import { rangesForSegments } from "./selectionDom";

function makeViewport(rows: number[]): HTMLElement {
  const viewport = document.createElement("div");
  for (const r of rows) {
    const rowEl = document.createElement("div");
    rowEl.setAttribute("data-row-index", String(r));
    const half = document.createElement("div");
    half.className = "half";
    const txt = document.createElement("span");
    txt.className = "txt";
    txt.textContent = "abcdef";
    half.appendChild(txt);
    rowEl.appendChild(half);
    viewport.appendChild(rowEl);
  }
  return viewport;
}

describe("rangesForSegments", () => {
  it("restricts DOM queries to segments inside mountedRange", () => {
    const viewport = makeViewport([10, 11, 12]);
    const qsSpy = vi.spyOn(viewport, "querySelector");

    const segments = [
      { row: 0, start: 0, end: 3 },
      { row: 9, start: 0, end: 3 },
      { row: 10, start: 1, end: 4 },
      { row: 11, start: 0, end: 6 },
      { row: 12, start: 2, end: 5 },
      { row: 50, start: 0, end: 3 },
    ];

    const ranges = rangesForSegments(viewport, segments, "left", {
      firstRow: 10,
      endRow: 12,
    });

    // Only rows 10 and 11 are in [10, 12); rows 0, 9, 12, 50 are skipped
    expect(ranges).toHaveLength(2);
    expect(qsSpy).toHaveBeenCalledTimes(2);
  });
});
