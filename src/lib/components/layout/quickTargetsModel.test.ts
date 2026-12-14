/**
 * Unit tests for the quick-targets model (`quickTargetsModel`): target
 * assembly order/status honesty, counts, id round-trips and the
 * active-tab default selection rule.
 */

import { describe, expect, it } from "vitest";
import type { PairedHost } from "$lib/ipc/hosts";
import type { DeviceInfo } from "$lib/ipc/types";
import {
  buildQuickTargets,
  defaultQuickTarget,
  deviceTargetId,
  hostDetail,
  hostTargetId,
  quickTargetCountsLabel,
  quickTargetsChipLabel,
  sameQuickTarget,
} from "./quickTargetsModel";

function host(over: Partial<PairedHost> = {}): PairedHost {
  return {
    host_id: "h1",
    display_name: "Build box",
    fingerprint: "ab".repeat(32),
    endpoints: [{ transport: "tcp", address: "192.168.1.20", port: 9410 }],
    host_pubkey_b64: "",
    paired_at: "2026-01-01T00:00:00Z",
    ...over,
  };
}

function device(id: string, status: DeviceInfo["status"]): DeviceInfo {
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

describe("buildQuickTargets", () => {
  it("orders local, hosts, devices with honest statuses", () => {
    const { targets, counts } = buildQuickTargets({
      local: { label: "Local Host", registered: true, detail: "fp… · autostart on" },
      hosts: [host()],
      devices: [device("d1", "connected"), device("d2", "disconnected")],
    });
    expect(targets.map((t) => t.id)).toEqual([
      "local",
      hostTargetId("h1"),
      deviceTargetId("d1"),
      deviceTargetId("d2"),
    ]);
    expect(targets[0]).toMatchObject({ status: "connected", statusWord: "daemon registered" });
    // A paired Host record alone never reads as connected.
    expect(targets[1]).toMatchObject({ status: "unknown", statusWord: "paired" });
    expect(targets[2]).toMatchObject({
      label: "Dev d1",
      detail: "raul@10.0.0.5:22",
      status: "connected",
      statusWord: "connected",
    });
    expect(targets[3]?.statusWord).toBe("disconnected");
    expect(counts).toEqual({ total: 4, hosts: 1, devices: 2, connected: 2 });
  });

  it("reads an uninitialised Local Host as disconnected", () => {
    const { targets, counts } = buildQuickTargets({
      local: { label: "Local Host", registered: false, detail: "Daemon not initialised yet" },
      hosts: [],
      devices: [],
    });
    expect(targets[0]).toMatchObject({ status: "disconnected", statusWord: "not initialised" });
    expect(counts.connected).toBe(0);
  });

  it("hostDetail prefers transports + addresses, falls back to fingerprint", () => {
    expect(hostDetail(host())).toBe("tcp · 192.168.1.20");
    expect(
      hostDetail(
        host({
          endpoints: [
            { transport: "ssh", ssh_host: "build.local" },
            { transport: "tcp", address: "10.0.0.9" },
          ],
        }),
      ),
    ).toBe("ssh · tcp · build.local · 10.0.0.9");
    expect(hostDetail(host({ endpoints: [] }))).toBe("ab".repeat(8));
    expect(host({ display_name: "" }) && buildQuickTargets({
      local: null,
      hosts: [host({ display_name: "" })],
      devices: [],
    }).targets[0]?.label).toBe("Unnamed host");
  });
});

describe("target refs", () => {
  it("compares by kind + refId (ids stay row keys only)", () => {
    expect(hostTargetId("h-9")).toBe("host:h-9");
    expect(deviceTargetId("d-9")).toBe("device:d-9");
    expect(sameQuickTarget({ kind: "host", refId: "h" }, { kind: "host", refId: "h" })).toBe(true);
    expect(sameQuickTarget({ kind: "host", refId: "h" }, { kind: "device", refId: "h" })).toBe(false);
    expect(sameQuickTarget(null, { kind: "local", refId: null })).toBe(false);
    expect(sameQuickTarget({ kind: "local", refId: null }, { kind: "local", refId: null })).toBe(true);
  });
});

describe("defaultQuickTarget", () => {
  const targets = buildQuickTargets({
    local: { label: "Local Host", registered: true, detail: "" },
    hosts: [host()],
    devices: [device("d1", "connected")],
  }).targets;

  it("prefers the active tab's device, then its paired host, then local", () => {
    const base = { localHostId: "local-1" };
    expect(
      defaultQuickTarget(targets, { ...base, activeDeviceId: "d1", activeHostId: "h1" })?.id,
    ).toBe(deviceTargetId("d1"));
    expect(
      defaultQuickTarget(targets, { ...base, activeDeviceId: null, activeHostId: "h1" })?.id,
    ).toBe(hostTargetId("h1"));
    // The Local Host id as the tab's host still resolves to the local row.
    expect(
      defaultQuickTarget(targets, { ...base, activeDeviceId: null, activeHostId: "local-1" })?.kind,
    ).toBe("local");
    expect(
      defaultQuickTarget(targets, { ...base, activeDeviceId: null, activeHostId: null })?.kind,
    ).toBe("local");
  });

  it("falls back to the first row, then to null on an empty list", () => {
    const noLocal = targets.filter((t) => t.kind !== "local");
    expect(
      defaultQuickTarget(noLocal, {
        activeDeviceId: "missing",
        activeHostId: null,
        localHostId: null,
      })?.id,
    ).toBe(hostTargetId("h1"));
    expect(
      defaultQuickTarget([], {
        activeDeviceId: null,
        activeHostId: null,
        localHostId: null,
      }),
    ).toBeNull();
  });
});

describe("labels", () => {
  it("composes counts and the compact chip value", () => {
    const counts = { total: 4, hosts: 1, devices: 2, connected: 2 };
    expect(quickTargetCountsLabel(counts)).toBe("1 paired host · 2 devices · 2 connected");
    expect(quickTargetsChipLabel(counts)).toBe("2/4");
    expect(quickTargetsChipLabel({ total: 0, hosts: 0, devices: 0, connected: 0 })).toBe("");
  });
});
