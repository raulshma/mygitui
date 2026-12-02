/**
 * Stats store (Svelte 5 runes) — M7 contribution statistics.
 *
 * Caches one {@link StatsEntry} per open repo: the commit-activity buckets
 * (heatmap input) and the contributor rollups (datalist + list) fetched via
 * `$lib/ipc/client` — the only backend access route. `load(repoId, opts)`
 * re-fetches for a different author filter / window and dedupes concurrent
 * identical fetches; failures are stored as `error` (previous data kept).
 * The contributor rollups ignore the author filter, so a re-filter within
 * the same window reuses them and fetches only the activity.
 *
 * Lives in a `.svelte.ts` module because `$state` only compiles there.
 */

import { commitActivity, contributorStats } from "$lib/ipc/client";
import type { RepoId } from "$lib/ipc/types";
import type { Contributor, DayCount } from "$lib/ipc/client";
import { describeError } from "$lib/errors";
import { registerRepoEvictor } from "$lib/state/repoEvictors";
import { SvelteMap } from "svelte/reactivity";

/** Default stats window in days (~1 year, GitHub-heatmap scale). */
export const DEFAULT_MAX_DAYS = 365;

/** Cached state for one repository. */
export interface StatsEntry {
  /** Commits per local day, day ascending (heatmap input). */
  activity: DayCount[];
  /** Contributor rollups, count descending (datalist + list). */
  contributors: Contributor[];
  loading: boolean;
  error: string | null;
  /** Author filter the cached activity was fetched with (null = all). */
  author: string | null;
  /** Window in days the cached data covers. */
  maxDays: number;
}

const EMPTY: StatsEntry = {
  activity: [],
  contributors: [],
  loading: false,
  error: null,
  author: null,
  maxDays: DEFAULT_MAX_DAYS,
};

export interface LoadStatsOptions {
  /** Window in days (default {@link DEFAULT_MAX_DAYS}, min 1). */
  maxDays?: number;
  /** Author substring filter (blank/undefined = all authors). */
  author?: string | null;
}

export class StatsStore {
  /**
   * Per-repo entries in a SvelteMap: one key's signal per write (the
   * `Record` replaced wholesale before), and entries are stored raw —
   * heatmap/contributor arrays are replaced wholesale, never mutated, so
   * deep proxies only added walk cost on every render pass.
   */
  #byRepo = new SvelteMap<string, StatsEntry>();
  /** In-flight loads keyed by `repo|window|author` (dedupes repeats for current seq). */
  #inflight = new Map<string, { promise: Promise<void>; seq: number }>();
  /**
   * Window the cached CONTRIBUTORS cover per repo (set on success only —
   * `entry.maxDays` moves as soon as a load STARTS, so it cannot answer
   * "what window is the rollup actually for").
   */
  #loadedMaxDays = new Map<string, number>();
  /**
   * Latest-load sequence per repo: only the newest load may land, so rapid
   * author edits resolving out of order cannot overwrite fresh data with a
   * stale response.
   */
  #seq = new Map<string, number>();

  /** The raw entry for `repoId` (EMPTY when never loaded). */
  entry(repoId: RepoId): StatsEntry {
    return this.#byRepo.get(repoId) ?? EMPTY;
  }

  activity(repoId: RepoId): DayCount[] {
    return this.entry(repoId).activity;
  }

  contributors(repoId: RepoId): Contributor[] {
    return this.entry(repoId).contributors;
  }

  isLoading(repoId: RepoId): boolean {
    return this.entry(repoId).loading;
  }

  error(repoId: RepoId): string | null {
    return this.entry(repoId).error;
  }

  /**
   * Fetches (or joins an identical in-flight fetch of) the activity +
   * contributor rollups for `repoId`. Never throws: failures land in
   * `error` with the previous data kept. When the cached contributors
   * already cover `maxDays`, only the activity re-fetches.
   */
  load(repoId: RepoId, options: LoadStatsOptions = {}): Promise<void> {
    const maxDays = Math.max(1, Math.floor(options.maxDays ?? DEFAULT_MAX_DAYS));
    const trimmed = options.author?.trim();
    const author = trimmed ? trimmed : null;
    const key = `${repoId}|${maxDays}|${author ?? ""}`;
    const pending = this.#inflight.get(key);
    if (pending !== undefined && pending.seq === this.#seq.get(repoId)) {
      return pending.promise;
    }

    const seq = (this.#seq.get(repoId) ?? 0) + 1;
    this.#seq.set(repoId, seq);
    const reuseContributors = this.#loadedMaxDays.get(repoId) === maxDays;
    this.#set(repoId, {
      ...this.entry(repoId),
      loading: true,
      error: null,
      author,
      maxDays,
    });
    const promise = (reuseContributors
      ? // Author filters don't apply to the rollups: keep the cached ones
        // (read at RESOLUTION time — the newest seq's entry, not a snapshot
        // taken before an interleaved load) and fetch the activity only.
        commitActivity(repoId, maxDays, author).then((activity) => ({
          activity,
          contributors: this.entry(repoId).contributors,
        }))
      : Promise.all([
          commitActivity(repoId, maxDays, author),
          contributorStats(repoId, maxDays),
        ]).then(([activity, contributors]) => ({ activity, contributors }))
    )
      .then(({ activity, contributors }) => {
        // Out-of-order landing guard: a superseded load is dropped whole.
        if (this.#seq.get(repoId) !== seq) return;
        this.#set(repoId, {
          activity,
          contributors,
          loading: false,
          error: null,
          author,
          maxDays,
        });
        this.#loadedMaxDays.set(repoId, maxDays);
      })
      .catch((err: unknown) => {
        if (this.#seq.get(repoId) !== seq) return;
        const message = describeError(err);
        this.#set(repoId, {
          ...this.entry(repoId),
          loading: false,
          error: message,
        });
      })
      .finally(() => {
        if (this.#inflight.get(key)?.promise === promise) {
          this.#inflight.delete(key);
        }
      });
    this.#inflight.set(key, { promise, seq });
    return promise;
  }

  /** Drops the cache for `repoId` (repo closed). */
  clear(repoId: RepoId): void {
    // Bump (don't delete) the sequence: an in-flight load must not land
    // its stale entry into the freshly emptied repo.
    this.#seq.set(repoId, (this.#seq.get(repoId) ?? 0) + 1);
    const prefix = `${repoId}|`;
    for (const key of this.#inflight.keys()) {
      if (key.startsWith(prefix)) this.#inflight.delete(key);
    }
    this.#loadedMaxDays.delete(repoId);
    this.#byRepo.delete(repoId);
  }

  /** Drops everything (test helper). */
  clearAll(): void {
    for (const repoId of this.#seq.keys()) {
      this.#seq.set(repoId, (this.#seq.get(repoId) ?? 0) + 1);
    }
    this.#inflight.clear();
    this.#loadedMaxDays.clear();
    this.#byRepo.clear();
  }

  #set(repoId: RepoId, entry: StatsEntry): void {
    this.#byRepo.set(repoId, entry);
  }
}

/** The application-wide stats cache. */
export const statsStore = new StatsStore();

// Caches per-repo state: registers with the eviction registry so closeTab
// (the single choke point) drops the closed repo's entry.
registerRepoEvictor((repoId) => statsStore.clear(repoId));
