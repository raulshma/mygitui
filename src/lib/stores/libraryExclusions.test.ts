import { describe, expect, it } from "vitest";
import {
  LibraryExclusionsStore,
  parseLibraryExclusions,
  LIBRARY_EXCLUSIONS_KEY,
} from "./libraryExclusions.svelte";
import type { StorageLike } from "$lib/state/persist";

function fakeStorage(): StorageLike & {
  store: Map<string, string>;
  removeItem(key: string): void;
} {
  const store = new Map<string, string>();
  return {
    store,
    getItem: (key) => store.get(key) ?? null,
    setItem: (key, value) => void store.set(key, value),
    removeItem: (key) => void store.delete(key),
  };
}

describe("LibraryExclusionsStore", () => {
  it("add/has/forget round-trip with path normalization", () => {
    const store = new LibraryExclusionsStore(null);
    expect(store.has("/repos/alpha")).toBe(false);
    expect(store.add("/repos/alpha")).toBe(true);
    expect(store.add("/repos/alpha")).toBe(false);
    expect(store.has("/repos/alpha/")).toBe(true);
    expect(store.has("/repos/beta")).toBe(false);
    expect(store.forget("/repos/alpha")).toBe(true);
    expect(store.forget("/repos/alpha")).toBe(false);
    expect(store.has("/repos/alpha")).toBe(false);
  });

  it("ignores empty roots", () => {
    const store = new LibraryExclusionsStore(null);
    expect(store.add("")).toBe(false);
    expect(store.list()).toEqual([]);
  });

  it("persists across instances over one storage", () => {
    const storage = fakeStorage();
    const first = new LibraryExclusionsStore(storage);
    first.add("/repos/alpha");
    first.add("/repos/beta");
    expect(storage.store.has(LIBRARY_EXCLUSIONS_KEY)).toBe(true);

    const second = new LibraryExclusionsStore(storage);
    expect(second.list()).toEqual(["/repos/alpha", "/repos/beta"]);
    expect(second.has("/repos/beta")).toBe(true);
  });

  it("clear drops state and storage", () => {
    const storage = fakeStorage();
    const store = new LibraryExclusionsStore(storage);
    store.add("/repos/alpha");
    store.clear();
    expect(store.list()).toEqual([]);
    expect(storage.store.has(LIBRARY_EXCLUSIONS_KEY)).toBe(false);
    expect(new LibraryExclusionsStore(storage).list()).toEqual([]);
  });

  it("malformed persisted data re-defaults to empty", () => {
    const storage = fakeStorage();
    storage.store.set(LIBRARY_EXCLUSIONS_KEY, "{nope");
    expect(new LibraryExclusionsStore(storage).list()).toEqual([]);
  });
});

describe("parseLibraryExclusions", () => {
  it("accepts a string list, drops junk and duplicates", () => {
    expect(parseLibraryExclusions(["/a", "", 42, "/a", "/b", null])).toEqual([
      "/a",
      "/b",
    ]);
  });

  it("rejects non-arrays", () => {
    expect(parseLibraryExclusions("nope")).toBeNull();
    expect(parseLibraryExclusions({})).toBeNull();
    expect(parseLibraryExclusions(null)).toBeNull();
  });
});
