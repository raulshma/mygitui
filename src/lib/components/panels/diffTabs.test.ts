/**
 * Unit tests for the center editor's multi-diff tab algebra (diffTabs.ts):
 * upsert (open = append or refresh-in-place), neighbor activation on
 * close, active-tab resolution, the multi-path stream page filter, and
 * the per-tab file filter.
 */

import { describe, expect, it } from "vitest";
import type { ChangeKind, FileDiff, RepoStatus, StatusEntry } from "$lib/ipc/types";
import {
  activeDiffTab,
  commitLandedOn,
  diffPageForOpenPaths,
  diffSidesKey,
  diffTabSides,
  fileForDiffTab,
  neighborDiffPath,
  pinDiffTabs,
  reconcileDiffTabs,
  upsertDiffTab,
  withoutDiffTab,
  EMPTY_TREE_OID,
  type DiffTab,
} from "./diffTabs";

function entry(
  path: string,
  index: ChangeKind = "modified",
  worktree: ChangeKind = "modified",
  old_path: string | null = null,
): StatusEntry {
  return { path, old_path, index, worktree };
}

function tab(path: string, scope: DiffTab["scope"] = "unstaged"): DiffTab {
  return { entry: entry(path), scope };
}

function diff(path: string, old_path: string | null = null): FileDiff {
  return {
    path,
    old_path,
    binary: false,
    is_image: false,
    additions: 1,
    deletions: 0,
    hunks: [],
  };
}

describe("upsertDiffTab", () => {
  it("appends a new tab for an unopened path", () => {
    const tabs = upsertDiffTab([tab("a.ts")], entry("b.ts"), "staged");
    expect(tabs.map((t) => t.entry.path)).toEqual(["a.ts", "b.ts"]);
    expect(tabs[1]!.scope).toBe("staged");
  });

  it("refreshes an open tab in place (position kept, scope updated)", () => {
    const tabs = upsertDiffTab(
      [tab("a.ts"), tab("b.ts", "unstaged")],
      entry("b.ts", "added"),
      "staged",
    );
    expect(tabs.map((t) => t.entry.path)).toEqual(["a.ts", "b.ts"]);
    expect(tabs[1]!.scope).toBe("staged");
    expect(tabs[1]!.entry.index).toBe("added");
    expect(tabs[1]!.entry.worktree).toBe("modified");
  });

  it("appends to an empty list", () => {
    expect(upsertDiffTab([], entry("a.ts"), "unstaged")).toHaveLength(1);
  });

  it("does not mutate the input list", () => {
    const original = [tab("a.ts")];
    upsertDiffTab(original, entry("b.ts"), "unstaged");
    expect(original).toHaveLength(1);
  });
});

describe("neighborDiffPath", () => {
  const three = [tab("a.ts"), tab("b.ts"), tab("c.ts")];

  it("activates the right neighbor when the active tab closes", () => {
    expect(neighborDiffPath(three, "b.ts", "b.ts")).toBe("c.ts");
  });

  it("clamps to the new last tab when the active was the last", () => {
    expect(neighborDiffPath(three, "c.ts", "c.ts")).toBe("b.ts");
  });

  it("keeps the active tab when another tab closed", () => {
    expect(neighborDiffPath(three, "a.ts", "c.ts")).toBe("a.ts");
  });

  it("returns null when the last tab closed", () => {
    expect(neighborDiffPath([tab("a.ts")], "a.ts", "a.ts")).toBeNull();
  });
});

describe("withoutDiffTab", () => {
  it("removes only the target path", () => {
    const rest = withoutDiffTab([tab("a.ts"), tab("b.ts")], "a.ts");
    expect(rest.map((t) => t.entry.path)).toEqual(["b.ts"]);
  });

  it("is a no-op for an absent path", () => {
    expect(withoutDiffTab([tab("a.ts")], "x.ts")).toHaveLength(1);
  });
});

describe("activeDiffTab", () => {
  it("finds the active path", () => {
    expect(activeDiffTab([tab("a.ts"), tab("b.ts")], "b.ts")?.entry.path).toBe("b.ts");
  });

  it("falls back to the first tab (activePath drifted stale)", () => {
    expect(activeDiffTab([tab("a.ts"), tab("b.ts")], "gone.ts")?.entry.path).toBe("a.ts");
  });

  it("returns null for an empty list", () => {
    expect(activeDiffTab([], "a.ts")).toBeNull();
  });
});

describe("diffPageForOpenPaths", () => {
  it("keeps page files matching any open path", () => {
    const page = [diff("a.ts"), diff("other.ts"), diff("c.ts")];
    const kept = diffPageForOpenPaths(page, ["a.ts", "c.ts"]);
    expect(kept.map((f) => f.path)).toEqual(["a.ts", "c.ts"]);
  });

  it("matches renames by old path", () => {
    const page = [diff("new.ts", "old.ts")];
    expect(diffPageForOpenPaths(page, ["old.ts"])).toHaveLength(1);
    expect(diffPageForOpenPaths(page, ["new.ts"])).toHaveLength(1);
    expect(diffPageForOpenPaths(page, ["neither.ts"])).toHaveLength(0);
  });
});

describe("fileForDiffTab", () => {
  it("filters the streamed files down to one tab's own diff", () => {
    const files = [diff("a.ts"), diff("b.ts"), diff("renamed.ts", "a.ts")];
    expect(fileForDiffTab(files, "a.ts").map((f) => f.path)).toEqual([
      "a.ts",
      "renamed.ts",
    ]);
    expect(fileForDiffTab(files, "b.ts").map((f) => f.path)).toEqual(["b.ts"]);
  });
});

// -- Committed (pinned) diffs: the VS Code "keep the editor open" pivot ------

const scopeFor = () => "unstaged" as const;

function status(paths: StatusEntry[], head: string | null = "c0ffee"): RepoStatus {
  return {
    entries: paths,
    head,
    branch: null,
    detached: false,
    ahead: 0,
    behind: 0,
    merging: false,
    rebasing: false,
    sequencer: false,
    bisecting: false,
  } as RepoStatus;
}

describe("diffSidesKey / diffTabSides", () => {
  it("groups live tabs by scope and pinned tabs by their commit pair", () => {
    expect(diffSidesKey(tab("a.ts", "staged"))).toBe("staged");
    expect(diffSidesKey(tab("a.ts", "unstaged"))).toBe("unstaged");
    const pinned: DiffTab = { ...tab("a.ts"), pinned: { base: "p1", commit: "c1" } };
    expect(diffSidesKey(pinned)).toBe("commit:p1:c1");
  });

  it("requests a pinned tab as its commit pair and a live one as its scope", () => {
    expect(diffTabSides(tab("a.ts", "staged"))).toEqual({
      oldSide: "head",
      newSide: "index",
    });
    expect(
      diffTabSides({ ...tab("a.ts"), pinned: { base: "p1", commit: "c1" } }),
    ).toEqual({ oldSide: { commit: "p1" }, newSide: { commit: "c1" } });
  });
});

describe("reconcileDiffTabs", () => {
  it("keeps a file that left the status as a commit candidate, not a close", () => {
    // a.ts was staged and got committed; b.ts is still modified.
    const tabs = [tab("a.ts", "staged"), tab("b.ts")];
    const result = reconcileDiffTabs(tabs, status([entry("b.ts")]), scopeFor);
    expect(result.tabs).toHaveLength(2);
    expect(result.candidates.map((t) => t.entry.path)).toEqual(["a.ts"]);
  });

  it("returns a pinned tab to a live diff once its file changes again", () => {
    const pinned: DiffTab = { ...tab("a.ts", "staged"), pinned: { base: "p1", commit: "c1" } };
    const result = reconcileDiffTabs([pinned], status([entry("a.ts")]), scopeFor);
    expect(result.tabs[0]!.pinned).toBeUndefined();
    expect(result.tabs[0]!.entry).toEqual(entry("a.ts"));
    expect(result.candidates).toEqual([]);
  });

  it("keeps an already-pinned tab whose file is still absent (it is history)", () => {
    const pinned: DiffTab = { ...tab("a.ts"), pinned: { base: "p1", commit: "c1" } };
    const result = reconcileDiffTabs([pinned], status([]), scopeFor);
    expect(result.tabs).toEqual([pinned]);
    expect(result.candidates).toEqual([]);
  });

  it("refreshes a live tab's entry, matching renames by old path", () => {
    const renamed = entry("new.ts", "modified", "unmodified", "a.ts");
    const result = reconcileDiffTabs([tab("a.ts")], status([renamed]), scopeFor);
    expect(result.tabs[0]!.entry).toEqual(renamed);
    expect(result.candidates).toEqual([]);
  });

  it("keeps everything while the status is unknown", () => {
    const tabs = [tab("a.ts"), tab("b.ts")];
    expect(reconcileDiffTabs(tabs, null, scopeFor)).toEqual({ tabs, candidates: [] });
  });
});

describe("commitLandedOn", () => {
  // The SHA evidence replaces the watcher's `head_moved`: that flag is set
  // for ANY ref write (a stash included), so it cannot tell a commit from
  // a stash, and a reset or a checkout moves HEAD without committing.
  it("is true when the commit sits directly on the shown HEAD", () => {
    expect(commitLandedOn(["p1"], "p1")).toBe(true);
  });

  it("accepts a root commit only on a branch that had no commits", () => {
    expect(commitLandedOn([], null)).toBe(true);
    expect(commitLandedOn([], "p1")).toBe(false);
    expect(commitLandedOn(["p1"], null)).toBe(false);
  });

  it("is false for a stash (HEAD unchanged) and for a reset / checkout", () => {
    // Stash: HEAD still "p1", and p1's parent is not p1.
    expect(commitLandedOn(["p0"], "p1")).toBe(false);
    // Reset to an older commit: its parent is somewhere else entirely.
    expect(commitLandedOn(["c0"], "p1")).toBe(false);
    // A merge commit counts: its first parent is the HEAD it landed on.
    expect(commitLandedOn(["p1", "other"], "p1")).toBe(true);
  });
});

describe("pinDiffTabs", () => {
  const committed = tab("a.ts", "staged");

  it("pins to the first parent → commit", () => {
    const [pinned] = pinDiffTabs([committed], [committed], "c1", ["p1"]);
    expect(pinned!.pinned).toEqual({ base: "p1", commit: "c1" });
  });

  it("uses the empty tree as the base of a root commit", () => {
    const [pinned] = pinDiffTabs([committed], [committed], "c1", []);
    expect(pinned!.pinned).toEqual({ base: EMPTY_TREE_OID, commit: "c1" });
  });

  it("closes the tab when nothing at HEAD absorbed it (stash, reset, unreadable)", () => {
    expect(pinDiffTabs([committed], [committed], "c1", null)).toEqual([]);
  });

  it("leaves tabs outside the candidate set untouched", () => {
    const other = tab("b.ts");
    const result = pinDiffTabs([committed, other], [committed], "c1", ["p1"]);
    expect(result[1]).toBe(other);
  });

  it("pins only the candidates when several tabs are open", () => {
    const [a, b] = pinDiffTabs([committed, tab("b.ts")], [committed], "c1", ["p1"]);
    expect(a!.pinned).toEqual({ base: "p1", commit: "c1" });
    expect(b!.pinned).toBeUndefined();
  });
});
