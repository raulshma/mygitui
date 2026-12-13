/**
 * Client-derived repository-identity cache (ADR 0009 Phase 2):
 * record/lookup semantics, change detection, persistence round-trip,
 * and defensive parsing of corrupted stored state.
 */
import { describe, expect, it } from "vitest";
import {
  REPOSITORY_IDENTITY_CACHE_KEY,
  RepositoryIdentityCacheStore,
  identitiesEqual,
  parseIdentityCache,
} from "./repositoryIdentityCache.svelte";

function storage(initial: Record<string, string> = {}) {
  const data = new Map(Object.entries(initial));
  return {
    data,
    getItem: (k: string) => data.get(k) ?? null,
    setItem: (k: string, v: string) => {
      data.set(k, v);
    },
  };
}

const SSH_ROOT = "ssh://dev-1/home/u/jellyplay";
const identity = {
  canonical_key: "github.com/acme/jellyplay",
  display_name: "acme/jellyplay",
  origin_key: null,
  remote_url: "git@github.com:acme/jellyplay.git",
};

describe("RepositoryIdentityCacheStore", () => {
  it("records and looks up identities by root, persisting across instances", () => {
    const backing = storage();
    const store = new RepositoryIdentityCacheStore(backing);

    expect(store.identityFor(SSH_ROOT)).toBeNull();
    expect(store.record(SSH_ROOT, identity)).toBe(true);
    expect(store.identityFor(SSH_ROOT)).toEqual(identity);
    expect(store.keyFor(SSH_ROOT)).toBe("github.com/acme/jellyplay");

    const restored = new RepositoryIdentityCacheStore(backing);
    expect(restored.identityFor(SSH_ROOT)).toEqual(identity);
  });

  it("reports change only on a real difference", () => {
    const store = new RepositoryIdentityCacheStore(storage());
    expect(store.record(SSH_ROOT, identity)).toBe(true);
    expect(store.record(SSH_ROOT, { ...identity })).toBe(false);
    expect(
      store.record(SSH_ROOT, {
        ...identity,
        remote_url: "https://github.com/acme/jellyplay.git",
      }),
    ).toBe(true);
    expect(store.record("", identity)).toBe(false);
  });

  it("recordRemoteUrl derives the identity from one URL", () => {
    const store = new RepositoryIdentityCacheStore(storage());
    expect(store.recordRemoteUrl(SSH_ROOT, "git@github.com:acme/jellyplay.git")).toBe(true);
    expect(store.keyFor(SSH_ROOT)).toBe("github.com/acme/jellyplay");
    // Same repository spelled another way: canonical identity equal
    // modulo the stored primary URL, which DOES change.
    expect(store.recordRemoteUrl(SSH_ROOT, "https://github.com/acme/jellyplay")).toBe(true);
    expect(store.recordRemoteUrl(SSH_ROOT, "/local/path")).toBe(false);
    expect(store.recordRemoteUrl(SSH_ROOT, null)).toBe(false);
  });

  it("forget and clear drop entries and persist the result", () => {
    const backing = storage();
    const store = new RepositoryIdentityCacheStore(backing);
    store.record(SSH_ROOT, identity);
    store.record("/home/u/jellyplay", identity);

    expect(store.forget(SSH_ROOT)).toBe(true);
    expect(store.forget(SSH_ROOT)).toBe(false);
    expect(store.identityFor(SSH_ROOT)).toBeNull();

    store.clear();
    expect(store.identityFor("/home/u/jellyplay")).toBeNull();
    const restored = new RepositoryIdentityCacheStore(backing);
    expect(Object.keys(restored.entries)).toHaveLength(0);
  });

  it("parses defensively: junk roots and malformed values drop out", () => {
    const parsed = parseIdentityCache(
      JSON.stringify({
        [SSH_ROOT]: identity,
        "/bad": { canonical_key: "", display_name: "x/y" },
        "/bad2": "nope",
        "/bad3": { canonical_key: "h/o/r" },
        "/ok": {
          canonical_key: "example.com/o/r",
          display_name: "o/r",
          origin_key: 42,
          remote_url: null,
        },
      }),
    );
    expect(Object.keys(parsed).sort()).toEqual([SSH_ROOT, "/ok"].sort());
    expect(parsed["/ok"]).toEqual({
      canonical_key: "example.com/o/r",
      display_name: "o/r",
      origin_key: null,
      remote_url: null,
    });
    expect(parseIdentityCache("not json")).toEqual({});
    expect(parseIdentityCache(null)).toEqual({});
    expect(parseIdentityCache("42")).toEqual({});
  });

  it("tolerates a throwing storage", () => {
    const throwing = {
      getItem: () => {
        throw new Error("blocked");
      },
      setItem: () => {
        throw new Error("full");
      },
    };
    const store = new RepositoryIdentityCacheStore(throwing);
    expect(store.record(SSH_ROOT, identity)).toBe(true);
    expect(store.identityFor(SSH_ROOT)).toEqual(identity);
  });

  it("identitiesEqual compares every wire field", () => {
    expect(identitiesEqual(identity, { ...identity })).toBe(true);
    expect(identitiesEqual(identity, { ...identity, origin_key: "x/y" })).toBe(false);
    expect(identitiesEqual(identity, null)).toBe(false);
    expect(identitiesEqual(null, null)).toBe(true);
    expect(
      identitiesEqual(
        { ...identity, origin_key: undefined },
        { ...identity, origin_key: null },
      ),
    ).toBe(true);
  });
});
