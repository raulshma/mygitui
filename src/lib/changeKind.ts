/**
 * Shared change-kind classification for status entries — the ONE place that
 * decides what counts as a change and which letter a kind wears. Every
 * consumer (tab badges, window title, branch-switch dirty gate, Overview
 * grouping, status-panel letters) imports from here instead of re-deriving
 * the sets locally (review finding: the scattered re-implementations each
 * had to learn about `ignored`/`typechanged` separately, and missed sites).
 *
 * Contract rule (`docs/contracts.md`, `repo_status`): consumers folding
 * entries into change counts MUST treat `ignored` as "not a change" — an
 * ignored-only tree is clean. `unmodified` likewise never counts.
 */
import type { ChangeKind, StatusEntry } from "$lib/ipc/types";

/** True when a status side counts as a real change (not unmodified/ignored). */
export function isChangeKind(kind: ChangeKind): boolean {
  return kind !== "unmodified" && kind !== "ignored";
}

/** True when either side of an entry is a real change. */
export function entryHasChange(
  entry: Pick<StatusEntry, "index" | "worktree">,
): boolean {
  return isChangeKind(entry.index) || isChangeKind(entry.worktree);
}

/** True when a status snapshot carries any real change (ignored-only = clean). */
export function statusHasChanges(
  entries: readonly Pick<StatusEntry, "index" | "worktree">[],
): boolean {
  return entries.some(entryHasChange);
}

/** One-character kind badge (`A`/`M`/`D`/`R`/`C`/`T`/`U`, `!` conflict, `·` none). */
export const KIND_LETTERS: Record<ChangeKind, string> = {
  unmodified: "·",
  added: "A",
  deleted: "D",
  modified: "M",
  renamed: "R",
  copied: "C",
  untracked: "U",
  conflicted: "!",
  ignored: "·",
  typechanged: "T",
};

/** One-character change-kind letter for a row badge. */
export function kindLetter(kind: ChangeKind): string {
  return KIND_LETTERS[kind];
}
