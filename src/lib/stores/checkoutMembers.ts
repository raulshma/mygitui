import { parseSshUri, type HostSwitchTarget, type Tab } from "./tabs.svelte";
import { hostCheckouts } from "./hostCheckouts.svelte";
import { repositoryIdentityCache } from "./repositoryIdentityCache.svelte";
import { remoteDeviceChipLabel, remoteDevices } from "./remoteDevices.svelte";
import { groupingKeyOf } from "$lib/overview/repositoryGrouping";

export interface MemberOption {
  /** Paired Host id; `null` for local/Device members. */
  hostId: string | null;
  /** Legacy Device id (Phase 2); `null` for Host/local members. */
  deviceId: string | null;
  path: string;
  label: string;
  online: boolean;
  current: boolean;
}

export function deviceLabel(deviceId: string): string {
  return (
    remoteDeviceChipLabel(remoteDevices.byId(deviceId)?.profile) ?? deviceId
  );
}

export function machineKey({ hostId, deviceId }: HostSwitchTarget): string {
  if (deviceId) return "device:" + deviceId;
  return hostId && hostId !== hostCheckouts.localHostId ? "host:" + hostId : "local";
}

/** Compare Windows aliases without folding case on POSIX or changing the IPC path. */
export function checkoutKey(destination: HostSwitchTarget): string {
  const { path } = destination;
  const windows = /^[a-z]:[\\/]|^\\\\|^\/\//i.test(path);
  const normalized = windows ? path.replace(/[\\/]+/g, "/").toLowerCase() : path;
  return JSON.stringify([machineKey(destination), normalized.replace(/\/+$/, "")]);
}

export function checkoutMembers(current: Tab): MemberOption[] {
  const out: MemberOption[] = [];
  const seen = new Set<string>();
  function add(hostId: string | null, deviceId: string | null, path: string, online: boolean) {
    const destination = { hostId, deviceId, path };
    const key = checkoutKey(destination);
    if (seen.has(key)) return;
    seen.add(key);
    const label = deviceId ? deviceLabel(deviceId)
      : hostId && hostId !== hostCheckouts.localHostId ? hostCheckouts.labelFor(hostId)
      : "This machine";
    out.push({ ...destination, label, online, current: out.length === 0 });
  }

  // Preserve the active tab's exact route when both caches report aliases.
  const host = current.hostId ?? null;
  const device = current.deviceId ?? null;
  add(host, device, checkoutPathOf(current), device
    ? remoteDevices.statusOf(device) === "connected"
    : host ? (hostCheckouts.entry(host)?.online ?? true) : true);
  if (!current.repositoryKey) return out;

  for (const [hostId, entry] of Object.entries(hostCheckouts.entries)) {
    for (const checkout of entry.checkouts) {
      if (groupingKeyOf(checkout.identity) === current.repositoryKey) {
        add(hostId, null, checkout.path, entry.online);
      }
    }
  }
  // The daemon registry may omit local checkouts opened directly by the client.
  for (const root of Object.keys(repositoryIdentityCache.entries)) {
    if (repositoryIdentityCache.keyFor(root) !== current.repositoryKey) continue;
    const parsed = parseSshUri(root);
    if (parsed) {
      add(null, parsed.deviceId, parsed.path, remoteDevices.statusOf(parsed.deviceId) === "connected");
    } else if (!root.includes("://")) {
      add(null, null, root, true);
    }
  }
  return out;
}

export function checkoutPathOf(entry: Tab): string {
  return (
    entry.checkoutPath ??
    parseSshUri(entry.root)?.path ??
    entry.root
  );
}
