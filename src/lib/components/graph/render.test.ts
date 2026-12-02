/**
 * Unit tests for the canvas painter (render.ts) using a recording 2D-context
 * mock — jsdom has no real canvas backend.
 */

import { describe, expect, it } from "vitest";
import type { GraphEdge, GraphRow } from "$lib/ipc/types";
import { drawGraph, type DrawParams } from "$lib/components/graph/render";

interface RecordedOp {
  op: string;
  args: unknown[];
}

function createMockContext(): { ctx: CanvasRenderingContext2D; ops: RecordedOp[] } {
  const ops: RecordedOp[] = [];
  const styles = new Map<string, unknown>();
  const ctx = new Proxy({} as Record<string, unknown>, {
    get(_target, prop) {
      if (typeof prop !== "string") return undefined;
      if (styles.has(prop)) return styles.get(prop);
      return (...args: unknown[]) => {
        ops.push({ op: prop, args });
      };
    },
    set(_target, prop, value) {
      if (typeof prop === "string") {
        styles.set(prop, value);
        ops.push({ op: `set ${prop}`, args: [value] });
      }
      return true;
    },
  }) as unknown as CanvasRenderingContext2D;
  return { ctx, ops };
}

function row(sha: string, lane: number, lane_count: number, edges: GraphEdge[]): GraphRow {
  return { sha, lane, edges, lane_count };
}

const PALETTE = ["#ff0000", "#00ff00", "#0000ff"];

function baseParams(overrides: Partial<DrawParams> = {}): DrawParams {
  return {
    rows: [],
    first: 0,
    last: 0,
    scrollTop: 0,
    width: 200,
    height: 100,
    rowHeight: 24,
    laneWidth: 14,
    padding: 10,
    palette: PALETTE,
    surface: "#ffffff",
    outline: "#333333",
    ...overrides,
  };
}

function opsNamed(ops: RecordedOp[], op: string): RecordedOp[] {
  return ops.filter((entry) => entry.op === op);
}

interface StyledOp {
  op: string;
  args: unknown[];
  fillStyle?: unknown;
  strokeStyle?: unknown;
  lineWidth?: unknown;
}

/** Annotates each drawing op with the active canvas style at the moment it ran. */
function styledOps(ops: RecordedOp[]): StyledOp[] {
  let fillStyle: unknown;
  let strokeStyle: unknown;
  let lineWidth: unknown;
  const out: StyledOp[] = [];
  for (const entry of ops) {
    if (entry.op === "set fillStyle") fillStyle = entry.args[0];
    else if (entry.op === "set strokeStyle") strokeStyle = entry.args[0];
    else if (entry.op === "set lineWidth") lineWidth = entry.args[0];
    else out.push({ ...entry, fillStyle, strokeStyle, lineWidth });
  }
  return out;
}

describe("drawGraph", () => {
  it("clears the viewport and draws nothing for an empty range", () => {
    const { ctx, ops } = createMockContext();
    drawGraph(ctx, baseParams({ rows: [row("a", 0, 1, [])], first: 0, last: 0 }));
    expect(ops).toEqual([{ op: "clearRect", args: [0, 0, 200, 100] }]);
  });

  it("draws one node per row in the window, lanes colored by lane % 3", () => {
    const rows = [
      row("a", 0, 3, []),
      row("b", 1, 3, []),
      row("c", 2, 3, []),
      row("d", 4, 5, []), // lane 4 → slot 1 → green
      row("e", 0, 3, []),
    ];
    const { ctx, ops } = createMockContext();
    drawGraph(ctx, baseParams({ rows, first: 0, last: rows.length }));

    const arcs = styledOps(ops).filter((entry) => entry.op === "arc");
    expect(arcs).toHaveLength(5);
    // Sort by row y so assertions verify each row's node regardless of batch order.
    const byRow = [...arcs].sort((a, b) => (a.args[1] as number) - (b.args[1] as number));
    // Node 0: lane 0 at x=10, y center 12, radius 4.
    expect(byRow[0]?.args).toEqual([10, 12, 4, 0, Math.PI * 2]);
    // Node 1: lane 1 at x=24.
    expect(byRow[1]?.args?.[0]).toBe(24);
    // Node 3: lane 4 → palette slot 1.
    expect(byRow.map((entry) => entry.fillStyle)).toEqual([
      "#ff0000",
      "#00ff00",
      "#0000ff",
      "#00ff00",
      "#ff0000",
    ]);
    // Dots are batched by fillStyle: 3 distinct colors → 3 fill calls.
    expect(opsNamed(ops, "fill")).toHaveLength(3);
  });

  it("draws only rows inside [first, last)", () => {
    const rows = [
      row("a", 0, 1, []),
      row("b", 0, 1, []),
      row("c", 0, 1, []),
      row("d", 0, 1, []),
      row("e", 0, 1, []),
    ];
    const { ctx, ops } = createMockContext();
    drawGraph(ctx, baseParams({ rows, first: 1, last: 3, scrollTop: 24 }));

    expect(opsNamed(ops, "arc")).toHaveLength(2);
    // Translation by -scrollTop so absolute row y lands in the viewport.
    expect(opsNamed(ops, "translate")[0]?.args).toEqual([0, -24]);
    // Nodes drawn at absolute centers of rows 1 and 2.
    const arcYs = opsNamed(ops, "arc").map((entry) => entry.args[1]);
    expect(arcYs).toEqual([row1Center(), row2Center()]);
  });

  it("renders straight edges for same-lane connections and colors them by the from lane", () => {
    const rows = [
      row("a", 0, 1, [{ from: 0, to: 0 }]),
      row("b", 0, 1, [{ from: 0, to: 0 }]),
      row("c", 2, 3, [{ from: 2, to: 2 }]),
    ];
    const { ctx, ops } = createMockContext();
    drawGraph(ctx, baseParams({ rows, first: 0, last: rows.length }));

    // Rows 0 and 1 share lane 0 + color + width, so their contiguous verticals
    // merge into one line (y 12 → 60); row 2 on lane 2 is a second line (60 → 84).
    const lineTos = styledOps(ops).filter((entry) => entry.op === "lineTo");
    expect(lineTos).toHaveLength(2);
    expect(opsNamed(ops, "bezierCurveTo")).toHaveLength(0);
    expect(lineTos[0]?.args).toEqual([9.75, 60]);
    expect(lineTos[0]?.strokeStyle).toBe("#ff0000");
    expect(lineTos[0]?.lineWidth).toBe(1.5);
    expect(lineTos[1]?.args).toEqual([37.75, 84]);
    expect(lineTos[1]?.strokeStyle).toBe("#0000ff");
    expect(lineTos[1]?.lineWidth).toBe(1.5);
    expect(opsNamed(ops, "stroke")).toHaveLength(2);
  });

  it("renders lane changes as bezier curves with horizontal-midpoint controls", () => {
    const rows = [row("a", 0, 2, [{ from: 0, to: 1 }])];
    const { ctx, ops } = createMockContext();
    drawGraph(ctx, baseParams({ rows, first: 0, last: 1 }));

    const beziers = opsNamed(ops, "bezierCurveTo");
    expect(beziers).toHaveLength(1);
    // y1 = 12, y2 = 36 → midY = 24. x positions crisped for a 1.5px stroke:
    // lane 0 (x=10) → 9.75, lane 1 (x=24) → 23.75.
    expect(beziers[0]?.args).toEqual([9.75, 24, 23.75, 24, 23.75, 36]);
    // Edge color follows the `from` lane.
    expect(opsNamed(ops, "set strokeStyle")[0]?.args[0]).toBe("#ff0000");
  });

  it("draws a full-width HEAD band and node ring", () => {
    const rows = [row("a", 0, 1, []), row("head", 1, 2, []), row("c", 0, 1, [])];
    const { ctx, ops } = createMockContext();
    drawGraph(ctx, baseParams({ rows, first: 0, last: 3, headRow: 1 }));

    const rects = opsNamed(ops, "fillRect");
    // Full-width band over the HEAD row (row 1 → y 24..48).
    expect(rects).toContainEqual({ op: "fillRect", args: [0, 24, 200, 24] });
    const ring = opsNamed(ops, "arc").at(-1);
    expect(ring?.args?.slice(0, 3)).toEqual([24, 36, 6.5]); // head lane 1, radius 4 + 2.5
  });

  it("skips bands for rows outside the drawn window", () => {
    const rows = [row("a", 0, 1, []), row("b", 0, 1, [])];
    const { ctx, ops } = createMockContext();
    drawGraph(ctx, baseParams({ rows, first: 0, last: 1, headRow: 1, hoverRow: 1 }));
    expect(opsNamed(ops, "fillRect")).toHaveLength(0);
  });

  it("draws a rounded focus ring only when requested and in-window", () => {
    const rows = [row("a", 0, 1, []), row("b", 0, 1, [])];
    const withRing = createMockContext();
    drawGraph(withRing.ctx, baseParams({ rows, first: 0, last: 2, focusRow: 0, focusRing: true }));
    expect(opsNamed(withRing.ops, "roundRect")).toEqual([
      { op: "roundRect", args: [1, 1, 198, 22, 6] },
    ]);

    const unfocused = createMockContext();
    drawGraph(unfocused.ctx, baseParams({ rows, first: 0, last: 2, focusRow: 0, focusRing: false }));
    expect(opsNamed(unfocused.ops, "roundRect")).toHaveLength(0);

    const offWindow = createMockContext();
    drawGraph(offWindow.ctx, baseParams({ rows, first: 0, last: 1, focusRow: 1, focusRing: true }));
    expect(opsNamed(offWindow.ops, "roundRect")).toHaveLength(0);
  });

  it("falls back to rect when roundRect is unavailable", () => {
    const rows = [row("a", 0, 1, [])];
    const { ctx, ops } = createMockContext();
    (ctx as { roundRect?: unknown }).roundRect = undefined;
    drawGraph(ctx, baseParams({ rows, first: 0, last: 1, focusRow: 0, focusRing: true }));
    expect(opsNamed(ops, "rect")).toEqual([{ op: "rect", args: [1, 1, 198, 22] }]);
    expect(opsNamed(ops, "roundRect")).toHaveLength(0);
  });

  // -- M7 (stats lane): branch color overrides + bookmark markers ------------

  it("recolors a row's node and outgoing edges via colorOverrides", () => {
    const rows = [
      row("a", 0, 3, [{ from: 0, to: 1 }]),
      row("b", 1, 3, []),
      row("c", 2, 3, []),
    ];
    const { ctx, ops } = createMockContext();
    drawGraph(
      ctx,
      baseParams({
        rows,
        first: 0,
        last: rows.length,
        colorOverrides: new Map([[0, "#123456"]]),
      }),
    );

    const strokes = opsNamed(ops, "set strokeStyle").map((entry) => entry.args[0]);
    // Row 0's edge uses the override; the other rows keep their palette.
    expect(strokes).toContain("#123456");
    const fills = opsNamed(ops, "set fillStyle").map((entry) => entry.args[0]);
    expect(fills).toEqual(["#123456", "#00ff00", "#0000ff"]);
    // No bookmark markers without the bookmarks param.
    expect(opsNamed(ops, "setLineDash")).toHaveLength(0);
  });

  it("draws a dashed bookmark ring for bookmarked shas", () => {
    const rows = [row("a", 0, 1, []), row("b", 0, 1, [])];
    const { ctx, ops } = createMockContext();
    drawGraph(
      ctx,
      baseParams({ rows, first: 0, last: rows.length, bookmarks: new Set(["b"]) }),
    );

    const dashes = opsNamed(ops, "setLineDash").map((entry) => entry.args[0]);
    expect(dashes).toEqual([[2, 2], []]); // dash pattern on, then reset
    // The marker ring: radius nodeRadius + 3, centered on row b (index 1).
    const rings = opsNamed(ops, "arc").filter((entry) => entry.args[2] === 7);
    expect(rings).toHaveLength(1);
    expect(rings[0]?.args?.slice(0, 2)).toEqual([10, 1.5 * 24]);
  });
});

function row1Center(): number {
  return 1.5 * 24;
}
function row2Center(): number {
  return 2.5 * 24;
}

describe("drawGraph lane hover emphasis", () => {
  const rows = [
    row("a", 0, 2, [{ from: 0, to: 0 }]),
    row("b", 1, 2, [{ from: 1, to: 1 }, { from: 0, to: 1 }]),
    row("c", 1, 2, [{ from: 1, to: 1 }]),
  ];

  function lineWidths(ops: RecordedOp[]): number[] {
    return opsNamed(ops, "set lineWidth").map((entry) => entry.args[0] as number);
  }

  it("keeps the base width for every edge without a hover lane", () => {
    const { ctx, ops } = createMockContext();
    drawGraph(ctx, baseParams({ rows, first: 0, last: rows.length }));
    // Batched by color (2 palette slots used), every stroke at the base width.
    expect(lineWidths(ops)).toEqual([1.5, 1.5]);
    const edges = styledOps(ops).filter(
      (entry) => entry.op === "lineTo" || entry.op === "bezierCurveTo",
    );
    expect(edges.every((entry) => entry.lineWidth === 1.5)).toBe(true);
  });

  it("draws the hovered lane's edges thicker across the visible page", () => {
    const { ctx, ops } = createMockContext();
    drawGraph(ctx, baseParams({ rows, first: 0, last: rows.length, hoverLane: 1 }));
    // Row a's lane-0 edge stays 1.5; lane-1 vertical across rows b+c merges
    // into one emphasized segment (2.5) and row b's lane 0→1 curve is also
    // emphasized via its `to` (2.5). Emphasized batches flush after normal
    // batches so the hovered lane sits on top.
    const widths = lineWidths(ops);
    expect(widths).toEqual([1.5, 2.5, 2.5]);
    const strokes = styledOps(ops).filter((entry) => entry.op === "stroke");
    expect(strokes.map((s) => s.lineWidth)).toEqual([1.5, 2.5, 2.5]);
    const beziers = styledOps(ops).filter((entry) => entry.op === "bezierCurveTo");
    expect(beziers).toHaveLength(1);
    expect(beziers[0]?.lineWidth).toBe(2.5);
  });

  it("paints a translucent halo behind the hovered lane's dots", () => {
    const { ctx, ops } = createMockContext();
    drawGraph(ctx, baseParams({ rows, first: 0, last: rows.length, hoverLane: 1 }));
    const arcs = opsNamed(ops, "arc");
    // rows b + c carry lane-1 dots: halo arc (r = 4 + 3.5) + dot arc each.
    const radii = arcs.map((entry) => entry.args[2]);
    expect(radii.filter((r) => r === 7.5)).toHaveLength(2);
    // All halos flush before commit dots so halos stay behind nodes.
    const lastHalo = radii.lastIndexOf(7.5);
    const firstDot = radii.indexOf(4);
    expect(lastHalo).toBeLessThan(firstDot);
  });

  it("no emphasis without a hover lane", () => {
    const { ctx, ops } = createMockContext();
    drawGraph(ctx, baseParams({ rows, first: 0, last: rows.length }));
    const arcs = opsNamed(ops, "arc").map((entry) => entry.args[2]);
    expect(new Set(arcs)).toEqual(new Set([4])); // plain node dots only
  });
});

describe("drawGraph batching and vertical merging", () => {
  it("merges contiguous vertical segments and breaks on gaps or color overrides", () => {
    const rows = [
      row("r0", 0, 1, [{ from: 0, to: 0 }]),
      row("r1", 0, 1, [{ from: 0, to: 0 }]),
      row("r2", 0, 1, [{ from: 0, to: 0 }]), // color override breaks merge
      row("r3", 0, 1, []), // gap breaks merge
      row("r4", 0, 1, [{ from: 0, to: 0 }]),
    ];
    const { ctx, ops } = createMockContext();
    drawGraph(
      ctx,
      baseParams({
        rows,
        first: 0,
        last: rows.length,
        colorOverrides: new Map([[2, "#123456"]]),
      }),
    );

    const lineOps = styledOps(ops).filter((entry) => entry.op === "lineTo");
    // 3 vertical lines: r0+r1 merged (#ff0000), r4 after gap (#ff0000), r2 override (#123456).
    expect(lineOps).toHaveLength(3);
    expect(lineOps.map((l) => [l.strokeStyle, l.args[1]])).toEqual([
      ["#ff0000", rowCenter(2)],
      ["#ff0000", rowCenter(5)],
      ["#123456", rowCenter(3)],
    ]);
    // Preserves round lineCap and batches to 2 stroke calls (2 colors).
    expect(opsNamed(ops, "set lineCap")[0]?.args[0]).toBe("round");
    expect(opsNamed(ops, "stroke")).toHaveLength(2);
  });

  it("caps stroke and fill calls to palette size across many rows and parallel lanes", () => {
    const rows = Array.from({ length: 40 }, (_, i) =>
      row(
        `sha-${i}`,
        i % 6,
        6,
        Array.from({ length: 6 }, (__, lane) => ({ from: lane, to: lane })),
      ),
    );
    const { ctx, ops } = createMockContext();
    drawGraph(
      ctx,
      baseParams({
        rows,
        first: 0,
        last: rows.length,
        palette: ["#111111", "#222222", "#333333", "#444444", "#555555", "#666666"],
      }),
    );

    // 40 rows × 6 parallel lanes = 240 edges → 6 merged lines, 6 stroke calls.
    expect(opsNamed(ops, "lineTo")).toHaveLength(6);
    expect(opsNamed(ops, "stroke")).toHaveLength(6);
    // 40 commit dots across 6 palette colors → 6 fill calls.
    expect(opsNamed(ops, "fill")).toHaveLength(6);
  });
});

function rowCenter(index: number): number {
  return index * 24 + 12;
}
