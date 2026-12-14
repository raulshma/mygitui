/**
 * Pure model for the footer quick-targets menu (the adapted mini-mode
 * dialog): turns the Local Host record, paired-Host list and legacy
 * Device registry into one selectable target list with honest statuses.
 *
 * Status honesty mirrors the source mini mode's device states: a Device's
 * live connection status is known (connected/connecting/disconnected);
 * the Local Host knows its daemon registration; a paired Host record
 * alone proves nothing about liveness, so it reads `paired` (`unknown`)
 * until the dialog fetches its Sessions — never a fabricated "online".
 *
 * No Svelte, no IPC: the chip component feeds store snapshots in and
 * renders what comes out. Fully unit-tested.
 */

import type { PairedHost } from "$lib/ipc/hosts";
import type { DeviceInfo } from "$lib/ipc/types";

/** Which registry a quick target came from. */
export type QuickTargetKind = "local" | "host" | "device";

/** Live-known connection state of a target (`unknown` = record only). */
export type QuickTargetStatus =
  | "connected"
  | "connecting"
  | "disconnected"
  | "unknown";

/** One selectable row in the quick-targets dialog (= mini mode's device row). */
export interface QuickTarget {
  /** Stable row id: `local`, `host:<host_id>`, `device:<deviceId>`. */
  id: string;
  kind: QuickTargetKind;
  /** Registry ref behind the row (`null` for the Local Host). */
  refId: string | null;
  label: string;
  /** Mono detail line (endpoint / fingerprint / user@host:port). */
  detail: string;
  status: QuickTargetStatus;
  /** Human status word for the row + aria text ("connected", "paired", …). */
  statusWord: string;
}

/** Header/chip tallies over the built target list. */
export interface QuickTargetCounts {
  total: number;
  hosts: number;
  devices: number;
  /** Devices connected + Local Host daemon registered (hosts are record-only). */
  connected: number;
}

/** The Local Host slice the builder needs (from `hostLocalStatus`). */
export interface QuickLocalHost {
  label: string;
  registered: boolean;
  detail: string;
}

/** Row-id builders (stable keys for the list; selection uses kind+refId). */
export function hostTargetId(hostId: string): string {
  return `host:${hostId}`;
}

export function deviceTargetId(deviceId: string): string {
  return `device:${deviceId}`;
}

/** The selection identity of a target (kind + registry ref). */
export interface QuickTargetRef {
  kind: QuickTargetKind;
  refId: string | null;
}

/** Two refs (or a target vs a ref) name the same target. */
export function sameQuickTarget(
  a: QuickTargetRef | null,
  b: QuickTargetRef | null,
): boolean {
  return a !== null && b !== null && a.kind === b.kind && a.refId === b.refId;
}

/** Endpoint summary for a paired Host row: transports, then addresses. */
export function hostDetail(host: PairedHost): string {
  const transports = [
    ...new Set(
      (host.endpoints ?? []).map((endpoint) => endpoint.transport).filter(Boolean),
    ),
  ];
  const addresses = (host.endpoints ?? []).flatMap((endpoint) =>
    [endpoint.address, endpoint.ssh_host].filter(
      (value): value is string => typeof value === "string" && value.length > 0,
    ),
  );
  const parts = [...transports, ...addresses];
  if (parts.length > 0) return parts.join(" · ");
  return host.fingerprint ? host.fingerprint.slice(0, 16) : host.host_id;
}

/** `user@host:port` line for a legacy Device row. */
export function deviceDetailLine(device: DeviceInfo): string {
  const p = device.profile;
  return `${p.username}@${p.host}:${p.port}`;
}

function deviceStatusWord(status: QuickTargetStatus): string {
  switch (status) {
    case "connected":
      return "connected";
    case "connecting":
      return "connecting…";
    case "disconnected":
      return "disconnected";
    case "unknown":
      return "unknown";
  }
}

/**
 * Builds the dialog's target list in mini-mode order — Local Host first,
 * then paired Hosts, then legacy Devices (registry order preserved
 * within each group) — plus the header/chip counts.
 */
export function buildQuickTargets(input: {
  local: QuickLocalHost | null;
  hosts: readonly PairedHost[];
  devices: readonly DeviceInfo[];
}): { targets: QuickTarget[]; counts: QuickTargetCounts } {
  const targets: QuickTarget[] = [];
  let connected = 0;

  if (input.local !== null) {
    if (input.local.registered) connected += 1;
    targets.push({
      id: "local",
      kind: "local",
      refId: null,
      label: input.local.label,
      detail: input.local.detail,
      status: input.local.registered ? "connected" : "disconnected",
      statusWord: input.local.registered ? "daemon registered" : "not initialised",
    });
  }

  for (const host of input.hosts) {
    targets.push({
      id: hostTargetId(host.host_id),
      kind: "host",
      refId: host.host_id,
      label: host.display_name || "Unnamed host",
      detail: hostDetail(host),
      status: "unknown",
      statusWord: "paired",
    });
  }

  for (const device of input.devices) {
    const status: QuickTargetStatus =
      device.status === "connected"
        ? "connected"
        : device.status === "connecting"
          ? "connecting"
          : "disconnected";
    if (status === "connected") connected += 1;
    targets.push({
      id: deviceTargetId(device.profile.id),
      kind: "device",
      refId: device.profile.id,
      label: device.profile.name,
      detail: deviceDetailLine(device),
      status,
      statusWord: deviceStatusWord(status),
    });
  }

  return {
    targets,
    counts: {
      total: targets.length,
      hosts: input.hosts.length,
      devices: input.devices.length,
      connected,
    },
  };
}

/**
 * Default dialog selection (mini mode's active-target rule, adapted):
 * the active tab's Device, else its paired Host, else the Local Host,
 * else the first row, else `null` (the card renders its empty state).
 */
export function defaultQuickTarget(
  targets: readonly QuickTarget[],
  input: {
    activeDeviceId: string | null;
    activeHostId: string | null;
    localHostId: string | null;
  },
): QuickTarget | null {
  const find = (kind: QuickTargetKind, refId: string | null): QuickTarget | undefined =>
    targets.find((t) => t.kind === kind && t.refId === refId);
  if (input.activeDeviceId !== null) {
    const hit = find("device", input.activeDeviceId);
    if (hit !== undefined) return hit;
  }
  if (input.activeHostId !== null && input.activeHostId !== input.localHostId) {
    const hit = find("host", input.activeHostId);
    if (hit !== undefined) return hit;
  }
  return find("local", null) ?? targets[0] ?? null;
}

/** Spoken/printed tally for the dialog header + chip aria-label. */
export function quickTargetCountsLabel(counts: QuickTargetCounts): string {
  const hosts = `${counts.hosts} paired host${counts.hosts === 1 ? "" : "s"}`;
  const devices = `${counts.devices} device${counts.devices === 1 ? "" : "s"}`;
  return `${hosts} · ${devices} · ${counts.connected} connected`;
}

/** Compact chip value (`connected/total`); empty when there are no targets beyond Local. */
export function quickTargetsChipLabel(counts: QuickTargetCounts): string {
  return counts.total === 0 ? "" : `${counts.connected}/${counts.total}`;
}
