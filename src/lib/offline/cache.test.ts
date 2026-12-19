import { webcrypto } from "node:crypto";
import { beforeAll, describe, expect, it } from "vitest";
import {
  createMemoryOfflineStorage,
  createOfflineCacheFromPrefs,
  OFFLINE_CACHE_PREF_KEY,
  offlineCachePrefEnabled,
  OfflineCache,
  type OfflineKvStorage,
} from "./cache";

// jsdom may not expose WebCrypto.subtle; borrow Node's (the module
// uses only the standard `crypto.subtle` + getRandomValues surface).
beforeAll(() => {
  if (!globalThis.crypto?.subtle) {
    Object.defineProperty(globalThis, "crypto", { value: webcrypto, configurable: true });
  }
});

function fakeClock(start = 1_000_000) {
  let now = start;
  return {
    now: () => now,
    advance: (ms: number) => {
      now += ms;
    },
  };
}

describe("OfflineCache (M6 encrypted offline cache)", () => {
  it("stays inert while disabled (default): put/get no-op, nothing stored", async () => {
    const storage = createMemoryOfflineStorage();
    const cache = new OfflineCache({ storage });
    expect(cache.enabled).toBe(false);
    await cache.put("log:repo", "repo-1", { commits: [1] }, 60_000);
    expect(await storage.listEntries()).toHaveLength(0);
    expect(await cache.get("log:repo")).toBeNull();
  });

  it("round-trips a value with repo scope + timestamps", async () => {
    const clock = fakeClock();
    const cache = new OfflineCache({
      enabled: true,
      storage: createMemoryOfflineStorage(),
      now: clock.now,
    });
    await cache.put("log:repo-1", "repo-1", { commits: ["a", "b"] }, 60_000);
    const hit = await cache.get<{ commits: string[] }>("log:repo-1", "repo-1");
    expect(hit?.value).toEqual({ commits: ["a", "b"] });
    expect(hit?.createdAt).toBe(1_000_000);
    expect(hit?.expiresAt).toBe(1_060_000);
    // Repo-scope mismatch never crosses repositories.
    expect(await cache.get("log:repo-1", "repo-2")).toBeNull();
  });

  it("never stores plaintext: ciphertext hides the payload", async () => {
    const storage = createMemoryOfflineStorage();
    const cache = new OfflineCache({ enabled: true, storage, now: fakeClock().now });
    await cache.put("k", "repo-1", { secret: "hunter2-secret-marker" }, 60_000);
    const [entry] = await storage.listEntries();
    expect(entry?.cipherB64).not.toContain("hunter2");
    expect(entry?.cipherB64).not.toContain("secret");
  });

  it("expired entries miss and are purged", async () => {
    const clock = fakeClock();
    const storage = createMemoryOfflineStorage();
    const cache = new OfflineCache({ enabled: true, storage, now: clock.now });
    await cache.put("k", "repo-1", 42, 1_000);
    clock.advance(1_001);
    expect(await cache.get("k")).toBeNull();
    expect(await storage.listEntries()).toHaveLength(0);
  });

  it("tampered ciphertext reads as a miss, never throws", async () => {
    const storage = createMemoryOfflineStorage();
    const cache = new OfflineCache({ enabled: true, storage, now: fakeClock().now });
    await cache.put("k", "repo-1", { v: 1 }, 60_000);
    const [entry] = await storage.listEntries();
    const tampered = { ...entry!, cipherB64: `${entry!.cipherB64.slice(0, -4)}AAAA` };
    await storage.setEntry(tampered);
    expect(await cache.get("k")).toBeNull();
  });

  it("clearRepo deletes only that repo's entries", async () => {
    const storage = createMemoryOfflineStorage();
    const cache = new OfflineCache({ enabled: true, storage, now: fakeClock().now });
    await cache.put("a", "repo-1", 1, 60_000);
    await cache.put("b", "repo-2", 2, 60_000);
    await cache.clearRepo("repo-1");
    expect(await cache.get("a")).toBeNull();
    expect((await cache.get<number>("b"))?.value).toBe(2);
  });

  it("clearAll crypto-shreds: surviving ciphertext is unreadable", async () => {
    const storage = createMemoryOfflineStorage();
    const cache = new OfflineCache({ enabled: true, storage, now: fakeClock().now });
    await cache.put("k", "repo-1", { v: "gone" }, 60_000);
    const [orphan] = await storage.listEntries();

    await cache.clearAll();
    expect(await storage.listEntries()).toHaveLength(0);
    expect(await storage.getKey()).toBeNull();

    // Even if an attacker restores the ciphertext copy, the deleted
    // key means the next read is a miss (a fresh key is only minted
    // on put, and cannot decrypt the orphan).
    await storage.setEntry(orphan!);
    expect(await cache.get("k")).toBeNull();
  });

  it("storage failures fail closed (get → null, put → no throw)", async () => {
    const broken: OfflineKvStorage = {
      getEntry: async () => {
        throw new Error("idb gone");
      },
      setEntry: async () => {
        throw new Error("idb gone");
      },
      deleteEntry: async () => {
        throw new Error("idb gone");
      },
      listEntries: async () => {
        throw new Error("idb gone");
      },
      getKey: async () => {
        throw new Error("idb gone");
      },
      setKey: async () => {
        throw new Error("idb gone");
      },
      deleteKey: async () => {
        throw new Error("idb gone");
      },
    };
    const cache = new OfflineCache({ enabled: true, storage: broken });
    await expect(cache.put("k", "r", 1, 1000)).resolves.toBeUndefined();
    expect(await cache.get("k")).toBeNull();
    await expect(cache.clearAll()).resolves.toBeUndefined();
  });
});

describe("offline-cache preference helpers (M6)", () => {
  function prefStorage(initial: Record<string, string> = {}) {
    const map = new Map(Object.entries(initial));
    return {
      getItem: (k: string) => map.get(k) ?? null,
      setItem: (k: string, v: string) => void map.set(k, v),
      removeItem: (k: string) => void map.delete(k),
      map,
    };
  }

  it("is disabled unless the flag is exactly \"1\"", () => {
    expect(offlineCachePrefEnabled(prefStorage())).toBe(false);
    expect(
      offlineCachePrefEnabled(
        prefStorage({ [OFFLINE_CACHE_PREF_KEY]: "0" }),
      ),
    ).toBe(false);
    expect(
      offlineCachePrefEnabled(
        prefStorage({ [OFFLINE_CACHE_PREF_KEY]: "1" }),
      ),
    ).toBe(true);
  });

  it("createOfflineCacheFromPrefs follows the flag, and clearAll shreds even while disabled", async () => {
    const storage = createMemoryOfflineStorage();
    try {
      globalThis.localStorage.removeItem(OFFLINE_CACHE_PREF_KEY);
      // Disabled by default: puts are inert.
      const off = createOfflineCacheFromPrefs({ storage });
      expect(off.enabled).toBe(false);
      await off.put("log:repo", "repo", { pages: 1 }, 60_000);
      expect(await storage.listEntries()).toHaveLength(0);

      // Enable the flag the way the settings toggle does.
      globalThis.localStorage.setItem(OFFLINE_CACHE_PREF_KEY, "1");
      const on = createOfflineCacheFromPrefs({ storage });
      expect(on.enabled).toBe(true);
      await on.put("log:repo", "repo", { pages: 1 }, 60_000);
      expect(await storage.listEntries()).toHaveLength(1);

      // Disable again, then shred via a pref-built (disabled) instance:
      // revocation teardown must work regardless of the toggle.
      globalThis.localStorage.removeItem(OFFLINE_CACHE_PREF_KEY);
      await createOfflineCacheFromPrefs({ storage }).clearAll();
      expect(await storage.listEntries()).toHaveLength(0);
      expect(await on.get("log:repo")).toBeNull();
    } finally {
      globalThis.localStorage.removeItem(OFFLINE_CACHE_PREF_KEY);
    }
  });
});
