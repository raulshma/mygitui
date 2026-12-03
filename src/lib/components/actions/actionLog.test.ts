/**
 * Unit tests for `actionLog.ts`: plain-text fast path, contiguous slice
 * emission, ANSI SGR parsing, OSC/CSI stripping, carriage-return redraws,
 * and C0 control filtering.
 */

import { describe, expect, it } from "vitest";
import { actionLogSegments } from "./actionLog";

describe("actionLogSegments", () => {
  it("returns an empty array for empty input", () => {
    expect(actionLogSegments("")).toEqual([]);
  });

  it("takes the plain-text fast path for ASCII, tabs, and Unicode/emoji", () => {
    expect(actionLogSegments("hello world")).toEqual([{ text: "hello world" }]);
    expect(actionLogSegments("col1\tcol2\t🔥 café")).toEqual([
      { text: "col1\tcol2\t🔥 café" },
    ]);
  });

  it("keeps only the final carriage-return frame", () => {
    expect(actionLogSegments("10%\r50%\r100% done")).toEqual([
      { text: "100% done" },
    ]);
    expect(actionLogSegments("trailing\r")).toEqual([]);
    expect(actionLogSegments("old\r\u001b[32mgreen\u001b[0m")).toEqual([
      expect.objectContaining({
        text: "green",
        color: "var(--app-added)",
      }),
    ]);
  });

  it("parses ANSI SGR styles, resets, 256-color and truecolor into contiguous spans", () => {
    const segs = actionLogSegments(
      "\u001b[1;31mERR\u001b[0m plain \u001b[38;5;196m256\u001b[38;2;10;20;30m rgb 🚀",
    );
    expect(segs).toHaveLength(4);
    expect(segs[0]).toMatchObject({
      text: "ERR",
      color: "var(--destructive)",
      bold: true,
    });
    expect(segs[1]).toMatchObject({
      text: " plain ",
      color: undefined,
      bold: false,
    });
    expect(segs[2]).toMatchObject({
      text: "256",
      color: "rgb(255 0 0)",
    });
    expect(segs[3]).toMatchObject({
      text: " rgb 🚀",
      color: "rgb(10 20 30)",
    });
  });

  it("strips non-SGR CSI, OSC (BEL and ST), two-byte ESC and C0 controls while preserving tabs", () => {
    const input =
      "\u001b]0;Window Title\u0007\u001b[2Ka\x07b\tc\u001b]8;;https://example.com\u001b\\link\u001b7\nd";
    const segs = actionLogSegments(input);
    expect(segs.map((s) => s.text).join("")).toBe("ab\tclinkd");
  });

  it("handles inverse, conceal, underline, strike, dim, and italic flags", () => {
    const segs = actionLogSegments(
      "\u001b[2;3;4;7;9mstyled\u001b[8mhidden",
    );
    expect(segs[0]).toMatchObject({
      text: "styled",
      color: "var(--background)",
      background: "var(--foreground)",
      dim: true,
      italic: true,
      underline: true,
      strike: true,
    });
    expect(segs[1]).toMatchObject({
      text: "hidden",
      color: "transparent",
    });
  });
});
