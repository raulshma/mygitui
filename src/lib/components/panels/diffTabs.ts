/**
 * Tab algebra for the center editor's multi-diff model (pure: no runes,
 * no DOM). The center pane holds ONE list of open working-copy diffs plus
 * the active path — same shape as the file workspace's tab strip, so the
 * interactions match too: opening an already-open path focuses its tab,
 * closing activates the neighbor, and a diff stream request covers every
 * open path with the visible one filtered out per tab.
 */

import type { DiffSide, FileDiff, RepoStatus, StatusEntry } from "$lib/ipc/types";
import { diffScopeSides, type DiffScope } from "./statusModel";

/** git's well-known empty-tree oid: the "before" side of a root commit. */
export const EMPTY_TREE_OID = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/**
 * A diff tab pinned to a commit pair. The file left the working copy's
 * status while HEAD moved under it — it was committed. VS Code keeps the
 * editor open (its `git:` sides simply re-resolve, which leaves a staged
 * diff empty once HEAD equals the index); here the tab re-targets to the
 * commit that absorbed the file, so it keeps showing the change. It is
 * history: no hunk/file actions. It returns to a live working-copy diff
 * as soon as the file changes again.
 */
export interface PinnedDiff {
  /** "Before" side: the commit's first parent (the empty tree for a root commit). */
  base: string;
  /** "After" side: the commit that absorbed the file. */
  commit: string;
}

/** One open diff: the entry plus the comparison it shows. */
export interface DiffTab {
  entry: StatusEntry;
  scope: DiffScope;
  /** Set while the tab shows a committed change rather than a working-copy one. */
  pinned?: PinnedDiff;
}

/**
 * The comparison a tab streams under — one stream answers ONE sides pair,
 * so tabs group by this key: live tabs by their scope, pinned tabs by
 * their commit pair.
 */
export function diffSidesKey(tab: Pick<DiffTab, "scope" | "pinned">): string {
  return tab.pinned
    ? `commit:${tab.pinned.base}:${tab.pinned.commit}`
    : tab.scope;
}

/** The sides a committed view is requested with: `parent → commit`. */
export function pinnedDiffSides(pinned: PinnedDiff): { oldSide: DiffSide; newSide: DiffSide } {
  return { oldSide: { commit: pinned.base }, newSide: { commit: pinned.commit } };
}

/** The sides a tab's files are requested with (see {@link diffScopeSides}). */
export function diffTabSides(tab: DiffTab): { oldSide: DiffSide; newSide: DiffSide } {
  return tab.pinned ? pinnedDiffSides(tab.pinned) : diffScopeSides(tab.scope);
}

/** The tab whose path is active, falling back to the first tab. */
export function activeDiffTab(
  tabs: readonly DiffTab[],
  activePath: string,
): DiffTab | null {
  return (
    tabs.find((t) => t.entry.path === activePath) ?? tabs[0] ?? null
  );
}

/**
 * Adds `entry` as a new tab, or refreshes it in place when a tab for the
 * path is already open (path is the tab identity — a refresh updates the
 * entry kinds and the shown scope without moving the tab).
 */
export function upsertDiffTab(
  tabs: readonly DiffTab[],
  entry: StatusEntry,
  scope: DiffScope,
): DiffTab[] {
  const at = tabs.findIndex((t) => t.entry.path === entry.path);
  if (at === -1) return [...tabs, { entry, scope }];
  const next = [...tabs];
  next[at] = { entry, scope };
  return next;
}

/** Removes the tab for `path` (no-op when absent). */
export function withoutDiffTab(
  tabs: readonly DiffTab[],
  path: string,
): DiffTab[] {
  return tabs.filter((t) => t.entry.path !== path);
}

/**
 * Neighbor activation after a close (same rule as the file workspace's
 * `closeWorkdirFile`): removing the ACTIVE tab activates its neighbor at
 * the same index (clamped to the new last), removing any other tab keeps
 * the active one, and an empty remainder has none. `removedPath` must be
 * present in `tabs`.
 */
export function neighborDiffPath(
  tabs: readonly DiffTab[],
  activePath: string,
  removedPath: string,
): string | null {
  const at = tabs.findIndex((t) => t.entry.path === removedPath);
  const remaining = tabs.filter((t) => t.entry.path !== removedPath);
  if (remaining.length === 0) return null;
  if (activePath !== removedPath) return activePath;
  return (
    remaining[Math.min(Math.max(at, 0), remaining.length - 1)]?.entry.path ??
    remaining[0]!.entry.path
  );
}

/**
 * The pages of a multi-path diff stream keep every OPEN path — one stream
 * serves all tabs, each tab filters its own files out of the result
 * (`fileForDiffTab`). Rename-tolerant like every entry lookup: a page file
 * matches by its post-rename path or its old path.
 */
export function diffPageForOpenPaths(
  page: readonly FileDiff[],
  openPaths: readonly string[],
): FileDiff[] {
  return page.filter((f) =>
    openPaths.some((p) => f.path === p || f.old_path === p),
  );
}

/** The streamed files shown by one tab (its own FileDiff list only). */
export function fileForDiffTab(
  files: readonly FileDiff[],
  path: string,
): FileDiff[] {
  return files.filter((f) => f.path === path || f.old_path === path);
}

/**
 * A committed view restored from a session: its file is clean by now, so
 * no status entry exists for it — the tab carries a neutral one (only the
 * path matters while pinned; the header labels it as committed).
 */
export function committedDiffTab(
  path: string,
  scope: DiffScope,
  pinned: PinnedDiff,
): DiffTab {
  return {
    entry: { path, old_path: null, index: "unmodified", worktree: "unmodified" },
    scope,
    pinned,
  };
}

/** What {@link reconcileDiffTabs} decided about an open-diff set. */
export interface DiffReconcile {
  /** The surviving tabs: entries refreshed, returned files back to live diffs. */
  tabs: DiffTab[];
  /**
   * Live tabs whose file left the status. `tabs` still carries them: the
   * file was either committed while open (VS Code keeps the editor on
   * that) or dropped. {@link commitLandedOn} says which, and
   * {@link pinDiffTabs} applies it.
   */
  candidates: DiffTab[];
}

/** Rename-tolerant status lookup for a tab (post-rename path or old path). */
function freshEntryFor(
  live: RepoStatus,
  tab: Pick<DiffTab, "entry">,
): StatusEntry | undefined {
  const path = tab.entry.path;
  const oldPath = tab.entry.old_path;
  return live.entries.find(
    (e) => e.path === path || e.old_path === path || (oldPath !== null && e.path === oldPath),
  );
}

/**
 * Reconciles the open diffs against the live status after a change.
 *
 * - A file still in the status refreshes its tab; a PINNED one is back to
 *   a live diff (the file changed again).
 * - A live tab whose file is gone from the status left the working copy:
 *   committed while open, or reverted / stashed / cleaned. It survives
 *   here and is reported in `candidates`; the caller settles it with
 *   {@link commitLandedOn} + {@link pinDiffTabs}.
 * - An already-pinned tab whose file is absent stays: it is history.
 *
 * `live === null` (status unknown) keeps every tab as it is.
 */
export function reconcileDiffTabs(
  tabs: readonly DiffTab[],
  live: RepoStatus | null,
  scopeFor: (entry: StatusEntry) => DiffScope,
): DiffReconcile {
  const next: DiffTab[] = [];
  const candidates: DiffTab[] = [];
  for (const tab of tabs) {
    if (live === null) {
      next.push(tab);
      continue;
    }
    const fresh = freshEntryFor(live, tab);
    if (fresh) {
      next.push(tab.pinned ? { entry: fresh, scope: scopeFor(fresh) } : { ...tab, entry: fresh });
      continue;
    }
    if (tab.pinned) {
      next.push(tab);
    } else {
      next.push(tab);
      candidates.push(tab);
    }
  }
  return { tabs: next, candidates };
}

/**
 * Whether the commit now at HEAD is the one that absorbed the open
 * changes: it landed directly on the HEAD the live diff was last shown
 * against (`liveHead`; `null` means the branch had no commits yet, so a
 * root commit qualifies). A stash leaves HEAD where it was and a reset, a
 * checkout or a rebase jumps elsewhere — none of those committed the
 * file, so its tab closes.
 */
export function commitLandedOn(
  parents: readonly string[],
  liveHead: string | null,
): boolean {
  return (parents[0] ?? null) === liveHead;
}

/**
 * Settles the {@link reconcileDiffTabs} `candidates`: with `parents` (the
 * parents of `commit`, the commit now at HEAD) they become committed
 * views of it; with `null` nothing at HEAD absorbed them (not a commit on
 * top of the shown one, or unresolvable), so they close.
 */
export function pinDiffTabs(
  tabs: readonly DiffTab[],
  candidates: readonly DiffTab[],
  commit: string,
  parents: readonly string[] | null,
): DiffTab[] {
  const targets = new Set(candidates.map((t) => t.entry.path));
  if (parents === null) return tabs.filter((t) => !targets.has(t.entry.path));
  const base = parents[0] ?? EMPTY_TREE_OID;
  return tabs.map((tab) =>
    targets.has(tab.entry.path) ? { ...tab, pinned: { base, commit } } : tab,
  );
}
