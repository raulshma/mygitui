<script lang="ts">
  /**
   * SSH machine detail (phone): connection, launch behaviour and the
   * machine's files. The dialogs with their own forms (edit, delete
   * confirmation) are owned by `App.svelte`; this screen asks for them
   * through UI events, like the phone's other detail screens.
   */
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import iconComputer from "@ktibow/iconset-material-symbols/computer";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import { Switch } from "$lib/components/ui/switch/index.js";
  import PhoneAppBar from "./PhoneAppBar.svelte";
  import {
    deviceInputFromProfile,
    parsePollSecs,
    remoteDevices,
    POLL_SECS_DEFAULT,
    POLL_SECS_MAX,
    POLL_SECS_MIN,
  } from "$lib/stores/remoteDevices.svelte";
  import { emitUiEvent } from "$lib/palette/events";
  import { describeError } from "$lib/errors";
  import { toast } from "$lib/toast";

  let {
    deviceId,
    onBack,
    onOpenFolder,
  }: {
    deviceId: string;
    /** Leaves the screen (the up arrow; system Back pops the same way). */
    onBack: () => void;
    onOpenFolder: () => void;
  } = $props();

  const icon = $derived({
    edit: appIcon("edit")!,
    folder: appIcon("folder-open")!,
    terminal: appIcon("terminal")!,
  });

  const device = $derived(remoteDevices.byId(deviceId));
  const profile = $derived(device?.profile ?? null);
  const status = $derived(device?.status ?? "disconnected");

  let pollDraft = $state("");
  let savingPoll = $state(false);

  // Keep the draft in step with the stored value — only when that value
  // changes, so a status update never clobbers what is being typed.
  let lastPollSecs = -1;
  $effect(() => {
    const secs = profile?.poll_secs;
    if (secs === lastPollSecs) return;
    lastPollSecs = secs ?? -1;
    pollDraft = typeof secs === "number" ? String(secs) : "";
  });

  /** The machine vanished (deleted elsewhere): nothing left to show. */
  $effect(() => {
    if (device === null && remoteDevices.devices.length > 0) onBack();
  });

  async function toggleConnection(): Promise<void> {
    if (!profile) return;
    if (status === "connected") await remoteDevices.disconnect(profile.id);
    else await remoteDevices.connect(profile.id);
  }

  async function saveAutoConnect(enabled: boolean): Promise<void> {
    if (!profile) return;
    try {
      await remoteDevices.update({ ...deviceInputFromProfile(profile), auto_connect: enabled });
    } catch (err) {
      toast(`Failed to update ${profile.name}: ${describeError(err)}`, { kind: "error" });
    }
  }

  async function savePollInterval(): Promise<void> {
    if (!profile || savingPoll) return;
    savingPoll = true;
    const seconds = parsePollSecs(pollDraft);
    try {
      await remoteDevices.update({
        ...deviceInputFromProfile(profile),
        poll_secs: seconds,
      });
      toast(
        seconds === null
          ? `Poll interval for ${profile.name} reset to the global default`
          : `Poll interval for ${profile.name} set to ${seconds}s`,
        { kind: "success" },
      );
    } catch (err) {
      toast(`Failed to update ${profile.name}: ${describeError(err)}`, { kind: "error" });
    } finally {
      savingPoll = false;
    }
  }

  async function forgetHostKey(): Promise<void> {
    if (!profile) return;
    const outcome = await remoteDevices.forgetHostKey(profile.id);
    if (outcome === "forgotten") {
      toast(`Host key for ${profile.name} forgotten — next connect re-prompts`);
    } else if (outcome === "none") {
      toast(`${profile.name} has no pinned host key`);
    }
  }
</script>

{#if profile}
  <div class="flex min-h-0 flex-1 flex-col" data-phone-screen="device-detail">
    <PhoneAppBar title={profile.name} {onBack}>
      {#snippet actions()}
        <button
          class="grid size-12 place-items-center rounded-full border-0 bg-transparent text-foreground active:bg-muted"
          type="button"
          onclick={() => emitUiEvent("open-edit-device", { deviceId: profile.id })}
          aria-label="Edit machine"
        >
          <Icon icon={icon.edit} size={22} />
        </button>
      {/snippet}
    </PhoneAppBar>

    <div class="min-h-0 flex-1 overflow-y-auto px-4 pb-8">
      <section class="flex flex-col gap-3 rounded-3xl bg-muted/50 p-4" aria-label="Machine">
        <div class="flex items-center gap-3">
          <span class="grid size-12 flex-none place-items-center rounded-2xl bg-primary/10 text-primary-ink" aria-hidden="true">
            <Icon icon={iconComputer} size={24} />
          </span>
          <div class="flex min-w-0 flex-1 flex-col gap-0.5">
            <span class="truncate text-lg leading-6 font-medium text-foreground">{profile.name}</span>
            <span class="truncate font-mono text-xs text-muted-foreground">
              {profile.username}@{profile.host}:{profile.port}
            </span>
          </div>
          <span
            class="inline-flex flex-none items-center gap-1.5 rounded-full bg-background px-2.5 py-1 text-xs text-muted-foreground"
            data-status={status}
          >
            <span
              class="size-2 rounded-full {status === 'connected'
                ? 'bg-primary'
                : status === 'connecting'
                  ? 'bg-primary/40 animate-pulse'
                  : 'bg-muted-foreground/50'}"
              aria-hidden="true"
            ></span>
            {status}
          </span>
        </div>
        <Button type="button" class="h-12" disabled={status === "connecting"} onclick={() => void toggleConnection()}>
          {status === "connected" ? "Disconnect" : status === "connecting" ? "Connecting…" : "Connect"}
        </Button>
      </section>

      <section class="mt-6 flex flex-col gap-2 rounded-3xl bg-muted/50 p-2" aria-label="Connection settings">
        <label class="flex cursor-pointer items-center gap-3 rounded-2xl px-2 py-2.5">
          <span class="flex min-w-0 flex-1 flex-col gap-0.5">
            <span class="text-[1rem] leading-5 text-foreground">Connect on launch</span>
            <span class="text-sm text-muted-foreground">Reconnect whenever the app starts</span>
          </span>
          <Switch checked={profile.auto_connect} onCheckedChange={(value) => void saveAutoConnect(value)} aria-label="Connect on launch" />
        </label>
        <form
          class="flex items-center gap-3 rounded-2xl px-2 py-2"
          onsubmit={(event) => {
            event.preventDefault();
            void savePollInterval();
          }}
        >
          <label class="flex min-w-0 flex-1 flex-col gap-1">
            <span class="text-[1rem] leading-5 text-foreground">Poll interval</span>
            <span class="text-sm text-muted-foreground">Seconds; blank uses the global default</span>
            <Input
              class="mt-1 h-11 w-28"
              type="number"
              min={POLL_SECS_MIN}
              max={POLL_SECS_MAX}
              inputmode="numeric"
              placeholder={`${POLL_SECS_DEFAULT} (default)`}
              bind:value={pollDraft}
              aria-label="Poll interval in seconds"
            />
          </label>
          <Button type="submit" variant="secondary" class="h-11" disabled={savingPoll}>
            {savingPoll ? "Saving…" : "Save"}
          </Button>
        </form>
      </section>

      <div class="mt-6 flex flex-col gap-2">
        <Button variant="outline" type="button" class="h-12 justify-start" onclick={onOpenFolder}>
          <Icon icon={icon.folder} size={18} />
          Browse files
        </Button>
        <Button variant="ghost" type="button" class="h-12 justify-start" onclick={() => void forgetHostKey()}>
          Forget host key
        </Button>
        <Button
          variant="ghost"
          type="button"
          class="h-12 justify-start text-destructive"
          onclick={() => emitUiEvent("remove-device", { deviceId: profile.id })}
        >
          Delete machine
        </Button>
        {#if remoteDevices.lastError[profile.id]}
          <p class="m-0 px-2 text-sm leading-relaxed text-destructive" role="alert">
            Last error: {remoteDevices.lastError[profile.id]}
          </p>
        {/if}
      </div>
    </div>
  </div>
{/if}
