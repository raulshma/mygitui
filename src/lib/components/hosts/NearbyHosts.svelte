<script lang="ts">
  /**
   * NearbyHosts — Hosts found on the local network, live. Reads the
   * app-wide discovery store (`$lib/stores/hostDiscovery.svelte.ts`),
   * which browses only while "Find Hosts on this network" is on and the
   * app is visible. A row offers "Pair"; a Host that is already paired on
   * this device says so instead (and notes when discovery re-pointed its
   * address). Nothing here pairs on its own — the pairing ceremony still
   * verifies fingerprint and pin (spec Q9).
   */
  import { Button } from "$lib/components/ui/button/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import type { DiscoveredHost } from "$lib/ipc/client";
  import { sameFingerprint, type PairedHost } from "$lib/ipc/hosts";
  import { appSettings } from "$lib/state/appSettings.svelte";
  import { hostDiscovery } from "$lib/stores/hostDiscovery.svelte";
  import { toast } from "$lib/toast";

  let {
    paired = [],
    busy = false,
    onPair,
  }: {
    /** Paired Hosts, to mark the ones already paired on this device. */
    paired?: PairedHost[];
    busy?: boolean;
    /** The user chose to pair with a discovered Host. */
    onPair: (host: DiscoveredHost) => void;
  } = $props();

  const iconDevices = $derived(appIcon("devices")!);
  const iconSearch = $derived(appIcon("search")!);
  const iconCheck = $derived(appIcon("check")!);
  const iconAlert = $derived(appIcon("triangle-alert")!);
  const iconLock = $derived(appIcon("lock")!);

  const hosts = $derived(hostDiscovery.hosts);
  const blocked = $derived(hostDiscovery.blocked);
  const enabled = $derived(hostDiscovery.enabled);
  const error = $derived(hostDiscovery.error);
  /** The failure as a sentence; messages arrive with or without a full stop. */
  const errorSentence = $derived(
    error === null ? "" : /[.!?]$/.test(error) ? error : `${error}.`,
  );
  /** The browse is wanted and allowed: it is looking, or listing. */
  const active = $derived(enabled && blocked === null && !error);

  function pairedFor(host: DiscoveredHost): PairedHost | undefined {
    return paired.find((p) => p.host_id === host.host_id);
  }

  /**
   * Announcing a Host id this device paired with another key for: not
   * the machine the record belongs to, so it is neither offered nor
   * reported as paired.
   */
  function impostor(host: DiscoveredHost): boolean {
    const record = pairedFor(host);
    return record !== undefined && !sameFingerprint(record.fingerprint, host.fingerprint);
  }

  async function allow(): Promise<void> {
    if (!hostDiscovery.access.canAsk) {
      const opened = await hostDiscovery.openSettings();
      if (!opened) toast("Couldn't open system settings.", { kind: "error" });
      return;
    }
    const granted = await hostDiscovery.requestAccess();
    if (granted) toast("Local-network access granted — looking for Hosts.", { kind: "success" });
    else if (hostDiscovery.access.canAsk) {
      toast("Local-network permission was declined — Hosts on this network stay hidden.", {
        kind: "info",
      });
    }
  }

  function turnOn(): void {
    appSettings.update({ hostDiscoveryAuto: true });
  }
</script>

<div class="flex flex-col gap-2" aria-label="Hosts on this network">
  <div class="flex items-center gap-2">
    <Icon icon={iconDevices} size={16} />
    <span class="text-ui-meta font-medium">Nearby on this network</span>
    {#if hostDiscovery.watching}
      <span class="rounded-full bg-muted px-1.5 py-px text-ui-micro text-muted-foreground">live</span>
    {/if}
    <div class="ml-auto flex items-center gap-2">
      {#if blocked === "permission"}
        <Button size="sm" variant="outline" onclick={() => void allow()}>
          {hostDiscovery.access.canAsk ? "Allow" : "Open settings"}
        </Button>
      {:else if enabled}
        <Button size="sm" variant="ghost" disabled={busy} onclick={() => hostDiscovery.rescan()}>
          Scan again
        </Button>
      {/if}
    </div>
  </div>

  {#if blocked === "permission"}
    <div
      class="flex items-start gap-2 rounded-lg border border-border bg-muted/40 px-3 py-2"
      role="status"
    >
      <Icon icon={iconLock} size={16} />
      <p class="min-w-0 flex-1 text-ui-meta text-muted-foreground">
        {hostDiscovery.access.canAsk
          ? "Android keeps local-network access off until you allow it — that includes finding Hosts and pairing with an address."
          : "Local-network access is turned off for this app in system settings. Hosts on this network stay hidden until it is allowed."}
      </p>
      <Button size="sm" class="flex-none" onclick={() => void allow()}>
        {hostDiscovery.access.canAsk ? "Allow" : "Open settings"}
      </Button>
    </div>
  {:else if !enabled}
    <p class="text-ui-meta text-muted-foreground" role="status">
      Finding Hosts on this network is off.
      <button
        type="button"
        class="font-medium text-primary underline-offset-2 hover:underline"
        onclick={turnOn}>Turn on</button
      > — or enter an address below.
    </p>
  {:else if error}
    <div
      class="flex items-start gap-2 rounded-lg border border-destructive/40 bg-destructive/10 px-3 py-2"
      role="status"
    >
      <Icon icon={iconAlert} size={16} />
      <p class="min-w-0 flex-1 text-ui-meta text-destructive">
        {errorSentence} Enter an address below, or
        <button
          type="button"
          class="font-medium underline-offset-2 hover:underline"
          onclick={() => hostDiscovery.rescan()}>try again</button
        >.
      </p>
    </div>
  {/if}

  {#if active && hostDiscovery.looking}
    <p class="flex items-center gap-2 text-ui-meta text-muted-foreground" role="status">
      <Icon icon={iconSearch} size={14} />
      Looking for Hosts…
    </p>
  {/if}

  <ul class="flex flex-col gap-1.5">
    {#each hosts as host (host.host_id)}
      {@const record = pairedFor(host)}
      {@const moved = record ? hostDiscovery.refreshedFor(host.host_id) : undefined}
      <li
        class="flex items-center gap-3 rounded-lg border border-border bg-background px-3 py-2"
      >
        <Icon icon={iconDevices} size={18} />
        <div class="min-w-0 flex-1">
          <p class="truncate text-ui-base font-medium">{host.display_name}</p>
          <p class="truncate font-mono text-ui-micro text-muted-foreground" title={moved?.address}
            >{host.address}:{host.port}</p
          >
        </div>
        {#if impostor(host)}
          <span
            class="flex flex-none items-center gap-1 text-ui-meta text-destructive"
            title="A Host with this name is paired on this device, but it announced a different fingerprint. This is not that machine."
          >
            <Icon icon={iconAlert} size={14} />
            Different machine
          </span>
        {:else if record}
          <span
            class="flex flex-none items-center gap-1 text-ui-meta text-muted-foreground"
            title={moved ? `Address updated from the paired one to ${moved.address}:${moved.port}` : ""}
          >
            <Icon icon={iconCheck} size={14} />
            Paired{moved ? " · address updated" : ""}
          </span>
        {:else}
          <Button size="sm" variant="outline" class="flex-none" disabled={busy} onclick={() => onPair(host)}>
            Pair
          </Button>
        {/if}
      </li>
    {/each}
  </ul>

  {#if active && hostDiscovery.watching && hosts.length === 0}
    <p class="text-ui-micro text-muted-foreground">
      Hosts appear here when mygitui is running on them with Remote Access on.
    </p>
  {/if}
</div>
