/**
 * hunkFingerprint vectors (task 0.3). The expected literals are pinned
 * byte-for-byte against the backend in `src-tauri/src/diffcore.rs`
 * (`fingerprint_tests`): the same strings must appear on both sides, or
 * the FE/backend agreement has drifted.
 */
import { describe, expect, it } from "vitest";
import type { DiffHunk, DiffLine } from "$lib/ipc/types";
import { hunkFingerprint } from "$lib/components/diff/hunkFingerprint";

function line(origin: DiffLine["origin"], text: string): DiffLine {
  return { old_no: null, new_no: null, origin, text, highlights: [] };
}

function hunk(
  old_start: number,
  new_start: number,
  lines: [DiffLine["origin"], string][],
): DiffHunk {
  return { old_start, new_start, lines: lines.map(([o, t]) => line(o, t)) };
}

describe("hunkFingerprint", () => {
  it("matches the backend's pinned vectors", () => {
    expect(
      hunkFingerprint(
        hunk(1, 1, [
          [" ", "keep"],
          ["-", "old"],
          ["+", "new"],
          ["+", "new2"],
          [" ", "tail"],
        ]),
      ),
    ).toBe("e601e3266c754f02");

    expect(
      hunkFingerprint(
        hunk(0, 1, [
          ["+", "first"],
          ["+", "second"],
        ]),
      ),
    ).toBe("1be522e86d5d2622");

    expect(hunkFingerprint(hunk(5, 7, []))).toBe("7a5817fee8ab30f5");
  });

  it("normalizes trailing CR/LF away (backend raw lines carry them)", () => {
    expect(hunkFingerprint(hunk(1, 1, [[" ", "keep"]]))).toBe(
      "7fd32183c36819f2",
    );
    expect(hunkFingerprint(hunk(1, 1, [[" ", "keep\r\n"]]))).toBe(
      "7fd32183c36819f2",
    );
    expect(hunkFingerprint(hunk(1, 1, [[" ", "keep\n"]]))).toBe(
      "7fd32183c36819f2",
    );
  });

  it("skips non-content lines (metadata origins)", () => {
    const withMeta = hunk(1, 1, [[" ", "keep"]]);
    withMeta.lines.push(line("=", "\\ No newline at end of file"));
    expect(hunkFingerprint(withMeta)).toBe(hunkFingerprint(hunk(1, 1, [[" ", "keep"]])));
  });

  it("starts, origins, texts and line count all matter", () => {
    const base = hunkFingerprint(hunk(1, 1, [[" ", "keep"]]));
    expect(hunkFingerprint(hunk(2, 1, [[" ", "keep"]]))).not.toBe(base);
    expect(hunkFingerprint(hunk(1, 2, [[" ", "keep"]]))).not.toBe(base);
    expect(hunkFingerprint(hunk(1, 1, [["+", "keep"]]))).not.toBe(base);
    expect(hunkFingerprint(hunk(1, 1, [[" ", "keep!"]]))).not.toBe(base);
    expect(hunkFingerprint(hunk(1, 1, []))).not.toBe(base);
    // Interior whitespace is significant (only the terminator is trimmed).
    expect(hunkFingerprint(hunk(1, 1, [[" ", "keep "]]))).not.toBe(base);
    expect(hunkFingerprint(hunk(1, 1, [[" ", " keep"]]))).not.toBe(base);
  });
});
