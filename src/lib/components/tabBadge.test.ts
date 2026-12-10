/**
 * Unit tests for `tabBadge`'s changed-count folding: ignored-only entries
 * (sent by the engine for the Status panel's opt-in group) never count as
 * changes, while a `typechanged` side counts like any real change.
 */

import { describe, expect, it } from "vitest";
import type { ChangeKind, RepoStatus, StatusEntry } from "$lib/ipc/types";
import { tabBadge } from "./tabBadge";

function entry(
  path: string,
  index: ChangeKind,
  worktree: ChangeKind,
): StatusEntry {
  return { path, old_path: null, index, worktree };
}

function status(entries: StatusEntry[]): RepoStatus {
  return {
    branch: "main",
    head: "abc123",
    detached: false,
    ahead: 0,
    behind: 0,
    merging: false,
    rebasing: false,
    sequencer: false,
    bisecting: false,
    entries,
  };
}

describe("tabBadge changed count", () => {
  it("is null-safe", () => {
    expect(tabBadge(null)).toEqual({ changed: 0, ahead: 0, behind: 0 });
    expect(tabBadge(undefined)).toEqual({ changed: 0, ahead: 0, behind: 0 });
  });

  it("counts unique changed paths (a path on both sides counts once)", () => {
    expect(
      tabBadge(
        status([
          entry("a.ts", "modified", "modified"),
          entry("b.ts", "unmodified", "untracked"),
        ]),
      ).changed,
    ).toBe(2);
  });

  it("never counts ignored-only entries", () => {
    expect(
      tabBadge(
        status([
          entry("node_modules/", "unmodified", "ignored"),
          entry("debug.log", "ignored", "ignored"),
        ]),
      ).changed,
    ).toBe(0);
    expect(
      tabBadge(
        status([
          entry("node_modules/", "unmodified", "ignored"),
          entry("a.ts", "unmodified", "modified"),
        ]),
      ).changed,
    ).toBe(1);
  });

  it("counts typechanged sides as changes", () => {
    expect(
      tabBadge(status([entry("link.ts", "unmodified", "typechanged")]))
        .changed,
    ).toBe(1);
    expect(tabBadge(status([entry("link.ts", "typechanged", "unmodified")])).changed).toBe(1);
  });
});
