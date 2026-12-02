<script lang="ts">
  /**
   * Custom action run detail — rendered in the main editor (or a popout).
   *
   * Shows the action name/command, a live status chip and the streamed
   * output (auto-following until the user scrolls up, copyable, cancellable
   * while running). The same component serves the popout window: there the
   * run is hydrated from the snapshot the main window stashed before
   * opening ({@link readStashedActionRun}) and live lines keep arriving over
   * the shared `action-output` subscription.
   */
  import { onDestroy, untrack } from "svelte";
  import { toast } from "$lib/toast";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Badge } from "$lib/components/ui/badge/index.js";
  import { Toggle } from "$lib/components/ui/toggle/index.js";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import VirtualList from "$lib/components/layout/VirtualList.svelte";

  const iconClose = $derived(appIcon("close")!);
  import {
    actionsStore,
    startActionsEvents,
  } from "$lib/stores/actions.svelte";
  import {
    outputDisplayLines,
    runStatusLabel,
    truncateLines,
    RUN_LINE_CAP,
  } from "./actionsModel";
  import { actionLogSegments, type ActionLogSegment } from "./actionLog";
  import { readStashedActionRun } from "./runPopout";
  import { ai } from "$lib/ai/ai.svelte";
  import type { AiRunOptions } from "$lib/ai/ai.svelte";
  import AiFeatureButton from "$lib/components/ai/AiFeatureButton.svelte";
  import {
    diagnoseExecutionMode,
    diagnoseFailureAgenticPrompt,
    diagnoseLogTail,
    DIAGNOSE_AGENTIC_LOG_CHARS,
  } from "$lib/ai/features";
  import type { FeatureOutcome } from "$lib/ai/features";
  import { aiResultMetaWithMode, budgetStopNote } from "$lib/ai/usage";
  import { isRetryableWithoutTools } from "$lib/ai/types";
  import { emitUiEvent } from "$lib/palette/events";

  let {
    repoId,
    runId,
    onClose = undefined,
    onPopout = undefined,
  }: {
    repoId: string;
    runId: string;
    /** Closes the run view (main editor only). */
    onClose?: () => void;
    /** Opens the run log in its own window. */
    onPopout?: () => void;
  } = $props();

  // Popout windows start with an empty store: seed the snapshot before the
  // first paint. A no-op in the main window (it observed the run live).
  const initial = untrack(() => ({ repoId, runId }));
  const snapshot = readStashedActionRun(initial.runId);
  if (snapshot !== null && snapshot.repo_id === initial.repoId) {
    actionsStore.hydrateRun(snapshot);
  }

  // Idempotent: the shared event module owns the actual subscription.
  $effect(() => {
    void repoId;
    startActionsEvents();
  });

  const run = $derived(actionsStore.runFor(runId));

  /** Display lines (truncation notice included when the cap dropped lines). */
  const display = $derived.by(() => {
    if (!run) return { lines: [] as string[], dropped: 0 };
    const kept =
      run.lines.length <= RUN_LINE_CAP
        ? { lines: run.lines, dropped: 0 }
        : truncateLines(run.lines, RUN_LINE_CAP);
    const totalDropped = run.dropped + kept.dropped;
    return {
      lines:
        totalDropped > 0
          ? outputDisplayLines(kept.lines, totalDropped, RUN_LINE_CAP)
          : kept.lines,
      dropped: totalDropped,
    };
  });
  const shown = $derived(display.lines);
  const totalDropped = $derived(display.dropped);

  const live = $derived(run !== null && !run.done);

  /** Fixed row height (px) matching `text-[0.74rem] leading-[18px]` in `.log-body`. */
  const LOG_ROW_HEIGHT = 18;
  const LOG_OVERSCAN = 16;

  /** The VirtualList instance surface driven for auto-follow scrolling. */
  interface VirtualListApi {
    scrollToIndex(index: number, align?: "nearest" | "center"): void;
    viewportSize(): number;
    viewportScrollTop(): number;
    element(): HTMLDivElement | null;
  }

  /** Auto-scroll to the tail while the user stays at the bottom. */
  let follow = $state(true);
  let logList = $state<VirtualListApi | undefined>(undefined);
  let scrollRaf: number | null = null;
  /** Clamped scrollTop written by the last programmatic rAF scroll (null = none). */
  let lastProgrammaticScrollTop: number | null = null;
  let writingScroll = false;

  function cancelScrollRaf(): void {
    if (scrollRaf !== null) {
      cancelAnimationFrame(scrollRaf);
      scrollRaf = null;
    }
  }

  function scrollToBottom(): void {
    if (scrollRaf !== null) return;
    scrollRaf = requestAnimationFrame(() => {
      scrollRaf = null;
      const list = logList;
      if (!list) return;
      const el = list.element();
      if (!el) {
        if (shown.length > 0) list.scrollToIndex(shown.length - 1, "nearest");
        return;
      }
      writingScroll = true;
      try {
        if (shown.length > 0) {
          list.scrollToIndex(shown.length - 1, "nearest");
        }
        el.scrollTop = el.scrollHeight;
        lastProgrammaticScrollTop = el.scrollTop;
      } finally {
        writingScroll = false;
      }
    });
  }

  onDestroy(cancelScrollRaf);

  /**
   * Non-reactive segment cache keyed by monotonic line identity
   * (`totalDropped + (index - 1)` when truncated, `index` otherwise; `-1` for
   * the truncation notice row). Once a run reaches `RUN_LINE_CAP` and older
   * lines drop off the front, visible lines retain their monotonic key and
   * never re-run `actionLogSegments`.
   */
  const SEGMENT_CACHE_MAX = 512;
  const segmentCache = new Map<
    number,
    { line: string; segments: ActionLogSegment[] }
  >();
  let segmentCacheRunId = "";

  function segmentsForLine(key: number, line: string): ActionLogSegment[] {
    if (segmentCacheRunId !== runId) {
      segmentCache.clear();
      segmentCacheRunId = runId;
    }
    const cached = segmentCache.get(key);
    if (cached && cached.line === line) return cached.segments;
    const segments = actionLogSegments(line);
    if (segmentCache.size >= SEGMENT_CACHE_MAX) {
      // Evict the oldest half (Map keeps insertion order) for O(1) amortized cap.
      let drop = SEGMENT_CACHE_MAX >> 1;
      for (const oldKey of segmentCache.keys()) {
        segmentCache.delete(oldKey);
        if (--drop <= 0) break;
      }
    }
    segmentCache.set(key, { line, segments });
    return segments;
  }

  $effect(() => {
    const current = run;
    if (!current) return;
    void current.lines.length;
    void current.dropped;
    void current.done;
    if (follow) scrollToBottom();
  });

  function onScroll(): void {
    if (writingScroll) return;
    const el = logList?.element();
    if (!el) return;
    if (
      follow &&
      lastProgrammaticScrollTop !== null &&
      (el.scrollTop === lastProgrammaticScrollTop ||
        (scrollRaf !== null && el.scrollTop >= lastProgrammaticScrollTop))
    ) {
      lastProgrammaticScrollTop = null;
      return;
    }
    lastProgrammaticScrollTop = null;
    const distance = el.scrollHeight - el.scrollTop - el.clientHeight;
    follow = distance < 24;
    if (!follow) cancelScrollRaf();
  }

  // Re-enable follow via the Follow toggle (bits-ui flips `follow` through
  // bind:pressed): jump back to the tail.
  $effect(() => {
    if (follow) scrollToBottom();
  });

  async function copyLog(): Promise<void> {
    if (!run) return;
    try {
      await navigator.clipboard.writeText(shown.join("\n"));
      toast("Run log copied to the clipboard", { kind: "success" });
    } catch {
      toast("Clipboard is not available", { kind: "error" });
    }
  }

  function cancelRun(): void {
    if (!run) return;
    void actionsStore.cancel(run.run_id);
  }

  // -- M13: AI diagnosis of the failed action run -------------------------------

  /** The last agentic attempt failed post-start — offer a single-shot retry. */
  let diagnoseRetryable = $state(false);

  /** Cap for the log tail sent to the model. */
  const DIAG_LOG_TAIL_CHARS = 40_000;

  /** True when the run finished unsuccessfully (the AI entry shows then). */
  const failed = $derived(
    run !== null && run.done && run.exit_code !== null && run.exit_code !== 0,
  );

  /**
   * diagnose-action: command/exit metadata + the output's tail. Agentic-
   * first (chunk 4), same contract as the workflow view: when a 2.x
   * opencode path is available the run executes with repo tools on a
   * throwaway session and only the TRIMMED tail rides the prompt;
   * otherwise — and on a pre-start refusal — the single-shot path runs
   * exactly as before.
   */
  async function runDiagnose(
    opts?: AiRunOptions & { forceSingleShot?: boolean },
  ): Promise<FeatureOutcome> {
    // Every invocation supersedes the previous failure's retry offer; a
    // new failure re-arms it below.
    diagnoseRetryable = false;
    const current = run;
    if (!current) {
      return Promise.reject(new Error("the run is not loaded"));
    }
    const lines = truncateLines(current.lines, RUN_LINE_CAP).lines;
    const log = lines.join("\n").trim();
    const meta = [
      `Action: ${current.name}`,
      current.command ? `Command: ${current.command}` : null,
      `Exit code: ${current.exit_code ?? "?"}`,
    ]
      .filter((part): part is string => part !== null)
      .join("\n");
    const tail = log.length > DIAG_LOG_TAIL_CHARS ? log.slice(-DIAG_LOG_TAIL_CHARS) : log;
    const fallback = async (): Promise<FeatureOutcome> =>
      ai.run("diagnose-action", { repoId, runMeta: meta, diff: tail }, undefined, opts);
    // Mode wiring (chunk 5/6): "single-shot"/"off" take the single-shot
    // path with NO capability probe ("off" hides the button — the {#if}
    // below); "auto" keeps the agentic-first flow unless this is the
    // forced single-shot retry after a post-start agentic failure.
    if (
      diagnoseExecutionMode(ai.featureMode("diagnose-action"), opts?.forceSingleShot === true) !==
      "agentic"
    ) {
      return fallback();
    }
    if (!(await ai.agenticAvailable())) return fallback();
    const built = diagnoseFailureAgenticPrompt(
      "The action run",
      meta,
      diagnoseLogTail(log, DIAGNOSE_AGENTIC_LOG_CHARS),
      "action",
    );
    let agenticStarted = false;
    let result;
    try {
      ({ result } = await ai.runAgenticWithFallback({
        repoId,
        prompt: built.prompt,
        system: built.system,
        model: opts?.model,
        feature: "diagnose-action",
        oneShot: opts?.oneShot,
        onController: () => {
          agenticStarted = true;
        },
        fallback: async () => (await fallback()).result,
      }));
    } catch (err) {
      // Post-start unavailable-class failures (connection lost, dead
      // stream) offer a one-click single-shot retry; a pre-start refusal
      // already fell back and a fallback failure is NOT retried as
      // single-shot again. Budget stops resolve (partial output + banner)
      // and other failures keep today's UI.
      if (isRetryableWithoutTools(err, agenticStarted)) {
        diagnoseRetryable = true;
      }
      throw err;
    }
    return { kind: "diagnose-action", text: result.text, result };
  }

  function onDiagnose(outcome: import("$lib/ai/features").FeatureOutcome): void {
    const current = run;
    const budgetStopped = outcome.result.budgetStopped === true;
    const budgetNote = budgetStopped
      ? ` · ${budgetStopNote(outcome.result.budgetToolCalls ?? 0, outcome.result.elapsedMs)}`
      : "";
    emitUiEvent("ai-show-result", {
      title: `Diagnosis: ${current?.name ?? "action run"}`,
      text: outcome.text ?? outcome.result.text,
      // The note already carries the run clock — drop the meta's duplicate.
      meta: `${aiResultMetaWithMode(outcome.result, { seconds: !budgetStopped })}${budgetNote}`,
    });
  }
</script>

<div class="action-run-view @container flex h-full min-h-0 min-w-0 flex-col bg-background">
  <header class="run-head flex-none flex flex-col gap-ui-35 border-b border-border bg-card px-[0.7rem] pb-[0.55rem] pt-ui-4 @max-[38rem]:px-2 @max-[38rem]:pb-ui-45 @max-[38rem]:pt-ui-35">
    <div class="head-top flex min-w-0 items-center gap-ui-4">
      <span class="crumbs flex min-w-0 items-baseline gap-ui-35 text-ui-meta text-muted-foreground">
        <span class="crumb-muted flex-none opacity-80">Actions</span>
        <span class="crumb-sep flex-none opacity-80" aria-hidden="true">/</span>
        <Hint label={run?.name ?? "Action run"}>
          {#snippet child({ props })}
            <span class="crumb-current min-w-0 truncate font-medium text-foreground" {...props}>
              {run?.name ?? "Action run"}
            </span>
          {/snippet}
        </Hint>
        {#if run}<span class="run-id flex-none font-mono text-ui-micro text-muted-foreground opacity-85">{run.run_id}</span>{/if}
      </span>
      <span class="spacer ml-auto"></span>
      {#if onPopout}
        <Hint label="Open this run log in its own window">
          {#snippet child({ props })}
            <Button
              variant="outline"
              size="xs"
              class="tb flex-none rounded-full px-2.5 text-ui-micro leading-[1.4] text-muted-foreground @max-[38rem]:px-2 @max-[38rem]:text-ui-micro"
              {...props}
              type="button"
              onclick={onPopout}
            >
              Pop out
            </Button>
          {/snippet}
        </Hint>
      {/if}
      {#if onClose}
        <Hint label="Close run log">
          {#snippet child({ props })}
            <Button
              variant="outline"
              size="xs"
              class="tb close flex-none rounded-full px-1.5 text-muted-foreground [&_svg:not([class*='size-'])]:size-3"
              {...props}
              type="button"
              aria-label="Close run log"
              onclick={onClose}
            >
              <Icon icon={iconClose} size={12} />
            </Button>
          {/snippet}
        </Hint>
      {/if}
    </div>

    {#if run}
      <div class="title-row flex min-w-0 flex-wrap items-center gap-ui-45">
        <Badge
          variant="outline"
          class={`status-chip chip-${run.status} h-auto flex-none items-center whitespace-nowrap rounded-full border-transparent px-2 py-px text-ui-micro font-semibold ${run.status === "running" ? "bg-secondary text-secondary-foreground" : run.status === "success" ? "bg-primary/15 text-primary-ink" : run.status === "cancelled" ? "bg-muted text-muted-foreground" : "bg-destructive/10 text-destructive"}`}
        >
          {runStatusLabel(run.status, run.exit_code)}
        </Badge>
        {#if live}
          <span class="live-badge flex-none inline-flex items-center gap-ui-3 text-ui-micro font-semibold text-primary-ink">
            <span class="live-dot size-[0.42rem] rounded-full bg-current animate-pulse" aria-hidden="true"></span>
            Running
          </span>
        {/if}
        <h2 class="run-title m-0 min-w-0 text-[0.95rem] font-semibold leading-[1.25] text-foreground [overflow-wrap:anywhere]">{run.name}</h2>
      </div>
      {#if run.command}
        <Hint label={run.command}>
          {#snippet child({ props })}
            <code class="command max-w-full self-start truncate rounded border border-border bg-muted px-2 py-px font-mono text-ui-micro text-foreground" {...props}>{run.command}</code>
          {/snippet}
        </Hint>
      {/if}
      <div class="meta flex flex-wrap items-center gap-x-3 gap-y-[0.35rem] text-ui-micro text-muted-foreground">
        <span class="meta-item inline-flex items-baseline gap-1 whitespace-nowrap">
          <span class="meta-label opacity-75">Output</span>
          {run.lines.length}
          {run.lines.length === 1 ? "line" : "lines"}
          {#if run.dropped > 0}({run.dropped} earlier dropped){/if}
        </span>
        {#if run.done && run.exit_code !== null}
          <span class="meta-item inline-flex items-baseline gap-1 whitespace-nowrap">
            <span class="meta-label opacity-75">Exit code</span>
            {run.exit_code}
          </span>
        {/if}
      </div>
    {:else}
      <div class="title-row flex min-w-0 flex-wrap items-center gap-ui-45">
        <h2 class="run-title m-0 min-w-0 text-[0.95rem] font-semibold leading-[1.25] text-foreground [overflow-wrap:anywhere]">Run {runId}</h2>
      </div>
    {/if}
  </header>

  {#if run}
    <section class="log-pane m-2 flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden rounded-lg border border-border bg-card" aria-label="Action output">
      <div class="log-head flex-none flex flex-wrap items-center gap-ui-4 border-b border-border bg-muted/50 px-2 py-ui-35">
        <h3 class="pane-title m-0 text-xs font-semibold text-foreground">Output</h3>
        <Badge
          variant="outline"
          class={`log-state ${live ? "live" : ""} h-auto flex-none rounded-full border-transparent px-2 py-px text-ui-micro ${live ? "bg-secondary text-secondary-foreground" : "bg-muted text-muted-foreground"}`}
        >
          {live ? "Live" : "Finished"}
        </Badge>
        <span class="spacer ml-auto"></span>
        <Hint label={follow
          ? "Pause auto-scroll (scroll up to pause too)"
          : "Follow new output"}>
          {#snippet child({ props })}
            <Toggle
              variant="outline"
              size="sm"
              class="tb flex-none whitespace-nowrap rounded-full border-border px-2.5 text-ui-micro leading-[1.4] text-muted-foreground aria-pressed:border-transparent aria-pressed:bg-primary/15 aria-pressed:text-primary-ink @max-[38rem]:px-2 @max-[38rem]:text-ui-micro"
              {...props}
              bind:pressed={follow}
            >
              {follow ? "Following" : "Follow"}
            </Toggle>
          {/snippet}
        </Hint>
        <Button variant="outline" size="xs" class="tb flex-none rounded-full px-2.5 text-ui-micro leading-[1.4] text-muted-foreground @max-[38rem]:px-2 @max-[38rem]:text-ui-micro" type="button" onclick={() => void copyLog()}>
          Copy log
        </Button>
        <!-- M13: AI diagnosis next to Copy log once the run failed. -->
        {#if failed && ai.featureMode("diagnose-action") !== "off"}
          <AiFeatureButton
            {repoId}
            kind="diagnose-action"
            label="AI diagnose"
            title="Diagnose this failed run with AI"
            confirmText={"Send this run's log tail to {backend} for a diagnosis?"}
            errorPrefix="AI diagnose failed"
            gateVisibility={false}
            compact
            run={runDiagnose}
            retryWithoutTools={diagnoseRetryable
              ? (opts?: AiRunOptions) => runDiagnose({ ...opts, forceSingleShot: true })
              : undefined}
            onResult={onDiagnose}
          />
        {/if}
        {#if live}
          <Hint label="Cancel this action">
            {#snippet child({ props })}
              <Button
                variant="destructive"
                size="xs"
                class="tb danger flex-none rounded-full px-2.5 text-ui-micro leading-[1.4] @max-[38rem]:px-2 @max-[38rem]:text-ui-micro"
                {...props}
                type="button"
                onclick={cancelRun}
              >
                Cancel
              </Button>
            {/snippet}
          </Hint>
        {/if}
      </div>

      <VirtualList
        bind:this={logList}
        items={shown}
        rowHeight={LOG_ROW_HEIGHT}
        overscan={LOG_OVERSCAN}
        itemKey={(_, index) =>
          index === 0 && totalDropped > 0
            ? -1
            : totalDropped > 0
              ? totalDropped + index - 1
              : index}
        scrollerClass="log-body min-h-0 min-w-0 flex-1 overflow-auto bg-background px-[0.65rem] py-2 font-mono text-[0.74rem] leading-[18px] text-foreground select-text"
        scrollerProps={{
          onscroll: onScroll,
          role: "log",
          "aria-live": "polite",
          "aria-label": `Output of ${run.name}`,
        }}
        {row}
        {empty}
        {footer}
      />
    </section>
  {:else}
    <div class="run-state flex min-h-0 flex-1 flex-col items-center justify-center gap-2 p-8 text-center" role="status">
      <p class="state-title m-0 text-[0.9rem] font-semibold text-foreground">This run is no longer available.</p>
      <p class="state-hint m-0 max-w-96 text-xs leading-[1.45] text-muted-foreground">
        Its output was not kept, or the run ended before this window loaded.
        Run the action again to see fresh output.
      </p>
      {#if onClose}
        <Button variant="outline" size="xs" class="tb flex-none rounded-full px-2.5 text-ui-micro leading-[1.4] text-muted-foreground" type="button" onclick={onClose}>Close</Button>
      {/if}
    </div>
  {/if}
</div>

{#snippet row(line: string, index: number)}
  {@const isNotice = index === 0 && totalDropped > 0}
  {@const lineKey = isNotice ? -1 : totalDropped > 0 ? totalDropped + index - 1 : index}
  {@const segments = segmentsForLine(lineKey, line)}
  <div
    class="log-line w-max min-h-[1.1em] min-w-full whitespace-pre {isNotice ? 'italic text-muted-foreground' : ''}"
    class:notice={isNotice}
    data-line-key={lineKey}
  >
    {#each segments as segment, segmentIndex (segmentIndex)}
      <span
        style:color={segment.color}
        style:background-color={segment.background}
        style:font-weight={segment.bold ? "700" : undefined}
        style:opacity={segment.dim ? "0.7" : undefined}
        style:font-style={segment.italic ? "italic" : undefined}
        style:text-decoration-line={segment.underline && segment.strike
          ? "underline line-through"
          : segment.underline
            ? "underline"
            : segment.strike
              ? "line-through"
              : undefined}
      >{segment.text}</span>
    {/each}
  </div>
{/snippet}

{#snippet empty()}
  <p class="log-empty m-0 font-[inherit] text-muted-foreground">
    {live ? "Waiting for output…" : "This run produced no output."}
  </p>
{/snippet}

{#snippet footer()}
  {#if live && shown.length > 0}
    <div class="log-line log-live w-max min-h-[1.1em] min-w-full whitespace-pre animate-[blink_1s_step-end_infinite] text-primary-ink" aria-hidden="true">▊</div>
  {/if}
{/snippet}

