<!--
  QuickOpen — fuzzy file finder (Ctrl+P / palette `files.quick-open`).

  Mounted per open (RepoView owns visibility): fetches the backend file
  index once per repo (module-level cache with a staleness window, so
  repeated opens are instant; evicted by the tab store when the repo's
  tab closes) and scores it per keystroke through the pure
  `quickOpenModel`. Combobox/listbox a11a pattern like the command
  palette: arrows move, Enter picks, Escape closes.
-->
<script module lang="ts">
  import type { PathIndex } from "./quickOpenModel";

  /**
   * Module-level per-repo index cache — genuinely module scope (an instance
   * script `const` would be rebuilt per dialog mount, defeating the
   * "repeated opens are instant" window below). The tab store's closeTab
   * evicts a repo's entry via {@link evictFileIndex} so a closed repo's
   * paths (up to the 50k-entry backend cap) never outlive its tab.
   */
  const MAX_CACHED_REPOS = 3;
  const cache = new Map<
    string,
    { index: PathIndex; fetchedAt: number }
  >();

  function setCachedIndex(repoId: string, index: PathIndex): void {
    cache.delete(repoId);
    cache.set(repoId, { index, fetchedAt: Date.now() });
    while (cache.size > MAX_CACHED_REPOS) {
      const oldest = cache.keys().next().value;
      if (oldest === undefined) break;
      cache.delete(oldest);
    }
  }

  /** Drops `repoId`'s cached file index (tab close — see closeTab). */
  export function evictFileIndex(repoId: string): void {
    cache.delete(repoId);
  }
</script>

<script lang="ts">
  import type { FileIndexEntry } from "$lib/ipc/types";
  import { fileIndex } from "$lib/ipc/client";
  import {
    buildIndex,
    pathTokens,
    searchPaths,
  } from "./quickOpenModel";
  import { fileIconForPath, fileIconColorForPath } from "$lib/components/icons/fileIcons";
  import { fileIconPreferences } from "$lib/components/icons/fileIconPreferences.svelte";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { trapTab } from "$lib/components/safety/trapTab";
  import { Spinner } from "$lib/components/ui/spinner/index.js";
  import { appIcon } from "$lib/components/icons/library.svelte";

  let {
    repoId,
    onClose,
    onPick,
  }: {
    repoId: string;
    onClose: () => void;
    /** Picks a repository-relative path (opens it in the workspace). */
    onPick: (path: string) => void;
  } = $props();

  const iconSearch = $derived(appIcon("search")!);

  const STALE_MS = 60_000;
  const VISIBLE = 12;
  /** Matches kept per keystroke (top-K heap inside the model). */
  const SEARCH_LIMIT = 200;

  let query = $state("");
  let loading = $state(true);
  let errorText = $state("");
  let selectedIndex = $state(0);
  let inputEl = $state<HTMLInputElement | undefined>();
  let panelEl = $state<HTMLElement | null>(null);
  /** Element focused before the finder opened (restored on close). */
  let restoreTo: HTMLElement | null = null;

  // `$state.raw` avoids deeply proxying the 50k-entry PathIndex arrays (it is
  // always replaced immutably on fetch / cache hit).
  let index = $state.raw<PathIndex | null>(null);

  const hits = $derived.by(() => (index ? searchPaths(index, query, SEARCH_LIMIT) : []));
  /** Keep the selection anchored to a real hit. */
  const safeSelected = $derived(
    hits.length === 0 ? -1 : Math.min(selectedIndex, hits.length - 1),
  );
  const visible = $derived(hits.slice(0, VISIBLE));
  /**
   * Precomputed icon + highlighted path tokens for the visible slice so
   * moving `selectedIndex` with arrow keys or hover doesn't re-tokenize or
   * re-resolve file icons for every row.
   */
  const visibleRows = $derived.by(() => {
    const theme = fileIconPreferences.theme;
    return visible.map((hit) => ({
      path: hit.path,
      icon: fileIconForPath(hit.path, theme),
      iconColor: fileIconColorForPath(hit.path, theme),
      tokens: pathTokens(hit.path, query),
    }));
  });

  $effect(() => {
    // Autofocus + Escape scoping; remember the invoker so focus returns
    // there when the finder unmounts (owner may close it without onClose).
    restoreTo =
      document.activeElement instanceof HTMLElement
        ? document.activeElement
        : null;
    inputEl?.focus();
    return () => {
      restoreTo?.focus();
      restoreTo = null;
    };
  });

  $effect(() => {
    void (async () => {
      const cached = cache.get(repoId);
      if (cached && Date.now() - cached.fetchedAt < STALE_MS) {
        index = cached.index;
        loading = false;
        return;
      }
      loading = true;
      errorText = "";
      try {
        const result: { entries: FileIndexEntry[] } = await fileIndex(repoId);
        const fresh = buildIndex(result.entries);
        setCachedIndex(repoId, fresh);
        // Only apply when still on the same repo dialog instance.
        index = fresh;
      } catch (err) {
        errorText = String(err);
      } finally {
        loading = false;
      }
    })();
  });

  $effect(() => {
    selectedIndex = 0;
  });

  function pick(path: string): void {
    onPick(path);
    onClose();
  }

  function onKeydown(event: KeyboardEvent): void {
    switch (event.key) {
      case "Escape":
        event.preventDefault();
        event.stopPropagation();
        onClose();
        break;
      case "ArrowDown":
        event.preventDefault();
        if (hits.length > 0) {
          selectedIndex = Math.min(safeSelected + 1, hits.length - 1);
        }
        break;
      case "ArrowUp":
        event.preventDefault();
        selectedIndex = Math.max(safeSelected - 1, 0);
        break;
      case "Home":
        event.preventDefault();
        selectedIndex = 0;
        break;
      case "End":
        event.preventDefault();
        if (hits.length > 0) selectedIndex = hits.length - 1;
        break;
      case "Enter": {
        event.preventDefault();
        const hit = hits[safeSelected];
        if (hit) pick(hit.path);
        break;
      }
      default:
        break;
    }
  }

  function onScrimClick(event: MouseEvent): void {
    if (event.target === event.currentTarget) onClose();
  }
</script>

<div
  class="scrim fixed inset-0 z-90 flex items-start justify-center bg-black/32 px-4 pt-[10vh] pb-4"
  role="presentation"
  onclick={onScrimClick}
>
  <div
    class="panel flex max-h-[55vh] w-[min(34rem,100%)] flex-col overflow-hidden rounded-md border border-border bg-popover shadow-modal"
    role="dialog"
    aria-modal="true"
    aria-label="Go to file"
    tabindex="-1"
    bind:this={panelEl}
    onkeydown={(e) => {
      // Tab stays inside the dialog (shared focus trap).
      trapTab(panelEl, e);
    }}
  >
    <div
      class="inputrow flex flex-none items-center gap-ui-45 border-b border-border px-3 py-2.5 text-muted-foreground"
      role="combobox"
      aria-expanded={hits.length > 0}
      aria-controls="quick-open-list"
      aria-haspopup="listbox"
    >
      <Icon icon={iconSearch} size={14} />
      <input
        bind:this={inputEl}
        bind:value={query}
        onkeydown={onKeydown}
        type="text"
        placeholder="Go to file…"
        aria-label="Go to file"
        autocomplete="off"
        spellcheck="false"
        class="min-w-0 flex-1 border-0 bg-transparent font-sans text-sm text-foreground outline-none"
      />
      {#if loading}
        <Spinner class="size-4" role="presentation" aria-hidden="true" />
      {/if}
    </div>

    {#if errorText !== ""}
      <p class="state state-error p-[0.9rem] text-center text-ui-base text-destructive" role="alert">{errorText}</p>
    {:else if !loading && hits.length === 0}
      <p class="state p-[0.9rem] text-center text-ui-base text-muted-foreground">No matching files</p>
    {:else if visible.length > 0}
      <ul
        class="list m-0 min-h-0 flex-1 list-none overflow-y-auto p-1"
        id="quick-open-list"
        role="listbox"
        aria-label="Matching files"
      >
        {#each visibleRows as row, i (row.path)}
          <!-- svelte-ignore a11y_click_events_have_key_events -- the
               input owns all keyboard navigation (combobox pattern) -->
          <li
            class="row flex cursor-pointer items-center gap-ui-45 rounded-sm px-2 py-0.5 text-ui-base text-foreground {i === safeSelected
              ? 'bg-primary/15'
              : ''}"
            class:sel={i === safeSelected}
            role="option"
            aria-selected={i === safeSelected}
            onclick={() => pick(row.path)}
            onpointerenter={() => (selectedIndex = i)}
          >
            <span
              class="ficon inline-flex flex-none"
              style={`color:${row.iconColor}`}
            >
              <Icon
                icon={row.icon}
                size={14}
              />
            </span>
            <span class="path min-w-0 flex-1 overflow-hidden text-ellipsis whitespace-nowrap font-mono text-xs">
              {#each row.tokens as token, ti (ti)}{#if token.separator}<span class="sep text-muted-foreground">{token.text}</span>{:else if token.marked}<mark class="bg-transparent font-semibold text-primary-ink">{token.text}</mark>{:else}{token.text}{/if}{/each}
            </span>
          </li>
        {/each}
      </ul>
      {#if hits.length > visible.length}
        <p class="more m-0 flex-none border-t border-border px-3 py-ui-3 text-center text-ui-micro text-muted-foreground">{hits.length} matches — keep typing to narrow</p>
      {/if}
    {/if}
  </div>
</div>
