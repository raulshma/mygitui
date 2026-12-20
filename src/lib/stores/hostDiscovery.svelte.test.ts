/**
 * LAN Host discovery store (`hostDiscovery.svelte.ts`): the browse runs
 * only while it is wanted, visible and permitted; Hosts arrive as
 * events; a browse that ends on its own is retried with backoff.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  DISCOVERY_RETRY_DELAYS_MS,
  HostDiscoveryStore,
  upsertDiscovered,
} from "./hostDiscovery.svelte";
import type { HostDiscoveryDeps } from "./hostDiscovery.svelte";
import type { DiscoveredHost } from "$lib/ipc/client";
import type { LanAccess } from "$lib/android/lan";

function discovered(
  hostId: string,
  displayName = hostId,
  address = "192.168.1.20",
): DiscoveredHost {
  return {
    host_id: hostId,
    display_name: displayName,
    fingerprint: "AB12CD34EF560078",
    address,
    port: 9410,
    addresses: [address],
    fullname: `mygitui-${hostId}._mygitui._tcp.local.`,
  };
}

const OPEN: LanAccess = { required: false, granted: true, canAsk: false, shouldExplain: false };
const DENIED: LanAccess = { required: true, granted: false, canAsk: true, shouldExplain: false };

type Handlers = {
  discovered?: (host: DiscoveredHost) => void;
  lost?: (event: { host_id: string }) => void;
  refreshed?: (event: { host_id: string; address: string; port: number }) => void;
  stopped?: (event: { error?: string | null }) => void;
};

function harness(options: { access?: LanAccess; available?: boolean } = {}) {
  const handlers: Handlers = {};
  let hidden = false;
  let onVisibility: (() => void) | null = null;
  const deps: HostDiscoveryDeps = {
    available: options.available ?? true,
    start: vi.fn(async () => ({ watching: true, hosts: [], error: null })),
    stop: vi.fn(async () => undefined),
    onDiscovered: vi.fn(async (cb) => {
      handlers.discovered = cb;
      return () => {};
    }),
    onLost: vi.fn(async (cb) => {
      handlers.lost = cb;
      return () => {};
    }),
    onEndpointRefreshed: vi.fn(async (cb) => {
      handlers.refreshed = cb;
      return () => {};
    }),
    onStopped: vi.fn(async (cb) => {
      handlers.stopped = cb;
      return () => {};
    }),
    lanAccess: vi.fn(async () => options.access ?? OPEN),
    requestLanAccess: vi.fn(async () => options.access ?? OPEN),
    openAppSettings: vi.fn(async () => true),
    isHidden: () => hidden,
    onVisibilityChange: (cb) => {
      onVisibility = cb;
      return () => {};
    },
  };
  const store = new HostDiscoveryStore(deps);
  return {
    store,
    deps,
    handlers,
    /** Flips the document's visibility and fires the change, as the DOM would. */
    setHidden(on: boolean): void {
      hidden = on;
      onVisibility?.();
    },
  };
}

/** Lets every enqueued pass run to completion. */
async function settle(): Promise<void> {
  for (let i = 0; i < 12; i++) await Promise.resolve();
}

let current: HostDiscoveryStore | null = null;

beforeEach(() => {
  vi.useFakeTimers();
});

afterEach(() => {
  current?.dispose();
  current = null;
  vi.useRealTimers();
});

describe("upsertDiscovered", () => {
  it("inserts by display name and replaces by host id", () => {
    const a = discovered("host_a", "Studio");
    const b = discovered("host_b", "Attic");
    let hosts = upsertDiscovered([], a);
    hosts = upsertDiscovered(hosts, b);
    expect(hosts.map((h) => h.host_id)).toEqual(["host_b", "host_a"]);
    const moved = discovered("host_a", "Studio", "192.168.1.30");
    hosts = upsertDiscovered(hosts, moved);
    expect(hosts.map((h) => h.host_id)).toEqual(["host_b", "host_a"]);
    expect(hosts[1].address).toBe("192.168.1.30");
  });
});

describe("HostDiscoveryStore", () => {
  it("does nothing until wanted", async () => {
    const h = harness();
    current = h.store;
    await settle();
    expect(h.deps.start).not.toHaveBeenCalled();
    expect(h.store.watching).toBe(false);
  });

  it("starts once when wanted and tracks the list from events", async () => {
    const h = harness();
    current = h.store;
    h.store.setWanted(true);
    h.store.setWanted(true);
    await settle();
    expect(h.deps.start).toHaveBeenCalledTimes(1);
    expect(h.store.watching).toBe(true);
    expect(h.store.looking).toBe(true);
    expect(h.store.blocked).toBeNull();

    h.handlers.discovered?.(discovered("host_a", "Studio"));
    h.handlers.discovered?.(discovered("host_b", "Attic"));
    expect(h.store.hosts.map((x) => x.host_id)).toEqual(["host_b", "host_a"]);
    expect(h.store.looking).toBe(false);

    // A record change replaces in place; a loss removes.
    h.handlers.discovered?.(discovered("host_a", "Studio", "10.0.0.9"));
    expect(h.store.hosts[1].address).toBe("10.0.0.9");
    expect(h.store.hosts).toHaveLength(2);
    h.handlers.lost?.({ host_id: "host_b" });
    expect(h.store.hosts.map((x) => x.host_id)).toEqual(["host_a"]);
  });

  it("stops and clears when no longer wanted, ignoring events in flight", async () => {
    const h = harness();
    current = h.store;
    h.store.setWanted(true);
    await settle();
    h.handlers.discovered?.(discovered("host_a"));
    expect(h.store.hosts).toHaveLength(1);

    h.store.setWanted(false);
    await settle();
    expect(h.deps.stop).toHaveBeenCalledTimes(1);
    expect(h.store.watching).toBe(false);
    expect(h.store.hosts).toHaveLength(0);

    // The session's last events may still be in flight: they change nothing.
    h.handlers.discovered?.(discovered("host_b"));
    h.handlers.stopped?.({ error: null });
    expect(h.store.hosts).toHaveLength(0);
    expect(h.store.error).toBeNull();
    expect(h.deps.start).toHaveBeenCalledTimes(1);
  });

  it("pauses while hidden and resumes when visible", async () => {
    const h = harness();
    current = h.store;
    h.store.setWanted(true);
    await settle();
    h.handlers.discovered?.(discovered("host_a"));

    h.setHidden(true);
    await settle();
    expect(h.deps.stop).toHaveBeenCalledTimes(1);
    expect(h.store.hosts).toHaveLength(0);

    h.setHidden(false);
    await settle();
    expect(h.deps.start).toHaveBeenCalledTimes(2);
    expect(h.store.watching).toBe(true);
  });

  it("pauses when the document is hidden without being told twice", async () => {
    const h = harness();
    current = h.store;
    h.store.setWanted(true);
    await settle();
    h.setHidden(true);
    h.store.setHidden(true);
    await settle();
    expect(h.deps.stop).toHaveBeenCalledTimes(1);
    expect(h.deps.start).toHaveBeenCalledTimes(1);
  });

  it("waits for the local-network permission instead of browsing behind it", async () => {
    const h = harness({ access: DENIED });
    current = h.store;
    h.store.setWanted(true);
    await settle();
    expect(h.deps.start).not.toHaveBeenCalled();
    expect(h.store.blocked).toBe("permission");
    expect(h.store.watching).toBe(false);

    const granted: LanAccess = {
      required: true,
      granted: true,
      canAsk: false,
      shouldExplain: false,
    };
    vi.mocked(h.deps.requestLanAccess).mockResolvedValueOnce(granted);
    vi.mocked(h.deps.lanAccess).mockResolvedValue(granted);
    await expect(h.store.requestAccess()).resolves.toBe(true);
    await settle();
    expect(h.deps.start).toHaveBeenCalledTimes(1);
    expect(h.store.blocked).toBeNull();
  });

  it("stays blocked when the permission is declined", async () => {
    const h = harness({ access: DENIED });
    current = h.store;
    h.store.setWanted(true);
    await settle();
    vi.mocked(h.deps.requestLanAccess).mockResolvedValueOnce({
      required: true,
      granted: false,
      canAsk: false,
      shouldExplain: false,
    });
    await expect(h.store.requestAccess()).resolves.toBe(false);
    await settle();
    expect(h.deps.start).not.toHaveBeenCalled();
    expect(h.store.blocked).toBe("permission");
    expect(h.store.access.canAsk).toBe(false);
  });

  it("reports a browse that ended on its own and retries with backoff", async () => {
    const h = harness();
    current = h.store;
    h.store.setWanted(true);
    await settle();
    h.handlers.discovered?.(discovered("host_a"));
    h.handlers.stopped?.({ error: "mDNS daemon stopped" });

    expect(h.store.watching).toBe(false);
    expect(h.store.hosts).toHaveLength(0);
    expect(h.store.error).toBe("mDNS daemon stopped");
    expect(h.deps.start).toHaveBeenCalledTimes(1);

    await vi.advanceTimersByTimeAsync(DISCOVERY_RETRY_DELAYS_MS[0] - 1);
    expect(h.deps.start).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(1);
    await settle();
    expect(h.deps.start).toHaveBeenCalledTimes(2);
    expect(h.store.error).toBeNull();
    expect(h.store.watching).toBe(true);
  });

  it("stops behind a browse that ended on its own, so what it held is released", async () => {
    const h = harness();
    current = h.store;
    h.store.setWanted(true);
    await settle();
    expect(h.deps.stop).not.toHaveBeenCalled();
    h.handlers.stopped?.({ error: "mDNS daemon stopped" });
    await settle();
    // The browse is over by itself; the stop is for the multicast lock.
    expect(h.deps.stop).toHaveBeenCalledTimes(1);

    // A start that fails is stopped the same way.
    vi.mocked(h.deps.start).mockRejectedValueOnce(new Error("mDNS daemon: socket"));
    await vi.advanceTimersByTimeAsync(DISCOVERY_RETRY_DELAYS_MS[0]);
    await settle();
    expect(h.deps.start).toHaveBeenCalledTimes(2);
    expect(h.deps.stop).toHaveBeenCalledTimes(2);

    // Going to the background behind it asks for nothing more.
    h.setHidden(true);
    await settle();
    expect(h.deps.stop).toHaveBeenCalledTimes(2);
  });

  it("lets the stop behind a dead browse land before starting again", async () => {
    const h = harness();
    current = h.store;
    let landStop!: () => void;
    vi.mocked(h.deps.stop).mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          landStop = resolve;
        }),
    );
    h.store.setWanted(true);
    await settle();
    h.handlers.stopped?.({ error: "mDNS daemon stopped" });
    h.store.rescan();
    await settle();
    await settle();
    // Starting now would be stopped by the stop still on its way.
    expect(h.deps.start).toHaveBeenCalledTimes(1);

    landStop();
    await settle();
    await settle();
    expect(h.deps.start).toHaveBeenCalledTimes(2);
    expect(h.deps.stop).toHaveBeenCalledTimes(1);
    expect(h.store.error).toBeNull();
    expect(h.store.watching).toBe(true);
  });

  it("backs off further each time a start fails or a browse dies", async () => {
    const h = harness();
    current = h.store;
    vi.mocked(h.deps.start).mockRejectedValue(new Error("mDNS daemon: socket"));
    h.store.setWanted(true);
    await settle();
    expect(h.store.error).toBe("mDNS daemon: socket");
    expect(h.store.watching).toBe(false);

    await vi.advanceTimersByTimeAsync(DISCOVERY_RETRY_DELAYS_MS[0]);
    await settle();
    expect(h.deps.start).toHaveBeenCalledTimes(2);
    await vi.advanceTimersByTimeAsync(DISCOVERY_RETRY_DELAYS_MS[0]);
    await settle();
    expect(h.deps.start).toHaveBeenCalledTimes(2);
    await vi.advanceTimersByTimeAsync(DISCOVERY_RETRY_DELAYS_MS[1] - DISCOVERY_RETRY_DELAYS_MS[0]);
    await settle();
    expect(h.deps.start).toHaveBeenCalledTimes(3);

    // Not wanted any more: no retry keeps running.
    h.store.setWanted(false);
    await settle();
    vi.mocked(h.deps.start).mockResolvedValue({ watching: true, hosts: [], error: null });
    await vi.advanceTimersByTimeAsync(DISCOVERY_RETRY_DELAYS_MS[2] * 2);
    await settle();
    expect(h.deps.start).toHaveBeenCalledTimes(3);
    expect(h.store.error).toBeNull();
  });

  it("rescan stops and starts again", async () => {
    const h = harness();
    current = h.store;
    h.store.setWanted(true);
    await settle();
    h.handlers.discovered?.(discovered("host_a"));
    h.store.rescan();
    await settle();
    expect(h.deps.stop).toHaveBeenCalledTimes(1);
    expect(h.deps.start).toHaveBeenCalledTimes(2);
    expect(h.store.hosts).toHaveLength(0);
    expect(h.store.watching).toBe(true);
  });

  it("takes over the list a running browse already has", async () => {
    const h = harness();
    current = h.store;
    const listed = discovered("host_a");
    vi.mocked(h.deps.start).mockResolvedValueOnce({
      watching: true,
      hosts: [listed],
      error: null,
    });
    h.store.setWanted(true);
    await settle();
    expect(h.store.hosts).toEqual([listed]);
  });

  it("records a paired Host endpoint the browse re-pointed", async () => {
    const h = harness();
    current = h.store;
    h.store.setWanted(true);
    await settle();
    h.handlers.refreshed?.({ host_id: "host_a", address: "192.168.1.30", port: 9410 });
    expect(h.store.refreshedFor("host_a")).toEqual({ address: "192.168.1.30", port: 9410 });
    expect(h.store.refreshedFor("host_b")).toBeUndefined();
    // The note belongs to one browse: a restart clears it.
    h.store.rescan();
    await settle();
    expect(h.store.refreshedFor("host_a")).toBeUndefined();
  });

  it("never starts where the Host commands do not exist", async () => {
    const h = harness({ available: false });
    current = h.store;
    h.store.setWanted(true);
    await settle();
    expect(h.deps.start).not.toHaveBeenCalled();
    expect(h.deps.lanAccess).not.toHaveBeenCalled();
    expect(h.store.watching).toBe(false);
  });
});
