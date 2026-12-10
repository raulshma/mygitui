import { describe, expect, it } from "vitest";
import {
  entryHasChange,
  isChangeKind,
  kindLetter,
  statusHasChanges,
} from "./changeKind";
import type { StatusEntry } from "$lib/ipc/types";

function entry(
  index: StatusEntry["index"],
  worktree: StatusEntry["worktree"],
): StatusEntry {
  return { path: "f.txt", old_path: null, index, worktree };
}

describe("isChangeKind", () => {
  it("counts every real change kind", () => {
    for (const kind of [
      "added",
      "deleted",
      "modified",
      "renamed",
      "copied",
      "typechanged",
      "untracked",
      "conflicted",
    ] as const) {
      expect(isChangeKind(kind)).toBe(true);
    }
  });

  it("never counts unmodified or ignored", () => {
    expect(isChangeKind("unmodified")).toBe(false);
    expect(isChangeKind("ignored")).toBe(false);
  });
});

describe("entryHasChange / statusHasChanges", () => {
  it("ignored-only entries are not changes", () => {
    expect(entryHasChange(entry("unmodified", "ignored"))).toBe(false);
    expect(entryHasChange(entry("ignored", "ignored"))).toBe(false);
    expect(statusHasChanges([entry("unmodified", "ignored")])).toBe(false);
    expect(statusHasChanges([])).toBe(false);
  });

  it("any real side makes the entry (and snapshot) dirty", () => {
    expect(entryHasChange(entry("modified", "ignored"))).toBe(true);
    expect(
      statusHasChanges([
        entry("unmodified", "ignored"),
        entry("unmodified", "typechanged"),
      ]),
    ).toBe(true);
  });
});

describe("kindLetter", () => {
  it("maps every kind to its badge letter", () => {
    expect(kindLetter("added")).toBe("A");
    expect(kindLetter("modified")).toBe("M");
    expect(kindLetter("deleted")).toBe("D");
    expect(kindLetter("renamed")).toBe("R");
    expect(kindLetter("copied")).toBe("C");
    expect(kindLetter("typechanged")).toBe("T");
    expect(kindLetter("untracked")).toBe("U");
    expect(kindLetter("conflicted")).toBe("!");
    expect(kindLetter("ignored")).toBe("·");
    expect(kindLetter("unmodified")).toBe("·");
  });
});
