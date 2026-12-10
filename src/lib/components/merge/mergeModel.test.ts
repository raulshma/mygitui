/**
 * Unit tests for the merge dialog logic (merge/mergeModel.ts): the
 * collision-aware dirty guard, the generated default message, and the
 * strategy → MergeOptions mapping.
 */

import { describe, expect, it } from "vitest";
import type { StatusEntry } from "$lib/ipc/types";
import {
  buildMergeOptions,
  collidingDirtyPaths,
  defaultMergeMessage,
  dirtyPaths,
  isDirtyEntry,
  isRemoteTrackingRef,
  summarizePaths,
  touchedPathsFromDiff,
  workingCopyDirty,
} from "$lib/components/merge/mergeModel";

function entry(
  index: StatusEntry["index"],
  worktree: StatusEntry["index"] = "unmodified",
  path = "a.txt",
  old_path: string | null = null,
): StatusEntry {
  return { path, old_path, index, worktree };
}

describe("workingCopyDirty", () => {
  it("tolerates unmodified / ignored / untracked entries on both sides", () => {
    expect(workingCopyDirty([])).toBe(false);
    expect(workingCopyDirty([entry("unmodified")])).toBe(false);
    expect(workingCopyDirty([entry("untracked", "untracked")])).toBe(false);
    expect(workingCopyDirty([entry("ignored", "ignored")])).toBe(false);
  });

  it("is dirty when the index side carries a change", () => {
    expect(workingCopyDirty([entry("modified")])).toBe(true);
    expect(workingCopyDirty([entry("added")])).toBe(true);
    expect(workingCopyDirty([entry("deleted")])).toBe(true);
    expect(workingCopyDirty([entry("renamed")])).toBe(true);
    expect(workingCopyDirty([entry("copied")])).toBe(true);
  });

  it("is dirty when the worktree side carries a change", () => {
    expect(workingCopyDirty([entry("unmodified", "modified")])).toBe(true);
    expect(workingCopyDirty([entry("unmodified", "deleted")])).toBe(true);
  });

  it("treats conflicts as dirty", () => {
    expect(workingCopyDirty([entry("conflicted", "conflicted")])).toBe(true);
  });

  it("scans every entry", () => {
    expect(
      workingCopyDirty([entry("unmodified"), entry("unmodified", "modified")]),
    ).toBe(true);
    expect(
      workingCopyDirty([entry("unmodified"), entry("unmodified")]),
    ).toBe(false);
  });
});

describe("dirtyPaths / collidingDirtyPaths", () => {
  it("collects current + previous paths of dirty entries only", () => {
    expect(isDirtyEntry(entry("untracked", "untracked"))).toBe(false);
    expect(
      dirtyPaths([
        entry("unmodified", "modified", "local.txt"),
        entry("untracked", "untracked", "scratch.txt"),
        entry("renamed", "unmodified", "new.txt", "old.txt"),
      ]),
    ).toEqual(["local.txt", "new.txt", "old.txt"]);
  });

  it("blocks only when a dirty path intersects the incoming set", () => {
    const entries = [
      entry("unmodified", "modified", "local.txt"),
      entry("modified", "unmodified", "incoming.txt"),
    ];
    expect(
      collidingDirtyPaths(entries, new Set(["incoming.txt", "feature.txt"])),
    ).toEqual(["incoming.txt"]);
    expect(collidingDirtyPaths(entries, new Set(["feature.txt"]))).toEqual(
      [],
    );
    expect(collidingDirtyPaths(entries, new Set())).toEqual([]);
  });

  it("falls back to every dirty path when the incoming set is unknown", () => {
    const entries = [
      entry("unmodified", "modified", "local.txt"),
      entry("untracked", "untracked", "scratch.txt"),
    ];
    expect(collidingDirtyPaths(entries, null)).toEqual(["local.txt"]);
  });

  it("treats a rename's old path as colliding", () => {
    const entries = [entry("renamed", "unmodified", "new.txt", "old.txt")];
    expect(collidingDirtyPaths(entries, new Set(["old.txt"]))).toEqual([
      "old.txt",
    ]);
  });

  it("builds the touched set from both diff names", () => {
    expect(
      touchedPathsFromDiff([
        { path: "b.txt", old_path: "a.txt" },
        { path: "c.txt", old_path: null },
      ]),
    ).toEqual(new Set(["a.txt", "b.txt", "c.txt"]));
  });

  it("summarizes long path lists", () => {
    expect(summarizePaths(["a.txt", "b.txt"])).toBe("a.txt, b.txt");
    expect(summarizePaths(["a", "b", "c", "d"], 2)).toBe("a, b … and 2 more");
  });
});

describe("defaultMergeMessage / isRemoteTrackingRef", () => {
  it("mirrors the backend generated subjects", () => {
    expect(defaultMergeMessage("feature", false)).toBe(
      "Merge branch 'feature'",
    );
    expect(defaultMergeMessage("refs/heads/feature-x", false)).toBe(
      "Merge branch 'feature-x'",
    );
    expect(defaultMergeMessage("origin/main", true)).toBe(
      "Merge remote-tracking branch 'origin/main'",
    );
    expect(defaultMergeMessage("refs/remotes/origin/main", true)).toBe(
      "Merge remote-tracking branch 'origin/main'",
    );
  });

  it("detects remote-tracking shorthands via configured remote names", () => {
    expect(isRemoteTrackingRef("refs/remotes/origin/main", [])).toBe(true);
    expect(isRemoteTrackingRef("origin/main", ["origin", "upstream"])).toBe(
      true,
    );
    expect(isRemoteTrackingRef("feature/login", ["origin"])).toBe(false);
    expect(isRemoteTrackingRef("main", ["origin"])).toBe(false);
  });
});

describe("buildMergeOptions", () => {
  const base = { noCommit: false, favor: "none" as const, message: "" };

  it("maps the auto strategy to plain defaults with generated message", () => {
    expect(buildMergeOptions({ ...base, strategy: "auto" })).toEqual({
      no_ff: false,
      squash: false,
      no_commit: false,
      favor: "none",
      ff_only: false,
      message: null,
    });
  });

  it("maps ff-only and drops the message + no-commit", () => {
    expect(
      buildMergeOptions({
        strategy: "ff_only",
        noCommit: true,
        favor: "ours",
        message: "unused",
      }),
    ).toEqual({
      no_ff: false,
      squash: false,
      no_commit: false,
      favor: "ours",
      ff_only: true,
      message: null,
    });
  });

  it("maps --no-ff with the trimmed edited message", () => {
    expect(
      buildMergeOptions({
        strategy: "no_ff",
        noCommit: true,
        favor: "theirs",
        message: "  Merge feature (edited)  ",
      }),
    ).toEqual({
      no_ff: true,
      squash: false,
      no_commit: true,
      favor: "theirs",
      ff_only: false,
      message: "Merge feature (edited)",
    });
  });

  it("maps squash, forces no_commit off, blank message → null", () => {
    expect(
      buildMergeOptions({
        strategy: "squash",
        noCommit: true,
        favor: "none",
        message: "   ",
      }),
    ).toEqual({
      no_ff: false,
      squash: true,
      no_commit: false,
      favor: "none",
      ff_only: false,
      message: null,
    });
  });
});
