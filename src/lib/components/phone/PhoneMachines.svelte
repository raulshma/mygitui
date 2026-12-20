<script lang="ts">
  /**
   * Machines (phone): every machine this device can work with — Hosts
   * found on the local network, paired Hosts and SSH machines — each a
   * tap away from its detail screen. Pairing and adding an SSH machine
   * are asked for from the shell (the pairing sheet and the dialogs it
   * owns); this screen only lists.
   */
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import iconComputer from "@ktibow/iconset-material-symbols/computer";
  import iconQrScanner from "@ktibow/iconset-material-symbols/qr-code-scanner";
  import BottomSheet from "./BottomSheet.svelte";
  import PhoneAppBar from "./PhoneAppBar.svelte";
  import NearbyHosts from "$lib/components/hosts/NearbyHosts.svelte";
  import type { DiscoveredHost } from "$lib/ipc/client";
  import type { PairedHost } from "$lib/ipc/hosts";
  import { hostCheckouts } from "$lib/stores/hostCheckouts.svelte";
  import { remoteDevices } from "$lib/stores/remoteDevices.svelte";
  import { emitUiEvent } from "$lib/palette/events";

  let {
    hosts,
    localHostId = "",
    busy = false,
    error = "",
    onRefresh,
    onPair,
    onScan,
    onOpenHost,
    onOpenDevice,
  }: {
    hosts: PairedHost[];
    /** The Local Host's id, to say "This device" instead of its hostname. */
    localHostId?: string;
    busy?: boolean;
    /** Why the paired-Host list could not be read (empty when it was). */
    error?: string;
    onRefresh: () => void;
    /** Pairs with a typed address, or with a discovered Host. */
    onPair: (preset?: { address: string; port: number }) => void;
    /** Opens the camera to scan a Host's pairing QR. */
    onScan: () => void;
    onOpenHost: (hostId: string) => void;
    onOpenDevice: (deviceId: string) => void;
  } = $props();

  const icon = $derived({
    add: appIcon("add")!,
    more: appIcon("more-vert")!,
    refresh: appIcon("refresh")!,
    // Hosts share the desktop's "machines" glyph; an SSH machine is a
    // computer you shell into.
    host: appIcon("devices")!,
    device: iconComputer,
    qr: iconQrScanner,
    link: appIcon("link")!,
    chevron: appIcon("chevron-right")!,
    star: appIcon("star")!,
  });

  let addOpen = $state(false);

  function hostState(host: PairedHost): { online: boolean; detail: string } {
    if (host.host_id === localHostId) return { online: true, detail: "This device · Host" };
    const entry = hostCheckouts.entries[host.host_id];
    const count = entry?.checkouts.length ?? 0;
    const repositories = `${count} ${count === 1 ? "repository" : "repositories"}`;
    if (!entry) return { online: false, detail: "Not listed yet" };
    return {
      online: entry.online,
      detail: entry.online ? `Online · ${repositories}` : `Offline · ${repositories}`,
    };
  }

  function onNearbyPair(host: DiscoveredHost): void {
    onPair({ address: host.address, port: host.port });
  }

  function scan(): void {
    addOpen = false;
    onScan();
  }
</script>

<section class="flex min-h-0 flex-1 flex-col" aria-label="Machines" data-phone-screen="machines">
  <PhoneAppBar title="Machines">
    {#snippet actions()}
      <button
        class="grid size-12 place-items-center rounded-full border-0 bg-transparent text-foreground active:bg-muted"
        type="button"
        disabled={busy}
        onclick={onRefresh}
        aria-label="Refresh"
      >
        <span class={busy ? "animate-spin" : ""}><Icon icon={icon.refresh} size={22} /></span>
      </button>
      <button
        class="grid size-12 place-items-center rounded-full border-0 bg-transparent text-foreground active:bg-muted"
        type="button"
        onclick={() => (addOpen = true)}
        aria-label="Add machine"
      >
        <Icon icon={icon.add} size={24} />
      </button>
    {/snippet}
  </PhoneAppBar>

  <div class="min-h-0 flex-1 overflow-y-auto px-3 pb-6">
    <div class="rounded-3xl bg-muted/40 p-3">
      <NearbyHosts paired={hosts} {busy} onPair={onNearbyPair} />
    </div>

    <h2 class="m-0 mt-6 mb-1 px-2 text-sm font-semibold text-muted-foreground">Hosts</h2>
    {#if error}
      <p class="m-0 px-2 py-3 text-sm leading-relaxed text-destructive" role="alert">
        Couldn't load the Host list: {error}
      </p>
    {:else if hosts.length === 0}
      <p class="m-0 px-2 py-3 text-sm leading-relaxed text-muted-foreground">
        No paired Hosts yet. Pair with a machine running myGit UI to open its repositories here.
      </p>
    {:else}
      <ul class="m-0 flex list-none flex-col gap-0.5 p-0">
        {#each hosts as host (host.host_id)}
          {@const state = hostState(host)}
          <li>
            <button
              class="flex w-full cursor-pointer items-center gap-3 rounded-2xl border-0 bg-transparent px-2 py-3 text-left text-foreground active:bg-muted"
              type="button"
              onclick={() => onOpenHost(host.host_id)}
              data-testid="phone-host-row"
              data-host-id={host.host_id}
            >
              <span class="grid size-11 flex-none place-items-center rounded-2xl bg-primary/10 text-primary-ink" aria-hidden="true">
                <Icon icon={icon.host} size={22} />
              </span>
              <span class="flex min-w-0 flex-1 flex-col gap-0.5">
                <span class="truncate text-[1rem] leading-5 font-medium">{host.display_name || "Host"}</span>
                <span class="truncate text-sm text-muted-foreground">{state.detail}</span>
              </span>
              <span
                class="size-2.5 flex-none rounded-full {state.online ? 'bg-primary' : 'bg-muted-foreground/50'}"
                title={state.online ? "Online" : "Offline"}
              ></span>
              <span class="flex-none text-muted-foreground"><Icon icon={icon.chevron} size={20} /></span>
            </button>
          </li>
        {/each}
      </ul>
    {/if}

    <h2 class="m-0 mt-6 mb-1 px-2 text-sm font-semibold text-muted-foreground">SSH machines</h2>
    {#if remoteDevices.loadError && remoteDevices.devices.length === 0}
      <p class="m-0 px-2 py-3 text-sm leading-relaxed text-destructive" role="alert">
        Couldn't load the machine list: {remoteDevices.loadError}
      </p>
    {:else if remoteDevices.devices.length === 0}
      <p class="m-0 px-2 py-3 text-sm leading-relaxed text-muted-foreground">
        No SSH machines yet. Add one to browse its repositories; on a desktop it can also be set
        up as a Host from here.
      </p>
    {:else}
      <ul class="m-0 flex list-none flex-col gap-0.5 p-0">
        {#each remoteDevices.devices as device (device.profile.id)}
          <li>
            <button
              class="flex w-full cursor-pointer items-center gap-3 rounded-2xl border-0 bg-transparent px-2 py-3 text-left text-foreground active:bg-muted"
              type="button"
              onclick={() => onOpenDevice(device.profile.id)}
              data-testid="phone-device-row"
              data-device-id={device.profile.id}
            >
              <span class="grid size-11 flex-none place-items-center rounded-2xl bg-primary/10 text-primary-ink" aria-hidden="true">
                <Icon icon={icon.device} size={22} />
              </span>
              <span class="flex min-w-0 flex-1 flex-col gap-0.5">
                <span class="truncate text-[1rem] leading-5 font-medium">{device.profile.name}</span>
                <span class="truncate font-mono text-xs text-muted-foreground">
                  {device.profile.username}@{device.profile.host}:{device.profile.port}
                </span>
              </span>
              <span class="flex-none rounded-full bg-muted px-2.5 py-1 text-xs text-muted-foreground" data-status={device.status}>
                {device.status}
              </span>
            </button>
          </li>
        {/each}
      </ul>
    {/if}
  </div>
</section>

<BottomSheet bind:open={addOpen} title="Add a machine">
  <div class="flex flex-col">
    <button
      class="flex w-full cursor-pointer items-center gap-4 rounded-2xl border-0 bg-transparent px-3 py-3 text-left text-foreground active:bg-muted"
      type="button"
      onclick={scan}
    >
      <span class="grid size-11 flex-none place-items-center rounded-full bg-primary/10 text-primary-ink" aria-hidden="true">
        <Icon icon={icon.qr} size={22} />
      </span>
      <span class="flex min-w-0 flex-col gap-0.5">
        <span class="text-[1rem] font-medium">Scan a pairing QR code</span>
        <span class="text-sm text-muted-foreground">Shown on the Host's Remote Access card</span>
      </span>
    </button>
    <button
      class="flex w-full cursor-pointer items-center gap-4 rounded-2xl border-0 bg-transparent px-3 py-3 text-left text-foreground active:bg-muted"
      type="button"
      onclick={() => {
        addOpen = false;
        onPair();
      }}
    >
      <span class="grid size-11 flex-none place-items-center rounded-full bg-primary/10 text-primary-ink" aria-hidden="true">
        <Icon icon={icon.link} size={22} />
      </span>
      <span class="flex min-w-0 flex-col gap-0.5">
        <span class="text-[1rem] font-medium">Pair with a Host</span>
        <span class="text-sm text-muted-foreground">Enter its address and the code it shows</span>
      </span>
    </button>
    <button
      class="flex w-full cursor-pointer items-center gap-4 rounded-2xl border-0 bg-transparent px-3 py-3 text-left text-foreground active:bg-muted"
      type="button"
      onclick={() => {
        addOpen = false;
        emitUiEvent("open-add-device");
      }}
    >
      <span class="grid size-11 flex-none place-items-center rounded-full bg-primary/10 text-primary-ink" aria-hidden="true">
        <Icon icon={icon.device} size={22} />
      </span>
      <span class="flex min-w-0 flex-col gap-0.5">
        <span class="text-[1rem] font-medium">Add an SSH machine</span>
        <span class="text-sm text-muted-foreground">Browse its files and open its repositories</span>
      </span>
    </button>
  </div>
</BottomSheet>
