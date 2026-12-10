<script lang="ts">
  /**
   * DiffToolbar — the ONE diff control row (plan §7.4): segmented
   * Split|Unified mode picker, icon toggles for Wrap and Ignore-whitespace
   * (tooltip + `aria-pressed` state), the file/add/delete stats cluster,
   * and an OverflowMenu for secondary commands (copy diff, open in editor)
   * plus the low-frequency whitespace/highlight toggles that used to be
   * dedicated buttons.
   *
   * Stateless by design: the owner (DiffViewer) holds `mode`/`wrap` —
   * including the narrow-container auto-defaults (plan §7.5) — and owns the
   * persistence via the callbacks. The whitespace/word-highlight toggles
   * are the ONE exception: they live in the shared reactive `diffPrefs`
   * store (persisted there), which every surface and the streaming parents
   * read, so the toolbar can flip them directly with the same setters the
   * old inline toolbar used.
   *
   * Grammar keeps the previous DOM contract: buttons keep the exact
   * accessible names the toolbar always had ("Split", "Unified",
   * "Wrap long lines", "Ignore whitespace"), `aria-pressed` on toggles, and
   * the segmented group's `aria-label="Diff layout"` — e2e and palette
   * tests target them by name.
   */
  import type { DiffMode } from "./rowModel";
  import {
    ALL_CONTEXT_LINES,
    diffPrefs,
    setContextLines,
    setHideWs,
    setIgnoreWs,
    setWordHighlights,
    setWsMode,
    WHITESPACE_MODES,
    WHITESPACE_MODE_LABELS,
    type WhitespaceMode,
  } from "$lib/diff/diffPrefs.svelte";
  import { emitUiEvent } from "$lib/palette/events";
  import { Toggle } from "$lib/components/ui/toggle/index.js";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import OverflowMenu from "$lib/components/layout/OverflowMenu.svelte";
  import * as DropdownMenu from "$lib/components/ui/dropdown-menu/index.js";
  import * as Popover from "$lib/components/ui/popover/index.js";

  let {
    mode,
    wrap,
    fileCount,
    additions,
    deletions,
    onModeChange,
    onWrapChange,
    onCopyDiff = undefined,
    onOpenInEditor = undefined,
    files = undefined,
    onRevealFile = undefined,
    collapsedCount = 0,
    onExpandAll = undefined,
    onCollapseAll = undefined,
    onStageAllHunks = undefined,
    stageAllLabel = "Stage all hunks",
  }: {
    /** Effective layout mode (owner applies narrow-container defaults). */
    mode: DiffMode;
    /** Effective wrap state (owner applies narrow-container defaults). */
    wrap: boolean;
    fileCount: number;
    additions: number;
    deletions: number;
    onModeChange: (mode: DiffMode) => void;
    onWrapChange: (wrap: boolean) => void;
    /** Overflow "Copy diff" — the whole patch text. Hidden when absent. */
    onCopyDiff?: () => void;
    /** Overflow "Open in editor" — only for surfaces that can edit. */
    onOpenInEditor?: () => void;
    /**
     * Task 1.11 file picker: the files actually rendered in the diff
     * (path + +/- totals). The picker is hidden without a list or without
     * `onRevealFile` (the owner's reveal/scroll callback).
     */
    files?: readonly { path: string; additions: number; deletions: number }[];
    /** Jump-to-file callback (owner scrolls to the file's header row). */
    onRevealFile?: (path: string) => void;
    /** How many rendered files are currently collapsed (expand/collapse-all pressed state). */
    collapsedCount?: number;
    /** Expand every file (task 1.11). */
    onExpandAll?: () => void;
    /** Collapse every file (task 1.11). */
    onCollapseAll?: () => void;
    /** Stage/unstage EVERY hunk of EVERY file in one call (task 1.10). */
    onStageAllHunks?: () => void;
    /** Overflow label for the all-hunks action ("Unstage all hunks" in unstage mode). */
    stageAllLabel?: string;
  } = $props();

  const iconSplit = $derived(appIcon("compare-arrows")!);
  const iconUnified = $derived(appIcon("description")!);
  const iconWrap = $derived(appIcon("wrap-text")!);
  const iconWs = $derived(appIcon("difference")!);

  /** Hunk-context presets offered by the stepper (task 1.8, all-context per review). */
  const CONTEXT_PRESETS: readonly { value: number; label: string }[] = [
    { value: 3, label: "3" },
    { value: 5, label: "5" },
    { value: 10, label: "10" },
    { value: ALL_CONTEXT_LINES, label: "All" },
  ];

  /**
   * Backend-affecting pref edits (whitespace mode, context) re-run the
   * streaming parents' diff queries: emit the generalized event (RepoView
   * re-streams on it; CommitDetail/PopoutDiff react via their effects).
   * The legacy `diff-ignore-ws-changed` still fires alongside ws edits so
   * any older listener keeps working.
   */
  function emitPrefsChanged(alsoLegacyWs: boolean): void {
    emitUiEvent("diff-prefs-changed", {
      wsMode: diffPrefs.wsMode,
      contextLines: diffPrefs.contextLines,
    });
    if (alsoLegacyWs) {
      emitUiEvent("diff-ignore-ws-changed", { ignore: diffPrefs.ignoreWs });
    }
  }

  function changeWsMode(mode: WhitespaceMode): void {
    setWsMode(mode);
    emitPrefsChanged(true);
  }

  function changeContextLines(lines: number): void {
    setContextLines(lines);
    emitPrefsChanged(false);
  }

  // -- task 1.11: file picker + expand/collapse all ---------------------------

  const iconFiles = $derived(appIcon("folder-open")!);
  const iconExpandAll = $derived(appIcon("expand-all")!);
  const iconCollapseAll = $derived(appIcon("collapse-all")!);

  /** Picker shows a filter input only past this many files. */
  const PICKER_FILTER_THRESHOLD = 20;

  let pickerOpen = $state(false);
  let pickerFilter = $state("");

  const pickerFiles = $derived(files ?? []);
  const pickerFiltered = $derived.by(() => {
    const needle = pickerFilter.trim().toLowerCase();
    if (needle === "") return pickerFiles;
    return pickerFiles.filter((f) => f.path.toLowerCase().includes(needle));
  });
  const showPickerFilter = $derived(pickerFiles.length > PICKER_FILTER_THRESHOLD);

  /** Expand-all reads pressed when nothing is collapsed; collapse-all when everything is. */
  const expandAllPressed = $derived(fileCount > 0 && collapsedCount === 0);
  const collapseAllPressed = $derived(fileCount > 0 && collapsedCount >= fileCount);

  function revealPicked(path: string): void {
    onRevealFile?.(path);
    pickerOpen = false;
  }
</script>

<div
  class="toolbar @container flex min-h-7 shrink-0 items-center gap-1 border-b border-[var(--diff-divider)] bg-card px-2 py-0.5"
  role="toolbar"
  aria-label="Diff controls"
>
  <div class="segmented inline-flex shrink-0 overflow-hidden rounded border border-border" role="group" aria-label="Diff layout">
    <Hint label="Show old and new side by side">
      {#snippet child({ props })}
        <Toggle
          {...props}
          class="size-7 rounded-none border-0 p-0 text-muted-foreground aria-pressed:bg-accent aria-pressed:text-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary focus-visible:ring-0"
          pressed={mode === "split"}
          onPressedChange={(next) => next && onModeChange("split")}
          aria-label="Split"
        ><Icon icon={iconSplit} size={15} /></Toggle>
      {/snippet}
    </Hint>
    <Hint label="Show old and new in one column">
      {#snippet child({ props })}
        <Toggle
          {...props}
          class="size-7 rounded-none border-0 border-l border-l-border p-0 text-muted-foreground aria-pressed:bg-accent aria-pressed:text-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary focus-visible:ring-0"
          pressed={mode === "unified"}
          onPressedChange={(next) => next && onModeChange("unified")}
          aria-label="Unified"
        ><Icon icon={iconUnified} size={15} /></Toggle>
      {/snippet}
    </Hint>
  </div>
  <!-- Option, not a mode: sits outside the Split/Unified group so the two
       clusters don't read as one four-way switch. -->
  <Hint
    label={wrap
      ? "Long lines wrap — click to scroll instead"
      : "Long lines scroll — click to wrap"}
  >
    {#snippet child({ props })}
      <Toggle
        {...props}
        class="ml-1 size-7 shrink-0 rounded border border-border p-0 text-muted-foreground aria-pressed:bg-accent aria-pressed:text-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary focus-visible:ring-0"
        pressed={wrap}
        onPressedChange={onWrapChange}
        aria-label="Wrap long lines"
      ><Icon icon={iconWrap} size={15} /></Toggle>
    {/snippet}
  </Hint>
  {#if files && files.length > 0 && onRevealFile}
    <!-- Task 1.11 file picker: jump list over the rendered files. The
         filter input appears only past 20 files (local substring state);
         selecting closes the popover and the owner scrolls to the file. -->
    <Popover.Root
      bind:open={pickerOpen}
      onOpenChange={(open) => {
        if (!open) pickerFilter = "";
      }}
    >
      <Hint label="Jump to file" eager>
        {#snippet child({ props })}
          <Popover.Trigger
            {...props}
            class="ml-1 inline-flex size-7 shrink-0 cursor-pointer items-center justify-center rounded border border-border bg-transparent p-0 text-muted-foreground hover:bg-accent hover:text-accent-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
            aria-label="Jump to file"
          ><Icon icon={iconFiles} size={15} /></Popover.Trigger>
        {/snippet}
      </Hint>
      <Popover.Content align="start" class="w-80 max-w-[calc(100vw-2rem)] p-1.5">
        {#if showPickerFilter}
          <input
            type="text"
            class="mb-1.5 h-7 w-full rounded border border-border bg-background px-2 text-ui-meta outline-none placeholder:text-muted-foreground/70 focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
            placeholder="Filter files…"
            aria-label="Filter files"
            bind:value={pickerFilter}
          />
        {/if}
        <div class="max-h-80 overflow-y-auto" role="listbox" aria-label="Files in diff">
          {#each pickerFiltered as file (file.path)}
            <button
              type="button"
              role="option"
              aria-selected="false"
              class="flex w-full cursor-pointer items-center gap-2 rounded-sm border-0 bg-transparent px-2 py-1 text-left font-mono text-ui-meta text-foreground hover:bg-accent focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
              onclick={() => revealPicked(file.path)}
            >
              <span class="min-w-0 flex-1 overflow-hidden text-ellipsis whitespace-nowrap">{file.path}</span>
              <span class="shrink-0 tabular-nums">
                <span class="text-[var(--app-added)]">+{file.additions}</span>
                <span class="text-[var(--app-deleted)]">−{file.deletions}</span>
              </span>
            </button>
          {:else}
            <div class="px-2 py-1.5 text-ui-meta text-muted-foreground">No files match</div>
          {/each}
        </div>
      </Popover.Content>
    </Popover.Root>
  {/if}
  {#if onExpandAll}
    <Hint label="Expand all files">
      {#snippet child({ props })}
        <Toggle
          {...props}
          class="ml-1 size-7 shrink-0 rounded border border-border p-0 text-muted-foreground aria-pressed:bg-accent aria-pressed:text-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary focus-visible:ring-0"
          pressed={expandAllPressed}
          onPressedChange={(next) => next && onExpandAll?.()}
          aria-label="Expand all files"
        ><Icon icon={iconExpandAll} size={15} /></Toggle>
      {/snippet}
    </Hint>
  {/if}
  {#if onCollapseAll}
    <Hint label="Collapse all files">
      {#snippet child({ props })}
        <Toggle
          {...props}
          class="size-7 shrink-0 rounded border border-border p-0 text-muted-foreground aria-pressed:bg-accent aria-pressed:text-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary focus-visible:ring-0"
          pressed={collapseAllPressed}
          onPressedChange={(next) => next && onCollapseAll?.()}
          aria-label="Collapse all files"
        ><Icon icon={iconCollapseAll} size={15} /></Toggle>
      {/snippet}
    </Hint>
  {/if}
  <!-- Whitespace + word-highlight preferences (persisted globally in
       diffPrefs; the ws toggle re-queries the diff, the word toggle gates
       DiffRow's word-level spans). -->
  <Hint label="Ignore whitespace-only changes (re-queries the diff)">
    {#snippet child({ props })}
      <Toggle
        {...props}
        class="size-7 shrink-0 rounded border border-border p-0 text-muted-foreground aria-pressed:bg-accent aria-pressed:text-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary focus-visible:ring-0"
        pressed={diffPrefs.ignoreWs}
        onPressedChange={() => {
          const next = !diffPrefs.ignoreWs;
          setIgnoreWs(next);
          // Streaming parents re-run their diff query on these events (the
          // store alone doesn't notify them) — same contract as before,
          // generalized to the mode/context prefs (tasks 1.8/1.9).
          emitPrefsChanged(true);
        }}
        aria-label="Ignore whitespace"
      ><Icon icon={iconWs} size={15} /></Toggle>
    {/snippet}
  </Hint>
  <!-- Whitespace mode (task 1.9) + hunk context (task 1.8) selects: both
       re-query the backend diff, so changes emit `diff-prefs-changed` for
       the streaming parents (see `emitPrefsChanged`). The icon toggle
       above remains the quick all/none switch. -->
  <select
    class="h-7 shrink-0 rounded border border-border bg-transparent px-1 text-ui-micro text-muted-foreground"
    aria-label="Whitespace mode"
    value={diffPrefs.wsMode}
    onchange={(e) => changeWsMode((e.currentTarget.value as WhitespaceMode) ?? "all")}
  >
    {#each WHITESPACE_MODES as wsMode (wsMode)}
      <option value={wsMode}>{WHITESPACE_MODE_LABELS[wsMode]}</option>
    {/each}
  </select>
  <select
    class="h-7 shrink-0 rounded border border-border bg-transparent px-1 text-ui-micro text-muted-foreground tabular-nums"
    aria-label="Context lines"
    value={diffPrefs.contextLines}
    onchange={(e) => changeContextLines(Number(e.currentTarget.value))}
  >
    {#each CONTEXT_PRESETS as preset (preset.value)}
      <option value={preset.value}>{preset.label}</option>
    {/each}
  </select>
  <OverflowMenu label="More diff options">
    {#snippet content()}
      {#if onCopyDiff}
        <DropdownMenu.Item class="cursor-pointer" onclick={onCopyDiff}>
          Copy diff
        </DropdownMenu.Item>
      {/if}
      {#if onOpenInEditor}
        <DropdownMenu.Item class="cursor-pointer" onclick={onOpenInEditor}>
          Open in editor
        </DropdownMenu.Item>
      {/if}
      {#if onStageAllHunks}
        <DropdownMenu.Item class="cursor-pointer" onclick={onStageAllHunks}>
          {stageAllLabel}
        </DropdownMenu.Item>
      {/if}
      {#if onCopyDiff || onOpenInEditor || onStageAllHunks}
        <DropdownMenu.Separator />
      {/if}
      <DropdownMenu.CheckboxItem
        class="cursor-pointer"
        checked={diffPrefs.hideWs}
        onCheckedChange={(next) => setHideWs(next)}
      >
        Hide whitespace changes
      </DropdownMenu.CheckboxItem>
      <DropdownMenu.CheckboxItem
        class="cursor-pointer"
        checked={diffPrefs.wordHighlights}
        onCheckedChange={(next) => setWordHighlights(next)}
      >
        Word highlights
      </DropdownMenu.CheckboxItem>
    {/snippet}
  </OverflowMenu>
  <span class="stats ml-auto flex items-center gap-ui-4 text-ui-micro text-muted-foreground tabular-nums @max-[30rem]:hidden">
    <span class="stat-files">{fileCount} {fileCount === 1 ? "file" : "files"}</span>
    <span class="stat-adds text-[var(--app-added)]">+{additions}</span>
    <span class="stat-dels text-[var(--app-deleted)]">−{deletions}</span>
  </span>
</div>
