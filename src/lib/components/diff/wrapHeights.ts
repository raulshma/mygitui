/**
 * Wrap-mode row heights for the diff viewer (pure, unit tested).
 *
 * Wrapping breaks the fixed 20px row-height contract, so the virtualizer
 * needs a per-row height estimate BEFORE a row is ever rendered (visible-
 * window arithmetic). Text is monospace at a measured column advance, so
 * the estimate is analytic: visual columns (tabs to their stops) divided by
 * columns-per-line, rounded up, times the line height. Estimates can still
 * drift (wide glyphs, break opportunities) — DiffViewer corrects rendered
 * rows from measured DOM heights; this module only seeds the layout.
 */

import { ROW_HEIGHTS, rowHeight, type DiffRow } from "./rowModel";
import { GUTTER_PX, gutterFor } from "./metrics";
import { charWidth, visualColumns } from "./textWidth";

export type GutterGeometry = ReturnType<typeof gutterFor>;

// Back-compat re-export: the gutter constants live in diff/metrics.ts (alongside
// ROW_HEIGHTS and the cell widths DiffRow renders); GUTTER_PX is derived there
// from the same constants, so it can no longer drift from the DOM.
export { GUTTER_PX };

export interface WrapMetrics {
  /** Usable text width of one split half, px (≤ 0 = cannot wrap → 1 line). */
  splitTextWidth: number;
  /** Usable text width of a unified row, px. */
  unifiedTextWidth: number;
  /** Usable text width of a one-sided full-width row, px. */
  singleTextWidth: number;
  /** Advance of one monospace column, px. */
  charWidth: number;
}

/**
 * Metrics for the current viewport width (client, scrollbar-excluded).
 * `gutter` is the viewer's compact gutter geometry for the diff's
 * largest line number; defaults to the widest (legacy) geometry.
 */
export function wrapMetrics(
  viewportWidth: number,
  mode: "split" | "unified",
  gutter: GutterGeometry = GUTTER_PX,
): WrapMetrics {
  const halfWidth = mode === "split" ? Math.max(0, (viewportWidth - 1) / 2) : 0;
  return {
    splitTextWidth: halfWidth - gutter.splitSide,
    unifiedTextWidth: viewportWidth - gutter.unified,
    singleTextWidth: viewportWidth - gutter.splitSide,
    charWidth: charWidth(),
  };
}

/** Visual lines `text` occupies at `width` px (tab-aware, ≥ 1). */
export function wrappedLineCount(
  text: string,
  width: number,
  charWidthPx: number,
): number {
  if (width <= 0 || charWidthPx <= 0) return 1;
  const colsPerLine = Math.max(1, Math.floor(width / charWidthPx));
  return Math.max(1, Math.ceil(visualColumns(text) / colsPerLine));
}

/**
 * Estimated wrapped height of one row (a multiple of the line height).
 * `textScale` (pinch-to-text-size, Q30) scales both the line height
 * and the measured monospace advance, matching the rendered font.
 */
export function wrappedRowHeight(
  row: DiffRow,
  metrics: WrapMetrics,
  textScale = 1,
): number {
  const charW = metrics.charWidth * textScale;
  const lineH = ROW_HEIGHTS.line * textScale;
  switch (row.kind) {
    case "line":
      return wrappedLineCount(row.line.text, metrics.unifiedTextWidth, charW) * lineH;
    case "single":
      return wrappedLineCount(row.line.text, metrics.singleTextWidth, charW) * lineH;
    case "context":
      return wrappedLineCount(row.line.text, metrics.splitTextWidth, charW) * lineH;
    case "pair": {
      const left = row.left
        ? wrappedLineCount(row.left.text, metrics.splitTextWidth, charW)
        : 1;
      const right = row.right
        ? wrappedLineCount(row.right.text, metrics.splitTextWidth, charW)
        : 1;
      return Math.max(left, right) * lineH;
    }
    default:
      // Headers / binary / image stay fixed-height.
      return rowHeight(row);
  }
}

/** Per-row heights for `buildLayout` under wrap mode. */
export function wrappedHeights(
  rows: readonly DiffRow[],
  metrics: WrapMetrics,
  textScale = 1,
): number[] {
  const out = new Array<number>(rows.length);
  for (let i = 0; i < rows.length; i++)
    out[i] = wrappedRowHeight(rows[i], metrics, textScale);
  return out;
}
