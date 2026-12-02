/**
 * Canvas painter for the commit graph — pure function of a DrawParams
 * snapshot, so it is unit-testable with a recording 2D context mock and the
 * component stays a thin shell.
 *
 * Coordinate system: CSS pixels (the caller applies the DPR transform), Y is
 * ABSOLUTE over the virtual list; the caller pre-translates by -scrollTop so
 * rows are drawn at `row * rowHeight` regardless of scroll offset.
 */

import type { GraphRow } from "$lib/ipc/types";
import { crisp, laneX, rowCenterY } from "./layout";
import { laneColor, withAlpha } from "./palette";

export interface DrawParams {
  /** Full flattened row list (backend pre-computed lanes + edges). */
  rows: readonly GraphRow[];
  /** Row window to draw, `[first, last)` — already includes overscan. */
  first: number;
  last: number;
  scrollTop: number;
  /** Viewport size in CSS px. */
  width: number;
  height: number;
  rowHeight: number;
  laneWidth: number;
  padding: number;
  /** Lane colors (see palette.ts). */
  palette: readonly string[];
  surface: string;
  outline: string;
  /** Highlight bands / rings; -1 or undefined disables. */
  hoverRow?: number;
  /**
   * Lane under the pointer (from the hover hit test): its segments and
   * commit dots are emphasized ACROSS the visible page (wider edges, a
   * translucent halo per dot) — the row band marks where you are, the lane
   * paint shows where that branch runs. `undefined`/`null` disables.
   */
  hoverLane?: number | null;
  headRow?: number;
  focusRow?: number;
  /** Draw the focus ring (canvas has keyboard focus). */
  focusRing?: boolean;
  nodeRadius?: number;
  edgeWidth?: number;
  /**
   * Row index → color override (M7 branch color rules): when present, the
   * row's node AND its outgoing edges use that color instead of the lane
   * palette. Missing rows keep the palette.
   */
  colorOverrides?: ReadonlyMap<number, string>;
  /**
   * M7 commit bookmarks: shas carrying a small dashed ring marker (same
   * geometry as the HEAD ring, dashed so the two are distinguishable).
   */
  bookmarks?: ReadonlySet<string>;
}

const TAU = Math.PI * 2;

interface EdgeBatch {
  /** Contiguous vertical segments packed as `[x, y1, y2, ...]`. */
  lines: number[];
  /** Lane-change curves packed as `[x1, y1, x2, y2, ...]`. */
  curves: number[];
  /** Active vertical run per lane X for O(1) contiguous segment merging. */
  active: Map<number, { idx: number; lastRow: number }>;
}

function getEdgeBatch(batches: Map<string, EdgeBatch>, strokeColor: string): EdgeBatch {
  let batch = batches.get(strokeColor);
  if (!batch) {
    batch = { lines: [], curves: [], active: new Map() };
    batches.set(strokeColor, batch);
  }
  return batch;
}

function flushEdgeBatches(
  ctx: CanvasRenderingContext2D,
  batches: Map<string, EdgeBatch>,
  lineWidth: number,
): void {
  for (const [strokeColor, batch] of batches) {
    ctx.strokeStyle = strokeColor;
    ctx.lineWidth = lineWidth;
    ctx.beginPath();
    const lines = batch.lines;
    for (let j = 0; j < lines.length; j += 3) {
      ctx.moveTo(lines[j]!, lines[j + 1]!);
      ctx.lineTo(lines[j]!, lines[j + 2]!);
    }
    const curves = batch.curves;
    for (let j = 0; j < curves.length; j += 4) {
      const cx1 = curves[j]!;
      const cy1 = curves[j + 1]!;
      const cx2 = curves[j + 2]!;
      const cy2 = curves[j + 3]!;
      const midY = (cy1 + cy2) / 2;
      ctx.moveTo(cx1, cy1);
      ctx.bezierCurveTo(cx1, midY, cx2, midY, cx2, cy2);
    }
    ctx.stroke();
  }
}

function pushCoord(batches: Map<string, number[]>, style: string, x: number, y: number): void {
  let coords = batches.get(style);
  if (!coords) {
    coords = [];
    batches.set(style, coords);
  }
  coords.push(x, y);
}

function flushCircleFills(
  ctx: CanvasRenderingContext2D,
  batches: Map<string, number[]>,
  radius: number,
): void {
  for (const [fillStyle, coords] of batches) {
    ctx.fillStyle = fillStyle;
    ctx.beginPath();
    for (let j = 0; j < coords.length; j += 2) {
      const cx = coords[j]!;
      const cy = coords[j + 1]!;
      ctx.moveTo(cx + radius, cy);
      ctx.arc(cx, cy, radius, 0, TAU);
    }
    ctx.fill();
  }
}

export function drawGraph(ctx: CanvasRenderingContext2D, p: DrawParams): void {
  ctx.clearRect(0, 0, p.width, p.height);
  const first = Math.max(0, Math.floor(p.first));
  const last = Math.min(p.last, p.rows.length);
  if (last <= first || p.width <= 0 || p.height <= 0) return;

  const nodeRadius = p.nodeRadius ?? 4;
  const edgeWidth = p.edgeWidth ?? 1.5;
  const color = (lane: number): string => laneColor(lane, p.palette);
  const hoverLane = p.hoverLane ?? null;

  ctx.save();
  ctx.translate(0, -p.scrollTop);
  ctx.lineJoin = "round";
  ctx.lineCap = "round";

  // 1) Row bands (hover + HEAD) under the topology.
  const band = (row: number, fill: string): void => {
    if (row >= first && row < last) {
      ctx.fillStyle = fill;
      ctx.fillRect(0, row * p.rowHeight, p.width, p.rowHeight);
    }
  };
  band(p.hoverRow ?? -1, withAlpha(color(0), 0.08));
  band(p.headRow ?? -1, withAlpha(color(0), 0.14));

  // 2) Edges. An edge on row i connects (from, i) to (to, i+1). Same-lane
  //    edges are straight verticals; contiguous verticals sharing
  //    (lane, color, lineWidth) merge into one line, and subpaths batch by
  //    (color, lineWidth) so each frame issues ~6 strokes instead of thousands.
  //    Emphasized (hovered-lane) batches flush second so they sit on top.
  const normalEdges = new Map<string, EdgeBatch>();
  const emphasizedEdges = new Map<string, EdgeBatch>();

  for (let i = first; i < last; i += 1) {
    const row = p.rows[i];
    if (!row || row.edges.length === 0) continue;
    const override = p.colorOverrides?.get(i);
    const y1 = rowCenterY(i, p.rowHeight);
    const y2 = rowCenterY(i + 1, p.rowHeight);
    for (const edge of row.edges) {
      const x1 = crisp(laneX(edge.from, p.laneWidth, p.padding), edgeWidth);
      const x2 = crisp(laneX(edge.to, p.laneWidth, p.padding), edgeWidth);
      // Lane hover: draw that lane's segments (in OR out of the hovered
      // row) a step thicker so its run stands out across the page — no
      // relayout, same lane color.
      const emphasized =
        hoverLane !== null && (edge.from === hoverLane || edge.to === hoverLane);
      const strokeColor = override ?? color(edge.from);
      const batch = getEdgeBatch(emphasized ? emphasizedEdges : normalEdges, strokeColor);
      if (x1 === x2) {
        const prev = batch.active.get(x1);
        if (prev && prev.lastRow === i - 1) {
          batch.lines[prev.idx + 2] = y2;
          prev.lastRow = i;
        } else if (!prev || prev.lastRow !== i) {
          const idx = batch.lines.length;
          batch.lines.push(x1, y1, y2);
          batch.active.set(x1, { idx, lastRow: i });
        }
      } else {
        batch.curves.push(x1, y1, x2, y2);
      }
    }
  }

  flushEdgeBatches(ctx, normalEdges, edgeWidth);
  if (emphasizedEdges.size > 0) {
    flushEdgeBatches(ctx, emphasizedEdges, edgeWidth + 1);
  }

  // 3) Commit nodes on top of the edges, batched by fillStyle. Halos flush
  //    before dots so they stay behind every node; bookmarked nodes (M7) get
  //    a small dashed ring marker on top.
  const haloBatches = hoverLane !== null ? new Map<string, number[]>() : null;
  const dotBatches = new Map<string, number[]>();
  const bookmarkBatches = p.bookmarks?.size ? new Map<string, number[]>() : null;

  for (let i = first; i < last; i += 1) {
    const row = p.rows[i];
    if (!row) continue;
    const override = p.colorOverrides?.get(i);
    const cx = laneX(row.lane, p.laneWidth, p.padding);
    const cy = rowCenterY(i, p.rowHeight);
    const dotFill = override ?? color(row.lane);
    if (haloBatches && row.lane === hoverLane) {
      pushCoord(haloBatches, withAlpha(dotFill, 0.25), cx, cy);
    }
    pushCoord(dotBatches, dotFill, cx, cy);
    if (bookmarkBatches && p.bookmarks?.has(row.sha)) {
      pushCoord(bookmarkBatches, override ?? p.outline, cx, cy);
    }
  }

  if (haloBatches && haloBatches.size > 0) {
    flushCircleFills(ctx, haloBatches, nodeRadius + 3.5);
  }
  flushCircleFills(ctx, dotBatches, nodeRadius);

  if (bookmarkBatches && bookmarkBatches.size > 0) {
    const bookmarkRadius = nodeRadius + 3;
    ctx.lineWidth = 1.5;
    ctx.setLineDash([2, 2]);
    for (const [strokeColor, coords] of bookmarkBatches) {
      ctx.strokeStyle = strokeColor;
      ctx.beginPath();
      for (let j = 0; j < coords.length; j += 2) {
        const cx = coords[j]!;
        const cy = coords[j + 1]!;
        ctx.moveTo(cx + bookmarkRadius, cy);
        ctx.arc(cx, cy, bookmarkRadius, 0, TAU);
      }
      ctx.stroke();
    }
    ctx.setLineDash([]);
  }

  // 4) HEAD node ring (the band was drawn in step 1).
  const headRow = p.headRow ?? -1;
  if (headRow >= first && headRow < last) {
    const row = p.rows[headRow];
    if (row) {
      ctx.beginPath();
      ctx.arc(
        laneX(row.lane, p.laneWidth, p.padding),
        rowCenterY(headRow, p.rowHeight),
        nodeRadius + 2.5,
        0,
        TAU,
      );
      ctx.strokeStyle = p.outline;
      ctx.lineWidth = 1.5;
      ctx.stroke();
    }
  }

  // 5) Keyboard focus ring on the focused row.
  const focusRow = p.focusRow ?? -1;
  if (p.focusRing !== false && focusRow >= first && focusRow < last) {
    ctx.strokeStyle = p.outline;
    ctx.lineWidth = 2;
    ctx.beginPath();
    const x = 1;
    const y = focusRow * p.rowHeight + 1;
    const w = Math.max(0, p.width - 2);
    const h = Math.max(0, p.rowHeight - 2);
    if (typeof ctx.roundRect === "function") {
      ctx.roundRect(x, y, w, h, 6);
    } else {
      ctx.rect(x, y, w, h);
    }
    ctx.stroke();
  }

  ctx.restore();
}
