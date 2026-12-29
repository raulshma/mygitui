<script lang="ts">
  /**
   * HostPathPicker — in-app destination browser for a paired Host
   * (spec 04 §1.1): lists directories on the target machine over the
   * sessionless `host.listDir` op (or a caller-supplied listing for
   * legacy Device targets) so daemon-context destinations are
   * picked where they will be created, not typed blind; a "New
   * folder" row creates a folder on the Host (`host.createDir`) and
   * navigates into it. Inline panel (not a modal) so it can live
   * inside the clone dialog's form.
   *
   * Starts at the parent of `startPath` (inside it for
   * `existing-folder` mode); unreadable/missing levels walk up toward
   * the root instead of dead-ending. "Use this folder" resolves per
   * {@link HostDestinationSuffixMode}: picked directory + editable
   * relative suffix (initialized from `leafName`; multi-segment
   * suffixes create their intermediate folders at clone/worktree
   * time; a directory already ending in the suffix's single segment
   * is used as-is), or — in `existing-folder` mode — the picked
   * directory itself, which must already exist.
   */
  import { onMount } from "svelte";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { describeError } from "$lib/errors";
  import {
    hostCreateDir,
    hostListDir,
    type HostListDirEntry,
  } from "$lib/ipc/hosts";
  import {
    basenameOfHostPath,
    destinationFromPickedDir,
    joinHostPath,
    parentHostPath,
    relativeSuffixSegments,
  } from "$lib/stores/hostClone";
  import type { HostDestinationSuffixMode } from "$lib/stores/exportDestination.svelte";

  let {
    hostId = "",
    targetLabel,
    startPath,
    leafName,
    suffixMode = "folder-path",
    detectCheckout = false,
    listDir,
    createDir,
    onPick,
    onCancel,
  }: {
    /**
     * Paired Host whose filesystem is browsed (sessionless
     * `host.listDir`/`host.createDir`). Unused when `listDir` /
     * `createDir` overrides are supplied (legacy Device targets).
     */
    hostId?: string;
    targetLabel: string;
    /**
     * Full destination to start from (its parent is listed first,
     * except in `existing-folder` mode where it is opened directly).
     */
    startPath: string;
    /** Initial relative suffix (clone folder leaf) under the picked directory. */
    leafName: string;
    /**
     * Suffix behavior (see {@link HostDestinationSuffixMode}):
     * `"file-name"` restricts the suffix to ONE segment (export
     * files — the daemon writes a file, creating no folders);
     * `"existing-folder"` hides the suffix row and resolves the
     * picked directory itself.
     */
    suffixMode?: HostDestinationSuffixMode;
    /** Add to machine uses the exact checkout root, even for a renamed clone. */
    detectCheckout?: boolean;
    /**
     * Listing override (defaults to `hostListDir(hostId, …)`): the
     * clone dialog supplies a Device listing adapter for Device
     * targets, whose machines have no daemon ops.
     */
    listDir?: (
      path: string,
    ) => Promise<{ path: string; entries: HostListDirEntry[]; isCheckout?: boolean }>;
    /**
     * Folder-creation override (defaults to `hostCreateDir(hostId, …)`
     * when `hostId` is set). When neither is available the "New
     * folder" row is hidden.
     */
    createDir?: (path: string) => Promise<{ path: string }>;
    onPick: (destination: string) => void;
    onCancel: () => void;
  } = $props();

  // svelte-ignore state_referenced_locally -- listing/create functions are fixed per mount (callers key/remount), so capturing the initial props is intended.
  const listEntries =
    listDir ?? ((path: string) => hostListDir(hostId, path));
  // svelte-ignore state_referenced_locally -- see listEntries.
  const createDirFn =
    createDir ??
    (hostId ? (path: string) => hostCreateDir(hostId, path) : undefined);

  const iconFolder = $derived(appIcon("folder-code")!);

  let currentPath = $state("");
  let pathInput = $state("");
  // svelte-ignore state_referenced_locally -- remounted per open by the caller (#key), so the leaf name is the initial suffix.
  let suffix = $state(leafName);
  let entries = $state<HostListDirEntry[]>([]);
  let loading = $state(true);
  let error = $state("");
  let newFolderName = $state("");
  let creating = $state(false);
  /** Bumps per navigation so a slow earlier listing can't clobber a later one. */
  let navGen = 0;

  const parent = $derived(currentPath ? parentHostPath(currentPath) : null);
  const suffixSegments = $derived(relativeSuffixSegments(suffix));
  let checkout = $state(false);
  const exactFolder = $derived(checkout || suffixMode === "existing-folder");
  const suffixValid = $derived(
    exactFolder ||
      (suffixSegments !== null &&
        (suffixMode === "folder-path" || suffixSegments.length === 1)),
  );
  const preview = $derived(
    !currentPath
      ? ""
      : exactFolder
        ? currentPath
        : suffixValid
          ? destinationFromPickedDir(currentPath, suffix)
          : "",
  );

  async function load(path: string): Promise<void> {
    const gen = ++navGen;
    loading = true;
    error = "";
    try {
      const listing = await listEntries(path);
      if (gen !== navGen) return;
      currentPath = listing.path;
      pathInput = listing.path;
      entries = listing.entries;
      checkout = detectCheckout && (listing.isCheckout ??
        entries.some((entry) => basenameOfHostPath(entry.path) === ".git"));
      loading = false;
    } catch (err) {
      if (gen !== navGen) return;
      const up = parentHostPath(path);
      if (up !== null && up !== path) {
        await load(up);
        return;
      }
      error = describeError(err);
      currentPath = "";
      checkout = false;
      entries = [];
      loading = false;
    }
  }

  function goToInput(): void {
    const target = pathInput.trim();
    if (target) void load(target);
  }

  /** A new folder name is one plain segment under the picked folder. */
  const newFolderSegments = $derived(relativeSuffixSegments(newFolderName));
  const newFolderValid = $derived(
    newFolderSegments !== null && newFolderSegments.length === 1,
  );

  /**
   * Creates the named folder inside the picked directory on the Host
   * (`host.createDir`) and navigates into it, so destinations can
   * point inside not-yet-existing folders.
   */
  async function createFolder(): Promise<void> {
    if (!currentPath || !newFolderValid || creating || !createDirFn) return;
    creating = true;
    error = "";
    try {
      const created = await createDirFn(
        joinHostPath(currentPath, newFolderSegments![0]),
      );
      newFolderName = "";
      await load(created.path);
    } catch (err) {
      error = describeError(err);
    } finally {
      creating = false;
    }
  }

  onMount(() => {
    const start = startPath.trim();
    // Existing-folder destinations already exist: open inside the
    // suggested folder (the walk-up fallback covers it missing).
    void load(
      suffixMode === "existing-folder"
        ? start || "/"
        : (parentHostPath(start) ?? (start || "/")),
    );
  });
</script>

<div
  class="host-path-picker flex flex-col gap-2 rounded-md border border-border bg-muted/30 p-2"
  aria-label={`Choose destination on ${targetLabel}`}
>
  <div class="flex items-center gap-2">
    <Button
      type="button"
      variant="outline"
      size="sm"
      class="shrink-0"
      aria-label="Up one folder"
      disabled={loading || parent === null}
      onclick={() => parent && void load(parent)}
    >
      Up
    </Button>
    <Input
      class="min-w-0 flex-1 font-mono"
      type="text"
      autocomplete="off"
      spellcheck="false"
      bind:value={pathInput}
      aria-label={`Folder path on ${targetLabel}`}
      onkeydown={(event) => {
        if (event.key === "Enter") {
          event.preventDefault();
          goToInput();
        }
      }}
    />
    <Button
      type="button"
      variant="outline"
      size="sm"
      class="shrink-0"
      disabled={loading}
      onclick={goToInput}
    >
      Go
    </Button>
  </div>

  {#if error}
    <p class="text-xs text-destructive" role="alert">{error}</p>
  {/if}

  <div class="max-h-56 overflow-y-auto" role="listbox" aria-label="Folders">
    {#if loading}
      <p class="text-xs text-muted-foreground" role="status">
        Listing {targetLabel}…
      </p>
    {:else if entries.length === 0}
      <p class="text-xs text-muted-foreground">This folder is empty.</p>
    {:else}
      {#each entries as entry (entry.path)}
        {#if entry.isDir}
          <button
            type="button"
            class="flex w-full min-w-0 items-center gap-2 rounded-sm px-1.5 py-1 text-left text-sm hover:bg-accent"
            onclick={() => void load(entry.path)}
          >
            <Icon icon={iconFolder} size={14} />
            <span class="truncate">{basenameOfHostPath(entry.path)}</span>
          </button>
        {:else}
          <div
            class="flex min-w-0 items-center gap-2 px-1.5 py-1 text-sm text-muted-foreground/60"
            aria-hidden="true"
          >
            <span class="w-3.5 shrink-0"></span>
            <span class="truncate">{basenameOfHostPath(entry.path)}</span>
          </div>
        {/if}
      {/each}
    {/if}
  </div>

  {#if createDirFn}
    <div class="flex items-center gap-2">
      <span class="shrink-0 text-xs text-muted-foreground">New folder</span>
    <Input
      class="min-w-0 flex-1 font-mono"
      type="text"
      autocomplete="off"
      spellcheck="false"
      bind:value={newFolderName}
      aria-label="New folder name"
      placeholder="folder name"
      onkeydown={(event) => {
        if (event.key === "Enter") {
          event.preventDefault();
          void createFolder();
        }
      }}
    />
    <Button
      type="button"
      variant="outline"
      size="sm"
      class="shrink-0"
      disabled={loading || creating || !newFolderValid}
      onclick={() => void createFolder()}
    >
      Create folder
    </Button>
  </div>
    {#if newFolderName.trim() && !newFolderValid}
      <p class="text-xs text-destructive">
        Use a plain folder name without separators.
      </p>
    {/if}
  {/if}

  {#if checkout}
    <p class="text-xs text-muted-foreground">Git checkout found. Its remote will be checked before linking.</p>
  {:else if !exactFolder}
    <div class="flex items-center gap-2">
      <span class="shrink-0 text-xs text-muted-foreground">Folder path under picked folder</span>
      <Input
        class="min-w-0 flex-1 font-mono"
        type="text"
        autocomplete="off"
        spellcheck="false"
        bind:value={suffix}
        aria-label="Relative folder path"
      />
    </div>
  {/if}
  {#if !suffixValid}
    <p class="text-xs text-destructive">
      {#if suffixMode === "file-name"}
        Use a plain file name without folders.
      {:else}
        Use a relative path without <code>..</code> or <code>.git</code> segments.
      {/if}
    </p>
  {:else if preview}
    <p class="text-xs text-muted-foreground">
      Destination <span class="font-mono text-foreground">{preview}</span>
    </p>
  {/if}

  <div class="flex justify-end gap-2">
    <Button type="button" variant="outline" size="sm" onclick={onCancel}>
      Cancel
    </Button>
    <Button
      type="button"
      size="sm"
      disabled={loading || !currentPath || !suffixValid}
      onclick={() => preview && onPick(preview)}
    >
      Use this folder
    </Button>
  </div>
</div>
