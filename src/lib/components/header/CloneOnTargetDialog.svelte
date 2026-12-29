<script lang="ts">
  /**
   * CloneOnTargetDialog — "Add to another machine" (ADR 0009 Phase 3):
   * clones this Repository onto a paired Host that doesn't hold it yet
   * (daemon-executed `host.cloneCheckout`), optionally relaying the
   * source Checkout's ignored env files, then switches the tab to the
   * new Checkout. Mounted per open (the header switcher keys it by
   * target + tab), so all state resets on open.
   *
   * Progress streams back as `clone-progress` events matched by the
   * minted run id; cancellation flips the daemon token by run id. The
   * dialog cannot be dismissed mid-clone — cancel is the stop path.
   * Relay contents are read after the user confirms here and are
   * never displayed.
   *
   * Device targets (`targetDeviceId` instead of `targetHostId`) run
   * the SSH-exec twin (`device_clone_checkout`): no progress
   * streaming and no cancel — the dialog only blocks dismissal while
   * the clone runs (bounded by the exec timeout backend-side).
   */
  import { onMount } from "svelte";
  import * as Dialog from "$lib/components/ui/dialog/index.js";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Checkbox } from "$lib/components/ui/checkbox/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import { Label } from "$lib/components/ui/label/index.js";
  import { describeError } from "$lib/errors";
  import { onCloneProgress } from "$lib/events/repoEvents";
  import { deviceBrowseDir, deviceCloneCheckout } from "$lib/ipc/client";
  import { hostCloneCancel, hostCloneCheckout } from "$lib/ipc/hosts";
  import type { CloneProgressEvent } from "$lib/ipc/types";
  import { isCancellationError } from "$lib/stores/ops.svelte";
  import { switchTabHost, tabStore } from "$lib/stores/tabs.svelte";
  import {
    basenameOfHostPath,
    detectRelayCandidates,
    readRelayFiles,
    RELAY_MAX_BYTES,
    RELAY_MAX_FILES,
    type CloneSourceTab,
  } from "$lib/stores/hostClone";
  import HostPathPicker from "$lib/components/header/HostPathPicker.svelte";
  import { hostCheckouts } from "$lib/stores/hostCheckouts.svelte";
  import { retainClock } from "$lib/stores/clock.svelte";
  import { toast } from "$lib/toast";

  let {
    open = $bindable(false),
    source,
    sourceName,
    sourceUrl,
    targetHostId = undefined,
    targetDeviceId = undefined,
    targetLabel,
    suggestedDestination,
    repositoryKey,
  }: {
    open?: boolean;
    /** Source tab snapshot (id/root/host binding for relay reads). */
    source: CloneSourceTab;
    /** Repository display name (`owner/repo` or folder name). */
    sourceName: string;
    /** Cache-sourced clone URL (identity `remote_url`). */
    sourceUrl: string;
    /** Paired-Host target id; set instead of `targetDeviceId`. */
    targetHostId?: string;
    /** Legacy Device target id; set instead of `targetHostId`. */
    targetDeviceId?: string;
    targetLabel: string;
    suggestedDestination: string;
    repositoryKey?: string | null;
  } = $props();

  // svelte-ignore state_referenced_locally -- target kind is fixed per mount (the switcher keys the dialog by target).
  const isDeviceTarget = targetDeviceId !== undefined;

  /** Device listing adapter for the picker (SFTP browse; dirs only). */
  // svelte-ignore state_referenced_locally -- see isDeviceTarget.
  const deviceLister = targetDeviceId
    ? async (path: string) => {
        const listing = await deviceBrowseDir(targetDeviceId, path);
        return {
          path: listing.path,
          entries: listing.entries
            .filter((entry) => entry.kind === "dir" || entry.name === ".git")
            .map((entry) => ({ path: entry.path, isDir: entry.kind === "dir" })),
        };
      }
    : undefined;

  // svelte-ignore state_referenced_locally -- remounted per open by the caller (#key), so the initial suggestion is the value.
  let destination = $state(suggestedDestination);
  /** Inline Host folder browser (spec 04 §1.1) open under the field. */
  let browseOpen = $state(false);
  let relayOn = $state(true);
  /** Relay candidates; `null` while detection is in flight. */
  let candidates = $state<string[] | null>(null);
  let cloning = $state(false);
  let cancelling = $state(false);
  let error = $state("");
  let progress = $state<CloneProgressEvent | null>(null);
  let activeRunId: string | null = null;
  let lastProgressAt = 0;
  let now = $state(Date.now());

  const STALL_AFTER_MS = 45_000;

  const canClone = $derived(
    destination.trim() !== "" && !browseOpen && !cloning && !cancelling,
  );
  const percent = $derived(
    progress && progress.total > 0
      ? Math.min(100, Math.round((progress.objects / progress.total) * 100))
      : null,
  );
  const stalled = $derived(
    cloning && progress !== null && now - lastProgressAt > STALL_AFTER_MS,
  );

  let runCounter = 0;
  function mintRunId(): string {
    runCounter += 1;
    return typeof crypto !== "undefined" && "randomUUID" in crypto
      ? `clone-${crypto.randomUUID()}`
      : `clone-${Date.now()}-${runCounter}`;
  }

  onMount(() => {
    void detectRelayCandidates(source.id)
      .then((found) => {
        candidates = found;
      })
      .catch(() => {
        candidates = [];
      });
    return onCloneProgress((event: CloneProgressEvent) => {
      if (activeRunId === null) return;
      const mine =
        event.run_id !== null && event.run_id !== undefined
          ? event.run_id === activeRunId
          : false;
      if (mine) {
        progress = event;
        lastProgressAt = Date.now();
      }
    });
  });

  $effect(() => {
    if (!cloning || progress === null) return;
    return retainClock(5_000, (t) => {
      now = t;
    });
  });

  function close(): void {
    if (cloning) {
      toast(
        isDeviceTarget
          ? "Clone is still running."
          : "Clone is still running — cancel it to stop.",
        { kind: "info" },
      );
      return;
    }
    open = false;
  }

  function onDialogKeydown(event: KeyboardEvent): void {
    if (event.key === "Escape") {
      event.preventDefault();
      close();
    }
  }

  async function cancelClone(): Promise<void> {
    const runId = activeRunId;
    if (runId === null || cancelling || !targetHostId) return;
    cancelling = true;
    try {
      const accepted = await hostCloneCancel(targetHostId, runId);
      if (!accepted) cancelling = false;
    } catch (err) {
      cancelling = false;
      toast(`Cancel failed: ${describeError(err)}`, { kind: "error" });
    }
  }

  async function startClone(): Promise<void> {
    if (!canClone) return;
    cloning = true;
    cancelling = false;
    error = "";
    progress = null;
    const runId = mintRunId();
    activeRunId = runId;
    lastProgressAt = Date.now();
    const notes: string[] = [];
    try {
      let files = undefined;
      if (relayOn && candidates !== null && candidates.length > 0) {
        try {
          const read = await readRelayFiles(source, candidates);
          files = read.files.length > 0 ? read.files : undefined;
          if (read.skipped.length > 0) {
            notes.push(
              `${read.skipped.length} env file(s) skipped (missing or over the relay cap)`,
            );
          }
        } catch {
          notes.push("Env-file relay skipped (source files unreadable)");
        }
      }
      const result = isDeviceTarget
        ? await deviceCloneCheckout(targetDeviceId!, {
            url: sourceUrl,
            destination: destination.trim(),
            repositoryKey: repositoryKey ?? undefined,
            files,
          })
        : await hostCloneCheckout(targetHostId!, {
            url: sourceUrl,
            destination: destination.trim(),
            repositoryKey: repositoryKey ?? undefined,
            runId,
            files,
          });
      if (result.relayed.length > 0) {
        notes.push(`relayed ${result.relayed.length} env file(s)`);
      }
      if (result.relaySkipped.length > 0 && result.relayed.length > 0) {
        notes.push(`${result.relaySkipped.length} already present there`);
      }
      if (result.relayError) {
        notes.push(`env relay skipped: ${result.relayError}`);
      }
      const suffix = notes.length > 0 ? ` (${notes.join("; ")})` : "";
      toast(
        result.adopted
          ? `Already on ${targetLabel} — linked ${result.path}${suffix}`
          : `Cloned to ${targetLabel}: ${result.path}${suffix}`,
        { kind: "success" },
      );
      open = false;
      // Refresh the target Host cache so grouping/badges see the new
      // Checkout (Device targets have no Host cache; the switch below
      // re-derives identity from the Device), then switch this tab
      // onto it when it still exists.
      if (!isDeviceTarget) {
        await hostCheckouts.refreshHost(targetHostId!).catch(() => false);
      }
      if (tabStore.tabs.some((entry) => entry.id === source.id)) {
        try {
          await switchTabHost(source.id, {
            hostId: isDeviceTarget ? null : targetHostId!,
            deviceId: targetDeviceId ?? null,
            path: result.path,
          });
        } catch (err) {
          toast(
            `${result.adopted ? "Linked" : "Cloned"} ${result.path}, but switching failed: ${describeError(err)}`,
            { kind: "error" },
          );
        }
      }
    } catch (err) {
      const message = describeError(err);
      if (isCancellationError(message)) {
        toast("Clone cancelled", { kind: "info" });
      } else {
        error = message;
        toast(`Add failed: ${message}`, { kind: "error" });
      }
    } finally {
      cloning = false;
      cancelling = false;
      activeRunId = null;
    }
  }

  function fmtBytes(n: number): string {
    if (n < 1024) return `${n} B`;
    const units = ["KB", "MB", "GB", "TB"];
    let value = n;
    let unit = -1;
    do {
      value /= 1024;
      unit += 1;
    } while (value >= 1024 && unit < units.length - 1);
    return `${value.toFixed(1)} ${units[unit]}`;
  }
</script>

{#if open}
  <Dialog.Root
    bind:open
    onOpenChange={(next) => {
      if (!next) close();
    }}
  >
    <!-- svelte-ignore a11y_click_events_have_key_events -->
    <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
    <Dialog.Overlay
      class="scrim bg-black/50"
      role="presentation"
      onclick={(event) => {
        if (event.target === event.currentTarget) close();
      }}
    />
    <Dialog.Content
      class="dialog max-h-[92vh] w-[min(32rem,calc(100vw-2rem))] max-w-none overflow-y-auto sm:max-w-none"
      role="dialog"
      aria-modal="true"
      aria-labelledby="clone-target-title"
      escapeKeydownBehavior="ignore"
      interactOutsideBehavior="ignore"
      onOpenAutoFocus={(event) => event.preventDefault()}
      onCloseAutoFocus={(event) => event.preventDefault()}
      onkeydown={onDialogKeydown}
    >
      <Dialog.Header class="title-row">
        <Dialog.Title id="clone-target-title" class="title flex-1">
          Add to {targetLabel}
        </Dialog.Title>
      </Dialog.Header>

      <form
        onsubmit={(event) => {
          event.preventDefault();
          void startClone();
        }}
      >
        <p class="source-line text-sm text-muted-foreground">
          <span class="font-medium text-foreground">{sourceName}</span>
          <span class="font-mono text-xs break-all">{sourceUrl}</span>
        </p>

        <Label class="field flex-col items-stretch gap-1">
          <span class="field-label text-xs font-medium text-muted-foreground">
            Destination on {targetLabel}
          </span>
          <span class="dest-row flex gap-2">
            <Input
              class="input flex-1 min-w-0 font-mono"
              type="text"
              placeholder={suggestedDestination}
              autocomplete="off"
              spellcheck="false"
              bind:value={destination}
              disabled={cloning}
              aria-label={`Destination on ${targetLabel}`}
            />
            <Button
              class="secondary shrink-0"
              variant="outline"
              type="button"
              disabled={cloning}
              onclick={() => (browseOpen = !browseOpen)}
            >
              Browse…
            </Button>
          </span>
        </Label>

        {#if browseOpen}
          <HostPathPicker
            hostId={targetHostId ?? ""}
            listDir={deviceLister}
            detectCheckout
            {targetLabel}
            startPath={destination.trim() || suggestedDestination}
            leafName={basenameOfHostPath(destination.trim() || suggestedDestination)}
            onPick={(path) => {
              destination = path;
              browseOpen = false;
            }}
            onCancel={() => (browseOpen = false)}
          />
        {/if}
        <p class="hint text-xs text-muted-foreground">
          Paste a path or browse for a folder. A matching repository will be linked.
          An empty or missing folder will be used for a new clone.
        </p>

        <Label class="check flex cursor-pointer items-center gap-2 text-sm font-normal">
          <Checkbox bind:checked={relayOn} disabled={cloning} />
          <span>
            Copy ignored env files
            <span class="text-muted-foreground">
              (.env*, .envrc, .dev.vars — up to {RELAY_MAX_FILES} files /
              {fmtBytes(RELAY_MAX_BYTES)}; contents are never shown)
            </span>
          </span>
        </Label>

        {#if candidates === null}
          <p class="relay-list text-xs text-muted-foreground" role="status">
            Checking for ignored env files on this machine…
          </p>
        {:else if candidates.length > 0}
          <ul class="relay-list max-h-28 overflow-y-auto font-mono text-xs text-muted-foreground">
            {#each candidates as path (path)}
              <li>{path}</li>
            {/each}
          </ul>
        {:else}
          <p class="relay-list text-xs text-muted-foreground">
            No ignored env files found in this checkout.
          </p>
        {/if}

        {#if error}
          <p class="error text-destructive text-sm" role="alert">{error}</p>
        {/if}

        {#if cloning && progress}
          <div
            class="progress h-2 rounded-full bg-muted overflow-hidden"
            role="progressbar"
            aria-label="Clone progress"
            aria-valuemin={0}
            aria-valuemax={100}
            aria-valuenow={percent ?? undefined}
          >
            <div
              class="bar h-full rounded-full bg-primary transition-[width] duration-150"
              style:width={percent !== null ? `${percent}%` : "100%"}
              class:indeterminate={percent === null}
            ></div>
          </div>
          <p class="stats text-xs text-muted-foreground tabular-nums">
            {percent !== null ? `${percent}% · ` : ""}{progress.objects}/{progress.total} objects · {fmtBytes(progress.received)}
          </p>
          {#if stalled}
            <p class="stats text-xs text-muted-foreground" role="status">
              No progress update for {Math.round(STALL_AFTER_MS / 1000)} s — the remote may be slow or the transfer stalled.
            </p>
          {/if}
        {:else if cloning}
          <p class="stats text-xs text-muted-foreground tabular-nums">Contacting remote…</p>
        {/if}

        <div class="actions flex justify-end gap-2">
          <Button class="secondary" variant="outline" type="button" onclick={close} disabled={cloning}>
            Cancel
          </Button>
          {#if cloning && !isDeviceTarget}
            <Button
              class="secondary"
              variant="outline"
              type="button"
              disabled={cancelling}
              onclick={() => void cancelClone()}
            >
              {cancelling ? "Cancelling…" : "Cancel clone"}
            </Button>
          {/if}
          <Button class="primary" type="submit" disabled={!canClone}>
            {cloning ? (cancelling ? "Cancelling…" : "Adding…") : `Add to ${targetLabel}`}
          </Button>
        </div>
      </form>
    </Dialog.Content>
  </Dialog.Root>
{/if}
