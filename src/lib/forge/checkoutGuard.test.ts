/**
 * Unit tests for the checkout-safety decision (forge/checkoutGuard.ts,
 * E2 §9.4): the popover checkout hard-refuses on a dirty worktree and the
 * panel checkout offers a stash — both read this one decision.
 */

import { describe, expect, it } from "vitest";
import type { RepoStatus, StatusEntry } from "$lib/ipc/types";
import { checkoutRefusal, dirtyChangeCount } from "./checkoutGuard";

function entry(
  path: string,
  index: StatusEntry["index"] = "modified",
  worktree: StatusEntry["worktree"] = "unmodified",
): StatusEntry {
  return {
    path,
    old_path: null,
    index,
    worktree,
  };
}

function status(patch: Partial<RepoStatus> = {}): RepoStatus {
  return {
    branch: "feat",
    head: "abc123",
    detached: false,
    ahead: 0,
    behind: 0,
    merging: false,
    rebasing: false,
    sequencer: false,
    bisecting: false,
    entries: [],
    ...patch,
  };
}

describe("checkoutRefusal", () => {
  it("allows a clean worktree and an unknown status", () => {
    expect(checkoutRefusal(status())).toBeNull();
    expect(checkoutRefusal(null)).toBeNull();
  });

  it("refuses on any change entries, with a count", () => {
    const dirty = status({
      entries: [entry("a.txt"), entry("b.txt"), entry("c.txt")],
    });
    const refusal = checkoutRefusal(dirty);
    expect(refusal).toContain("3 uncommitted changes");
    expect(checkoutRefusal(status({ entries: [entry("a.txt")] }))).toContain(
      "1 uncommitted change",
    );
  });

  it("ignores ignored-only entries but still refuses on untracked/typechanged", () => {
    // Ignored-only tree is clean for checkout purposes (ignored ≠ untracked).
    const ignoredOnly = status({
      entries: [
        entry("node_modules/", "unmodified", "ignored"),
        entry("debug.log", "ignored", "ignored"),
      ],
    });
    expect(checkoutRefusal(ignoredOnly)).toBeNull();
    expect(dirtyChangeCount(ignoredOnly)).toBe(0);

    const mixed = status({
      entries: [
        entry("node_modules/", "unmodified", "ignored"),
        entry("link.ts", "unmodified", "typechanged"),
        entry("new.ts", "unmodified", "untracked"),
      ],
    });
    expect(checkoutRefusal(mixed)).toContain("2 uncommitted changes");
    expect(dirtyChangeCount(mixed)).toBe(2);
  });

  it("refuses on in-progress operations", () => {
    expect(checkoutRefusal(status({ merging: true }))).toContain("merge");
    expect(checkoutRefusal(status({ rebasing: true }))).toContain("rebase");
    expect(checkoutRefusal(status({ sequencer: true }))).toContain(
      "cherry-pick",
    );
    expect(checkoutRefusal(status({ bisecting: true }))).toContain("bisect");
  });
});

describe("dirtyChangeCount", () => {
  it("counts distinct paths (a staged and modified file counts once)", () => {
    expect(dirtyChangeCount(null)).toBe(0);
    expect(dirtyChangeCount(status())).toBe(0);
    expect(
      dirtyChangeCount(
        status({ entries: [entry("a.txt"), entry("a.txt"), entry("b.txt")] }),
      ),
    ).toBe(2);
  });
});
