<script module lang="ts">
  /** The last settings request any phone shell acted on (the shell remounts per screen). */
  let consumedSettingsNonce = 0;
</script>

<script lang="ts">
  /**
   * Phone shell: the three root destinations of the bottom bar and the
   * detail screens pushed over them (see `phoneNav.svelte.ts`). It is
   * the phone's equivalent of the desktop Overview — `App.svelte` mounts
   * it where that goes and hands it the two things only the shell can
   * do: open a repository and pick a local folder.
   *
   * Each destination mounts on its first visit and stays mounted after
   * (hidden, never unmounted), so a list keeps its scroll and its data
   * across tab switches and detail screens. A detail renders in place of
   * the destination under it, with its own app bar; its up arrow and
   * system Back both pop it (`routeBack` reads the same stack). On a
   * root destination Back leaves the app, as on every Android app.
   */
  import { onMount, untrack } from "svelte";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import type { SectionId } from "$lib/components/settings/SettingsDialog.svelte";
  import PhoneAppBar from "./PhoneAppBar.svelte";
  import PhoneDeviceDetail from "./PhoneDeviceDetail.svelte";
  import PhoneHome from "./PhoneHome.svelte";
  import PhoneHostDetail from "./PhoneHostDetail.svelte";
  import PhoneMachines from "./PhoneMachines.svelte";
  import PhoneNavBar from "./PhoneNavBar.svelte";
  import PhoneOpenFolder from "./PhoneOpenFolder.svelte";
  import PairingSheet from "./PairingSheet.svelte";
  import { canScanQr, scanPairingQr } from "$lib/android/qrscan";
  import { phoneNav, type PhoneTab } from "$lib/layout/phoneNav.svelte";
  import {
    hostLocalStatus,
    hostsList,
    parseQrPairingPayload,
    type PairedHost,
    type QrPairingPayload,
  } from "$lib/ipc/hosts";
  import { describeError } from "$lib/errors";
  import { onUiEvent } from "$lib/palette/events";
  import { hostCheckouts } from "$lib/stores/hostCheckouts.svelte";
  import { remoteDevices } from "$lib/stores/remoteDevices.svelte";
  import { toast } from "$lib/toast";

  let {
    onOpenRepo,
    onPickFolder,
    settingsSection,
    settingsNonce = 0,
  }: {
    /** Opens a repository (local path, `host://…` or `ssh://…`). */
    onOpenRepo: (path: string) => void;
    /** The system folder picker of this device. */
    onPickFolder: () => void;
    /** The section `openSettings` asked for (App's `open-settings` event). */
    settingsSection: SectionId;
    /** Bumped by `App.svelte` each time settings are asked for. */
    settingsNonce?: number;
  } = $props();

  const iconRefresh = $derived(appIcon("refresh")!);

  // Destinations mount on their first visit and stay mounted after.
  let visited = $state<Record<PhoneTab, boolean>>({
    home: true,
    machines: phoneNav.tab === "machines",
    settings: phoneNav.tab === "settings",
  });
  $effect(() => {
    const tab = phoneNav.tab;
    untrack(() => {
      if (!visited[tab]) visited = { ...visited, [tab]: true };
    });
  });

  // Paired Hosts (the list and every detail read this one copy).
  let hosts = $state<PairedHost[]>([]);
  let localHostId = $state("");
  let hostsBusy = $state(false);
  /** Why the list could not be read; Machines says so next to its retry. */
  let hostsError = $state("");

  async function refreshHosts(): Promise<void> {
    if (hostsBusy) return;
    hostsBusy = true;
    try {
      const [list, local] = await Promise.all([hostsList(), hostLocalStatus()]);
      // A Host that answers with something unusable is an empty list, not
      // an exception at boot.
      hosts = Array.isArray(list?.hosts) ? list.hosts : [];
      localHostId = local?.host_id ?? "";
      hostsError = "";
      void hostCheckouts.refreshAll(hosts);
    } catch (err) {
      // Shown on the Machines screen; a start-up toast would only cover
      // the navigation bar.
      hostsError = describeError(err);
    } finally {
      hostsBusy = false;
    }
  }

  // Pairing sheet: `preset` fills the address (a Nearby Host); `payload`
  // is a scanned QR the sheet asks to confirm.
  let pairingOpen = $state(false);
  let pairingPreset = $state<{ address: string; port: number } | null>(null);
  let pairingPayload = $state<QrPairingPayload | null>(null);

  function pair(preset?: { address: string; port: number }): void {
    pairingPayload = null;
    pairingPreset = preset ?? null;
    pairingOpen = true;
  }

  function scan(): void {
    // The camera app returns the code as a deep link; it arrives below.
    if (canScanQr()) void scanPairingQr();
  }

  /** A QR the camera read, or a `mygitui://pair` link: confirm it in the sheet. */
  function receivePairing(url: string): void {
    const parsed = parseQrPairingPayload(url);
    if (!parsed) {
      toast("That doesn't look like a mygitui pairing QR code.", { kind: "error" });
      return;
    }
    phoneNav.setTab("machines");
    pairingPreset = null;
    pairingPayload = parsed;
    pairingOpen = true;
  }

  function openSettings(section: SectionId): void {
    phoneNav.setTab("settings");
    phoneNav.push({ kind: "settings-section", section });
  }

  // Settings are the heaviest destination: loaded on first visit only.
  const settingsLoaded = $derived(visited.settings);

  // "Open settings" while this shell is mounted, or while it was not
  // (inside a repository — the request waits for the shell, once).
  let lastNonce = consumedSettingsNonce;
  $effect(() => {
    const nonce = settingsNonce;
    if (nonce === lastNonce) return;
    lastNonce = nonce;
    consumedSettingsNonce = nonce;
    openSettings(settingsSection);
  });

  const top = $derived(phoneNav.top);
  const showingDetail = $derived(top !== null);
  const topHost = $derived(
    top?.kind === "host-detail" ? (hosts.find((host) => host.host_id === top.hostId) ?? null) : null,
  );
  const settingsScreen = $derived(top?.kind === "settings-section" ? top : null);
  let sectionTitle = $state("");

  function openPickedFolder(path: string): void {
    phoneNav.clear();
    onOpenRepo(path);
  }

  onMount(() => {
    void refreshHosts();
    if (remoteDevices.devices.length === 0) void remoteDevices.load();
    // A payload that arrived before this shell mounted (cold start from
    // the scanner) was stashed for whoever pairs first.
    try {
      const pending = localStorage.getItem("mygitui.pending-pair-payload");
      if (pending) {
        localStorage.removeItem("mygitui.pending-pair-payload");
        receivePairing(pending);
      }
    } catch {
      // Storage unavailable: the live event still covers later scans.
    }
    return onUiEvent("host-pair-payload", ({ url }) => receivePairing(url));
  });
</script>

<!-- min-w-0: a row-flex item defaults to its content's min-content width,
     which a Home with many filter chips would stretch past the screen
     (taking the navigation bar with it). -->
<div class="flex min-h-0 min-w-0 flex-1 flex-col" data-testid="phone-shell">
  <!-- Destinations: always mounted once visited, hidden under another
       tab or a detail screen. -->
  <div class="flex min-h-0 flex-1 flex-col" class:hidden={phoneNav.tab !== "home" || showingDetail} data-phone-root="home">
    <PhoneHome {onOpenRepo} {onPickFolder} />
  </div>
  {#if visited.machines}
    <div class="flex min-h-0 flex-1 flex-col" class:hidden={phoneNav.tab !== "machines" || showingDetail} data-phone-root="machines">
      <PhoneMachines
        {hosts}
        {localHostId}
        busy={hostsBusy}
        error={hostsError}
        onRefresh={() => void refreshHosts()}
        onPair={pair}
        onScan={scan}
        onOpenHost={(hostId) => phoneNav.push({ kind: "host-detail", hostId })}
        onOpenDevice={(deviceId) => phoneNav.push({ kind: "device-detail", deviceId })}
      />
    </div>
  {/if}
  {#if visited.settings}
    <div class="flex min-h-0 flex-1 flex-col" class:hidden={phoneNav.tab !== "settings" || showingDetail} data-phone-root="settings">
      <PhoneAppBar title="Settings">
        {#snippet actions()}
          <button
            class="grid size-12 place-items-center rounded-full border-0 bg-transparent text-foreground active:bg-muted"
            type="button"
            disabled={hostsBusy}
            onclick={() => void refreshHosts()}
            aria-label="Refresh machines"
          >
            <span class={hostsBusy ? "animate-spin" : ""}><Icon icon={iconRefresh} size={22} /></span>
          </button>
        {/snippet}
      </PhoneAppBar>
      {#if settingsLoaded}
        {#await import("$lib/components/settings/SettingsDialog.svelte") then SettingsModule}
          <SettingsModule.default
            embedded="list"
            onSelectSection={(id) => phoneNav.push({ kind: "settings-section", section: id })}
          />
        {/await}
      {/if}
    </div>
  {/if}

  <!-- The detail screen on top of the current destination. -->
  {#if top?.kind === "host-detail" && topHost}
    <PhoneHostDetail
      host={topHost}
      onBack={() => phoneNav.pop()}
      onOpenFolder={() => phoneNav.push({ kind: "open-folder", hostId: topHost.host_id })}
    />
  {:else if top?.kind === "device-detail"}
    <PhoneDeviceDetail
      deviceId={top.deviceId}
      onBack={() => phoneNav.pop()}
      onOpenFolder={() => phoneNav.push({ kind: "open-folder" })}
    />
  {:else if top?.kind === "open-folder"}
    <PhoneOpenFolder
      {hosts}
      hostId={top.hostId ?? null}
      onBack={() => phoneNav.pop()}
      onOpen={openPickedFolder}
    />
  {:else if settingsScreen}
    <PhoneAppBar title={sectionTitle || "Settings"} backLabel="Settings" onBack={() => phoneNav.pop()} />
    {#await import("$lib/components/settings/SettingsDialog.svelte") then SettingsModule}
      <SettingsModule.default
        embedded="section"
        section={settingsScreen.section as SectionId}
        onSelectSection={(section) => phoneNav.push({ kind: "settings-section", section })}
        onSectionTitle={(title) => (sectionTitle = title)}
      />
    {/await}
  {/if}
  <PhoneNavBar />
</div>

<PairingSheet
  bind:open={pairingOpen}
  payload={pairingPayload}
  preset={pairingPreset}
  onPaired={() => void refreshHosts()}
/>
