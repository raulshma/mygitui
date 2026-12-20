<script lang="ts">
  /**
   * Host detail (phone): one paired Host — identity, reachability and
   * the repositories it has open (Checkouts), each one tap away from a
   * repository tab with its live Session. Forgetting the Host is a
   * confirmed sheet: it drops the pairing on this device and shreds the
   * offline cache; the Host-side record stays until revoked there.
   */
  import { onMount } from "svelte";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { Button } from "$lib/components/ui/button/index.js";
  import BottomSheet from "./BottomSheet.svelte";
  import PhoneAppBar from "./PhoneAppBar.svelte";
  import {
    hostSessions,
    hostsForget,
    type HostSessionsResult,
    type PairedHost,
  } from "$lib/ipc/hosts";
  import { createOfflineCacheFromPrefs } from "$lib/offline/cache";
  import { openHostTab } from "$lib/stores/tabs.svelte";
  import { describeError } from "$lib/errors";
  import { toast } from "$lib/toast";

  let {
    host,
    onBack,
    onOpenFolder,
  }: {
    host: PairedHost;
    /** Leaves the screen (the up arrow; system Back pops the same way). */
    onBack: () => void;
    /** Browses this Host's folders to open a repository that is not listed. */
    onOpenFolder: () => void;
  } = $props();

  const icon = $derived({
    repo: appIcon("folder-code")!,
    folder: appIcon("folder-open")!,
    terminal: appIcon("terminal")!,
    play: appIcon("play-arrow")!,
    people: appIcon("person")!,
    lock: appIcon("verified")!,
    link: appIcon("link")!,
  });

  let result = $state<HostSessionsResult | null>(null);
  let loading = $state(true);
  let error = $state("");
  let forgetOpen = $state(false);
  let busy = $state(false);

  /** Human endpoint: `address:port`, a socket path, or the transport. */
  function endpointLabel(endpoint: PairedHost["endpoints"][number]): string {
    if (endpoint.transport === "local") return "This machine";
    if (endpoint.transport === "ssh") {
      return `${endpoint.ssh_alias ?? endpoint.ssh_host ?? "ssh"} (over SSH)`;
    }
    if (endpoint.transport === "relay") return "Relay";
    return `${endpoint.address ?? ""}:${endpoint.port ?? ""}`;
  }

  function sessionFor(checkoutId: string): HostSessionsResult["sessions"][number] | undefined {
    return result?.sessions.find((session) => session.checkout_id === checkoutId);
  }

  /** `AB12-CD34-…` for a fingerprint stored in the bare-hex form. */
  function grouped(fingerprint: string): string {
    if (fingerprint.includes("-")) return fingerprint;
    return fingerprint.toUpperCase().replace(/(.{4})(?=.)/g, "$1-");
  }

  async function load(): Promise<void> {
    loading = result === null;
    error = "";
    try {
      result = await hostSessions(host.host_id);
    } catch (err) {
      error = describeError(err);
    } finally {
      loading = false;
    }
  }

  async function openCheckout(path: string): Promise<void> {
    busy = true;
    try {
      const tab = await openHostTab(host.host_id, path);
      if (tab.openError !== null) toast(tab.openError, { kind: "error" });
    } catch (err) {
      toast(describeError(err), { kind: "error" });
    } finally {
      busy = false;
    }
  }

  async function forget(): Promise<void> {
    if (busy) return;
    busy = true;
    try {
      const { removed } = await hostsForget(host.host_id);
      await createOfflineCacheFromPrefs().clearAll().catch(() => {});
      const name = host.display_name || "Host";
      toast(
        removed
          ? `Forgot ${name} on this device (offline cache cleared). The Host-side pairing survives until revoked there.`
          : `${name} was not paired on this device.`,
      );
      forgetOpen = false;
      onBack();
    } catch (err) {
      toast(describeError(err), { kind: "error" });
    } finally {
      busy = false;
    }
  }

  onMount(() => {
    void load();
  });
</script>

<div class="flex min-h-0 flex-1 flex-col" data-phone-screen="host-detail">
  <PhoneAppBar title={host.display_name || "Host"} {onBack}>
    {#snippet actions()}
      <button
        class="grid size-12 place-items-center rounded-full border-0 bg-transparent text-foreground active:bg-muted"
        type="button"
        disabled={loading || busy}
        onclick={() => void load()}
        aria-label="Refresh"
      >
        <span class={loading ? "animate-spin" : ""}><Icon icon={appIcon("refresh")!} size={22} /></span>
      </button>
    {/snippet}
  </PhoneAppBar>

  <div class="min-h-0 flex-1 overflow-y-auto px-4 pb-8">
    <section class="flex flex-col gap-3 rounded-3xl bg-muted/50 p-4" aria-label="Host identity">
      <div class="flex items-start gap-3">
        <span class="grid size-12 flex-none place-items-center rounded-2xl bg-primary/10 text-primary-ink" aria-hidden="true">
          <Icon icon={icon.link} size={24} />
        </span>
        <div class="flex min-w-0 flex-1 flex-col gap-0.5">
          <span class="truncate text-lg leading-6 font-medium text-foreground">
            {host.display_name || "Host"}
          </span>
          <span class="font-mono text-xs text-muted-foreground select-all">{grouped(host.fingerprint)}</span>
        </div>
      </div>
      <ul class="m-0 flex list-none flex-col gap-1 p-0 text-sm text-muted-foreground">
        {#each host.endpoints as endpoint, index (index)}
          <li class="flex items-center gap-2">
            <span class="size-2 flex-none rounded-full {error === '' ? 'bg-primary' : 'bg-muted-foreground/50'}" aria-hidden="true"></span>
            {endpointLabel(endpoint)}
          </li>
        {/each}
      </ul>
      {#if error !== ""}
        <p class="m-0 text-sm leading-relaxed text-destructive" role="alert">
          {host.display_name || "Host"} is not reachable: {error}
        </p>
      {/if}
    </section>

    <h2 class="m-0 mt-6 mb-2 px-1 text-sm font-semibold text-muted-foreground">Repositories</h2>
    {#if loading && result === null}
      <p class="m-0 px-1 py-6 text-center text-sm text-muted-foreground" aria-busy="true">
        Asking {host.display_name || "the Host"}…
      </p>
    {:else if result && result.checkouts.length === 0}
      <p class="m-0 px-1 py-4 text-sm leading-relaxed text-muted-foreground">
        No repositories open on this machine yet. Browse its folders to open one.
      </p>
    {:else if result}
      <ul class="m-0 flex list-none flex-col gap-0.5 p-0">
        {#each result.checkouts as checkout (checkout.checkout_id)}
          {@const session = sessionFor(checkout.checkout_id)}
          <li>
            <button
              class="flex w-full cursor-pointer items-center gap-3 rounded-2xl border-0 bg-transparent px-2 py-2.5 text-left text-foreground active:bg-muted"
              type="button"
              disabled={busy}
              onclick={() => void openCheckout(checkout.path)}
            >
              <span class="grid size-11 flex-none place-items-center rounded-2xl bg-primary/10 text-primary-ink" aria-hidden="true">
                <Icon icon={icon.repo} size={22} />
              </span>
              <span class="flex min-w-0 flex-1 flex-col gap-0.5">
                <span class="truncate text-[1rem] leading-5 font-medium">
                  {checkout.display_name || checkout.path.split(/[\\/]/).filter(Boolean).pop() || checkout.path}
                </span>
                <span class="truncate font-mono text-xs text-muted-foreground">{checkout.path}</span>
                {#if session}
                  <span class="flex flex-wrap items-center gap-x-3 gap-y-0.5 text-xs text-muted-foreground">
                    <span class="inline-flex items-center gap-1">
                      <span class="size-2 rounded-full {session.closed ? 'bg-muted-foreground/50' : 'bg-primary'}" aria-hidden="true"></span>
                      {session.closed ? "session closed" : "open"}
                    </span>
                    {#if session.terminals > 0}
                      <span class="inline-flex items-center gap-1"><Icon icon={icon.terminal} size={14} />{session.terminals}</span>
                    {/if}
                    {#if session.running_ops > 0}
                      <span class="inline-flex items-center gap-1"><Icon icon={icon.play} size={14} />{session.running_ops} running</span>
                    {/if}
                    {#if session.presence.length > 0}
                      <span class="inline-flex items-center gap-1"><Icon icon={icon.people} size={14} />{session.presence.length}</span>
                    {/if}
                  </span>
                {/if}
              </span>
            </button>
          </li>
        {/each}
      </ul>
    {/if}

    <div class="mt-6 flex flex-col gap-2">
      <Button variant="outline" type="button" onclick={onOpenFolder}>
        <Icon icon={icon.folder} size={16} />
        Open a folder on this Host…
      </Button>
      <Button variant="ghost" type="button" class="text-destructive" onclick={() => (forgetOpen = true)}>
        Forget this Host
      </Button>
    </div>
  </div>
</div>

<BottomSheet bind:open={forgetOpen} title="Forget this Host?">
  <p class="m-0 px-1 pb-4 text-sm leading-relaxed text-muted-foreground">
    {host.display_name || "This Host"} is removed from this device and its offline cache is
    cleared. The pairing on the Host stays until its owner revokes it under Remote Access.
  </p>
  <div class="flex flex-col gap-2">
    <Button variant="destructive" type="button" disabled={busy} onclick={() => void forget()}>
      {busy ? "Forgetting…" : "Forget Host"}
    </Button>
    <Button variant="ghost" type="button" onclick={() => (forgetOpen = false)}>Cancel</Button>
  </div>
</BottomSheet>
