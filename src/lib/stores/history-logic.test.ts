/**
 * Unit tests for the history lane's pure logic: `LogFilter` serialization,
 * the incremental `LogIndex` flatten cache, and the restored-selection
 * resolution. Formatting-helper tests live in `$lib/git/format.test.ts`.
 */

import { describe, expect, it } from "vitest";
import {
  EMPTY_FILTER,
  LogIndex,
  effectiveSelectionShas,
  isShaLike,
  parsePathsFilter,
  parseLogRange,
  parseRefList,
  rangeSelection,
  regexSyntaxError,
  resolveJumpTarget,
  resolveRestoredSelection,
  selectionContains,
  singleSelection,
  toLogFilter,
  toggleSelectionSha,
  type HistorySelectionParts,
} from "$lib/stores/history-logic";
import type { CommitInfo, GraphRow, LogPage } from "$lib/ipc/types";

// ---------------------------------------------------------------------------
// Filter serialization
// ---------------------------------------------------------------------------

describe("toLogFilter", () => {
  it("serializes empty fields into the exact backend shape", () => {
    expect(toLogFilter(EMPTY_FILTER)).toEqual({
      text: null,
      regex: false,
      author: null,
      path: null,
      after_unix: null,
      before_unix: null,
      refs: [],
      follow: false,
      pickaxe: null,
    });
  });

  it("trims free-text fields and converts valid days to unix edges", () => {
    expect(
      toLogFilter({
        text: "  fix leak  ",
        regex: false,
        pickaxe: "",
        author: " alice ",
        path: "src/lib/",
        after: "2026-01-02",
        before: "2026-03-31",
      }),
    ).toEqual({
      text: "fix leak",
      regex: false,
      author: "alice",
      path: "src/lib/",
      after_unix: 1_767_312_000,
      before_unix: 1_775_001_599,
      refs: [],
      follow: false,
      pickaxe: null,
    });
  });

  it("drops invalid days to null instead of NaN", () => {
    const filter = toLogFilter({ ...EMPTY_FILTER, after: "nope", before: "2026-02-30" });
    expect(filter.after_unix).toBeNull();
    expect(filter.before_unix).toBeNull();
  });

  it("serializes the branch scope into refs (backend LogFilter.refs)", () => {
    // "" (default) walks all refs + HEAD — the exact default shape above.
    expect(toLogFilter({ ...EMPTY_FILTER, scopeRef: "" }).refs).toEqual([]);
    // "HEAD" = the checked-out branch; a name = that branch only (trimmed).
    expect(toLogFilter({ ...EMPTY_FILTER, scopeRef: "HEAD" }).refs).toEqual([
      "HEAD",
    ]);
    expect(toLogFilter({ ...EMPTY_FILTER, scopeRef: " feature " }).refs).toEqual([
      "feature",
    ]);
    // File-history walks are single-path and never branch-scoped.
    expect(
      toLogFilter({ ...EMPTY_FILTER, scopeRef: "main" }, { follow: true }).refs,
    ).toEqual([]);
  });

  it("keeps a single path on the legacy `path` field (rename-following works)", () => {
    const filter = toLogFilter({ ...EMPTY_FILTER, path: " src/lib/ " });
    expect(filter.path).toBe("src/lib/");
    expect(filter.paths).toBeUndefined();
  });

  it("sends 2+ comma/newline-separated paths as `paths` (path cleared)", () => {
    const filter = toLogFilter({
      ...EMPTY_FILTER,
      path: " src/a.ts , src/b.ts\n docs/guide.md ,",
    });
    expect(filter.path).toBeNull();
    expect(filter.paths).toEqual(["src/a.ts", "src/b.ts", "docs/guide.md"]);
    // follow is passed through verbatim — the backend ignores it for a
    // multi-path walk (no single name to shift through renames).
    expect(filter.follow).toBe(false);
  });

  it("parsePathsFilter splits on commas and newlines, dropping empties", () => {
    expect(parsePathsFilter("")).toEqual([]);
    expect(parsePathsFilter("   ")).toEqual([]);
    expect(parsePathsFilter("src/a.ts")).toEqual(["src/a.ts"]);
    expect(parsePathsFilter("src/a.ts, src/b.ts")).toEqual([
      "src/a.ts",
      "src/b.ts",
    ]);
    expect(parsePathsFilter("a\n\nb , \nc")).toEqual(["a", "b", "c"]);
  });

  it("includes limit only when a positive commit cap is provided", () => {
    expect(toLogFilter(EMPTY_FILTER).limit).toBeUndefined();
    expect(toLogFilter(EMPTY_FILTER, { limit: 0 }).limit).toBeUndefined();
    expect(toLogFilter(EMPTY_FILTER, { limit: -5 }).limit).toBeUndefined();
    expect(toLogFilter(EMPTY_FILTER, { limit: 2500 }).limit).toBe(2500);
  });

  // --- task 1.13: batch-1 fields -------------------------------------------

  it("emits batch-1 fields only when non-default (default shape unchanged)", () => {
    const filter = toLogFilter(EMPTY_FILTER);
    expect(filter.first_parent).toBeUndefined();
    expect(filter.merge_mode).toBeUndefined();
    expect(filter.exclude_refs).toBeUndefined();
    expect(filter.invert_grep).toBeUndefined();
    expect(filter.committer).toBeUndefined();
    expect(filter.author_date).toBeUndefined();
    expect(filter.regex_case_insensitive).toBeUndefined();
  });

  it("serializes firstParent/mergeMode/invert/committer/authorDate/regexCI", () => {
    const filter = toLogFilter({
      ...EMPTY_FILTER,
      firstParent: true,
      mergeMode: "no_merges",
      invertGrep: true,
      committer: " carol@test ",
      authorDate: true,
      regexCaseInsensitive: true,
    });
    expect(filter.first_parent).toBe(true);
    expect(filter.merge_mode).toBe("no_merges");
    expect(filter.invert_grep).toBe(true);
    expect(filter.committer).toBe("carol@test");
    expect(filter.author_date).toBe(true);
    expect(filter.regex_case_insensitive).toBe(true);

    expect(
      toLogFilter({ ...EMPTY_FILTER, mergeMode: "merges" }).merge_mode,
    ).toBe("merges");
    expect(toLogFilter({ ...EMPTY_FILTER, mergeMode: "all" }).merge_mode).toBeUndefined();
  });

  it("converts a two-dot range A..B into roots [B] + exclude [A]", () => {
    const filter = toLogFilter({ ...EMPTY_FILTER, range: "main..feature" });
    expect(filter.refs).toEqual(["feature"]);
    expect(filter.exclude_refs).toEqual(["main"]);
  });

  it("converts a symmetric range A...B into roots [A,B] + excluded merge base", () => {
    const filter = toLogFilter({
      ...EMPTY_FILTER,
      range: "main...feature",
      rangeBaseSha: "abc123base",
    });
    expect(filter.refs).toEqual(["main", "feature"]);
    expect(filter.exclude_refs).toEqual(["abc123base"]);
  });

  it("a range supersedes the branch scope; follow walks ignore the range roots", () => {
    const ranged = toLogFilter({
      ...EMPTY_FILTER,
      range: "main..feature",
      scopeRef: "other",
    });
    expect(ranged.refs).toEqual(["feature"]);

    const followed = toLogFilter(
      { ...EMPTY_FILTER, range: "main..feature", path: "src/a.ts" },
      { follow: true },
    );
    expect(followed.refs).toEqual([]);
    // Plain exclusions still apply on a follow walk.
    const followedExcl = toLogFilter(
      { ...EMPTY_FILTER, range: "main..feature", excludeRefs: "old", path: "src/a.ts" },
      { follow: true },
    );
    expect(followedExcl.exclude_refs).toEqual(["old"]);
  });

  it("merges plain excludeRefs (caret stripped) with range exclusions, deduped", () => {
    const filter = toLogFilter({
      ...EMPTY_FILTER,
      range: "main..feature",
      excludeRefs: "^old, main\n^other",
    });
    expect(filter.exclude_refs).toEqual(["old", "main", "other"]);
  });

  it("parseLogRange handles dots, empty sides (HEAD), and non-ranges", () => {
    expect(parseLogRange("main..feature")).toEqual({
      a: "main",
      b: "feature",
      symmetric: false,
    });
    expect(parseLogRange(" main ... feature ")).toEqual({
      a: "main",
      b: "feature",
      symmetric: true,
    });
    expect(parseLogRange("..feature")).toEqual({ a: "HEAD", b: "feature", symmetric: false });
    expect(parseLogRange("main..")).toEqual({ a: "main", b: "HEAD", symmetric: false });
    expect(parseLogRange("...")).toEqual({ a: "HEAD", b: "HEAD", symmetric: true });
    expect(parseLogRange("main")).toBeNull();
    expect(parseLogRange("")).toBeNull();
    expect(parseLogRange("   ")).toBeNull();
  });

  it("parseRefList splits, trims, strips carets, drops empties", () => {
    expect(parseRefList("^main, feature\n\n ^old ,")).toEqual(["main", "feature", "old"]);
    expect(parseRefList("")).toEqual([]);
  });

  it("regexSyntaxError flags JS-invalid patterns, passes valid/empty", () => {
    expect(regexSyntaxError("")).toBeNull();
    expect(regexSyntaxError("fix|bug")).toBeNull();
    expect(regexSyntaxError("^main$")).toBeNull();
    expect(regexSyntaxError("(bad")).not.toBeNull();
    expect(regexSyntaxError("[invalid")).not.toBeNull();
  });

  it("regexSyntaxError rejects constructs the Rust regex engine lacks", () => {
    // JS accepts all of these; Rust's `regex` rejects them — they must
    // surface inline, not as a backend stream error.
    expect(regexSyntaxError("foo(?=bar)")).toMatch(/lookahead/);
    expect(regexSyntaxError("foo(?!bar)")).toMatch(/lookahead/);
    expect(regexSyntaxError("(?<=foo)bar")).toMatch(/lookbehind/);
    expect(regexSyntaxError("(?<!foo)bar")).toMatch(/lookbehind/);
    expect(regexSyntaxError("(?>foo)")).toMatch(/atomic/);
    expect(regexSyntaxError("(a)\\1")).toMatch(/backreference/);
    expect(regexSyntaxError("(?<word>a)\\k<word>")).toMatch(/backreference/);
    // Named groups are supported by both engines (incl. Rust's (?P<…>)).
    expect(regexSyntaxError("(?<word>a+)")).toBeNull();
    expect(regexSyntaxError("(?P<word>a+)")).toBeNull();
    // Lookaround-shaped text in a character class or escaped is literal.
    expect(regexSyntaxError("[(?=]")).toBeNull();
    expect(regexSyntaxError("\\(\\?=x")).toBeNull();
  });
});

// ---------------------------------------------------------------------------
// LogIndex (flatten cache)
// ---------------------------------------------------------------------------

function sha(i: number): string {
  return (i + 1).toString(16).padStart(40, "0");
}

function commit(i: number, refs: string[] = []): CommitInfo {
  return {
    sha: sha(i),
    parents: i > 0 ? [sha(i - 1)] : [],
    author: { name: `Author ${i}`, email: `a${i}@x.com`, time: 1_700_000 + i, offset_minutes: 0 },
    committer: { name: `Author ${i}`, email: `a${i}@x.com`, time: 1_700_000 + i, offset_minutes: 0 },
    summary: `commit ${i}`,
    refs,
  };
}

function row(c: CommitInfo): GraphRow {
  return { sha: c.sha, lane: 0, edges: [], lane_count: 1 };
}

function makePage(from: number, count: number, generation = 0): LogPage {
  const commits = Array.from({ length: count }, (_, k) => commit(from + k));
  return { commits, rows: commits.map(row), next_cursor: null, generation };
}

describe("LogIndex", () => {
  it("appends pages keeping commits and rows index-aligned", () => {
    const index = new LogIndex();
    expect(index.append(makePage(0, 3))).toBe(3);
    expect(index.append(makePage(3, 2))).toBe(2);
    expect(index.size).toBe(5);
    expect(index.commits.map((c) => c.summary)).toEqual([
      "commit 0",
      "commit 1",
      "commit 2",
      "commit 3",
      "commit 4",
    ]);
    for (let i = 0; i < index.size; i++) {
      expect(index.rows[i]?.sha).toBe(index.commits[i]?.sha);
    }
    expect(index.indexOf(sha(4))).toBe(4);
    expect(index.indexOf(sha(999))).toBe(-1);
    expect(index.has(sha(0))).toBe(true);
  });

  it("dedupes boundary-overlap commits by sha", () => {
    const index = new LogIndex();
    index.append(makePage(0, 3)); // shas 0,1,2
    const added = index.append(makePage(2, 3)); // 2,3,4 — sha 2 overlaps
    expect(added).toBe(2);
    expect(index.size).toBe(5);
    expect(index.commits.filter((c) => c.sha === sha(2))).toHaveLength(1);
    expect(index.rows).toHaveLength(5);
  });

  it("falls back to sha matching when rows are missing (length mismatch)", () => {
    const index = new LogIndex();
    const page = makePage(0, 3);
    page.rows = [page.rows[0]!, page.rows[2]!]; // row for sha(1) missing
    index.append(page);
    expect(index.rows.map((r) => r.sha)).toEqual([sha(0), sha(1), sha(2)]);
    expect(index.rows[1]).toEqual({ sha: sha(1), lane: 0, edges: [], lane_count: 1 });
  });

  it("synthesizes a fallback row for a missing graph row", () => {
    const index = new LogIndex();
    const page = makePage(0, 2);
    page.rows = [page.rows[0]!];
    index.append(page);
    expect(index.rows[1]).toEqual({ sha: sha(1), lane: 0, edges: [], lane_count: 1 });
  });

  it("appends incrementally: array identity is stable, never reflattened", () => {
    const index = new LogIndex();
    index.append(makePage(0, 3));
    const commitsRef = index.commits;
    const rowsRef = index.rows;
    index.append(makePage(3, 2));
    expect(index.commits).toBe(commitsRef);
    expect(index.rows).toBe(rowsRef);
    expect(commitsRef).toHaveLength(5);
  });

  it("resets while keeping array identity", () => {
    const index = new LogIndex();
    index.append(makePage(0, 3));
    const ref = index.commits;
    index.reset();
    expect(index.size).toBe(0);
    expect(index.commits).toBe(ref);
    expect(index.indexOf(sha(0))).toBe(-1);
    index.append(makePage(0, 1));
    expect(index.size).toBe(1);
  });

  it("flattens 50k commits (100 pages × 500) in under 5ms", () => {
    // JSON round-trip: distinct string objects for commit/row shas, like the
    // IPC layer would produce (forces real content compares, no pointer fast
    // path between a commit's sha and its row's sha).
    const wire = JSON.parse(
      JSON.stringify(
        Array.from({ length: 100 }, (_, p) => makePage(p * 500, 500)),
      ),
    ) as LogPage[];
    // Best-of-5: the first pass warms up; later passes dodge CPU contention
    // from vitest workers running sibling suites in parallel.
    let best = Number.POSITIVE_INFINITY;
    for (let run = 0; run < 5; run++) {
      const index = new LogIndex();
      const t0 = performance.now();
      for (const page of wire) index.append(page);
      best = Math.min(best, performance.now() - t0);
      expect(index.size).toBe(50_000);
      expect(index.indexOf(sha(49_999))).toBe(49_999); // lazy index materializes
    }
    expect(best).toBeLessThan(5);
  });
});

// ---------------------------------------------------------------------------
// Restored-selection resolution
// ---------------------------------------------------------------------------

describe("resolveRestoredSelection", () => {
  it("resolves with the row index once the commit reaches the loaded log", () => {
    const index = new LogIndex();
    index.append(makePage(0, 3));
    expect(resolveRestoredSelection(index, sha(2), false)).toEqual({
      kind: "resolved",
      index: 2,
    });
    // Exhaustion is irrelevant once resolved.
    expect(resolveRestoredSelection(index, sha(2), true)).toEqual({
      kind: "resolved",
      index: 2,
    });
  });

  it("stays pending while the stream may still deliver the commit", () => {
    const index = new LogIndex();
    index.append(makePage(0, 3));
    expect(resolveRestoredSelection(index, sha(50), false)).toEqual({
      kind: "pending",
    });
  });

  it("reports pending for an empty log that is still streaming", () => {
    const index = new LogIndex();
    expect(resolveRestoredSelection(index, sha(0), false)).toEqual({
      kind: "pending",
    });
  });

  it("drops a commit the exhausted stream never delivered", () => {
    const index = new LogIndex();
    index.append(makePage(0, 3));
    expect(resolveRestoredSelection(index, sha(50), true)).toEqual({
      kind: "dropped",
    });
  });
});

// ---------------------------------------------------------------------------
// Disjoint multi-select parts (task 1.15): toggle / range precedence
// ---------------------------------------------------------------------------

describe("history selection parts (base + disjoint toggled set)", () => {
  const loaded = [sha(0), sha(1), sha(2), sha(3), sha(4)];
  const orderOf = (s: string): number => loaded.indexOf(s);
  const effective = (p: HistorySelectionParts): string[] =>
    effectiveSelectionShas(p.baseShas, p.toggledShas, orderOf);

  it("singleSelection is one base sha with no toggles", () => {
    const p = singleSelection(sha(1));
    expect(p.baseShas).toEqual([sha(1)]);
    expect(p.toggledShas).toEqual(new Set());
    expect(effective(p)).toEqual([sha(1)]);
  });

  it("ctrl-toggle adds a disjoint commit over the base", () => {
    const p = toggleSelectionSha(singleSelection(sha(0)), sha(3));
    expect(p.baseShas).toEqual([sha(0)]);
    expect(p.toggledShas).toEqual(new Set([sha(3)]));
    expect(effective(p)).toEqual([sha(0), sha(3)]);
    expect(selectionContains(p, sha(3))).toBe(true);
  });

  it("ctrl-toggle removes a previously toggled-on commit", () => {
    let p = toggleSelectionSha(singleSelection(sha(0)), sha(3));
    p = toggleSelectionSha(p, sha(3));
    expect(p.toggledShas).toEqual(new Set());
    expect(effective(p)).toEqual([sha(0)]);
  });

  it("ctrl-toggle removes a range (base) member, then re-adds it via the toggled set", () => {
    let p = rangeSelection([sha(0), sha(1), sha(2)]);
    p = toggleSelectionSha(p, sha(1));
    expect(p.baseShas).toEqual([sha(0), sha(2)]);
    expect(effective(p)).toEqual([sha(0), sha(2)]);
    p = toggleSelectionSha(p, sha(1));
    expect(p.baseShas).toEqual([sha(0), sha(2)]);
    expect(p.toggledShas).toEqual(new Set([sha(1)]));
    expect(effective(p)).toEqual([sha(0), sha(1), sha(2)]);
  });

  it("shift-range REPLACES the toggled set (range precedence)", () => {
    let p = toggleSelectionSha(singleSelection(sha(0)), sha(4));
    expect(effective(p)).toEqual([sha(0), sha(4)]);
    p = rangeSelection([sha(0), sha(1)]);
    expect(p.toggledShas).toEqual(new Set());
    expect(effective(p)).toEqual([sha(0), sha(1)]);
  });

  it("plain single pick clears disjoint toggles too", () => {
    let p = toggleSelectionSha(singleSelection(sha(0)), sha(4));
    p = singleSelection(sha(2));
    expect(effective(p)).toEqual([sha(2)]);
  });

  it("effective selection is in loaded order regardless of click order, unknowns last", () => {
    let p = singleSelection(sha(2));
    p = toggleSelectionSha(p, sha(0)); // earlier row toggled on later
    p = toggleSelectionSha(p, sha(4));
    expect(effective(p)).toEqual([sha(0), sha(2), sha(4)]);
    // A sha outside the loaded window sorts after all known shas, stable.
    const withUnknown = toggleSelectionSha(p, sha(99));
    expect(effective(withUnknown)).toEqual([sha(0), sha(2), sha(4), sha(99)]);
  });

  it("toggle repairs an overlapping (base ∩ toggled) input by removing both", () => {
    const corrupt: HistorySelectionParts = {
      baseShas: [sha(0), sha(1)],
      toggledShas: new Set([sha(1)]),
    };
    const p = toggleSelectionSha(corrupt, sha(1));
    expect(p.baseShas).toEqual([sha(0)]);
    expect(p.toggledShas).toEqual(new Set());
    // Input untouched.
    expect(corrupt.baseShas).toEqual([sha(0), sha(1)]);
    expect(corrupt.toggledShas).toEqual(new Set([sha(1)]));
  });

  it("toggling the only member leaves an empty effective selection", () => {
    const p = toggleSelectionSha(singleSelection(sha(0)), sha(0));
    expect(effective(p)).toEqual([]);
  });
});

// ---------------------------------------------------------------------------
// Jump-to-commit resolution (task 1.15)
// ---------------------------------------------------------------------------

describe("resolveJumpTarget", () => {
  const loaded = [sha(0), sha(1), sha(2), sha(3)];
  const refs: Array<[string, string]> = [
    ["refs/heads/main", sha(0)],
    ["refs/heads/feature-x", sha(1)],
    ["refs/tags/v1.0", sha(2)],
    ["refs/remotes/origin/main", sha(3)],
  ];

  it("errors inline on empty input", () => {
    expect(resolveJumpTarget("   ", loaded, refs)).toEqual({
      kind: "error",
      message: "Enter a sha, branch, or tag",
    });
  });

  it("resolves an exact loaded sha, case-insensitively", () => {
    expect(resolveJumpTarget(sha(2), loaded, null)).toEqual({
      kind: "resolved",
      sha: sha(2),
    });
    expect(resolveJumpTarget(sha(2).toUpperCase(), loaded, null)).toEqual({
      kind: "resolved",
      sha: sha(2),
    });
  });

  it("skips commit reads for branch names and preserves exact match precedence", () => {
    const unread = { get sha(): string { throw new Error("unexpected SHA read"); } };
    expect(resolveJumpTarget("main", [unread], refs)).toEqual({ kind: "resolved", sha: sha(0) });
    const entries = [{ sha: "abcd1" }, { sha: "abcd2" }, { sha: "ABCD" }];
    expect(resolveJumpTarget("abcd", entries, null)).toEqual({ kind: "resolved", sha: "ABCD" });
    const long = "A".repeat(64);
    expect(resolveJumpTarget(long, [{ sha: long }], null)).toEqual({ kind: "resolved", sha: long });
  });

  it("resolves a unique short-sha prefix among loaded commits", () => {
    // sha(1) ends …001 while sha(0) ends …000? — zero-padded: use a
    // distinguishing prefix from distinct loaded shas instead.
    const distinct = [
      "aaaa" + "0".repeat(36),
      "bbbb" + "0".repeat(36),
    ];
    expect(resolveJumpTarget("aaaa", distinct, null)).toEqual({
      kind: "resolved",
      sha: distinct[0],
    });
  });

  it("reports an ambiguous short sha inline with the match count", () => {
    const clash = ["abcd" + "0".repeat(36), "abcd" + "1".repeat(36)];
    expect(resolveJumpTarget("abcd", clash, refs)).toEqual({
      kind: "error",
      message: "2 commits share this short sha — enter more characters",
    });
  });

  it("defers to refs when loaded resolution misses (needsRefs)", () => {
    expect(resolveJumpTarget("feature-x", loaded, null)).toEqual({
      kind: "needsRefs",
    });
    // Even a full unknown sha defers: refs precede the parked fallback.
    expect(resolveJumpTarget(sha(50), loaded, null)).toEqual({
      kind: "needsRefs",
    });
  });

  it("resolves branch/tag/remote names, short or fully qualified", () => {
    expect(resolveJumpTarget("feature-x", loaded, refs)).toEqual({
      kind: "resolved",
      sha: sha(1),
    });
    expect(resolveJumpTarget("v1.0", loaded, refs)).toEqual({
      kind: "resolved",
      sha: sha(2),
    });
    expect(resolveJumpTarget("refs/heads/main", loaded, refs)).toEqual({
      kind: "resolved",
      sha: sha(0),
    });
    expect(resolveJumpTarget("origin/main", loaded, refs)).toEqual({
      kind: "resolved",
      sha: sha(3),
    });
    expect(resolveJumpTarget("FEATURE-X", loaded, refs)).toEqual({
      kind: "resolved",
      sha: sha(1),
    });
  });

  it("parks a full unknown sha once refs miss", () => {
    expect(resolveJumpTarget(sha(50), loaded, refs)).toEqual({
      kind: "parked",
      sha: sha(50),
    });
  });

  it("errors inline when nothing matches (short unknown hex is not parked)", () => {
    expect(resolveJumpTarget("deadbeef", loaded, [])).toEqual({
      kind: "error",
      message: "No commit, branch, or tag matches “deadbeef”",
    });
    expect(resolveJumpTarget("no-such-branch", loaded, refs)).toEqual({
      kind: "error",
      message: "No commit, branch, or tag matches “no-such-branch”",
    });
  });

  it("isShaLike accepts 4..40 hex chars only", () => {
    expect(isShaLike("abcd")).toBe(true);
    expect(isShaLike(sha(0))).toBe(true);
    expect(isShaLike(sha(0).toUpperCase())).toBe(true);
    expect(isShaLike("abc")).toBe(false);
    expect(isShaLike("zzzz")).toBe(false);
    expect(isShaLike("")).toBe(false);
  });
});
