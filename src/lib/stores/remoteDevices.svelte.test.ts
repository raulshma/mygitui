/**
 * Unit tests for the remote-devices store (`$lib/stores/remoteDevices`).
 * The IPC client is fully mocked (`vi.mock`) — no Tauri runtime is touched.
 * Prompt-queue behavior mirrors the AuthStore suites in `ops.svelte.test`.
 */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  deviceAdd,
  deviceAuthRespond,
  deviceConnect,
  deviceDisconnect,
  deviceForgetHostKey,
  deviceHostkeyRespond,
  deviceList,
  deviceRemove,
  deviceUpdate,
} from "$lib/ipc/client";
import { getToasts } from "$lib/toast";
import {
  POLL_SECS_DEFAULT,
  POLL_SECS_MAX,
  POLL_SECS_MIN,
  PROMPT_TIMEOUT_MS,
  REMOTE_DEVICE_COLOR_PRESETS,
  RESYNC_DEBOUNCE_MS,
  RemoteDeviceStore,
  autoConnectBackoffMs,
  deviceInputFromProfile,
  normalizeRemoteDeviceColor,
  parsePollSecs,
  remoteDeviceChipLabel,
  remoteDeviceTitle,
} from "$lib/stores/remoteDevices.svelte";
import type {
  DeviceInfo,
  DeviceProfile,
  DeviceStatus,
} from "$lib/ipc/types";

vi.mock("$lib/ipc/client", () => ({
  deviceAdd: vi.fn(),
  deviceAuthRespond: vi.fn(),
  deviceConnect: vi.fn(),
  deviceDisconnect: vi.fn(),
  deviceForgetHostKey: vi.fn(),
  deviceHostkeyRespond: vi.fn(),
  deviceList: vi.fn(),
  deviceRemove: vi.fn(),
  deviceUpdate: vi.fn(),
}));

const mockDeviceList = vi.mocked(deviceList);
const mockDeviceAdd = vi.mocked(deviceAdd);
const mockDeviceUpdate = vi.mocked(deviceUpdate);
const mockDeviceRemove = vi.mocked(deviceRemove);
const mockDeviceConnect = vi.mocked(deviceConnect);
const mockDeviceDisconnect = vi.mocked(deviceDisconnect);
const mockDeviceForgetHostKey = vi.mocked(deviceForgetHostKey);
const mockHostkeyRespond = vi.mocked(deviceHostkeyRespond);
const mockAuthRespond = vi.mocked(deviceAuthRespond);

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

function profile(id: string, name = id): DeviceProfile {
  return {
    id,
    name,
    host: `${name}.example.com`,
    port: 22,
    username: "deploy",
    auth: { kind: "password", key_path: null, has_passphrase: false },
    poll_secs: 5,
    auto_connect: false,
    color: null,
  };
}

function device(id: string, status: DeviceInfo["status"] = "disconnected"): DeviceInfo {
  return { profile: profile(id), status };
}

function hostkeyRequest(
  requestId: string,
  deviceId: string,
  status: "unknown" | "changed" = "unknown",
) {
  return {
    request_id: requestId,
    device_id: deviceId,
    host: "server.example.com",
    port: 22,
    algo: "ssh-ed25519",
    fingerprint: "SHA256:abc",
    status,
    pinned_fingerprint: status === "changed" ? "SHA256:old" : null,
  };
}

function authRequest(requestId: string, deviceId: string) {
  return {
    request_id: requestId,
    device_id: deviceId,
    kind: "device-password" as const,
    prompt: "Password:",
  };
}

beforeEach(() => {
  mockDeviceList.mockReset();
  mockDeviceAdd.mockReset();
  mockDeviceUpdate.mockReset();
  mockDeviceRemove.mockReset();
  mockDeviceConnect.mockReset();
  mockDeviceDisconnect.mockReset();
  mockDeviceForgetHostKey.mockReset();
  mockHostkeyRespond.mockReset();
  mockAuthRespond.mockReset();
  mockHostkeyRespond.mockResolvedValue(undefined);
  mockAuthRespond.mockResolvedValue(undefined);
});

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

describe("registry (load / add / update / remove)", () => {
  it("load fills the device list", async () => {
    mockDeviceList.mockResolvedValue([device("d1"), device("d2", "connected")]);
    const store = new RemoteDeviceStore();

    await store.load();

    expect(mockDeviceList).toHaveBeenCalledOnce();
    expect(store.devices).toHaveLength(2);
    expect(store.statusOf("d2")).toBe("connected");
  });

  it("load keeps the current list on failure (never throws) and sets loadError", async () => {
    mockDeviceList.mockRejectedValue(new Error("backend gone") as never);
    const store = new RemoteDeviceStore();
    await store.load();
    expect(store.devices).toEqual([]);
    expect(store.loadError).toBe("backend gone");

    // A later successful load clears the error (the home view's Retry).
    mockDeviceList.mockResolvedValue([device("d1")]);
    await store.load();
    expect(store.loadError).toBeNull();
    expect(store.devices).toHaveLength(1);
  });

  it("add appends, update replaces, remove drops the entry", async () => {
    mockDeviceList.mockResolvedValue([device("d1")]);
    const store = new RemoteDeviceStore();
    await store.load();

    mockDeviceAdd.mockResolvedValue(device("d2"));
    const added = await store.add(deviceInputFromProfile(profile("d2")));
    expect(added.profile.id).toBe("d2");
    expect(store.devices.map((d) => d.profile.id)).toEqual(["d1", "d2"]);

    const updated = { ...device("d1", "connected") };
    mockDeviceUpdate.mockResolvedValue(updated);
    await store.update(deviceInputFromProfile(profile("d1")));
    expect(store.byId("d1")?.status).toBe("connected");

    mockDeviceRemove.mockResolvedValue(undefined);
    await store.remove("d1");
    expect(mockDeviceRemove).toHaveBeenCalledWith("d1");
    expect(store.devices.map((d) => d.profile.id)).toEqual(["d2"]);
  });

  it("connect marks connecting then connected; failures fall back + toast", async () => {
    mockDeviceList.mockResolvedValue([device("d1")]);
    const store = new RemoteDeviceStore();
    await store.load();

    mockDeviceConnect.mockResolvedValue("connected");
    const first = store.connect("d1");
    expect(store.statusOf("d1")).toBe("connecting");
    await first;
    expect(store.statusOf("d1")).toBe("connected");
    expect(getToasts()).toEqual([]);

    mockDeviceConnect.mockRejectedValue(new Error("no route") as never);
    const errorsBefore = getToasts().filter((t) => t.kind === "error").length;
    await store.connect("d1");
    expect(store.statusOf("d1")).toBe("disconnected");
    expect(getToasts().filter((t) => t.kind === "error").length).toBe(
      errorsBefore + 1,
    );
  });

  it("disconnect sets the status even when the command fails", async () => {
    mockDeviceList.mockResolvedValue([device("d1", "connected")]);
    const store = new RemoteDeviceStore();
    await store.load();

    mockDeviceDisconnect.mockRejectedValue(new Error("already gone") as never);
    await store.disconnect("d1");
    expect(store.statusOf("d1")).toBe("disconnected");
  });

  it("disconnect during an in-flight connect does not clobber connecting", async () => {
    mockDeviceList.mockResolvedValue([device("d1")]);
    const store = new RemoteDeviceStore();
    await store.load();

    let resolveConnect: (value: DeviceStatus) => void = () => {};
    mockDeviceConnect.mockReturnValue(
      new Promise<DeviceStatus>((resolve) => {
        resolveConnect = resolve;
      }),
    );

    const connecting = store.connect("d1");
    expect(store.statusOf("d1")).toBe("connecting");

    await store.disconnect("d1");
    expect(mockDeviceDisconnect).toHaveBeenCalledWith("d1");
    // The optimistic patch yields: an in-flight connect owns the status
    // until it resolves (the chip must not flash "disconnected" mid-dial).
    expect(store.statusOf("d1")).toBe("connecting");

    resolveConnect("connected");
    await connecting;
    expect(store.statusOf("d1")).toBe("connected");
  });

  it("an authoritative device-status event wins over a mid-connect disconnect", async () => {
    mockDeviceList.mockResolvedValue([device("d1")]);
    const store = new RemoteDeviceStore();
    await store.load();

    let resolveConnect: (value: DeviceStatus) => void = () => {};
    mockDeviceConnect.mockReturnValue(
      new Promise<DeviceStatus>((resolve) => {
        resolveConnect = resolve;
      }),
    );

    const connecting = store.connect("d1");
    // The backend reported the (auto-reconnecting / torn-down) session
    // while the connect was in flight — the event, not the connect
    // completion, owns the final status.
    store.applyStatus({ device_id: "d1", status: "disconnected" });
    resolveConnect("connected");
    await connecting;
    expect(store.statusOf("d1")).toBe("disconnected");
  });

  it("applyStatus patches known devices; unknown ids schedule a re-sync", async () => {
    vi.useFakeTimers();
    try {
      const store = new RemoteDeviceStore();
      store.devices = [device("d1")];
      store.applyStatus({ device_id: "d1", status: "connected" });
      expect(store.statusOf("d1")).toBe("connected");

      // An event for a device the list doesn't know yet (boot race: the
      // dial started before load() landed) must not be dropped — the
      // backend only emits on change, so the stale status would stick
      // until the next reload.
      store.applyStatus({ device_id: "ghost", status: "connected" });
      store.applyStatus({ device_id: "ghost", status: "connecting" });
      expect(store.byId("ghost")).toBeNull();
      expect(mockDeviceList).not.toHaveBeenCalled();

      mockDeviceList.mockResolvedValue([
        device("d1"),
        device("ghost", "connected"),
      ]);
      // Debounced: the burst of unknown-id events costs one device_list.
      await vi.advanceTimersByTimeAsync(RESYNC_DEBOUNCE_MS);
      expect(mockDeviceList).toHaveBeenCalledOnce();
      expect(store.byId("ghost")?.status).toBe("connected");
    } finally {
      vi.useRealTimers();
    }
  });

  it("deviceInputFromProfile carries auto_connect", () => {
    expect(deviceInputFromProfile(profile("d1")).auto_connect).toBe(false);
    expect(
      deviceInputFromProfile({ ...profile("d1"), auto_connect: true })
        .auto_connect,
    ).toBe(true);
  });

  it("deviceInputFromProfile carries the custom icon color", () => {
    expect(deviceInputFromProfile(profile("d1")).color).toBeNull();
    expect(
      deviceInputFromProfile({ ...profile("d1"), color: "#F59E0B" }).color,
    ).toBe("#F59E0B");
  });

  it("normalizeRemoteDeviceColor canonicalizes hex and rejects junk", () => {
    expect(normalizeRemoteDeviceColor("#38BDF8")).toBe("#38bdf8");
    expect(normalizeRemoteDeviceColor(" #Ab3 ")).toBe("#aabb33");
    expect(normalizeRemoteDeviceColor("")).toBeNull();
    expect(normalizeRemoteDeviceColor("red")).toBeNull();
    expect(normalizeRemoteDeviceColor("#12345")).toBeNull();
    expect(normalizeRemoteDeviceColor("#gggggg")).toBeNull();
    expect(normalizeRemoteDeviceColor(null)).toBeNull();
    expect(normalizeRemoteDeviceColor(undefined)).toBeNull();
    for (const preset of REMOTE_DEVICE_COLOR_PRESETS) {
      expect(normalizeRemoteDeviceColor(preset)).toBe(preset);
    }
  });

  it("remoteDeviceChipLabel / remoteDeviceTitle name the device and its host", () => {
    const p = {
      ...profile("d1", "Pi server"),
      host: "192.168.1.42",
      port: 2222,
      username: "raul",
    };
    expect(remoteDeviceChipLabel(p)).toBe("Pi server · 192.168.1.42");
    expect(remoteDeviceTitle(p)).toBe("Pi server (raul@192.168.1.42:2222)");
    expect(remoteDeviceChipLabel(null)).toBeNull();
    expect(remoteDeviceTitle(undefined)).toBeNull();
    expect(remoteDeviceChipLabel({ ...p, name: "  " })).toBe("192.168.1.42");
    expect(remoteDeviceTitle({ ...p, name: "  " })).toBe(
      "raul@192.168.1.42:2222",
    );
  });

  it("forgetHostKey reports forgotten / none / failed and never throws", async () => {
    const store = new RemoteDeviceStore();
    mockDeviceForgetHostKey.mockResolvedValue(true);
    await expect(store.forgetHostKey("d1")).resolves.toBe("forgotten");
    mockDeviceForgetHostKey.mockResolvedValue(false);
    await expect(store.forgetHostKey("d1")).resolves.toBe("none");
    mockDeviceForgetHostKey.mockRejectedValue(new Error("io") as never);
    await expect(store.forgetHostKey("d1")).resolves.toBe("failed");
  });
});

// ---------------------------------------------------------------------------
// Sync-status detail rows (item 60): lastStatusAt / lastError + poll parsing
// ---------------------------------------------------------------------------

describe("sync-status detail state", () => {
  it("setStatus stamps lastStatusAt; connect success clears lastError", async () => {
    mockDeviceList.mockResolvedValue([device("d1")]);
    const store = new RemoteDeviceStore();
    await store.load();
    const before = Date.now();

    store.setStatus("d1", "connecting");
    expect(store.lastStatusAt["d1"]).toBeGreaterThanOrEqual(before);

    store.setError("d1", "no route");
    expect(store.lastError["d1"]).toBe("no route");

    mockDeviceConnect.mockResolvedValue("connected");
    await store.connect("d1");
    expect(store.lastError["d1"]).toBeNull();
    // Status changed again (connecting → connected) — a later stamp.
    expect(store.lastStatusAt["d1"]).toBeGreaterThanOrEqual(before);
  });

  it("connect failures record the error detail; stop() clears everything", async () => {
    mockDeviceList.mockResolvedValue([device("d1")]);
    const store = new RemoteDeviceStore();
    await store.load();

    mockDeviceConnect.mockRejectedValue(new Error("no route") as never);
    await store.connect("d1");
    expect(store.lastError["d1"]).toBe("no route");
    expect(store.lastStatusAt["d1"]).toBeGreaterThan(0);

    store.stop();
    expect(store.lastStatusAt).toEqual({});
    expect(store.lastError).toEqual({});
  });

  it("an authoritative device-status event stamps the change time too", async () => {
    mockDeviceList.mockResolvedValue([device("d1")]);
    const store = new RemoteDeviceStore();
    await store.load();

    store.applyStatus({ device_id: "d1", status: "connected" });
    expect(store.lastStatusAt["d1"]).toBeGreaterThan(0);
    expect(store.statusOf("d1")).toBe("connected");
  });
});

describe("parsePollSecs (per-device poll interval field, item 60)", () => {
  it("blank / junk resolves to null (the global default)", () => {
    expect(parsePollSecs("")).toBeNull();
    expect(parsePollSecs("   ")).toBeNull();
    expect(parsePollSecs("abc")).toBeNull();
  });

  it("numbers pass through clamped to 2-300", () => {
    expect(parsePollSecs("10")).toBe(10);
    expect(parsePollSecs(" 15 ")).toBe(15);
    expect(parsePollSecs("1")).toBe(2);
    expect(parsePollSecs("0")).toBe(2);
    expect(parsePollSecs("-5")).toBe(2);
    expect(parsePollSecs("301")).toBe(300);
    expect(parsePollSecs("99.9")).toBe(99);
  });

  it("bounds match the backend's clamp range", () => {
    expect(POLL_SECS_MIN).toBe(2);
    expect(POLL_SECS_MAX).toBe(300);
    expect(POLL_SECS_DEFAULT).toBe(5);
  });
});

// ---------------------------------------------------------------------------
// Pending host-key prompt queue
// ---------------------------------------------------------------------------

describe("host-key prompt queue", () => {
  it("shows the first request and queues the rest", () => {
    const store = new RemoteDeviceStore();
    store.applyHostKeyRequest(hostkeyRequest("r1", "d1"));
    store.applyHostKeyRequest(hostkeyRequest("r2", "d1"));

    expect(store.hostkeyPending?.request_id).toBe("r1");
  });

  it("answerHostKey responds and advances the queue", async () => {
    const store = new RemoteDeviceStore();
    store.applyHostKeyRequest(hostkeyRequest("r1", "d1"));
    store.applyHostKeyRequest(hostkeyRequest("r2", "d1"));

    await store.answerHostKey(true);
    expect(mockHostkeyRespond).toHaveBeenCalledWith("r1", true);
    expect(store.hostkeyPending?.request_id).toBe("r2");

    await store.dismissHostKey();
    expect(mockHostkeyRespond).toHaveBeenCalledWith("r2", false);
    expect(store.hostkeyPending).toBeNull();
  });

  it("a changed-key request surfaces the pinned vs new fingerprints", () => {
    const store = new RemoteDeviceStore();
    store.applyHostKeyRequest(hostkeyRequest("r1", "d1", "changed"));
    expect(store.hostkeyPending?.status).toBe("changed");
    expect(store.hostkeyPending?.pinned_fingerprint).toBe("SHA256:old");
  });

  it("removing a device drops its pending + queued prompts", async () => {
    mockDeviceList.mockResolvedValue([device("d1"), device("d2")]);
    mockDeviceRemove.mockResolvedValue(undefined);
    const store = new RemoteDeviceStore();
    await store.load();
    store.applyHostKeyRequest(hostkeyRequest("r1", "d1"));
    store.applyHostKeyRequest(hostkeyRequest("r2", "d2"));

    await store.remove("d1");
    expect(mockHostkeyRespond).not.toHaveBeenCalled();
    expect(store.hostkeyPending?.request_id).toBe("r2");
  });
});

// ---------------------------------------------------------------------------
// Pending device-auth prompt queue + stale pruning
// ---------------------------------------------------------------------------

describe("device-auth prompt queue", () => {
  it("answerAuth passes the password + store flag and advances", async () => {
    const store = new RemoteDeviceStore();
    store.applyAuthRequest(authRequest("a1", "d1"));
    store.applyAuthRequest(authRequest("a2", "d1"));

    await store.answerAuth("hunter2", true);
    expect(mockAuthRespond).toHaveBeenCalledWith("a1", "hunter2", true);
    expect(store.authPending?.request_id).toBe("a2");

    await store.dismissAuth();
    expect(mockAuthRespond).toHaveBeenCalledWith("a2", null, false);
    expect(store.authPending).toBeNull();
  });

  it("pruneStale drops prompts older than the backend timeout", () => {
    const store = new RemoteDeviceStore();
    store.applyHostKeyRequest(hostkeyRequest("r1", "d1"));
    store.applyAuthRequest(authRequest("a1", "d1"));

    // Fresh prompts survive a prune at "now". One visible slot: the
    // host-key prompt is showing and the auth prompt stays queued behind
    // it (registry #9 — two prompts never stack as two modals).
    store.pruneStale(Date.now());
    expect(store.hostkeyPending?.request_id).toBe("r1");
    expect(store.authPending).toBeNull();

    // Answering the visible one advances the shared queue to the auth one.
    void store.answerHostKey(true);
    expect(mockHostkeyRespond).toHaveBeenCalledWith("r1", true);
    expect(store.authPending?.request_id).toBe("a1");

    // Past the 120 s backend timeout, the visible prompt is pruned (the
    // backend stopped waiting for its answer already).
    const later = Date.now() + PROMPT_TIMEOUT_MS + 1;
    store.pruneStale(later);
    expect(store.authPending).toBeNull();

    // ... and the next request surfaces directly again (pruned by a fresh
    // "now", not the stale clock the old prompts died by).
    store.applyHostKeyRequest(hostkeyRequest("r2", "d1"));
    store.pruneStale(Date.now());
    expect(store.hostkeyPending?.request_id).toBe("r2");
  });
});

// ---------------------------------------------------------------------------
// Launch auto-connect (opt-in per device, off by default)
// ---------------------------------------------------------------------------

describe("launch auto-connect", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("connects opted-in devices and skips the rest", async () => {
    mockDeviceList.mockResolvedValue([
      { profile: { ...profile("auto"), auto_connect: true }, status: "disconnected" },
      { profile: { ...profile("already"), auto_connect: true }, status: "connected" },
      device("manual"),
    ]);
    const store = new RemoteDeviceStore();
    await store.load();
    mockDeviceConnect.mockResolvedValue("connected");

    store.autoConnectOnLaunch();
    expect(store.statusOf("auto")).toBe("connecting");
    expect(store.statusOf("manual")).toBe("disconnected");

    await vi.advanceTimersByTimeAsync(0);
    expect(mockDeviceConnect).toHaveBeenCalledTimes(1);
    expect(mockDeviceConnect).toHaveBeenCalledWith("auto");
    expect(store.statusOf("auto")).toBe("connected");
  });

  it("retries a failed dial with the backend's backoff until connected", async () => {
    mockDeviceList.mockResolvedValue([
      { profile: { ...profile("auto"), auto_connect: true }, status: "disconnected" },
    ]);
    const store = new RemoteDeviceStore();
    await store.load();
    mockDeviceConnect
      .mockRejectedValueOnce(new Error("down") as never)
      .mockResolvedValueOnce("connected");

    store.autoConnectOnLaunch();
    await vi.advanceTimersByTimeAsync(0);
    expect(store.statusOf("auto")).toBe("disconnected");

    // First retry after 1 s (the backend's schedule: 1, 2, 5, 10 s, cap 30).
    await vi.advanceTimersByTimeAsync(autoConnectBackoffMs(0));
    expect(mockDeviceConnect).toHaveBeenCalledTimes(2);
    expect(store.statusOf("auto")).toBe("connected");
  });

  it("a manual disconnect cancels the retry loop", async () => {
    mockDeviceList.mockResolvedValue([
      { profile: { ...profile("auto"), auto_connect: true }, status: "disconnected" },
    ]);
    const store = new RemoteDeviceStore();
    await store.load();
    mockDeviceConnect.mockRejectedValue(new Error("down") as never);

    store.autoConnectOnLaunch();
    await vi.advanceTimersByTimeAsync(0); // first attempt failed
    await store.disconnect("auto"); // the user said "not now"

    const dials = mockDeviceConnect.mock.calls.length;
    await vi.advanceTimersByTimeAsync(autoConnectBackoffMs(1) * 3);
    expect(mockDeviceConnect).toHaveBeenCalledTimes(dials);
    expect(store.statusOf("auto")).toBe("disconnected");
  });

  it("an auth prompt stops the loop (the user owns the connect now)", async () => {
    mockDeviceList.mockResolvedValue([
      { profile: { ...profile("auto"), auto_connect: true }, status: "disconnected" },
    ]);
    const store = new RemoteDeviceStore();
    await store.load();
    let rejectConnect: (err: unknown) => void = () => {};
    mockDeviceConnect.mockReturnValue(
      new Promise<DeviceStatus>((_, reject) => {
        rejectConnect = reject;
      }),
    );

    store.autoConnectOnLaunch();
    expect(store.statusOf("auto")).toBe("connecting");

    // The backend pauses the dial on the prompt; whatever the answer's
    // outcome, the loop must not re-dial under the dialog (and re-prompt).
    store.applyAuthRequest(authRequest("a1", "auto"));
    rejectConnect(new Error("prompt cancelled"));
    await vi.advanceTimersByTimeAsync(autoConnectBackoffMs(1) * 3);
    expect(mockDeviceConnect).toHaveBeenCalledTimes(1);
    expect(store.statusOf("auto")).toBe("disconnected");
  });
});
