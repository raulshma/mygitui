/**
 * Library exclusions (Svelte 5 runes) — the persisted "removed from the
 * Overview library" tombstones.
 *
 * Removing a repository from the Overview library drops it from recents
 * and favorites, but that alone was not sticky: the daemon's Checkout
 * registry (Host enumeration), the Client-derived identity cache
 * (connected-Device enumeration), session restore, and a still-open tab
 * all re-supplied the root on the next `sync()` — the row came back on
 * the next launch. An exclusion is the missing piece of the removal:
 * while a root is excluded the Overview builds no row for it from ANY
 * source (recents, tabs, favorites, Host cache, identity cache), and
 * grouped siblings do not resurrect it either.
 *
 * Exclusions clear only on an explicit (re)add: opening the repository
 * as a tab (`TabStore.#addRecent`), favoriting it, or Overview
 * "Add folder…". Session restore deliberately does NOT clear them
 * (`persist: false` opens never reach `#addRecent`), so a removal
 * survives restarts even though the tab itself is restored.
 *
 * Persisted under `mygitui.libraryExclusions` through the versioned
 * envelope (`$lib/state/persist`), following the favoriteRepos pattern:
 * parse-validated reads, all storage access swallowed. Membership
 * compares paths with the switcher's `normalizeRepoPath`.
 *
 * Lives in a `.svelte.ts` module because `$state` only compiles there.
 */

import { loadVersioned, writeEnvelope, type StorageLike } from "$lib/state/persist";
import { normalizeRepoPath } from "$lib/stores/switcher.svelte";

/** Storage key for the excluded-root list. */
export const LIBRARY_EXCLUSIONS_KEY = "mygitui.libraryExclusions";

/** Validates an envelope-unwrapped payload; null = malformed. */
export function parseLibraryExclusions(data: unknown): string[] | null {
  if (!Array.isArray(data)) return null;
  const roots: string[] = [];
  const seen = new Set<string>();
  for (const entry of data) {
    if (typeof entry !== "string" || entry === "") continue;
    const key = normalizeRepoPath(entry);
    if (seen.has(key)) continue;
    seen.add(key);
    roots.push(entry);
  }
  return roots;
}

/** Returns `localStorage` when available, else `null` (never throws). */
function defaultStorage(): StorageLike | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

export class LibraryExclusionsStore {
  /** Excluded roots, in removal order (persisted on change). */
  excluded = $state<string[]>([]);

  readonly #storage: StorageLike | null;

  constructor(storage: StorageLike | null = defaultStorage()) {
    this.#storage = storage;
    const loaded = loadVersioned<string[]>({
      storage,
      key: LIBRARY_EXCLUSIONS_KEY,
      parse: parseLibraryExclusions,
    });
    if (loaded !== null) this.excluded = loaded;
  }

  /** True when `root` is excluded (path-normalized compare). */
  has(root: string): boolean {
    const key = normalizeRepoPath(root);
    return this.excluded.some((e) => normalizeRepoPath(e) === key);
  }

  /** Excludes `root`; `false` when it was already excluded (or empty). */
  add(root: string): boolean {
    if (root === "" || this.has(root)) return false;
    this.excluded = [...this.excluded, root];
    this.#persist();
    return true;
  }

  /** Clears `root`'s exclusion (explicit re-add); `false` when not excluded. */
  forget(root: string): boolean {
    const key = normalizeRepoPath(root);
    const next = this.excluded.filter((e) => normalizeRepoPath(e) !== key);
    if (next.length === this.excluded.length) return false;
    this.excluded = next;
    this.#persist();
    return true;
  }

  /** The excluded roots (detached copy). */
  list(): string[] {
    return [...this.excluded];
  }

  /** Clears every exclusion (tests / reset). */
  clear(): void {
    this.excluded = [];
    try {
      const storage = this.#storage as
        | (StorageLike & { removeItem?(key: string): void })
        | null;
      storage?.removeItem?.(LIBRARY_EXCLUSIONS_KEY);
    } catch {
      // Storage unavailable: state still resets this session.
    }
  }

  #persist(): void {
    writeEnvelope(this.#storage, LIBRARY_EXCLUSIONS_KEY, this.excluded);
  }
}

/** The application-wide library-exclusions store. */
export const libraryExclusions = new LibraryExclusionsStore();
