<!--
  SearchPanel — repository-wide text search (the `search` panel).

  Backend `repo_search` is one-shot, bounded and cancellable:
  - Every query change is debounced (~250 ms) and supersedes any in-flight
    request (the old id is cancelled via `repo_search_cancel`; stale
    responses are ignored by a generation guard).
  - Enter / Refresh runs immediately and remembers the term in history.
  - Results are grouped by file (collapsible headers + matching lines) in a
    virtualized tree; previews highlight backend UTF-16 ranges.
  - Clicking a match (or Enter on it) emits `files-open-path` with the
    1-based line + 0-based UTF-16 column/length so the editor selects and
    scrolls to the match.
  - Keyboard: input keys (Enter, Down-into-results, Alt+C/W/R toggles);
    tree keys (arrows/Home/End/Page keys, Enter/Space activate,
    Left/Right collapse/expand, match Left jumps to its file header).
  - Context menus: open, copy text/path/path:line, reveal in Files,
    collapse/expand.
-->
<script module lang="ts">
  let panelInstanceSeq = 0;
  let searchRequestSeq = 0;

  function nextSearchId(): string {
    searchRequestSeq += 1;
    return `search-${searchRequestSeq}`;
  }
</script>

<script lang="ts">
  import { onDestroy } from "svelte";
  import { cancelSearch, searchFiles } from "$lib/ipc/client";
  import type { SearchQuery, SearchResponse } from "$lib/ipc/types";
  import { describeError } from "$lib/errors";
  import { copyText } from "$lib/clipboard";
  import {
    emitUiEvent,
    onUiEvent,
  } from "$lib/palette/events";
  import { showMenuAt, type MenuEntry } from "$lib/components/menu/contextMenuStore.svelte";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import PanelHeader from "$lib/components/layout/PanelHeader.svelte";
  import EmptyState from "$lib/components/layout/EmptyState.svelte";
  import OverflowMenu from "$lib/components/layout/OverflowMenu.svelte";
  import VirtualList from "$lib/components/layout/VirtualList.svelte";
  import { Button } from "$lib/components/ui/button/index.js";
  import * as DropdownMenu from "$lib/components/ui/dropdown-menu/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import { Spinner } from "$lib/components/ui/spinner/index.js";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import {
    buildSearchQuery,
    flattenSearchRows,
    firstMatchRowIndex,
    pathBasename,
    pathDirname,
    searchNotes,
    searchQueryKey,
    searchSummary,
    splitHighlight,
    type SearchRow,
  } from "./searchModel";
  import { searchPrefs } from "./searchPrefs.svelte";

  const SEARCH_DEBOUNCE_MS = 250;
  const SEARCH_ROW_HEIGHT = 24;
  const ROW_OVERSCAN = 10;

  const panelId = ++panelInstanceSeq;

  function rowDomId(index: number): string {
    return `search-row-${panelId}-${index}`;
  }

  let {
    repoId,
    focusNonce = 0,
  }: {
    repoId: string;
    /** Bumped by RepoView when the panel should take keyboard focus. */
    focusNonce?: number;
  } = $props();

  const iconChevronDown = $derived(appIcon("chevron-down")!);
  const iconChevronRight = $derived(appIcon("chevron-right")!);
  const iconClose = $derived(appIcon("close")!);
  const iconError = $derived(appIcon("error")!);
  const iconHistory = $derived(appIcon("history")!);
  const iconRefresh = $derived(appIcon("refresh")!);
  const iconSearch = $derived(appIcon("search")!);
  const iconFilterList = $derived(appIcon("filter-list")!);

  interface VirtualListApi {
    scrollToIndex(index: number, align?: "nearest" | "center"): void;
    viewportSize(): number;
    element(): HTMLDivElement | null;
  }

  let panelEl = $state<HTMLDivElement | null>(null);
  let searchInputEl = $state<HTMLInputElement | null>(null);
  let list = $state<VirtualListApi | undefined>(undefined);

  let pattern = $state("");
  let response = $state.raw<SearchResponse | null>(null);
  let phase = $state<"idle" | "loading" | "done" | "error">("idle");
  let errorText = $state<string | null>(null);
  let collapsed = $state<Record<string, boolean>>({});
  let selectedIndex = $state(-1);

  function currentQuery(): SearchQuery {
    return buildSearchQuery({
      pattern,
      caseSensitive: searchPrefs.caseSensitive,
      wholeWord: searchPrefs.wholeWord,
      regex: searchPrefs.regex,
      includeText: searchPrefs.include,
      excludeText: searchPrefs.exclude,
    });
  }

  const query = $derived(currentQuery());
  const queryKey = $derived(searchQueryKey(query));
  const rows = $derived(
    flattenSearchRows(response?.files ?? [], collapsed),
  );
  const hasFiles = $derived((response?.files.length ?? 0) > 0);
  const anyCollapsed = $derived(
    (response?.files ?? []).some((file) => collapsed[file.path] === true),
  );

  let debounceTimer: ReturnType<typeof setTimeout> | null = null;
  let generation = 0;
  let activeSearchId: string | null = null;
  let activeRepoId: string | null = null;
  let inFlightKey: string | null = null;
  let inFlightRepo: string | null = null;
  let lastCompletedKey: string | null = null;
  let lastCompletedRepo: string | null = null;
  let resultsRepoId: string | null = null;

  function clearDebounce(): void {
    if (debounceTimer !== null) {
      clearTimeout(debounceTimer);
      debounceTimer = null;
    }
  }

  function cancelInFlight(): void {
    const id = activeSearchId;
    const repo = activeRepoId;
    activeSearchId = null;
    activeRepoId = null;
    inFlightKey = null;
    inFlightRepo = null;
    generation += 1;
    if (id !== null && repo !== null) {
      void cancelSearch(repo, id);
    }
  }

  function resetResults(): void {
    response = null;
    phase = "idle";
    errorText = null;
    collapsed = {};
    selectedIndex = -1;
    lastCompletedKey = null;
    lastCompletedRepo = null;
    resultsRepoId = null;
  }

  async function executeSearch(force: boolean): Promise<void> {
    const repo = repoId;
    const q = currentQuery();
    if (q.pattern === "") {
      clearDebounce();
      cancelInFlight();
      resetResults();
      return;
    }
    const key = searchQueryKey(q);
    if (!force) {
      if (key === lastCompletedKey && repo === lastCompletedRepo) return;
      if (key === inFlightKey && repo === inFlightRepo) return;
    }
    clearDebounce();
    cancelInFlight();
    const requestGeneration = ++generation;
    const searchId = nextSearchId();
    activeSearchId = searchId;
    activeRepoId = repo;
    inFlightKey = key;
    inFlightRepo = repo;
    phase = "loading";
    errorText = null;
    try {
      const result = await searchFiles(repo, searchId, q);
      if (requestGeneration !== generation) return;
      activeSearchId = null;
      activeRepoId = null;
      inFlightKey = null;
      inFlightRepo = null;
      response = result;
      resultsRepoId = repo;
      collapsed = {};
      selectedIndex = -1;
      phase = "done";
      lastCompletedKey = key;
      lastCompletedRepo = repo;
    } catch (err) {
      if (requestGeneration !== generation) return;
      activeSearchId = null;
      activeRepoId = null;
      inFlightKey = null;
      inFlightRepo = null;
      response = null;
      resultsRepoId = null;
      collapsed = {};
      selectedIndex = -1;
      phase = "error";
      errorText = describeError(err);
    }
  }

  $effect(() => {
    const repo = repoId;
    const key = queryKey;
    const currentPattern = pattern;
    clearDebounce();
    if (currentPattern === "") {
      cancelInFlight();
      resetResults();
      return;
    }
    if (key === lastCompletedKey && repo === lastCompletedRepo) {
      // Typed away and back to the completed query within the debounce
      // window: the on-screen results already answer this exact query.
      // Cancel whatever the detour scheduled or left in flight and show
      // the completed state again instead of re-running the search.
      cancelInFlight();
      errorText = null;
      phase = response !== null && resultsRepoId === repo ? "done" : "idle";
      return;
    }
    if (key === inFlightKey && repo === inFlightRepo) return;
    if (resultsRepoId !== null && resultsRepoId !== repo) {
      response = null;
      resultsRepoId = null;
      collapsed = {};
      selectedIndex = -1;
    }
    cancelInFlight();
    phase = "loading";
    errorText = null;
    debounceTimer = setTimeout(() => {
      debounceTimer = null;
      void executeSearch(false);
    }, SEARCH_DEBOUNCE_MS);
  });

  $effect(() => {
    const count = rows.length;
    if (selectedIndex >= count) selectedIndex = count - 1;
  });

  onDestroy(() => {
    clearDebounce();
    cancelInFlight();
  });

  function focusInput(): void {
    searchInputEl?.focus();
    searchInputEl?.select();
  }

  function runNow(): void {
    clearDebounce();
    if (pattern !== "") searchPrefs.recordHistory(pattern);
    void executeSearch(true);
  }

  function clearSearch(): void {
    clearDebounce();
    cancelInFlight();
    pattern = "";
    resetResults();
    searchInputEl?.focus();
  }

  function toggleCase(): void {
    searchPrefs.setCaseSensitive(!searchPrefs.caseSensitive);
  }

  function toggleWholeWord(): void {
    searchPrefs.setWholeWord(!searchPrefs.wholeWord);
  }

  function toggleRegex(): void {
    searchPrefs.setRegex(!searchPrefs.regex);
  }

  function toggleInclude(): void {
    const next = !searchPrefs.showInclude;
    searchPrefs.setShowInclude(next);
  }

  function toggleExclude(): void {
    const next = !searchPrefs.showExclude;
    searchPrefs.setShowExclude(next);
  }

  function inputValue(event: Event): string {
    return (event.currentTarget as HTMLInputElement).value;
  }

  function selectHistory(term: string): void {
    pattern = term;
    searchPrefs.recordHistory(term);
    clearDebounce();
    void executeSearch(true);
  }

  function onSearchKeydown(event: KeyboardEvent): void {
    if (event.key === "Enter") {
      event.preventDefault();
      if (pattern !== "") runNow();
      return;
    }
    if (event.key === "ArrowDown") {
      if (rows.length > 0) {
        event.preventDefault();
        focusFirstResult();
      }
      return;
    }
    if (event.key === "Escape") {
      if (pattern !== "") {
        event.preventDefault();
        event.stopPropagation();
        clearSearch();
      } else {
        searchInputEl?.blur();
      }
      return;
    }
    if (event.altKey && !event.ctrlKey && !event.metaKey && !event.shiftKey) {
      const letter = event.code === "KeyC" ? "c" : event.key.toLowerCase();
      if (letter === "c") {
        event.preventDefault();
        toggleCase();
      } else if (letter === "w") {
        event.preventDefault();
        toggleWholeWord();
      } else if (letter === "r") {
        event.preventDefault();
        toggleRegex();
      }
    }
  }

  function onGlobKeydown(event: KeyboardEvent, hide: () => void): void {
    if (event.key === "Enter") {
      event.preventDefault();
      if (pattern !== "") runNow();
      return;
    }
    if (event.key === "ArrowDown") {
      if (rows.length > 0) {
        event.preventDefault();
        focusFirstResult();
      }
      return;
    }
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      hide();
    }
  }

  function focusFirstResult(): void {
    if (rows.length === 0) return;
    const target = selectedIndex >= 0 ? selectedIndex : (() => {
      const first = firstMatchRowIndex(rows);
      return first >= 0 ? first : 0;
    })();
    selectedIndex = Math.max(0, Math.min(rows.length - 1, target));
    list?.scrollToIndex(selectedIndex);
    list?.element()?.focus();
  }

  function selectRow(index: number): void {
    if (rows.length === 0) return;
    selectedIndex = Math.max(0, Math.min(rows.length - 1, index));
    list?.scrollToIndex(selectedIndex);
  }

  function toggleCollapse(path: string): void {
    collapsed = { ...collapsed, [path]: collapsed[path] !== true };
  }

  function collapseAll(): void {
    collapsed = Object.fromEntries(
      (response?.files ?? []).map((file) => [file.path, true]),
    );
  }

  function expandAll(): void {
    collapsed = {};
  }

  function activateRow(index: number): void {
    const row = rows[index];
    if (!row) return;
    selectedIndex = index;
    if (row.kind === "file") {
      toggleCollapse(row.path);
    } else {
      openMatch(row);
    }
  }

  function openMatch(row: Extract<SearchRow, { kind: "match" }>): void {
    if (pattern !== "") searchPrefs.recordHistory(pattern);
    emitUiEvent("files-open-path", {
      repoId,
      path: row.path,
      line: row.match.line,
      column: row.match.column,
      length: row.match.length,
    });
  }

  function onResultsKeydown(event: KeyboardEvent): void {
    if (rows.length === 0) return;
    const at = selectedIndex < 0 ? 0 : selectedIndex;
    const move = (index: number): void => {
      selectRow(index);
    };
    switch (event.key) {
      case "ArrowDown":
        move(selectedIndex < 0 ? 0 : selectedIndex + 1);
        break;
      case "ArrowUp":
        move(selectedIndex < 0 ? 0 : selectedIndex - 1);
        break;
      case "Home":
        move(0);
        break;
      case "End":
        move(rows.length - 1);
        break;
      case "PageDown":
        move(at + Math.max(1, Math.floor((list?.viewportSize() ?? 0) / SEARCH_ROW_HEIGHT)));
        break;
      case "PageUp":
        move(at - Math.max(1, Math.floor((list?.viewportSize() ?? 0) / SEARCH_ROW_HEIGHT)));
        break;
      case "ArrowRight": {
        const row = rows[at];
        if (!row) return;
        if (row.kind === "file") {
          if (row.collapsed) toggleCollapse(row.path);
          else move(at + 1);
        }
        break;
      }
      case "ArrowLeft": {
        const row = rows[at];
        if (!row) return;
        if (row.kind === "file") {
          if (!row.collapsed) toggleCollapse(row.path);
        } else {
          let fileIndex = -1;
          for (let i = at - 1; i >= 0; i -= 1) {
            const candidate = rows[i]!;
            if (candidate.kind === "file" && candidate.path === row.path) {
              fileIndex = i;
              break;
            }
          }
          if (fileIndex >= 0) move(fileIndex);
        }
        break;
      }
      case "Enter":
      case " ":
        activateRow(at);
        break;
      default:
        return;
    }
    event.preventDefault();
  }

  function fileMenu(
    event: MouseEvent,
    row: Extract<SearchRow, { kind: "file" }>,
    index: number,
  ): void {
    selectedIndex = index;
    const entries: MenuEntry[] = [
      {
        id: "toggle",
        label: row.collapsed ? "Expand" : "Collapse",
        run: () => toggleCollapse(row.path),
      },
      {
        id: "copy-path",
        label: "Copy path",
        run: () => void copyText(row.path, "path"),
      },
      {
        id: "reveal",
        label: "Reveal in Files",
        run: () => emitUiEvent("files-reveal-path", { repoId, path: row.path }),
      },
    ];
    showMenuAt(event, entries);
  }

  function matchMenu(
    event: MouseEvent,
    row: Extract<SearchRow, { kind: "match" }>,
    index: number,
  ): void {
    selectedIndex = index;
    const entries: MenuEntry[] = [
      {
        id: "open",
        label: "Open match",
        run: () => openMatch(row),
      },
      {
        id: "copy-text",
        label: "Copy line text",
        run: () => void copyText(row.match.text, "line text"),
      },
      {
        id: "copy-path",
        label: "Copy path",
        run: () => void copyText(row.path, "path"),
      },
      {
        id: "copy-path-line",
        label: "Copy path:line",
        run: () => void copyText(`${row.path}:${row.match.line}`, "path:line"),
      },
      {
        id: "reveal",
        label: "Reveal in Files",
        run: () => emitUiEvent("files-reveal-path", { repoId, path: row.path }),
      },
    ];
    showMenuAt(event, entries);
  }

  let appliedFocusNonce = -1;
  $effect(() => {
    const nonce = focusNonce;
    const el = searchInputEl;
    if (el === null || nonce <= 0 || nonce === appliedFocusNonce) return;
    appliedFocusNonce = nonce;
    el.focus();
    el.select();
  });

  $effect(() => {
    return onUiEvent("search-focus", () => {
      const active = document.activeElement;
      if (panelEl === null || !(active instanceof Node)) return;
      if (!panelEl.contains(active)) return;
      focusInput();
    });
  });

  function optionClass(active: boolean): string {
    return `inline-flex h-6 min-w-6 flex-none cursor-pointer items-center justify-center rounded-sm border px-1.5 text-ui-micro font-medium transition-colors focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring ${
      active
        ? "border-primary/50 bg-primary/15 text-primary-ink"
        : "border-transparent text-muted-foreground hover:bg-accent hover:text-foreground"
    }`;
  }

  function globButtonClass(active: boolean): string {
    return `inline-flex h-6 flex-none cursor-pointer items-center gap-1 rounded-sm border px-1.5 text-ui-micro font-medium transition-colors focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring ${
      active
        ? "border-primary/50 bg-primary/15 text-primary-ink"
        : "border-transparent text-muted-foreground hover:bg-accent hover:text-foreground"
    }`;
  }
</script>

<div
  bind:this={panelEl}
  class="search-panel flex h-full min-h-0 min-w-0 flex-col bg-background text-ui-base text-foreground"
  role="region"
  aria-label="Search panel"
>
  <PanelHeader
    title="Search"
    count={phase === "done" && response !== null ? response.total_matches : undefined}
    class="bg-card"
  >
    {#snippet trailing()}
      <Hint label="Refresh search">
        {#snippet child({ props })}
          <Button
            {...props}
            class="text-muted-foreground hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-3.5"
            variant="ghost"
            size="icon-xs"
            type="button"
            aria-label="Refresh search"
            disabled={pattern === ""}
            onclick={runNow}
          >
            <Icon icon={iconRefresh} size={14} />
          </Button>
        {/snippet}
      </Hint>
      <OverflowMenu label="Search options">
        {#snippet content()}
          <DropdownMenu.Item
            class="cursor-pointer gap-ui-3"
            disabled={pattern === "" && phase === "idle"}
            onclick={clearSearch}
          >
            Clear results
          </DropdownMenu.Item>
          <DropdownMenu.Item
            class="cursor-pointer gap-ui-3"
            disabled={!hasFiles}
            onclick={collapseAll}
          >
            Collapse all
          </DropdownMenu.Item>
          <DropdownMenu.Item
            class="cursor-pointer gap-ui-3"
            disabled={!anyCollapsed}
            onclick={expandAll}
          >
            Expand all
          </DropdownMenu.Item>
          <DropdownMenu.Separator />
          <DropdownMenu.Item
            class="cursor-pointer gap-ui-3"
            disabled={searchPrefs.history.length === 0}
            onclick={() => searchPrefs.clearHistory()}
          >
            Clear search history
          </DropdownMenu.Item>
        {/snippet}
      </OverflowMenu>
    {/snippet}
  </PanelHeader>

  <div class="search-controls flex flex-none flex-col gap-1.5 px-2 py-2">
    <div
      class="search-box flex items-center gap-1.5 rounded-md border border-input bg-card px-2 py-1 focus-within:border-primary focus-within:ring-2 focus-within:ring-primary/20"
      role="search"
    >
      <span class="flex-none text-muted-foreground" aria-hidden="true">
        <Icon icon={iconSearch} size={14} />
      </span>
      <Input
        bind:ref={searchInputEl}
        type="text"
        role="searchbox"
        class="h-auto min-w-0 flex-1 rounded-none border-none bg-transparent px-0 py-0 text-xs md:text-xs text-foreground shadow-none outline-none focus-visible:ring-0 dark:bg-transparent placeholder:text-muted-foreground"
        placeholder="Search"
        aria-label="Search files"
        autocomplete="off"
        spellcheck={false}
        bind:value={pattern}
        onkeydown={onSearchKeydown}
      />
      {#if phase === "loading"}
        <Spinner class="size-3.5 flex-none" role="presentation" aria-hidden="true" />
      {/if}
      {#if pattern !== "" || phase !== "idle"}
        <Hint label="Clear search">
          {#snippet child({ props })}
            <button
              {...props}
              type="button"
              class="inline-flex size-5 flex-none cursor-pointer items-center justify-center rounded-sm border-0 bg-transparent p-0 text-muted-foreground hover:bg-accent hover:text-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring"
              aria-label="Clear search"
              onclick={clearSearch}
            >
              <Icon icon={iconClose} size={13} />
            </button>
          {/snippet}
        </Hint>
      {/if}
      <DropdownMenu.Root>
        <Hint label="Search history" eager>
          {#snippet child({ props })}
            <DropdownMenu.Trigger
              {...props}
              type="button"
              class="inline-flex size-5 flex-none cursor-pointer items-center justify-center rounded-sm border-0 bg-transparent p-0 text-muted-foreground hover:bg-accent hover:text-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring"
              aria-label="Search history"
            >
              <Icon icon={iconHistory} size={14} />
            </DropdownMenu.Trigger>
          {/snippet}
        </Hint>
        <DropdownMenu.Content align="end" class="w-auto min-w-56 max-w-80">
          {#if searchPrefs.history.length === 0}
            <DropdownMenu.Item disabled>No recent searches</DropdownMenu.Item>
          {:else}
            {#each searchPrefs.history as term (term)}
              <DropdownMenu.Item
                class="cursor-pointer"
                onclick={() => selectHistory(term)}
              >
                <span class="truncate">{term}</span>
              </DropdownMenu.Item>
            {/each}
            <DropdownMenu.Separator />
            <DropdownMenu.Item
              class="cursor-pointer"
              onclick={() => searchPrefs.clearHistory()}
            >
              Clear search history
            </DropdownMenu.Item>
          {/if}
        </DropdownMenu.Content>
      </DropdownMenu.Root>
    </div>

    <div
      class="search-options flex flex-wrap items-center gap-1"
      role="group"
      aria-label="Search options"
    >
      <Hint label="Match case (Alt+C)">
        {#snippet child({ props })}
          <button
            {...props}
            type="button"
            class={optionClass(searchPrefs.caseSensitive)}
            aria-label="Match case"
            aria-pressed={searchPrefs.caseSensitive}
            onclick={toggleCase}
          >
            Aa
          </button>
        {/snippet}
      </Hint>
      <Hint label="Match whole word (Alt+W)">
        {#snippet child({ props })}
          <button
            {...props}
            type="button"
            class={optionClass(searchPrefs.wholeWord)}
            aria-label="Match whole word"
            aria-pressed={searchPrefs.wholeWord}
            onclick={toggleWholeWord}
          >
            <span class="underline decoration-1 underline-offset-2">ab</span>
          </button>
        {/snippet}
      </Hint>
      <Hint label="Use regular expression (Alt+R)">
        {#snippet child({ props })}
          <button
            {...props}
            type="button"
            class={optionClass(searchPrefs.regex)}
            aria-label="Use regular expression"
            aria-pressed={searchPrefs.regex}
            onclick={toggleRegex}
          >
            .*
          </button>
        {/snippet}
      </Hint>
    </div>

    <div class="search-globs flex flex-none items-center gap-1">
      <Hint label="Include files">
        {#snippet child({ props })}
          <button
            {...props}
            type="button"
            class={globButtonClass(searchPrefs.showInclude)}
            aria-label="Include files"
            aria-pressed={searchPrefs.showInclude}
            onclick={toggleInclude}
          >
            <Icon icon={iconFilterList} size={12} />
            <span>Include</span>
            {#if searchPrefs.includeCount > 0}
              <span class="rounded-full bg-muted px-1 text-ui-micro tabular-nums text-muted-foreground">
                {searchPrefs.includeCount}
              </span>
            {/if}
          </button>
        {/snippet}
      </Hint>
      <Hint label="Exclude files">
        {#snippet child({ props })}
          <button
            {...props}
            type="button"
            class={globButtonClass(searchPrefs.showExclude)}
            aria-label="Exclude files"
            aria-pressed={searchPrefs.showExclude}
            onclick={toggleExclude}
          >
            <span>Exclude</span>
            {#if searchPrefs.excludeCount > 0}
              <span class="rounded-full bg-muted px-1 text-ui-micro tabular-nums text-muted-foreground">
                {searchPrefs.excludeCount}
              </span>
            {/if}
          </button>
        {/snippet}
      </Hint>
    </div>

    {#if searchPrefs.showInclude || searchPrefs.showExclude}
      <div class="glob-fields flex flex-none flex-col gap-1">
        {#if searchPrefs.showInclude}
          <Input
            id={`search-include-${panelId}`}
            type="text"
            class="h-7 rounded-md border border-input bg-card px-2 py-0.5 text-xs md:text-xs text-foreground shadow-none placeholder:text-muted-foreground"
            placeholder="Files to include"
            aria-label="Files to include"
            value={searchPrefs.include}
            oninput={(event) => searchPrefs.setInclude(inputValue(event))}
            onkeydown={(event) => onGlobKeydown(event, () => searchPrefs.setShowInclude(false))}
          />
        {/if}
        {#if searchPrefs.showExclude}
          <Input
            id={`search-exclude-${panelId}`}
            type="text"
            class="h-7 rounded-md border border-input bg-card px-2 py-0.5 text-xs md:text-xs text-foreground shadow-none placeholder:text-muted-foreground"
            placeholder="Files to exclude"
            aria-label="Files to exclude"
            value={searchPrefs.exclude}
            oninput={(event) => searchPrefs.setExclude(inputValue(event))}
            onkeydown={(event) => onGlobKeydown(event, () => searchPrefs.setShowExclude(false))}
          />
        {/if}
      </div>
    {/if}
  </div>

  {#if (phase === "loading" || phase === "done") && response !== null}
    <div
      class="search-status flex-none border-b border-border px-2.5 py-1.5 text-ui-meta text-muted-foreground"
      aria-live="polite"
    >
      {#if phase === "loading"}
        <p class="m-0 inline-flex items-center gap-1.5" role="status">
          <Spinner class="size-3 flex-none" role="presentation" aria-hidden="true" />
          Searching…
        </p>
      {:else}
        <p class="summary m-0">{searchSummary(response)}</p>
        {#each searchNotes(response) as note, index (index)}
          <p class="note m-0 mt-0.5 text-[color:var(--app-modified,#9a6700)]">{note}</p>
        {/each}
      {/if}
    </div>
  {/if}

  {#if phase === "error"}
    <div
      class="search-error flex min-h-0 flex-1 flex-col items-center justify-center gap-2 px-4 py-8 text-center"
      role="alert"
    >
      <span
        class="grid size-8 place-items-center rounded-full bg-destructive/10 text-destructive"
        aria-hidden="true"
      >
        <Icon icon={iconError} size={16} />
      </span>
      <p class="m-0 text-ui-base font-medium text-foreground">Search failed</p>
      <p class="m-0 max-w-[18rem] break-words text-ui-meta text-muted-foreground">
        {errorText}
      </p>
      <Button
        class="mt-1"
        variant="outline"
        size="sm"
        type="button"
        onclick={runNow}
      >
        Retry
      </Button>
    </div>
  {:else if phase === "idle"}
    <EmptyState
      icon={iconSearch}
      title="Search files"
      hint="Type a search pattern to find text across files in this repository."
    />
  {:else if phase === "loading" && response === null}
    <div
      class="flex min-h-0 flex-1 items-center justify-center gap-2 px-4 py-8 text-ui-meta text-muted-foreground"
      role="status"
    >
      <Spinner class="size-4 flex-none" role="presentation" aria-hidden="true" />
      Searching…
    </div>
  {:else}
    <VirtualList
      bind:this={list}
      items={rows}
      rowHeight={SEARCH_ROW_HEIGHT}
      overscan={ROW_OVERSCAN}
      itemKey={(row: SearchRow) => row.key}
      scrollerClass="min-h-0 flex-1 select-none overflow-auto pb-2 outline-none focus-visible:shadow-[inset_0_0_0_2px_var(--ring)]"
      scrollerProps={{
        role: "tree",
        "aria-label": "Search results",
        "aria-busy": phase === "loading",
        tabindex: 0,
        "aria-activedescendant":
          selectedIndex >= 0 && selectedIndex < rows.length
            ? rowDomId(selectedIndex)
            : undefined,
        onkeydown: onResultsKeydown,
      }}
    >
      {#snippet row(item: SearchRow, index: number)}
        {@const segments =
          item.kind === "match"
            ? splitHighlight(item.match.text, item.match.ranges)
            : []}
        {#if item.kind === "file"}
          <!-- svelte-ignore a11y_interactive_supports_focus -->
          <!-- svelte-ignore a11y_click_events_have_key_events -->
          <!-- aria-activedescendant tree: the container carries focus + keys -->
          <div
            id={rowDomId(index)}
            role="treeitem"
            aria-expanded={!item.collapsed}
            aria-selected={selectedIndex === index}
            tabindex="-1"
            class="search-row search-file-row group flex h-full cursor-pointer items-center gap-1 overflow-hidden whitespace-nowrap px-2 text-foreground hover:bg-[color:var(--app-hover)] aria-selected:bg-[color:var(--app-active)]"
            onclick={() => activateRow(index)}
            oncontextmenu={(event) => fileMenu(event, item, index)}
          >
            <span class="inline-flex size-4 flex-none items-center justify-center text-muted-foreground">
              <Icon icon={item.collapsed ? iconChevronRight : iconChevronDown} size={14} />
            </span>
            <span class="min-w-0 flex-none truncate font-medium">{pathBasename(item.path)}</span>
            {#if pathDirname(item.path) !== ""}
              <span class="min-w-0 flex-1 truncate text-ui-meta text-muted-foreground">
                {pathDirname(item.path)}
              </span>
            {:else}
              <span class="flex-1"></span>
            {/if}
            <span
              class="flex-none rounded-full bg-muted px-1.5 text-ui-micro tabular-nums text-muted-foreground"
              aria-label={`${item.occurrences} ${item.occurrences === 1 ? "match" : "matches"}`}
            >
              {item.occurrences}
            </span>
          </div>
        {:else}
          <!-- svelte-ignore a11y_interactive_supports_focus -->
          <!-- svelte-ignore a11y_click_events_have_key_events -->
          <!-- aria-activedescendant tree: the container carries focus + keys -->
          <div
            id={rowDomId(index)}
            role="treeitem"
            aria-selected={selectedIndex === index}
            tabindex="-1"
            class="search-row search-match-row group flex h-full cursor-pointer items-center gap-2 overflow-hidden whitespace-nowrap pl-6 pr-2 text-foreground hover:bg-[color:var(--app-hover)] aria-selected:bg-[color:var(--app-active)]"
            onclick={() => activateRow(index)}
            oncontextmenu={(event) => matchMenu(event, item, index)}
          >
            <span class="w-10 flex-none text-right text-ui-micro tabular-nums text-muted-foreground">
              {item.match.line}
            </span>
            <span class="preview min-w-0 flex-1 overflow-hidden text-ellipsis whitespace-pre font-mono text-ui-micro text-foreground">{#each segments as segment, segmentIndex (segmentIndex)}{#if segment.match}<mark class="rounded-xs bg-primary/25 px-0 text-inherit">{segment.text}</mark>{:else}{segment.text}{/if}{/each}</span>
          </div>
        {/if}
      {/snippet}

      {#snippet empty()}
        {#if phase === "loading"}
          <EmptyState title="Searching…" />
        {:else}
          <EmptyState
            title="No results found"
            hint={`No matches for "${pattern}" in this repository.`}
          />
        {/if}
      {/snippet}
    </VirtualList>
  {/if}
</div>
