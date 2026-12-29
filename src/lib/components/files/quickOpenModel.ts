/**
 * Pure quick-open fuzzy model — no runes, no DOM, no IPC (unit-testable,
 * perf-gated like the other model modules; the index cache at the bottom
 * is plain module state). The tab store imports the cache eviction from
 * here so the QuickOpen dialog chunk stays out of the boot graph.
 *
 * The index is a prebuilt lowercase copy of the backend's file index
 * (built once per fetch, never per keystroke); scoring is a single-pass
 * subsequence matcher with path-boundary and basename bonuses. 50k paths
 * score in well under a frame (gated in the tests).
 */

import type { FileIndexEntry } from "$lib/ipc/types";

/** Prebuilt search index: original + lowercase copies, one array each. */
export interface PathIndex {
  /** Repository-relative paths (backend order: natural-sorted). */
  paths: string[];
  /** Same length, lowercased — the scoring input. */
  lower: string[];
  /** Same length: char index of each path's first basename character. */
  basenameStart: Int32Array;
}

/** Build the lowercase scoring index over the backend walk result. */
export function buildIndex(entries: FileIndexEntry[]): PathIndex {
  const paths: string[] = [];
  const lower: string[] = [];
  for (const entry of entries) {
    if (entry.is_dir) continue; // quick-open finds files
    paths.push(entry.path);
    lower.push(entry.path.toLowerCase());
  }
  // Basename offsets are per-path constants — precompute once instead of a
  // lastIndexOf scan per candidate per keystroke.
  const basenameStart = new Int32Array(lower.length);
  for (let i = 0; i < lower.length; i++) {
    basenameStart[i] = lower[i]!.lastIndexOf("/") + 1;
  }
  return { paths, lower, basenameStart };
}

/** Score module state: kept tiny and allocation-free per candidate. */

/** True when `code` is a path-boundary char (`/`, `.`, `_`, `-`, space). */
function isBoundaryCode(code: number): boolean {
  return (
    code === 47 /* / */ ||
    code === 46 /* . */ ||
    code === 95 /* _ */ ||
    code === 45 /* - */ ||
    code === 32 /* space */
  );
}

/**
 * Subsequence score of `query` (LOWERCASED) within `lowerPath`, or null
 * when the query isn't a subsequence. Higher = better; bonuses:
 * consecutive streaks, path-boundary matches (after `/._- `), basename
 * matches, and shorter paths win ties. `basenameStart` may be passed
 * precomputed (see {@link PathIndex.basenameStart}).
 */
export function fuzzyScore(
  query: string,
  lowerPath: string,
  basenameStart: number = lowerPath.lastIndexOf("/") + 1,
): number | null {
  if (query === "") return 0;
  if (lowerPath.length < query.length) return null; // no subsequence fits
  return scoreFrom(query, lowerPath, basenameStart, 0, 0);
}

// Greedy subsequence matching never moves an earlier hit when the query
// grows. Resume just after the last hit, where boundary is always false.
function scoreFrom(
  query: string, lowerPath: string, basenameStart: number,
  prefix: number, state: number, states?: Uint32Array, slot = 0,
): number | null {
  let qi = state ? prefix : 0;
  let next = state & 4095;
  let streak = (state >>> 12) & 63;
  let score = state >>> 18;
  if (!state) {
    const first = lowerPath.charCodeAt(0) === query.charCodeAt(0)
      ? 0
      : lowerPath.indexOf(query[0]!);
    if (first < 0) return null;
    next = first + 1;
    qi = 1;
    score = 6 + 10; // first character and path-start bonus
    if (first >= basenameStart) score += 12;
    if (first === basenameStart) score += 6;
    streak = 1;
  }
  if (next + query.length - qi > lowerPath.length) return null;
  let boundary = false;
  for (; qi < query.length && next < lowerPath.length; next++) {
    const pi = next;
    if (lowerPath.charCodeAt(pi) === query.charCodeAt(qi)) {
      streak++;
      score += 6 * streak;
      if (boundary) score += 10;
      if (pi >= basenameStart) score += 12; // basename hit
      if (pi === basenameStart) score += 6; // basename leading hit
      qi++;
      boundary = false;
    } else {
      streak = 0;
      if (isBoundaryCode(lowerPath.charCodeAt(pi))) boundary = true;
    }
  }
  if (qi < query.length) return null;
  if (states) {
    // 12 bits for the cursor, 6 for the streak, 14 for the raw score.
    // Zero requests a full rescore for paths or scores outside these bounds.
    states[slot] = next < 4096 && streak < 64 && score < 16384
      ? next | (streak << 12) | (score << 18)
      : 0;
  }
  // Shorter paths (closer to the query) rank slightly higher.
  score -= Math.floor(lowerPath.length / 8);
  return score;
}

/** One scored result. */
export interface QuickOpenHit {
  path: string;
  score: number;
}

// -- bounded top-K selection ----------------------------------------------------
//
// Instead of
// materializing all hits and fully sorting them, a fixed-size min-heap keeps
// the best `limit` under the SAME total order as the old sort (score desc,
// then shorter path, then lexicographic) and drops the rest.

/** Heap scratch (root = weakest kept hit); reused across calls (synchronous). */
const heapPaths: (string | undefined)[] = [];
const heapScores: number[] = [];
let heapLen = 0;

/** True when hit `a` ranks strictly below `b` (the old sort's total order). */
function ranksBelow(
  aPath: string,
  aScore: number,
  bPath: string,
  bScore: number,
): boolean {
  if (aScore !== bScore) return aScore < bScore;
  if (aPath.length !== bPath.length) return aPath.length > bPath.length;
  return aPath > bPath;
}

function heapSwap(i: number, j: number): void {
  const p = heapPaths[i]!;
  const s = heapScores[i]!;
  heapPaths[i] = heapPaths[j]!;
  heapScores[i] = heapScores[j]!;
  heapPaths[j] = p;
  heapScores[j] = s;
}

function heapSiftUp(i: number): void {
  while (i > 0) {
    const parent = (i - 1) >> 1;
    if (!ranksBelow(heapPaths[i]!, heapScores[i]!, heapPaths[parent]!, heapScores[parent]!)) {
      break;
    }
    heapSwap(i, parent);
    i = parent;
  }
}

function heapSiftDown(i: number): void {
  for (;;) {
    const left = 2 * i + 1;
    const right = left + 1;
    let worst = i;
    if (left < heapLen && ranksBelow(heapPaths[left]!, heapScores[left]!, heapPaths[worst]!, heapScores[worst]!)) {
      worst = left;
    }
    if (right < heapLen && ranksBelow(heapPaths[right]!, heapScores[right]!, heapPaths[worst]!, heapScores[worst]!)) {
      worst = right;
    }
    if (worst === i) return;
    heapSwap(i, worst);
    i = worst;
  }
}

/**
 * Search the index: every candidate scored, best-first, capped at
 * `limit` via a bounded top-K heap (same order as a full sort). Empty
 * query returns the natural (backend) order.
 */
export function searchPaths(
  index: PathIndex,
  query: string,
  limit = 200,
): QuickOpenHit[] {
  return rankedPaths(index, query.toLowerCase(), limit);
}

interface Candidates {
  needle: string;
  ids: Uint32Array;
  states: Uint32Array | undefined;
  count: number;
}

/** One dialog, one immutable index. Keep every match (even below the heap
 * cutoff) so a later character can promote a previously hidden path. */
export function createPathSearch(index: PathIndex, limit = 200) {
  let candidates: Candidates | undefined;
  return (query: string): QuickOpenHit[] => {
    const needle = query.toLowerCase();
    if (needle && limit > 0) {
      const n = index.paths.length;
      candidates ??= {
        needle: "", ids: new Uint32Array(n), states: undefined, count: 0,
      };
    }
    return rankedPaths(index, needle, limit, candidates);
  };
}

function rankedPaths(
  index: PathIndex,
  needle: string,
  limit: number,
  candidates?: Candidates,
): QuickOpenHit[] {
  if (needle === "") {
    const hits: QuickOpenHit[] = [];
    for (let i = 0; i < index.paths.length && i < limit; i++) {
      hits.push({ path: index.paths[i]!, score: 0 });
    }
    return hits;
  }
  if (limit <= 0) return [];
  heapLen = 0;
  const { paths, lower, basenameStart } = index;
  const previous = candidates?.needle &&
    needle.startsWith(candidates.needle)
    ? candidates
    : undefined;
  const count = previous ? previous.count : lower.length;
  const prefix = previous?.needle.length ?? 0;
  const priorStates = previous?.states;
  let states: Uint32Array | undefined;
  // Avoid a second buffer for short queries and small result sets.
  // Both arrays compact in the same order, so each state follows its id.
  if (candidates && needle.length >= 3 && count > limit) {
    states = candidates.states && candidates.states.length >= count
      ? candidates.states : new Uint32Array(count);
  }
  let matched = 0;
  for (let pos = 0; pos < count; pos++) {
    const i = count < lower.length ? previous!.ids[pos]! : pos;
    const score = scoreFrom(needle, lower[i]!, basenameStart[i]!, prefix,
      priorStates?.[pos] ?? 0, states, matched);
    if (score === null) continue;
    // Compact in place: the write cursor never passes the read cursor.
    if (candidates) candidates.ids[matched++] = i;
    const path = paths[i]!;
    if (heapLen < limit) {
      // Heap not full yet: admit and sift up.
      heapPaths[heapLen] = path;
      heapScores[heapLen] = score;
      heapLen++;
      heapSiftUp(heapLen - 1);
    } else if (ranksBelow(heapPaths[0]!, heapScores[0]!, path, score)) {
      // The current weakest kept hit loses to this one: replace the root.
      heapPaths[0] = path;
      heapScores[0] = score;
      heapSiftDown(0);
    }
  }
  if (candidates) {
    candidates.needle = needle;
    candidates.count = matched;
    candidates.states = matched > limit ? states : undefined;
  }
  // Pop weakest-first into a reversed slot: the result lands best-first in
  // the exact full-sort order.
  const hits: QuickOpenHit[] = new Array(heapLen);
  for (let i = heapLen - 1; i >= 0; i--) {
    hits[i] = { path: heapPaths[0]!, score: heapScores[0]! };
    heapLen--;
    if (heapLen > 0) {
      heapPaths[0] = heapPaths[heapLen]!;
      heapScores[0] = heapScores[heapLen]!;
      heapSiftDown(0);
    }
  }
  // Release path references so closed-repo strings don't linger in scratch.
  heapPaths.length = 0;
  heapScores.length = 0;
  return hits;
}

/** Highlight ranges (match character indexes in the ORIGINAL path) for a
 * hit, so the UI can underline the matched characters without re-matching
 * against the original-case path. */
export function matchRanges(
  query: string,
  path: string,
): Array<[number, number]> {
  const needle = query.toLowerCase();
  const lowerPath = path.toLowerCase();
  const ranges: Array<[number, number]> = [];
  let qi = 0;
  for (let pi = 0; pi < lowerPath.length && qi < needle.length; pi++) {
    if (lowerPath[pi] === needle[qi]) {
      ranges.push([pi, pi + 1]);
      qi++;
    }
  }
  return ranges;
}

/** One render token of a highlighted path. */
export interface PathToken {
  text: string;
  marked: boolean;
  separator: boolean;
}

/**
 * Path → render tokens with coalesced match / unmatched runs (the UI maps
 * marked runs to `<mark>` spans; separators are flagged for dimming). Visible
 * rows only — a dozen paths per keystroke. Coalescing contiguous unmarked (and
 * marked) characters keeps each plain segment as a single DOM node instead of
 * one node per character.
 */
export function pathTokens(path: string, query: string): PathToken[] {
  const ranges = query === "" ? [] : matchRanges(query, path);
  const tokens: PathToken[] = [];
  let ri = 0;
  let runStart = -1;
  let runMarked = false;

  for (let i = 0; i < path.length; i++) {
    while (ri < ranges.length && ranges[ri]![0] < i) ri++;
    if (path.charCodeAt(i) === 47 /* / */) {
      if (runStart >= 0) {
        tokens.push({
          text: path.slice(runStart, i),
          marked: runMarked,
          separator: false,
        });
        runStart = -1;
      }
      tokens.push({ text: "/", marked: false, separator: true });
      continue;
    }
    const isMarked = ri < ranges.length && ranges[ri]![0] === i;
    if (isMarked) ri++;
    if (runStart >= 0 && runMarked !== isMarked) {
      tokens.push({
        text: path.slice(runStart, i),
        marked: runMarked,
        separator: false,
      });
      runStart = i;
      runMarked = isMarked;
    } else if (runStart < 0) {
      runStart = i;
      runMarked = isMarked;
    }
  }
  if (runStart >= 0) {
    tokens.push({
      text: path.slice(runStart),
      marked: runMarked,
      separator: false,
    });
  }
  return tokens;
}

// -- per-repo index cache ------------------------------------------------------
//
// Module-level (not per-dialog-instance) so repeated opens hit the staleness
// window below. Lives HERE, not in QuickOpen.svelte: the tab store evicts
// on close, and importing the cache from the component dragged the whole
// dialog chunk into the boot graph (the lazy split was defeated).

const MAX_CACHED_REPOS = 3;
const indexCache = new Map<
  string,
  { index: PathIndex; fetchedAt: number }
>();

/** Caches `index` for `repoId`, evicting the oldest entries past the cap. */
export function setCachedIndex(
  repoId: string,
  index: PathIndex,
): void {
  indexCache.delete(repoId);
  indexCache.set(repoId, { index, fetchedAt: Date.now() });
  while (indexCache.size > MAX_CACHED_REPOS) {
    const oldest = indexCache.keys().next().value;
    if (oldest === undefined) break;
    indexCache.delete(oldest);
  }
}

/** The cached index for `repoId`, when fresher than `maxAgeMs`. */
export function getCachedIndex(
  repoId: string,
  maxAgeMs: number,
): PathIndex | null {
  const cached = indexCache.get(repoId);
  if (!cached || Date.now() - cached.fetchedAt >= maxAgeMs) return null;
  return cached.index;
}

/** Drops `repoId`'s cached file index (tab close — see the tab store). */
export function evictFileIndex(repoId: string): void {
  indexCache.delete(repoId);
}
