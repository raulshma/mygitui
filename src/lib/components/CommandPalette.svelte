<script lang="ts">
  /**
   * Command palette overlay (M4 F2) — Ctrl/Cmd+K (§12 P2: the palette is the
   * Ctrl+K surface; the quick switcher that held Ctrl+K before moved to
   * Ctrl/Cmd+Shift+K via the same engine).
   *
   * Mounted once from App.svelte; the global toggle keybinding is owned by
   * the keybind engine (`$lib/palette/keybinds.startKeybinds`, wired in
   * App.svelte), which routes "app.palette" to `togglePalette()`. This
   * component owns the overlay itself: fuzzy filtering (scorer + sections
   * live in `$lib/palette/palette.svelte`) over the command registry
   * filtered by the active-tab context, section-grouped results with a
   * "Recent" block (last 5 runs, localStorage), keyboard navigation
   * (↑/↓/Home/End/Enter/Esc) and per-command shortcut hints from the
   * effective keybind map. VS Code-style prefix modes: `>` commands
   * (default), `@` go-to (tabs, recent/favorite repositories, panel
   * jumps — dynamic entries from `allCommands()`), multi-term queries
   * match every term against title/keywords/section. Running a command
   * closes the palette; failures toast (see `runCommand`).
   *
 * Accessibility mirrors the quick switcher: a combobox input driving a
 * grouped `listbox` via `aria-activedescendant` (flat option indexes), and
 * focus returns to the pre-open trigger element when the palette closes.
 */
  import { tabStore } from "$lib/stores/tabs.svelte";
  import { overlayStack } from "$lib/state/overlays.svelte";
  import { allCommands, activeCtx } from "$lib/palette/commands";
  import {
    closePalette,
    currentRecents,
    isPaletteOpen,
    paletteSections,
    parsePaletteQuery,
    queryTerms,
    runCommand,
    shortcutHint,
    fuzzyScore,
    type RankedCommand,
  } from "$lib/palette/palette.svelte";
  import { commandIcon } from "$lib/palette/commandIcons";
  import { t } from "$lib/i18n";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { trapTab } from "$lib/components/safety/trapTab";
  import { Input } from "$lib/components/ui/input/index.js";
  import { Kbd } from "$lib/components/ui/kbd/index.js";

  const open = $derived(isPaletteOpen());
  const ctx = $derived(activeCtx());

  let query = $state("");
  let activeIndex = $state(0);
  let inputEl: HTMLInputElement | null = $state(null);
  let panelEl: HTMLElement | null = $state(null);
  /** Element focused before the palette opened; focus returns there on close. */
  let triggerEl: HTMLElement | null = null;

  type TitleRun = { text: string; hit: boolean };
  type PaletteRow =
    | { kind: "section"; key: string; name: string }
    | {
        kind: "option";
        key: string;
        entry: RankedCommand;
        index: number;
        icon: ReturnType<typeof commandIcon>;
        shortcut: string | null;
        runs: TitleRun[] | null;
      };

  /**
   * Coalesces contiguous matched / unmatched character runs in `title`.
   * Returns `null` when the query is empty or does not match the title, so
   * the template renders plain text without per-character `<span>` wrappers.
   *
   * Highlight source: a whole-query fuzzy hit when it matches the title;
   * otherwise the union of per-term substring hits (multi-term queries
   * like `stash pop` match fields the title alone only partially shows).
   */
  function titleRuns(title: string, q: string): TitleRun[] | null {
    if (q.trim() === "") return null;
    let pos = fuzzyScore(q, title)?.positions ?? [];
    if (pos.length === 0) {
      const lower = title.toLowerCase();
      const hits = new Set<number>();
      for (const term of queryTerms(q)) {
        const at = lower.indexOf(term.toLowerCase());
        if (at >= 0) {
          for (let i = at; i < at + term.length; i++) hits.add(i);
        }
      }
      pos = [...hits].sort((a, b) => a - b);
    }
    if (pos.length === 0) return null;
    const runs: TitleRun[] = [];
    let cursor = 0;
    let pi = 0;
    while (pi < pos.length) {
      const start = pos[pi]!;
      if (start > cursor) {
        runs.push({ text: title.slice(cursor, start), hit: false });
      }
      let end = start + 1;
      pi++;
      while (pi < pos.length && pos[pi] === end) {
        end++;
        pi++;
      }
      runs.push({ text: title.slice(start, end), hit: true });
      cursor = end;
    }
    if (cursor < title.length) {
      runs.push({ text: title.slice(cursor), hit: false });
    }
    return runs;
  }

  /**
   * Filtered + grouped commands flattened once into section headers and
   * option rows (with precomputed icon, shortcut hint and coalesced match
   * runs) plus the parallel flat option list for keyboard navigation.
   */
  const rendered = $derived.by(() => {
    if (!open) return { flat: [] as RankedCommand[], rows: [] as PaletteRow[] };
    // allCommands() re-merges the custom prompt library on every render, so
    // AI-settings edits surface immediately.
    const secs = paletteSections(allCommands(), ctx, query, currentRecents());
    const effectiveQuery = parsePaletteQuery(query).text;
    const flat: RankedCommand[] = [];
    const rows: PaletteRow[] = [];
    for (const section of secs) {
      if (section.commands.length === 0) continue;
      rows.push({ kind: "section", key: `sec:${section.name}`, name: section.name });
      for (const entry of section.commands) {
        const index = flat.length;
        flat.push(entry);
        rows.push({
          kind: "option",
          key: `opt:${entry.command.id}`,
          entry,
          index,
          icon: commandIcon(entry.command),
          shortcut: shortcutHint(entry.command),
          runs: titleRuns(entry.command.title, effectiveQuery),
        });
      }
    }
    return { flat, rows };
  });
  /** Flat arrow-key navigation order (section by section). */
  const flat = $derived(rendered.flat);
  /** Flattened section headers + option rows for template rendering. */
  const rows = $derived(rendered.rows);

  // Opening resets the session, remembers the trigger and focuses the input.
  $effect(() => {
    if (open) {
      triggerEl =
        document.activeElement instanceof HTMLElement ? document.activeElement : null;
      query = "";
      activeIndex = 0;
      inputEl?.focus();
    }
  });

  // Keep the highlighted option inside the (possibly filtered) list.
  $effect(() => {
    if (activeIndex >= flat.length) {
      activeIndex = Math.max(0, flat.length - 1);
    }
  });

  function close(): void {
    query = "";
    closePalette();
    // Return focus to the trigger (keybind source element, button, …) so
    // keyboard users are not dropped at <body>. Detached triggers no-op.
    triggerEl?.focus();
    triggerEl = null;
  }

  /** Section index + flat position of an entry (listbox option ids). */
  function optionId(index: number): string {
    return `cmd-opt-${index}`;
  }

  function run(entry: RankedCommand): void {
    void runCommand(entry.command, ctx);
    close();
  }

  function onInputKeydown(event: KeyboardEvent): void {
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      const delta = event.key === "ArrowDown" ? 1 : -1;
      activeIndex = Math.min(flat.length - 1, Math.max(0, activeIndex + delta));
    } else if (event.key === "Home") {
      event.preventDefault();
      activeIndex = 0;
    } else if (event.key === "End") {
      event.preventDefault();
      activeIndex = Math.max(0, flat.length - 1);
    } else if (event.key === "Enter") {
      const entry = flat[activeIndex];
      if (entry) {
        event.preventDefault();
        run(entry);
      }
    } else if (event.key === "Escape") {
      // Registry #10: a higher overlay (context menu, modal dialog) gets
      // the Escape; the palette only closes when it is on top.
      if (!overlayStack.isTop("palette")) return;
      event.preventDefault();
      event.stopPropagation();
      close();
    }
  }

  /** Escape on the (never-focused) scrim still closes — defense in depth. */
  function onScrimKeydown(event: KeyboardEvent): void {
    if (event.key !== "Escape" || !overlayStack.isTop("palette")) return;
    event.preventDefault();
    close();
  }

  /**
   * Typed keys stay in the combobox; Tab is trapped inside the dialog;
   * Escape keeps bubbling to the scrim.
   */
  function onPanelKeydown(event: KeyboardEvent): void {
    trapTab(panelEl, event);
    if (event.key !== "Escape") event.stopPropagation();
  }
</script>

<svelte:window onkeydown={onScrimKeydown} />

{#if open}
  <div
    class="scrim fixed inset-0 z-70 flex justify-center items-start pt-[10vh] bg-black/50"
    role="presentation"
    onclick={close}
  >
    <div
      class="panel flex flex-col overflow-hidden w-[min(36rem,calc(100vw-2rem))] bg-popover text-popover-foreground rounded-xl shadow-lg"
      role="dialog"
      aria-modal="true"
      aria-label="Command palette"
      tabindex="-1"
      bind:this={panelEl}
      onclick={(event) => event.stopPropagation()}
      onkeydown={onPanelKeydown}
    >
      <Input
        class="search m-3 h-auto rounded-full border-0 bg-muted px-4 py-2.5 text-sm shadow-none ring-0 focus-visible:border-0 focus-visible:ring-2 focus-visible:ring-ring/50"
        type="text"
        role="combobox"
        aria-expanded="true"
        aria-controls="palette-list"
        aria-activedescendant={flat.length > 0 ? optionId(activeIndex) : undefined}
        aria-label="Search commands"
        aria-autocomplete="list"
        placeholder={`${
          parsePaletteQuery(query).mode === "goto" ? "@ go to: " : "> "
        }${t("palette.searchPlaceholder", {
          repo:
            tabStore.tabs.length > 0
              ? (tabStore.active?.name ?? "")
              : t("common.noRepository"),
        })} · @ toggle go-to · > commands`}
        bind:value={query}
        bind:ref={inputEl}
        onkeydown={onInputKeydown}
      />
      <ul
        id="palette-list"
        class="list list-none m-0 px-2 pb-2 max-h-[55vh] overflow-y-auto"
        role="listbox"
        aria-label="Commands"
      >
        {#each rows as row (row.key)}
          {#if row.kind === "section"}
            <li
              class="section px-3 pt-2.5 pb-1 text-ui-micro font-bold uppercase tracking-[0.08em] text-primary-ink select-none"
              role="presentation"
            >{row.name}</li>
          {:else}
            {@const i = row.index}
            {@const isActive = i === activeIndex}
            <li
              id={optionId(i)}
              class="option flex items-center gap-2 px-3 py-2 rounded-full cursor-pointer min-w-0 {isActive
                ? 'bg-accent text-accent-foreground'
                : 'text-popover-foreground'}"
              class:active={isActive}
              role="option"
              aria-selected={isActive}
              onclick={() => run(row.entry)}
              onkeydown={(event) => {
                if (event.key === "Enter") {
                  event.preventDefault();
                  run(row.entry);
                }
              }}
              onmouseenter={() => (activeIndex = i)}
            >
              {#if row.icon}
                <span
                  class="cmd-icon shrink-0 inline-flex items-center justify-center size-4 {isActive
                    ? 'text-accent-foreground'
                    : 'text-muted-foreground'}"
                  aria-hidden="true"
                >
                  <Icon icon={row.icon} size={16} />
                </span>
              {/if}
              <span class="label flex-1 min-w-0 font-medium whitespace-nowrap overflow-hidden text-ellipsis">
                {#if row.runs === null}
                  {row.entry.command.title}
                {:else}
                  {#each row.runs as run, j (j)}{#if run.hit}<span class="hl font-bold {isActive ? 'underline' : 'text-primary-ink'}">{run.text}</span>{:else}{run.text}{/if}{/each}
                {/if}
              </span>
              {#if row.shortcut !== null}
                <Kbd class="shortcut shrink-0">{row.shortcut}</Kbd>
              {/if}
            </li>
          {/if}
        {/each}
        {#if flat.length === 0}
          <li
            class="none px-3 py-4 text-muted-foreground text-ui-base"
            role="option"
            aria-disabled="true"
            aria-selected="false"
          >
            No commands match “{query}”
          </li>
        {/if}
      </ul>
      <footer class="hintbar px-4 pt-2 pb-3 border-t border-border text-muted-foreground text-ui-micro">↑↓ navigate · ↵ run · esc close · @ go to tab/repo/panel · &gt; commands</footer>
    </div>
  </div>
{/if}
