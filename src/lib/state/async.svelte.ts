/**
 * Shared async-data machine: one {@link AsyncData} value per cache key,
 * with the stale-response guard built in.
 *
 * This is the canonical encoding for registry archetypes 3 and 4
 * (`docs/state-machines.md`): instead of co-storing `X`, `XLoading` and
 * `XErrors` maps plus a private sequence counter per key, store one
 * union per key. Invalid combos (`loading && error`, a stale response
 * overwriting a newer one) are unrepresentable, and no async callback
 * has to remember a guard.
 *
 * Lives in a `.svelte.ts` module because `$state` only compiles there.
 */
import { describeError } from "$lib/errors";
import { SvelteMap } from "svelte/reactivity";

/** One fetch's lifecycle: `idle → loading → ready | error`, restartable. */
export type AsyncData<T> =
  /** Never fetched (or dropped by {@link AsyncMap.reset}). */
  | { state: "idle" }
  /** A fetch is in flight; `previous` carries ready data across a refresh. */
  | { state: "loading"; previous: T | null }
  /** The latest fetch succeeded. */
  | { state: "ready"; data: T }
  /** The latest fetch failed; `previous` keeps ready data visible. */
  | { state: "error"; message: string; previous: T | null };

/**
 * True when a fresh result carries no new information (e.g. a re-poll whose
 * content hashes are unchanged). Passed to {@link AsyncMap.run} so an
 * unchanged result skips the reactive write entirely.
 */
export type AsyncEquals<T> = (previous: T, next: T) => boolean;

/** Per-key container of {@link AsyncData} entries with stale-drop semantics. */
export class AsyncMap<T> {
  /**
   * Per-key entries in a SvelteMap: a write touches one key's signal only
   * (a whole-record spread re-ran every reader of every key), and values
   * are stored RAW — large IPC payloads are not deep-proxied into reactive
   * traps that render loops would pay for on every read. Every caller
   * treats `entry.data` as immutable (replaces, never mutates in place).
   */
  #entries = new SvelteMap<string, AsyncData<T>>();
  /** Latest-start sequence per key; only the newest run may write. */
  #seqs = new Map<string, number>();
  /** Runs in flight per key (lets evicted keys' sequences be pruned). */
  #inflight = new Map<string, number>();
  /** When each key last landed a ready result (`ensure`'s TTL clock). */
  #readyAt = new Map<string, number>();
  /** Read-through requests shared by concurrent `ensure` callers. */
  #ensuring = new Map<string, Promise<T | null>>();

  /** The entry for `key`, or idle when never fetched. */
  get(key: string): AsyncData<T> {
    return this.#entries.get(key) ?? { state: "idle" };
  }

  /**
   * Runs `fn` as the newest fetch for `key`: flips the entry to
   * `loading` (ready data rides along as `previous`, so a refresh never
   * blanks the view) and lands the result only if no newer run has
   * started meanwhile. Resolves with the data, or `null` when the fetch
   * failed or was superseded — callers that want the failure reason read
   * {@link get} instead.
   *
   * `silent` skips the `loading` flip (background refreshes must not
   * flash the toolbar); the result still lands through the same guard.
   * `onError` observes the failure without replacing the union's error
   * state (for `console.warn`-style logging). `equals` short-circuits an
   * unchanged result: when the landed entry is `ready` and
   * `equals(entry.data, data)` holds, the entry object (and its readers)
   * is left untouched and only the TTL clock refreshes — zero reactive
   * writes for an unchanged re-poll.
   */
  async run(
    key: string,
    fn: () => Promise<T>,
    opts?: {
      silent?: boolean;
      onError?: (err: unknown) => void;
      equals?: AsyncEquals<T>;
    },
  ): Promise<T | null> {
    const seq = (this.#seqs.get(key) ?? 0) + 1;
    this.#seqs.set(key, seq);
    this.#inflight.set(key, (this.#inflight.get(key) ?? 0) + 1);
    if (!opts?.silent) {
      const entry = this.get(key);
      // Ready data — or the data a failed refresh left visible — rides
      // along as `previous`, so a retry after an error does not blank a
      // view that was showing stale content (mirrors the catch below).
      const previous =
        entry.state === "ready"
          ? entry.data
          : entry.state === "loading" || entry.state === "error"
            ? entry.previous
            : null;
      this.#entries.set(key, { state: "loading", previous });
    }
    try {
      const data = await fn();
      if (seq !== this.#seqs.get(key)) return null;
      const entry = this.get(key);
      if (opts?.equals !== undefined) {
        if (entry.state === "ready" && opts.equals(entry.data, data)) {
          // Unchanged silent refresh: keep the landed entry (readers key
          // off its object identity), refresh only the TTL clock — zero
          // reactive writes.
          this.#readyAt.set(key, Date.now());
          return entry.data;
        }
        if (
          entry.state === "loading" &&
          entry.previous !== null &&
          opts.equals(entry.previous, data)
        ) {
          // Unchanged visible refresh: the loading flip already wrote, but
          // the result lands the PREVIOUS object so downstream readers keep
          // their identity (one resolving write instead of two + restore).
          this.#entries.set(key, { state: "ready", data: entry.previous });
          this.#readyAt.set(key, Date.now());
          return entry.previous;
        }
      }
      this.#entries.set(key, { state: "ready", data });
      this.#readyAt.set(key, Date.now());
      return data;
    } catch (err) {
      opts?.onError?.(err);
      if (seq !== this.#seqs.get(key)) return null;
      // Whatever data was visible before the failure stays visible: the
      // loading flip's `previous`, or the ready/error data of a silent run.
      const entry = this.get(key);
      const previous =
        entry.state === "ready"
          ? entry.data
          : entry.state === "loading" || entry.state === "error"
            ? entry.previous
            : null;
      this.#entries.set(key, {
        state: "error",
        message: describeError(err),
        previous,
      });
      return null;
    } finally {
      this.#settle(key);
    }
  }

  /** Writes a ready entry directly (store-internal cache patches). */
  set(key: string, data: T): void {
    this.#entries.set(key, { state: "ready", data });
  }

  /**
   * Ensure semantics (read-through cache): a `ready` entry younger than
   * `ttlMs` (or an in-flight run) resolves with the cached/fetching data
   * and starts nothing. Panel re-activations and repo switches use this
   * instead of a bare `run` so flipping between tabs doesn't respawn
   * subprocesses for data that landed seconds ago. Errors and stale
   * entries fall through to a fresh `run`.
   */
  async ensure(
    key: string,
    fn: () => Promise<T>,
    ttlMs: number,
    opts?: { onError?: (err: unknown) => void },
  ): Promise<T | null> {
    const entry = this.get(key);
    if (entry.state === "ready") {
      const readyAt = this.#readyAt.get(key);
      if (readyAt !== undefined && Date.now() - readyAt < ttlMs) return entry.data;
    }
    const pending = this.#ensuring.get(key);
    if (pending !== undefined) return pending;
    const request = this.run(key, fn, { silent: entry.state === "loading", onError: opts?.onError });
    this.#ensuring.set(key, request);
    try {
      return await request;
    } finally {
      if (this.#ensuring.get(key) === request) this.#ensuring.delete(key);
    }
  }

  /**
   * Drops one entry (its owner closed); an in-flight run for the key is
   * invalidated so nothing lands into the deleted slot.
   */
  reset(key: string): void {
    this.#seqs.set(key, (this.#seqs.get(key) ?? 0) + 1);
    this.#readyAt.delete(key);
    this.#ensuring.delete(key);
    this.#entries.delete(key);
    // The TTL clock and the sequence entry are per-key metadata: drop them
    // with the entry (a re-added key must not resolve `ensure` from a cache
    // that was dropped, and an evicted key must not leak its counter).
    if (!this.#inflight.has(key)) this.#seqs.delete(key);
  }

  /**
   * Drops every entry whose key starts with `prefix` (a cached subtree,
   * e.g. one run's log views), invalidating their in-flight runs too.
   */
  resetPrefix(prefix: string): void {
    const keys = new Set<string>();
    for (const key of this.#entries.keys()) {
      if (key.startsWith(prefix)) keys.add(key);
    }
    for (const key of this.#inflight.keys()) {
      if (key.startsWith(prefix)) keys.add(key);
    }
    for (const key of this.#ensuring.keys()) {
      if (key.startsWith(prefix)) keys.add(key);
    }
    for (const key of keys) {
      this.#seqs.set(key, (this.#seqs.get(key) ?? 0) + 1);
      this.#ensuring.delete(key);
      this.#readyAt.delete(key);
      this.#entries.delete(key);
      if (!this.#inflight.has(key)) this.#seqs.delete(key);
    }
  }

  /**
   * One run of `key` settled. With no runs left in flight, nothing can
   * still compare against the key's sequence — and if the key was evicted
   * meanwhile, nothing will mint from it either — so the counter goes with
   * it (an in-flight run keeps it alive: deleting early would let a stale
   * run's seq collide with a fresh run's re-minted seq).
   */
  #settle(key: string): void {
    const runs = (this.#inflight.get(key) ?? 1) - 1;
    if (runs > 0) {
      this.#inflight.set(key, runs);
      return;
    }
    this.#inflight.delete(key);
    if (!this.#entries.has(key)) this.#seqs.delete(key);
  }
}
