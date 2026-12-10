/**
 * Unit tests for the StatusPanel's pure model (statusModel.ts): section
 * classification, path splitting, kind letters/classes, filtering, and the
 * 10k-entry filter performance budget (<16ms target; 50ms loose CI bound).
 */

import { describe, expect, it } from "vitest";
import type { ChangeKind, StatusEntry, RepoStatus } from "$lib/ipc/types";
import {
  buildStatusIndex,
  classifyEntry,
  diffHunkActions,
  diffScopeForEntry,
  diffScopeForSection,
  diffScopeSides,
  entryMatchesKindFilter,
  filterSections,
  filterSectionsDetailed,
  fuzzyScore,
  groupRows,
  kindClass,
  kindLabel,
  kindLetter,
  sortStatusRows,
  statusKindRank,
  SECTION_LABELS,
  SECTION_ORDER,
  splitPath,
  submoduleBranchLabel,
  submoduleChangeCounts,
  submoduleDisplay,
  submoduleNeedsAttention,
  type GroupedStatusRow,
} from "$lib/components/panels/statusModel";

function entry(
  path: string,
  index: ChangeKind,
  worktree: ChangeKind,
  old_path: string | null = null,
): StatusEntry {
  return { path, old_path, index, worktree };
}

const UNMODIFIED: ChangeKind = "unmodified";

describe("classifyEntry", () => {
  it("puts index-side changes in Staged", () => {
    expect(classifyEntry(entry("a.ts", "added", UNMODIFIED))).toEqual([
      "staged",
    ]);
    expect(classifyEntry(entry("a.ts", "renamed", UNMODIFIED, "old.ts"))).toEqual(
      ["staged"],
    );
  });

  it("puts worktree-side changes in Changes", () => {
    expect(classifyEntry(entry("a.ts", UNMODIFIED, "modified"))).toEqual([
      "changes",
    ]);
    expect(classifyEntry(entry("a.ts", UNMODIFIED, "deleted"))).toEqual([
      "changes",
    ]);
  });

  it("an entry with changes on both sides appears in Staged Changes AND Changes", () => {
    expect(
      classifyEntry(entry("a.ts", "modified", "modified")),
    ).toEqual(["staged", "changes"]);
  });

  it("untracked worktree files land in Changes", () => {
    expect(classifyEntry(entry("new.ts", UNMODIFIED, "untracked"))).toEqual([
      "changes",
    ]);
  });

  it("conflicted entries remain in Changes with a conflict indicator", () => {
    expect(classifyEntry(entry("c.ts", "conflicted", UNMODIFIED))).toEqual([
      "changes",
    ]);
    expect(classifyEntry(entry("c.ts", "conflicted", "modified"))).toEqual([
      "changes",
    ]);
    // Worktree-side conflict alone also counts.
    expect(classifyEntry(entry("c.ts", UNMODIFIED, "conflicted"))).toEqual([
      "changes",
    ]);
  });

  it("fully unmodified entries produce no sections", () => {
    expect(classifyEntry(entry("a.ts", UNMODIFIED, UNMODIFIED))).toEqual([]);
  });

  it("ignored entries land in the Ignored group only", () => {
    expect(classifyEntry(entry("a.ts", "ignored", "ignored"))).toEqual([
      "ignored",
    ]);
    expect(classifyEntry(entry("a.ts", UNMODIFIED, "ignored"))).toEqual([
      "ignored",
    ]);
    // Never staged/changes: ignored is not a change.
    expect(classifyEntry(entry("a.ts", UNMODIFIED, "ignored"))).not.toContain(
      "changes",
    );
  });

  it("typechanged counts as a change on either side", () => {
    expect(classifyEntry(entry("a.ts", "typechanged", UNMODIFIED))).toEqual([
      "staged",
    ]);
    expect(classifyEntry(entry("a.ts", UNMODIFIED, "typechanged"))).toEqual([
      "changes",
    ]);
    expect(
      classifyEntry(entry("a.ts", "typechanged", "typechanged")),
    ).toEqual(["staged", "changes"]);
  });
});

describe("splitPath", () => {
  it("splits posix paths keeping the trailing separator on the dir", () => {
    expect(splitPath("src/lib/a.ts")).toEqual({
      dir: "src/lib/",
      base: "a.ts",
    });
  });

  it("splits windows-separator paths", () => {
    expect(splitPath("src\\lib\\a.ts")).toEqual({
      dir: "src\\lib\\",
      base: "a.ts",
    });
  });

  it("root-level files have an empty dir", () => {
    expect(splitPath("README.md")).toEqual({ dir: "", base: "README.md" });
  });
});

describe("kindLetter / kindClass", () => {
  it("maps every ChangeKind to a letter", () => {
    expect(kindLetter("added")).toBe("A");
    expect(kindLetter("modified")).toBe("M");
    expect(kindLetter("deleted")).toBe("D");
    expect(kindLetter("renamed")).toBe("R");
    expect(kindLetter("copied")).toBe("C");
    expect(kindLetter("untracked")).toBe("U");
    expect(kindLetter("conflicted")).toBe("!");
    expect(kindLetter("typechanged")).toBe("T");
    expect(kindLetter("ignored")).toBe("·");
    expect(kindLetter("unmodified")).toBe("·");
  });

  it("maps kinds to color classes (copied shares the renamed/tertiary style)", () => {
    expect(kindClass("added")).toBe("k-added");
    expect(kindClass("deleted")).toBe("k-deleted");
    expect(kindClass("renamed")).toBe("k-renamed");
    expect(kindClass("copied")).toBe("k-renamed");
    expect(kindClass("typechanged")).toBe("k-modified");
    expect(kindClass("ignored")).toBe("k-ignored");
    expect(kindClass("conflicted")).toBe("k-conflicted");
    expect(kindClass("untracked")).toBe("k-untracked");
  });
});

describe("kindLabel", () => {
  it("maps every kind to a human-readable label", () => {
    expect(kindLabel("added")).toBe("Added");
    expect(kindLabel("modified")).toBe("Modified");
    expect(kindLabel("deleted")).toBe("Deleted");
    expect(kindLabel("renamed")).toBe("Renamed");
    expect(kindLabel("copied")).toBe("Copied");
    expect(kindLabel("untracked")).toBe("Untracked");
    expect(kindLabel("conflicted")).toBe("Conflicted");
    expect(kindLabel("typechanged")).toBe("Typechanged");
    expect(kindLabel("ignored")).toBe("Ignored");
    expect(kindLabel("unmodified")).toBe("Unmodified");
  });
});

describe("SECTION_LABELS", () => {
  it("uses VSCode source-control wording", () => {
    expect(SECTION_LABELS).toEqual({
      staged: "Staged Changes",
      changes: "Changes",
      ignored: "Ignored",
    });
    expect(SECTION_ORDER).toEqual(["staged", "changes", "ignored"]);
  });
});

describe("submodule display helpers", () => {
  it("prioritizes not-initialized over the engine's broken marker", () => {
    expect(
      submoduleDisplay({ initialized: false, status: "broken" }),
    ).toEqual({
      tag: "not initialized",
      detail: "Submodule is not initialized",
      tone: "danger",
    });
  });

  it("shortens git's status wording for dense rows", () => {
    expect(
      submoduleDisplay({
        initialized: true,
        status: "new commits / modified content / untracked content",
      }),
    ).toEqual({
      tag: "new commits · modified · untracked",
      detail: "new commits / modified content / untracked content",
      tone: "dirty",
    });
  });

  it("trims trailing spaces from git's status joins", () => {
    expect(
      submoduleDisplay({
        initialized: true,
        status: "modified content ",
      }),
    ).toEqual({
      tag: "modified",
      detail: "modified content",
      tone: "dirty",
    });
  });

  it("reports clean and broken modules distinctly", () => {
    expect(submoduleDisplay({ initialized: true, status: "" })).toEqual({
      tag: "",
      detail: "Up to date",
      tone: "clean",
    });
    expect(submoduleDisplay({ initialized: true, status: "broken" })).toEqual({
      tag: "broken",
      detail: "Submodule cannot be opened",
      tone: "danger",
    });
  });

  it("flags only modules that need a source-control row", () => {
    expect(submoduleNeedsAttention({ initialized: true, status: "" })).toBe(false);
    expect(submoduleNeedsAttention({ initialized: true, status: "new commits" })).toBe(
      true,
    );
    expect(submoduleNeedsAttention({ initialized: false, status: "" })).toBe(true);
  });
});

describe("buildStatusIndex + filterSections", () => {
  const ENTRIES: StatusEntry[] = [
    entry("src/staged.ts", "added", UNMODIFIED),
    entry("src/both.ts", "modified", "modified"),
    entry("src/dirty.ts", UNMODIFIED, "modified"),
    entry("notes/new.txt", UNMODIFIED, "untracked"),
    entry("conflict.ts", "conflicted", "modified"),
    entry("moved.ts", "renamed", UNMODIFIED, "before.ts"),
  ];

  const INDEX = buildStatusIndex(ENTRIES);

  it("builds rows per (entry, section) in SECTION_ORDER", () => {
    expect(INDEX.total).toBe(7); // only paths changed on both sides count twice
    expect(
      INDEX.rows.map((row) => `${row.section}:${row.entry.path}`),
    ).toEqual([
      "staged:src/staged.ts",
      "staged:src/both.ts",
      "staged:moved.ts",
      "changes:src/both.ts",
      "changes:src/dirty.ts",
      "changes:notes/new.txt",
      "changes:conflict.ts",
    ]);
    expect(INDEX.bySection.changes).toHaveLength(4);
  });

  it("row kind reflects each section's status side", () => {
    const stagedBoth = INDEX.bySection.staged.find(
      (r) => r.entry.path === "src/both.ts",
    );
    const changesBoth = INDEX.bySection.changes.find(
      (r) => r.entry.path === "src/both.ts",
    );
    expect(stagedBoth?.kind).toBe("modified");
    expect(changesBoth?.kind).toBe("modified");
    expect(
      INDEX.bySection.changes.find((r) => r.entry.path === "conflict.ts")?.kind,
    ).toBe("conflicted");
    expect(
      INDEX.bySection.changes.find((r) => r.entry.path === "notes/new.txt")?.kind,
    ).toBe("untracked");
  });

  it("precomputes dir/base and lowercase search text including old_path", () => {
    const renamed = INDEX.bySection.staged.find((r) => r.base === "moved.ts");
    expect(renamed?.dir).toBe("");
    expect(renamed?.search).toBe("moved.ts before.ts");
    expect(INDEX.bySection.staged[0]?.search).toBe("src/staged.ts");
  });

  it("empty needle returns every (non-empty) section in order", () => {
    const sections = filterSections(INDEX, "");
    // No ignored rows in this fixture, so the Ignored section is skipped.
    expect(sections.map((s) => s.id)).toEqual(["staged", "changes"]);
    expect(sections[0]?.rows).toHaveLength(3); // Staged Changes
  });

  it("indexes ignored and typechanged entries into their sections", () => {
    const idx = buildStatusIndex([
      entry("node_modules/", UNMODIFIED, "ignored"),
      entry("link-wt.ts", UNMODIFIED, "typechanged"),
      entry("link-idx.ts", "typechanged", UNMODIFIED),
    ]);
    expect(idx.bySection.ignored).toHaveLength(1);
    expect(idx.bySection.ignored[0]?.kind).toBe("ignored");
    expect(idx.bySection.changes[0]?.kind).toBe("typechanged");
    expect(idx.bySection.staged[0]?.kind).toBe("typechanged");
    const sections = filterSections(idx, "");
    expect(sections.map((s) => s.id)).toEqual([
      "staged",
      "changes",
      "ignored",
    ]);
    expect(sections[2]?.label).toBe("Ignored");
  });

  it("filtering is case-insensitive over path and old_path", () => {
    expect(
      filterSections(INDEX, "SRC/").map((s) => s.rows.map((r) => r.base)),
    ).toEqual([["staged.ts", "both.ts"], ["both.ts", "dirty.ts"]]);
    // Rename matching finds the NEW path and the OLD path alike.
    expect(filterSections(INDEX, "before.ts")[0]?.rows[0]?.entry.path).toBe(
      "moved.ts",
    );
  });

  it("a needle with no hits yields no sections", () => {
    expect(filterSections(INDEX, "zzz-nope")).toEqual([]);
  });

  it("two-argument calls stay the historical substring behaviour", () => {
    // Default options: substring, index order, all-rows for empty needle.
    const sections = filterSections(INDEX, "");
    expect(sections[0]?.rows).toBe(INDEX.bySection.staged);
    expect(
      filterSections(INDEX, "src/").map((s) => s.rows.map((r) => r.base)),
    ).toEqual([["staged.ts", "both.ts"], ["both.ts", "dirty.ts"]]);
  });
});

describe("fuzzyScore", () => {
  it("returns null when the needle is not a subsequence", () => {
    expect(fuzzyScore("abc", "ad")).toBeNull();
    expect(fuzzyScore("src/lib/a.ts", "zz")).toBeNull();
  });

  it("scores an empty needle as 0", () => {
    expect(fuzzyScore("abc", "")).toBe(0);
  });

  it("ranks verbatim/consecutive matches above scattered ones", () => {
    expect(fuzzyScore("ab.ts", "ab")!).toBeGreaterThan(
      fuzzyScore("axxb.ts", "ab")!,
    );
  });

  it("rewards word-boundary matches over mid-word ones", () => {
    expect(fuzzyScore("a/lib.ts", "lib")!).toBeGreaterThan(
      fuzzyScore("alib.ts", "lib")!,
    );
  });

  it("matches scattered path needles (the fuzzy-filter use case)", () => {
    expect(fuzzyScore("src/components/statuspanel.svelte", "scp")).not.toBeNull();
    expect(fuzzyScore("src/components/statuspanel.svelte", "spl")).not.toBeNull();
  });
});

describe("filterSectionsDetailed: modes", () => {
  const INDEX = buildStatusIndex([
    entry("axxb.ts", UNMODIFIED, "modified"),
    entry("ab.ts", UNMODIFIED, "modified"),
    entry("src/nested.ts", UNMODIFIED, "modified"),
  ]);

  it("fuzzy mode ranks the best match first within a section", () => {
    const { sections, error } = filterSectionsDetailed(INDEX, "ab", {
      mode: "fuzzy",
    });
    expect(error).toBeNull();
    expect(sections).toHaveLength(1);
    expect(sections[0]?.rows.map((r) => r.base)).toEqual(["ab.ts", "axxb.ts"]);
  });

  it("fuzzy mode still gates on subsequence (no substring false hits)", () => {
    const { sections } = filterSectionsDetailed(INDEX, "azb", {
      mode: "fuzzy",
    });
    expect(sections).toEqual([]);
  });

  it("substring mode keeps index order (no ranking)", () => {
    const { sections } = filterSectionsDetailed(INDEX, "b.ts", {
      mode: "substring",
    });
    expect(sections[0]?.rows.map((r) => r.base)).toEqual(["axxb.ts", "ab.ts"]);
  });

  it("regex mode matches case-insensitively over path + old_path", () => {
    const idx = buildStatusIndex([
      entry("SRC/One.ts", UNMODIFIED, "modified"),
      entry("other.ts", UNMODIFIED, "modified", "before.ts"),
    ]);
    const hit = filterSectionsDetailed(idx, "^src/", { mode: "regex" });
    expect(hit.error).toBeNull();
    expect(hit.sections[0]?.rows.map((r) => r.base)).toEqual(["One.ts"]);
    const oldHit = filterSectionsDetailed(idx, "BEFORE", { mode: "regex" });
    expect(oldHit.sections[0]?.rows.map((r) => r.base)).toEqual(["other.ts"]);
  });

  it("an invalid regex reports an error and no sections (never throws)", () => {
    const { sections, error } = filterSectionsDetailed(INDEX, "(", {
      mode: "regex",
    });
    expect(sections).toEqual([]);
    expect(error).toContain("Invalid regex");
    // The plain helper collapses to the same empty result.
    expect(filterSections(INDEX, "(", { mode: "regex" })).toEqual([]);
  });

  it("an empty needle with a regex mode is the identity (no compile)", () => {
    const { sections, error } = filterSectionsDetailed(INDEX, "", {
      mode: "regex",
    });
    expect(error).toBeNull();
    expect(sections[0]?.rows).toBe(INDEX.bySection.changes);
  });
});

describe("filterSectionsDetailed: kind chips", () => {
  // One entry per chip situation; `both.ts` changes on both sides.
  const INDEX = buildStatusIndex([
    entry("added.ts", UNMODIFIED, "added"),
    entry("both.ts", "added", "modified"),
    entry("deleted.ts", UNMODIFIED, "deleted"),
    entry("moved.ts", "renamed", UNMODIFIED, "before.ts"),
    entry("copied.ts", UNMODIFIED, "copied"),
    entry("typed.ts", UNMODIFIED, "typechanged"),
    entry("fresh.ts", UNMODIFIED, "untracked"),
    entry("clash.ts", "conflicted", "modified"),
  ]);

  function pathsFor(kinds: Parameters<typeof filterSections>[2]): string[] {
    const { sections, error } = filterSectionsDetailed(INDEX, "", kinds);
    expect(error).toBeNull();
    const paths = new Set<string>();
    for (const s of sections) for (const r of s.rows) paths.add(r.entry.path);
    return [...paths].sort();
  }

  it("matches a chip on either status side (index or worktree)", () => {
    // both.ts carries added (index) + modified (worktree): both chips hit it.
    expect(pathsFor({ kinds: ["added"] })).toEqual(["added.ts", "both.ts"]);
    expect(pathsFor({ kinds: ["modified"] })).toEqual([
      "both.ts",
      "clash.ts",
      "typed.ts",
    ]);
  });

  it("copied rides the Renamed chip; typechanged rides Modified", () => {
    expect(pathsFor({ kinds: ["renamed"] })).toEqual(["copied.ts", "moved.ts"]);
    expect(pathsFor({ kinds: ["modified"] })).toContain("typed.ts");
  });

  it("untracked and conflicted chips select their kinds", () => {
    expect(pathsFor({ kinds: ["untracked"] })).toEqual(["fresh.ts"]);
    expect(pathsFor({ kinds: ["conflicted"] })).toEqual(["clash.ts"]);
    expect(pathsFor({ kinds: ["deleted"] })).toEqual(["deleted.ts"]);
  });

  it("multiple chips union; empty chips (or none) keep everything", () => {
    expect(pathsFor({ kinds: ["added", "deleted"] })).toEqual([
      "added.ts",
      "both.ts",
      "deleted.ts",
    ]);
    expect(pathsFor({ kinds: [] })).toHaveLength(8);
    expect(pathsFor(undefined)).toHaveLength(8);
  });

  it("kinds compose with the needle and accept a Set", () => {
    const { sections } = filterSectionsDetailed(INDEX, "both", {
      kinds: new Set(["deleted"]),
    });
    expect(sections).toEqual([]);
    const hit = filterSectionsDetailed(INDEX, "both", {
      kinds: new Set(["added" as const]),
    });
    expect(hit.sections.length).toBeGreaterThan(0);
  });

  it("entryMatchesKindFilter checks both sides with normalization", () => {
    const both = entry("x.ts", "copied", "typechanged");
    expect(entryMatchesKindFilter(both, new Set(["renamed"]))).toBe(true);
    expect(entryMatchesKindFilter(both, new Set(["modified"]))).toBe(true);
    expect(entryMatchesKindFilter(both, new Set(["added"]))).toBe(false);
    expect(entryMatchesKindFilter(both, new Set())).toBe(true);
    expect(
      entryMatchesKindFilter(entry("y.ts", "ignored", "ignored"), new Set(["added"])),
    ).toBe(false);
  });
});

describe("sortStatusRows / statusKindRank", () => {
  function rowsOf(entries: StatusEntry[]) {
    return buildStatusIndex(entries).rows;
  }

  it("statusKindRank follows added/deleted/modified/renamed/untracked/conflicted", () => {
    expect(statusKindRank("added")).toBe(0);
    expect(statusKindRank("deleted")).toBe(1);
    expect(statusKindRank("modified")).toBe(2);
    expect(statusKindRank("typechanged")).toBe(2);
    expect(statusKindRank("renamed")).toBe(3);
    expect(statusKindRank("copied")).toBe(3);
    expect(statusKindRank("untracked")).toBe(4);
    expect(statusKindRank("conflicted")).toBe(5);
    expect(statusKindRank("ignored")).toBe(6);
    expect(statusKindRank("unmodified")).toBe(6);
  });

  it("path sort is full-path codepoint order, input untouched", () => {
    const rows = rowsOf([
      entry("b.ts", UNMODIFIED, "modified"),
      entry("A.ts", UNMODIFIED, "modified"),
      entry("a.ts", UNMODIFIED, "modified"),
    ]);
    const sorted = sortStatusRows(rows, "path");
    expect(sorted.map((r) => r.base)).toEqual(["A.ts", "a.ts", "b.ts"]);
    expect(rows.map((r) => r.base)).toEqual(["b.ts", "A.ts", "a.ts"]);
  });

  it("name sort is natural basename order across dirs", () => {
    const rows = rowsOf([
      entry("x/file10.ts", UNMODIFIED, "modified"),
      entry("y/file2.ts", UNMODIFIED, "modified"),
      entry("z/file1.ts", UNMODIFIED, "modified"),
    ]);
    expect(sortStatusRows(rows, "name").map((r) => r.entry.path)).toEqual([
      "z/file1.ts",
      "y/file2.ts",
      "x/file10.ts",
    ]);
  });

  it("status sort groups by kind rank, ties by path", () => {
    const rows = rowsOf([
      entry("u.ts", UNMODIFIED, "untracked"),
      entry("m2.ts", UNMODIFIED, "modified"),
      entry("m1.ts", UNMODIFIED, "modified"),
      entry("d.ts", UNMODIFIED, "deleted"),
      entry("a.ts", UNMODIFIED, "added"),
      entry("c.ts", "conflicted", UNMODIFIED),
      entry("r.ts", UNMODIFIED, "renamed", "old-r.ts"),
    ]);
    expect(sortStatusRows(rows, "status").map((r) => r.base)).toEqual([
      "a.ts",
      "d.ts",
      "m1.ts",
      "m2.ts",
      "r.ts",
      "u.ts",
      "c.ts",
    ]);
  });
});

describe("groupRows (folder-tree grouping)", () => {
  function summary(grouped: GroupedStatusRow[]): string[] {
    return grouped.map((g) =>
      g.type === "folder" ? `/${g.path}/(${g.fileCount})` : g.row.base,
    );
  }

  const INDEX = buildStatusIndex([
    entry("src/lib/b.ts", UNMODIFIED, "modified"),
    entry("src/lib/a.ts", UNMODIFIED, "modified"),
    entry("src/z.ts", UNMODIFIED, "modified"),
    entry("src/aaa/c.ts", UNMODIFIED, "modified"),
    entry("docs/readme.md", UNMODIFIED, "modified"),
    entry("root.ts", UNMODIFIED, "modified"),
  ]);

  it("nests folders first (alphabetical), files after subfolders, count = descendants", () => {
    const grouped = groupRows(INDEX.bySection.changes);
    expect(summary(grouped)).toEqual([
      "/docs/(1)",
      "readme.md",
      "/src/(4)",
      "/src/aaa/(1)",
      "c.ts",
      "/src/lib/(2)",
      "a.ts",
      "b.ts",
      "z.ts",
      "root.ts",
    ]);
  });

  it("assigns depths by nesting level", () => {
    const grouped = groupRows(INDEX.bySection.changes);
    const byLabel = new Map(
      grouped.map((g) => [
        g.type === "folder" ? g.path : g.row.entry.path,
        g.depth,
      ]),
    );
    expect(byLabel.get("docs")).toBe(0);
    expect(byLabel.get("docs/readme.md")).toBe(1);
    expect(byLabel.get("src")).toBe(0);
    expect(byLabel.get("src/lib")).toBe(1);
    expect(byLabel.get("src/lib/a.ts")).toBe(2);
    expect(byLabel.get("src/z.ts")).toBe(1);
    expect(byLabel.get("root.ts")).toBe(0);
  });

  it("folder rows carry section-scoped keys and the section id", () => {
    const grouped = groupRows(INDEX.bySection.changes);
    const folder = grouped.find(
      (g): g is Extract<GroupedStatusRow, { type: "folder" }> =>
        g.type === "folder" && g.path === "src/lib",
    );
    expect(folder?.key).toBe("folder:changes:src/lib");
    expect(folder?.name).toBe("lib");
    expect(folder?.section).toBe("changes");
  });

  it("a collapsed folder hides its subtree but keeps its row and count", () => {
    const grouped = groupRows(INDEX.bySection.changes, {
      collapsed: (dir) => dir === "src/lib",
    });
    expect(summary(grouped)).toEqual([
      "/docs/(1)",
      "readme.md",
      "/src/(4)",
      "/src/aaa/(1)",
      "c.ts",
      "/src/lib/(2)",
      "z.ts",
      "root.ts",
    ]);
  });

  it("collapsing a parent hides nested folders too", () => {
    const grouped = groupRows(INDEX.bySection.changes, {
      collapsed: (dir) => dir === "src",
    });
    expect(summary(grouped)).toEqual(["/docs/(1)", "readme.md", "/src/(4)", "root.ts"]);
  });

  it("groups each section independently (staged vs changes stay apart)", () => {
    const idx = buildStatusIndex([
      entry("src/both.ts", "modified", "modified"),
    ]);
    const staged = groupRows(idx.bySection.staged);
    const changes = groupRows(idx.bySection.changes);
    expect(summary(staged)).toEqual(["/src/(1)", "both.ts"]);
    expect(summary(changes)).toEqual(["/src/(1)", "both.ts"]);
    const stagedFolder = staged[0]!;
    const changesFolder = changes[0]!;
    expect(stagedFolder.type === "folder" && stagedFolder.key).toBe(
      "folder:staged:src",
    );
    expect(changesFolder.type === "folder" && changesFolder.key).toBe(
      "folder:changes:src",
    );
    // File row keys are the untouched section:path selection keys.
    const file = staged.find((g): g is Extract<GroupedStatusRow, { type: "file" }> => g.type === "file");
    expect(file?.row.key).toBe("staged:src/both.ts");
  });

  it("honours the status sort for files inside a folder", () => {
    const idx = buildStatusIndex([
      entry("src/z-added.ts", UNMODIFIED, "added"),
      entry("src/a-deleted.ts", UNMODIFIED, "deleted"),
      entry("src/m-modified.ts", UNMODIFIED, "modified"),
    ]);
    const grouped = groupRows(idx.bySection.changes, { sort: "status" });
    expect(summary(grouped)).toEqual([
      "/src/(3)",
      "z-added.ts",
      "a-deleted.ts",
      "m-modified.ts",
    ]);
    // Default (path) sort puts them alphabetical instead.
    const byPath = groupRows(idx.bySection.changes);
    expect(summary(byPath)).toEqual([
      "/src/(3)",
      "a-deleted.ts",
      "m-modified.ts",
      "z-added.ts",
    ]);
  });

  it("empty input groups to nothing; root-only files have no folders", () => {
    expect(groupRows([])).toEqual([]);
    const idx = buildStatusIndex([entry("only.ts", UNMODIFIED, "modified")]);
    expect(summary(groupRows(idx.bySection.changes))).toEqual(["only.ts"]);
  });
});

// ---------------------------------------------------------------------------
// Performance: filter 10k entries well under a frame
// ---------------------------------------------------------------------------

describe("statusModel performance", () => {
  const KINDS: ChangeKind[] = ["modified", "added", "deleted", "untracked"];

  /** 10k entries with deterministic variety (mixed dirs, some renames). */
  function entries10k(): StatusEntry[] {
    const out: StatusEntry[] = [];
    for (let i = 0; i < 10_000; i++) {
      const kind = KINDS[i % KINDS.length]!;
      const path = `src/pkg${i % 40}/mod_${i}.ts`;
      const old =
        i % 17 === 0 ? `src/pkg${i % 40}/old_${i}.ts` : null;
      if (kind === "untracked") {
        out.push(entry(path, "unmodified", "untracked", old));
      } else if (i % 5 === 0) {
        out.push(entry(path, kind, "modified", old)); // both sides changed
      } else {
        out.push(entry(path, kind, "unmodified", old));
      }
    }
    return out;
  }

  it("filters 10k entries in <16ms (loose CI bound 50ms)", () => {
    const entries = entries10k();
    const all = buildStatusIndex(entries);
    expect(all.total).toBeGreaterThan(10_000); // some entries in two sections

    const needles = ["src/pkg3/mod_", "old_", "zzz-no-match", ""];
    // Warm-up pass (JIT) so the measured runs reflect steady state.
    for (const n of needles) filterSections(all, n);

    for (const needle of needles) {
      const t0 = performance.now();
      const sections = filterSections(all, needle);
      const ms = performance.now() - t0;
      // eslint-disable-next-line no-console -- perf assertion prints the actual
      console.log(
        `[perf] filter 10k entries (${all.total} rows) needle=${JSON.stringify(needle)}: ${ms.toFixed(2)}ms`,
      );
      expect(ms).toBeLessThan(50); // loose CI bound; target is 16ms
      if (needle === "zzz-no-match") {
        expect(sections).toEqual([]);
      } else if (needle === "") {
        expect(sections.reduce((n, s) => n + s.rows.length, 0)).toBe(all.total);
      } else {
        expect(sections.length).toBeGreaterThan(0);
      }
    }
  });

  it("builds the 10k-entry index once per status change in <50ms", () => {
    // Warm up JIT, then best-of-3 to dodge CPU contention from vitest
    // workers running sibling suites in parallel (same pattern as
    // history-logic.test.ts). Single-sample timing flakes at the boundary
    // (observed 50.49ms vs 50ms bound under full-suite load).
    buildStatusIndex(entries10k());
    let best = Number.POSITIVE_INFINITY;
    let index = buildStatusIndex(entries10k());
    for (let run = 0; run < 3; run++) {
      const entries = entries10k();
      const t0 = performance.now();
      index = buildStatusIndex(entries);
      best = Math.min(best, performance.now() - t0);
    }
    // eslint-disable-next-line no-console -- perf assertion prints the actual
    console.log(`[perf] build index for 10k entries: ${best.toFixed(2)}ms (best-of-3)`);
    expect(index.total).toBeGreaterThan(10_000);
    expect(best).toBeLessThan(100); // loose CI bound; target is 50ms
  });

  it("model stays consistent with a full RepoStatus round trip", () => {
    const status: RepoStatus = {
      branch: "main",
      head: "abc123",
      detached: false,
      ahead: 1,
      behind: 2,
      merging: false,
      rebasing: false,
      sequencer: false,      bisecting: false,
      entries: entries10k().slice(0, 100),
    };
    const index = buildStatusIndex(status.entries);
    // Every entry appears in at least one section (all fixtures are changes).
    for (const e of status.entries) {
      expect(classifyEntry(e).length).toBeGreaterThan(0);
    }
    expect(index.rows.length).toBe(index.total);
  });

  it("builds prefixed index for submodule files", () => {
    const entries = [
      entry("file1.txt", "modified", "unmodified"),
      entry("file2.txt", "unmodified", "untracked"),
    ];
    const idx = buildStatusIndex(entries, "sub-a", "sub-a");
    expect(idx.total).toBe(2);
    expect(idx.rows[0]?.key).toBe("sub-a:staged:file1.txt");
    expect(idx.rows[0]?.submodulePath).toBe("sub-a");
    expect(idx.rows[1]?.key).toBe("sub-a:changes:file2.txt");
    expect(idx.rows[1]?.submodulePath).toBe("sub-a");
  });

  it("computes submoduleChangeCounts correctly", () => {
    expect(submoduleChangeCounts(null)).toEqual({ staged: 0, changes: 0, total: 0 });
    const st: RepoStatus = {
      branch: "main",
      head: "abc1234",
      detached: false,
      ahead: 0,
      behind: 0,
      merging: false,
      rebasing: false,
      sequencer: false,      bisecting: false,
      entries: [
        entry("staged.txt", "added", "unmodified"),
        entry("changes.txt", "unmodified", "modified"),
        entry("both.txt", "modified", "modified"),
        // Ignored entries never count as changes…
        entry("ignored.txt", "unmodified", "ignored"),
        // …but a typechange does, like a modification.
        entry("link.txt", "typechanged", "unmodified"),
      ],
    };
    expect(submoduleChangeCounts(st)).toEqual({ staged: 3, changes: 2, total: 5 });
  });

  it("computes submoduleBranchLabel correctly", () => {
    const info = {
      path: "libs/sub",
      name: "sub",
      url: "https://example.com/sub.git",
      head_sha: "1234567890abcdef",
      recorded_sha: "abcdef1234567890",
      initialized: true,
      status: "" as any,
    };
    expect(
      submoduleBranchLabel(info, {
        branch: "feature/test",
        head: "1234567890",
        detached: false,
        ahead: 0,
        behind: 0,
        merging: false,
        rebasing: false,
        sequencer: false,        bisecting: false,
        entries: [],
      }),
    ).toBe("feature/test");

    expect(
      submoduleBranchLabel(info, {
        branch: null,
        head: "1234567890",
        detached: true,
        ahead: 0,
        behind: 0,
        merging: false,
        rebasing: false,
        sequencer: false,        bisecting: false,
        entries: [],
      }),
    ).toBe("detached at 1234567");

    expect(submoduleBranchLabel(info, null)).toBe("1234567");
    expect(
      submoduleBranchLabel(
        { ...info, initialized: false, head_sha: null, recorded_sha: "abcdef1234567890" },
        null,
      ),
    ).toBe("not initialized");
  });

  it("fuzzy filter over the 10k index stays within budget (best-of-3 <100ms)", () => {
    const all = buildStatusIndex(entries10k());
    filterSections(all, "pk3/md1", { mode: "fuzzy" }); // warm-up
    let best = Number.POSITIVE_INFINITY;
    let hits = 0;
    for (let run = 0; run < 3; run++) {
      const t0 = performance.now();
      const sections = filterSections(all, "pk3/md1", { mode: "fuzzy" });
      best = Math.min(best, performance.now() - t0);
      hits = sections.reduce((n, s) => n + s.rows.length, 0);
    }
    // eslint-disable-next-line no-console -- perf assertion prints the actual
    console.log(`[perf] fuzzy filter 10k entries: ${best.toFixed(2)}ms (best-of-3)`);
    expect(hits).toBeGreaterThan(0);
    expect(best).toBeLessThan(100); // loose CI bound; substring budget is 50ms
  });

  it("regex + kind-chip filter over the 10k index stays within budget (best-of-3 <100ms)", () => {
    const all = buildStatusIndex(entries10k());
    // pkg3 entries are the untracked slice of the fixture cycle.
    const opts = { mode: "regex" as const, kinds: ["untracked" as const] };
    filterSections(all, "pkg3/mod_\\d+", opts); // warm-up
    let best = Number.POSITIVE_INFINITY;
    let hits = 0;
    for (let run = 0; run < 3; run++) {
      const t0 = performance.now();
      const sections = filterSections(all, "pkg3/mod_\\d+", opts);
      best = Math.min(best, performance.now() - t0);
      hits = sections.reduce((n, s) => n + s.rows.length, 0);
    }
    // eslint-disable-next-line no-console -- perf assertion prints the actual
    console.log(`[perf] regex+kind filter 10k entries: ${best.toFixed(2)}ms (best-of-3)`);
    expect(hits).toBeGreaterThan(0);
    expect(best).toBeLessThan(100);
  });

  it("groups the 10k index into a folder tree within budget (best-of-3 <100ms)", () => {
    const all = buildStatusIndex(entries10k());
    const staged = all.bySection.staged;
    groupRows(staged); // warm-up
    let best = Number.POSITIVE_INFINITY;
    let files = 0;
    let folders = 0;
    for (let run = 0; run < 3; run++) {
      const t0 = performance.now();
      const grouped = groupRows(staged);
      best = Math.min(best, performance.now() - t0);
      files = grouped.filter((g) => g.type === "file").length;
      folders = grouped.filter((g) => g.type === "folder").length;
    }
    // eslint-disable-next-line no-console -- perf assertion prints the actual
    console.log(
      `[perf] groupRows ${staged.length} rows: ${best.toFixed(2)}ms (best-of-3), ${folders} folders`,
    );
    expect(files).toBe(staged.length);
    expect(folders).toBeGreaterThan(0);
    expect(best).toBeLessThan(100); // loose CI bound; grouping is O(rows log rows)
  });
});

describe("diffScopeSides", () => {
  it("staged scope compares HEAD→index (git diff --cached)", () => {
    expect(diffScopeSides("staged")).toEqual({
      oldSide: "head",
      newSide: "index",
    });
  });

  it("unstaged scope compares index→worktree (git diff)", () => {
    expect(diffScopeSides("unstaged")).toEqual({
      oldSide: "index",
      newSide: "worktree",
    });
  });
});

describe("diffScopeForSection", () => {
  it("maps the staged section to the staged scope", () => {
    expect(diffScopeForSection("staged")).toBe("staged");
  });

  it("maps the changes section (and anything else) to the unstaged scope", () => {
    expect(diffScopeForSection("changes")).toBe("unstaged");
  });
});

describe("diffScopeForEntry", () => {
  it("opens staged-only changes at the staged scope (the unstaged side is empty)", () => {
    expect(diffScopeForEntry(entry("a.ts", "modified", UNMODIFIED))).toBe("staged");
    expect(diffScopeForEntry(entry("b.ts", "added", UNMODIFIED))).toBe("staged");
  });

  it("opens worktree changes at the unstaged scope", () => {
    expect(diffScopeForEntry(entry("a.ts", UNMODIFIED, "modified"))).toBe("unstaged");
    expect(diffScopeForEntry(entry("b.ts", UNMODIFIED, "untracked"))).toBe("unstaged");
  });

  it("opens both-side changes at the unstaged scope (its diff is non-empty)", () => {
    expect(diffScopeForEntry(entry("a.ts", "modified", "modified"))).toBe("unstaged");
  });

  it("opens a staged-only typechange at the staged scope", () => {
    expect(diffScopeForEntry(entry("a.ts", "typechanged", UNMODIFIED))).toBe(
      "staged",
    );
  });
});

describe("diffHunkActions", () => {
  it("unstaged scope stages hunks and allows discard", () => {
    expect(diffHunkActions(entry("a.ts", UNMODIFIED, "modified"), "unstaged")).toEqual({
      staging: "stage",
      discard: true,
    });
  });

  it("staged scope unstages hunks and never allows discard", () => {
    // The backend's discard engine reads index→workdir hunks, which the
    // staged (HEAD→index) view does not show.
    expect(diffHunkActions(entry("a.ts", "modified", UNMODIFIED), "staged")).toEqual({
      staging: "unstage",
      discard: false,
    });
  });

  it("a file with changes on both sides gets scope-correct actions in each view", () => {
    const both = entry("a.ts", "modified", "modified");
    expect(diffHunkActions(both, "staged")).toEqual({
      staging: "unstage",
      discard: false,
    });
    expect(diffHunkActions(both, "unstaged")).toEqual({
      staging: "stage",
      discard: true,
    });
  });

  it("untracked workdir files stage but get no hunk discard", () => {
    expect(diffHunkActions(entry("new.ts", UNMODIFIED, "untracked"), "unstaged")).toEqual({
      staging: "stage",
      discard: false,
    });
    expect(diffHunkActions(entry("new.ts", "untracked", UNMODIFIED), "unstaged")).toEqual({
      staging: "stage",
      discard: false,
    });
  });

  it("ignored entries get no hunk actions in either scope", () => {
    expect(diffHunkActions(entry("a.ts", UNMODIFIED, "ignored"), "unstaged")).toEqual({
      staging: undefined,
      discard: false,
    });
    expect(diffHunkActions(entry("a.ts", UNMODIFIED, "ignored"), "staged")).toEqual({
      staging: undefined,
      discard: false,
    });
  });

  it("conflicted entries get no hunk actions in either scope", () => {
    expect(diffHunkActions(entry("c.ts", "conflicted", "modified"), "unstaged")).toEqual({
      staging: undefined,
      discard: false,
    });
    expect(diffHunkActions(entry("c.ts", "modified", "conflicted"), "staged")).toEqual({
      staging: undefined,
      discard: false,
    });
  });
});
