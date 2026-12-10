/**
 * Pure logic for the merge dialog (MergeDialog.svelte): the dirty-worktree
 * guard, the generated default merge message, and the strategy radio →
 * `MergeOptions` mapping.
 *
 * Dirty guard: merging with local changes to files the merge itself would
 * write risks clobbering them, so the dialog blocks the confirm when a dirty
 * entry's path intersects the incoming-change set (merge-base → branch tip)
 * the dialog computes up front. Entries count as DIRTY when either side
 * carries a real change; `unmodified`, `ignored` and `untracked` entries are
 * tolerated (unchanged from the original any-dirty guard). When the incoming
 * set is unknown (preflight failed or unrelated histories) the guard falls
 * back to blocking on every dirty path.
 */

import type { ChangeKind, MergeOptions, StatusEntry } from "$lib/ipc/types";

/** Status kinds a merge tolerates in the working copy. */
const CLEAN_KINDS: ReadonlySet<ChangeKind> = new Set([
  "unmodified",
  "ignored",
  "untracked",
]);

/** True when either side of the entry carries a real change (or conflict). */
export function isDirtyEntry(entry: StatusEntry): boolean {
  return !CLEAN_KINDS.has(entry.index) || !CLEAN_KINDS.has(entry.worktree);
}

/** True when ANY entry has an index- or worktree-side change (or conflict). */
export function workingCopyDirty(entries: readonly StatusEntry[]): boolean {
  return entries.some(isDirtyEntry);
}

/**
 * Paths of every dirty entry — the current path plus the previous path for
 * renames (a merge touching either name would collide with the entry).
 */
export function dirtyPaths(entries: readonly StatusEntry[]): string[] {
  const out: string[] = [];
  for (const entry of entries) {
    if (!isDirtyEntry(entry)) continue;
    out.push(entry.path);
    if (entry.old_path && entry.old_path !== entry.path) {
      out.push(entry.old_path);
    }
  }
  return out;
}

/**
 * The `touchedPathsFromDiff` counterpart on the diff side: both names of
 * every incoming file change (a rename's old name is touched too).
 */
export function touchedPathsFromDiff(
  files: readonly { path: string; old_path?: string | null }[],
): Set<string> {
  const out = new Set<string>();
  for (const file of files) {
    out.add(file.path);
    if (file.old_path) out.add(file.old_path);
  }
  return out;
}

/**
 * Dirty paths that collide with the merge's incoming-change set.
 * `touchedPaths === null` means the set is unknown: fall back to every dirty
 * path (the conservative any-dirty behavior).
 */
export function collidingDirtyPaths(
  entries: readonly StatusEntry[],
  touchedPaths: ReadonlySet<string> | null,
): string[] {
  const dirty = dirtyPaths(entries);
  if (touchedPaths === null) return dirty;
  return dirty.filter((path) => touchedPaths.has(path));
}

/** `a, b, c` — or `a, b, … and N more` past `max` (banner/toast path lists). */
export function summarizePaths(paths: readonly string[], max = 5): string {
  if (paths.length <= max) return paths.join(", ");
  return `${paths.slice(0, max).join(", ")} … and ${paths.length - max} more`;
}

/**
 * FE mirror of the backend's `merge_message` default subject: remote-tracking
 * refs get the remote wording. `isRemoteTracking` comes from
 * {@link isRemoteTrackingRef}; a plain local name is used verbatim.
 */
export function defaultMergeMessage(
  branch: string,
  isRemoteTracking: boolean,
): string {
  if (isRemoteTracking) {
    const short = branch.startsWith("refs/remotes/")
      ? branch.slice("refs/remotes/".length)
      : branch;
    return `Merge remote-tracking branch '${short}'`;
  }
  const short = branch.startsWith("refs/heads/")
    ? branch.slice("refs/heads/".length)
    : branch;
  return `Merge branch '${short}'`;
}

/**
 * Remote-tracking check for shorthand names (`origin/main`): the first path
 * segment is a configured remote. Full `refs/remotes/…` names always count.
 * (The backend resolves the ref itself; this only seeds the editable field.)
 */
export function isRemoteTrackingRef(
  branch: string,
  remoteNames: readonly string[],
): boolean {
  if (branch.startsWith("refs/remotes/")) return true;
  const slash = branch.indexOf("/");
  if (slash <= 0) return false;
  return remoteNames.includes(branch.slice(0, slash));
}

/** The dialog's mutually exclusive strategy radios. */
export type MergeStrategy = "auto" | "ff_only" | "no_ff" | "squash";

/** Form state feeding {@link buildMergeOptions}. */
export interface MergeFormState {
  strategy: MergeStrategy;
  /** The "--no-commit" checkbox (ignored for ff-only/squash strategies). */
  noCommit: boolean;
  favor: MergeOptions["favor"];
  /** Editable merge message; blank falls back to the generated default. */
  message: string;
}

/**
 * Maps the dialog form to IPC `MergeOptions`: exactly one strategy flag is
 * set; `--no-commit` only applies to real merge-commit strategies; a blank
 * (or fast-forward-only) message sends `null` so the backend generates it.
 */
export function buildMergeOptions(form: MergeFormState): MergeOptions {
  const trimmed = form.message.trim();
  return {
    no_ff: form.strategy === "no_ff",
    squash: form.strategy === "squash",
    no_commit:
      form.strategy !== "ff_only" &&
      form.strategy !== "squash" &&
      form.noCommit,
    favor: form.favor,
    ff_only: form.strategy === "ff_only",
    message:
      form.strategy === "ff_only" ? null : trimmed ? trimmed : null,
  };
}
