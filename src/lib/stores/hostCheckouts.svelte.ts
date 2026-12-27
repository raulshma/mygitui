/**
 * Per-Host Checkout cache (ADR 0009): the Client's persisted snapshot
 * of every paired Host's Checkouts + Sessions, refreshed by async
 * background enumeration (`host_sessions`) on startup / pairing /
 * Overview refresh. An offline Host keeps its last snapshot, marked
 * stale (`online: false`, `fetchedAt` = last success) — grouping and
 * the "Run on" switcher read from here, never from live calls.
 *
 * Also owns the Repository-grouping setting (default on; off restores
 * per-Checkout Overview rows).
 */
import { hostSessions } from "$lib/ipc/hosts";
import type { CheckoutRecord, PairedHost, SessionSummary } from "$lib/ipc/types";
import { hostUri } from "$lib/stores/tabs.svelte";
import type { RepositoryMember } from "$lib/overview/repositoryGrouping";
import { describeError } from "$lib/errors";

/** localStorage key for the persisted cache. */
export const HOST_CHECKOUT_CACHE_KEY = "mygitui.host-checkout-cache.v2";
/** localStorage key for the grouping opt-out (`"0"` = off). */
export const GROUPING_SETTING_KEY = "mygitui.groupRepositoriesAcrossHosts";
/** Per-Host enumeration timeout (background; never blocks the UI). */
export const HOST_REFRESH_TIMEOUT_MS = 10_000;

export interface HostCacheEntry {
  /** ms epoch of the last successful enumeration (0 = never). */
  fetchedAt: number;
  /** Reachable at last enumeration attempt. */
  online: boolean;
  /** Last enumeration failure (human text), `null` when online. */
  error: string | null;
  checkouts: CheckoutRecord[];
  sessions: SessionSummary[];
}

/** Minimal storage surface (subset of DOM `Storage`; injectable in tests). */
interface CacheStorage {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
}

function defaultStorage(): CacheStorage | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

/** Parses persisted cache JSON defensively (shape-checked loosely).
 * Accepts the current `{entries, labels}` envelope and the legacy
 * bare hostId→entry record. */
export function parseHostCache(raw: string | null): {
  entries: Record<string, HostCacheEntry>;
  labels: Record<string, string>;
} {
  const empty = { entries: {}, labels: {} };
  if (!raw) return empty;
  try {
    const parsed: unknown = JSON.parse(raw);
    if (typeof parsed !== "object" || parsed === null) return empty;
    const record = parsed as Record<string, unknown>;
    const rawEntries =
      typeof record.entries === "object" && record.entries !== null
        ? (record.entries as Record<string, unknown>)
        : record;
    const labels: Record<string, string> = {};
    if (typeof record.labels === "object" && record.labels !== null) {
      for (const [hostId, label] of Object.entries(record.labels as Record<string, unknown>)) {
        if (typeof label === "string" && label !== "") labels[hostId] = label;
      }
    }
    const out: Record<string, HostCacheEntry> = {};
    for (const [hostId, value] of Object.entries(rawEntries)) {
      if (typeof value !== "object" || value === null) continue;
      const entry = value as Partial<HostCacheEntry>;
      out[hostId] = {
        fetchedAt: typeof entry.fetchedAt === "number" ? entry.fetchedAt : 0,
        online: entry.online === true,
        error: typeof entry.error === "string" ? entry.error : null,
        checkouts: Array.isArray(entry.checkouts) ? entry.checkouts : [],
        sessions: Array.isArray(entry.sessions) ? entry.sessions : [],
      };
    }
    return { entries: out, labels };
  } catch {
    return empty;
  }
}

function withTimeout<T>(promise: Promise<T>, ms: number): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`timed out after ${ms}ms`)), ms);
    promise.then(
      (value) => {
        clearTimeout(timer);
        resolve(value);
      },
      (err) => {
        clearTimeout(timer);
        reject(err);
      },
    );
  });
}

export class HostCheckoutsStore {
  /** hostId → last enumerated snapshot (stale entries kept offline). */
  entries: Record<string, HostCacheEntry> = $state({});
  /** hostId → Host display label from enumeration (for chips/menus). */
  labels: Record<string, string> = $state({});
  /** "Group repositories across Hosts" (ADR 0009; default on). */
  groupingEnabled: boolean = $state(true);
  /** ms epoch of the last {@link refreshAll} completion (0 = never). */
  lastRefreshAt: number = $state(0);

  readonly #storage: CacheStorage | null;
  /** In-flight {@link refreshAll} (coalesced; the switcher's effect
   *  re-triggers on every cache write while a refresh runs). */
  #refreshing: Promise<void> | null = null;

  constructor(storage: CacheStorage | null = defaultStorage()) {
    this.#storage = storage;
    const parsed = parseHostCache(storage?.getItem(HOST_CHECKOUT_CACHE_KEY) ?? null);
    this.entries = parsed.entries;
    this.labels = parsed.labels;
    try {
      this.groupingEnabled = storage?.getItem(GROUPING_SETTING_KEY) !== "0";
    } catch {
      this.groupingEnabled = true;
    }
  }

  setGroupingEnabled(enabled: boolean): void {
    this.groupingEnabled = enabled;
    try {
      if (enabled) this.#storage?.setItem(GROUPING_SETTING_KEY, "1");
      else this.#storage?.setItem(GROUPING_SETTING_KEY, "0");
    } catch {
      // Storage unavailable: the in-memory setting still applies.
    }
  }

  localHostId = $state<string | null>(null);

  entry(hostId: string): HostCacheEntry | undefined {
    return this.entries[hostId];
  }

  #persist(): void {
    try {
      this.#storage?.setItem(
        HOST_CHECKOUT_CACHE_KEY,
        JSON.stringify({ entries: this.entries, labels: this.labels }),
      );
    } catch {
      // Storage full/unavailable: cache stays in memory.
    }
  }

  /**
   * Enumerates one Host in the background. Success replaces the
   * snapshot (online, fresh `fetchedAt`); failure keeps the previous
   * Checkouts and flips the entry offline with the error recorded.
   * Resolves whether the Host answered; never throws.
   */
  async refreshHost(hostId: string): Promise<boolean> {
    try {
      const result = await withTimeout(hostSessions(hostId), HOST_REFRESH_TIMEOUT_MS);
      const checkouts = unwrapList(result.checkouts) as CheckoutRecord[];
      const sessions = unwrapList(result.sessions) as SessionSummary[];
      this.entries = {
        ...this.entries,
        [hostId]: {
          fetchedAt: Date.now(),
          online: true,
          error: null,
          checkouts: Array.isArray(checkouts) ? checkouts : [],
          sessions: Array.isArray(sessions) ? sessions : [],
        },
      };
      this.#persist();
      return true;
    } catch (err) {
      const previous = this.entries[hostId];
      this.entries = {
        ...this.entries,
        [hostId]: {
          fetchedAt: previous?.fetchedAt ?? 0,
          online: false,
          error: describeError(err),
          checkouts: previous?.checkouts ?? [],
          sessions: previous?.sessions ?? [],
        },
      };
      this.#persist();
      return false;
    }
  }

  /** Display label for a Host (enumerated name, else the id). */
  labelFor(hostId: string): string {
    return this.labels[hostId] || hostId;
  }

  /**
   * Enumerates every given Host concurrently (background discovery),
   * recording display labels for chips/menus even when a Host is
   * unreachable (its stale snapshot keeps the last label).
   */
  async refreshAll(hosts: readonly PairedHost[]): Promise<void> {
    this.localHostId = hosts.find((h) => h.endpoints?.some((e) => e.transport === "local"))?.host_id ?? null;
    if (this.#refreshing) return this.#refreshing;
    const labels = { ...this.labels };
    for (const host of hosts) {
      const label = host.display_name || host.host_id;
      if (label) labels[host.host_id] = label;
    }
    this.labels = labels;
    this.#persist();
    this.#refreshing = (async () => {
      try {
        await Promise.allSettled(hosts.map((host) => this.refreshHost(host.host_id)));
        this.lastRefreshAt = Date.now();
      } finally {
        this.#refreshing = null;
      }
    })();
    return this.#refreshing;
  }

  /**
   * {@link refreshAll} throttled to `maxAgeMs` (and skipped when every
   * given Host already has a fresh entry): the Host switcher refreshes
   * on mount/repo-change through here, so a persisted cache that is
   * merely old — or missing a Host paired since — can no longer leave
   * sibling Hosts out of the "Run on" menu until the Overview happens
   * to re-enumerate. Resolves whether a refresh ran; never throws.
   */
  async refreshAllIfStale(
    hosts: readonly PairedHost[],
    maxAgeMs = 60_000,
  ): Promise<boolean> {
    if (hosts.length === 0) return false;
    const fresh =
      this.lastRefreshAt > 0 &&
      Date.now() - this.lastRefreshAt < maxAgeMs &&
      hosts.every((h) => this.entries[h.host_id] !== undefined);
    if (fresh) return false;
    await this.refreshAll(hosts);
    return true;
  }

  /**
   * Flattens the cache into grouping members over the live Hosts list
   * (removed Hosts drop out; the Local Host's members are `local`
   * sourced with plain-path roots so they join the local library).
   */
  members(hosts: readonly PairedHost[], localHostId?: string | null): RepositoryMember[] {
    const out: RepositoryMember[] = [];
    for (const host of hosts) {
      const entry = this.entries[host.host_id];
      if (!entry) continue;
      const isLocal = localHostId != null && host.host_id === localHostId;
      const label = host.display_name || host.host_id;
      for (const checkout of entry.checkouts) {
        out.push({
          root: isLocal ? checkout.path : hostUri(host.host_id, checkout.path),
          source: isLocal ? "local" : "host",
          hostId: host.host_id,
          checkoutId: checkout.checkout_id,
          path: checkout.path,
          label,
          identity: checkout.identity ?? null,
          lastOpened: Date.parse(checkout.last_opened) || 0,
          online: entry.online,
        });
      }
    }
    return out;
  }

  /** Live Session summary for one Checkout on one Host, if cached. */
  sessionFor(hostId: string, checkoutId: string): SessionSummary | undefined {
    return this.entries[hostId]?.sessions.find((s) => s.checkout_id === checkoutId);
  }
}

/**
 * Daemon list replies arrive as `{checkouts: [...]}` envelopes in
 * older builds and bare arrays in current ones; accept both.
 */
export function unwrapList(value: unknown): unknown {
  if (Array.isArray(value)) return value;
  if (typeof value === "object" && value !== null) {
    const record = value as Record<string, unknown>;
    const inner = record.checkouts ?? record.sessions;
    if (Array.isArray(inner)) return inner;
  }
  return value;
}

/** The application-wide Host checkout cache. */
export const hostCheckouts = new HostCheckoutsStore();
