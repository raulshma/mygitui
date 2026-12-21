import { describe, expect, it } from "vitest";
import type { SearchFileResult, SearchResponse } from "$lib/ipc/types";
import {
  buildSearchQuery,
  countFileMatches,
  fileRowKey,
  firstMatchRowIndex,
  flattenSearchRows,
  matchRowKey,
  MAX_SEARCH_HISTORY,
  parseGlobList,
  pathBasename,
  pathDirname,
  pushSearchHistory,
  searchNotes,
  searchQueryKey,
  searchSummary,
  splitHighlight,
} from "./searchModel";

describe("parseGlobList", () => {
  it("splits on commas and newlines, trimming and deduping entries", () => {
    expect(parseGlobList("src/**, *.ts\n*.tsx\r\n  *.ts  ")).toEqual([
      "src/**",
      "*.ts",
      "*.tsx",
    ]);
  });

  it("keeps brace alternations intact", () => {
    expect(parseGlobList("*.{ts,tsx}, src/{a,b,c}/**")).toEqual([
      "*.{ts,tsx}",
      "src/{a,b,c}/**",
    ]);
  });

  it("handles nested braces and stray closing braces", () => {
    expect(parseGlobList("*.{a,{b,c}},x}")).toEqual(["*.{a,{b,c}}", "x}"]);
  });

  it("drops empty entries and handles empty input", () => {
    expect(parseGlobList("")).toEqual([]);
    expect(parseGlobList(" , ,\n")).toEqual([]);
  });
});

describe("buildSearchQuery / searchQueryKey", () => {
  it("builds the IPC query from raw UI controls", () => {
    expect(
      buildSearchQuery({
        pattern: "needle",
        caseSensitive: true,
        wholeWord: true,
        regex: true,
        includeText: "src/**, *.ts",
        excludeText: "dist/**",
      }),
    ).toEqual({
      pattern: "needle",
      case_sensitive: true,
      whole_word: true,
      regex: true,
      include: ["src/**", "*.ts"],
      exclude: ["dist/**"],
    });
  });

  it("changes the identity whenever any effective query field changes", () => {
    const base = buildSearchQuery({
      pattern: "needle",
      caseSensitive: false,
      wholeWord: false,
      regex: false,
      includeText: "src/**",
      excludeText: "",
    });
    expect(searchQueryKey(base)).toBe(searchQueryKey({ ...base }));
    expect(searchQueryKey({ ...base, pattern: "other" })).not.toBe(searchQueryKey(base));
    expect(searchQueryKey({ ...base, case_sensitive: true })).not.toBe(searchQueryKey(base));
    expect(searchQueryKey({ ...base, whole_word: true })).not.toBe(searchQueryKey(base));
    expect(searchQueryKey({ ...base, regex: true })).not.toBe(searchQueryKey(base));
    expect(searchQueryKey({ ...base, include: ["lib/**"] })).not.toBe(searchQueryKey(base));
    expect(searchQueryKey({ ...base, exclude: ["dist/**"] })).not.toBe(searchQueryKey(base));
  });

  it("produces stable row keys scoped by path and match index", () => {
    expect(fileRowKey("src/a.ts")).toBe("file:src/a.ts");
    expect(matchRowKey("src/a.ts", 2)).toBe("match:src/a.ts#2");
    expect(fileRowKey("a")).not.toBe(fileRowKey("b"));
  });
});

function file(
  path: string,
  matches: SearchFileResult["matches"],
  matchCount = 0,
): SearchFileResult {
  return { path, matches, match_count: matchCount };
}

function match(
  line: number,
  text: string,
  ranges: { start: number; end: number }[] = [{ start: 0, end: 1 }],
): SearchFileResult["matches"][number] {
  return { line, text, ranges, column: ranges[0]?.start ?? 0, length: 1 };
}

describe("countFileMatches", () => {
  it("counts highlight ranges with a floor of one per matching line", () => {
    expect(
      countFileMatches(
        file("a.ts", [
          match(1, "one", [{ start: 0, end: 3 }, { start: 4, end: 7 }]),
          match(2, "cropped", []),
        ]),
      ),
    ).toBe(3);
  });

  it("prefers the backend match_count over the ranges heuristic", () => {
    // A cropped long line: 3 occurrences on the line, one visible range.
    expect(
      countFileMatches(
        file("a.ts", [match(1, "one", [{ start: 0, end: 3 }])], 3),
      ),
    ).toBe(3);
  });
});

describe("flattenSearchRows", () => {
  const files = [
    file("src/a.ts", [match(1, "one"), match(2, "two")]),
    file("empty.ts", []),
    file("README.md", [match(5, "doc")]),
  ];

  it("flattens files into headers + match rows, skipping empty results", () => {
    expect(flattenSearchRows(files)).toEqual([
      {
        kind: "file",
        key: "file:src/a.ts",
        path: "src/a.ts",
        occurrences: 2,
        lineCount: 2,
        collapsed: false,
      },
      {
        kind: "match",
        key: "match:src/a.ts#0",
        path: "src/a.ts",
        match: match(1, "one"),
        matchIndex: 0,
      },
      {
        kind: "match",
        key: "match:src/a.ts#1",
        path: "src/a.ts",
        match: match(2, "two"),
        matchIndex: 1,
      },
      {
        kind: "file",
        key: "file:README.md",
        path: "README.md",
        occurrences: 1,
        lineCount: 1,
        collapsed: false,
      },
      {
        kind: "match",
        key: "match:README.md#0",
        path: "README.md",
        match: match(5, "doc"),
        matchIndex: 0,
      },
    ]);
  });

  it("omits matches for collapsed files but keeps the header", () => {
    const rows = flattenSearchRows(files, { "src/a.ts": true });
    expect(rows.map((row) => row.key)).toEqual([
      "file:src/a.ts",
      "file:README.md",
      "match:README.md#0",
    ]);
    expect(rows[0]).toMatchObject({ kind: "file", collapsed: true, occurrences: 2 });
  });

  it("finds the first match row (or -1 when none exist)", () => {
    const rows = flattenSearchRows(files);
    expect(firstMatchRowIndex(rows)).toBe(1);
    expect(firstMatchRowIndex([])).toBe(-1);
    expect(
      firstMatchRowIndex(flattenSearchRows(files, { "src/a.ts": true, "README.md": true })),
    ).toBe(-1);
  });
});

describe("splitHighlight", () => {
  it("returns the whole text as plain when there are no valid ranges", () => {
    expect(splitHighlight("hello", [])).toEqual([{ text: "hello", match: false }]);
    expect(splitHighlight("hello", [{ start: 2, end: 2 }])).toEqual([
      { text: "hello", match: false },
    ]);
    expect(splitHighlight("", [])).toEqual([]);
  });

  it("splits text into plain and matching segments", () => {
    expect(
      splitHighlight("const needle = 1;", [
        { start: 6, end: 12 },
        { start: 15, end: 16 },
      ]),
    ).toEqual([
      { text: "const ", match: false },
      { text: "needle", match: true },
      { text: " = ", match: false },
      { text: "1", match: true },
      { text: ";", match: false },
    ]);
  });

  it("clamps out-of-bounds ranges, sorts them, and merges overlaps", () => {
    expect(
      splitHighlight("abcdef", [
        { start: 4, end: 99 },
        { start: 1, end: 3 },
        { start: 2, end: 4 },
        { start: -5, end: 1 },
        { start: 5, end: 4 },
      ]),
    ).toEqual([{ text: "abcdef", match: true }]);
    expect(
      splitHighlight("abcdef", [
        { start: 3, end: 99 },
        { start: -5, end: 1 },
      ]),
    ).toEqual([
      { text: "a", match: true },
      { text: "bc", match: false },
      { text: "def", match: true },
    ]);
  });

  it("ignores non-finite bounds safely", () => {
    expect(
      splitHighlight("abc", [
        { start: Number.NaN, end: 2 },
        { start: 1, end: Number.POSITIVE_INFINITY },
      ]),
    ).toEqual([
      { text: "ab", match: true },
      { text: "c", match: false },
    ]);
  });

  it("handles UTF-16 offsets (surrogate pairs count as two units)", () => {
    const text = "😀needle";
    expect(splitHighlight(text, [{ start: 2, end: 8 }])).toEqual([
      { text: "😀", match: false },
      { text: "needle", match: true },
    ]);
  });
});

describe("searchSummary / searchNotes", () => {
  const base: SearchResponse = {
    files: [],
    total_matches: 0,
    scanned_files: 0,
    truncated: false,
    cancelled: false,
  };

  it("pluralizes results and files", () => {
    expect(searchSummary({ ...base, total_matches: 1, files: [file("a", [match(1, "x")])] })).toBe(
      "1 result in 1 file",
    );
    expect(searchSummary({ ...base, total_matches: 2, files: [file("a", []), file("b", [])] })).toBe(
      "2 results in 2 files",
    );
    expect(searchSummary(base)).toBe("0 results in 0 files");
  });

  it("reports truncation and cancellation caveats", () => {
    expect(searchNotes(base)).toEqual([]);
    expect(searchNotes({ ...base, truncated: true })).toEqual([
      "Result limit reached — showing the first matches only.",
    ]);
    expect(searchNotes({ ...base, cancelled: true })).toEqual([
      "Search was cancelled — showing partial results.",
    ]);
    expect(searchNotes({ ...base, truncated: true, cancelled: true })).toHaveLength(2);
  });
});

describe("pushSearchHistory", () => {
  it("prepends a new term, deduping old occurrences", () => {
    expect(pushSearchHistory(["a", "b", "c"], "b")).toEqual(["b", "a", "c"]);
    expect(pushSearchHistory([], "first")).toEqual(["first"]);
  });

  it("ignores empty terms and empty entries in the existing list", () => {
    expect(pushSearchHistory(["", "a"], "")).toEqual(["a"]);
    expect(pushSearchHistory([""], "")).toEqual([]);
  });

  it("caps the list at the limit", () => {
    expect(pushSearchHistory(["a", "b", "c"], "d", 3)).toEqual(["d", "a", "b"]);
    expect(pushSearchHistory(["a"], "b", 0)).toEqual([]);
    expect(pushSearchHistory([], "x", MAX_SEARCH_HISTORY)).toEqual(["x"]);
  });
});

describe("path helpers", () => {
  it("splits repository-relative paths into basename and dirname", () => {
    expect(pathBasename("src/lib/a.ts")).toBe("a.ts");
    expect(pathDirname("src/lib/a.ts")).toBe("src/lib");
    expect(pathBasename("README.md")).toBe("README.md");
    expect(pathDirname("README.md")).toBe("");
  });
});
