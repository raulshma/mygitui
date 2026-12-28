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
    switchTabHost,
    tabStore,
  } from "$lib/stores/tabs.svelte";
  import { hostCheckouts } from "$lib/stores/hostCheckouts.svelte";
  import { checkoutMembers, checkoutPathOf, deviceLabel, machineKey, type MemberOption } from "$lib/stores/checkoutMembers";
  import {
    remoteDevices,
  } from "$lib/stores/remoteDevices.svelte";
  import { hostsList, type PairedHost } from "$lib/ipc/hosts";
  import CloneOnTargetDialog from "$lib/components/header/CloneOnTargetDialog.svelte";
  import {
    sourceRemoteUrlForTab,
    suggestCloneDestination,
    suggestDeviceCloneDestination,
  } from "$lib/stores/hostClone";
  import { contextMenu, showMenuAtElement, type MenuEntry } from "$lib/components/menu/contextMenuStore.svelte";
  import { localWorktrees, worktrees } from "$lib/ipc/client";
  import { shortCheckoutPath, worktreeGroups, type WorktreeListing } from "./worktreeMenu";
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

  const members = $derived(tab ? checkoutMembers(tab) : []);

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
    if (hostCheckouts.localHostId && members.some((m) => !m.hostId && !m.deviceId)) {
      holderIds.add(hostCheckouts.localHostId);
    }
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

  function buildMenu(options: MemberOption[], listings: WorktreeListing[]): MenuEntry[] {
    const entries: MenuEntry[] = [];
    for (const [key, group] of worktreeGroups(options, listings)) {
      if (entries.length) entries.push({ separator: true });
      const machine = group[0]!.member.label + (group.some(({ member }) => member.online) ? "" : " (offline)");
      group.forEach(({ member, label, badge }, index) => {
        entries.push({
          id: key + ":" + member.path,
          heading: index === 0 ? machine : undefined,
          headingIcon: iconHost,
          icon: appIcon(badge === "Checkout" ? "folder" : "account-tree")!,
          label,
          badge,
          current: member.current,
          detail: shortCheckoutPath(member.path),
          title: member.path,
          ariaLabel: [machine, label, badge, member.current && "Current", member.path].filter(Boolean).join(" — "),
          disabled: member.current,
          run: () => void pick(member),
        });
      });
    }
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
    return entries;
  }

  function openMenu(): void {
    if (!anchorEl || !tab) return;
    const id = tab.id;
    const options = members;
    const current = options.find((m) => m.current)!;
    const listings: WorktreeListing[] = [];
    showMenuAtElement(anchorEl, buildMenu(options, listings));
    // Populate each machine independently. A slow response must never reopen
    // a dismissed menu or overwrite a newer menu at the same anchor.
    const opened = contextMenu.entries;
    function read(source: MemberOption, request: ReturnType<typeof worktrees>) {
      void request.then((trees) => {
        if (!trees?.length || tab?.id !== id || contextMenu.entries !== opened) return;
        listings.push({ source, trees });
        opened.splice(0, opened.length, ...buildMenu(options, listings));
      }).catch(() => {
        // Keep cached checkout paths available when a listing fails.
      });
    }

    const local = options.filter((m) => machineKey(m) === "local");
    if (machineKey(current) !== "local" && !tab.openError) {
      read(current, worktrees(id));
    }
    if (local.length) {
      read(local[0]!, localWorktrees(local.map((m) => m.path)));
    }
  }

  /**
   * Loads the paired-Host list (clone targets) and refreshes stale or
   * missing checkout caches (throttled in the store). The old "only
   * when the cache is completely empty" rule left sibling Hosts out of
   * the menu whenever a persisted cache existed but was stale or lacked
   * a newly paired Host.
   *
   * A refused load retries with backoff while mounted. This chip
   * persists across tab and Host switches, so "retry on remount" could
   * mean never — and without the list there are no clone targets, which
   * turns `visible` off and hides the chip outright (the Host bridge
   * still starting at app launch was enough).
   */
  const HOSTS_RETRY_MS = [500, 2_000, 5_000, 15_000, 60_000];
  let hostsTimer: ReturnType<typeof setTimeout> | null = null;
  let hostsAttempt = 0;
  let loadingHosts = false;

  async function loadHosts(): Promise<void> {
    if (loadingHosts) return;
    loadingHosts = true;
    let list: Awaited<ReturnType<typeof hostsList>>;
    try {
      list = await hostsList();
    } catch {
      loadingHosts = false;
      hostsTimer = setTimeout(
        () => {
          hostsTimer = null;
          void loadHosts();
        },
        HOSTS_RETRY_MS[Math.min(hostsAttempt++, HOSTS_RETRY_MS.length - 1)]!,
      );
      return;
    }
    loadingHosts = false;
    hostsAttempt = 0;
    // A lane without the op resolves null instead of rejecting (the e2e
    // harness's generic fallback): no list and a hidden chip, not a page
    // error — which raises the runtime-error banner over the whole app.
    knownHosts = list?.hosts ?? [];
    // Best-effort: cached checkout paths stay usable when it fails.
    hostCheckouts.refreshAllIfStale(knownHosts).catch(() => undefined);
  }

  onMount(() => {
    void loadHosts();
    return () => {
      if (hostsTimer !== null) clearTimeout(hostsTimer);
    };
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
  <Hint label={`Run on — ${currentLabel} — ${checkoutPathOf(tab)}`}>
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
