<script lang="ts">
  /**
   * Home (phone): the repository library as one thumb-reachable list —
   * filter chips, pull-to-refresh, tap to open. The same `overviewData`
   * the desktop Overview reads (one library, one cache), without the
   * dashboard. Adding a repository and the per-row actions live in
   * bottom sheets; dialogs owned by `App.svelte` (clone, folder picker)
   * are requested through UI events.
   */
  import { onMount, untrack } from "svelte";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import BottomSheet from "./BottomSheet.svelte";
  import PhoneAppBar from "./PhoneAppBar.svelte";
  import { pullRefresh } from "./pullRefresh";
  import {
    showMenuAtElement,
    type MenuEntry,
  } from "$lib/components/menu/contextMenuStore.svelte";
  import { overviewData } from "$lib/overview/overviewData.svelte";
  import { overviewStore } from "$lib/overview/overviewStore.svelte";
  import {
    OVERVIEW_FILTERS,
    repoName,
    rowDirty,
    rowFailingChecks,
    rowHasPrs,
    splitPath,
    type OverviewRowData,
  } from "$lib/overview/overviewModel";
  import { phoneNav } from "$lib/layout/phoneNav.svelte";
  import { emitUiEvent } from "$lib/palette/events";
  import { toast } from "$lib/toast";

  let {
    onOpenRepo,
    onPickFolder,
  }: {
    /** Opens a repository (local path, `host://…` or `ssh://…`). */
    onOpenRepo: (path: string) => void;
    /** The system folder picker of this device. */
    onPickFolder: () => void;
  } = $props();

  const icon = $derived({
    add: appIcon("add")!,
    more: appIcon("more-vert")!,
    repo: appIcon("folder-code")!,
    clone: appIcon("cloud-download")!,
    folder: appIcon("folder-open")!,
    machines: appIcon("devices")!,
    up: appIcon("arrow-upward")!,
    down: appIcon("arrow-downward")!,
    pr: appIcon("pull-request")!,
    alert: appIcon("error")!,
    star: appIcon("star")!,
    refresh: appIcon("refresh")!,
  });

  let addOpen = $state(false);

  const rows = $derived(
    overviewData.visibleRows(overviewStore.filter, overviewStore.sort, overviewStore.sortDir),
  );
  const hasLibrary = $derived(overviewData.rows.length > 0);

  /** Name, one supporting line and the attention signals of a row. */
  function nameOf(row: OverviewRowData): string {
    return row.name || repoName(row.root);
  }

  function subtitleOf(row: OverviewRowData): string {
    if (row.hostBadges.length > 1) {
      const labels = row.hostBadges.map((badge) => badge.label).join(", ");
      return `${row.hostBadges.length} machines · ${labels}`;
    }
    const badge = row.hostBadges[0];
    const dir = splitPath(row.root).dir;
    return badge ? `${badge.label} · ${dir}` : dir;
  }

  interface Signal {
    icon?: ReturnType<typeof appIcon>;
    text: string;
    danger?: boolean;
  }

  function signalsOf(row: OverviewRowData): Signal[] {
    const out: Signal[] = [];
    if (row.missing) return [{ icon: icon.alert, text: "Missing", danger: true }];
    if (row.counts.conflicts > 0) {
      out.push({ icon: icon.alert, text: `${row.counts.conflicts} conflicts`, danger: true });
    }
    if (row.ahead > 0) out.push({ icon: icon.up, text: String(row.ahead) });
    if (row.behind > 0) out.push({ icon: icon.down, text: String(row.behind) });
    if (rowHasPrs(row) && row.prs !== null) {
      out.push({ icon: icon.pr, text: String(row.prs.length) });
    }
    if (rowFailingChecks(row)) out.push({ icon: icon.alert, text: "Checks failing", danger: true });
    if (out.length === 0 && row.branch) out.push({ text: row.branch });
    return out;
  }

  function open(row: OverviewRowData): void {
    onOpenRepo(row.root);
  }

  function rowMenu(anchor: Element, row: OverviewRowData): void {
    const name = nameOf(row);
    const entries: MenuEntry[] = [
      { id: "open", label: "Open", icon: icon.repo, run: () => open(row) },
      { separator: true },
      {
        id: "remove",
        label: "Remove from library",
        danger: true,
        run: () => {
          overviewData.removeFromLibrary(row.root);
          toast(`Removed ${name} from the library`);
        },
      },
    ];
    showMenuAtElement(anchor, entries, { align: "end" });
  }

  function overflowMenu(anchor: Element): void {
    const entries: MenuEntry[] = [
      {
        id: "machine-files",
        label: "Machine files",
        icon: icon.folder,
        run: () => emitUiEvent("open-machine-files"),
      },
      {
        id: "palette",
        label: "Command palette",
        icon: icon.more,
        run: () => emitUiEvent("toggle-command-palette"),
      },
      { separator: true },
      {
        id: "settings",
        label: "Settings",
        icon: icon.machines,
        run: () => phoneNav.setTab("settings"),
      },
    ];
    showMenuAtElement(anchor, entries, { align: "end" });
  }

  // Back on the library: keep it current (the app came back to the
  // foreground, or the user returned from a repository).
  onMount(() => {
    void overviewData.activate();
    const onVisible = (): void => {
      if (document.visibilityState === "visible") void overviewData.refresh();
    };
    document.addEventListener("visibilitychange", onVisible);
    return () => {
      document.removeEventListener("visibilitychange", onVisible);
      void overviewData.deactivate();
    };
  });

  // Coming back to this destination keeps the library current (the user
  // returned from a repository or switched tabs back). Only the
  // destination is tracked: a refresh writes library state of its own.
  $effect(() => {
    if (phoneNav.tab !== "home") return;
    untrack(() => void overviewData.refresh());
  });
</script>

<section class="flex min-h-0 flex-1 flex-col" aria-label="Repositories" data-phone-screen="home">
  <PhoneAppBar title="myGit UI">
    {#snippet actions()}
      <button
        class="grid size-12 place-items-center rounded-full bg-transparent text-foreground active:bg-muted"
        type="button"
        onclick={() => (addOpen = true)}
        aria-label="Add repository"
      >
        <Icon icon={icon.add} size={24} />
      </button>
      <button
        class="grid size-12 place-items-center rounded-full bg-transparent text-foreground active:bg-muted"
        type="button"
        onclick={(event) => overflowMenu(event.currentTarget)}
        aria-label="More options"
        aria-haspopup="menu"
      >
        <Icon icon={icon.more} size={24} />
      </button>
    {/snippet}
  </PhoneAppBar>

  {#if hasLibrary}
    <div
      class="flex flex-none gap-2 overflow-x-auto px-4 py-2 [scrollbar-width:none]"
      role="toolbar"
      aria-label="Filter repositories"
    >
      <button
        class="flex flex-none cursor-pointer items-center rounded-full border px-4 py-1.5 text-sm transition-colors {overviewStore.filter === null
          ? 'border-primary bg-primary text-primary-foreground'
          : 'border-border bg-transparent text-foreground active:bg-muted'}"
        type="button"
        onclick={() => overviewStore.setFilter(null)}
        aria-pressed={overviewStore.filter === null}
      >
        All
      </button>
      {#each OVERVIEW_FILTERS as filter (filter.id)}
        <button
          class="flex flex-none cursor-pointer items-center rounded-full border px-4 py-1.5 text-sm transition-colors {overviewStore.filter ===
          filter.id
            ? 'border-primary bg-primary text-primary-foreground'
            : 'border-border bg-transparent text-foreground active:bg-muted'}"
          type="button"
          onclick={() => overviewStore.setFilter(filter.id)}
          aria-pressed={overviewStore.filter === filter.id}
        >
          {filter.label}
        </button>
      {/each}
    </div>
  {/if}

  <div
    class="relative min-h-0 flex-1 overflow-y-auto overscroll-contain"
    use:pullRefresh={{ refresh: () => overviewData.refresh(), disabled: overviewData.scanning }}
    data-testid="phone-home-scroll"
  >
    {#if hasLibrary}
      <div data-pull-content class="relative px-3 pb-6">
        <span
          data-pull-indicator
          class="absolute left-1/2 mb-2 flex size-10 -translate-x-1/2 items-center justify-center rounded-full bg-card text-primary opacity-70 shadow-sm transition-opacity [:is([data-armed])]:opacity-100"
          style="bottom: 100%"
          aria-hidden="true"
        >
          <span
            class="block size-6 rounded-full border-[2.5px] border-primary/25 border-t-primary in-[[data-refreshing]]:animate-spin"
          ></span>
        </span>
        <ul class="m-0 flex list-none flex-col gap-0.5 p-0">
          {#each rows as row (row.root)}
            {@const name = nameOf(row)}
            {@const signals = signalsOf(row)}
            <li>
              <div class="flex items-center rounded-2xl active:bg-muted">
                <button
                  class="flex min-w-0 flex-1 cursor-pointer items-center gap-3 rounded-2xl border-0 bg-transparent py-2.5 pr-1 pl-2 text-left text-foreground"
                  type="button"
                  onclick={() => open(row)}
                  data-testid="phone-repo-row"
                >
                  <span
                    class="grid size-11 flex-none place-items-center rounded-2xl bg-primary/10 text-primary-ink"
                    aria-hidden="true"
                  >
                    <Icon icon={icon.repo} size={22} />
                  </span>
                  <span class="flex min-w-0 flex-1 flex-col gap-0.5">
                    <span class="flex min-w-0 items-center gap-1.5">
                      <span class="truncate text-[1rem] leading-5 font-medium">{name}</span>
                      {#if rowDirty(row)}
                        <span
                          class="size-2 flex-none rounded-full bg-primary"
                          title="Uncommitted changes"
                        ></span>
                      {/if}
                      {#if row.favorite}
                        <span class="flex-none text-primary"><Icon icon={icon.star} size={14} /></span>
                      {/if}
                    </span>
                    <span class="truncate text-xs text-muted-foreground" data-host-label>
                      {subtitleOf(row)}
                    </span>
                    {#if signals.length > 0}
                      <span class="flex flex-wrap items-center gap-x-3 gap-y-0.5 text-xs text-muted-foreground">
                        {#each signals as signal, index (index)}
                          <span
                            class="inline-flex items-center gap-1 {signal.danger ? 'text-destructive' : ''}"
                          >
                            {#if signal.icon}<Icon icon={signal.icon} size={14} />{/if}
                            {signal.text}
                          </span>
                        {/each}
                      </span>
                    {/if}
                  </span>
                </button>
                <button
                  class="grid size-11 flex-none cursor-pointer place-items-center rounded-full border-0 bg-transparent text-muted-foreground active:bg-accent"
                  type="button"
                  onclick={(event) => rowMenu(event.currentTarget, row)}
                  aria-label="More actions for {name}"
                  aria-haspopup="menu"
                >
                  <Icon icon={icon.more} size={20} />
                </button>
              </div>
            </li>
          {/each}
        </ul>
        {#if rows.length === 0}
          <p class="m-0 px-4 py-10 text-center text-sm text-muted-foreground">
            No repositories match this filter.
          </p>
        {/if}
      </div>
    {:else if overviewData.scanning}
      <p class="m-0 px-6 py-10 text-center text-sm text-muted-foreground" aria-busy="true">
        Looking for repositories…
      </p>
    {:else}
      <div class="flex flex-col items-center gap-3 px-8 py-12 text-center">
        <span
          class="grid size-16 place-items-center rounded-3xl bg-primary/10 text-primary-ink"
          aria-hidden="true"
        >
          <Icon icon={icon.repo} size={30} />
        </span>
        <h2 class="m-0 text-lg font-medium text-foreground">No repositories yet</h2>
        <p class="m-0 max-w-xs text-sm leading-relaxed text-muted-foreground">
          Open a folder on this device or on a paired machine, or clone one.
        </p>
        <button
          class="pill-btn pill-btn-md pill-btn-primary"
          type="button"
          onclick={() => (addOpen = true)}
        >
          <Icon icon={icon.add} size={16} />
          Add repository
        </button>
      </div>
    {/if}
  </div>
</section>

<BottomSheet bind:open={addOpen} title="Add repository">
  <div class="flex flex-col">
    <button
      class="sheet-row flex w-full cursor-pointer items-center gap-4 rounded-2xl border-0 bg-transparent px-3 py-3 text-left text-foreground active:bg-muted"
      type="button"
      onclick={() => {
        addOpen = false;
        emitUiEvent("open-clone-dialog");
      }}
    >
      <span class="grid size-11 flex-none place-items-center rounded-full bg-primary/10 text-primary-ink" aria-hidden="true">
        <Icon icon={icon.clone} size={22} />
      </span>
      <span class="flex min-w-0 flex-col gap-0.5">
        <span class="text-[1rem] font-medium">Clone a repository</span>
        <span class="text-sm text-muted-foreground">From a URL, onto any machine</span>
      </span>
    </button>
    <button
      class="sheet-row flex w-full cursor-pointer items-center gap-4 rounded-2xl border-0 bg-transparent px-3 py-3 text-left text-foreground active:bg-muted"
      type="button"
      onclick={() => {
        addOpen = false;
        onPickFolder();
      }}
    >
      <span class="grid size-11 flex-none place-items-center rounded-full bg-primary/10 text-primary-ink" aria-hidden="true">
        <Icon icon={icon.folder} size={22} />
      </span>
      <span class="flex min-w-0 flex-col gap-0.5">
        <span class="text-[1rem] font-medium">Open a folder</span>
        <span class="text-sm text-muted-foreground">Browse this device</span>
      </span>
    </button>
    <button
      class="sheet-row flex w-full cursor-pointer items-center gap-4 rounded-2xl border-0 bg-transparent px-3 py-3 text-left text-foreground active:bg-muted"
      type="button"
      onclick={() => {
        addOpen = false;
        phoneNav.push({ kind: "open-folder" });
      }}
    >
      <span class="grid size-11 flex-none place-items-center rounded-full bg-primary/10 text-primary-ink" aria-hidden="true">
        <Icon icon={icon.machines} size={22} />
      </span>
      <span class="flex min-w-0 flex-col gap-0.5">
        <span class="text-[1rem] font-medium">Open a folder on a machine</span>
        <span class="text-sm text-muted-foreground">A paired Host or an SSH machine</span>
      </span>
    </button>
  </div>
</BottomSheet>
