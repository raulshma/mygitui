<script lang="ts">
  /**
   * Folder picker (phone): choose a machine, then walk its folders and
   * open the one that holds the repository. One screen for all three
   * lanes — this device, a paired Host, an SSH machine — each with its
   * own listing call; the picker hands back the URI form the tab store
   * opens (`host://…`, `ssh://…`, or a local path).
   *
   * The up arrow is "one level up", like a file manager: from a folder
   * to its parent, from the machine's home to the machine chooser, from
   * the chooser off the screen. System Back does exactly the same
   * (registered as a back handler), so the two never diverge.
   */
  import { onMount } from "svelte";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { Button } from "$lib/components/ui/button/index.js";
  import PhoneAppBar from "./PhoneAppBar.svelte";
  import { registerBackHandler } from "$lib/entry/backNav";
  import { machineHome, machineList } from "$lib/machines/client";
  import type { MachineRef } from "$lib/machines/types";
  import { hostListDir, type PairedHost } from "$lib/ipc/hosts";
  import { remoteDevices } from "$lib/stores/remoteDevices.svelte";
  import { hostUri, sshUri } from "$lib/stores/tabs.svelte";
  import { describeError } from "$lib/errors";

  let {
    hostId = null,
    hosts = [],
    onBack,
    onOpen,
  }: {
    /** Browse this Host directly (its detail screen asked); `null` asks which machine. */
    hostId?: string | null;
    hosts: PairedHost[];
    /** Leaves the screen from the chooser. */
    onBack: () => void;
    /** Opens the chosen folder (local path, `host://…` or `ssh://…`). */
    onOpen: (path: string) => void;
  } = $props();

  const icon = $derived({
    folder: appIcon("folder")!,
    file: appIcon("description")!,
    up: appIcon("arrow-upward")!,
    chevron: appIcon("chevron-right")!,
    refresh: appIcon("refresh")!,
  });

  interface Entry {
    name: string;
    path: string;
    isDir: boolean;
  }

  interface Target {
    id: string;
    label: string;
    detail: string;
    kind: "local" | "host" | "device";
    /** The folder listings start from. */
    home(): Promise<string>;
    list(path: string): Promise<{ path: string; entries: Entry[] }>;
    uri(path: string): string;
  }

  function basename(path: string): string {
    return path.split(/[\\/]/).filter(Boolean).pop() ?? path;
  }

  /** Lists one directory level of the local or an SSH lane (Machine files API). */
  async function listLane(ref: MachineRef, path: string): Promise<{ path: string; entries: Entry[] }> {
    const listing = await machineList(ref, path);
    return {
      path: path === "" ? listing.path : path,
      entries: listing.entries
        .filter((entry) => entry.kind === "dir")
        .map((entry) => ({ name: entry.name, path: entry.path, isDir: true })),
    };
  }

  const targets = $derived.by<Target[]>(() => {
    const out: Target[] = [
      {
        id: "local",
        label: "This device",
        detail: "Folders on this phone or tablet",
        kind: "local",
        home: () => machineHome({ kind: "local" }),
        list: (path) => listLane({ kind: "local" }, path),
        uri: (path) => path,
      },
    ];
    for (const host of hosts) {
      out.push({
        id: `host:${host.host_id}`,
        label: host.display_name || "Host",
        detail: "Paired Host",
        kind: "host",
        home: async () => (await hostListDir(host.host_id, "")).path,
        list: async (path) => {
          const listing = await hostListDir(host.host_id, path);
          return {
            path: path === "" ? listing.path : path,
            entries: listing.entries
              .filter((entry) => entry.isDir)
              .map((entry) => ({ name: basename(entry.path), path: entry.path, isDir: true })),
          };
        },
        uri: (path) => hostUri(host.host_id, path),
      });
    }
    for (const device of remoteDevices.devices) {
      out.push({
        id: `device:${device.profile.id}`,
        label: device.profile.name,
        detail: `${device.profile.username}@${device.profile.host} · SSH`,
        kind: "device",
        home: () => machineHome({ kind: "device", deviceId: device.profile.id }),
        list: (path) => listLane({ kind: "device", deviceId: device.profile.id }, path),
        uri: (path) => sshUri(device.profile.id, path),
      });
    }
    return out;
  });

  let target = $state<Target | null>(null);
  let path = $state("");
  let entries = $state<Entry[]>([]);
  let parents = $state<string[]>([]);
  let loading = $state(false);
  let error = $state("");

  async function load(next: string, rememberParent: boolean): Promise<void> {
    if (!target) return;
    loading = true;
    error = "";
    try {
      const listing = await target.list(next);
      if (rememberParent && path !== "" && path !== listing.path) parents = [...parents, path];
      path = listing.path;
      entries = listing.entries.sort((a, b) => a.name.localeCompare(b.name));
    } catch (err) {
      error = describeError(err);
    } finally {
      loading = false;
    }
  }

  async function choose(next: Target): Promise<void> {
    target = next;
    path = "";
    parents = [];
    entries = [];
    loading = true;
    error = "";
    try {
      const home = await next.home();
      await load(home, false);
    } catch (err) {
      error = describeError(err);
    } finally {
      loading = false;
    }
  }

  /** One level up: the parent folder, the chooser, then off the screen. */
  function goUp(): boolean {
    if (target === null) {
      onBack();
    } else if (parents.length > 0) {
      const parent = parents[parents.length - 1];
      parents = parents.slice(0, -1);
      void load(parent, false);
    } else {
      target = null;
      entries = [];
      error = "";
    }
    return true;
  }

  function title(): string {
    if (target === null) return "Open a folder";
    return path === "" || parents.length === 0 ? target.label : basename(path) || path;
  }

  // Entered from a Host's detail screen: start inside that Host. And
  // system Back walks up exactly like the up arrow.
  onMount(() => {
    if (hostId !== null) {
      const wanted = targets.find((candidate) => candidate.id === `host:${hostId}`);
      if (wanted) void choose(wanted);
    }
    return registerBackHandler(goUp);
  });
</script>

<div class="flex min-h-0 flex-1 flex-col" data-phone-screen="open-folder">
  <PhoneAppBar title={title()} backLabel={target === null ? "Back" : "Up"} onBack={goUp} />

  <div class="min-h-0 flex-1 overflow-y-auto px-3 pb-4">
    {#if target === null}
      <ul class="m-0 flex list-none flex-col gap-0.5 p-0" aria-label="Machines">
        {#each targets as candidate (candidate.id)}
          <li>
            <button
              class="flex w-full cursor-pointer items-center gap-3 rounded-2xl border-0 bg-transparent px-2 py-3 text-left text-foreground active:bg-muted"
              type="button"
              onclick={() => void choose(candidate)}
            >
              <span class="grid size-11 flex-none place-items-center rounded-2xl bg-primary/10 text-primary-ink" aria-hidden="true">
                <Icon icon={icon.folder} size={22} />
              </span>
              <span class="flex min-w-0 flex-1 flex-col gap-0.5">
                <span class="truncate text-[1rem] leading-5 font-medium">{candidate.label}</span>
                <span class="truncate text-sm text-muted-foreground">{candidate.detail}</span>
              </span>
              <span class="flex-none text-muted-foreground"><Icon icon={icon.chevron} size={20} /></span>
            </button>
          </li>
        {/each}
      </ul>
    {:else}
      <p class="m-0 px-2 pt-1 pb-2 font-mono text-xs text-muted-foreground break-all">{path}</p>
      {#if error !== ""}
        <p class="m-0 rounded-2xl bg-muted/60 px-4 py-3 text-sm leading-relaxed text-destructive" role="alert">
          {error}
        </p>
      {:else if loading}
        <p class="m-0 px-2 py-8 text-center text-sm text-muted-foreground" aria-busy="true">
          Reading the folder…
        </p>
      {:else if entries.length === 0}
        <p class="m-0 px-2 py-8 text-center text-sm text-muted-foreground">No subfolders here.</p>
      {:else}
        <ul class="m-0 flex list-none flex-col gap-0.5 p-0" aria-label="Folders">
          {#each entries as entry (entry.path)}
            <li>
              <button
                class="flex w-full cursor-pointer items-center gap-3 rounded-2xl border-0 bg-transparent px-2 py-3 text-left text-foreground active:bg-muted"
                type="button"
                onclick={() => void load(entry.path, true)}
              >
                <span class="grid size-11 flex-none place-items-center rounded-2xl bg-primary/10 text-primary-ink" aria-hidden="true">
                  <Icon icon={icon.folder} size={22} />
                </span>
                <span class="min-w-0 flex-1 truncate text-[1rem] leading-5">{entry.name}</span>
                <span class="flex-none text-muted-foreground"><Icon icon={icon.chevron} size={20} /></span>
              </button>
            </li>
          {/each}
        </ul>
      {/if}
    {/if}
  </div>

  {#if target !== null && path !== ""}
    {@const picked = target}
    <div class="flex-none border-t border-border px-4 pt-3" style="padding-bottom: env(safe-area-inset-bottom, 0px)">
      <Button type="button" class="h-12 w-full" onclick={() => onOpen(picked.uri(path))}>
        Open this folder
      </Button>
    </div>
  {/if}
</div>
