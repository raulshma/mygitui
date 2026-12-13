<script lang="ts">
  /**
   * HostSwitcher — the repo header's "Run on" control (ADR 0009): names
   * the Host the active Repository tab is attached to and lists every
   * other machine holding a Checkout of this Repository (paired Hosts
   * from the persisted Host cache; legacy Devices from the
   * Client-derived identity cache, Phase 2). Picking one switches the
   * tab attach-first;
   * a failed switch leaves the tab untouched and toasts the error.
   * Hidden for plain local tabs with no grouping identity and no other
   * known holder — the header stays free of noise for single-machine
   * repositories.
   */
  import { onMount } from "svelte";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import {
    parseSshUri,
    recentRepos,
    switchTabHost,
    tabStore,
  } from "$lib/stores/tabs.svelte";
  import { hostCheckouts } from "$lib/stores/hostCheckouts.svelte";
  import { repositoryIdentityCache } from "$lib/stores/repositoryIdentityCache.svelte";
  import {
    remoteDeviceChipLabel,
    remoteDevices,
  } from "$lib/stores/remoteDevices.svelte";
  import { hostsList, type PairedHost } from "$lib/ipc/hosts";
  import CloneOnTargetDialog from "$lib/components/header/CloneOnTargetDialog.svelte";
  import {
    sourceRemoteUrlForTab,
    suggestCloneDestination,
    suggestDeviceCloneDestination,
  } from "$lib/stores/hostClone";
  import { groupingKeyOf } from "$lib/overview/repositoryGrouping";
  import { showMenuAtElement, type MenuEntry } from "$lib/components/menu/contextMenuStore.svelte";
  import { describeError } from "$lib/errors";
  import { toast } from "$lib/toast";

  let { repoId }: { repoId: string } = $props();

  const iconHost = $derived(appIcon("devices")!);
  const iconChevronDown = $derived(appIcon("chevron-down")!);

  const tab = $derived(tabStore.tabs.find((entry) => entry.id === repoId) ?? null);
  let anchorEl = $state<HTMLElement | null>(null);
  let switching = $state(false);
  /** Paired Hosts incl. the Local Host stub (clone-on-target menu). */
  let knownHosts = $state<PairedHost[]>([]);
  /** Clone-on-target dialog target, set when the menu picks a machine. */
  let cloneTarget = $state<
    | { kind: "host"; hostId: string; label: string; suggested: string }
    | { kind: "device"; deviceId: string; label: string; suggested: string }
    | null
  >(null);
  let cloneOpen = $state(false);

  interface MemberOption {
    /** Paired Host id; `null` for local/Device members. */
    hostId: string | null;
    /** Legacy Device id (Phase 2); `null` for Host/local members. */
    deviceId: string | null;
    path: string;
    label: string;
    online: boolean;
    current: boolean;
  }

  function deviceLabel(deviceId: string): string {
    return (
      remoteDeviceChipLabel(remoteDevices.byId(deviceId)?.profile) ?? deviceId
    );
  }

  const members = $derived.by((): MemberOption[] => {
    const current = tab;
    if (!current) return [];
    const out: MemberOption[] = [];
    const seen = new Set<string>();
    const currentHostId = current.hostId ?? null;
    const currentDeviceId = current.deviceId ?? null;
    const currentPath = current.checkoutPath ?? current.root;
    if (current.repositoryKey) {
      for (const [hostId, entry] of Object.entries(hostCheckouts.entries)) {
        for (const checkout of entry.checkouts) {
          if (groupingKeyOf(checkout.identity) !== current.repositoryKey) continue;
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
      // ADR 0009 Phase 2: legacy Device Checkouts of this Repository
      // (known `ssh://` roots whose Client-derived identity matches).
      // Candidates come from the identity cache plus library roots so
      // a never-warmed Device recent still lists once its identity is
      // known.
      const deviceRoots = new Set<string>([
        ...Object.keys(repositoryIdentityCache.entries),
        ...recentRepos.list().map((r) => r.path),
        ...tabStore.tabs.map((t) => t.root),
      ]);
      // Local-machine Checkouts the Host cache hasn't enumerated (the
      // Local Host's daemon registry only knows Checkouts opened
      // through it): plain-path roots with a matching cached identity
      // are members too — without this, "This machine" silently drops
      // out of the menu whenever the cache lacks the Local entry.
      // Skipped when the Local Host entry already covers the path.
      const localHostId =
        knownHosts.find((h) => h.endpoints?.some((e) => e.transport === "local"))
          ?.host_id ?? null;
      for (const root of deviceRoots) {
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
  });

  function checkoutPathOf(
    entry: NonNullable<typeof tab>,
  ): string {
    return (
      entry.checkoutPath ??
      parseSshUri(entry.root)?.path ??
      entry.root
    );
  }

  const currentLabel = $derived(members.find((m) => m.current)?.label ?? "This machine");

  /** Cache-sourced clone URL for this tab (Phase 3), when known. */
  const sourceUrl = $derived(tab ? sourceRemoteUrlForTab(tab) : null);

  /**
   * Paired Hosts not already holding this Repository — the "Add to
   * another machine" clone targets (ADR 0009 Phase 3). The Local Host
   * counts as a holder via its cache member when the tab is local.
   */
  const addTargets = $derived.by(() => {
    const holderIds = new Set(
      members.map((m) => m.hostId).filter((id): id is string => id !== null),
    );
    if (tab?.hostId) holderIds.add(tab.hostId);
    return knownHosts
      .filter((h) => !holderIds.has(h.host_id))
      .map((h) => ({
        hostId: h.host_id,
        label: h.display_name || h.host_id,
      }));
  });

  /**
   * Registered Devices not already holding this Repository — the
   * SSH-exec clone targets (ADR 0009 follow-up).
   */
  const addDeviceTargets = $derived.by(() => {
    const holderIds = new Set(
      members
        .map((m) => m.deviceId)
        .filter((id): id is string => id !== null),
    );
    if (tab?.deviceId) holderIds.add(tab.deviceId);
    return remoteDevices.devices
      .map((d) => d.profile.id)
      .filter((id) => !holderIds.has(id))
      .map((id) => ({ deviceId: id, label: deviceLabel(id) }));
  });

  const visible = $derived(
    tab !== null &&
      (members.length > 1 ||
        (tab.hostId ?? null) !== null ||
        (tab.repositoryKey ?? null) !== null ||
        ((addTargets.length > 0 || addDeviceTargets.length > 0) &&
          sourceUrl !== null)),
  );

  function repoBasenameForClone(sourcePath: string): string {
    if (!tab) return "repository";
    return (
      tab.repositoryDisplayName?.split("/").pop() ||
      sourcePath.replace(/[\\/]+$/, "").split(/[\\/]/).pop() ||
      "repository"
    );
  }

  function openCloneFor(target: { hostId: string; label: string }): void {
    if (!tab || !sourceUrl) return;
    const sourcePath = checkoutPathOf(tab);
    cloneTarget = {
      kind: "host",
      hostId: target.hostId,
      label: target.label,
      suggested: suggestCloneDestination(
        target.hostId,
        sourcePath,
        repoBasenameForClone(sourcePath),
      ),
    };
    cloneOpen = true;
  }

  function openCloneForDevice(target: {
    deviceId: string;
    label: string;
  }): void {
    if (!tab || !sourceUrl) return;
    const sourcePath = checkoutPathOf(tab);
    cloneTarget = {
      kind: "device",
      deviceId: target.deviceId,
      label: target.label,
      suggested: suggestDeviceCloneDestination(
        target.deviceId,
        sourcePath,
        repoBasenameForClone(sourcePath),
      ),
    };
    cloneOpen = true;
  }

  async function pick(member: MemberOption): Promise<void> {
    if (!tab || member.current || switching) return;
    switching = true;
    try {
      await switchTabHost(tab.id, {
        hostId: member.hostId,
        deviceId: member.deviceId,
        path: member.path,
      });
    } catch (err) {
      toast(describeError(err), { kind: "error" });
    } finally {
      switching = false;
    }
  }

  function openMenu(): void {
    if (!anchorEl) return;
    const entries: MenuEntry[] = members.map((m) => ({
      id: `${m.deviceId ? `device:${m.deviceId}` : (m.hostId ?? "local")}:${m.path}`,
      label: `${m.current ? "✓ " : ""}${m.label} — ${m.path}${m.online ? "" : " (offline)"}`,
      disabled: m.current,
      run: () => void pick(m),
    }));
    // ADR 0009 Phase 3: clone onto a machine that doesn't hold this
    // Repository yet (daemon-executed for Hosts, SSH-exec for Devices;
    // needs a cache-known remote URL).
    if (addTargets.length > 0 || addDeviceTargets.length > 0) {
      entries.push({ separator: true });
      for (const target of addTargets) {
        entries.push({
          id: `add:${target.hostId}`,
          label: sourceUrl
            ? `+ Add to ${target.label}`
            : `+ Add to ${target.label} — no remote URL known`,
          disabled: sourceUrl === null,
          run: () => openCloneFor(target),
        });
      }
      for (const target of addDeviceTargets) {
        entries.push({
          id: `add-device:${target.deviceId}`,
          label: sourceUrl
            ? `+ Add to ${target.label}`
            : `+ Add to ${target.label} — no remote URL known`,
          disabled: sourceUrl === null,
          run: () => openCloneForDevice(target),
        });
      }
    }
    showMenuAtElement(anchorEl, entries);
  }

  onMount(() => {
    // Always learn the paired-Host list (clone targets) and refresh
    // stale/missing cache entries (throttled in the store). The old
    // "only when the cache is completely empty" rule left sibling
    // Hosts out of the menu whenever a persisted cache existed but
    // was stale or lacked a newly paired Host.
    void hostsList()
      .then((list) => {
        knownHosts = list.hosts;
        return hostCheckouts.refreshAllIfStale(list.hosts);
      })
      .catch(() => undefined);
  });

  // Repo-change reconcile (this component persists across tab/host
  // switches): attach a missing grouping identity so members can be
  // derived at all, and kick a throttled Host refresh so newly paired
  // or newly online Hosts join the menu without an Overview visit.
  $effect(() => {
    const current = tab;
    if (!current) return;
    if (!current.hostId && !current.repositoryKey) {
      void tabStore.ensureRepositoryIdentity(current.id);
    }
    if (knownHosts.length > 0) {
      void hostCheckouts.refreshAllIfStale(knownHosts);
    }
  });
</script>

{#if visible && tab}
  <Hint label={`Run on — ${currentLabel}`}>
    {#snippet child({ props })}
      <Button
        bind:ref={anchorEl}
        class="host-chip h-auto min-w-0 flex-none gap-1 rounded-full px-2 py-px focus-visible:outline-2 focus-visible:outline-primary focus-visible:outline-offset-1 hover:brightness-[1.08] [&_svg]:flex-none"
        variant="secondary"
        type="button"
        {...props}
        aria-label={`Run on ${currentLabel} — switch host`}
        aria-haspopup="menu"
        disabled={switching}
        onclick={openMenu}
      >
        <Icon icon={iconHost} size={12} />
        <span class="max-w-28 truncate">{switching ? "Switching…" : currentLabel}</span>
        <Icon icon={iconChevronDown} size={10} />
      </Button>
    {/snippet}
  </Hint>

  {#if cloneOpen && cloneTarget && tab && sourceUrl}
    {#key `${cloneTarget.kind}:${cloneTarget.kind === "host" ? cloneTarget.hostId : cloneTarget.deviceId}:${tab.id}`}
      <CloneOnTargetDialog
        bind:open={cloneOpen}
        source={tab}
        sourceName={tab.repositoryDisplayName ?? tab.name}
        {sourceUrl}
        targetHostId={cloneTarget.kind === "host" ? cloneTarget.hostId : undefined}
        targetDeviceId={cloneTarget.kind === "device"
          ? cloneTarget.deviceId
          : undefined}
        targetLabel={cloneTarget.label}
        suggestedDestination={cloneTarget.suggested}
        repositoryKey={tab.repositoryKey ?? null}
      />
    {/key}
  {/if}
{/if}
