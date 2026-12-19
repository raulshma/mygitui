<script lang="ts">
  /**
   * The Overview — the standalone full-window multi-repo dashboard that
   * replaced both Agent mode and the old recents home: the zero-tabs landing
   * IS the Overview, and the header toggle (or the old recents button /
   * command) shows it over open tabs; Esc or the toggle returns to the
   * workspace.
   *
   * Layout: summary strip (totals + filter presets + actions) on top, one
   * slim card-row per library repo. The AI assistant floats app-level
   * (ADR 0012) and targets the expanded row via the floating store.
   * Rows for open tabs read
   * live tab data; everything else scans via `repo_summary` ONLY while the
   * Overview is visible (become-visible / window focus / manual Refresh).
   * Expanding a non-open row warms a real session for the Overview's
   * lifetime; leaving the Overview closes warmed sessions again.
   *
   * `children` renders after the repo list (App.svelte's remote-devices
   * section keeps living there, like the old home's).
   */
  import { onMount, untrack } from "svelte";
  import type { Snippet } from "svelte";
  import { Kbd, KbdGroup } from "$lib/components/ui/kbd/index.js";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import EmptyState from "$lib/components/layout/EmptyState.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { primaryModifierLabel } from "$lib/palette/keybinds";
  import { pickFolder, localHostProxyEnabled, isMgpTransportError } from "$lib/ipc/client";
  import { describeError } from "$lib/errors";
  import { overlayStack } from "$lib/state/overlays.svelte";
  import { hideRecentRepos, openTab, tabStore } from "$lib/stores/tabs.svelte";
  import { retainClock } from "$lib/stores/clock.svelte";
  import { forgeStore } from "$lib/stores/forge.svelte";
  import { isGithubAnyFeatureEnabled } from "$lib/state/githubGate";
  import { toast } from "$lib/toast";
  import ThemeToggle from "$lib/components/ThemeToggle.svelte";
  import UpdateChip from "$lib/components/UpdateChip.svelte";
  import AiHealthChip from "$lib/components/ai/AiHealthChip.svelte";
  import { statusBanner } from "$lib/components/forge/forgeModel";
  import { overviewData } from "./overviewData.svelte";
  import { overviewStore } from "./overviewStore.svelte";
  import { defaultExpanded, refreshedAgo, repoName, type OverviewRowData } from "./overviewModel";
  import OverviewStrip from "./OverviewStrip.svelte";
  import OverviewBatchBar, { type ActiveBatchState } from "./OverviewBatchBar.svelte";
  import OverviewSortHeader from "./OverviewSortHeader.svelte";
  import OverviewRow from "./OverviewRow.svelte";
  import { floatingAssistant } from "$lib/components/ai/floatingAssistantStore.svelte";
  import OverviewToggle from "./OverviewToggle.svelte";
  import MachineFilesToggle from "$lib/components/machines/MachineFilesToggle.svelte";
  import CommandPaletteButton from "$lib/components/layout/CommandPaletteButton.svelte";
  import {
    runBatchAction,
    specLabel,
    type BatchActionSpec,
    type BatchItemResult,
    type BatchItemStatus,
    type BatchRunHandle,
    type BatchTarget,
  } from "./overviewBatch";
  import AlignmentWizard from "./AlignmentWizard.svelte";
  import { remoteDevices } from "$lib/stores/remoteDevices.svelte";
  import {
    alignmentGroupsFromRows,
    type AlignmentGroupInput,
    type AlignmentMode,
  } from "./checkoutAlignment";

  let {
    onOpenSettings,
    onClone,
    onPickFolder,
    children,
  }: {
    onOpenSettings?: () => void;
    /** Opens the clone dialog (App-owned); omitted hides the action. */
    onClone?: () => void;
    /**
     * Folder-picker seam (App-owned): the browser bundle has no
     * native picker, so App supplies its Host-path dialog promise
     * here. Defaults to the native Tauri picker (`pickFolder`).
     */
    onPickFolder?: () => Promise<string | null>;
    children?: Snippet;
  } = $props();

  const iconBrand = $derived(appIcon("account-tree")!);
  const iconSettings = $derived(appIcon("tune")!);
  const iconClone = $derived(appIcon("download")!);
  const iconBack = $derived(appIcon("arrow-back-rounded")!);

  let now = $state(Date.now());
  // Lightweight stamp ticker — only runs while this view is mounted, and
  // skips its write while the window is hidden (labels catch up within
  // one tick of becoming visible again).
  $effect(() => {
    return retainClock(5_000, (t) => {
      now = t;
    });
  });

  const tabsOpen = $derived(tabStore.tabs.length > 0);
  const rows = $derived(overviewData.rows);
  const visible = $derived(
    overviewData.visibleRows(overviewStore.filter, overviewStore.sort, overviewStore.sortDir),
  );
  const totals = $derived(overviewData.totals());
  const banner = $derived(statusBanner(forgeStore.statusFor()));
  const refreshedLabel = $derived(
    refreshedAgo(overviewData.lastRefreshAt, now),
  );

  // Expansion: rows start collapsed by default (the header already shows file
  // change counts); clicking a repo header toggles its file list and diff.
  let overrides = $state<Record<string, boolean>>({});

  function isExpanded(row: OverviewRowData): boolean {
    return overrides[row.root] ?? defaultExpanded(row);
  }

  // Batch selection + active run state
  let selectedRoots = $state<Record<string, boolean>>({});
  let activeRun = $state<ActiveBatchState | null>(null);
  let activeHandle: BatchRunHandle | null = null;

  const selectableVisible = $derived(visible.filter((row) => !row.missing));
  const selectedVisible = $derived(
    selectableVisible.filter((row) => Boolean(selectedRoots[row.root])),
  );
  const batchStatusByRoot = $derived.by(() => {
    const map = new Map<string, BatchItemStatus>();
    if (!activeRun) return map;
    for (const item of activeRun.items) {
      map.set(item.root, item.status);
    }
    return map;
  });

  function onSelectRow(root: string, selected: boolean): void {
    selectedRoots = { ...selectedRoots, [root]: selected };
  }

  function onToggleSelectAll(): void {
    if (selectedVisible.length === selectableVisible.length && selectableVisible.length > 0) {
      const next = { ...selectedRoots };
      for (const row of selectableVisible) delete next[row.root];
      selectedRoots = next;
      return;
    }
    const next = { ...selectedRoots };
    for (const row of selectableVisible) next[row.root] = true;
    selectedRoots = next;
  }

  function onClearSelection(): void {
    selectedRoots = {};
  }

  function startBatchAction(spec: BatchActionSpec): void {
    if (activeRun?.running) return;
    const chosen = selectedVisible.length > 0 ? selectedVisible : selectableVisible;
    if (chosen.length === 0) return;

    const targets: BatchTarget[] = chosen.map((row) => ({
      root: row.root,
      name: row.name,
      repoId: row.repoId,
      branch: row.branch,
      ahead: row.ahead,
      behind: row.behind,
    }));

    const itemsByRoot = new Map<string, BatchItemResult>();
    activeRun = { spec, running: true, items: [] };

    const handle = runBatchAction(targets, spec, {
      onItemUpdate(item) {
        itemsByRoot.set(item.root, item);
        const ordered = targets
          .map((t) => itemsByRoot.get(t.root))
          .filter((entry): entry is BatchItemResult => entry !== undefined);
        if (activeRun) {
          activeRun = { ...activeRun, items: ordered };
        }
      },
      onRepoSettled(root) {
        return overviewData.refreshRow(root);
      },
    });
    activeHandle = handle;

    void handle.promise.then((summary) => {
      if (activeHandle === handle) activeHandle = null;
      if (activeRun) activeRun = { ...activeRun, running: false };
      const parts: string[] = [];
      if (summary.succeeded > 0) parts.push(`${summary.succeeded} ok`);
      if (summary.skipped > 0) parts.push(`${summary.skipped} skipped`);
      if (summary.failed > 0) parts.push(`${summary.failed} failed`);
      if (summary.cancelled > 0) parts.push(`${summary.cancelled} cancelled`);
      toast(`${specLabel(spec)}: ${parts.join(", ") || "done"}`, {
        kind: summary.failed > 0 ? "error" : "success",
      });
    });
  }

  function cancelBatchAction(): void {
    activeHandle?.cancel();
  }

  // Multi-Checkout operations wizard (ADR 0013): explicit selection only —
  // the batch bar guards the empty-selection case with a toast.
  let alignmentWizardOpen = $state(false);
  let alignmentRequest = $state<{
    mode: AlignmentMode;
    groups: AlignmentGroupInput[];
    sources: Record<string, string>;
  } | null>(null);
  const cloneHosts = $derived([
    { kind: "local" as const, id: "", label: "this machine" },
    ...overviewData.hosts.map((h) => ({
      kind: "host" as const,
      id: h.host_id,
      label: h.display_name || h.host_id,
    })),
    ...remoteDevices.devices.map((d) => ({
      kind: "device" as const,
      id: d.profile.id,
      label: d.profile.name.trim() !== "" ? d.profile.name : d.profile.host,
    })),
  ]);

  function openMultiCheckout(mode: AlignmentMode): void {
    if (selectedVisible.length === 0) return;
    alignmentRequest = {
      mode,
      groups: alignmentGroupsFromRows(selectedVisible),
      sources: {},
    };
    alignmentWizardOpen = true;
  }

  function openAlignToCheckout(rowRoot: string, sourceRoot: string): void {
    const row = overviewData.rowFor(rowRoot);
    if (!row) return;
    const groups = alignmentGroupsFromRows([row]);
    const groupId = groups[0]!.groupId;
    alignmentRequest = {
      mode: "align-source",
      groups,
      sources: { [groupId]: sourceRoot },
    };
    alignmentWizardOpen = true;
  }

  function dismissBatchRun(): void {
    if (activeRun?.running) return;
    activeRun = null;
  }

  /** The floating-assistant target: the (first) expanded row in display
   *  order — sorted + filtered, so it never targets a row the user can't
   *  see. Published to the floating store (rows without a repoId — not
   *  open/warmed — publish no target, and the host falls back to the
   *  last workspace repo). */
  const chatTarget = $derived(visible.find((row) => isExpanded(row)) ?? null);
  $effect(() => {
    const row = chatTarget;
    floatingAssistant.setOverviewTarget(
      row?.repoId ? { repoId: row.repoId, root: row.root, name: row.name } : null,
    );
  });

  function onToggleRow(root: string): void {
    const row = overviewData.rowFor(root);
    if (!row) return;
    const next = !isExpanded(row);
    overrides = { ...overrides, [root]: next };
    if (next) {
      if (!row.open && !overviewData.warmer.isWarmed(root)) {
        // Expanding a non-open repo warms a real session (watcher + gh lane)
        // for the Overview's lifetime.
        void overviewData.warmRow(root);
      } else if (row.repoId) {
        void overviewData.refreshForgeRow(root, row.repoId);
      }
    }
  }

  function exitOverview(): void {
    overviewStore.disable();
    hideRecentRepos();
  }

  function onKeydown(event: KeyboardEvent): void {
    if (event.key !== "Escape") return;
    // The workspace must exist to return to it (the zero-tabs landing has
    // no tabs, so Esc there is inert — like the old home).
    if (!tabsOpen) return;
    // An open overlay (palette, menus, dialogs) owns Escape first.
    if (overlayStack.top !== null) return;
    event.preventDefault();
    exitOverview();
  }

  async function openRepo(root: string): Promise<void> {
    // Open FIRST, exit after: leaving the Overview up front unmounted it
    // (deactivate → warmer closeExcept against tabs that did not yet
    // include the target root) and flashed the still-old workspace while
    // the (possibly cross-Host) open was in flight. `openTab` activates
    // the tab and leaves the Overview itself; the explicit exit after
    // covers paths that resolve without activation, and on failure the
    // user stays on the Overview with the toast instead of a vanished list.
    try {
      await openTab(root);
      exitOverview();
    } catch (err) {
      // Surface the cause: a bare "Failed to open" hides daemon-routing
      // failures (stopped/stale Local Host daemon) behind a dead end.
      const reason = describeError(err);
      const daemonHint =
        localHostProxyEnabled() &&
        (isMgpTransportError(err) ||
          /handshake|capability_missing|connection closed|connection dropped/i.test(reason))
          ? " — the Local Host daemon may be stopped or stale; restart it from the Hosts section below"
          : "";
      toast(`Failed to open ${repoName(root)}: ${reason}${daemonHint}`, { kind: "error" });
      console.warn("[overview] open failed:", err);
    }
  }

  function removeRow(root: string): void {
    overviewData.removeFromLibrary(root);
    toast(`Removed ${repoName(root)} from the library`);
  }

  async function addFolder(): Promise<void> {
    const path = await (onPickFolder ?? pickFolder)();
    if (!path) return;
    const ok = await overviewData.addFolder(path);
    if (ok) {
      toast(`Added ${repoName(path)} to the library`, { kind: "success" });
    } else {
      toast(`${repoName(path)} is not a git repository — not added`, {
        kind: "error",
      });
    }
  }

  // Device connect/disconnect flips member `online` facts (badges and
  // the alignment wizard's probe gating) without any repo-change event;
  // re-sync rows when a status changes so a just-connected Device is
  // probeable immediately (QA-ALIGN-14). Only the signature read is
  // tracked; sync itself runs untracked to avoid effect loops.
  $effect(() => {
    const signature = remoteDevices.devices
      .map((d) => `${d.profile.id}:${d.status}`)
      .join(",");
    void signature;
    untrack(() => overviewData.sync());
  });

  onMount(() => {
    const cleanups: Array<() => void> = [];

    // Become-visible refresh + focus refresh (the scan tiers), and the
    // warmed-session teardown on the way out.
    void overviewData.activate();
    cleanups.push(() => {
      activeHandle?.cancel();
      activeHandle = null;
      void overviewData.deactivate();
      floatingAssistant.setOverviewTarget(null);
    });

    // One coalesced entry for both signals: an alt-tab back fires
    // `focus` AND `visibilitychange`, and two back-to-back full
    // refreshes (tab-status swap + rescan) landed simultaneously —
    // a double churn wave on every return to the window. A 1s guard
    // collapses the pair (and any focus flapping) into one refresh.
    let lastRefreshAt = 0;
    const queueRefresh = (): void => {
      const now = Date.now();
      if (now - lastRefreshAt < 1000) return;
      lastRefreshAt = now;
      void overviewData.refresh();
    };
    const onFocus = (): void => {
      queueRefresh();
    };
    const onVisibility = (): void => {
      if (document.visibilityState === "visible") queueRefresh();
    };
    window.addEventListener("focus", onFocus);
    document.addEventListener("visibilitychange", onVisibility);
    cleanups.push(() => {
      window.removeEventListener("focus", onFocus);
      document.removeEventListener("visibilitychange", onVisibility);
    });

    // The strip's gh banner: one probe per Overview session (the same
    // forgeStore cache the workspace chips use). Skipped while GitHub is
    // turned off — the banner would be a lie and the probe spawns gh.
    if (isGithubAnyFeatureEnabled() && forgeStore.statusFor() === null) {
      void forgeStore.ensureStatus();
    }

    return () => {
      for (const unlisten of cleanups) unlisten();
    };
  });
</script>

<svelte:window onkeydown={onKeydown} />

<!-- Short viewports (phones): the stats header is taller than the
     remaining space, which would squeeze the list scrollport to a
     ~95px strip and strand everything below it (library, devices,
     Hosts pairing) — device-verified on a POCO. Under 900px tall
     the whole Overview scrolls as one column instead. -->
<div class="overview flex h-full min-h-0 min-w-0 flex-1 flex-col overflow-hidden bg-background text-foreground [@media(max-height:900px)]:overflow-y-auto">
  {#if !tabsOpen}
    <!-- Zero-tabs landing header: the old home's utilities (the tabs-open
         variant keeps them in the title bar's trailing cluster). -->
    <header
      class="overview-brand flex flex-none items-center gap-2.5 border-b border-border bg-card px-4 py-2"
    >
      <span class="brand-mark grid size-7 flex-none place-items-center rounded-md bg-primary/10 text-primary-ink" aria-hidden="true">
        <Icon icon={iconBrand} size={16} />
      </span>
      <span class="min-w-0 flex-1 truncate text-sm font-semibold tracking-[-0.01em]">mygitui</span>
      <span class="flex flex-none items-center gap-1.5">
        <UpdateChip compact />
        <AiHealthChip compact />
        <CommandPaletteButton />
        <OverviewToggle />
        <MachineFilesToggle />
        {#if onOpenSettings}
          <Hint label="Settings (Ctrl+,)">
            {#snippet child({ props })}
              <Button
                {...props}
                variant="ghost"
                size="icon-sm"
                type="button"
                aria-label="Open settings"
                onclick={onOpenSettings}
              >
                <Icon icon={iconSettings} size={15} />
              </Button>
            {/snippet}
          </Hint>
        {/if}
        <ThemeToggle />
      </span>
    </header>
  {/if}

  <OverviewStrip
    {totals}
    filter={overviewStore.filter}
    {banner}
    refreshing={overviewData.scanning}
    {refreshedLabel}
    onFilter={(filter) => overviewStore.setFilter(filter)}
    onRefresh={() => void overviewData.refresh()}
    onAddFolder={() => void addFolder()}
  />

  <div class="flex min-h-0 min-w-0 flex-1 [@media(max-height:900px)]:flex-none">
    <div class="overview-scroll min-h-0 min-w-0 flex-1 overflow-y-auto [@media(max-height:900px)]:overflow-visible">
      {#if tabsOpen}
        <div class="flex flex-none items-center px-4 pt-2">
          <button
            class="back-btn inline-flex cursor-pointer items-center gap-1.5 rounded-md border border-border/60 bg-muted/30 px-2.5 py-1 text-ui-meta font-medium text-muted-foreground hover:bg-[color:var(--app-hover)] hover:text-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary transition-colors"
            type="button"
            onclick={exitOverview}
          >
            <Icon icon={iconBack} size={13} />
            Back to {tabStore.active?.name ?? "workspace"}
          </button>
        </div>
      {/if}

      {#if visible.length === 0 && rows.length === 0}
        <div class="flex h-full items-center justify-center p-6">
          <EmptyState
            icon={appIcon("folder-code")!}
            title="No repositories in the library"
            hint="Add a folder on disk, clone a remote, or drag a folder onto this window — open tabs and favorites join the library automatically."
          >
            <Button variant="secondary" size="sm" type="button" onclick={() => void addFolder()}>
              Add folder…
            </Button>
            {#if onClone}
              <Button variant="ghost" size="sm" type="button" onclick={onClone}>
                Clone repository…
              </Button>
            {/if}
          </EmptyState>
        </div>
      {:else if visible.length === 0}
        <div class="flex h-full items-center justify-center p-6">
          <EmptyState
            icon={appIcon("filter-list-off")!}
            title="No repositories match this filter"
            hint="Switch the filter preset off to see the whole library again."
          />
        </div>
      {:else}
        <OverviewBatchBar
          selectableCount={selectableVisible.length}
          selectedCount={selectedVisible.length}
          {activeRun}
          onToggleSelectAll={onToggleSelectAll}
          onClearSelection={onClearSelection}
          onRunAction={startBatchAction}
          onCancelRun={cancelBatchAction}
          onDismissRun={dismissBatchRun}
          onOpenMultiCheckout={openMultiCheckout}
        />
        <OverviewSortHeader
          sort={overviewStore.sort}
          sortDir={overviewStore.sortDir}
          onSort={(id) => overviewStore.setSort(id)}
        />
        <ul
          class="overview-list m-0 flex list-none flex-col gap-2 p-0 px-4 py-3"
          aria-label="Repositories"
        >
          {#each visible as row (row.root)}
            <li class="min-w-0">
              <OverviewRow
                {row}
                expanded={isExpanded(row)}
                selectable
                selected={Boolean(selectedRoots[row.root])}
                batchStatus={batchStatusByRoot.get(row.root) ?? null}
                {now}
                onToggle={onToggleRow}
                onOpen={(root) => void openRepo(root)}
                onRemove={removeRow}
                onSelectChange={onSelectRow}
                onAlignToCheckout={(sourceRoot) => openAlignToCheckout(row.root, sourceRoot)}
              />
            </li>
          {/each}
        </ul>
      {/if}

      {#if children}
        <div class="overview-children border-t border-border px-5 py-4">
          {@render children()}
        </div>
      {/if}
    </div>
  </div>

  {#if alignmentRequest}
    <AlignmentWizard
      bind:open={alignmentWizardOpen}
      mode={alignmentRequest.mode}
      groups={alignmentRequest.groups}
      initialSourceByGroup={alignmentRequest.sources}
      {cloneHosts}
      onSettledRoot={(root) => void overviewData.refreshRow(root)}
    />
  {/if}

  {#if !tabsOpen}
    <footer
      class="overview-foot flex flex-none items-center gap-5 border-t border-border bg-muted/80 px-5 py-[0.65rem] text-ui-micro text-muted-foreground"
    >
      <span class="hint inline-flex items-center gap-1.5">
        <KbdGroup><Kbd>{primaryModifierLabel()}</Kbd><Kbd>K</Kbd></KbdGroup>
        <span class="ml-0.5">command palette</span>
      </span>
      <span class="hint inline-flex items-center gap-1.5">
        <KbdGroup><Kbd>{primaryModifierLabel()}</Kbd><Kbd>Shift</Kbd><Kbd>K</Kbd></KbdGroup>
        <span class="ml-0.5">quick switcher</span>
      </span>
      <span class="foot-note ml-auto opacity-85">Tip: drop a folder here to add it to the library</span>
    </footer>
  {/if}
</div>
