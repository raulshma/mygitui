/**
 * Line-granular selection model for the diff viewer (M12, lane C).
 *
 * The unit of selection is the NEW-side line number — exactly what the
 * backend's `{lines: …}` StageTarget consumes (inclusive ranges over the
 * new-side numbers; see src-tauri diffcore `mark_kept`):
 *
 *   - context lines are always kept by the backend, so selecting them is
 *     harmless (they only ever ride along inside a range);
 *   - '+' lines are staged iff their new-side number is selected;
 *   - '-' runs are staged iff any paired '+' run line is selected (pure
 *     deletion runs: the nearest new-side number around them).
 *
 * The UI mirrors those semantics so what the user sees highlighted is what
 * the backend will stage. All functions here are PURE (no runes, no DOM) —
 * DiffViewer.svelte owns the single active selection as `$state` outside
 * the per-row render path; rows only receive derived booleans.
 */

import type { DiffLine, LineRange } from "$lib/ipc/types";

/** The one active selection in a viewer (keyed by file + hunk). */
export interface LineSelection {
  /** Index into `FileDiff[]` of the owning file. */
  fileIndex: number;
  /** Hunk index within that file's diff (same index hunk staging uses). */
  hunkIndex: number;
  /** Sorted unique NEW-side line numbers currently selected. */
  lines: number[];
  /** New-side number shift-click extends from. */
  anchor: number;
}

/** Stable key for a selection target (file index + hunk index). */
export function selectionKey(fileIndex: number, hunkIndex: number): string {
  return `${fileIndex}:${hunkIndex}`;
}

/**
 * Starts a fresh one-line selection anchored at new-side number `anchor`.
 * Returns `null` for anything that cannot be a new-side number
 * (non-integer / < 1) — the caller treats that as "not selectable".
 */
export function beginSelection(
  fileIndex: number,
  hunkIndex: number,
  anchor: number,
): LineSelection | null {
  if (!Number.isInteger(anchor) || anchor < 1) return null;
  return { fileIndex, hunkIndex, lines: [anchor], anchor };
}

/** Every NEW-side number present in a hunk, ascending (context included). */
export function hunkNewSides(lines: readonly DiffLine[]): number[] {
  const out: number[] = [];
  for (const line of lines) {
    if (line.new_no !== null) out.push(line.new_no);
  }
  return out.sort((a, b) => a - b);
}

/**
 * Shift-click extension: selects the whole span between the anchor and
 * `target`, CLAMPED to the hunk (only numbers that exist as new-side
 * numbers of `hunkLines` are kept). Always returns a fresh object; the
 * anchor stays put so repeated shift-clicks re-extend from the origin.
 */
export function extendSelection(
  sel: LineSelection,
  target: number,
  hunkLines: readonly DiffLine[],
): LineSelection {
  const allowed = new Set(hunkNewSides(hunkLines));
  const lo = Math.min(sel.anchor, target);
  const hi = Math.max(sel.anchor, target);
  const lines: number[] = [];
  for (let n = lo; n <= hi; n++) {
    if (allowed.has(n)) lines.push(n);
  }
  // Degenerate span (target outside the hunk's numbers): keep the anchor.
  if (lines.length === 0) return { ...sel };
  return { ...sel, lines };
}

/** Clears a selection (identity helper; the viewer stores `null`). */
export function clearSelection(): null {
  return null;
}

/**
 * Merges sorted numbers into inclusive `LineRange`s: consecutive numbers
 * collapse into one range; gaps start new ones.
 */
export function mergeRanges(sorted: readonly number[]): LineRange[] {
  const ranges: LineRange[] = [];
  for (const n of [...sorted].sort((a, b) => a - b)) {
    const last = ranges.at(-1);
    if (last && n === last.end + 1) last.end = n;
    else ranges.push({ start: n, end: n });
  }
  return ranges;
}

/** The `{lines: …}` StageTarget ranges for a selection. */
export function selectionRanges(sel: LineSelection): LineRange[] {
  return mergeRanges(sel.lines);
}

/** Membership set for O(1) per-row checks. */
export function selectedSet(sel: LineSelection | null): Set<number> {
  return new Set(sel?.lines ?? []);
}

/**
 * The new-side number a gutter click on `hunkLines[index]` selects:
 * the line's own new-side number, or — for old-side-only ('-') lines —
 * the nearest one FORWARD, else BACKWARD (mirroring the backend's
 * pure-deletion-run anchoring). `null` when the hunk has no new-side
 * number to anchor to at all.
 */
export function selectableAnchor(
  hunkLines: readonly DiffLine[],
  index: number,
): number | null {
  const line = hunkLines[index];
  if (!line) return null;
  if (line.new_no !== null) return line.new_no;
  for (let i = index + 1; i < hunkLines.length; i++) {
    const no = hunkLines[i].new_no;
    if (no !== null) return no;
  }
  for (let i = index - 1; i >= 0; i--) {
    const no = hunkLines[i].new_no;
    if (no !== null) return no;
  }
  return null;
}

/**
 * Whether the row at `index` renders as selected — exactly the lines the
 * backend will keep for the selected ranges (`mark_kept` semantics):
 * '+' / context by their own new-side number; '-' via its run's paired
 * '+' lines, else the nearest new-side number (forward first, then back).
 */
export function isLineSelected(
  hunkLines: readonly DiffLine[],
  index: number,
  selected: ReadonlySet<number>,
): boolean {
  const line = hunkLines[index];
  if (!line) return false;
  if (line.origin !== "-") {
    return line.new_no !== null && selected.has(line.new_no);
  }
  // Locate the '-' run containing `index`.
  const n = hunkLines.length;
  let start = index;
  while (start > 0 && hunkLines[start - 1].origin === "-") start--;
  let end = index;
  while (end < n && hunkLines[end].origin === "-") end++;
  // A '+' run right after: kept iff ANY of its lines is selected.
  if (end < n && hunkLines[end].origin === "+") {
    for (let i = end; i < n && hunkLines[i].origin === "+"; i++) {
      const no = hunkLines[i].new_no;
      if (no !== null && selected.has(no)) return true;
    }
    return false;
  }
  // Pure deletion run: nearest new-side number, forward first.
  for (let i = end; i < n; i++) {
    const no = hunkLines[i].new_no;
    if (no !== null) return selected.has(no);
  }
  for (let i = start - 1; i >= 0; i--) {
    const no = hunkLines[i].new_no;
    if (no !== null) return selected.has(no);
  }
  return false;
}

/**
 * Precomputes the set of selected `lineIndex`es for a hunk in one O(n) pass so
 * per-row rendering can check membership in O(1) instead of rescanning runs.
 */
export function selectedLineIndices(
  hunkLines: readonly DiffLine[],
  selected: ReadonlySet<number>,
): Set<number> {
  const out = new Set<number>();
  if (selected.size === 0) return out;
  const n = hunkLines.length;
  for (let i = 0; i < n; i++) {
    const line = hunkLines[i];
    if (line.origin !== "-") {
      if (line.new_no !== null && selected.has(line.new_no)) out.add(i);
      continue;
    }
    const start = i;
    let end = i + 1;
    while (end < n && hunkLines[end].origin === "-") end++;
    let keep = false;
    if (end < n && hunkLines[end].origin === "+") {
      for (let j = end; j < n && hunkLines[j].origin === "+"; j++) {
        const no = hunkLines[j].new_no;
        if (no !== null && selected.has(no)) {
          keep = true;
          break;
        }
      }
    } else {
      let anchor: number | null = null;
      for (let j = end; j < n; j++) {
        if (hunkLines[j].new_no !== null) {
          anchor = hunkLines[j].new_no;
          break;
        }
      }
      if (anchor === null) {
        for (let j = start - 1; j >= 0; j--) {
          if (hunkLines[j].new_no !== null) {
            anchor = hunkLines[j].new_no;
            break;
          }
        }
      }
      keep = anchor !== null && selected.has(anchor);
    }
    if (keep) {
      for (let j = start; j < end; j++) out.add(j);
    }
    i = end - 1;
  }
  return out;
}

/**
 * Keyboard navigation over the flattened row model (task 1.10).
 *
 * The viewer keeps ONE "active line" row (roving tabindex: only its gutter
 * is a Tab stop). Arrow/j/k steps move it along the line-bearing rows of
 * `rowModel.DiffRow[]`, freely crossing hunk and file boundaries; headers
 * and placeholder rows are skipped. The helpers here are structural over a
 * minimal row shape so this module needs no rowModel import (and no cycle):
 * every `DiffRow` variant is assignable to `NavRow`.
 */
export interface NavRow {
  kind: string;
  fileIndex?: number;
  hunkIndex?: number;
  lineIndex?: number;
  /** Pair rows: positional index of the left ('-') half (null = padded). */
  leftIndex?: number | null;
  /** Pair rows: positional index of the right ('+') half (null = padded). */
  rightIndex?: number | null;
}

/** The selection owner (file + hunk + positional line) a nav row maps to. */
export interface LineOwner {
  fileIndex: number;
  hunkIndex: number;
  /** Positional index in the hunk's lines — pair rows prefer the '+' half. */
  lineIndex: number;
}

/** Whether a row can be the active (keyboard-focusable) line. */
export function isLineNavRow(row: NavRow): boolean {
  return (
    row.kind === "line" ||
    row.kind === "single" ||
    row.kind === "context" ||
    row.kind === "pair"
  );
}

/**
 * The owner a nav row acts on: its file/hunk plus the positional line a
 * gutter click would select. Pair rows prefer the RIGHT ('+', new-side)
 * half — the side line selection is keyed by — falling back to the left
 * half for pure-deletion padding. Null for non-line rows and for a pair
 * row padded on both sides (which the model never emits).
 */
export function lineOwnerAtRow(
  rows: readonly NavRow[],
  rowIndex: number,
): LineOwner | null {
  const row = rows[rowIndex];
  if (!row || !isLineNavRow(row)) return null;
  if (row.fileIndex === undefined || row.hunkIndex === undefined) return null;
  if (row.kind === "pair") {
    const lineIndex = row.rightIndex ?? row.leftIndex ?? null;
    if (lineIndex === null) return null;
    return { fileIndex: row.fileIndex, hunkIndex: row.hunkIndex, lineIndex };
  }
  if (row.lineIndex === undefined) return null;
  return { fileIndex: row.fileIndex, hunkIndex: row.hunkIndex, lineIndex: row.lineIndex };
}

/** First line-bearing row index, or null when the model has no lines. */
export function firstLineRowIndex(rows: readonly NavRow[]): number | null {
  for (let i = 0; i < rows.length; i++) {
    if (isLineNavRow(rows[i])) return i;
  }
  return null;
}

/** Last line-bearing row index, or null when the model has no lines. */
export function lastLineRowIndex(rows: readonly NavRow[]): number | null {
  for (let i = rows.length - 1; i >= 0; i--) {
    if (isLineNavRow(rows[i])) return i;
  }
  return null;
}

/**
 * Steps the active line one line-row in `delta` direction from
 * `currentRowIndex` (null starts at the first/last line row). Clamps at
 * both ends — returns null when there is no line row to move to, leaving
 * the caller to keep the current active row.
 */
export function stepLineRow(
  rows: readonly NavRow[],
  currentRowIndex: number | null,
  delta: 1 | -1,
): number | null {
  if (currentRowIndex === null) {
    return delta > 0 ? firstLineRowIndex(rows) : lastLineRowIndex(rows);
  }
  for (let i = currentRowIndex + delta; i >= 0 && i < rows.length; i += delta) {
    if (isLineNavRow(rows[i])) return i;
  }
  return null;
}

/**
 * The effective active row for a (possibly stale) stored one: the stored
 * index while it still addresses a line row in this model (mode/collapse/
 * re-stream changes shift indices), else the first line row, else null.
 */
export function resolveActiveLineRow(
  rows: readonly NavRow[],
  activeRow: number | null,
): number | null {
  if (
    activeRow !== null &&
    activeRow >= 0 &&
    activeRow < rows.length &&
    isLineNavRow(rows[activeRow])
  ) {
    return activeRow;
  }
  return firstLineRowIndex(rows);
}

/**
 * Row index of the line at (fileIndex, hunkIndex, lineIndex) — used to make
 * a clicked gutter the active line. Pair rows match on EITHER half's
 * positional index. Null when the row is not in the model (collapsed file,
 * whitespace-hidden line, unknown owner).
 */
export function rowIndexForLine(
  rows: readonly NavRow[],
  fileIndex: number,
  hunkIndex: number,
  lineIndex: number,
): number | null {
  for (let i = 0; i < rows.length; i++) {
    const owner = lineOwnerAtRow(rows, i);
    if (!owner) continue;
    if (owner.fileIndex !== fileIndex || owner.hunkIndex !== hunkIndex) continue;
    const row = rows[i];
    if (row.kind === "pair") {
      if (row.leftIndex === lineIndex || row.rightIndex === lineIndex) return i;
    } else if (owner.lineIndex === lineIndex) {
      return i;
    }
  }
  return null;
}

/**
 * The selected rows' text, in hunk order, origin-marked like
 * `formatHunkText` renders them ('+', '-', ' ' for context) — the payload
 * the selection-scoped explain feature grounds its answer in (item 57).
 * Mirrors `isLineSelected` exactly: what the user sees highlighted is
 * what the prompt carries.
 */
export function selectedLineTexts(
  hunkLines: readonly DiffLine[],
  selected: ReadonlySet<number>,
): string[] {
  const out: string[] = [];
  for (let i = 0; i < hunkLines.length; i++) {
    if (!isLineSelected(hunkLines, i, selected)) continue;
    const line = hunkLines[i];
    out.push(`${line.origin === "=" ? " " : line.origin}${line.text}`);
  }
  return out;
}
