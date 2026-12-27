<script lang="ts">
  /**
   * Quick switcher overlay (cmd/ctrl+Shift+K as of §11 — it ceded Ctrl+K to
   * the command palette and its toggle moved onto the keybind engine as the
   * `app.quick-switcher` command, so the combo shows up in the `?`
   * cheatsheet and is rebindable in Settings like every other shortcut).
   *
   * Mounted once from App.svelte; a `svelte:window` keydown listener owns
   * Escape (the engine handles the toggle). Fuzzy search (scorer + item
   * building live in `$lib/stores/switcher.svelte`) over repositories,
   * worktrees and known machines. Enter or click activates a result.
   *
   * Accessibility: combobox input driving a `listbox` via
   * `aria-activedescendant`; ↑/↓/Home/End navigate, Enter opens, Esc closes.
   */
  import { worktrees } from "$lib/ipc/client";
  import type { WorktreeInfo } from "$lib/ipc/types";
  import { tabStore } from "$lib/stores/tabs.svelte";
  import { favoriteRepos } from "$lib/stores/favoriteRepos.svelte";
  import {
    activateSwitcherItem,
    checkoutItems,
    switcherSnapshot,
    closeSwitcher,
    isSwitcherOpen,
    rankSwitcherItems,
    toggleItemFavorite,
    type RankedItem,
  } from "$lib/stores/switcher.svelte";
  import { toast } from "$lib/toast";
  import { trapTab } from "$lib/components/safety/trapTab";
  import { Input } from "$lib/components/ui/input/index.js";
  import { Badge } from "$lib/components/ui/badge/index.js";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { describeError } from "$lib/errors";

  const open = $derived(isSwitcherOpen());

  /** Star glyphs resolved reactively (plain divs can't host `{@const}`). */
  const starIcon = $derived(appIcon("star"));
  const starOutlineIcon = $derived(appIcon("star-outline"));

  let query = $state("");
  let selectedId = $state<string | undefined>();
  let inputEl: HTMLInputElement | null = $state(null);
  let panelEl: HTMLElement | null = $state(null);
  /** Element focused before the switcher opened (restored on close). */
  let restoreTo: HTMLElement | null = null;

  const current = $derived(open ? tabStore.active : null);
  let trees = $state.raw<WorktreeInfo[]>([]);
  let treeStatus = $state("");
  $effect(() => {
    const id = current?.id;
    trees = [];
    treeStatus = "";
    if (!id || current?.openError) return;
    let cancelled = false;
    treeStatus = "Loading worktrees…";
    void worktrees(id).then((result) => {
      if (cancelled) return;
      trees = result ?? [];
      treeStatus = "";
    }).catch(() => {
      if (!cancelled) treeStatus = "Worktrees unavailable";
    });
    return () => { cancelled = true; };
  });

  const items = $derived.by(() => {
    if (!open) return [];
    const destinations = current ? checkoutItems(current, trees) : [];
    const roots = new Set(destinations.map((item) => item.sub));
    const repos = switcherSnapshot().items.filter((item) => item.kind === "tab" || !roots.has(item.sub));
    const openRoots = new Set(repos.filter((item) => item.kind === "tab").map((item) => item.sub));
    return [
      ...repos.filter((item) => item.kind === "tab"),
      ...destinations.filter((item) => !openRoots.has(item.sub)),
      ...repos.filter((item) => item.kind !== "tab"),
    ];
  });
  const ranked = $derived(rankSwitcherItems(items, query));
  const activeIndex = $derived(Math.max(0, ranked.findIndex((item) => item.id === selectedId)));
  const sections = {
    tab: "Open repositories",
    worktree: "Worktrees",
    checkout: "Other checkouts",
    favorite: "Favorites",
    recent: "Recent repositories",
  };

  // Opening resets the session, remembers the invoker and focuses the
  // input; closing restores focus there and clears it.
  $effect(() => {
    if (open) {
      restoreTo =
        document.activeElement instanceof HTMLElement
          ? document.activeElement
          : null;
      query = "";
      selectedId = undefined;
      inputEl?.focus();
    } else if (restoreTo !== null) {
      restoreTo.focus();
      restoreTo = null;
    }
  });

  // Keep the highlighted option inside the (possibly filtered) list.
  $effect(() => {
    if (!open) return;
    panelEl?.querySelector(`#sw-opt-${activeIndex}`)?.scrollIntoView?.({ block: "nearest" });
  });

  function close(): void {
    query = "";
    closeSwitcher();
  }

  /** Escape on the (never-focused) scrim still closes — defense in depth. */
  function onScrimKeydown(event: KeyboardEvent): void {
    if (event.key === "Escape") {
      event.preventDefault();
      close();
    }
  }

  /**
   * Keys typed inside the panel stop at the panel (they belong to the
   * combobox); Tab is trapped inside the dialog; Escape keeps bubbling so
   * the scrim/window close handlers run.
   */
  function onPanelKeydown(event: KeyboardEvent): void {
    trapTab(panelEl, event);
    if (event.key !== "Escape") event.stopPropagation();
  }

  function onGlobalKeydown(event: KeyboardEvent): void {
    // The toggle combo lives in the keybind engine now (`app.quick-switcher`,
    // default ctrl/cmd+Shift+K) — this listener only closes on Escape.
    if (open && event.key === "Escape") {
      event.preventDefault();
      close();
    }
  }

  function onInputKeydown(event: KeyboardEvent): void {
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      if (!ranked.length) return;
      const delta = event.key === "ArrowDown" ? 1 : -1;
      const index = Math.min(
        ranked.length - 1,
        Math.max(0, activeIndex + delta),
      );
      selectedId = ranked[index]?.id;
    } else if (event.key === "Home") {
      event.preventDefault();
      selectedId = undefined;
    } else if (event.key === "End") {
      event.preventDefault();
      selectedId = ranked.at(-1)?.id;
    } else if (event.key === "Enter") {
      const item = ranked[activeIndex];
      if (item) {
        event.preventDefault();
        void activate(item);
      }
    }
  }

  async function activate(item: RankedItem): Promise<void> {
    try {
      await activateSwitcherItem(item);
      query = "";
    } catch (err) {
      const message = describeError(err);
      toast(`Failed to open ${item.sub}: ${message}`, { kind: "error" });
    }
  }

  /** The label comes first in the search text. */
  function labelHits(item: RankedItem): Set<number> {
    const len = item.label.length;
    return new Set(item.positions.filter((p) => p < len));
  }

  /** Flips the row's repo in the favorite set without activating the row. */
  function star(event: MouseEvent, item: RankedItem): void {
    event.stopPropagation();
    event.preventDefault();
    const now = toggleItemFavorite(item);
    toast(now ? `Added ${item.label} to favorites` : `Removed ${item.label} from favorites`, {
      kind: "info",
    });
  }
</script>

<svelte:window onkeydown={onGlobalKeydown} />

{#if open}
  <div
    class="scrim fixed inset-0 z-60 flex justify-center items-start pt-[10vh] bg-black/50"
    role="presentation"
    onclick={close}
    onkeydown={onScrimKeydown}
  >
    <div
      class="panel flex flex-col overflow-hidden w-[min(39rem,calc(100vw-2rem))] bg-popover text-popover-foreground rounded-xl shadow-lg"
      role="dialog"
      aria-modal="true"
      aria-label="Quick switcher"
      tabindex="-1"
      bind:this={panelEl}
      onclick={(event) => event.stopPropagation()}
      onkeydown={onPanelKeydown}
    >
      <Input
        class="search m-3 w-auto h-auto rounded-full border-0 bg-muted px-4 py-2.5 text-sm shadow-none ring-0 focus-visible:border-0 focus-visible:ring-2 focus-visible:ring-ring"
        type="text"
        role="combobox"
        aria-expanded="true"
        aria-controls="switcher-list"
        aria-activedescendant={ranked.length > 0 ? `sw-opt-${activeIndex}` : undefined}
        aria-label="Search repositories"
        aria-autocomplete="list"
        placeholder="Search repositories, worktrees or machines…"
        oninput={() => (selectedId = undefined)}
        bind:value={query}
        bind:ref={inputEl}
        onkeydown={onInputKeydown}
      />
      <ul
        id="switcher-list"
        class="list list-none m-0 px-2 pt-1 pb-2 max-h-[55vh] overflow-y-auto"
        role="listbox"
        aria-label="Repositories"
      >
        {#each ranked as item, i (item.id)}
            {@const isActive = i === activeIndex}
            {@const hits = labelHits(item)}
            {#if !query.trim() && ranked[i - 1]?.kind !== item.kind}
              <li class="sep px-3 pt-2 pb-1 text-ui-micro font-semibold uppercase tracking-wide text-muted-foreground" role="presentation">
                {sections[item.kind]}
              </li>
            {/if}
            <li
              id={`sw-opt-${i}`}
              class="option flex items-center gap-2 px-3 py-2 rounded-lg cursor-pointer min-w-0 {isActive
                ? 'bg-accent text-accent-foreground'
                : 'text-popover-foreground'}"
              class:active={isActive}
              role="option"
              aria-selected={isActive}
              onclick={() => void activate(item)}
              onkeydown={(event) => {
                if (event.target === event.currentTarget && event.key === "Enter") {
                  event.preventDefault();
                  void activate(item);
                }
              }}
              onmousemove={() => (selectedId = item.id)}
            >
              <div class="min-w-0 flex-1" title={item.sub}>
                <div class="flex items-baseline gap-2">
                  <span class="label min-w-0 font-medium whitespace-nowrap overflow-hidden text-ellipsis">
                    {#each item.label as ch, j (j)}<span
                        class:hl={hits.has(j)}
                        class:text-primary-ink={hits.has(j) && !isActive}
                        class:underline={hits.has(j) && isActive}
                        class:font-bold={hits.has(j)}
                      >{ch}</span>{/each}
                  </span>
                  {#if item.branch}
                    <span class="max-w-[55%] truncate text-ui-meta opacity-80">{item.branch}</span>
                  {/if}
                </div>
                <span
                  class="sub block min-w-0 font-mono text-ui-micro whitespace-nowrap overflow-hidden text-ellipsis {isActive
                  ? 'text-accent-foreground/80'
                  : 'text-muted-foreground'}"
                >{item.destination?.path ?? item.sub}</span>
              </div>
              {#if item.machine}
                <span class="max-w-36 truncate text-ui-meta">{item.machine}</span>
              {/if}
              {#if item.kind === "tab" || item.destination}
                <Badge
                  class="badge shrink-0 uppercase tracking-[0.05em] {isActive
                    ? 'border-accent-foreground/40 text-accent-foreground'
                    : 'text-primary-ink'}"
                  variant="outline"
                  aria-label={item.kind === "tab" ? "Open tab" : item.kind}
                >{item.kind === "tab" ? (item.target === current?.id ? "current" : "open") : item.kind}</Badge>
              {/if}
              <Hint label={favoriteRepos.has(item.sub) ? "Remove from favorites" : "Add to favorites"}>
                {#snippet child({ props })}
                  <button
                    {...props}
                    type="button"
                    class="shrink-0 flex cursor-pointer items-center justify-center rounded-full size-6 {isActive
                      ? 'text-accent-foreground/80 hover:bg-accent-foreground/15 hover:text-accent-foreground aria-pressed:text-accent-foreground'
                      : 'text-muted-foreground hover:bg-accent hover:text-accent-foreground aria-pressed:text-primary-ink'}"
                    aria-pressed={favoriteRepos.has(item.sub)}
                    aria-label={favoriteRepos.has(item.sub) ? `Remove ${item.label} from favorites` : `Add ${item.label} to favorites`}
                    onclick={(e) => star(e, item)}
                  >
                    {#if favoriteRepos.has(item.sub) && starIcon}
                      <Icon icon={starIcon} size={15} />
                    {:else if !favoriteRepos.has(item.sub) && starOutlineIcon}
                      <Icon icon={starOutlineIcon} size={15} />
                    {:else}
                      ★
                    {/if}
                  </button>
                {/snippet}
              </Hint>
            </li>
        {/each}
        {#if ranked.length === 0}
          <li
            class="none px-3 py-4 text-muted-foreground text-ui-base"
            role="option"
            aria-disabled="true"
            aria-selected="false"
          >
            No matches for “{query}”
          </li>
        {/if}
      </ul>
      {#if treeStatus}<div role="status" class="px-4 pb-2 text-ui-meta text-muted-foreground">{treeStatus}</div>{/if}
      <footer class="hint px-4 pt-2 pb-3 border-t border-border text-muted-foreground text-ui-micro">↑↓ navigate · ↵ open · esc close · cmd/ctrl+Shift+K toggle</footer>
    </div>
  </div>
{/if}
