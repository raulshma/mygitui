/**
 * Host checkout cache (ADR 0009): refresh success/failure semantics
 * (stale kept offline), persistence round-trip, member flattening.
 */
import { beforeEach, describe, expect, it, vi } from "vitest";
import { hostSessions } from "$lib/ipc/hosts";
import type { PairedHost } from "$lib/ipc/types";
import {
  GROUPING_SETTING_KEY,
  HOST_CHECKOUT_CACHE_KEY,
  HostCheckoutsStore,
  parseHostCache,
  unwrapList,
} from "./hostCheckouts.svelte";

vi.mock("$lib/ipc/hosts", () => ({
  hostSessions: vi.fn(),
}));

const mockHostSessions = vi.mocked(hostSessions);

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

const checkout = {
  checkout_id: "checkout_1",
  path: "/home/u/jellyplay",
  display_name: "jellyplay",
  last_opened: "2026-01-01T00:00:00Z",
  identity: { canonical_key: "github.com/acme/jellyplay", display_name: "acme/jellyplay" },
};

const hostA = { host_id: "host_a", display_name: "minipc" } as PairedHost;
const local = { host_id: "host_local", display_name: "this machine" } as PairedHost;

describe("HostCheckoutsStore", () => {
  beforeEach(() => {
    mockHostSessions.mockReset();
  });

  it("refresh success stores an online snapshot and persists it", async () => {
    const backing = storage();
    const store = new HostCheckoutsStore(backing);
    mockHostSessions.mockResolvedValue({
      sessions: [],
      checkouts: [checkout],
      host_id: "host_a",
    } as never);

    expect(await store.refreshHost("host_a")).toBe(true);
    const entry = store.entry("host_a");
    expect(entry?.online).toBe(true);
    expect(entry?.checkouts).toHaveLength(1);
    expect(entry?.fetchedAt).toBeGreaterThan(0);

    const restored = new HostCheckoutsStore(backing);
    expect(restored.entry("host_a")?.checkouts).toHaveLength(1);
  });

  it("refresh failure keeps the stale snapshot and records the error", async () => {
    const seeded = {
      host_a: { fetchedAt: 42, online: true, error: null, checkouts: [checkout], sessions: [] },
    };
    const store = new HostCheckoutsStore(
      storage({ [HOST_CHECKOUT_CACHE_KEY]: JSON.stringify(seeded) }),
    );
    mockHostSessions.mockRejectedValue(new Error("unreachable on all endpoints"));

    expect(await store.refreshHost("host_a")).toBe(false);
    const entry = store.entry("host_a");
    expect(entry?.online).toBe(false);
    expect(entry?.fetchedAt).toBe(42);
    expect(entry?.checkouts).toHaveLength(1);
    expect(entry?.error).toContain("unreachable");
  });

  it("members flatten hosts, local members use plain paths", async () => {
    const store = new HostCheckoutsStore(storage());
    mockHostSessions.mockImplementation(async (hostId: string) =>
      ({
        sessions: [],
        checkouts: [checkout],
        host_id: hostId,
      }) as never,
    );
    await store.refreshAll([hostA, local]);

    const members = store.members([hostA, local], "host_local");
    expect(members).toHaveLength(2);
    const remote = members.find((m) => m.source === "host")!;
    expect(remote.root).toBe("host://host_a/home/u/jellyplay");
    expect(remote.label).toBe("minipc");
    const localMember = members.find((m) => m.source === "local")!;
    expect(localMember.root).toBe("/home/u/jellyplay");
  });

  it("grouping setting defaults on and persists the opt-out", () => {
    const backing = storage();
    const store = new HostCheckoutsStore(backing);
    expect(store.groupingEnabled).toBe(true);
    store.setGroupingEnabled(false);
    expect(backing.data.get(GROUPING_SETTING_KEY)).toBe("0");
    expect(new HostCheckoutsStore(backing).groupingEnabled).toBe(false);
  });
});

describe("parseHostCache / unwrapList", () => {
  it("tolerates garbage and partial shapes", () => {
    expect(parseHostCache(null)).toEqual({ entries: {}, labels: {} });
    expect(parseHostCache("nope")).toEqual({ entries: {}, labels: {} });
    // Legacy bare-record shape (pre-labels) still parses as entries.
    expect(parseHostCache(JSON.stringify({ h: { checkouts: "x" } }))).toEqual({
      entries: {
        h: { fetchedAt: 0, online: false, error: null, checkouts: [], sessions: [] },
      },
      labels: {},
    });
  });

  it("unwraps daemon envelopes and passes arrays through", () => {
    expect(unwrapList([1, 2])).toEqual([1, 2]);
    expect(unwrapList({ checkouts: [1] })).toEqual([1]);
    expect(unwrapList({ sessions: [2] })).toEqual([2]);
    expect(unwrapList(42)).toBe(42);
  });
});
