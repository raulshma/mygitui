/**
 * HostStatusChip tests (ADR 0010): host target renders a COMPACT chip
 * (name + CPU segment only — RAM/storage/IP never reach the footer;
 * no tooltip, the aria-label spells every value out); the popover
 * carries the full gauges/disks and, at severe pressure, the
 * explanation + dismissal row (dismissing tones the chip down);
 * elevated pressure tones the chip amber; unreachable Host renders
 * an explicit unavailable state; legacy Device targets render the
 * degraded device chip (name only) with no popover.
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
import type { HostResources } from "$lib/ipc/hosts";

// The store singleton binds the IPC host fns at module load; tests
// assign the store's fetcher seam instead of invoking them.
vi.mock("$lib/ipc/hosts", () => ({
  hostLocalStatus: vi.fn(async () => ({ host_id: "local-1", display_name: "this machine" })),
  hostResources: vi.fn(),
}));

import HostStatusChip from "./HostStatusChip.svelte";
import {
  hostResources,
  type HostTarget,
} from "$lib/stores/hostResources.svelte";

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
      { mount: "/mnt/data", label: "data", freeBytes: 100 * 1024 ** 3, totalBytes: 500 * 1024 ** 3 },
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

const HOST: HostTarget = {
  key: "host:a:/repo",
  kind: "host",
  hostId: "a",
  deviceId: null,
  path: "/repo",
  label: "minipc",
};

beforeEach(() => {
  localStorage.clear();
  hostResources.dismissals = {};
  hostResources.sync(null, false);
  hostResources.fetcher = vi.fn(async () => sample());
});

afterEach(() => {
  cleanup();
  hostResources.sync(null, false);
});

describe("HostStatusChip", () => {
  it("host target: compact chip (name + CPU only), popover carries RAM/storage/disks", async () => {
    hostResources.sync(HOST, true);
    render(HostStatusChip);

    const chip = await screen.findByRole("button", { name: /minipc/ });
    // Icon segment: glyph + bare value (no "CPU"/"RAM"/"Disk" text)…
    await waitFor(() => expect(chip.textContent).toContain("23%"));
    // …and RAM/storage never reach the compact footer chip…
    expect(chip.textContent).not.toContain("9 GiB / 16 GiB");
    expect(chip.textContent).not.toContain("412 GiB free");
    expect(chip.textContent).not.toContain("CPU");
    expect(chip.textContent).not.toContain("RAM");
    const seg = chip.querySelector<HTMLElement>('[data-kind="cpu"]');
    expect(seg).not.toBeNull();
    expect(seg!.querySelector("svg")).not.toBeNull();
    expect(seg!.dataset.level).toBe("none");
    expect(chip.querySelector('[data-kind="memory"]')).toBeNull();
    expect(chip.querySelector('[data-kind="disk"]')).toBeNull();
    // …while the accessible name still spells every value out.
    expect(chip.getAttribute("aria-label")).toContain("CPU 23%");
    expect(chip.getAttribute("aria-label")).toContain("RAM 9 GiB / 16 GiB");
    expect(chip.getAttribute("aria-label")).toContain("Disk 412 GiB free");
    expect(chip.dataset.pressure).toBe("none");

    await fireEvent.click(chip);
    const popover = await screen.findByRole("dialog", { name: /Host resources for minipc/ });
    expect(within(popover).getByText("23%")).toBeTruthy();
    // RAM + storage remain fully visible in the dialog.
    expect(within(popover).getByText(/9 GiB \/ 16 GiB/)).toBeTruthy();
    expect(within(popover).getByText(/412 GiB free of 1 TiB/)).toBeTruthy();
    // Full per-disk table in the popover (labels + mounts).
    expect(within(popover).getByText(/\/mnt\/data/)).toBeTruthy();
    expect(within(popover).getByText(/400 GiB \/ 500 GiB used/)).toBeTruthy();
  });

  it("severe pressure tones the chip; popover explains + dismisses", async () => {
    hostResources.fetcher = vi.fn(async () =>
      sample({
        pressure: {
          cpu: "none",
          memory: "severe",
          io: "none",
          disk: "none",
          cpuSevereSinceMs: null,
          memorySevereSinceMs: 4242,
          ioSevereSinceMs: null,
          diskSevereSinceMs: null,
        },
      }),
    );
    hostResources.sync(HOST, true);
    render(HostStatusChip);

    const chip = await screen.findByRole("button", { name: /low on memory/ });
    expect(chip.className).toContain("text-destructive");

    await fireEvent.click(chip);
    const popover = await screen.findByRole("dialog", { name: /Host resources for minipc/ });
    const alert = within(popover).getByRole("alert");
    expect(alert.textContent).toContain("minipc is low on memory");

    await fireEvent.click(within(popover).getByRole("button", { name: "Until it clears" }));
    await waitFor(() => expect(screen.queryByRole("alert")).toBeNull());
    expect(chip.className).not.toContain("text-destructive");
    expect(chip.dataset.pressure).toBe("none");
    // Numbers stay after dismissal.
    expect(chip.textContent).toContain("23%");
  });

  it("elevated pressure tones the chip + segment amber (no popover needed)", async () => {
    hostResources.fetcher = vi.fn(async () =>
      sample({
        pressure: {
          cpu: "elevated",
          memory: "none",
          io: "none",
          disk: "none",
          cpuSevereSinceMs: null,
          memorySevereSinceMs: null,
          ioSevereSinceMs: null,
          diskSevereSinceMs: null,
        },
      }),
    );
    hostResources.sync(HOST, true);
    render(HostStatusChip);

    const chip = await screen.findByRole("button", { name: /minipc/ });
    await waitFor(() => expect(chip.dataset.pressure).toBe("elevated"));
    expect(chip.className).toContain("text-amber-700");
    expect(chip.className).not.toContain("text-destructive");
    const cpuSeg = chip.querySelector<HTMLElement>('[data-kind="cpu"]');
    expect(cpuSeg!.dataset.level).toBe("elevated");
    expect(cpuSeg!.className).toContain("text-amber-600");
    // Memory has no footer segment any more (popover only).
    expect(chip.querySelector('[data-kind="memory"]')).toBeNull();
  });

  it("unreachable Host: explicit unavailable state, no stale numbers", async () => {
    hostResources.fetcher = vi.fn(async () => {
      throw new Error("connection refused");
    });
    hostResources.sync(HOST, true);
    render(HostStatusChip);

    const chip = await screen.findByRole("button", { name: /unavailable/ });
    expect(chip.textContent).toContain("unavailable");
    expect(chip.textContent).not.toContain("CPU");

    await fireEvent.click(chip);
    const popover = await screen.findByRole("dialog", { name: /Host resources for minipc/ });
    expect(within(popover).getByText("Host unavailable")).toBeTruthy();
    expect(within(popover).getByText(/connection refused/)).toBeTruthy();
  });

  it("device target: live SSH-probed sample renders the host chip", async () => {
    hostResources.deviceFetcher = vi.fn(async () => sample());
    hostResources.sync(
      { key: "device:d1", kind: "device", hostId: null, deviceId: "d1", path: "/repo", label: "nas" },
      true,
    );
    const { container } = render(HostStatusChip, {
      props: {
        deviceLabel: "nas · 192.168.1.9",
        deviceStatusWord: "connected",
        deviceConnected: true,
        deviceHint: "Remote: nas — connected",
      },
    });
    const chip = await screen.findByRole("button", { name: /CPU 23%/ });
    expect(chip.textContent).toContain("nas");
    expect(container.querySelector(".sb-device")).toBeNull();
  });

  it("device target: failed probe renders degraded chip with honest label", async () => {
    hostResources.deviceFetcher = vi.fn(async () => {
      throw new Error("device perf probe failed (exit 1): boom");
    });
    hostResources.sync(
      { key: "device:d1", kind: "device", hostId: null, deviceId: "d1", path: "/repo", label: "nas" },
      true,
    );
    const { container } = render(HostStatusChip, {
      props: {
        deviceLabel: "nas · 192.168.1.9",
        deviceStatusWord: "connected",
        deviceConnected: true,
        deviceHint: "Remote: nas — connected",
      },
    });
    expect(container.querySelector(".sb-device")).not.toBeNull();
    // Name only in the footer — never the IP/host half.
    expect(container.querySelector(".sb-device-name")!.textContent).toBe("nas");
    expect(container.textContent).not.toContain("192.168.1.9");
    await vi.waitFor(() => {
      expect(
        container.querySelector(".sb-device")!.getAttribute("aria-label"),
      ).toContain("perf unavailable");
    });
    expect(screen.queryByRole("button", { name: /nas/ })).toBeNull();
  });
});
