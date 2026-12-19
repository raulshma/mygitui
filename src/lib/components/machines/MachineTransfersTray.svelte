<script lang="ts">
  /**
   * Machine-files transfers tray (ADR 0011, Q14/Q31/Q34): every
   * active machine transfer (route labels, current file, %, bytes,
   * files, rolling speed + ETA, pause/resume, cancel, queued badge)
   * plus the durable recent-history list with per-entry failure
   * details and retry — reachable while idle, not only mid-transfer.
   * Data comes from the shared file-transfer store (synthetic
   * `machine:` repo keys); speed/ETA are derived here from sampled
   * byte counters (the wire DTO carries no speed field).
   */
  import { onMount } from "svelte";
  import { Button } from "$lib/components/ui/button/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import {
    fileTransferStore,
    formatTransferBytes,
    type ActiveFileTransfer,
  } from "$lib/stores/fileTransfer.svelte";
  import { machineFilesStore } from "$lib/stores/machineFiles.svelte";
  import { retainClock } from "$lib/stores/clock.svelte";
  import { machineDirname, parseMachineKey, type MachineRef } from "$lib/machines/types";
  import { toast } from "$lib/toast";

  const iconExpand = $derived(appIcon("chevron-down")!);
  const iconRetry = $derived(appIcon("restart-alt")!);
  const iconPlay = $derived(appIcon("play-arrow")!);
  const iconError = $derived(appIcon("error")!);
  const iconCheck = $derived(appIcon("check-circle")!);

  let expanded = $state(true);
  let expandedDetails = $state<Record<string, boolean>>({});
  let tick = $state(0);
  /** transferId -> last sampled counters for speed derivation. */
  const samples = new Map<string, { bytes: number; at: number }>();
  /**
   * Per-transfer bandwidth budget (bytes/sec; absent = unlimited),
   * held UI-side because progress events carry no rate field. Set
   * optimistically and reverted when the engine refuses (M7).
   */
  let rateByTransfer = $state<Record<string, number>>({});

  async function onRateChange(transferId: string, repoId: string, bps: number): Promise<void> {
    const prev = rateByTransfer[transferId] ?? 0;
    rateByTransfer = { ...rateByTransfer, [transferId]: bps };
    const ok = await machineFilesStore.setRateLimitMachineTransfer(repoId, transferId, bps);
    if (!ok) {
      rateByTransfer = { ...rateByTransfer, [transferId]: prev };
      toast("Speed limit not applied to this transfer", { kind: "error" });
    }
  }
  let speeds = $state<Record<string, number>>({});
  const firstSeen = new Map<string, number>();

  // Sampling rides the shared clock: hidden windows get no callback at
  // all (the old loop scanned every transfer before its hidden check),
  // and the 1s cadence is shared with every other elapsed label.
  onMount(() => {
    return retainClock(1_000, (now) => {
      const active = fileTransferStore.allTransfers();
      // Idle tray (the common state): skip the state writes entirely so
      // the subtree does not re-render every second for nothing. The
      // history list beside the speeds is store-driven and unaffected.
      if (active.length === 0) {
        if (Object.keys(speeds).length > 0) speeds = {};
        samples.clear();
        firstSeen.clear();
        return;
      }
      tick += 1;
      const next: Record<string, number> = {};
      for (const t of active) {
        if (!firstSeen.has(t.transfer_id)) firstSeen.set(t.transfer_id, now);
        const prev = samples.get(t.transfer_id);
        if (prev && now > prev.at && t.bytes_transferred > prev.bytes) {
          next[t.transfer_id] = ((t.bytes_transferred - prev.bytes) * 1000) / (now - prev.at);
        }
        samples.set(t.transfer_id, { bytes: t.bytes_transferred, at: now });
      }
      speeds = next;
    });
  });

  const active = $derived(
    fileTransferStore.allTransfers().filter((t) => t.repo_id.startsWith("machine:")),
  );
  const history = $derived(
    fileTransferStore.history.filter((t) => t.repo_id.startsWith("machine:")),
  );

  function routeLabel(t: ActiveFileTransfer): string {
    if (t.sourceLabel || t.destLabel) {
      return `${t.sourceLabel ?? "?"} → ${t.destLabel ?? "?"}`;
    }
    switch (t.direction) {
      case "to_repo":
        return "Copying to machine";
      case "from_repo":
        return "Copying from machine";
      default:
        return "Copying within machine";
    }
  }

  function formatDuration(totalSeconds: number): string {
    const s = Math.max(0, Math.round(totalSeconds));
    const h = Math.floor(s / 3600);
    const m = Math.floor((s % 3600) / 60);
    const sec = s % 60;
    if (h > 0) return `${h}:${String(m).padStart(2, "0")}:${String(sec).padStart(2, "0")}`;
    return `${m}:${String(sec).padStart(2, "0")}`;
  }

  function etaText(t: ActiveFileTransfer): string {
    void tick;
    const speed = speeds[t.transfer_id];
    const started = firstSeen.get(t.transfer_id);
    const elapsed = started ? formatDuration((Date.now() - started) / 1000) : null;
    if (!speed || speed <= 0 || t.total_bytes <= 0) return elapsed ? `${elapsed} elapsed` : "";
    const remaining = Math.max(0, t.total_bytes - t.bytes_transferred);
    return `${formatTransferBytes(Math.round(speed))}/s · ETA ${formatDuration(remaining / speed)}${elapsed ? ` · ${elapsed}` : ""}`;
  }

  function isTerminalFailed(t: ActiveFileTransfer): boolean {
    if (t.error) return true;
    const result = machineFilesStore.jobResults[t.transfer_id];
    return (result?.failed.length ?? 0) > 0;
  }

  function jobFailures(t: ActiveFileTransfer): Array<{ path: string; error: string }> {
    return machineFilesStore.jobResults[t.transfer_id]?.failed ?? [];
  }

  function diagnosticsText(t: ActiveFileTransfer): string {
    const lines = [
      `Transfer ${t.transfer_id}`,
      `Route: ${routeLabel(t)}`,
      `Phase: ${t.phase} · ${t.pct ?? 0}%`,
      `Current: ${t.current_file}`,
      `Bytes: ${t.bytes_transferred}/${t.total_bytes} · Files: ${t.files_completed}/${t.total_files}`,
    ];
    if (t.error) lines.push(`Error: ${t.error}`);
    for (const f of jobFailures(t)) lines.push(`Failed: ${f.path} — ${f.error}`);
    lines.push(`Destination dir: ${t.dest_dir}`);
    return lines.join("\n");
  }

  async function copyDiagnostics(t: ActiveFileTransfer): Promise<void> {
    try {
      await navigator.clipboard.writeText(diagnosticsText(t));
      toast("Diagnostics copied");
    } catch {
      toast("Could not copy diagnostics", { kind: "error" });
    }
  }

  function destRefOf(t: ActiveFileTransfer): MachineRef | null {
    const key = t.repo_id.startsWith("machine:") ? t.repo_id.slice("machine:".length) : t.repo_id;
    return parseMachineKey(key);
  }

  async function reveal(t: ActiveFileTransfer): Promise<void> {
    const ref = destRefOf(t);
    if (!ref) return;
    const created = machineFilesStore.jobResults[t.transfer_id]?.created[0];
    const dir = created ? machineDirname(created) : t.dest_dir;
    if (!dir) return;
    await machineFilesStore.navigate(machineFilesStore.activeSide, ref, dir);
  }
</script>

<div class="transfers-tray flex min-h-0 flex-col border-t border-border bg-card">
  <div class="flex flex-none items-center gap-2 px-2.5 py-1.5">
    <button
      type="button"
      class="inline-flex items-center gap-1.5 text-ui-sm font-medium"
      aria-expanded={expanded}
      onclick={() => (expanded = !expanded)}
    >
      <span class="transition-transform {expanded ? '' : '-rotate-90'}">
        <Icon icon={iconExpand} size={14} />
      </span>
      Transfers
      {#if active.length > 0}
        <span class="text-muted-foreground">· {active.length} active</span>
      {/if}
    </button>
    <span class="flex-1"></span>
    <label class="inline-flex items-center gap-1.5 text-ui-micro text-muted-foreground">
      Parallel
      <select
        class="rounded border border-border bg-background px-1 py-0.5 text-ui-micro"
        value={machineFilesStore.transferConcurrency}
        onchange={(e) => {
          machineFilesStore.transferConcurrency = Number((e.target as HTMLSelectElement).value);
        }}
        aria-label="Parallel transfers"
      >
        <option value={1}>1</option>
        <option value={2}>2</option>
        <option value={3}>3</option>
        <option value={4}>4</option>
      </select>
    </label>
  </div>

  {#if expanded}
    <div class="max-h-56 min-h-0 overflow-y-auto px-2.5 pb-2">
      {#if active.length === 0 && history.length === 0}
        <p class="py-1 text-ui-sm text-muted-foreground">No transfers yet this session.</p>
      {/if}

      {#each active as t (t.transfer_id)}
        <div class="rounded border border-border px-2 py-1.5 mb-1.5">
          <div class="flex items-center gap-2 text-ui-sm">
            <span class="min-w-0 flex-1 truncate">
              <span class="font-medium">{routeLabel(t)}</span>
              <span class="text-muted-foreground">
                · {t.current_file || "…"}
                {#if machineFilesStore.queuedIds.includes(t.transfer_id)}· Queued{/if}
                {#if t.paused}· Paused{/if}
                {#if t.cancelling}· Cancelling…{/if}
              </span>
            </span>
            <span class="flex-none text-ui-micro text-muted-foreground">
              {t.pct !== null ? `${Math.round(t.pct)}%` : "Scanning…"}
            </span>
          </div>
          <div class="mt-1 h-1.5 overflow-hidden rounded bg-muted" role="progressbar" aria-valuenow={t.pct ?? 0} aria-valuemin={0} aria-valuemax={100}>
            <div class="h-full bg-primary transition-[width]" style:width={`${t.pct ?? 0}%`}></div>
          </div>
          <div class="mt-1 flex items-center gap-2 text-ui-micro text-muted-foreground">
            <span>{formatTransferBytes(t.bytes_transferred)} / {formatTransferBytes(t.total_bytes)}</span>
            <span>{t.files_completed}/{t.total_files} files</span>
            <span>{etaText(t)}</span>
            <span class="flex-1"></span>
            <select
              class="h-6 rounded border border-border bg-background px-1 text-ui-micro"
              aria-label="Transfer speed limit"
              value={rateByTransfer[t.transfer_id] ?? 0}
              onchange={(e) =>
                void onRateChange(
                  t.transfer_id,
                  t.repo_id,
                  Number((e.target as HTMLSelectElement).value),
                )}
            >
              <option value={0}>No limit</option>
              <option value={1000000}>1 MB/s</option>
              <option value={5000000}>5 MB/s</option>
              <option value={25000000}>25 MB/s</option>
            </select>
            <Button
              type="button"
              variant="ghost"
              size="icon-xs"
              aria-label={t.paused ? "Resume transfer" : "Pause transfer"}
              disabled={t.cancelling}
              onclick={() =>
                void machineFilesStore.setPausedMachineTransfer(t.repo_id, t.transfer_id, !t.paused)}
            >
              {#if t.paused}
                <Icon icon={iconPlay} size={13} />
              {:else}
                <span aria-hidden="true" class="text-[10px]">❚❚</span>
              {/if}
            </Button>
            <Button
              type="button"
              variant="ghost"
              size="icon-xs"
              aria-label="Cancel transfer"
              disabled={t.cancelling}
              onclick={() => void machineFilesStore.cancelMachineTransfer(t.repo_id, t.transfer_id)}
            >
              <span aria-hidden="true">✕</span>
            </Button>
          </div>
        </div>
      {/each}

      {#each history as t (t.transfer_id)}
        {@const failed = isTerminalFailed(t)}
        {@const failures = jobFailures(t)}
        <div class="flex items-center gap-2 px-1 py-1 text-ui-sm">
          <span class={failed ? "text-destructive" : "text-muted-foreground"}>
            <Icon icon={failed ? iconError : iconCheck} size={14} />
          </span>
          <span class="min-w-0 flex-1 truncate">
            <span class="font-medium">{routeLabel(t)}</span>
            <span class="text-muted-foreground">
              · {failed ? "Failed" : t.phase === "cancelled" ? "Cancelled" : "Done"}
              · {formatTransferBytes(t.bytes_transferred)}
              {#if failures.length > 0}· {failures.length} failed{/if}
            </span>
          </span>
          {#if failures.length > 0}
            <Button
              type="button"
              variant="ghost"
              size="xs"
              onclick={() => (expandedDetails[t.transfer_id] = !expandedDetails[t.transfer_id])}
            >
              Details
            </Button>
          {/if}
          <Button
            type="button"
            variant="ghost"
            size="icon-xs"
            aria-label="Copy diagnostics"
            onclick={() => void copyDiagnostics(t)}
          >
            <span aria-hidden="true">⧉</span>
          </Button>
          {#if failed && machineFilesStore.hasRetry(t.transfer_id)}
            <Button
              type="button"
              variant="ghost"
              size="icon-xs"
              aria-label="Retry failed transfer"
              onclick={() => void machineFilesStore.retryTransfer(t.transfer_id)}
            >
              <Icon icon={iconRetry} size={13} />
            </Button>
          {/if}
          <Button type="button" variant="ghost" size="xs" onclick={() => void reveal(t)}>
            Reveal
          </Button>
        </div>
        {#if expandedDetails[t.transfer_id] && failures.length > 0}
          <ul class="mb-1.5 ml-7 list-none space-y-0.5 text-ui-micro text-destructive">
            {#each failures as f (f.path)}
              <li class="truncate" title={`${f.path} — ${f.error}`}>{f.path} — {f.error}</li>
            {/each}
          </ul>
        {/if}
      {/each}
    </div>
  {/if}
</div>
