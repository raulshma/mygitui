/**
 * Host resources store (ADR 0010): target resolution, polling sync
 * semantics (immediate fetch, host-switch reset, failure clears
 * numbers, device/disabled never fetch), dismissal episodes, and the
 * pure formatting/pressure helpers the chip renders from.
 */
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { HostResources } from "$lib/ipc/hosts";
import {
  HOST_PRESSURE_DISMISSALS_KEY,
  HostResourcesStore,
  chipText,
  formatBytes,
  parseDismissals,
  resolveHostTarget,
  untilTomorrowMs,
  type HostTarget,
} from "./hostResources.svelte";

function sample(overrides: Partial<HostResources> = {}): HostResources {
  return {
    sampledAtMs: 1_700_000_000_000,
    cpuPercent: 23.4,
    cpuCount: 8,
    memoryUsedBytes: 9 * 1024 ** 3,
    memoryTotalBytes: 16 * 1024 ** 3,
    loadAverageOne: 1.2,
    storage: { mount: "/home", freeBytes: 412 * 1024 ** 3, totalBytes: 1024 ** 4 },
    disks: [
      { mount: "/home", label: null, freeBytes: 412 * 1024 ** 3, totalBytes: 1024 ** 4 },
    ],
    pressure: {
      cpu: "none",
      memory: "none",
      io: "none",
      disk: "none",
      cpuSevereSinceMs: null,
      memorySevereSinceMs: null,
      ioSevereSinceMs: null,
      diskSevereSinceMs: null,
    },
    os: "linux",
    ...overrides,
  };
}

function severeMemory(since: number): Partial<HostResources> {
  return {
    pressure: {
      cpu: "none",
      memory: "severe",
      io: "none",
      disk: "none",
      cpuSevereSinceMs: null,
      memorySevereSinceMs: since,
      ioSevereSinceMs: null,
      diskSevereSinceMs: null,
    },
  };
}

function fakeStorage(initial: Record<string, string> = {}) {
  const data = new Map(Object.entries(initial));
  return {
    data,
    getItem: (k: string) => data.get(k) ?? null,
    setItem: (k: string, v: string) => {
      data.set(k, v);
    },
  };
}

const HOST_A: HostTarget = {
  key: "host:a:/repo",
  kind: "host",
  hostId: "a",
  deviceId: null,
  path: "/repo",
  label: "minipc",
};
const HOST_B: HostTarget = {
  key: "host:b:/repo",
  kind: "host",
  hostId: "b",
  deviceId: null,
  path: "/repo",
  label: "laptop",
};
const DEVICE: HostTarget = {
  key: "device:d1",
  kind: "device",
  hostId: null,
  deviceId: "d1",
  path: "/repo",
  label: "nas",
};

describe("resolveHostTarget", () => {
  const base = {
    localHostId: "local-1",
    localLabel: "this machine",
    labels: { a: "minipc" },
    deviceLabel: null,
  };

  it("paired-Host tab resolves to that Host + checkout path", () => {
    const t = resolveHostTarget({
      ...base,
      tab: { deviceId: null, hostId: "a", checkoutPath: "/work/repo", root: "host://a/work/repo" },
    });
    expect(t).toMatchObject({ kind: "host", hostId: "a", path: "/work/repo", label: "minipc" });
  });

  it("local tab and no-tab fall back to the Local Host", () => {
    const local = resolveHostTarget({
      ...base,
      tab: { deviceId: null, hostId: null, checkoutPath: null, root: "/home/me/repo" },
    });
    expect(local).toMatchObject({ hostId: "local-1", label: "this machine", path: "/home/me/repo" });
    const none = resolveHostTarget({ ...base, tab: null });
    expect(none).toMatchObject({ hostId: "local-1", path: null });
  });

  it("unresolved local id still labels Local Host", () => {
    const t = resolveHostTarget({ ...base, localHostId: null, tab: null });
    expect(t.hostId).toBeNull();
    expect(t.label).toBe("Local Host");
  });

  it("device tab resolves degraded with its label", () => {
    const t = resolveHostTarget({
      ...base,
      deviceLabel: "nas · 192.168.1.9",
      tab: { deviceId: "d1", hostId: null, checkoutPath: null, root: "ssh://d1/repo" },
    });
    expect(t).toMatchObject({ kind: "device", label: "nas · 192.168.1.9", hostId: null });
  });
});

describe("formatting", () => {
  it("formatBytes scales and trims", () => {
    expect(formatBytes(512)).toBe("512 B");
    expect(formatBytes(1536)).toBe("1.5 KiB");
    expect(formatBytes(9 * 1024 ** 3)).toBe("9 GiB");
    expect(formatBytes(412 * 1024 ** 3)).toBe("412 GiB");
    expect(formatBytes(-1)).toBe("—");
  });

  it("chipText composes the footer summary", () => {
    expect(chipText(sample(), "minipc")).toBe(
      "minipc · CPU 23% · RAM 9 GiB / 16 GiB · Disk 412 GiB free",
    );
  });
});

describe("HostResourcesStore", () => {
  let now: number;
  let storage: ReturnType<typeof fakeStorage>;
  let fetcher: ReturnType<
    typeof vi.fn<(hostId: string, path: string | null) => Promise<HostResources>>
  >;
  let deviceFetcher: ReturnType<
    typeof vi.fn<(deviceId: string, path: string | null) => Promise<HostResources>>
  >;
  let store: HostResourcesStore;

  beforeEach(() => {
    now = 1_700_000_000_000;
    storage = fakeStorage();
    fetcher = vi.fn(async () => sample());
    deviceFetcher = vi.fn(async () => sample());
    store = new HostResourcesStore({
      fetcher,
      deviceFetcher,
      storage,
      now: () => now,
      localStatusFetcher: async () => ({ host_id: "local-1", display_name: "this machine" }),
    });
  });

  it("sync fetches immediately and stores the sample", async () => {
    store.sync(HOST_A, true);
    await vi.waitFor(() => expect(store.resources).not.toBeNull());
    expect(fetcher).toHaveBeenCalledWith("a", "/repo");
    expect(store.resources?.cpuPercent).toBeCloseTo(23.4);
    expect(store.error).toBeNull();
  });

  it("re-syncing the same target does not refetch or re-register", async () => {
    store.sync(HOST_A, true);
    await vi.waitFor(() => expect(store.resources).not.toBeNull());
    store.sync(HOST_A, true);
    store.sync(HOST_A, true);
    expect(fetcher).toHaveBeenCalledTimes(1);
  });

  it("switching Host drops the old numbers synchronously", async () => {
    store.sync(HOST_A, true);
    await vi.waitFor(() => expect(store.resources).not.toBeNull());
    fetcher.mockImplementation(() => new Promise(() => {})); // B never answers
    store.sync(HOST_B, true);
    expect(store.resources).toBeNull();
    expect(store.target?.hostId).toBe("b");
  });

  it("a failed fetch clears numbers and records the error", async () => {
    store.sync(HOST_A, true);
    await vi.waitFor(() => expect(store.resources).not.toBeNull());
    fetcher.mockRejectedValue(new Error("connection refused"));
    await store.refresh();
    expect(store.resources).toBeNull();
    expect(store.error).toContain("connection refused");
  });

  it("device targets fetch via the SSH perf probe, not the daemon op", async () => {
    store.sync(DEVICE, true);
    await vi.waitFor(() => expect(store.resources).not.toBeNull());
    expect(deviceFetcher).toHaveBeenCalledWith("d1", "/repo");
    expect(fetcher).not.toHaveBeenCalled();
    expect(store.target?.kind).toBe("device");
    expect(store.resources?.cpuPercent).toBeCloseTo(23.4);
  });

  it("a failed device probe clears numbers and records the error", async () => {
    deviceFetcher.mockRejectedValue(new Error("device perf probe failed (exit 1)"));
    store.sync(DEVICE, true);
    await vi.waitFor(() => expect(store.error).not.toBeNull());
    expect(store.resources).toBeNull();
    expect(store.error).toContain("device perf probe failed");
    expect(store.target?.kind).toBe("device");
  });

  it("disabled sync stops the lane and clears state", async () => {
    store.sync(HOST_A, true);
    await vi.waitFor(() => expect(store.resources).not.toBeNull());
    store.sync(HOST_A, false);
    expect(store.target).toBeNull();
    expect(store.resources).toBeNull();
    expect(fetcher).toHaveBeenCalledTimes(1);
  });

  it("ensureLocalHost caches id + label", async () => {
    store.ensureLocalHost();
    await vi.waitFor(() => expect(store.localHostId).toBe("local-1"));
    expect(store.localLabel).toBe("this machine");
  });

  it("episode dismissal hides the warning until a new episode", async () => {
    fetcher.mockResolvedValue(sample(severeMemory(1000)));
    store.sync(HOST_A, true);
    await vi.waitFor(() => expect(store.resources).not.toBeNull());
    expect(store.severeKinds()).toEqual(["memory"]);

    store.dismissSevere("episode");
    expect(store.severeKinds()).toEqual([]);
    // Numbers stay (dismissal suppresses the warning, not the data).
    expect(store.resources).not.toBeNull();
    // Persisted for the next launch.
    expect(storage.data.has(HOST_PRESSURE_DISMISSALS_KEY)).toBe(true);

    // A new severe episode (new stamp) re-warns.
    fetcher.mockResolvedValue(sample(severeMemory(2000)));
    await store.refresh();
    expect(store.severeKinds()).toEqual(["memory"]);
  });

  it("timed dismissal expires", async () => {
    fetcher.mockResolvedValue(sample(severeMemory(1000)));
    store.sync(HOST_A, true);
    await vi.waitFor(() => expect(store.resources).not.toBeNull());
    store.dismissSevere("hour");
    expect(store.severeKinds()).toEqual([]);
    now += 3_600_001;
    expect(store.severeKinds()).toEqual(["memory"]);
  });
});

describe("dismissal persistence helpers", () => {
  it("parseDismissals drops malformed payloads", () => {
    expect(parseDismissals(null)).toEqual({});
    expect(parseDismissals("not json")).toEqual({});
    expect(parseDismissals(JSON.stringify({ "h:cpu": { episodeMs: 5, untilMs: null } }))).toEqual({
      "h:cpu": { episodeMs: 5, untilMs: null },
    });
    expect(parseDismissals(JSON.stringify({ "h:cpu": "junk" }))).toEqual({});
  });

  it("untilTomorrowMs lands on the next midnight", () => {
    const t = new Date(2026, 5, 15, 13, 30, 0).getTime();
    expect(new Date(untilTomorrowMs(t)).getTime()).toBe(new Date(2026, 5, 16, 0, 0, 0).getTime());
  });
});
