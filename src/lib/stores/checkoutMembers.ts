import { parseSshUri, type Tab } from "./tabs.svelte";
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

export function checkoutMembers(current: Tab): MemberOption[] {
  const out: MemberOption[] = [];
  const seen = new Set<string>();
  const currentHostId = current.hostId ?? null;
  const currentDeviceId = current.deviceId ?? null;
  const currentPath = current.checkoutPath ?? current.root;
  if (current.repositoryKey) {
    for (const [hostId, entry] of Object.entries(hostCheckouts.entries)) {
      for (const checkout of entry.checkouts) {
        if (groupingKeyOf(checkout.identity) !== current.repositoryKey) continue;
        if (hostId === hostCheckouts.localHostId && !currentHostId && !currentDeviceId && checkout.path === currentPath) continue;
        const key = `host:${hostId}\n${checkout.path}`;
        if (seen.has(key)) continue;
        seen.add(key);
        out.push({
          hostId,
          deviceId: null,
          path: checkout.path,
          label: hostCheckouts.labelFor(hostId),
          online: entry.online,
          current: currentHostId === hostId && checkout.path === currentPath,
        });
      }
    }
    // Local-machine Checkouts the Host cache hasn't enumerated (the
    // Local Host's daemon registry only knows Checkouts opened
    // through it): plain-path roots with a matching cached identity
    // are members too — without this, "This machine" silently drops
    // out of the menu whenever the cache lacks the Local entry.
    // Skipped when the Local Host entry already covers the path.
    const localHostId = hostCheckouts.localHostId;
    for (const root of Object.keys(repositoryIdentityCache.entries)) {
      const parsed = parseSshUri(root);
      if (!parsed) {
        if (root.includes("://")) continue;
        if (repositoryIdentityCache.keyFor(root) !== current.repositoryKey) continue;
        if (
          localHostId !== null &&
          out.some((m) => m.hostId === localHostId && m.path === root)
        ) {
          continue;
        }
        const key = `local\n${root}`;
        if (seen.has(key)) continue;
        seen.add(key);
        out.push({
          hostId: null,
          deviceId: null,
          path: root,
          label: "This machine",
          online: true,
          current:
            currentHostId === null &&
            currentDeviceId === null &&
            checkoutPathOf(current) === root,
        });
        continue;
      }
      if (repositoryIdentityCache.keyFor(root) !== current.repositoryKey) continue;
      const key = `device:${parsed.deviceId}\n${parsed.path}`;
      if (seen.has(key)) continue;
      seen.add(key);
      out.push({
        hostId: null,
        deviceId: parsed.deviceId,
        path: parsed.path,
        label: deviceLabel(parsed.deviceId),
        online: remoteDevices.statusOf(parsed.deviceId) === "connected",
        current:
          currentDeviceId === parsed.deviceId && checkoutPathOf(current) === parsed.path,
      });
    }
  }
  if (!out.some((m) => m.current)) {
    out.unshift(
      currentDeviceId
        ? {
            hostId: null,
            deviceId: currentDeviceId,
            path: parseSshUri(current.root)?.path ?? currentPath,
            label: deviceLabel(currentDeviceId),
            online: remoteDevices.statusOf(currentDeviceId) === "connected",
            current: true,
          }
        : {
            hostId: currentHostId,
            deviceId: null,
            path: currentPath,
            label: currentHostId ? hostCheckouts.labelFor(currentHostId) : "This machine",
            online: true,
            current: true,
          },
    );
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
