<script lang="ts">
  /**
   * TransfersStatusChip — global file-transfer visibility in the footer:
   * a badge chip whenever any repo is copying (the FilesPanel strip only
   * shows the CURRENT repo's transfers), opening a popover with every
   * active transfer (progress + cancel) and the recent-history ring
   * (finished/cancelled/failed, with Reveal in Files where the
   * destination repo is known). Exclusivity with the other footer
   * popovers is owned by the StatusBar (bindable `open`).
   */
  import {
    fileTransferStore,
    formatTransferBytes,
    formatTransferPercent,
    type ActiveFileTransfer,
  } from "$lib/stores/fileTransfer.svelte";
  import { emitUiEvent } from "$lib/palette/events";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import { Progress } from "$lib/components/ui/progress/index.js";
  import { Button } from "$lib/components/ui/button/index.js";
  import { floating } from "$lib/components/overlay/floating";

  let { open = $bindable(false) }: { open?: boolean } = $props();

  // Events must flow even before any Files panel mounts (the chip is
  // the app-global visibility surface); `start()` is idempotent.
  fileTransferStore.start();

  const iconTransfer = $derived(appIcon("sync")!);
  const iconClose = $derived(appIcon("close")!);
  const iconRefresh = $derived(appIcon("refresh")!);

  const active = $derived(fileTransferStore.allTransfers());
  const history = $derived(fileTransferStore.history);
  const visible = $derived(active.length > 0);

  const headlinePct = $derived.by(() => {
    const pcts = active
      .map((tx) => tx.pct)
      .filter((p): p is number => p !== null);
    return pcts.length > 0 ? Math.round(pcts.reduce((a, b) => a + b, 0) / pcts.length) : null;
  });

  const chipLabel = $derived.by(() => {
    if (active.length === 0) return "";
    const noun = active.length === 1 ? "transfer" : "transfers";
    return headlinePct !== null
      ? `${active.length} ${noun} · ${headlinePct}%`
      : `${active.length} ${noun} · scanning`;
  });

  function verb(tx: ActiveFileTransfer): string {
    switch (tx.direction) {
      case "to_repo":
        return "Copying to repo";
      case "from_repo":
        return "Copying to machine";
      case "within_repo":
        return "Copying";
    }
  }

  function routeLabel(tx: ActiveFileTransfer): string {
    const from = tx.sourceLabel ?? "source";
    const to = tx.destLabel ?? "destination";
    return `${from} → ${to}`;
  }

  function historyWord(tx: ActiveFileTransfer): string {
    switch (tx.phase) {
      case "done":
        return "Done";
      case "cancelled":
        return "Cancelled";
      case "failed":
        return "Failed";
      default:
        return tx.phase;
    }
  }

  function reveal(tx: ActiveFileTransfer): void {
    const path = tx.created_paths?.[0];
    if (!path || path.startsWith("/") || path.includes("://")) return;
    emitUiEvent("files-reveal-path", { repoId: tx.repo_id, path });
    open = false;
  }

  // -- popover open/close (HostStatusChip idiom) -------------------------------

  let anchorEl = $state<HTMLElement | null>(null);
  let popEl = $state<HTMLElement | null>(null);

  function toggle(event: MouseEvent): void {
    const trigger = event.currentTarget as HTMLElement;
    if (open) {
      open = false;
      anchorEl?.focus();
    } else {
      anchorEl = trigger;
      open = true;
    }
  }

  $effect(() => {
    if (!open) return;
    const onPointerDown = (event: PointerEvent): void => {
      const t = event.target as Node | null;
      if (popEl?.contains(t) || anchorEl?.contains(t)) return;
      open = false;
    };
    const onKeyDown = (event: KeyboardEvent): void => {
      if (event.key === "Escape") {
        event.stopPropagation();
        open = false;
        anchorEl?.focus();
      }
    };
    document.addEventListener("pointerdown", onPointerDown);
    document.addEventListener("keydown", onKeyDown, true);
    return () => {
      document.removeEventListener("pointerdown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown, true);
    };
  });
</script>

{#if visible}
  <span class="sb-transfers relative inline-flex flex-none items-center">
    <Hint label={`${chipLabel} — click for details`}>
      {#snippet child({ props })}
        <button
          {...props}
          class="sb-transfers-chip inline-flex h-full flex-none items-center gap-ui-2 rounded-full px-ui-2 tabular-nums transition-colors duration-[120ms] focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary text-muted-foreground hover:bg-accent hover:text-accent-foreground"
          type="button"
          aria-label={`${chipLabel} — click for details`}
          aria-haspopup="dialog"
          aria-expanded={open}
          onclick={toggle}
        >
          <span class="inline-flex flex-none items-center" aria-hidden="true">
            <Icon icon={iconTransfer} size={12} />
          </span>
          <span class="flex-none">{chipLabel}</span>
        </button>
      {/snippet}
    </Hint>
    {#if open}
      <div
        bind:this={popEl}
        class="sb-transfers-popover fixed z-60 flex max-h-[70vh] w-80 max-w-[calc(100vw-1rem)] flex-col gap-2 overflow-y-auto rounded-lg border border-border bg-popover p-3 text-ui-base text-popover-foreground shadow-md"
        role="dialog"
        aria-label="File transfers"
        use:floating={{ anchor: anchorEl ?? undefined, above: true, alignEnd: true, gap: 6 }}
      >
        <div class="flex items-center gap-2">
          <span class="min-w-0 flex-1 text-ui-meta font-semibold">File transfers</span>
          <button
            class="inline-flex size-5 cursor-pointer items-center justify-center rounded-sm p-0 text-muted-foreground hover:bg-accent hover:text-accent-foreground focus-visible:outline-2 focus-visible:outline-primary"
            type="button"
            aria-label="Close transfers"
            onclick={() => {
              open = false;
              anchorEl?.focus();
            }}
          >
            <Icon icon={iconClose} size={12} />
          </button>
        </div>

        {#each active as tx (tx.transfer_id)}
          <div class="flex flex-col gap-1 rounded-md border border-border/60 px-2 py-1.5">
            <div class="flex items-center gap-1.5 text-ui-meta">
              <span class="min-w-0 flex-1 truncate font-medium text-foreground" title={tx.current_file}>
                {verb(tx)} · {tx.current_file}
              </span>
              <span class="flex-none font-semibold tabular-nums">
                {tx.phase === "scanning" ? "Scanning…" : formatTransferPercent(tx.pct)}
              </span>
              <Hint label="Cancel transfer">
                {#snippet child({ props })}
                  <Button
                    {...props}
                    variant="ghost"
                    size="icon-xs"
                    type="button"
                    class="size-4 flex-none p-0 text-muted-foreground hover:text-destructive [&_svg:not([class*='size-'])]:size-3"
                    aria-label="Cancel transfer"
                    disabled={tx.cancelling}
                    onclick={() => void fileTransferStore.cancel(tx.repo_id, tx.transfer_id)}
                  >
                    <Icon icon={iconClose} size={12} />
                  </Button>
                {/snippet}
              </Hint>
            </div>
            <Progress
              value={tx.pct !== null ? Math.round(tx.pct) : 0}
              max={100}
              class="h-1.5 w-full bg-muted"
            />
            <div class="flex items-center justify-between text-ui-micro tabular-nums text-muted-foreground">
              <span>{routeLabel(tx)}</span>
              <span>
                {#if tx.total_bytes > 0}
                  {formatTransferBytes(tx.bytes_transferred)} / {formatTransferBytes(tx.total_bytes)}
                {/if}
                {#if tx.total_files > 1}
                  {tx.files_completed} / {tx.total_files} files
                {/if}
              </span>
            </div>
          </div>
        {/each}

        {#if history.length > 0}
          <div class="flex flex-col gap-1" aria-label="Recent transfers">
            <span class="text-ui-micro font-semibold tracking-[0.06em] text-muted-foreground uppercase">
              Recent
            </span>
            {#each history as tx (tx.transfer_id)}
              <div class="flex items-center gap-2 text-ui-meta">
                <span
                  class="flex-none font-medium {tx.phase === 'failed' ? 'text-destructive' : 'text-muted-foreground'}"
                >
                  {historyWord(tx)}
                </span>
                <span class="min-w-0 flex-1 truncate" title={tx.created_paths?.[0] ?? tx.current_file}>
                  {tx.current_file}
                </span>
                {#if tx.created_paths?.[0] && !tx.created_paths[0].startsWith("/") && !tx.created_paths[0].includes("://")}
                  <Button
                    variant="ghost"
                    size="xs"
                    class="flex-none"
                    onclick={() => reveal(tx)}
                  >
                    Reveal in Files
                  </Button>
                {/if}
              </div>
            {/each}
          </div>
        {/if}

        {#if active.length === 0}
          <p class="flex items-center gap-1.5 text-ui-micro text-muted-foreground">
            <Icon icon={iconRefresh} size={12} /> No transfers running.
          </p>
        {/if}
      </div>
    {/if}
  </span>
{/if}
