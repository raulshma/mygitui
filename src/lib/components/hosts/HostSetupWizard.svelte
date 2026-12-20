<script lang="ts">
  /**
   * HostSetupWizard — turn a machine you reach over SSH into a Host and
   * pair this device with it, in one pass: check what is there, show what
   * will happen, then install / update the app on it, switch on Remote
   * Access, start its daemon and pair. Rust does the steps
   * (`host_setup_remote`) and reports each one; the pairing challenge
   * never reaches this side, and the Host reached over the network must
   * show the fingerprint SSH reported. A Host that ends up installed but
   * not reachable over the network is still a success — reported with
   * what to do about it.
   */
  import { onDestroy } from "svelte";
  import * as Dialog from "$lib/components/ui/dialog/index.js";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Checkbox } from "$lib/components/ui/checkbox/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import { Spinner } from "$lib/components/ui/spinner/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { describeError } from "$lib/errors";
  import { isTauriAndroid } from "$lib/android/background";
  import {
    hostAssistedProbe,
    hostSetupRemote,
    type HostProbe,
    type HostSetupResult,
  } from "$lib/ipc/hosts";
  import { onHostSetupProgress } from "$lib/ipc/client";
  import type { DeviceProfile } from "$lib/ipc/types";
  import { emitUiEvent } from "$lib/palette/events";
  import { remoteDevices } from "$lib/stores/remoteDevices.svelte";
  import { toast } from "$lib/toast";
  import {
    CURSOR_DONE,
    HOST_SETUP_ROWS,
    ROW_OF_STEP,
    ROW_REMOTE_ACCESS,
    setupRowState,
    type SetupRowState,
  } from "$lib/components/hosts/setupSteps";

  type Phase = "pick" | "checking" | "review" | "running" | "done" | "failed";

  let {
    open = $bindable(false),
    deviceId = null,
  }: {
    open?: boolean;
    /** The SSH Device to set up; null asks first. */
    deviceId?: string | null;
  } = $props();

  const iconDevices = $derived(appIcon("devices")!);
  const iconCheck = $derived(appIcon("check")!);
  const iconAlert = $derived(appIcon("triangle-alert")!);
  const iconAdd = $derived(appIcon("add")!);

  let phase = $state<Phase>("pick");
  /** The Device the wizard was opened for, when it was opened for one. */
  let openedFor = $state<string | null>(null);
  let target = $state<string | null>(null);
  let probe = $state<HostProbe | null>(null);
  let result = $state<HostSetupResult | null>(null);
  let error = $state("");
  /** Index of the row Rust is on; 6 once the whole setup answered. */
  let cursor = $state(-1);
  let port = $state("9410");
  let announce = $state(true);
  let unlisten: (() => void) | null = null;
  /** Set on destroy: a listener that finishes registering after it is dropped at once. */
  let destroyed = false;

  const devices = $derived(remoteDevices.devices);
  const device = $derived(devices.find((d) => d.profile.id === target) ?? null);

  $effect(() => {
    if (open) void begin();
  });

  // The app may drop the dialog while a setup is reporting.
  onDestroy(() => {
    destroyed = true;
    release();
  });

  async function begin(): Promise<void> {
    openedFor = deviceId;
    target = deviceId;
    phase = openedFor === null ? "pick" : "checking";
    probe = null;
    result = null;
    error = "";
    cursor = -1;
    if (openedFor !== null) await check(openedFor);
  }

  function pick(profile: DeviceProfile): void {
    target = profile.id;
    void check(profile.id);
  }

  /** Reads the machine again after a failure. */
  function retry(): void {
    if (target !== null) void check(target);
  }

  async function check(id: string): Promise<void> {
    phase = "checking";
    error = "";
    try {
      probe = await hostAssistedProbe(id);
      const access = probe.status?.remoteAccess;
      port = String(access && access.enabled ? access.port : probe.status?.effectivePort || 9410);
      announce = access?.announceMdns ?? true;
      phase = "review";
    } catch (err) {
      error = describeError(err);
      phase = "failed";
    }
  }

  function release(): void {
    unlisten?.();
    unlisten = null;
  }

  async function run(): Promise<void> {
    if (!probe || target === null) return;
    const id = target;
    phase = "running";
    error = "";
    cursor = 0;
    release();
    const stop = await onHostSetupProgress((event) => {
      if (event.device_id === id) cursor = ROW_OF_STEP[event.step];
    });
    // The dialog may have been dropped while the listener registered.
    if (destroyed) stop();
    else unlisten = stop;
    try {
      result = await hostSetupRemote({
        deviceId: id,
        expectedSha256: probe.local_sha256,
        port: Number(port) || undefined,
        announceMdns: announce,
      });
      cursor = CURSOR_DONE;
      phase = "done";
      if (result.paired) {
        toast(
          result.grant === "full"
            ? `Paired with ${result.display_name} — Full access.`
            : `Paired with ${result.display_name} as Viewer.`,
          { kind: "success" },
        );
      }
    } catch (err) {
      release();
      error = describeError(err);
      phase = "failed";
    }
  }

  function close(): void {
    if (phase === "running") return;
    release();
    open = false;
  }

  /** Back to the machine list, when the wizard was not opened for one. */
  function back(): void {
    if (openedFor === null) phase = "pick";
    else close();
  }

  /** Where each step stands. After a failure the step it stopped on
   * shows that, so the error below reads as "here". */
  function rowState(index: number): SetupRowState {
    return setupRowState(index, {
      phase: phase === "done" ? "done" : phase === "failed" ? "failed" : "running",
      cursor,
      binaryCurrent: probe?.up_to_date ?? false,
      daemonTouched: result ? result.restarted || probe?.status?.running !== true : true,
    });
  }

  const busy = $derived(phase === "checking" || phase === "running");
  /** The step list once the setup is under way (a failed check has no steps to show). */
  const showSteps = $derived(phase === "running" || (phase === "failed" && probe !== null));
  const binaryPlan = $derived.by(() => {
    if (!probe) return "";
    if (!probe.already_installed) return `Install mygitui at ${probe.install_path}`;
    if (probe.unmanaged_copy) {
      return `Not possible yet: mygitui at ${probe.installed_path} is another build. Update or remove it there first.`;
    }
    if (probe.needs_upgrade) return `Update mygitui at ${probe.installed_path}`;
    return "mygitui is already up to date";
  });
  const portNumber = $derived(Number(port) || 0);
  const validPort = $derived(portNumber >= 1 && portNumber <= 65535);
</script>

{#if open}
  <Dialog.Root
    {open}
    onOpenChange={(next) => {
      if (!next) close();
    }}
  >
    <Dialog.Overlay class="scrim bg-black/40" role="presentation" />
    <Dialog.Content
      class="dialog w-full gap-4 sm:max-w-[30rem]"
      interactOutsideBehavior={busy ? "ignore" : "close"}
      showCloseButton={false}
      escapeKeydownBehavior={busy ? "ignore" : "close"}
    >
      <Dialog.Header>
        <Dialog.Title class="title flex items-center gap-2 font-medium">
          <Icon icon={iconDevices} size={18} />
          Set up a Host
        </Dialog.Title>
        <Dialog.Description class="prompt wrap-anywhere">
          {#if phase === "pick"}
            Pick the machine. mygitui is installed on it over SSH, Remote Access is switched on, and this device is paired with it — other devices then find it under Nearby.
          {:else if device}
            {device.profile.name}
            <span class="font-mono text-muted-foreground">{device.profile.username}@{device.profile.host}</span>
          {/if}
        </Dialog.Description>
      </Dialog.Header>

      {#if phase === "pick" && isTauriAndroid()}
        <p class="m-0 text-sm text-muted-foreground">
          A Host is set up from a desktop mygitui — this phone has no desktop app to install on another machine. Once
          the Host is running with Remote Access on, it shows up under Nearby here, ready to pair.
        </p>
        <div class="flex justify-end">
          <Button type="button" onclick={close}>Got it</Button>
        </div>
      {:else if phase === "pick"}
        {#if devices.length === 0}
          <p class="m-0 text-sm text-muted-foreground">
            No SSH machines are saved yet. Add one first — the same machine you already open repositories from over SSH works.
          </p>
          <div class="flex justify-end gap-2">
            <Button variant="outline" type="button" onclick={close}>Close</Button>
            <Button
              type="button"
              onclick={() => {
                open = false;
                emitUiEvent("open-add-device");
              }}
            >
              <Icon icon={iconAdd} size={16} />
              Add machine
            </Button>
          </div>
        {:else}
          <ul class="m-0 flex list-none flex-col gap-1.5 p-0" aria-label="SSH machines">
            {#each devices as entry (entry.profile.id)}
              <li>
                <button
                  type="button"
                  class="flex w-full items-center gap-3 rounded-lg border border-border bg-background px-3 py-2 text-left hover:bg-accent"
                  onclick={() => pick(entry.profile)}
                >
                  <Icon icon={iconDevices} size={18} />
                  <span class="min-w-0 flex-1">
                    <span class="block truncate text-ui-base font-medium">{entry.profile.name}</span>
                    <span class="block truncate font-mono text-ui-micro text-muted-foreground"
                      >{entry.profile.username}@{entry.profile.host}</span
                    >
                  </span>
                </button>
              </li>
            {/each}
          </ul>
          <div class="flex justify-end">
            <Button variant="outline" type="button" onclick={close}>Cancel</Button>
          </div>
        {/if}
      {:else if phase === "checking"}
        <p class="m-0 flex items-center gap-2 text-sm text-muted-foreground" role="status">
          <Spinner /> Checking what is on {device?.profile.name ?? "the machine"}…
        </p>
      {:else if phase === "review" && probe}
        {#if probe.unmanaged_copy}
          <div class="flex items-start gap-2 rounded-lg border border-destructive/40 bg-destructive/10 px-3 py-2">
            <Icon icon={iconAlert} size={16} />
            <p class="m-0 min-w-0 flex-1 text-ui-meta text-destructive">{binaryPlan}</p>
          </div>
          <div class="flex justify-end">
            <Button variant="outline" type="button" onclick={close}>Close</Button>
          </div>
        {:else}
          <dl class="m-0 grid grid-cols-[auto_1fr] gap-x-4 gap-y-2 text-sm">
            <dt class="text-muted-foreground">Machine</dt>
            <dd class="m-0">{probe.os} · {probe.arch}</dd>
            <dt class="text-muted-foreground">Install</dt>
            <dd class="m-0 [overflow-wrap:anywhere]">{binaryPlan}</dd>
            <dt class="text-muted-foreground">Remote Access</dt>
            <dd class="m-0 flex flex-wrap items-center gap-x-3 gap-y-2">
              <span class="flex items-center gap-2">
                port
                <Input
                  class="w-20 text-center"
                  inputmode="numeric"
                  aria-label="Remote Access port"
                  bind:value={port}
                />
              </span>
              <label class="flex cursor-pointer items-center gap-2">
                <Checkbox bind:checked={announce} />
                Findable on this network
              </label>
            </dd>
            <dt class="text-muted-foreground">Then</dt>
            <dd class="m-0">
              The Host daemon starts now and at login, and this device is paired with it at Full access.
              {#if probe.status?.running && (probe.needs_upgrade || !probe.status.remoteAccess.enabled)}
                A daemon is already running there; it restarts, so work open on it from other devices ends.
              {/if}
            </dd>
            <dt class="text-muted-foreground">Checksum</dt>
            <dd class="m-0 font-mono text-ui-micro text-muted-foreground" title={probe.local_sha256}
              >{probe.local_sha256.slice(0, 16)}…{probe.local_sha256.slice(-8)}</dd
            >
          </dl>
          {#if error}
            <p class="m-0 text-ui-meta text-destructive" role="alert">{error}</p>
          {/if}
          <div class="flex items-center justify-between gap-2">
            <Button variant="outline" type="button" onclick={back}>
              {openedFor === null ? "Back" : "Cancel"}
            </Button>
            <Button type="button" disabled={!validPort} onclick={() => void run()}>Set up Host</Button>
          </div>
        {/if}
      {:else if showSteps}
        <ol class="m-0 flex list-none flex-col gap-1.5 p-0" aria-label="Setup steps">
          {#each HOST_SETUP_ROWS as row, index (row.label)}
            {@const state = rowState(index)}
            <li
              class="flex items-center gap-2.5 text-sm {state === 'pending' ? 'text-muted-foreground' : ''}"
              aria-current={state === "active" ? "step" : undefined}
            >
              <span class="flex w-4 flex-none justify-center">
                {#if state === "done"}
                  <Icon icon={iconCheck} size={16} />
                {:else if state === "active"}
                  <Spinner />
                {:else if state === "failed"}
                  <span class="text-destructive"><Icon icon={iconAlert} size={16} /></span>
                {:else if state === "skipped"}
                  <span class="text-ui-micro text-muted-foreground" title="Not needed">—</span>
                {:else}
                  <span class="size-1.5 rounded-full bg-muted-foreground/50"></span>
                {/if}
              </span>
              <span
                class={state === "skipped" ? "text-muted-foreground line-through decoration-muted-foreground/50" : ""}
              >
                {row.label}
              </span>
              {#if (state === "active" || state === "done") && index === ROW_REMOTE_ACCESS}
                <span class="font-mono text-ui-micro text-muted-foreground">:{portNumber}</span>
              {/if}
            </li>
          {/each}
        </ol>
        {#if phase === "failed"}
          <div class="flex items-start gap-2 rounded-lg border border-destructive/40 bg-destructive/10 px-3 py-2" role="alert">
            <Icon icon={iconAlert} size={16} />
            <p class="m-0 min-w-0 flex-1 [overflow-wrap:anywhere] text-ui-meta text-destructive">{error}</p>
          </div>
          <p class="m-0 text-ui-micro text-muted-foreground">
            Nothing was paired. Whatever was installed stays on the machine; running this again continues from there.
          </p>
          <div class="flex justify-end gap-2">
            <Button variant="outline" type="button" onclick={close}>Close</Button>
            {#if target !== null && !probe?.unmanaged_copy}
              <Button type="button" onclick={retry}>Check again</Button>
            {/if}
          </div>
        {:else}
          <div class="flex justify-end">
            <Button variant="outline" type="button" disabled>Close</Button>
          </div>
        {/if}
      {:else if phase === "failed"}
        <div class="flex items-start gap-2 rounded-lg border border-destructive/40 bg-destructive/10 px-3 py-2" role="alert">
          <Icon icon={iconAlert} size={16} />
          <p class="m-0 min-w-0 flex-1 [overflow-wrap:anywhere] text-ui-meta text-destructive">{error}</p>
        </div>
        <div class="flex justify-end gap-2">
          <Button variant="outline" type="button" onclick={back}>
            {openedFor === null ? "Back" : "Cancel"}
          </Button>
          {#if target !== null}
            <Button type="button" onclick={retry}>Try again</Button>
          {/if}
        </div>
      {:else if phase === "done" && result}
        <div class="flex items-start gap-2.5">
          <span class="mt-0.5 flex w-4 flex-none justify-center text-primary">
            <Icon icon={iconCheck} size={16} />
          </span>
          <div class="min-w-0 flex-1">
            <p class="m-0 text-sm font-medium">{result.display_name} is set up as a Host.</p>
            <p class="m-0 font-mono text-ui-micro text-muted-foreground" title={result.fingerprint}
              >{result.fingerprint}</p
            >
            <p class="m-0 mt-1 text-ui-meta text-muted-foreground">
              mygitui {result.version}
              {result.action === "installed" ? " installed" : result.action === "upgraded" ? " updated" : " was already current"} ·
              Remote Access on port {result.port}{result.announce_mdns ? " · findable on this network" : ""}
            </p>
          </div>
        </div>
        {#if result.paired}
          <p class="m-0 text-sm">
            Paired with this device
            {result.grant === "full" ? "at Full access" : "as Viewer — raise its access on the Host under Remote Access"}.
            Its repositories are in the Hosts list.
          </p>
        {:else}
          <div class="flex items-start gap-2 rounded-lg border border-border bg-muted/40 px-3 py-2" role="status">
            <Icon icon={iconAlert} size={16} />
            <div class="min-w-0 flex-1 text-ui-meta">
              <p class="m-0 font-medium">Installed — but this device is not paired with it yet.</p>
              <ul class="mb-0 ml-4 mt-1 list-disc [overflow-wrap:anywhere]">
                {#each result.warnings as warning}
                  <li>{warning}</li>
                {/each}
              </ul>
              <p class="mb-0 mt-1">
                That is usually the machine's firewall letting SSH through but not TCP {result.port}, or it sitting on
                another network. Allow the port there, then pair from the Nearby list or with its QR code — no need to
                run this again.
              </p>
            </div>
          </div>
        {/if}
        {#if result.autostart.startsWith("autostart registration failed")}
          <p class="m-0 text-ui-micro text-muted-foreground">{result.autostart}</p>
        {/if}
        <div class="flex justify-end">
          <Button type="button" onclick={close}>Done</Button>
        </div>
      {/if}
    </Dialog.Content>
  </Dialog.Root>
{/if}
