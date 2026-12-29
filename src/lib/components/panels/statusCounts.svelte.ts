/**
 * Lazy per-file +/- counts for the Status panel (task 1.1).
 *
 * `repo_status` itself stays diff-free (the cheap incremental scan is a
 * load-bearing design); this store asks `repo_status_counts` for counts
 * only for the paths the panel actually renders, and caches them keyed by
 * (repoId, path, status generation):
 *
 * - `ensure(repoId, status, entries?)` is called by the Status panel for
 *   the rows in its current rendered windows (task 1.1 lazy-window rule):
 *   only those paths are queued — a full-status sweep would diff the
 *   whole tree behind a 10k-entry refresh. (No `entries` = every countable
 *   entry; tests and small callers use that.)
 *   A new status OBJECT bumps the repo's generation (in-flight fetch
 *   rounds computed against the old snapshot are discarded), but the
 *   CACHE is pruned per entry, not wholesale: counts survive for paths
 *   whose entry signature (index/worktree/old_path) is unchanged, and
 *   only changed/removed paths drop theirs and refetch. Wholesale
 *   invalidation blanked every row's ±counts on any single-file change
 *   and refilled them in batches — a visible wave down the tree on
 *   every save. A counts row can still never outlive the entry
 *   signature it was computed against.
 * - Fetching is debounced (300 ms after the last ensure) and batched at
 *   200 paths per `repo_status_counts` call (backend cap 500), oldest
 *   uncached paths first. `old_path` rides along for renames so the
 *   backend's rename pairing can see both sides of the restricted diff.
 * - Failures are swallowed (counts are decoration): a failed batch simply
 *   never lands in the cache and the next ensure retries it.
 *
 * Rows read via {@link countsFor}; {@link formatSideCounts} renders one
 * side ("+3 −1", "bin", or null while unloaded).
 */

import { SvelteMap } from "svelte/reactivity";
import { registerRepoEvictor } from "$lib/state/repoEvictors";
import { repoStatusCounts } from "$lib/ipc/client";
import type { FileCounts, RepoStatus, StatusEntry } from "$lib/ipc/types";

/** Paths per `repo_status_counts` call (backend cap: 500). */
export const STATUS_COUNTS_BATCH = 200;
/** Quiet period after the last `ensure` before fetching starts. */
export const STATUS_COUNTS_DEBOUNCE_MS = 300;

type CountsSide = "index" | "worktree";

/** Per-repo maps let a tab release its counts without walking other tabs. */
const cache = new SvelteMap<string, SvelteMap<string, FileCounts>>();
/** Last status object seen per repo (identity change triggers the per-entry prune). */
const lastStatusByRepo = new Map<string, RepoStatus>();
/** Replaced whenever a repo's status object identity changes. */
const generationByRepo = new Map<string, symbol>();
/** Debounce timer (module-wide: repos debounce independently by key). */
const timers = new Map<string, ReturnType<typeof setTimeout>>();
/** Paths queued for the next fetch round, per repo. */
const pendingByRepo = new Map<string, Set<string>>();
/** Repos with a fetch round in flight (batches serialize per repo). */
const fetchingByRepo = new Set<string>();

export function evictStatusCounts(repoId: string): void {
  clearTimeout(timers.get(repoId));
  timers.delete(repoId);
  pendingByRepo.delete(repoId);
  generationByRepo.delete(repoId);
  lastStatusByRepo.delete(repoId);
  cache.delete(repoId);
}

registerRepoEvictor(evictStatusCounts);

/** True when an entry's counts are worth asking the backend about. */
export function isCountableEntry(entry: StatusEntry): boolean {
  if (entry.index === "ignored" && entry.worktree === "ignored") return false;
  if (entry.worktree === "ignored" && entry.index === "unmodified") return false;
  if (entry.index === "conflicted" || entry.worktree === "conflicted") return false;
  return entry.index !== "unmodified" || entry.worktree !== "unmodified";
}

/**
 * The pathspec list for one batch of entries: each entry's path plus its
 * rename `old_path` (so rename pairing sees both sides), deduped.
 */
export function pathsForEntries(entries: readonly StatusEntry[]): string[] {
  const seen = new Set<string>();
  const out: string[] = [];
  for (const entry of entries) {
    if (!isCountableEntry(entry)) continue;
    for (const path of [entry.path, entry.old_path]) {
      if (path && !seen.has(path)) {
        seen.add(path);
        out.push(path);
      }
    }
  }
  return out;
}

/** Cached counts for one path (undefined until fetched for this generation). */
export function countsFor(repoId: string, path: string): FileCounts | undefined {
  return cache.get(repoId)?.get(path);
}

/**
 * Render one side of a counts row: `+A −D` for text, `bin` when the side
 * is binary (`null` counts), and `null` while unloaded or for sides that
 * never carry counts (the Ignored section).
 */
export function formatSideCounts(
  counts: FileCounts | undefined,
  side: CountsSide | "ignored",
): string | null {
  if (!counts || side === "ignored") return null;
  const additions = side === "index" ? counts.index_additions : counts.worktree_additions;
  const deletions = side === "index" ? counts.index_deletions : counts.worktree_deletions;
  if (additions === null || deletions === null) return "bin";
  return `+${additions} −${deletions}`;
}

/** Sums one side over a counts list (binary sides skipped, counted apart). */
export function sumSideCounts(
  countsList: readonly (FileCounts | undefined)[],
  side: CountsSide,
): { additions: number; deletions: number; binaries: number; loaded: number } {
  let additions = 0;
  let deletions = 0;
  let binaries = 0;
  let loaded = 0;
  for (const counts of countsList) {
    if (!counts) continue;
    loaded += 1;
    const a = side === "index" ? counts.index_additions : counts.worktree_additions;
    const d = side === "index" ? counts.index_deletions : counts.worktree_deletions;
    if (a === null || d === null) {
      binaries += 1;
      continue;
    }
    additions += a;
    deletions += d;
  }
  return { additions, deletions, binaries, loaded };
}

/** True when two entries for the same path carry identical count-relevant state. */
function sameEntrySignature(a: StatusEntry, b: StatusEntry): boolean {
  return a.index === b.index && a.worktree === b.worktree && a.old_path === b.old_path;
}

/**
 * Prunes one repo's cached counts after a status change: entries that
 * disappeared or whose signature changed lose their counts (and any
 * queued fetch for them); everything else keeps its cached counts —
 * see the module doc for why wholesale invalidation twitched. Always
 * bumps the generation so fetch rounds in flight against the previous
 * snapshot discard their results instead of caching stale rows.
 */
function pruneChangedEntries(
  repoId: string,
  prev: RepoStatus | undefined,
  next: RepoStatus,
): void {
  generationByRepo.set(repoId, Symbol());
  if (!prev) return;
  const prevEntries = Array.isArray(prev.entries) ? prev.entries : [];
  const nextEntries = Array.isArray(next.entries) ? next.entries : [];
  const nextByPath = new Map<string, StatusEntry>();
  for (const entry of nextEntries) nextByPath.set(entry.path, entry);

  const dropped = new Set<string>();
  for (const entry of prevEntries) {
    const current = nextByPath.get(entry.path);
    if (!current || !sameEntrySignature(entry, current)) {
      dropped.add(entry.path);
      if (entry.old_path) dropped.add(entry.old_path);
      if (current?.old_path) dropped.add(current.old_path);
    }
  }
  if (dropped.size === 0) return;

  const queued = pendingByRepo.get(repoId);
  for (const path of dropped) {
    cache.get(repoId)?.delete(path);
    queued?.delete(path);
  }
  if (queued?.size === 0) pendingByRepo.delete(repoId);
}

/**
 * Schedules a debounced fetch round for the repo's queued paths. Rounds
 * serialize per repo; a round that finds the generation moved (a newer
 * status arrived mid-flight) discards its results instead of caching
 * counts computed against a stale snapshot.
 */
function schedule(repoId: string): void {
  const existing = timers.get(repoId);
  if (existing) clearTimeout(existing);
  const timer = setTimeout(() => {
    timers.delete(repoId);
    void runRound(repoId);
  }, STATUS_COUNTS_DEBOUNCE_MS);
  timers.set(repoId, timer);
}

async function runRound(repoId: string): Promise<void> {
  if (fetchingByRepo.has(repoId)) {
    // A round is already in flight; re-schedule so queued paths (possibly
    // added mid-flight) still get their round afterwards.
    schedule(repoId);
    return;
  }
  const queued = Array.from(pendingByRepo.get(repoId) ?? []);
  pendingByRepo.delete(repoId);
  if (queued.length === 0) return;
  fetchingByRepo.add(repoId);
  const generation = generationByRepo.get(repoId);
  try {
    for (let i = 0; i < queued.length; i += STATUS_COUNTS_BATCH) {
      if (generationByRepo.get(repoId) !== generation) return;
      const batch = queued.slice(i, i + STATUS_COUNTS_BATCH);
      let fetched: FileCounts[];
      try {
        fetched = await repoStatusCounts(repoId, batch);
      } catch {
        // Counts are decorative; a failed batch stays uncached and the
        // next ensure (next status) retries the still-missing paths.
        continue;
      }
      // Defensive: a null/non-array resolution (e.g. an unmocked command
      // in e2e fixtures resolves null) degrades to "no counts" instead
      // of throwing mid-round as an unhandled rejection.
      const rows = Array.isArray(fetched) ? fetched : [];
      if (generationByRepo.get(repoId) !== generation) {
        return; // superseded mid-flight — discard, never cache stale rows
      }
      if (rows.length > 0) {
        let counts = cache.get(repoId);
        if (!counts) {
          counts = new SvelteMap();
          cache.set(repoId, counts);
        }
        for (const row of rows) {
          if (row && typeof row.path === "string") {
            counts.set(row.path, row);
          }
        }
      }
    }
  } finally {
    fetchingByRepo.delete(repoId);
  }
  // Paths queued while this round ran get their own debounced round.
  if (pendingByRepo.has(repoId)) schedule(repoId);
}

/**
 * Pass the visible entries directly so scrolling never searches the whole
 * snapshot. Omitting the window requests all countable entries.
 */
export function ensure(
  repoId: string,
  status: RepoStatus | null,
  entries?: readonly StatusEntry[],
): void {
  if (!repoId || !status) return;
  if (lastStatusByRepo.get(repoId) !== status) {
    const prev = lastStatusByRepo.get(repoId);
    lastStatusByRepo.set(repoId, status);
    pruneChangedEntries(repoId, prev, status);
  }
  // Defensive: mock-shaped snapshots without an entries array (e2e
  // fixtures) must never throw here (review wart: null-rows rejection).
  const window = entries ?? (Array.isArray(status.entries) ? status.entries : []);
  const queued = pendingByRepo.get(repoId) ?? new Set<string>();
  const counts = cache.get(repoId);
  const before = queued.size;
  for (const path of pathsForEntries(window)) {
    if (!counts?.has(path)) queued.add(path);
  }
  if (queued.size === before) return;
  pendingByRepo.set(repoId, queued);
  schedule(repoId);
}

/** Test hook: clears cache, generations, timers, and queues. */
export function resetStatusCountsCache(): void {
  cache.clear();
  lastStatusByRepo.clear();
  generationByRepo.clear();
  pendingByRepo.clear();
  for (const timer of timers.values()) clearTimeout(timer);
  timers.clear();
  fetchingByRepo.clear();
}
