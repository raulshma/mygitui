<script lang="ts">
  /**
   * Batch actions toolbar, progress/results panel, and custom command dialog
   * for the Repository Overview.
   *
   * Lets users select any subset of repositories (or target all visible
   * non-missing repositories when none are checked) and run built-in git
   * actions (Sync, Fetch, Pull, Push, Git Prune, Git GC, Prune Worktrees,
   * Pack Refs, Commit Graph, Fsck) or custom shell commands across them.
   */
  import { Button } from "$lib/components/ui/button/index.js";
  import { Checkbox } from "$lib/components/ui/checkbox/index.js";
  import * as DropdownMenu from "$lib/components/ui/dropdown-menu/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import { Progress } from "$lib/components/ui/progress/index.js";
  import { Spinner } from "$lib/components/ui/spinner/index.js";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import DialogShell from "$lib/components/safety/DialogShell.svelte";
  import { actionsStore, type ActionDef } from "$lib/stores/actions.svelte";
  import { toast } from "$lib/toast";
  import {
    BUILTIN_BATCH_ACTIONS,
    builtinBatchAction,
    specLabel,
    type BatchActionSpec,
    type BatchItemResult,
    type BuiltinBatchActionId,
  } from "./overviewBatch";
  import {
    ALIGNMENT_MODE_LABELS,
    type AlignmentMode,
  } from "./checkoutAlignment";

  export interface ActiveBatchState {
    spec: BatchActionSpec;
    running: boolean;
    items: BatchItemResult[];
  }

  let {
    selectableCount,
    selectedCount,
    activeRun = null,
    onToggleSelectAll,
    onClearSelection,
    onRunAction,
    onCancelRun,
    onDismissRun,
    onOpenMultiCheckout = undefined,
  }: {
    /** Total non-missing visible repositories that can be acted upon. */
    selectableCount: number;
    /** Number of explicitly checked repositories (0 = actions target all selectable). */
    selectedCount: number;
    /** Currently running or most recently completed batch run (null = hidden). */
    activeRun?: ActiveBatchState | null;
    onToggleSelectAll: () => void;
    onClearSelection: () => void;
    onRunAction: (spec: BatchActionSpec) => void;
    onCancelRun: () => void;
    onDismissRun: () => void;
    /** Opens the Multi-Checkout operations wizard (ADR 0013). Unlike the
     *  verbs above it requires an explicit selection. */
    onOpenMultiCheckout?: (mode: AlignmentMode) => void;
  } = $props();

  const iconSync = $derived(appIcon("sync")!);
  const iconFetch = $derived(appIcon("cloud-download")!);
  const iconPull = $derived(appIcon("arrow-downward")!);
  const iconPush = $derived(appIcon("arrow-upward")!);
  const iconPrune = $derived(appIcon("cleaning-services")!);
  const iconTerminal = $derived(appIcon("terminal")!);
  const iconPlay = $derived(appIcon("play-arrow")!);
  const iconMore = $derived(appIcon("chevron-down")!);
  const iconCheck = $derived(appIcon("check-circle")!);
  const iconError = $derived(appIcon("error")!);
  const iconSkip = $derived(appIcon("info")!);
  const iconClose = $derived(appIcon("close")!);
  const iconDelete = $derived(appIcon("delete")!);
  const iconAdd = $derived(appIcon("add")!);
  const iconChevronRight = $derived(appIcon("chevron-right")!);
  const iconChevronDown = $derived(appIcon("chevron-down")!);

  const running = $derived(activeRun?.running ?? false);
  const targetCount = $derived(selectedCount > 0 ? selectedCount : selectableCount);
  const allSelected = $derived(selectableCount > 0 && selectedCount === selectableCount);
  const someSelected = $derived(selectedCount > 0 && selectedCount < selectableCount);
  const actionsDisabled = $derived(targetCount === 0 || running);

  const secondarySyncActions = $derived(
    BUILTIN_BATCH_ACTIONS.filter((a) => !a.primary && a.category === "sync"),
  );
  const secondaryMaintenanceActions = $derived(
    BUILTIN_BATCH_ACTIONS.filter((a) => !a.primary && a.category === "maintenance"),
  );
  const globalCustomActions = $derived(
    actionsStore.defs.filter((def) => def.scope === "global"),
  );

  // Results panel state
  let resultsCollapsed = $state(false);
  let expandedOutputs = $state<Record<string, boolean>>({});

  const runStats = $derived.by(() => {
    const items = activeRun?.items ?? [];
    let succeeded = 0;
    let skipped = 0;
    let failed = 0;
    let cancelled = 0;
    let settled = 0;
    for (const item of items) {
      if (item.status === "done") {
        succeeded += 1;
        settled += 1;
      } else if (item.status === "skipped") {
        skipped += 1;
        settled += 1;
      } else if (item.status === "failed") {
        failed += 1;
        settled += 1;
      } else if (item.status === "cancelled") {
        cancelled += 1;
        settled += 1;
      }
    }
    const pct = items.length > 0 ? Math.round((settled / items.length) * 100) : 0;
    return { total: items.length, settled, succeeded, skipped, failed, cancelled, pct };
  });

  // Custom command / action dialog state
  let customDialogOpen = $state(false);
  let customName = $state("");
  let customCommand = $state("");
  let saveAsGlobal = $state(false);

  function openCustomDialog(defaultSave: boolean): void {
    customName = "";
    customCommand = "";
    saveAsGlobal = defaultSave;
    customDialogOpen = true;
  }

  function openMultiCheckout(mode: AlignmentMode): void {
    if (selectedCount === 0) {
      toast("Select at least one repository first — Multi-Checkout operations never default to all visible rows", {
        kind: "error",
      });
      return;
    }
    onOpenMultiCheckout?.(mode);
  }

  function runBuiltin(id: BuiltinBatchActionId): void {
    const def = builtinBatchAction(id);
    resultsCollapsed = false;
    expandedOutputs = {};
    onRunAction({ kind: "builtin", id: def.id, label: def.label });
  }

  function runSavedCustom(def: ActionDef): void {
    resultsCollapsed = false;
    expandedOutputs = {};
    onRunAction({
      kind: "custom",
      id: def.id,
      name: def.name,
      command: def.command,
    });
  }

  function submitCustomDialog(): void {
    const command = customCommand.trim();
    if (!command) return;
    const label = customName.trim() || command;
    let savedId: string | undefined;
    if (saveAsGlobal) {
      const saved = actionsStore.addDef({
        name: label,
        command,
        scope: "global",
      });
      if (saved) {
        savedId = saved.id;
        toast(`Saved global custom action "${saved.name}"`, { kind: "success" });
      }
    }
    customDialogOpen = false;
    resultsCollapsed = false;
    expandedOutputs = {};
    onRunAction({ kind: "custom", id: savedId, name: label, command });
  }

  function deleteGlobalAction(def: ActionDef): void {
    actionsStore.removeDef(def.id);
    toast(`Removed custom action "${def.name}"`);
  }

  function toggleOutput(root: string): void {
    expandedOutputs = { ...expandedOutputs, [root]: !expandedOutputs[root] };
  }

  function formatDuration(ms: number | undefined): string {
    if (ms === undefined) return "";
    if (ms < 1000) return `${ms}ms`;
    return `${(ms / 1000).toFixed(1)}s`;
  }
</script>

<div
  class="batch-bar flex flex-none flex-col border-b border-border/60 bg-card/50"
  role="region"
  aria-label="Batch repository actions"
>
  <!-- Action toolbar -->
  <div class="flex flex-wrap items-center justify-between gap-2 px-4 py-1.5">
    <!-- Selection controls -->
    <div class="flex items-center gap-2">
      <label class="inline-flex cursor-pointer items-center gap-2 text-ui-meta select-none">
        <Checkbox
          checked={allSelected}
          indeterminate={someSelected}
          disabled={selectableCount === 0 || running}
          aria-label={allSelected ? "Deselect all repositories" : "Select all repositories"}
          onCheckedChange={() => onToggleSelectAll()}
        />
        <span class="text-ui-micro font-medium text-muted-foreground">
          {#if selectedCount > 0}
            <strong class="font-semibold text-foreground">{selectedCount}</strong> of {selectableCount} selected
          {:else}
            Select repos ({selectableCount})
          {/if}
        </span>
      </label>

      {#if selectedCount > 0}
        <button
          type="button"
          class="cursor-pointer rounded px-1.5 py-0.5 text-ui-micro text-muted-foreground hover:bg-accent hover:text-accent-foreground transition-colors"
          disabled={running}
          onclick={onClearSelection}
        >
          Clear
        </button>
      {:else if selectableCount > 0}
        <span class="hidden rounded-full border border-border/60 bg-muted/40 px-2 py-0.5 text-ui-micro text-muted-foreground sm:inline-flex">
          Applies to all {selectableCount} visible
        </span>
      {/if}
    </div>

    <!-- Batch action buttons -->
    <div class="flex flex-wrap items-center gap-1.5">
      <Hint label={`Sync (${targetCount} ${targetCount === 1 ? "repo" : "repos"}): fetch --prune and fast-forward pull`}>
        {#snippet child({ props })}
          <Button
            {...props}
            variant="outline"
            size="sm"
            type="button"
            class="h-7 gap-1.5 px-2.5 text-ui-micro font-medium"
            disabled={actionsDisabled}
            onclick={() => runBuiltin("sync")}
          >
            <Icon icon={iconSync} size={13} />
            <span>Sync</span>
          </Button>
        {/snippet}
      </Hint>

      <Hint label={`Fetch --prune across ${targetCount} ${targetCount === 1 ? "repo" : "repos"}`}>
        {#snippet child({ props })}
          <Button
            {...props}
            variant="ghost"
            size="sm"
            type="button"
            class="h-7 gap-1 px-2 text-ui-micro text-muted-foreground hover:text-foreground"
            disabled={actionsDisabled}
            onclick={() => runBuiltin("fetch")}
          >
            <Icon icon={iconFetch} size={13} />
            <span>Fetch</span>
          </Button>
        {/snippet}
      </Hint>

      <Hint label={`Fast-forward pull across ${targetCount} ${targetCount === 1 ? "repo" : "repos"}`}>
        {#snippet child({ props })}
          <Button
            {...props}
            variant="ghost"
            size="sm"
            type="button"
            class="h-7 gap-1 px-2 text-ui-micro text-muted-foreground hover:text-foreground"
            disabled={actionsDisabled}
            onclick={() => runBuiltin("pull")}
          >
            <Icon icon={iconPull} size={13} />
            <span>Pull</span>
          </Button>
        {/snippet}
      </Hint>

      <Hint label={`Run git prune across ${targetCount} ${targetCount === 1 ? "repo" : "repos"}`}>
        {#snippet child({ props })}
          <Button
            {...props}
            variant="ghost"
            size="sm"
            type="button"
            class="h-7 gap-1 px-2 text-ui-micro text-muted-foreground hover:text-foreground"
            disabled={actionsDisabled}
            onclick={() => runBuiltin("prune")}
          >
            <Icon icon={iconPrune} size={13} />
            <span>Prune</span>
          </Button>
        {/snippet}
      </Hint>

      <!-- Multi-Checkout operations (ADR 0013): alignment etc. across the
           sibling Checkouts of the selected Repositories. -->
      {#if onOpenMultiCheckout}
        <DropdownMenu.Root>
          <DropdownMenu.Trigger>
            {#snippet child({ props })}
              <Button
                {...props}
                variant="outline"
                size="sm"
                type="button"
                class="h-7 gap-1.5 px-2.5 text-ui-micro font-medium"
                disabled={running}
                aria-label="Multi-Checkout operations"
              >
                <span>Multi-Checkout</span>
                <Icon icon={iconMore} size={12} />
              </Button>
            {/snippet}
          </DropdownMenu.Trigger>
          <DropdownMenu.Content align="end" class="w-72">
            <DropdownMenu.Label class="text-ui-micro text-muted-foreground">
              Multi-Checkout operations ({selectedCount} selected)
            </DropdownMenu.Label>
            {#each Object.entries(ALIGNMENT_MODE_LABELS) as [modeId, label] (modeId)}
              <DropdownMenu.Item class="cursor-pointer gap-2" onclick={() => openMultiCheckout(modeId as AlignmentMode)}>
                <span class="text-ui-meta">{label}</span>
              </DropdownMenu.Item>
            {/each}
            <DropdownMenu.Separator />
            <div class="px-2 py-1 text-ui-micro text-muted-foreground">
              Probe → configure → confirm twice → Safety bundle → run with live progress and a persisted audit.
            </div>
          </DropdownMenu.Content>
        </DropdownMenu.Root>
      {/if}

      <!-- More git batch actions -->
      <DropdownMenu.Root>
        <DropdownMenu.Trigger>
          {#snippet child({ props })}
            <Button
              {...props}
              variant="ghost"
              size="sm"
              type="button"
              class="h-7 gap-1 px-2 text-ui-micro text-muted-foreground hover:text-foreground"
              disabled={actionsDisabled}
              aria-label="More git batch actions"
            >
              <span>More git</span>
              <Icon icon={iconMore} size={12} />
            </Button>
          {/snippet}
        </DropdownMenu.Trigger>
        <DropdownMenu.Content align="end" class="w-60">
          <DropdownMenu.Label class="text-ui-micro text-muted-foreground">
            Sync &amp; Remotes ({targetCount})
          </DropdownMenu.Label>
          {#each secondarySyncActions as action (action.id)}
            <DropdownMenu.Item
              class="cursor-pointer gap-2"
              onclick={() => runBuiltin(action.id)}
            >
              <Icon icon={iconPush} size={14} />
              <div class="flex min-w-0 flex-col">
                <span class="text-ui-meta">{action.label}</span>
                <span class="truncate text-ui-micro text-muted-foreground">{action.description}</span>
              </div>
            </DropdownMenu.Item>
          {/each}
          <DropdownMenu.Separator />
          <DropdownMenu.Label class="text-ui-micro text-muted-foreground">
            Maintenance ({targetCount})
          </DropdownMenu.Label>
          {#each secondaryMaintenanceActions as action (action.id)}
            <DropdownMenu.Item
              class="cursor-pointer gap-2"
              onclick={() => runBuiltin(action.id)}
            >
              <Icon icon={iconPrune} size={14} />
              <div class="flex min-w-0 flex-col">
                <span class="text-ui-meta">{action.label}</span>
                <span class="truncate text-ui-micro text-muted-foreground">{action.description}</span>
              </div>
            </DropdownMenu.Item>
          {/each}
        </DropdownMenu.Content>
      </DropdownMenu.Root>

      <!-- Custom actions dropdown -->
      <DropdownMenu.Root>
        <DropdownMenu.Trigger>
          {#snippet child({ props })}
            <Button
              {...props}
              variant="outline"
              size="sm"
              type="button"
              class="h-7 gap-1.5 px-2.5 text-ui-micro font-medium"
              disabled={actionsDisabled}
              aria-label="Custom batch actions"
            >
              <Icon icon={iconTerminal} size={13} />
              <span>Custom</span>
              <Icon icon={iconMore} size={12} />
            </Button>
          {/snippet}
        </DropdownMenu.Trigger>
        <DropdownMenu.Content align="end" class="w-64">
          {#if globalCustomActions.length > 0}
            <DropdownMenu.Label class="text-ui-micro text-muted-foreground">
              Saved global actions ({targetCount})
            </DropdownMenu.Label>
            {#each globalCustomActions as def (def.id)}
              <DropdownMenu.Item
                class="cursor-pointer gap-2"
                onclick={() => runSavedCustom(def)}
              >
                <Icon icon={iconPlay} size={13} />
                <div class="flex min-w-0 flex-1 flex-col">
                  <span class="truncate text-ui-meta font-medium">{def.name}</span>
                  <span class="truncate font-mono text-ui-micro text-muted-foreground">{def.command}</span>
                </div>
              </DropdownMenu.Item>
            {/each}
            <DropdownMenu.Separator />
          {/if}
          <DropdownMenu.Item
            class="cursor-pointer gap-2"
            onclick={() => openCustomDialog(false)}
          >
            <Icon icon={iconTerminal} size={14} />
            <span>Run custom command…</span>
          </DropdownMenu.Item>
          <DropdownMenu.Item
            class="cursor-pointer gap-2"
            onclick={() => openCustomDialog(true)}
          >
            <Icon icon={iconAdd} size={14} />
            <span>New saved custom action…</span>
          </DropdownMenu.Item>
        </DropdownMenu.Content>
      </DropdownMenu.Root>
    </div>
  </div>

  <!-- Live progress & results panel -->
  {#if activeRun}
    <div class="batch-results border-t border-border/60 bg-background/70 px-4 py-2">
      <div class="flex flex-wrap items-center justify-between gap-2">
        <button
          type="button"
          class="inline-flex cursor-pointer items-center gap-1.5 text-left text-ui-meta font-medium text-foreground"
          aria-expanded={!resultsCollapsed}
          onclick={() => (resultsCollapsed = !resultsCollapsed)}
        >
          <Icon icon={resultsCollapsed ? iconChevronRight : iconChevronDown} size={13} />
          {#if activeRun.running}
            <Spinner class="size-3.5" role="presentation" aria-hidden="true" />
          {/if}
          <span>{specLabel(activeRun.spec)}</span>
          <span class="font-mono text-ui-micro text-muted-foreground tabular-nums">
            ({runStats.settled}/{runStats.total})
          </span>
        </button>

        <div class="flex items-center gap-2 text-ui-micro">
          {#if runStats.succeeded > 0}
            <span class="inline-flex items-center gap-1 rounded-full bg-emerald-500/10 px-2 py-0.5 font-medium text-emerald-600 dark:text-emerald-400">
              {runStats.succeeded} ok
            </span>
          {/if}
          {#if runStats.skipped > 0}
            <span class="inline-flex items-center gap-1 rounded-full bg-muted px-2 py-0.5 font-medium text-muted-foreground">
              {runStats.skipped} skipped
            </span>
          {/if}
          {#if runStats.failed > 0}
            <span class="inline-flex items-center gap-1 rounded-full bg-destructive/10 px-2 py-0.5 font-medium text-destructive">
              {runStats.failed} failed
            </span>
          {/if}
          {#if runStats.cancelled > 0}
            <span class="inline-flex items-center gap-1 rounded-full bg-amber-500/10 px-2 py-0.5 font-medium text-amber-600 dark:text-amber-400">
              {runStats.cancelled} cancelled
            </span>
          {/if}

          {#if activeRun.running}
            <Button
              variant="outline"
              size="sm"
              type="button"
              class="h-6 px-2 text-ui-micro"
              onclick={onCancelRun}
            >
              Cancel
            </Button>
          {:else}
            <Button
              variant="ghost"
              size="icon-xs"
              type="button"
              class="size-6 text-muted-foreground hover:text-foreground"
              aria-label="Dismiss batch results"
              onclick={onDismissRun}
            >
              <Icon icon={iconClose} size={13} />
            </Button>
          {/if}
        </div>
      </div>

      {#if activeRun.running}
        <Progress value={runStats.pct} max={100} class="mt-1.5 h-1" />
      {/if}

      {#if !resultsCollapsed}
        <ul class="mt-2 flex max-h-56 list-none flex-col gap-1 overflow-y-auto p-0">
          {#each activeRun.items as item (item.root)}
            <li class="rounded-md border border-border/50 bg-card/80 text-ui-micro">
              <div class="flex items-center gap-2 px-2.5 py-1">
                <span class="inline-flex flex-none items-center">
                  {#if item.status === "running"}
                    <Spinner class="size-3" role="presentation" aria-hidden="true" />
                  {:else if item.status === "done"}
                    <span class="text-emerald-500"><Icon icon={iconCheck} size={13} /></span>
                  {:else if item.status === "failed"}
                    <span class="text-destructive"><Icon icon={iconError} size={13} /></span>
                  {:else}
                    <span class="text-muted-foreground"><Icon icon={iconSkip} size={13} /></span>
                  {/if}
                </span>
                <span class="flex-none font-medium text-foreground">{item.name}</span>
                <span
                  class="min-w-0 flex-1 truncate {item.status === 'failed'
                    ? 'text-destructive'
                    : 'text-muted-foreground'}"
                  title={item.message}
                >
                  {item.message}
                </span>
                {#if item.durationMs !== undefined}
                  <span class="flex-none font-mono text-muted-foreground/75 tabular-nums">
                    {formatDuration(item.durationMs)}
                  </span>
                {/if}
                {#if item.output}
                  <button
                    type="button"
                    class="flex-none cursor-pointer rounded border border-border/70 px-1.5 py-0.5 text-ui-micro text-muted-foreground hover:bg-accent hover:text-accent-foreground"
                    onclick={() => toggleOutput(item.root)}
                  >
                    {expandedOutputs[item.root] ? "Hide output" : "Output"}
                  </button>
                {/if}
              </div>
              {#if item.output && expandedOutputs[item.root]}
                <pre class="m-0 max-h-40 overflow-auto border-t border-border/50 bg-background/80 px-2.5 py-1.5 font-mono text-[11px] leading-relaxed whitespace-pre-wrap text-foreground/90">{item.output}</pre>
              {/if}
            </li>
          {/each}
        </ul>
      {/if}
    </div>
  {/if}
</div>

<!-- Custom command / global action dialog -->
<DialogShell
  bind:open={customDialogOpen}
  labelledBy="overview-custom-batch-title"
  width="30rem"
  onsubmit={submitCustomDialog}
>
  <h2 id="overview-custom-batch-title" class="sdlg-title text-base">
    Run custom command across {targetCount} {targetCount === 1 ? "repository" : "repositories"}
  </h2>
  <p class="sdlg-message text-xs">
    Runs in each repository's working directory. Output is captured per repository.
  </p>

  <div class="flex flex-col gap-3">
    <div class="flex flex-col gap-1">
      <label for="batch-custom-cmd" class="text-xs font-medium text-foreground">
        Command
      </label>
      <Input
        id="batch-custom-cmd"
        type="text"
        data-autofocus
        bind:value={customCommand}
        placeholder="e.g. git remote prune origin"
        class="font-mono text-xs"
        required
      />
    </div>

    <div class="flex flex-col gap-1">
      <label for="batch-custom-name" class="text-xs font-medium text-foreground">
        Label <span class="font-normal text-muted-foreground">(optional)</span>
      </label>
      <Input
        id="batch-custom-name"
        type="text"
        bind:value={customName}
        placeholder="e.g. Prune origin remotes"
        class="text-xs"
      />
    </div>

    <label class="inline-flex cursor-pointer items-center gap-2 text-xs text-foreground select-none">
      <Checkbox
        checked={saveAsGlobal}
        onCheckedChange={(next) => (saveAsGlobal = next === true)}
      />
      <span>Save as reusable global custom action</span>
    </label>

    {#if globalCustomActions.length > 0}
      <div class="mt-1 border-t border-border pt-2.5">
        <div class="mb-1.5 text-ui-micro font-medium uppercase tracking-wider text-muted-foreground">
          Saved global actions
        </div>
        <ul class="m-0 flex max-h-32 list-none flex-col gap-1 overflow-y-auto p-0">
          {#each globalCustomActions as def (def.id)}
            <li class="flex items-center justify-between gap-2 rounded border border-border/60 bg-muted/30 px-2 py-1 text-xs">
              <div class="min-w-0 flex-1">
                <div class="truncate font-medium text-foreground">{def.name}</div>
                <div class="truncate font-mono text-ui-micro text-muted-foreground">{def.command}</div>
              </div>
              <div class="flex flex-none items-center gap-1">
                <Button
                  variant="ghost"
                  size="icon-xs"
                  type="button"
                  aria-label={`Run ${def.name}`}
                  onclick={() => {
                    customDialogOpen = false;
                    runSavedCustom(def);
                  }}
                >
                  <Icon icon={iconPlay} size={13} />
                </Button>
                <Button
                  variant="ghost"
                  size="icon-xs"
                  type="button"
                  class="text-muted-foreground hover:text-destructive"
                  aria-label={`Delete ${def.name}`}
                  onclick={() => deleteGlobalAction(def)}
                >
                  <Icon icon={iconDelete} size={13} />
                </Button>
              </div>
            </li>
          {/each}
        </ul>
      </div>
    {/if}
  </div>

  {#snippet actions()}
    <Button
      variant="outline"
      size="sm"
      type="button"
      onclick={() => (customDialogOpen = false)}
    >
      Cancel
    </Button>
    <Button
      variant="default"
      size="sm"
      type="submit"
      disabled={customCommand.trim() === "" || targetCount === 0}
    >
      {saveAsGlobal ? "Save & Run" : "Run"} ({targetCount})
    </Button>
  {/snippet}
</DialogShell>
