/**
 * Client-derived repository-identity cache (ADR 0009 Phase 2): maps a
 * library/tab root (a local path, an `ssh://<device>/<path>` Device
 * root; never `host://` — paired-Host identity is daemon-owned and
 * lives in the Host cache) to the {@link RepositoryIdentity} the
 * Client derived from that Checkout's git remotes.
 *
 * Legacy Device Checkouts have no daemon to compute identity, so the
 * Client records it the first time any surface sees the Checkout's
 * remotes (a Device tab's attach, an Overview warm) and reuses it
 * forever after — Overview grouping, the quick-switcher dedupe and
 * tab dedupe all consult this map before any fetch. Persisted in
 * localStorage so grouping survives restarts without re-reading every
 * Device over SSH.
 */
import type { RepositoryIdentity } from "$lib/ipc/types";
import {
  groupingKeyOf,
  identityFromRemoteUrl,
} from "$lib/overview/repositoryGrouping";

/** localStorage key for the persisted identity cache. */
export const REPOSITORY_IDENTITY_CACHE_KEY = "mygitui.repository-identity-cache.v1";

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

/** Two identities agree when every wire field matches. */
export function identitiesEqual(
  a: RepositoryIdentity | null | undefined,
  b: RepositoryIdentity | null | undefined,
): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  return (
    a.canonical_key === b.canonical_key &&
    a.display_name === b.display_name &&
    (a.origin_key ?? null) === (b.origin_key ?? null) &&
    (a.remote_url ?? null) === (b.remote_url ?? null)
  );
}

/** Parses persisted cache JSON defensively (shape-checked loosely). */
export function parseIdentityCache(
  raw: string | null,
): Record<string, RepositoryIdentity> {
  if (!raw) return {};
  try {
    const parsed: unknown = JSON.parse(raw);
    if (typeof parsed !== "object" || parsed === null) return {};
    const out: Record<string, RepositoryIdentity> = {};
    for (const [root, value] of Object.entries(parsed as Record<string, unknown>)) {
      if (typeof value !== "object" || value === null) continue;
      const candidate = value as Partial<RepositoryIdentity>;
      if (
        typeof candidate.canonical_key !== "string" ||
        candidate.canonical_key === "" ||
        typeof candidate.display_name !== "string" ||
        candidate.display_name === ""
      ) {
        continue;
      }
      out[root] = {
        canonical_key: candidate.canonical_key,
        display_name: candidate.display_name,
        origin_key: typeof candidate.origin_key === "string" ? candidate.origin_key : null,
        remote_url: typeof candidate.remote_url === "string" ? candidate.remote_url : null,
      };
    }
    return out;
  } catch {
    return {};
  }
}

export class RepositoryIdentityCacheStore {
  /** root → Client-derived identity (persisted). */
  entries: Record<string, RepositoryIdentity> = $state({});

  readonly #storage: CacheStorage | null;

  constructor(storage: CacheStorage | null = defaultStorage()) {
    this.#storage = storage;
    try {
      this.entries = parseIdentityCache(storage?.getItem(REPOSITORY_IDENTITY_CACHE_KEY) ?? null);
    } catch {
      this.entries = {};
    }
  }

  #persist(): void {
    try {
      this.#storage?.setItem(REPOSITORY_IDENTITY_CACHE_KEY, JSON.stringify(this.entries));
    } catch {
      // Storage full/unavailable: the cache stays in memory.
    }
  }

  /** The cached identity for `root`, or `null` when unknown. */
  identityFor(root: string): RepositoryIdentity | null {
    return this.entries[root] ?? null;
  }

  /** The grouping key for `root`, or `null` when unknown. */
  keyFor(root: string): string | null {
    return groupingKeyOf(this.entries[root]);
  }

  /**
   * Records `identity` for `root`. Returns `true` when the stored
   * value changed (callers re-sync grouping on change only).
   */
  record(root: string, identity: RepositoryIdentity): boolean {
    if (!root || !identity?.canonical_key) return false;
    if (identitiesEqual(this.entries[root], identity)) return false;
    this.entries = { ...this.entries, [root]: identity };
    this.#persist();
    return true;
  }

  /** Records the identity derived from one remote URL (`origin`). */
  recordRemoteUrl(root: string, remoteUrl: string | null | undefined): boolean {
    const identity = identityFromRemoteUrl(remoteUrl);
    return identity ? this.record(root, identity) : false;
  }

  /** Drops one root (library removal); returns whether it was known. */
  forget(root: string): boolean {
    if (!(root in this.entries)) return false;
    const next = { ...this.entries };
    delete next[root];
    this.entries = next;
    this.#persist();
    return true;
  }

  /** Drops every entry (test reset). */
  clear(): void {
    this.entries = {};
    this.#persist();
  }
}

/** The application-wide Client-derived identity cache. */
export const repositoryIdentityCache = new RepositoryIdentityCacheStore();
