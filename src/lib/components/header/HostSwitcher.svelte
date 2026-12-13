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
  import { hostsList } from "$lib/ipc/hosts";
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
      for (const root of deviceRoots) {
        const parsed = parseSshUri(root);
        if (!parsed) continue;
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
  const visible = $derived(
    tab !== null &&
      (members.length > 1 ||
        (tab.hostId ?? null) !== null ||
        (tab.repositoryKey ?? null) !== null),
  );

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
    showMenuAtElement(anchorEl, entries);
  }

  onMount(() => {
    // Cold cache (Overview never activated): enumerate once in the
    // background so the switcher can list sibling Hosts.
    if (Object.keys(hostCheckouts.entries).length === 0) {
      void hostsList()
        .then((list) => hostCheckouts.refreshAll(list.hosts))
        .catch(() => undefined);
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
{/if}
