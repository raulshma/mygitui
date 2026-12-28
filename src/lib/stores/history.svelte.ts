/**
 * History store (Svelte 5 runes) — owns the streamed commit log for one
 * repository view: pages, the flattened/derived commit+row cache, filter
 * state, loading/generation/error flags and the repo-changed restart.
 *
 * Lives in a `.svelte.ts` module because `$state` only compiles there.
 * `HistoryView` creates one instance per mounted view (one per repo tab) and
 * calls `start(repoId, { root })` in an `$effect` / `destroy()` in its
 * cleanup. All backend access goes through `$lib/ipc/client` (mocked with
 * `vi.mock` in tests). Pure helpers (dedupe/flatten, filter serialization,
 * restored-selection resolution) live in `./history-logic` and are tested
 * there.
 *
 * Restore ordering: when started with a worktree `root`, `start()` applies
 * the persisted per-root filter (`./historyPrefs`) BEFORE opening the
 * stream, so the first `repo_log_stream` already carries it. The invariant
 * used to live in HistoryView effect-creation order; it is plain code order
 * inside `start()` now.
 *
 * Streaming model: the backend pushes `LogPage`s of up to 500 commits over
 * one channel until the log is exhausted; a new `repo_log_stream` for the
 * same CONSUMER cancels that consumer's previous stream server-side (each
 * view passes its own `consumerId` — history, file-history, popouts — so
 * concurrent views never supersede each other), so "cancel" here means
 * invalidating stale callbacks (generation tokens) rather than an IPC call.
 * Exhaustion is proven by the final `next_cursor: null` PAGE, which settles
 * the store on acceptance: Tauri delivers channel payloads over 8 KB via an
 * async fetch round-trip, so the command promise can resolve while the last
 * pages are still in flight. A resolve without the exhaustion page arms a
 * grace check; a walk the backend ends early (truncated, cancelled, repo
 * closed) delivers nothing more, the grace fires, and a debounced restart
 * follows (see `#beginStream` / `#armGrace`).
 * Arriving pages land in a pending buffer and are released to the UI in
 * chunks of {@link RELEASE_CHUNK_COMMITS} commits — `loadMore()` (wired to
 * GraphCanvas `onReachEnd`) releases the next chunk, which keeps huge repos
 * from handing the canvas/DOM list the entire history at once.
 */

import { untrack } from "svelte";
import { streamLog } from "$lib/ipc/client";
import { isSignificant, onRepoChange } from "$lib/events/repoEvents";
import type { LogPage, RepoId } from "$lib/ipc/types";
import { loadHistoryPrefs } from "./historyPrefs";
import {
  createOfflineCacheFromPrefs,
  OfflineCache,
} from "$lib/offline/cache";
import {
  EMPTY_FILTER,
  LogIndex,
  resolveRestoredSelection as classifyRestoredSelection,
  toLogFilter,
  type FlatLog,
  type HistoryFilterFields,
  type RestoredSelection,
} from "./history-logic";
import { describeError } from "$lib/errors";
import { appSettings } from "$lib/state/appSettings.svelte";

/** Debounce for filter edits before the stream restarts (ms). */
export const FILTER_DEBOUNCE_MS = 200;

/**
 * Grace window between the stream promise resolving and a missing
 * exhaustion page counting as a truncation. Tauri delivers channel
 * payloads over 8 KB through an async fetch round-trip, so the command
 * routinely resolves while the last page(s) are still in flight — without
 * the grace window every multi-page walk reads as an abort and restarts
 * forever (the eternal "Streaming…" loop).
 */
const RESOLVE_GRACE_MS = 250;

/** How many commits each release window hands to the UI at once. */
export const RELEASE_CHUNK_COMMITS = 1_000;

function errorMessage(err: unknown): string {
  return describeError(err);
}

/**
 * Offline-cache bounds for a cached history walk (M6, Q18/Q63): only a
 * COMPLETED walk is cached, capped so a huge log cannot fill the device —
 * at most 10 pages / 5000 commits, 7-day TTL (the cache layer also purges
 * expired entries on read).
 */
const OFFLINE_LOG_TTL_MS = 7 * 24 * 60 * 60 * 1000;
const OFFLINE_LOG_MAX_PAGES = 10;
const OFFLINE_LOG_MAX_COMMITS = 5000;

/** Deterministic JSON (sorted object keys) for cache keys. */
function stableStringify(value: unknown): string {
  if (value === null || typeof value !== "object") {
    return JSON.stringify(value) ?? "null";
  }
  if (Array.isArray(value)) {
    return `[${value.map(stableStringify).join(",")}]`;
  }
  const entries = Object.entries(value as Record<string, unknown>)
    .filter(([, v]) => v !== undefined)
    .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
  return `{${entries
    .map(([k, v]) => `${JSON.stringify(k)}:${stableStringify(v)}`)
    .join(",")}}`;
}

export class HistoryStore {
  /**
   * Released `LogPage`s — the source GraphCanvas renders from.
   *
   * `$state.raw` on both log fields: a 250k-commit log would otherwise be
   * deep-proxied, and the canvas paint loop reads `row.lane` / `edge.from`
   * through those proxies every scroll frame, re-collecting thousands of
   * dependencies per frame. Reactivity is carried by the wholesale
   * reassignment in `#release()` (and the resets), never by inner mutation,
   * so raw arrays signal readers exactly the same way.
   */
  pages: LogPage[] = $state.raw([]);
  /**
   * Flattened commits + index-aligned graph rows (derived cache). Replaced by
   * a fresh wrapper object per release so rune readers re-run; the inner
   * arrays are reused (appended in place — never reflattened from scratch).
   */
  flat: FlatLog = $state.raw({ commits: [], rows: [] });
  /** Filter-bar state (typed strings; serialized via `toLogFilter`). */
  filter: HistoryFilterFields = $state({ ...EMPTY_FILTER });
  /** True from stream start until the exhaustion page lands (or an error). */
  loading = $state(false);
  /** Latest backend generation accepted from a page (bumps on repo change). */
  generation = $state(0);
  /** Last stream failure message, if any. */
  error: string | null = $state(null);
  /**
   * Timestamp of the cached walk currently being shown because the Host
   * was unreachable (M6 offline cache), or null when showing live data.
   * The view badges this as stale — cached content is never presented as
   * current.
   */
  offlineStaleAt: number | null = $state(null);
  /** Pages buffered but not yet released to `pages`/`flat`. */
  pendingCount = $state(0);
  /**
   * Bumps whenever the stream restarts (filter edit, external ref move,
   * manual refresh). Views keep row-index state (multi-selection, anchors):
   * indices only identify commits within one stream, so they must re-check
   * this before acting.
   */
  restartEpoch = $state(0);

  /**
   * The flattened commit+row cache. Reassigned (not reset in place) on
   * stream restarts: the fresh walk appends into a brand-new LogIndex while
   * the rendered `#flat` snapshot keeps the old instance's arrays — an O(1)
   * detach instead of copying 50k+ commits/rows per restart. (LogIndex's
   * own reset-in-place identity contract is pinned in history-logic tests.)
   */
  #index = new LogIndex();
  /**
   * The NEXT walk's index, built while the previous log stays rendered
   * (`#staleRender`). Swapped into `#index` atomically at the fresh
   * walk's first accepted page (`#onPage`), so `indexOfSha`/`count`
   * keep answering for the rows actually on screen during the gap —
   * replacing `#index` at restart time made the rendered selection
   * resolve to -1 (highlight/aria flash-off) until the swap landed.
   */
  #nextIndex: LogIndex | null = null;
  /** Rename-following walk (file-history mode). */
  readonly #follow: boolean;
  /** Injected offline cache (tests); null = build from prefs per walk. */
  readonly #injectedCache: OfflineCache | null;
  /**
   * Backend stream-slot id for this store's `repo_log_stream` (per-consumer
   * slots per kind: a same-consumer replacement cancels only this store's
   * walk, and concurrent views of the same repo keep theirs).
   */
  readonly #consumerId: string;
  /** Buffered pages awaiting release; consumed from `#pendingHead` on. */
  #pending: LogPage[] = [];
  /**
   * Head cursor into `#pending`: released pages are skipped, not shifted —
   * `Array#shift` moved every remaining page per release in a big buffer.
   */
  #pendingHead = 0;
  #releasedCommits = 0;
  #releaseCap = RELEASE_CHUNK_COMMITS;
  #repoId: RepoId | null = null;
  #root: string | undefined = undefined;
  #started = false;
  #token = 0;
  #acceptedGen = 0;
  /** True once the current stream's first page re-based the gate (see `#beginStream`). */
  #genSynced = false;
  /**
   * True between a restart and the new walk's first accepted page: the
   * previous log stays rendered (#pages/#flat hold a detached snapshot) so
   * a restart never blanks the list. Cleared in #onPage when the fresh
   * walk's first page swaps everything atomically.
   */
  #staleRender = false;
  /**
   * `next_cursor` of the most recently ACCEPTED page — recorded in
   * `#onPage` after the staleness gates, so release chunking never
   * affects it (a page can sit unreleased in `#pending` and still prove
   * the walk continued). `undefined` = no page accepted this stream.
   * Backend contract: only a walk that ran to exhaustion emits a final
   * `next_cursor: null` page (even for an empty repo), so `null` is the ONE
   * value meaning "complete" — it settles the store on acceptance, since
   * the page can arrive after the command promise resolves. A resolve
   * without it only arms the grace check (see `#armGrace`).
   */
  #acceptedCursor: string | null | undefined = undefined;
  #debounceTimer: ReturnType<typeof setTimeout> | null = null;
  /** Pending "did the exhaustion page land?" check after a resolve. */
  #graceTimer: ReturnType<typeof setTimeout> | null = null;
  #unregisterWatcher: (() => void) | null = null;

  /**
   * `opts.follow` marks a file-history store: the walk follows the path in
   * `filter.path` through renames (backend `LogFilter.follow`).
   * `opts.consumerId` names the backend stream slot (default "default");
   * each view of the same repo must pass a distinct one so concurrent
   * walks do not cancel each other.
   */
  constructor(
    opts: {
      follow?: boolean;
      consumerId?: string;
      /** Offline-cache override (tests); default follows the pref. */
      offlineCache?: OfflineCache;
    } = {},
  ) {
    this.#follow = opts.follow ?? false;
    this.#consumerId = opts.consumerId ?? "default";
    this.#injectedCache = opts.offlineCache ?? null;
  }

  /** Repo this store is bound to, or null before `start`/after `destroy`. */
  get repoId(): RepoId | null {
    return this.#repoId;
  }

  /** Pages buffered but not yet released to `pages`/`flat`. */
  get #bufferedPages(): number {
    return this.#pending.length - this.#pendingHead;
  }

  /** Whether buffered pages remain that `loadMore()` can release. */
  get hasMore(): boolean {
    return this.pendingCount > 0;
  }

  /** Total flattened commits currently released to the UI. */
  get count(): number {
    return this.#index.size;
  }

  /**
   * True between a restart and the new walk's first accepted page,
   * while the previous log stays rendered (`#staleRender`). Views read
   * this in their restart effect to keep scroll positions and render
   * windows intact instead of resetting them for a swap that the
   * store will land atomically.
   */
  get stale(): boolean {
    return this.#staleRender;
  }

  /** Index of a sha in the flattened list, or -1 (e.g. parent beyond window). */
  indexOfSha(sha: string): number {
    return this.#index.indexOf(sha);
  }

  /**
   * Starts (or re-targets) the stream for `repoId`. Idempotent for the same
   * repo; switching repos resets everything and restarts. Also subscribes the
   * repo-changed watcher that restarts the stream when the backend bumps its
   * generation.
   *
   * `opts.root` (the worktree root — the persistence identity) turns on
   * per-root restore: the persisted filter (`./historyPrefs`) is applied
   * BEFORE the first `repo_log_stream` of this start, so the request already
   * carries it (order = code order here, not effect order in the view).
   * Rootless starts (file-history mode) keep the caller's filter.
   */
  start(repoId: RepoId, opts: { root?: string } = {}): void {
    if (this.#started && this.#repoId === repoId && this.#root === opts.root) return;
    if (this.#repoId !== repoId || this.#root !== opts.root) {
      this.#acceptedGen = 0;
      this.generation = 0;
      this.#resetState();
    }
    this.#started = true;
    this.#repoId = repoId;
    this.#root = opts.root;
    this.#restorePersistedFilter(opts.root);
    this.#subscribeWatcher();
    this.#beginStream("start");
  }

  /**
   * Updates filter fields and schedules a debounced stream restart (200ms —
   * rapid typing coalesces into one restart). The backend cancels the prior
   * stream itself when the new request arrives.
   */
  setFilter(patch: Partial<HistoryFilterFields>): void {
    this.filter = { ...this.filter, ...patch };
    this.#scheduleRestart("filter edit");
  }

  /** True when any filter field is set (drives the "clear" button). */
  get filterActive(): boolean {
    const f = this.filter;
    return Boolean(
      f.text ||
        f.author ||
        f.path ||
        f.after ||
        f.before ||
        f.pickaxe ||
        f.pickaxeRegex ||
        f.scopeRef,
    );
  }

  /** Clears all filter fields and restarts immediately-ish (debounced). */
  clearFilter(): void {
    this.filter = { ...EMPTY_FILTER };
    this.#scheduleRestart("filter cleared");
  }

  /**
   * Releases the next chunk of buffered pages (GraphCanvas `onReachEnd`).
   * No-op when nothing is buffered — the stream may still deliver more.
   */
  loadMore(): void {
    if (this.#bufferedPages === 0) return;
    this.#releaseCap += RELEASE_CHUNK_COMMITS;
    this.#release();
    this.pendingCount = this.#bufferedPages;
  }

  /** Manual restart (e.g. an error toast's "Retry" button). */
  restart(): void {
    this.#beginStream("retry");
  }

  /**
   * Releases buffered pages until `sha` is present (for parent navigation to
   * a commit beyond the current window). Returns whether it was found.
   */
  revealSha(sha: string): boolean {
    while (this.#index.indexOf(sha) < 0 && this.#bufferedPages > 0) {
      this.loadMore();
    }
    return this.#index.indexOf(sha) >= 0;
  }

  /**
   * Selection-restore resolution for a hydrated (persisted) sha: releases
   * buffered pages while the commit may still sit beyond the loaded window,
   * then classifies the outcome (see `resolveRestoredSelection` in
   * `./history-logic`) — `{ kind: "resolved", index }` once the commit
   * reached the log, `{ kind: "pending" }` while the stream may still
   * deliver it, `{ kind: "dropped" }` once the stream exhausted without it
   * (the view clears the phantom selection then).
   */
  resolveRestoredSelection(sha: string): RestoredSelection {
    this.revealSha(sha);
    return classifyRestoredSelection(
      this.#index,
      sha,
      !this.loading && !this.hasMore,
    );
  }

  /**
   * Stops the store: invalidates in-flight streams and timers, deregisters
   * the repo-changed listener and clears all state. Safe to call
   * repeatedly; `start` may be called again afterwards.
   */
  destroy(): void {
    this.#token++;
    this.#clearDebounce();
    this.#unregisterWatcher?.();
    this.#unregisterWatcher = null;
    this.#started = false;
    this.#repoId = null;
    this.#root = undefined;
    this.#acceptedGen = 0;
    this.generation = 0;
    this.#resetState();
  }

  // -- internals ------------------------------------------------------------

  /**
   * Applies the persisted per-root filter so the NEXT `#beginStream` (the
   * one this `start` is about to open) carries it. No-op without a root —
   * rootless stores (file-history mode) keep the caller's filter, and a
   * root of "" (popouts) is display-only by convention.
   */
  #restorePersistedFilter(root: string | undefined): void {
    if (!root) return;
    const prefs = loadHistoryPrefs(root);
    this.filter = { ...EMPTY_FILTER, ...(prefs?.filter ?? {}) };
  }

  #beginStream(reason: string): void {
    const repoId = this.#repoId;
    if (!this.#started || !repoId) return;
    console.debug(`[history] restart (${reason})`);
    this.#clearDebounce();
    const token = ++this.#token;
    // Untracked read: `start()` runs inside a view `$effect` whose cleanup
    // destroys the store. Tracking the counter here would re-run that effect
    // on every restart — destroy un-arms the start guard → restart → bump →
    // forever. Like `filter`, the epoch must not enter the effect graph.
    untrack(() => (this.restartEpoch += 1));
    // Stale retention FIRST: keep the previous log on screen while the new
    // walk re-streams — a restart (new commit landed, filter tweak) must
    // not blank the list into a spinner. Detach in O(1): `#flat` keeps the
    // OLD index's arrays (no 50k-element copies of commits/rows per
    // restart) and the fresh walk appends into a brand-new LogIndex;
    // #onPage swaps to the fresh walk atomically when its first page is
    // accepted. Untracked reads AND the #flat write:
    // `start()` runs inside a view `$effect`, and a tracked read of
    // pages/#flat here would depend that effect on the very signals this
    // method writes — read → write → invalidate → re-run (cleanup destroys,
    // start re-begins) → `effect_update_depth_exceeded`, and the log never
    // loads. Same rule as the epoch bump and the filter snapshot below:
    // stream plumbing never enters the effect graph.
    untrack(() => {
      this.#staleRender = this.pages.length > 0;
      this.flat = { commits: this.flat.commits, rows: this.flat.rows };
    });
    // Build the fresh walk into #nextIndex; #index keeps describing the
    // still-rendered stale log until #onPage swaps it (see field doc).
    this.#nextIndex = new LogIndex();
    this.#pending = [];
    this.#pendingHead = 0;
    this.#acceptedCursor = undefined;
    this.#genSynced = false;
    // Seed the new walk's release cap with what the previous walk had
    // released: the first-page swap then lands at ≈ the same spacer
    // height instead of collapsing to one chunk (1000 rows), which
    // shrank both spacers in one frame — scrollbar thumb jumping,
    // deep scrollTop browser-clamped — and then ratcheted back up
    // 28,000px per scroll-driven release. The cap is only a ceiling,
    // so a smaller new log (filter edit) is unaffected.
    this.#releaseCap = Math.max(RELEASE_CHUNK_COMMITS, this.#releasedCommits);
    this.#releasedCommits = 0;
    this.loading = true;
    this.error = null;
    this.offlineStaleAt = null;
    this.pendingCount = 0;

    // Snapshot the filter WITHOUT subscribing: `start()` runs inside a
    // view `$effect` whose cleanup destroys this store, and `start()` also
    // WRITES `filter` (persisted-filter restore). Reading it tracked would
    // make the effect retrigger on its own write — cleanup destroys, the
    // re-run restarts and writes again, forever (the view wedges and the
    // renderer eventually OOMs). Filter edits restart through the explicit
    // debounced `setFilter` path instead. Built before the `try` so the
    // sync-throw catch can still resolve the offline-cache key (M6).
    const snapshot = untrack(() => this.filter);
    const limit = untrack(() => appSettings.historyCommitLimit);
    const wireFilter = toLogFilter(snapshot, {
      follow: this.#follow,
      ...(limit > 0 ? { limit } : {}),
    });
    // Offline cache (M6): collect this walk's pages; a completed walk
    // (exhaustion page) is stored encrypted, and a failed stream falls
    // back to the cached walk, stale-marked. Collection is token-gated
    // so a superseded walk never overwrites the cache.
    const cacheKey = `log:${repoId}:${stableStringify(wireFilter)}`;
    const collected: LogPage[] = [];

    try {
      streamLog(
        repoId,
        wireFilter,
        (page) => {
          if (token === this.#token) {
            collected.push(page);
            if (page.next_cursor === null) {
              void this.#putCachedWalk(cacheKey, repoId, collected);
            }
            // A fresh walk's first page re-baselines the generation gate
            // when the backend's counter is BEHIND the high-water mark.
            // That number is per backend walk lineage, not global: a Host
            // daemon restart (or a Local-Host → in-process fallback)
            // serves the same repo from a counter that started over at 0.
            // Without this the `< acceptedGen` drop in `#onPage` discarded
            // every page of every restart — the retained list never
            // updated and the walk re-requested itself forever.
            if (!this.#genSynced) {
              this.#genSynced = true;
              if (page.generation < this.#acceptedGen) {
                this.#acceptedGen = page.generation;
                this.generation = page.generation;
              }
            }
          }
          this.#onPage(token, page);
        },
        this.#consumerId,
      )
        .then(() => {
          if (this.#token !== token) return;
          // Abort→restart contract. `repo_log_stream` resolves its promise
          // when the backend walk ENDS (the command awaits the walk task),
          // and only an exhausted walk emits a final `next_cursor: null`
          // page. BUT the promise can resolve BEFORE that page reaches us:
          // Tauri sends channel payloads over 8 KB through an async fetch
          // round-trip, so the last page(s) of a walk are routinely still
          // in flight at resolve time. Exhaustion is therefore proven by
          // the final PAGE (`#onPage` settles on it); a resolve without it
          // only arms a grace check (`#armGrace`), re-armed while pages
          // keep landing. A walk truly ended mid-flight (truncated / repo
          // closed) delivers nothing more, the grace fires, and we restart
          // through the shared debounce instead of presenting a truncated
          // graph as complete; `loading` stays true across it (the log is
          // knowingly incomplete). Generation moves do NOT truncate walks
          // (churn would restart the log forever); freshness comes from the
          // significant-event restart below. Engine errors REJECT the
          // stream (see `.catch`), so they do not masquerade as silent
          // aborts — and a restart by another view cannot be the cause
          // either: streams carry distinct consumer ids, so a replacement
          // only ever cancels this store's own walk.
          if (this.#acceptedCursor === null) {
            this.loading = false;
            return;
          }
          this.#armGrace(token);
        })
        .catch(async (err: unknown) => {
          if (this.#token !== token) return;
          // Host unreachable: serve the cached walk if one exists
          // (stale-marked), else surface the error as before. The
          // disabled-pref path stays synchronous (no await) so default
          // error timing is unchanged.
          const cache = this.#cache();
          if (
            cache.enabled &&
            (await this.#serveCachedWalk(token, cacheKey, cache))
          ) {
            return;
          }
          if (this.#token !== token) return;
          this.loading = false;
          this.error = errorMessage(err);
        });
    } catch (err) {
      // Synchronous throw from a (mocked) client — treat like a rejection
      // (including the offline-cache fallback).
      const cache = this.#cache();
      if (cache.enabled) {
        void this.#serveCachedWalk(token, cacheKey, cache).then((served) => {
          if (this.#token !== token || served) return;
          this.loading = false;
          this.error = errorMessage(err);
        });
      } else {
        this.loading = false;
        this.error = errorMessage(err);
      }
    }
  }

  #onPage(token: number, page: LogPage): void {
    if (token !== this.#token) return; // stale stream (we restarted)
    if (page.generation < this.#acceptedGen) return; // stale backend stream
    if (page.generation > this.#acceptedGen) {
      this.#acceptedGen = page.generation;
      this.generation = page.generation;
    }
    if (this.#nextIndex) {
      // First page of the new walk: the fresh index becomes the live
      // one in the same tick its first rows release (below), so
      // index-based readers never observe a half-swapped state.
      this.#index = this.#nextIndex;
      this.#nextIndex = null;
    }
    if (this.#staleRender) {
      // First page of the new walk: retire the retained list in the same
      // tick the fresh content lands — no blank flash in between.
      this.#staleRender = false;
      this.pages = [];
    }
    // Newest proof of walk progress (or exhaustion): kept at acceptance
    // time — pages may wait unreleased in `#pending`, but `#beginStream`'s
    // resolve handler must still see whether the walk was truncated.
    this.#acceptedCursor = page.next_cursor;
    if (page.next_cursor === null) {
      // Exhaustion proof: the walk ended backend-side. Settle HERE, not in
      // the resolve handler — large pages reach us after the promise does.
      this.loading = false;
    } else if (this.#graceTimer !== null) {
      // Delivery is still progressing after the resolve: push the truncation
      // check out instead of letting it fire mid-delivery under load.
      this.#armGrace(this.#token);
    }
    this.#pending.push(page);
    this.#release();
    // Coalesced write: a big log delivers 100+ pages and each used to
    // re-render the "N buffered" readers per page. Land immediately on
    // 0→N, on drain (so `hasMore`/restore classification stay exact), and
    // on the exhaustion page (the final exact count); in between the stale
    // ≥1 value keeps `hasMore` true until the next boundary event.
    const buffered = this.#bufferedPages;
    if (this.pendingCount === 0 || buffered === 0 || page.next_cursor === null) {
      this.pendingCount = buffered;
    }
  }

  #release(): void {
    let released = false;
    while (
      this.#pendingHead < this.#pending.length &&
      this.#releasedCommits < this.#releaseCap
    ) {
      const page = this.#pending[this.#pendingHead++]!;
      this.pages.push(page);
      this.#index.append(page);
      this.#releasedCommits += page.commits.length;
      released = true;
    }
    // Drop consumed slots promptly: if the buffer drained, reset wholesale;
    // otherwise compact once a batch of released pages has accumulated so
    // consumed references aren't pinned inside `#pending`.
    if (this.#pendingHead === this.#pending.length) {
      this.#pending = [];
      this.#pendingHead = 0;
    } else if (this.#pendingHead >= 16) {
      this.#pending = this.#pending.slice(this.#pendingHead);
      this.#pendingHead = 0;
    }
    if (released) {
      // Cheap wrapper swap (same inner arrays) → rune readers re-run.
      this.pages = this.pages.slice();
      this.flat = { commits: this.#index.commits, rows: this.#index.rows };
    }
  }

  #scheduleRestart(reason: string, delay: number = FILTER_DEBOUNCE_MS): void {
    this.#clearDebounce();
    this.#debounceTimer = setTimeout(() => {
      this.#debounceTimer = null;
      this.#beginStream(`debounced: ${reason}`);
    }, delay);
  }

  /**
   * Post-resolve truncation check: settle if the exhaustion page landed
   * (large-payload delivery lag), otherwise restart through the shared
   * debounce. Re-armed by every accepted page so slow delivery never reads
   * as abort.
   */
  #armGrace(token: number): void {
    this.#clearGrace();
    this.#graceTimer = setTimeout(() => {
      this.#graceTimer = null;
      if (this.#token !== token) return;
      if (this.#acceptedCursor === null) {
        this.loading = false;
        return;
      }
      this.#scheduleRestart(
        `walk aborted (last cursor: ${String(this.#acceptedCursor)})`,
      );
    }, RESOLVE_GRACE_MS);
  }

  #clearGrace(): void {
    if (this.#graceTimer !== null) {
      clearTimeout(this.#graceTimer);
      this.#graceTimer = null;
    }
  }

  #clearDebounce(): void {
    this.#clearGrace();
    if (this.#debounceTimer !== null) {
      clearTimeout(this.#debounceTimer);
      this.#debounceTimer = null;
    }
  }

  #subscribeWatcher(): void {
    this.#unregisterWatcher?.();
    this.#unregisterWatcher = null;
    if (!this.#repoId) return;
    this.#unregisterWatcher = onRepoChange({
      // Index-only churn (stage/unstage) cannot change the commit graph;
      // restart only when refs/HEAD moved or the watcher demands a resync.
      filter: isSignificant,
      handle: (change) => {
        if (!this.#started || change.repo_id !== this.#repoId) return;
        // Generation-bumped restart: fresh stream, stale pages ignored —
        // but the previous list stays rendered until the new walk's first
        // page (#staleRender), so a refresh never blanks the view.
        this.#beginStream(
          `repo-changed (head_moved=${change.head_moved}, full=${change.full}, paths=${change.paths.length})`,
        );
      },
    });
  }

  /** The offline cache for this walk (injected in tests, pref-driven else). */
  #cache(): OfflineCache {
    return this.#injectedCache ?? createOfflineCacheFromPrefs();
  }

  /**
   * Stores a completed walk in the offline cache (bounded; best-effort —
   * a cache failure never disturbs the live walk).
   */
  async #putCachedWalk(
    key: string,
    repoId: RepoId,
    pages: LogPage[],
  ): Promise<void> {
    if (pages.length === 0 || pages.length > OFFLINE_LOG_MAX_PAGES) return;
    let commits = 0;
    for (const page of pages) commits += page.commits.length;
    if (commits > OFFLINE_LOG_MAX_COMMITS) return;
    try {
      await this.#cache().put(key, repoId, pages, OFFLINE_LOG_TTL_MS);
    } catch {
      // Best effort: offline replay is a fallback, not a requirement.
    }
  }

  /**
   * Replays a cached walk through the normal page pipeline after a stream
   * failure (Host unreachable). Returns false on a miss or when the cache
   * is disabled/expired/corrupt — the caller then surfaces the error.
   * The final replayed page always carries `next_cursor: null` so the
   * store settles exactly like a completed live walk.
   */
  async #serveCachedWalk(
    token: number,
    key: string,
    cache: OfflineCache,
  ): Promise<boolean> {
    let hit: { value: unknown; createdAt: number } | null = null;
    try {
      hit = await cache.get(key);
    } catch {
      return false;
    }
    if (!hit || this.#token !== token) return false;
    const pages = hit.value as LogPage[];
    if (!Array.isArray(pages) || pages.length === 0) return false;
    const replay = pages.map((page, i) =>
      i === pages.length - 1 && page.next_cursor !== null
        ? { ...page, next_cursor: null }
        : page,
    );
    for (const page of replay) this.#onPage(token, page);
    // `#onPage` gates on generation: a walk cached under an older backend
    // generation replays nothing — treat that as a miss, not a silent win.
    if (this.#acceptedCursor !== null) return false;
    this.offlineStaleAt = hit.createdAt;
    this.error = null;
    this.loading = false;
    return true;
  }

  #resetState(): void {
    this.#index = new LogIndex();
    this.#nextIndex = null;
    this.#pending = [];
    this.#pendingHead = 0;
    this.#acceptedCursor = undefined;
    this.#releasedCommits = 0;
    this.#releaseCap = RELEASE_CHUNK_COMMITS;
    this.#staleRender = false;
    this.pages = [];
    this.flat = { commits: this.#index.commits, rows: this.#index.rows };
    this.loading = false;
    this.error = null;
    this.offlineStaleAt = null;
    this.pendingCount = 0;
  }
}

