/**
 * Unit tests for the ADB mini-menu store (`adb.svelte`): pure command
 * builders, poll-only-while-open lifecycle, selection persistence,
 * op plumbing against a fake backend client, and the action-runner
 * logcat lane.
 */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("$lib/ipc/client", async (importOriginal) => {
  const orig = await importOriginal<typeof import("$lib/ipc/client")>();
  return {
    ...orig,
    actionRun: vi.fn(async () => "run-1"),
    actionCancel: vi.fn(async () => true),
  };
});

import { actionCancel, actionRun } from "$lib/ipc/client";
import type {
  AdbCommandResult,
  AdbHistoryEntry,
  AdbSnapshot,
  AdbTarget,
  ProjectInfo,
} from "$lib/ipc/types";
import {
  ADB_POLL_MS,
  ADB_SELECTED_KEY,
  AdbStore,
  adbDeviceCounts,
  adbLatencyLabel,
  adbSerialValid,
  androidInstallScript,
  buildDeployCommand,
  buildLogcatCommand,
  type AdbClientLike,
} from "./adb.svelte";
import { actionsStore } from "./actions.svelte";
import { projectsStore } from "./projects.svelte";
import { tabStore, type Tab } from "./tabs.svelte";
import { resetRepoEvents } from "$lib/events/repoEvents";

function target(over: Partial<AdbTarget> = {}): AdbTarget {
  return {
    serial: "ser1",
    model: "Pixel 9",
    state: "online",
    transport: "usb",
    transport_label: "USB-C · Direct",
    api_level: 35,
    android_version: "15",
    abi: "arm64-v8a",
    ...over,
  };
}

function snapshot(devices: AdbTarget[], over: Partial<AdbSnapshot> = {}): AdbSnapshot {
  return {
    available: true,
    adb_path: "/usr/bin/adb",
    endpoint: "127.0.0.1:5037",
    daemon_running: true,
    latency_ms: 3.2,
    devices,
    scrcpy_running: [],
    ...over,
  };
}

function result(over: Partial<AdbCommandResult> = {}): AdbCommandResult {
  return { label: "adb kill-server", duration_ms: 12, failed: false, output: "ok", ...over };
}

function fakeClient(over: Partial<AdbClientLike> = {}): AdbClientLike {
  return {
    snapshot: vi.fn(async () => snapshot([target()])),
    history: vi.fn(
      async (): Promise<AdbHistoryEntry[]> => [
        { label: "adb kill-server", response: "ok", duration_ms: 12, failed: false },
      ],
    ),
    daemonStart: vi.fn(async () => result({ label: "adb start-server" })),
    daemonRestart: vi.fn(async () => result({ label: "adb start-server" })),
    daemonKill: vi.fn(async () => result()),
    connect: vi.fn(async () => result({ label: "adb connect x" })),
    pair: vi.fn(async () => result({ label: "adb pair x 123456" })),
    tcpip: vi.fn(async () => result({ label: "adb -s s tcpip 5555" })),
    reboot: vi.fn(async () => result({ label: "adb -s s reboot" })),
    promptRsa: vi.fn(async () => result({ failed: true, output: "error: device unauthorized" })),
    scrcpyStart: vi.fn(async () => result({ output: "scrcpy attached to ser1" })),
    scrcpyStop: vi.fn(async () => result({ output: "scrcpy stopped for ser1" })),
    ...over,
  };
}

function fakeTab(over: Partial<Tab> = {}): Tab {
  return {
    id: "r1",
    root: "/tmp/repo",
    name: "repo",
    deviceId: null,
    hostId: null,
    ...over,
  } as Tab;
}

beforeEach(() => {
  localStorage.clear();
  actionsStore.stop();
  actionsStore.defs = [];
  projectsStore.clear();
  tabStore.tabs = [];
  tabStore.activeId = null;
  resetRepoEvents();
  vi.clearAllMocks();
});

afterEach(() => {
  actionsStore.stop();
  resetRepoEvents();
  vi.useRealTimers();
});

describe("pure helpers", () => {
  it("validates serials and builds commands", () => {
    expect(adbSerialValid("42191FDKD0018A")).toBe(true);
    expect(adbSerialValid("192.168.1.42:5555")).toBe(true);
    expect(adbSerialValid("-s")).toBe(false);
    expect(adbSerialValid("a b")).toBe(false);
    expect(adbSerialValid("")).toBe(false);
    expect(buildLogcatCommand("ser1")).toBe("adb -s ser1 logcat -v threadtime");
    expect(buildLogcatCommand("bad serial")).toBeNull();
  });

  it("buildDeployCommand pins ANDROID_SERIAL per platform syntax", () => {
    expect(buildDeployCommand("./gradlew installDebug", "ser1", "posix")).toBe(
      "ANDROID_SERIAL=ser1 ./gradlew installDebug",
    );
    // cmd.exe: no space before && (it would join the value).
    expect(buildDeployCommand("gradlew.bat installDebug", "ser1", "windows")).toBe(
      "set ANDROID_SERIAL=ser1&& gradlew.bat installDebug",
    );
    expect(buildDeployCommand("./gradlew installDebug", "bad serial", "posix")).toBeNull();
    expect(buildDeployCommand("  ", "ser1", "posix")).toBeNull();
  });

  it("counts devices and formats latency", () => {
    const snap = snapshot([
      target({ serial: "a" }),
      target({ serial: "b", state: "unauthorized" }),
      target({ serial: "c", state: "offline" }),
    ]);
    expect(adbDeviceCounts(snap)).toEqual({ online: 1, unauthorized: 1, total: 3 });
    expect(adbDeviceCounts(null)).toEqual({ online: 0, unauthorized: 0, total: 0 });
    expect(adbLatencyLabel(3.24)).toBe("3.2 ms");
    expect(adbLatencyLabel(null)).toBe("—");
  });

  it("finds the Android install script only on android projects", () => {
    const projects: ProjectInfo[] = [
      {
        kind: "node",
        name: "web",
        path: ".",
        detected_from: ["package.json"],
        scripts: [],
      },
      {
        kind: "android",
        name: "app",
        path: ".",
        detected_from: ["build.gradle.kts"],
        scripts: [
          { id: "a", label: "Build debug", command: "./gradlew assembleDebug", kind: "build", watch: false },
          { id: "b", label: "installDebug", command: "./gradlew installDebug", kind: "run", watch: false },
        ],
      },
    ];
    expect(androidInstallScript(projects)?.script.command).toBe("./gradlew installDebug");
    expect(androidInstallScript(projects.slice(0, 1))).toBeNull();
  });
});

describe("polling lifecycle", () => {
  it("polls only between start and stop, one in flight at a time", async () => {
    vi.useFakeTimers();
    const client = fakeClient();
    const store = new AdbStore(client);
    store.startPolling();
    store.startPolling(); // idempotent
    await vi.waitFor(() => expect(store.snapshot).not.toBeNull());
    expect(client.snapshot).toHaveBeenCalledTimes(1);

    await vi.advanceTimersByTimeAsync(ADB_POLL_MS);
    expect(client.snapshot).toHaveBeenCalledTimes(2);
    await vi.advanceTimersByTimeAsync(ADB_POLL_MS * 2);
    expect(client.snapshot).toHaveBeenCalledTimes(4);

    store.stopPolling();
    await vi.advanceTimersByTimeAsync(ADB_POLL_MS * 3);
    expect(client.snapshot).toHaveBeenCalledTimes(4);
    expect(store.snapshot?.devices[0]?.serial).toBe("ser1");
  });

  it("skips fetches while the document is hidden (poll ticks defer)", async () => {
    const client = fakeClient();
    const store = new AdbStore(client);
    Object.defineProperty(document, "hidden", { value: true, configurable: true });
    try {
      await store.refresh();
      expect(client.snapshot).not.toHaveBeenCalled();
    } finally {
      Object.defineProperty(document, "hidden", { value: false, configurable: true });
    }
    await store.refresh();
    expect(client.snapshot).toHaveBeenCalledTimes(1);
  });

  it("records snapshot errors without spinning", async () => {
    const client = fakeClient({
      snapshot: vi.fn(async () => {
        throw new Error("daemon unreachable");
      }),
    });
    const store = new AdbStore(client);
    await store.refresh();
    expect(store.error).toContain("daemon unreachable");
    expect(store.snapshot).toBeNull();
  });
});

describe("selection", () => {
  it("persists the pick and falls back to first online, then first", () => {
    const store = new AdbStore(fakeClient());
    store.snapshot = snapshot([
      target({ serial: "off1", state: "offline" }),
      target({ serial: "on1" }),
      target({ serial: "on2" }),
    ]);
    expect(store.activeTarget()?.serial).toBe("on1");

    store.select("off1");
    expect(localStorage.getItem(ADB_SELECTED_KEY)).toBe("off1");
    expect(store.activeTarget()?.serial).toBe("off1");

    // A vanished pick falls back instead of wedging the dialog.
    store.snapshot = snapshot([target({ serial: "on2" })]);
    expect(store.activeTarget()?.serial).toBe("on2");

    store.select(null);
    expect(localStorage.getItem(ADB_SELECTED_KEY)).toBeNull();
  });
});

describe("ops", () => {
  it("daemonKill runs busy-tracked, then refreshes snapshot + history", async () => {
    const client = fakeClient();
    const store = new AdbStore(client);
    const pending = store.daemonKill();
    expect(store.busyOps["daemon-kill"]).toBe(true);
    const out = await pending;
    expect(out?.failed).toBe(false);
    expect(store.busyOps["daemon-kill"]).toBeUndefined();
    expect(client.history).toHaveBeenCalled();
    expect(store.history).toHaveLength(1);
    expect(store.snapshot?.daemon_running).toBe(true);
  });

  it("scrcpyToggle starts when not running (snapshot is the truth source)", async () => {
    const client = fakeClient();
    const store = new AdbStore(client);
    store.snapshot = snapshot([target()], { scrcpy_running: [] });
    await store.scrcpyToggle("ser1");
    expect(client.scrcpyStart).toHaveBeenCalledWith("ser1");
    expect(client.scrcpyStop).not.toHaveBeenCalled();
  });

  it("promptRsa returns the backend result for the dialog to phrase", async () => {
    const client = fakeClient();
    const store = new AdbStore(client);
    const out = await store.promptRsa("ser1");
    expect(out?.failed).toBe(true); // "device unauthorized" is the trigger working
    expect(out?.output).toContain("unauthorized");
  });
});

describe("logcat lane (action runner)", () => {
  it("starts a logcat run in a local tab and cancels it on toggle-off", async () => {
    const store = new AdbStore(fakeClient());
    tabStore.tabs = [fakeTab()];
    tabStore.activeId = "r1";

    await store.logcatToggle("ser1");
    expect(actionRun).toHaveBeenCalledWith(
      "r1",
      "adb logcat · ser1",
      "adb -s ser1 logcat -v threadtime",
    );
    expect(store.isLogcatRunning("ser1")).toBe(true);

    await store.logcatToggle("ser1");
    expect(actionCancel).toHaveBeenCalledWith("run-1");
  });

  it("refuses logcat without a local tab", async () => {
    const store = new AdbStore(fakeClient());
    tabStore.tabs = [fakeTab({ id: "r2", deviceId: "dev1" })];
    await store.logcatToggle("ser1");
    expect(actionRun).not.toHaveBeenCalled();
  });
});

describe("deploy lane", () => {
  it("runs the detected installDebug script with ANDROID_SERIAL pinned", async () => {
    const store = new AdbStore(fakeClient());
    tabStore.tabs = [fakeTab()];
    tabStore.activeId = "r1";
    projectsStore.byRepo = {
      r1: [
        {
          kind: "android",
          name: "app",
          path: ".",
          detected_from: ["build.gradle.kts"],
          scripts: [
            { id: "b", label: "Install debug", command: "./gradlew installDebug", kind: "run", watch: false },
          ],
        },
      ],
    };
    const ok = await store.deploy("ser1");
    expect(ok).toBe(true);
    const command = vi.mocked(actionRun).mock.calls[0]?.[2] as string;
    expect(command).toContain("ANDROID_SERIAL=ser1");
    expect(command).toContain("./gradlew installDebug");
  });

  it("refuses deploy against a remote active tab", async () => {
    const store = new AdbStore(fakeClient());
    tabStore.tabs = [fakeTab({ id: "r2", hostId: "h1" })];
    tabStore.activeId = "r2";
    expect(await store.deploy("ser1")).toBe(false);
    expect(actionRun).not.toHaveBeenCalled();
  });
});
