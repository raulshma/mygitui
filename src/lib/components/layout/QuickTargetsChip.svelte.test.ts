/**
 * QuickTargetsChip tests: the footer chip renders the adapted counts;
 * opening the popover loads targets (one-shot) with the Local Host card;
 * selecting a Device row swaps the card to connect/disconnect actions;
 * "Hide for this repo" persists the per-repo hide in appSettings.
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
import type { PairedHost } from "$lib/ipc/hosts";
import type { DeviceInfo as DeviceInfoWire } from "$lib/ipc/types";

const HOST: PairedHost = {
  host_id: "h1",
  display_name: "Build box",
  fingerprint: "cd".repeat(32),
  endpoints: [{ transport: "tcp", address: "192.168.1.20", port: 9410 }],
  host_pubkey_b64: "",
  paired_at: "2026-01-01T00:00:00Z",
};

function device(id: string, status: DeviceInfoWire["status"]): DeviceInfoWire {
  return {
    profile: {
      id,
      name: `Dev ${id}`,
      host: "10.0.0.5",
      port: 22,
      username: "raul",
      auth: { kind: "password", key_path: null, has_passphrase: false },
      poll_secs: 5,
      auto_connect: false,
      color: null,
    },
    status,
  };
}

const DEVICES: DeviceInfoWire[] = [device("d1", "connected"), device("d2", "disconnected")];

vi.mock("$lib/ipc/hosts", () => ({
  hostsList: vi.fn(async () => ({ hosts: [HOST] })),
  hostLocalStatus: vi.fn(async () => ({
    host_id: "local-1",
    display_name: "this machine",
    fingerprint: "ab".repeat(32),
    local: true,
    autostart: "enabled",
  })),
  hostEnsureLocal: vi.fn(async () => ({
    socket_path: "/tmp/sock",
    host: HOST,
    autostart: "enabled",
  })),
  hostSessions: vi.fn(async () => ({ sessions: [], checkouts: [], host_id: "h1" })),
  hostCloseSession: vi.fn(async () => undefined),
  hostPairBeginTcp: vi.fn(async () => ({
    started: null,
    host_id: "h2",
    display_name: "New host",
    fingerprint: "ef".repeat(32),
    tls_pin: null,
  })),
  hostPairConfirmTcp: vi.fn(async () => ({ paired: true, host: HOST })),
  devicePerfSample: vi.fn(async () => null),
}));

vi.mock("$lib/ipc/client", async (importOriginal) => {
  const orig = await importOriginal<typeof import("$lib/ipc/client")>();
  return {
    ...orig,
    deviceList: vi.fn(async () => DEVICES),
    deviceConnect: vi.fn(async () => undefined),
    deviceDisconnect: vi.fn(async () => undefined),
    deviceForgetHostKey: vi.fn(async () => true),
  };
});

import { hostsList } from "$lib/ipc/hosts";
import { deviceConnect } from "$lib/ipc/client";
import QuickTargetsChip from "./QuickTargetsChip.svelte";
import { remoteDevices } from "$lib/stores/remoteDevices.svelte";
import { hostResources } from "$lib/stores/hostResources.svelte";
import { appSettings } from "$lib/state/appSettings.svelte";

beforeEach(() => {
  localStorage.clear();
  appSettings.reset();
  remoteDevices.devices = DEVICES;
  hostResources.sync(null, false);
});

afterEach(() => {
  cleanup();
  remoteDevices.devices = [];
  hostResources.sync(null, false);
  vi.clearAllMocks();
});

describe("QuickTargetsChip", () => {
  it("chip aria spells the counts; opening loads targets with the Local Host card", async () => {
    render(QuickTargetsChip, {
      props: { repoId: "r1", repoRoot: "/repo", localLabel: "Local Host" },
    });

    const chip = await screen.findByRole("button", { name: /Quick targets/ });
    expect(chip.getAttribute("aria-label")).toContain("2 devices");

    await fireEvent.click(chip);
    const popover = await screen.findByRole("dialog", { name: "Quick targets" });

    // One-shot load resolved: local + paired host + both devices listed,
    // counts line honest (paired host is record-only, never "connected").
    await waitFor(() =>
      expect(within(popover).getByText("1 paired host · 2 devices · 2 connected")).toBeTruthy(),
    );
    expect(within(popover).getByText("Build box")).toBeTruthy();
    expect(within(popover).getByText("Dev d2")).toBeTruthy();
    // Default selection = Local Host card with the daemon action.
    expect(within(popover).getByText(/Daemon registered/)).toBeTruthy();
    expect(within(popover).getByRole("button", { name: "Ensure daemon running" })).toBeTruthy();
    // Footer last-operation strip with no ops yet.
    expect(within(popover).getByText("No operations yet — results appear here.")).toBeTruthy();
  });

  it("selecting a disconnected Device row swaps the card to Connect, which connects", async () => {
    render(QuickTargetsChip, {
      props: { repoId: "r1", repoRoot: "/repo", localLabel: "Local Host" },
    });
    const chip = await screen.findByRole("button", { name: /Quick targets/ });
    await fireEvent.click(chip);
    const popover = await screen.findByRole("dialog", { name: "Quick targets" });
    await waitFor(() => expect(within(popover).getByText("Dev d2")).toBeTruthy());

    await fireEvent.click(within(popover).getByRole("button", { name: /Dev d2/ }));

    // The endpoint shows in both the row detail and the card header.
    expect((await within(popover).findAllByText("raul@10.0.0.5:22")).length).toBeGreaterThan(0);
    const connect = within(popover).getByRole("button", { name: "Connect" });
    await fireEvent.click(connect);

    await waitFor(() => expect(vi.mocked(deviceConnect)).toHaveBeenCalledWith("d2"));
    await waitFor(() =>
      expect(within(popover).getByRole("button", { name: "Disconnect" })).toBeTruthy(),
    );
  });

  it("Hide for this repo persists the per-repo hide", async () => {
    render(QuickTargetsChip, {
      props: { repoId: "r1", repoRoot: "/repo", localLabel: "Local Host" },
    });
    const chip = await screen.findByRole("button", { name: /Quick targets/ });
    await fireEvent.click(chip);
    const popover = await screen.findByRole("dialog", { name: "Quick targets" });
    await waitFor(() => expect(within(popover).getByText("Build box")).toBeTruthy());

    await fireEvent.click(within(popover).getByRole("button", { name: "Hide for this repo" }));

    expect(appSettings.quickTargetsHiddenFor("/repo")).toBe(true);
    expect(appSettings.isQuickTargetsVisibleFor("/repo")).toBe(false);
  });

  it("pairing flow: begin shows fingerprint, confirm pairs and refreshes targets", async () => {
    render(QuickTargetsChip, {
      props: { repoId: "r1", repoRoot: "/repo", localLabel: "Local Host" },
    });
    const chip = await screen.findByRole("button", { name: /Quick targets/ });
    await fireEvent.click(chip);
    const popover = await screen.findByRole("dialog", { name: "Quick targets" });
    await waitFor(() => expect(within(popover).getByText("Build box")).toBeTruthy());

    await fireEvent.change(within(popover).getByLabelText("Host address (IP or name)"), {
      target: { value: "192.168.1.99" },
    });
    await fireEvent.click(within(popover).getByRole("button", { name: "Begin pairing" }));

    expect(await within(popover).findByText("ef".repeat(32))).toBeTruthy();
    await fireEvent.change(within(popover).getByLabelText("6-digit code"), {
      target: { value: "123456" },
    });
    const before = vi.mocked(hostsList).mock.calls.length;
    await fireEvent.click(within(popover).getByRole("button", { name: "Confirm pairing" }));

    expect(
      await within(popover).findByText(/Paired — this Client is now a Driver/),
    ).toBeTruthy();
    expect(vi.mocked(hostsList).mock.calls.length).toBeGreaterThan(before);
  });
});
