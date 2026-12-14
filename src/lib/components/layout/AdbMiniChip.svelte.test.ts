/**
 * AdbMiniChip tests: the footer chip opens the native mini dialog over a
 * mocked adb backend — daemon card (latency/poll, Kill), device rows with
 * counts, state-gated quick actions (unauthorized guidance + Prompt RSA,
 * online buttons), and the wireless Connect field.
 */

import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { AdbSnapshot } from "$lib/ipc/types";

const SNAPSHOT: AdbSnapshot = {
  available: true,
  adb_path: "/usr/bin/adb",
  endpoint: "127.0.0.1:5037",
  daemon_running: true,
  latency_ms: 3.24,
  devices: [
    {
      serial: "42191FDKD0018A",
      model: "Pixel 9 Pro",
      state: "online",
      transport: "usb",
      transport_label: "USB-C · Direct",
      api_level: 35,
      android_version: "15",
      abi: "arm64-v8a",
    },
    {
      serial: "R58M20ABC",
      model: "Pixel 7",
      state: "unauthorized",
      transport: "usb",
      transport_label: "USB-C · Pending RSA key",
      api_level: 34,
      android_version: "14",
      abi: "arm64-v8a",
    },
  ],
  scrcpy_running: [],
};

vi.mock("$lib/ipc/client", async (importOriginal) => {
  const orig = await importOriginal<typeof import("$lib/ipc/client")>();
  const ok = (label: string) => async () => ({
    label,
    duration_ms: 9,
    failed: false,
    output: "ok",
  });
  return {
    ...orig,
    adbSnapshot: vi.fn(async () => SNAPSHOT),
    adbHistory: vi.fn(async () => [
      { label: "adb kill-server", response: "ok", duration_ms: 9, failed: false },
    ]),
    adbDaemonStart: vi.fn(ok("adb start-server")),
    adbDaemonRestart: vi.fn(ok("adb start-server")),
    adbDaemonKill: vi.fn(ok("adb kill-server")),
    adbConnect: vi.fn(ok("adb connect 192.168.1.42:5555")),
    adbPair: vi.fn(ok("adb pair 192.168.1.42:37123 123456")),
    adbTcpip: vi.fn(ok("adb -s 42191FDKD0018A tcpip 5555")),
    adbReboot: vi.fn(ok("adb -s 42191FDKD0018A reboot")),
    adbPromptRsa: vi.fn(async () => ({
      label: "adb -s R58M20ABC shell getprop ro.build.version.sdk",
      duration_ms: 40,
      failed: true,
      output: "error: device unauthorized",
    })),
    adbScrcpyStart: vi.fn(ok("scrcpy -s 42191FDKD0018A --video-bit-rate 8M --max-fps 60 --stay-awake")),
    adbScrcpyStop: vi.fn(ok("kill scrcpy (-s 42191FDKD0018A)")),
    actionRun: vi.fn(async () => "run-1"),
    actionCancel: vi.fn(async () => true),
  };
});

import { adbConnect, adbDaemonKill } from "$lib/ipc/client";
import AdbMiniChip from "./AdbMiniChip.svelte";
import { adbStore } from "$lib/stores/adb.svelte";
import { projectsStore } from "$lib/stores/projects.svelte";
import { tabStore } from "$lib/stores/tabs.svelte";
import { actionsStore } from "$lib/stores/actions.svelte";
import { resetRepoEvents } from "$lib/events/repoEvents";

beforeEach(() => {
  localStorage.clear();
  adbStore.stopPolling();
  adbStore.snapshot = null;
  adbStore.history = [];
  adbStore.error = null;
  adbStore.select(null);
  actionsStore.stop();
  projectsStore.clear();
  tabStore.tabs = [];
  tabStore.activeId = null;
  resetRepoEvents();
});

afterEach(() => {
  cleanup();
  adbStore.stopPolling();
  actionsStore.stop();
  resetRepoEvents();
  vi.clearAllMocks();
});

describe("AdbMiniChip", () => {
  it("opens the mini dialog: daemon card, device rows, online quick actions", async () => {
    render(AdbMiniChip);
    const chip = await screen.findByRole("button", { name: /Android devices/ });
    await fireEvent.click(chip);

    const popover = await screen.findByRole("dialog", { name: "Android devices" });
    await waitFor(() =>
      expect(within(popover).getByText(/Running · 3\.2 ms · poll 2000 ms/)).toBeTruthy(),
    );
    expect(within(popover).getByText("1 online · 1 unauth")).toBeTruthy();
    expect(within(popover).getByText("Pixel 9 Pro")).toBeTruthy();
    expect(within(popover).getByText(/USB-C · Pending RSA key · API 34/)).toBeTruthy();

    // Default active target = first online: mini's quick-action row.
    expect(
      within(popover).getByText("Pixel 9 Pro · 42191FDKD0018A · 15 (API 35)"),
    ).toBeTruthy();
    expect(within(popover).getByRole("button", { name: "scrcpy" })).toBeTruthy();
    expect(within(popover).getByRole("button", { name: "Logcat" })).toBeTruthy();
    const deploy = within(popover).getByRole("button", { name: /Install & launch/ });
    expect((deploy as HTMLButtonElement).disabled).toBe(true); // no Android repo open
    expect(within(popover).getByRole("button", { name: "TCP/IP" })).toBeTruthy();
    expect(within(popover).getByRole("button", { name: "Reboot" })).toBeTruthy();

    // Last-command footer from history.
    expect(within(popover).getByText(/\$ adb kill-server · 9 ms/)).toBeTruthy();
  });

  it("selecting the unauthorized target swaps to RSA guidance + prompt", async () => {
    render(AdbMiniChip);
    const chip = await screen.findByRole("button", { name: /Android devices/ });
    await fireEvent.click(chip);
    const popover = await screen.findByRole("dialog", { name: "Android devices" });
    await waitFor(() => expect(within(popover).getByText("Pixel 7")).toBeTruthy());

    await fireEvent.click(
      within(popover).getByRole("button", { name: /Select Pixel 7/ }),
    );

    expect(
      await within(popover).findByText(/tap Prompt RSA on the phone/),
    ).toBeTruthy();
    // Row prompt + card prompt both exist; scrcpy is gated away.
    expect(within(popover).getAllByRole("button", { name: "Prompt RSA" }).length).toBe(2);
    expect(within(popover).queryByRole("button", { name: "scrcpy" })).toBeNull();
  });

  it("Kill and Connect dispatch to the backend", async () => {
    render(AdbMiniChip);
    const chip = await screen.findByRole("button", { name: /Android devices/ });
    await fireEvent.click(chip);
    const popover = await screen.findByRole("dialog", { name: "Android devices" });
    await waitFor(() =>
      expect(within(popover).getByText(/Running · 3\.2 ms · poll 2000 ms/)).toBeTruthy(),
    );

    await fireEvent.click(within(popover).getByRole("button", { name: "Kill" }));
    await waitFor(() => expect(vi.mocked(adbDaemonKill)).toHaveBeenCalledTimes(1));

    const addressInput = within(popover).getByLabelText(/Device address/) as HTMLInputElement;
    // bind:value listens to `input` (fireEvent.change would not update state).
    await fireEvent.input(addressInput, {
      target: { value: "192.168.1.42:5555" },
    });
    const connectBtn = within(popover).getByRole("button", { name: "Connect" }) as HTMLButtonElement;
    await waitFor(() => expect(connectBtn.disabled).toBe(false));
    await fireEvent.click(connectBtn);
    await waitFor(() =>
      expect(vi.mocked(adbConnect)).toHaveBeenCalledWith("192.168.1.42:5555"),
    );
  });
});
