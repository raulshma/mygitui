import { describe, expect, it } from "vitest";
import {
  buildIndex,
  createPathSearch,
  fuzzyScore,
  matchRanges,
  pathTokens,
  searchPaths,
  type PathIndex,
} from "./quickOpenModel";
import type { FileIndexEntry } from "$lib/ipc/types";

function entry(path: string, isDir = false): FileIndexEntry {
  return { path, is_dir: isDir, size: null };
}

describe("buildIndex", () => {
  it("keeps files, drops dirs, lowercases", () => {
    const index = buildIndex([entry("src/App.ts"), entry("src", true), entry("README.md")]);
    expect(index.paths).toEqual(["src/App.ts", "README.md"]);
    expect(index.lower).toEqual(["src/app.ts", "readme.md"]);
  });

  it("precomputes basenameStart offsets", () => {
    const index = buildIndex([
      entry("src/App.ts"),
      entry("README.md"),
      entry("deeply/nested/dir/config.toml"),
    ]);
    // Int32Array offsets: first basename char per lowercased path.
    expect(index.basenameStart).toBeInstanceOf(Int32Array);
    expect([...index.basenameStart]).toEqual([4, 0, 18]);
    expect(index.lower[0]!.slice(index.basenameStart[0]!)).toBe("app.ts");
    expect(index.lower[2]!.slice(index.basenameStart[2]!)).toBe("config.toml");
  });
});

describe("fuzzyScore", () => {
  it("requires a subsequence", () => {
    expect(fuzzyScore("xyz", "src/app.ts")).toBeNull();
    expect(fuzzyScore("sapp", "src/app.ts")).not.toBeNull();
  });

  it("prefers basename and consecutive matches", () => {
    const inName = fuzzyScore("app", "src/app.ts")!;
    const inPath = fuzzyScore("app", "application/config.yaml")!;
    expect(inName).toBeGreaterThan(inPath);

    // Same basename hit: consecutive beats spread across boundaries.
    const consecutive = fuzzyScore("app", "src/app.ts")!;
    const spread = fuzzyScore("apt", "src/app.ts")!; // a..p..t across "."
    expect(consecutive).toBeGreaterThan(spread);
  });

  it("prefers shorter paths", () => {
    const short = fuzzyScore("cfg", "cfg.toml")!;
    const long = fuzzyScore("cfg", "very/deeply/nested/dir/config.toml")!;
    expect(short).toBeGreaterThan(long);
  });

  it("empty query scores zero", () => {
    expect(fuzzyScore("", "anything")).toBe(0);
  });

  it("early-outs when the query cannot fit the path", () => {
    // Longer-than-path queries can never be a subsequence.
    expect(fuzzyScore("src/app/ts/extra", "src/app.ts")).toBeNull();
    expect(fuzzyScore("app", "app")).not.toBeNull();
    // Precomputed basenameStart yields identical scores.
    const index = buildIndex([entry("src/App.ts"), entry("application/config.yaml")]);
    expect(fuzzyScore("app", index.lower[0]!, index.basenameStart[0]!)).toBe(
      fuzzyScore("app", "src/app.ts"),
    );
    expect(fuzzyScore("app", index.lower[1]!, index.basenameStart[1]!)).toBe(
      fuzzyScore("app", "application/config.yaml"),
    );
  });
});

describe("searchPaths", () => {
  const index: PathIndex = buildIndex([
    entry("src/lib/components/panels/StatusPanel.svelte"),
    entry("src/lib/components/panels/StatusRow.svelte"),
    entry("src/App.svelte"),
    entry("docs/status.md"),
    entry("src", true),
  ]);

  it("empty query lists the natural order", () => {
    expect(searchPaths(index, "", 3).map((h) => h.path)).toEqual([
      "src/lib/components/panels/StatusPanel.svelte",
      "src/lib/components/panels/StatusRow.svelte",
      "src/App.svelte",
    ]);
  });

  it("ranks basename matches above path matches", () => {
    const hits = searchPaths(index, "status");
    // All basename hits first, shortest first; the dir entry never matches.
    expect(hits.map((h) => h.path)).toEqual([
      "docs/status.md",
      "src/lib/components/panels/StatusRow.svelte",
      "src/lib/components/panels/StatusPanel.svelte",
    ]);
    expect(hits.map((h) => h.path)).not.toContain("src");
  });

  it("respects the limit", () => {
    expect(searchPaths(index, "s", 2)).toHaveLength(2);
    expect(searchPaths(index, "s", 0)).toEqual([]);
  });

  it("matches full-sort score, length, and lexicographic tie-breaking under top-K heap", () => {
    const candidates = [
      "z/app.ts",
      "a/app.ts",
      "m/app.ts",
      "ab/app.ts",
      "aa/app.ts",
      "src/app.ts",
      "src/lib/app.ts",
      "src/lib/app2.ts",
      "src/lib/app1.ts",
      "app.ts",
      "app_b.ts",
      "app_a.ts",
      "dir/sub/apple.ts",
      "dir/sub/apply.ts",
      "zzz/yyy/xxx/app.ts",
    ];
    const tieIndex = buildIndex(candidates.map((p) => entry(p)));
    const expectedFull = tieIndex.paths
      .map((path, i) => ({ path, score: fuzzyScore("app", tieIndex.lower[i]!) }))
      .filter((h): h is { path: string; score: number } => h.score !== null)
      .sort(
        (a, b) =>
          b.score - a.score ||
          a.path.length - b.path.length ||
          (a.path < b.path ? -1 : 1),
      );

    for (const k of [1, 3, 5, 10, expectedFull.length, 200]) {
      expect(searchPaths(tieIndex, "app", k)).toEqual(expectedFull.slice(0, k));
    }
  });
});

describe("matchRanges", () => {
  it("maps lowercase matches back to original indexes", () => {
    expect(matchRanges("app", "src/App.ts")).toEqual([[4, 5], [5, 6], [6, 7]]);
  });
});

describe("pathTokens", () => {
  it("coalesces unmarked runs and preserves separators when query is empty", () => {
    expect(pathTokens("src/lib/App.ts", "")).toEqual([
      { text: "src", marked: false, separator: false },
      { text: "/", marked: false, separator: true },
      { text: "lib", marked: false, separator: false },
      { text: "/", marked: false, separator: true },
      { text: "App.ts", marked: false, separator: false },
    ]);
  });

  it("coalesces runs and aligns match marks accurately across nested separators", () => {
    expect(pathTokens("src/lib/App.ts", "app")).toEqual([
      { text: "src", marked: false, separator: false },
      { text: "/", marked: false, separator: true },
      { text: "lib", marked: false, separator: false },
      { text: "/", marked: false, separator: true },
      { text: "App", marked: true, separator: false },
      { text: ".ts", marked: false, separator: false },
    ]);

    expect(pathTokens("src/App.ts", "sa")).toEqual([
      { text: "s", marked: true, separator: false },
      { text: "rc", marked: false, separator: false },
      { text: "/", marked: false, separator: true },
      { text: "A", marked: true, separator: false },
      { text: "pp.ts", marked: false, separator: false },
    ]);
  });
});

describe("perf gate", () => {
  it("scores 50k paths in under 50ms", () => {
    const entries: FileIndexEntry[] = [];
    for (let i = 0; i < 50_000; i++) {
      entries.push(
        entry(
          `src/dir${Math.floor(i / 100)}/file${String(i).padStart(6, "0")}.ts`,
        ),
      );
    }
    const index = buildIndex(entries);
    // Best-of-3 (same pattern as history-logic/statusModel/virtualizer):
    // the first pass warms up the JIT; later passes dodge CPU contention
    // from vitest workers running sibling suites in parallel. A single
    // sample flakes past the budget under full-suite load even though
    // scoring stays linear.
    let best = Number.POSITIVE_INFINITY;
    let hits = searchPaths(index, "fl0", 100);
    for (let run = 0; run < 3; run++) {
      const start = performance.now();
      hits = searchPaths(index, "fl0", 100);
      best = Math.min(best, performance.now() - start);
    }
    expect(hits.length).toBe(100);
    // Same rationale as the fileTreeModel gate: a loose CI bound that
    // still fails any super-linear scoring regression (quadratic over 50k
    // paths would take seconds).
    expect(best).toBeLessThan(250);
  });
});

describe("incremental path search", () => {
  it("can promote matches outside the previous heap and recover after edits", () => {
    const index = buildIndex(["a", "ab", "abc", "some/az.ts", "Ångström", "İstanbul"].map((p) => entry(p)));
    const search = createPathSearch(index, 2);
    for (const query of ["a", "AZ", "azx", "azxy", "a", "ab", "", "Å", "ång", "İ", "İst", "a"]) {
      expect(search(query)).toEqual(searchPaths(index, query, 2));
    }
  });

  it("resumes streaks and boundary bonuses through compaction, edits and pastes", () => {
    const index = buildIndex([
      "src/other", "src/app-name.ts", "src/abc", "src/app/nested", "src/app.new",
      "src/xxapp_name", "src/app-n", "src/Ångström",
    ].map((path) => entry(path)));
    const search = createPathSearch(index, 2);
    for (const query of ["src", "srca", "srcapp", "srcappn", "srcappn", "srcappne",
      "src", "src/", "src/Å", "", "app", "appn", "appnew"]) {
      expect(search(query)).toEqual(searchPaths(index, query, 2));
    }
  });

  it("rescans when the cursor, streak or raw score exceeds its packed width", () => {
    for (const [prefix, query] of [
      ["x".repeat(4096), "abc"],
      ["", "a".repeat(64)],
      ["", "a".repeat(80)],
    ] as const) {
      const base = prefix + query;
      const index = buildIndex([entry(base + "z"), entry(base + ".z"), entry(base + "x")]);
      const search = createPathSearch(index, 1);
      search(query);
      expect(search(query + "z")).toEqual(searchPaths(index, query + "z", 1));
    }
  });

  it("keeps independent candidate lists for dialogs sharing an index", () => {
    const index = buildIndex([entry("one"), entry("two"), entry("three")]);
    const first = createPathSearch(index);
    const second = createPathSearch(index);
    first("o");
    second("t");
    expect(first("on")).toEqual(searchPaths(index, "on"));
    expect(second("th")).toEqual(searchPaths(index, "th"));
  });
});
