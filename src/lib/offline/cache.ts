/**
 * Encrypted offline cache for previously viewed repository data
 * (Milestone 6, spec Q18/Q63).
 *
 * Threat model, honestly: entries are AES-GCM ciphertext under a
 * non-extractable key held in IndexedDB. That stops casual profile
 * inspection and — the load-bearing property — enables
 * crypto-shredding: deleting the key (unpair / clear) renders every
 * entry permanently unreadable, even if ciphertext copies survive.
 * It does NOT protect against an attacker who can run code in this
 * origin while the device is unlocked; the biometric app-lock and
 * per-repo opt-ins are separate, still-pending surfaces.
 *
 * Defaults are conservative: the cache is DISABLED unless a caller
 * enables it (`enabled: true`), entries expire by TTL, and every
 * read reports `createdAt` so callers can mark data stale instead
 * of presenting it as live. The service worker never stores repo
 * data (shell only) — this store is the only offline repo-data path.
 */

/** One stored (ciphertext) entry as persisted by a KV backend. */
export interface StoredOfflineEntry {
  key: string;
  repoId: string;
  createdAt: number;
  expiresAt: number;
  /** base64(iv ‖ AES-GCM ciphertext of the JSON value) */
  cipherB64: string;
}

/** Minimal KV contract; IndexedDB in production, memory in tests. */
export interface OfflineKvStorage {
  getEntry(key: string): Promise<StoredOfflineEntry | null>;
  setEntry(entry: StoredOfflineEntry): Promise<void>;
  deleteEntry(key: string): Promise<void>;
  listEntries(): Promise<StoredOfflineEntry[]>;
  getKey(): Promise<CryptoKey | null>;
  setKey(key: CryptoKey): Promise<void>;
  deleteKey(): Promise<void>;
}

/** A decrypted cache hit. Callers mark it stale when serving offline. */
export interface OfflineCacheHit<T> {
  value: T;
  createdAt: number;
  expiresAt: number;
}

const DB_NAME = "mygitui-offline";
const DB_VERSION = 1;
const ENTRIES_STORE = "entries";
const KEYS_STORE = "keys";
const KEY_ID = "aes-gcm-v1";
const IV_BYTES = 12;

/** In-memory KV storage (tests; also a no-IndexedDB fallback). */
export function createMemoryOfflineStorage(): OfflineKvStorage {
  const entries = new Map<string, StoredOfflineEntry>();
  let key: CryptoKey | null = null;
  return {
    async getEntry(k) {
      return entries.get(k) ?? null;
    },
    async setEntry(e) {
      entries.set(e.key, e);
    },
    async deleteEntry(k) {
      entries.delete(k);
    },
    async listEntries() {
      return [...entries.values()];
    },
    async getKey() {
      return key;
    },
    async setKey(k) {
      key = k;
    },
    async deleteKey() {
      key = null;
    },
  };
}

/** IndexedDB-backed KV storage (browser + Tauri webviews). */
export function createIndexedDbOfflineStorage(): OfflineKvStorage {
  const openDb = (): Promise<IDBDatabase> =>
    new Promise((resolve, reject) => {
      const request = indexedDB.open(DB_NAME, DB_VERSION);
      request.onupgradeneeded = () => {
        const db = request.result;
        if (!db.objectStoreNames.contains(ENTRIES_STORE)) {
          db.createObjectStore(ENTRIES_STORE, { keyPath: "key" });
        }
        if (!db.objectStoreNames.contains(KEYS_STORE)) {
          db.createObjectStore(KEYS_STORE);
        }
      };
      request.onsuccess = () => resolve(request.result);
      request.onerror = () => reject(request.error);
    });

  const requestToPromise = <T>(request: IDBRequest<T>): Promise<T> =>
    new Promise((resolve, reject) => {
      request.onsuccess = () => resolve(request.result);
      request.onerror = () => reject(request.error);
    });

  return {
    async getEntry(key) {
      const db = await openDb();
      try {
        return (
          (await requestToPromise(
            db.transaction(ENTRIES_STORE).objectStore(ENTRIES_STORE).get(key),
          )) ?? null
        );
      } finally {
        db.close();
      }
    },
    async setEntry(entry) {
      const db = await openDb();
      try {
        await requestToPromise(
          db.transaction(ENTRIES_STORE, "readwrite").objectStore(ENTRIES_STORE).put(entry),
        );
      } finally {
        db.close();
      }
    },
    async deleteEntry(key) {
      const db = await openDb();
      try {
        await requestToPromise(
          db.transaction(ENTRIES_STORE, "readwrite").objectStore(ENTRIES_STORE).delete(key),
        );
      } finally {
        db.close();
      }
    },
    async listEntries() {
      const db = await openDb();
      try {
        return await requestToPromise(
          db.transaction(ENTRIES_STORE).objectStore(ENTRIES_STORE).getAll(),
        );
      } finally {
        db.close();
      }
    },
    async getKey() {
      const db = await openDb();
      try {
        return (
          (await requestToPromise(
            db.transaction(KEYS_STORE).objectStore(KEYS_STORE).get(KEY_ID),
          )) ?? null
        );
      } finally {
        db.close();
      }
    },
    async setKey(key) {
      const db = await openDb();
      try {
        await requestToPromise(
          db.transaction(KEYS_STORE, "readwrite").objectStore(KEYS_STORE).put(key, KEY_ID),
        );
      } finally {
        db.close();
      }
    },
    async deleteKey() {
      const db = await openDb();
      try {
        await requestToPromise(
          db.transaction(KEYS_STORE, "readwrite").objectStore(KEYS_STORE).delete(KEY_ID),
        );
      } finally {
        db.close();
      }
    },
  };
}

function bytesToB64(bytes: Uint8Array): string {
  let bin = "";
  for (const byte of bytes) bin += String.fromCharCode(byte);
  return btoa(bin);
}

function b64ToBytes(b64: string): Uint8Array {
  const bin = atob(b64);
  const bytes = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
  return bytes;
}

export interface OfflineCacheOptions {
  /** Defaults false (spec Q63): opted-in per deployment/profile. */
  enabled?: boolean;
  storage?: OfflineKvStorage;
  now?: () => number;
}

/**
 * Encrypted, TTL'd, per-repo offline cache. All operations are
 * fail-closed: disabled, missing key material, tampered ciphertext,
 * expired entries, and storage errors read as cache misses (never
 * throws on the read path — an offline fallback must not crash the
 * app harder than the outage already did).
 */
export class OfflineCache {
  readonly #enabled: boolean;
  readonly #storage: OfflineKvStorage;
  readonly #now: () => number;

  constructor(opts: OfflineCacheOptions = {}) {
    this.#enabled = opts.enabled ?? false;
    this.#storage = opts.storage ?? createIndexedDbOfflineStorage();
    this.#now = opts.now ?? Date.now;
  }

  get enabled(): boolean {
    return this.#enabled;
  }

  async #key(create: boolean): Promise<CryptoKey | null> {
    const existing = await this.#storage.getKey();
    if (existing) return existing;
    if (!create) return null;
    const key = await crypto.subtle.generateKey(
      { name: "AES-GCM", length: 256 },
      false,
      ["encrypt", "decrypt"],
    );
    await this.#storage.setKey(key);
    return key;
  }

  /** Stores `value` under `key` scoped to `repoId` for `ttlMs`. */
  async put(key: string, repoId: string, value: unknown, ttlMs: number): Promise<void> {
    if (!this.#enabled || ttlMs <= 0) return;
    try {
      const cryptoKey = await this.#key(true);
      if (!cryptoKey) return;
      const iv = crypto.getRandomValues(new Uint8Array(IV_BYTES));
      const plaintext = new TextEncoder().encode(JSON.stringify(value));
      const cipher = new Uint8Array(
        await crypto.subtle.encrypt({ name: "AES-GCM", iv }, cryptoKey, plaintext),
      );
      const packed = new Uint8Array(iv.length + cipher.length);
      packed.set(iv, 0);
      packed.set(cipher, iv.length);
      const now = this.#now();
      await this.#storage.setEntry({
        key,
        repoId,
        createdAt: now,
        expiresAt: now + ttlMs,
        cipherB64: bytesToB64(packed),
      });
    } catch {
      // Fail closed: an unwritable cache degrades to always-online.
    }
  }

  /**
   * Reads and decrypts `key`. Returns null on miss, expiry (the
   * entry is purged), repo-scope mismatch, tamper, or missing key.
   */
  async get<T>(key: string, repoId?: string): Promise<OfflineCacheHit<T> | null> {
    if (!this.#enabled) return null;
    try {
      const entry = await this.#storage.getEntry(key);
      if (!entry) return null;
      if (repoId !== undefined && entry.repoId !== repoId) return null;
      if (this.#now() >= entry.expiresAt) {
        await this.#storage.deleteEntry(key);
        return null;
      }
      const cryptoKey = await this.#key(false);
      if (!cryptoKey) return null;
      const packed = b64ToBytes(entry.cipherB64);
      if (packed.length <= IV_BYTES) return null;
      const plaintext = await crypto.subtle.decrypt(
        { name: "AES-GCM", iv: packed.slice(0, IV_BYTES) },
        cryptoKey,
        packed.slice(IV_BYTES),
      );
      const value = JSON.parse(new TextDecoder().decode(plaintext)) as T;
      return { value, createdAt: entry.createdAt, expiresAt: entry.expiresAt };
    } catch {
      return null;
    }
  }

  /** Deletes every entry for one repository (per-repo control, Q63). */
  async clearRepo(repoId: string): Promise<void> {
    try {
      for (const entry of await this.#storage.listEntries()) {
        if (entry.repoId === repoId) await this.#storage.deleteEntry(entry.key);
      }
    } catch {
      // Best effort: a failed clear must not break unpair/teardown.
    }
  }

  /**
   * Crypto-shred: deletes the key AND all entries. Surviving
   * ciphertext copies (e.g. a profile backup) are unreadable
   * without the key — call on unpair/revocation detection.
   */
  async clearAll(): Promise<void> {
    try {
      for (const entry of await this.#storage.listEntries()) {
        await this.#storage.deleteEntry(entry.key);
      }
    } catch {
      // Best effort (see clearRepo).
    }
    try {
      await this.#storage.deleteKey();
    } catch {
      // Best effort (see clearRepo).
    }
  }
}

/**
 * Preference key for the opt-in offline cache (M6, Q18/Q63): the cache is
 * disabled unless the owner explicitly enables it in Remote Access
 * settings. The flag lives in `localStorage` next to the other client
 * prefs (`historyPrefs`); the encrypted payloads themselves live in
 * IndexedDB via {@link OfflineCache}.
 */
export const OFFLINE_CACHE_PREF_KEY = "mygitui.offlineCache.enabled";

/** True when the owner enabled the offline cache (`"1"` flag set). */
export function offlineCachePrefEnabled(
  storage: Pick<Storage, "getItem"> | null = null,
): boolean {
  try {
    const store = storage ?? globalThis.localStorage;
    return store?.getItem(OFFLINE_CACHE_PREF_KEY) === "1";
  } catch {
    return false;
  }
}

/**
 * Builds a cache whose enabled flag follows the preference. `clearAll()`
 * works regardless of the flag (crypto-shred on revoke/clear), so callers
 * can always construct one for teardown.
 */
export function createOfflineCacheFromPrefs(opts: {
  storage?: OfflineKvStorage;
} = {}): OfflineCache {
  return new OfflineCache({
    enabled: offlineCachePrefEnabled(),
    ...(opts.storage ? { storage: opts.storage } : {}),
  });
}
