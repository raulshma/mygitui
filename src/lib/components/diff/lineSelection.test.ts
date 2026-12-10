/**
 * Unit tests for the line-granular selection model (diff/lineSelection.ts):
 * begin/extend clamped to the hunk, range merging, and the render-side
 * selection check that mirrors the backend's `mark_kept` semantics.
 */

import { describe, expect, it } from "vitest";
import type { DiffLine } from "$lib/ipc/types";
import {
  beginSelection,
  clearSelection,
  extendSelection,
  firstLineRowIndex,
  hunkNewSides,
  isLineSelected,
  lastLineRowIndex,
  lineOwnerAtRow,
  mergeRanges,
  resolveActiveLineRow,
  rowIndexForLine,
  selectableAnchor,
  selectedLineTexts,
  selectionKey,
  selectionRanges,
  selectedSet,
  stepLineRow,
} from "$lib/components/diff/lineSelection";
import { buildRowModel } from "$lib/components/diff/rowModel";
import type { FileDiff } from "$lib/ipc/types";

function line(
  origin: DiffLine["origin"],
  text: string,
  oldNo: number | null,
  newNo: number | null,
): DiffLine {
  return { old_no: oldNo, new_no: newNo, origin, text, highlights: [] };
}

/** ctx, -d1, -d2, +a1, +a2, ctx — the canonical paired hunk. */
function pairedHunk(): DiffLine[] {
  return [
    line(" ", "keep", 10, 10),
    line("-", "d1", 11, null),
    line("-", "d2", 12, null),
    line("+", "a1", null, 11),
    line("+", "a2", null, 12),
    line(" ", "tail", 13, 13),
  ];
}

describe("selectionKey", () => {
  it("keys by file and hunk", () => {
    expect(selectionKey(2, 3)).toBe("2:3");
  });
});

describe("beginSelection", () => {
  it("starts a one-line selection with the anchor set", () => {
    expect(beginSelection(0, 1, 7)).toEqual({
      fileIndex: 0,
      hunkIndex: 1,
      lines: [7],
      anchor: 7,
    });
  });

  it("rejects non-new-side anchors (0, negative, fractional)", () => {
    expect(beginSelection(0, 0, 0)).toBeNull();
    expect(beginSelection(0, 0, -3)).toBeNull();
    expect(beginSelection(0, 0, 2.5)).toBeNull();
  });
});

/** Hunk whose new sides are exactly 2..5 (plus old-side-only lines). */
function spanHunk(): DiffLine[] {
  return [
    line("+", "a", null, 2),
    line("-", "d", 1, null),
    line("+", "b", null, 3),
    line("+", "c", null, 4),
    line("+", "e", null, 5),
  ];
}

describe("extendSelection", () => {
  it("fills the inclusive span between anchor and target", () => {
    const sel = beginSelection(0, 0, 2)!;
    const ext = extendSelection(sel, 5, spanHunk());
    expect(ext.lines).toEqual([2, 3, 4, 5]);
    expect(ext.anchor).toBe(2);
  });

  it("extends backwards (target above the anchor)", () => {
    const sel = beginSelection(0, 0, 12)!;
    const ext = extendSelection(sel, 10, pairedHunk());
    expect(ext.lines).toEqual([10, 11, 12]);
  });

  it("clamps to the hunk: only existing new-side numbers survive", () => {
    // The hunk's new sides are 10,11,12,13 — a span of 10..20 clamps to those.
    const sel = beginSelection(0, 0, 10)!;
    const ext = extendSelection(sel, 20, pairedHunk());
    expect(ext.lines).toEqual([10, 11, 12, 13]);
  });

  it("clamps below the hunk start", () => {
    const sel = beginSelection(0, 0, 12)!;
    const ext = extendSelection(sel, 1, pairedHunk());
    expect(ext.lines).toEqual([10, 11, 12]);
  });

  it("keeps the anchor when the target lies beyond the hunk's numbers", () => {
    const sel = beginSelection(0, 0, 11)!;
    const ext = extendSelection(sel, 999, pairedHunk());
    expect(ext.lines).toEqual([11, 12, 13]);
  });

  it("does not mutate the input selection", () => {
    const sel = beginSelection(0, 0, 10)!;
    extendSelection(sel, 13, pairedHunk());
    expect(sel.lines).toEqual([10]);
  });
});

describe("hunkNewSides", () => {
  it("lists new-side numbers ascending, skipping old-side-only lines", () => {
    expect(hunkNewSides(pairedHunk())).toEqual([10, 11, 12, 13]);
  });
});

describe("mergeRanges / selectionRanges", () => {
  it("collapses consecutive numbers into one inclusive range", () => {
    expect(mergeRanges([1, 2, 3])).toEqual([{ start: 1, end: 3 }]);
  });

  it("splits at gaps and tolerates unsorted input", () => {
    expect(mergeRanges([5, 1, 2, 9])).toEqual([
      { start: 1, end: 2 },
      { start: 5, end: 5 },
      { start: 9, end: 9 },
    ]);
  });

  it("returns [] for an empty selection", () => {
    expect(mergeRanges([])).toEqual([]);
  });

  it("selectionRanges mirrors mergeRanges", () => {
    const sel = beginSelection(0, 0, 10)!;
    const ext = extendSelection(sel, 13, pairedHunk());
    expect(selectionRanges(ext)).toEqual([{ start: 10, end: 13 }]);
  });
});

describe("selectedSet", () => {
  it("is empty for null", () => {
    expect(selectedSet(null).size).toBe(0);
  });
  it("contains the selected numbers", () => {
    expect(selectedSet(beginSelection(0, 0, 3)!)).toEqual(new Set([3]));
  });
});

describe("clearSelection", () => {
  it("returns the cleared (null) state", () => {
    expect(clearSelection()).toBeNull();
  });
});

describe("selectableAnchor", () => {
  it("returns the line's own new-side number", () => {
    const hunk = pairedHunk();
    expect(selectableAnchor(hunk, 0)).toBe(10); // context
    expect(selectableAnchor(hunk, 3)).toBe(11); // '+'
  });

  it("anchors '-' lines to the nearest new-side number, forward first", () => {
    const hunk = pairedHunk();
    expect(selectableAnchor(hunk, 1)).toBe(11); // forward: paired '+'
    expect(selectableAnchor(hunk, 2)).toBe(11); // forward: paired '+'
  });

  it("falls back backward at the end of the hunk", () => {
    const hunk = [
      line(" ", "ctx", 1, 1),
      line("-", "d", 2, null),
    ];
    expect(selectableAnchor(hunk, 1)).toBe(1);
  });

  it("returns null when the hunk has no new-side numbers at all", () => {
    const hunk = [line("-", "d", 1, null)];
    expect(selectableAnchor(hunk, 0)).toBeNull();
  });

  it("returns null for out-of-range indexes", () => {
    expect(selectableAnchor(pairedHunk(), 99)).toBeNull();
  });
});

describe("isLineSelected (backend mark_kept semantics)", () => {
  it("'+' and context lines follow their own new-side number", () => {
    const hunk = pairedHunk();
    const sel = selectedSet(beginSelection(0, 0, 11)!);
    expect(isLineSelected(hunk, 3, sel)).toBe(true); // +a1 (new 11)
    expect(isLineSelected(hunk, 4, sel)).toBe(false); // +a2 (new 12)
    expect(isLineSelected(hunk, 0, sel)).toBe(false); // context 10
  });

  it("context inside a selected span highlights", () => {
    const sel = selectedSet(beginSelection(0, 0, 10)!);
    expect(isLineSelected(pairedHunk(), 0, sel)).toBe(true);
  });

  it("a '-' run highlights when any paired '+' line is selected", () => {
    const hunk = pairedHunk();
    const sel = selectedSet(beginSelection(0, 0, 12)!); // only +a2
    expect(isLineSelected(hunk, 1, sel)).toBe(true); // -d1
    expect(isLineSelected(hunk, 2, sel)).toBe(true); // -d2
  });

  it("a '-' run stays dim when no paired '+' line is selected", () => {
    const hunk = pairedHunk();
    const sel = selectedSet(beginSelection(0, 0, 10)!); // context only
    expect(isLineSelected(hunk, 1, sel)).toBe(false);
    expect(isLineSelected(hunk, 2, sel)).toBe(false);
  });

  it("a pure deletion run highlights via its nearest new-side number", () => {
    const hunk = [
      line(" ", "keep", 1, 1),
      line("-", "d1", 2, null),
      line("-", "d2", 3, null),
      line(" ", "tail", 4, 4),
    ];
    const sel = selectedSet(beginSelection(0, 0, 4)!); // nearest forward (tail)
    expect(isLineSelected(hunk, 1, sel)).toBe(true);
    expect(isLineSelected(hunk, 2, sel)).toBe(true);

    const selBack = selectedSet(beginSelection(0, 0, 1)!);
    // Forward wins: the run follows new-side 4 (tail), not selected 1.
    expect(isLineSelected(hunk, 1, selBack)).toBe(false);
  });

  it("returns false for unknown indexes or empty selections", () => {
    expect(isLineSelected(pairedHunk(), 99, selectedSet(null))).toBe(false);
  });
});

describe("selectedLineTexts (selection-scoped explain payload, item 57)", () => {
  it("returns the origin-marked text of exactly the lines isLineSelected paints", () => {
    const hunk = pairedHunk();
    // Selecting new-side 11 highlights the paired '-' run (backend
    // mark_kept semantics) plus the ONE '+' line whose number is selected.
    const texts = selectedLineTexts(hunk, selectedSet(beginSelection(0, 0, 11)));
    expect(texts).toEqual(["-d1", "-d2", "+a1"]);
    // Context rides along inside a span.
    const full = extendSelection(beginSelection(0, 0, 10)!, 13, hunk);
    const span = selectedLineTexts(hunk, selectedSet(full));
    expect(span).toEqual([
      " keep",
      "-d1",
      "-d2",
      "+a1",
      "+a2",
      " tail",
    ]);
  });

  it("renders '=' context lines with a space marker and returns [] when nothing is selected", () => {
    const hunk = [line("=", "ctx", 1, 1)];
    expect(selectedLineTexts(hunk, selectedSet(beginSelection(0, 0, 1)))).toEqual([" ctx"]);
    expect(selectedLineTexts(hunk, new Set())).toEqual([]);
  });
});

// ---------------------------------------------------------------------------
// Keyboard navigation over the row model (task 1.10): the active line steps
// line-bearing rows only, crossing hunk/file boundaries, clamped at ends.
// ---------------------------------------------------------------------------

function navFile(path: string, hunks: FileDiff["hunks"]): FileDiff {
  return { path, old_path: null, binary: false, is_image: false, additions: 0, deletions: 0, hunks };
}

/**
 * Unified rows:
 *   0 file-header A | 1 hunk-header | 2 ctx | 3 - | 4 + | 5 ctx
 *   6 hunk-header   | 7 + | 8 +     | 9 file-header B | 10 hunk-header | 11 ctx | 12 +
 */
function navModel() {
  const files: FileDiff[] = [
    navFile("a.txt", [
      {
        old_start: 1,
        new_start: 1,
        lines: [line(" ", "keep", 1, 1), line("-", "old", 2, null), line("+", "new", null, 2), line(" ", "tail", 3, 3)],
      },
      {
        old_start: 10,
        new_start: 10,
        lines: [line("+", "h2a", null, 10), line("+", "h2b", null, 11)],
      },
    ]),
    navFile("b.txt", [
      {
        old_start: 1,
        new_start: 1,
        lines: [line(" ", "bkeep", 1, 1), line("+", "bx", null, 2)],
      },
    ]),
  ];
  return buildRowModel(files, "unified", new Set()).rows;
}

describe("keyboard active-line navigation (task 1.10)", () => {
  it("steps across hunk and file boundaries, skipping headers", () => {
    const rows = navModel();
    expect(stepLineRow(rows, 5, 1)).toBe(7); // last line of hunk 0 -> first of hunk 1
    expect(stepLineRow(rows, 8, 1)).toBe(11); // last line of file A -> first of file B
    expect(stepLineRow(rows, 11, -1)).toBe(8);
    expect(stepLineRow(rows, 2, 1)).toBe(3);
  });

  it("clamps at both ends instead of wrapping", () => {
    const rows = navModel();
    expect(stepLineRow(rows, 12, 1)).toBeNull();
    expect(stepLineRow(rows, 2, -1)).toBeNull();
  });

  it("starts at the first/last line row from null", () => {
    const rows = navModel();
    expect(stepLineRow(rows, null, 1)).toBe(2);
    expect(stepLineRow(rows, null, -1)).toBe(12);
    expect(firstLineRowIndex(rows)).toBe(2);
    expect(lastLineRowIndex(rows)).toBe(12);
    expect(firstLineRowIndex([])).toBeNull();
    expect(stepLineRow([], null, 1)).toBeNull();
  });

  it("resolves a stale active row back to the first line row", () => {
    const rows = navModel();
    expect(resolveActiveLineRow(rows, 4)).toBe(4); // still a line row
    expect(resolveActiveLineRow(rows, 6)).toBe(2); // stale: hunk header index
    expect(resolveActiveLineRow(rows, 999)).toBe(2);
    expect(resolveActiveLineRow(rows, null)).toBe(2);
    expect(resolveActiveLineRow([], 3)).toBeNull();
  });

  it("maps rows to selection owners and lines back to rows", () => {
    const rows = navModel();
    expect(lineOwnerAtRow(rows, 7)).toEqual({ fileIndex: 0, hunkIndex: 1, lineIndex: 0 });
    expect(lineOwnerAtRow(rows, 12)).toEqual({ fileIndex: 1, hunkIndex: 0, lineIndex: 1 });
    expect(lineOwnerAtRow(rows, 1)).toBeNull(); // hunk header
    expect(lineOwnerAtRow(rows, 0)).toBeNull(); // file header
    expect(rowIndexForLine(rows, 0, 1, 1)).toBe(8);
    expect(rowIndexForLine(rows, 1, 0, 0)).toBe(11);
    expect(rowIndexForLine(rows, 9, 9, 9)).toBeNull();
  });

  it("pair rows prefer the '+' half and match either half's index", () => {
    const model = buildRowModel(
      [
        navFile("s.txt", [
          {
            old_start: 1,
            new_start: 1,
            lines: [
              line(" ", "keep", 1, 1),
              line("-", "d1", 2, null),
              line("-", "d2", 3, null),
              line("+", "a1", null, 2),
              line("+", "a2", null, 3),
              line(" ", "tail", 4, 4),
            ],
          },
        ]),
      ],
      "split",
      new Set(),
    );
    // rows: 0 header, 1 hunk-header, 2 context, 3 pair(d1|a1), 4 pair(d2|a2), 5 context
    expect(lineOwnerAtRow(model.rows, 3)).toEqual({ fileIndex: 0, hunkIndex: 0, lineIndex: 3 });
    expect(rowIndexForLine(model.rows, 0, 0, 1)).toBe(3); // left ('-') half of pair 1
    expect(rowIndexForLine(model.rows, 0, 0, 3)).toBe(3); // right ('+') half of pair 1
    expect(rowIndexForLine(model.rows, 0, 0, 2)).toBe(4); // left ('-') half of pair 2
    expect(stepLineRow(model.rows, 2, 1)).toBe(3);
  });

  it("a pure-deletion pair row (padded right) owns its left index", () => {
    const model = buildRowModel(
      [
        navFile("d.txt", [
          {
            old_start: 1,
            new_start: 1,
            lines: [line(" ", "keep", 1, 1), line("-", "gone", 2, null), line(" ", "tail", 3, 3)],
          },
        ]),
      ],
      "split",
      new Set(),
    );
    const pairIndex = model.rows.findIndex((r) => r.kind === "pair");
    expect(lineOwnerAtRow(model.rows, pairIndex)).toEqual({
      fileIndex: 0,
      hunkIndex: 0,
      lineIndex: 1,
    });
  });
});
