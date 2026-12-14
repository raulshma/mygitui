<script lang="ts">
  /**
   * GitHub Actions run detail — rendered in the main editor (or a popout).
   *
   * Header: status/elapsed/trigger metadata + actions (cancel, rerun, open on
   * GitHub, copy sha, popout, close). Body: a jobs pane (status, steps,
   * durations, failed-only filter) and the selected scope's log rendered by
   * {@link WorkflowLogViewer}.
   *
   * While the run is queued/running the view polls the detail and the active
   * log every five seconds; pausing stops both. Polling never hides stale
   * content: the log viewer keeps the previous payload and shows a refresh
   * hint. The store merges refreshed `detail.run` rows back into the run
   * list, so the Actions sidebar stays in sync.
   */
  import { untrack } from "svelte";
  import { pollScheduler } from "$lib/stores/pollScheduler.svelte";
  import { retainClock } from "$lib/stores/clock.svelte";
  import type { WorkflowJob, WorkflowStep } from "$lib/ipc/types";
  import { forgeStore, openExternal } from "$lib/stores/forge.svelte";
  import { toast } from "$lib/toast";
  import WorkflowLogViewer from "./WorkflowLogViewer.svelte";
  import { Button } from "$lib/components/ui/button/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";

  const iconClose = $derived(appIcon("close")!);
  import { Toggle } from "$lib/components/ui/toggle/index.js";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import {
    activityDurationLabel,
    logDownloadName,
    prAgeLabel,
    runCanRerun,
    runDetailSignature,
    runElapsedLabel,
    runHasFailures,
    runIsActive,
    runStateClass,
    runStateIcon,
    runStateKind,
    runStateLabel,
    stepStateClass,
    stepStateLabel,
    workflowEventLabel,
  } from "./forgeModel";
  import { describeError } from "$lib/errors";
  import { isRetryableWithoutTools } from "$lib/ai/types";
  import { ai } from "$lib/ai/ai.svelte";
  import {
    diagnoseExecutionMode,
    diagnoseFailureAgenticPrompt,
    diagnoseLogTail,
    DIAGNOSE_AGENTIC_LOG_CHARS,
  } from "$lib/ai/features";
  import type { FeatureOutcome } from "$lib/ai/features";
  import type { AiRunOptions } from "$lib/ai/ai.svelte";
  import AiFeatureButton from "$lib/components/ai/AiFeatureButton.svelte";
  import { aiResultMetaWithMode, budgetStopNote } from "$lib/ai/usage";
  import { emitUiEvent } from "$lib/palette/events";

  let {
    repoId,
    runId,
    onClose = undefined,
    onPopout = undefined,
  }: {
    repoId: string;
    runId: number;
    /** Closes the run view (main editor only). */
    onClose?: () => void;
    /** Opens this run in its own window. */
    onPopout?: () => void;
  } = $props();

  // Tailwind replacements for the removed scoped styles: chip/icon tones per
  // run-state class plus the shared toolbar-button utilities.
  const chipTone: Record<string, string> = {
    "run-success": "bg-[var(--app-added-bg)] text-[var(--app-added)]",
    "run-failure": "bg-[var(--app-deleted-bg)] text-[var(--app-deleted)]",
    "run-running": "bg-primary/10 text-primary-ink",
    "run-queued": "bg-muted text-muted-foreground",
    "run-cancelled": "bg-muted text-muted-foreground",
    "run-skipped": "bg-muted text-muted-foreground",
    "run-unknown": "bg-muted text-muted-foreground",
  };
  const runTone: Record<string, string> = {
    "run-success": "text-[var(--app-added)]",
    "run-failure": "text-[var(--app-deleted)]",
    "run-running": "text-primary-ink",
    "run-queued": "text-muted-foreground",
    "run-cancelled": "text-muted-foreground",
    "run-skipped": "text-muted-foreground opacity-60",
    "run-unknown": "text-muted-foreground",
  };
  // Pill geometry/type only — border, background, hover and disabled chrome
  // come from the ui Button/Toggle primitives this is passed to as `class`.
  const tb =
    "flex-none gap-1 whitespace-nowrap rounded-full px-2.5 py-px text-ui-micro leading-[1.4] font-normal text-muted-foreground @max-[38rem]:px-2 @max-[38rem]:text-ui-micro";

  /** `null` = combined log of every job. */
  let selectedJobId = $state<number | null>(null);
  /** Selected or targeted step (`job\0step`) to highlight/scroll in the log viewer. */
  let activeStepKey = $state<string | null>(null);
  /** Keep only failed jobs and failed steps in the log request. */
  let failedOnly = $state(false);
  /** Live polling (active runs only). */
  let autoRefresh = $state(true);
  /** Ticks elapsed labels once per second while the run is active. */
  let now = $state(Date.now());
  /** Manual refresh only: background polling must not flicker the toolbar. */
  let manualRefresh = $state(false);

  function jumpToStep(jobName: string, stepName: string): void {
    activeStepKey = `${jobName}\u0000${stepName}`;
  }

  /**
   * E2 §9.4 breadcrumb, "runs" level: the runs list is the forge panel's
   * Actions (Workflows) tab — focus the panel and open that tab.
   */
  function openRunsList(): void {
    emitUiEvent("focus-panel", { panel: "forge", repoId, tab: "actions" });
  }

  const detail = $derived(forgeStore.detailFor(repoId, runId));
  const listRun = $derived(
    forgeStore.runsFor(repoId).find((entry) => entry.database_id === runId) ?? null,
  );
  const run = $derived(detail?.run ?? listRun);
  const jobs = $derived(detail?.jobs ?? []);
  const selectedJob = $derived(
    selectedJobId === null
      ? null
      : (jobs.find((job) => job.database_id === selectedJobId) ?? null),
  );
  const logText = $derived(
    forgeStore.logsFor(repoId, runId, selectedJobId, failedOnly),
  );
  const logLoading = $derived(
    forgeStore.logsLoadingFor(repoId, runId, selectedJobId, failedOnly),
  );
  const logError = $derived(
    forgeStore.logsErrorFor(repoId, runId, selectedJobId, failedOnly),
  );
  const detailLoading = $derived(forgeStore.detailLoadingFor(repoId, runId));
  const detailError = $derived(forgeStore.detailErrorFor(repoId, runId));
  const busy = $derived(forgeStore.isRunBusy(repoId, runId));

  // A run we haven't seen yet is not an active run: polling starts once the
  // first payload arrives (the initial load effect covers the gap), so a
  // finished run's view never fires the finished-edge spuriously on mount.
  const active = $derived(run !== null && runIsActive(run));
  const kind = $derived(run ? runStateKind(run) : "unknown");
  const statusText = $derived(run ? runStateLabel(run) : "Loading");
  const duration = $derived(run ? runElapsedLabel(run, now) : null);
  const updatedAgo = $derived(run ? prAgeLabel(run.updated_at, now) : null);
  const refreshing = $derived(manualRefresh);
  const live = $derived(active && autoRefresh);

  function jobFailed(job: WorkflowJob): boolean {
    return (
      job.conclusion === "failure" ||
      job.conclusion === "timed_out" ||
      job.conclusion === "cancelled" ||
      job.conclusion === "action_required" ||
      job.conclusion === "startup_failure"
    );
  }

  function stepFailed(step: WorkflowStep): boolean {
    return (
      step.conclusion === "failure" ||
      step.conclusion === "timed_out" ||
      step.conclusion === "cancelled" ||
      step.conclusion === "startup_failure"
    );
  }

  /** Metadata handed to the log viewer must match the requested scope. */
  function scopeJob(job: WorkflowJob): WorkflowJob {
    return failedOnly ? { ...job, steps: job.steps.filter(stepFailed) } : job;
  }

  const failedJobs = $derived(jobs.filter(jobFailed));
  const visibleJobs = $derived(
    failedOnly ? jobs.filter(jobFailed) : jobs,
  );
  /** The log viewer only receives metadata for the scope it is showing. */
  const logJobs = $derived(
    selectedJob
      ? [scopeJob(selectedJob)]
      : failedOnly
        ? visibleJobs.map(scopeJob)
        : jobs,
  );
  const jobsDone = $derived(
    jobs.filter((job) => job.status === "completed").length,
  );
  const jobProgressPct = $derived(
    jobs.length === 0 ? 0 : Math.round((jobsDone / jobs.length) * 100),
  );
  const emptyLogText = $derived(
    active
      ? "Logs stream here once GitHub publishes them for the running jobs."
      : failedOnly
        ? "No failed steps were recorded for this selection."
        : "No log output for this selection.",
  );

  // A different run is a different view: drop the previous scope and resume
  // live updates even if the user had paused the last run.
  let viewKey = "";
  /** Whether the run we were watching was active (for the final fetch). */
  let wasActive = false;
  $effect(() => {
    const key = `${repoId}\u0000${runId}`;
    if (key === viewKey) return;
    viewKey = key;
    selectedJobId = null;
    activeStepKey = null;
    failedOnly = false;
    autoRefresh = true;
    manualRefresh = false;
    wasActive = false;
  });

  // Initial load + selection changes. `untrack` keeps the fetch from making
  // the effect depend on the loading state it writes.
  $effect(() => {
    const targetRepo = repoId;
    const id = runId;
    untrack(() => void forgeStore.loadRunDetail(targetRepo, id));
  });

  $effect(() => {
    const targetRepo = repoId;
    const id = runId;
    const jobId = selectedJobId;
    const onlyFailed = failedOnly;
    untrack(() => void forgeStore.loadRunLogs(targetRepo, id, jobId, onlyFailed));
  });

  // Mild polling while the run is active — an E1 scheduler lane
  // (`forge:runview:<repo>:<run>`, 3.5 s): hidden windows skip a beat (the
  // scheduler pauses), and the PAUSE toggle still stops everything (the
  // lane unregisters when `autoRefresh` flips off). The fetches are
  // SILENT: they land in the background without flipping the detail/log
  // entries to `loading`, so neither pane flashes its loading state and
  // the previous jobs/log stay on screen until fresher data arrives
  // (stale-while-revalidate in the store). The job/failed-only scope
  // rides a plain mutable holder the lane work reads untracked, so
  // switching jobs mid-run does not restart the cadence (the old interval
  // re-read its closure the same way). Logs are re-fetched only when the
  // detail's progress signature changed: `gh run view --log` ships the whole
  // run text (MBs for long runs) — refetching it every tick re-serialized
  // the entire log over IPC for the duration of the run.
  let logScope = { jobId: null as number | null, failedOnly: false };
  $effect(() => {
    // Plain-object writes: intentionally NOT reactive — the lane closure
    // below reads the latest scope each tick without re-registering.
    logScope.jobId = selectedJobId;
    logScope.failedOnly = failedOnly;
  });
  $effect(() => {
    if (!autoRefresh) return;
    const targetRepo = repoId;
    const id = runId;
    if (!active) return;
    let lastLogSig = runDetailSignature(forgeStore.detailFor(targetRepo, id));
    const unsubscribe = pollScheduler.register(
      `forge:runview:${targetRepo}:${id}`,
      {
        intervalMs: 3_500,
        work: async () => {
          const detail = await forgeStore.loadRunDetail(targetRepo, id, {
            silent: true,
          });
          if (detail === null) return;
          const sig = runDetailSignature(detail);
          if (sig === lastLogSig) return;
          lastLogSig = sig;
          await forgeStore.loadRunLogs(
            targetRepo,
            id,
            logScope.jobId,
            logScope.failedOnly,
            { silent: true },
          );
        },
      },
    );
    return unsubscribe;
  });

  $effect(() => {
    if (!active) return;
    return retainClock(1_000, (t) => {
      now = t;
    });
  });

  // Final fetch when the run finishes (the poll may stop before the last
  // archive chunk becomes available). Derived from run presence — an unseen
  // run is not an active→finished edge — and reset per view above, so
  // switching to a finished run cannot forge one.
  $effect(() => {
    const isActive = active;
    if (wasActive && !isActive) {
      // Silent like the poll lane: this edge fires while the finished
      // content is already on screen — it refreshes in place, no loading.
      void forgeStore.loadRunDetail(repoId, runId, { silent: true });
      void forgeStore.loadRunLogs(repoId, runId, selectedJobId, failedOnly, {
        silent: true,
      });
    }
    wasActive = isActive;
  });

  // Keep the selection valid when the failed-only filter hides the job.
  $effect(() => {
    if (selectedJobId === null) return;
    const match = jobs.find((job) => job.database_id === selectedJobId);
    if (!match || (failedOnly && !jobFailed(match))) {
      selectedJobId = null;
      activeStepKey = null;
    }
  });

  async function refreshNow(): Promise<void> {
    if (manualRefresh) return;
    manualRefresh = true;
    try {
      await Promise.all([
        forgeStore.loadRunDetail(repoId, runId),
        forgeStore.loadRunLogs(repoId, runId, selectedJobId, failedOnly),
      ]);
    } finally {
      manualRefresh = false;
    }
  }

  // -- M13: AI diagnosis of the failed run --------------------------------------

  /** The last agentic attempt failed post-start — offer a single-shot retry. */
  let diagnoseRetryable = $state(false);

  /** Cap for the log tail sent to the model (the full log can be 1.5 MB). */
  const DIAG_LOG_TAIL_CHARS = 40_000;

  /**
   * diagnose-workflow: run metadata + the loaded log's tail. Agentic-first
   * (chunk 4): when a 2.x opencode path is available the run executes with
   * repo tools on a throwaway session (the agent reads the workflow, the
   * sources it invokes and their recent history itself) and only the
   * TRIMMED log tail rides the prompt; otherwise — and on a pre-start
   * refusal — the single-shot path runs exactly as before.
   */
  async function runDiagnose(
    opts?: AiRunOptions & { forceSingleShot?: boolean },
  ): Promise<FeatureOutcome> {
    // Every invocation supersedes the previous failure's retry offer; a
    // new failure re-arms it below.
    diagnoseRetryable = false;
    const current = run;
    const log = (logText ?? "").trim();
    if (!current || log.length === 0) {
      return Promise.reject(new Error("no log text is loaded for this run yet"));
    }
    const failed = failedJobs.map((job) => `- ${job.name}: ${job.conclusion}`).join("\n");
    const meta = [
      `Workflow: ${current.name} (#${current.number})`,
      `Branch: ${current.head_branch} · Event: ${current.event}`,
      failedJobs.length > 0 ? `Failed jobs:\n${failed}` : "Failed jobs: (see log)",
    ].join("\n");
    const tail = log.length > DIAG_LOG_TAIL_CHARS ? log.slice(-DIAG_LOG_TAIL_CHARS) : log;
    const fallback = async (): Promise<FeatureOutcome> =>
      ai.run("diagnose-workflow", { repoId, runMeta: meta, diff: tail }, undefined, opts);
    // Mode wiring (chunk 5/6): "single-shot" and "off" always take the
    // single-shot path with NO capability probe ("off" hides the button
    // entirely — the {#if} below — so this is a defensive path only);
    // "auto" keeps the agentic-first flow unless this is the forced
    // single-shot retry after a post-start agentic failure.
    if (
      diagnoseExecutionMode(ai.featureMode("diagnose-workflow"), opts?.forceSingleShot === true) !==
      "agentic"
    ) {
      return fallback();
    }
    if (!(await ai.agenticAvailable())) return fallback();
    const built = diagnoseFailureAgenticPrompt(
      "The workflow run",
      meta,
      diagnoseLogTail(log, DIAGNOSE_AGENTIC_LOG_CHARS),
      "workflow",
    );
    let agenticStarted = false;
    let result;
    try {
      ({ result } = await ai.runAgenticWithFallback({
        repoId,
        prompt: built.prompt,
        system: built.system,
        model: opts?.model,
        feature: "diagnose-workflow",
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
    return { kind: "diagnose-workflow", text: result.text, result };
  }

  function onDiagnose(outcome: import("$lib/ai/features").FeatureOutcome): void {
    const current = run;
    const budgetStopped = outcome.result.budgetStopped === true;
    const budgetNote = budgetStopped
      ? ` · ${budgetStopNote(outcome.result.budgetToolCalls ?? 0, outcome.result.elapsedMs)}`
      : "";
    emitUiEvent("ai-show-result", {
      title: `Diagnosis: ${current?.name ?? "workflow run"} #${current?.number ?? ""}`,
      text: outcome.text ?? outcome.result.text,
      // The note already carries the run clock — drop the meta's duplicate.
      meta: `${aiResultMetaWithMode(outcome.result, { seconds: !budgetStopped })}${budgetNote}`,
    });
  }

  function selectJob(id: number | null): void {
    selectedJobId = id;
    activeStepKey = null;
    if (id === null) return;
    const job = jobs.find((entry) => entry.database_id === id);
    if (job) activeStepKey = stepToTarget(job);
  }

  /** The most useful step to reveal when a job is selected. */
  function stepToTarget(job: WorkflowJob): string | null {
    const steps = job.steps;
    const running = steps.find((step) => step.status === "in_progress");
    if (running) return `${job.name}\u0000${running.name}`;
    const queued = steps.find((step) => step.status === "queued");
    if (queued) return `${job.name}\u0000${queued.name}`;
    const failed = steps.find(stepFailed);
    if (failed) return `${job.name}\u0000${failed.name}`;
    return null;
  }

  function toggleFailedOnly(): void {
    failedOnly = !failedOnly;
    activeStepKey = null;
  }

  function toggleAutoRefresh(): void {
    autoRefresh = !autoRefresh;
  }

  async function openOnGitHub(): Promise<void> {
    if (!run) return;
    const ok = await openExternal(run.url);
    if (!ok) toast(`Could not open ${run.url}`, { kind: "error" });
  }

  async function copySha(): Promise<void> {
    if (!run?.head_sha) return;
    try {
      await navigator.clipboard.writeText(run.head_sha);
      toast("Commit SHA copied to the clipboard", { kind: "success" });
    } catch {
      toast("Clipboard is not available", { kind: "error" });
    }
  }

  function errorText(err: unknown): string {
    return describeError(err);
  }

  async function cancelRun(): Promise<void> {
    if (!run) return;
    try {
      await forgeStore.cancelRun(repoId, runId);
      toast(`Cancelled run #${run.number}`, { kind: "success" });
    } catch (err) {
      toast(errorText(err), { kind: "error" });
    }
  }

  async function rerunRun(failed: boolean): Promise<void> {
    if (!run) return;
    try {
      await forgeStore.rerunRun(repoId, runId, failed);
      toast(
        failed ? `Rerunning failed jobs of #${run.number}` : `Rerunning #${run.number}`,
        { kind: "success" },
      );
    } catch (err) {
      toast(errorText(err), { kind: "error" });
    }
  }
</script>

<div class="run-view @container flex h-full min-h-0 min-w-0 flex-col bg-card">
  <header class="run-head flex-none flex flex-col gap-ui-35 border-b border-border bg-popover px-[0.7rem] pt-ui-4 pb-[0.55rem] @max-[38rem]:px-2 @max-[38rem]:pt-ui-35 @max-[38rem]:pb-ui-45">
    <div class="head-top flex min-w-0 items-center gap-ui-4">
      <nav
        class="crumbs flex min-w-0 items-baseline gap-ui-35 text-ui-meta text-muted-foreground"
        aria-label="Runs, jobs and logs"
      >
        <!-- runs → jobs → logs (E2 §9.4): level 1 is the runs list (the
             forge panel's Actions tab), level 2 this run's jobs, level 3
             the log scope shown below. -->
        <Hint label="Open the runs list in the GitHub panel">
          {#snippet child({ props })}
            <button
              class="crumb-runs flex-none cursor-pointer rounded-sm border-none bg-transparent p-0 text-ui-meta text-muted-foreground hover:text-foreground hover:underline underline-offset-2 focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
              {...props}
              type="button"
              onclick={openRunsList}
            >
              Actions
            </button>
          {/snippet}
        </Hint>
        <span class="crumb-sep flex-none opacity-60" aria-hidden="true">/</span>
        {#if selectedJobId !== null}
          <Hint label="Back to all jobs (combined log)">
            {#snippet child({ props })}
              <button
                class="crumb-jobs flex-none min-w-0 max-w-40 cursor-pointer truncate rounded-sm border-none bg-transparent p-0 text-ui-meta text-muted-foreground hover:text-foreground hover:underline underline-offset-2 focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
                {...props}
                type="button"
                onclick={() => selectJob(null)}
              >
                {run?.name ?? "Workflow run"}
              </button>
            {/snippet}
          </Hint>
        {:else}
          <Hint label={run?.name ?? "Workflow run"}>
            {#snippet child({ props })}
              <span class="crumb-current min-w-0 truncate font-medium text-foreground" {...props}>
                {run?.name ?? "Workflow run"}
              </span>
            {/snippet}
          </Hint>
        {/if}
        {#if run}<span class="run-number flex-none font-mono text-ui-micro text-muted-foreground">#{run.number}</span>{/if}
        <span class="crumb-sep flex-none opacity-60" aria-hidden="true">/</span>
        <span class="crumb-logs flex-none max-w-40 truncate text-ui-meta text-muted-foreground">
          {selectedJob ? selectedJob.name : "All jobs"}
        </span>
      </nav>
      <span class="spacer ml-auto"></span>
      {#if onPopout}
        <Hint label="Open this run in its own window">
          {#snippet child({ props })}
            <Button
              class={tb}
              variant="outline"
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
        <Hint label="Close run details">
          {#snippet child({ props })}
            <Button
              class="close {tb} px-1.5 py-px [&_svg:not([class*='size-'])]:size-3"
              variant="outline"
              {...props}
              type="button"
              aria-label="Close run details"
              onclick={onClose}
            >
              <Icon icon={iconClose} size={12} />
            </Button>
          {/snippet}
        </Hint>
      {/if}
    </div>

    <div class="title-row flex min-w-0 flex-wrap items-center gap-ui-45">
      <span class="status-chip flex-none inline-flex items-center gap-1 whitespace-nowrap rounded-full px-2 py-px text-ui-micro font-semibold {chipTone[runStateClass(kind)] ?? "bg-accent text-muted-foreground"}">
        <span class="status-icon text-ui-micro" aria-hidden="true">{runStateIcon(kind)}</span>
        {statusText}
      </span>
      {#if active}
        <span
          class="live-badge flex-none inline-flex items-center gap-ui-3 text-ui-micro font-semibold {autoRefresh
            ? "text-primary-ink"
            : "text-muted-foreground"}"
          class:paused={!autoRefresh}
        >
          <span class="live-dot size-[0.42rem] rounded-full bg-current {autoRefresh ? "animate-pulse" : ""}" aria-hidden="true"></span>
          {autoRefresh ? "Live" : "Paused"}
        </span>
      {/if}
      <h2 class="run-title m-0 min-w-0 text-[0.95rem] font-semibold leading-[1.25] text-foreground [overflow-wrap:anywhere]">{run?.display_title || run?.name || `Run ${runId}`}</h2>
    </div>

    <div class="meta flex flex-wrap items-center gap-x-3 gap-y-[0.35rem] text-ui-micro text-muted-foreground" aria-label="Run metadata">
      {#if run}
        <span class="meta-item inline-flex items-baseline gap-1 whitespace-nowrap">
          <span class="meta-label opacity-75">Trigger</span>
          {workflowEventLabel(run.event)}
        </span>
        {#if run.head_branch}
          <span class="meta-item inline-flex items-baseline gap-1 whitespace-nowrap">
            <span class="meta-label opacity-75">Branch</span>
            <Hint label={run.head_branch}>
              {#snippet child({ props })}
                <code class="branch max-w-64 truncate font-mono text-ui-micro" {...props}>{run.head_branch}</code>
              {/snippet}
            </Hint>
          </span>
        {/if}
        {#if run.head_sha}
          <Hint label="Copy the full commit SHA">
            {#snippet child({ props })}
              <Button
                class="h-auto rounded-sm px-ui-3 font-mono text-ui-micro font-normal text-muted-foreground"
                variant="outline"
                {...props}
                type="button"
                onclick={() => void copySha()}
              >
                {run.head_sha.slice(0, 7)}
              </Button>
            {/snippet}
          </Hint>
        {/if}
        {#if run.attempt > 1}
          <span class="meta-item inline-flex items-baseline gap-1 whitespace-nowrap">attempt {run.attempt}</span>
        {/if}
        {#if duration}
          <Hint label="Elapsed time">
            {#snippet child({ props })}
              <span class="meta-item inline-flex items-baseline gap-1 whitespace-nowrap" {...props}>
                <span class="meta-label opacity-75">{active ? "Running" : "Took"}</span>
                {duration}
              </span>
            {/snippet}
          </Hint>
        {/if}
        {#if updatedAgo}
          <span class="meta-item inline-flex items-baseline gap-1 whitespace-nowrap">
            <span class="meta-label opacity-75">Updated</span>
            {updatedAgo} ago
          </span>
        {/if}
      {:else if detailLoading}
        <span class="meta-item inline-flex items-baseline gap-1 whitespace-nowrap">Loading run metadata…</span>
      {/if}
    </div>

    <div class="actions flex flex-wrap items-center gap-ui-3 @max-[38rem]:gap-ui-2" aria-label="Run actions">
      {#if active}
        <Hint label={autoRefresh ? "Pause live updates" : "Resume live updates"}>
          {#snippet child({ props })}
            <Button
              class={tb}
              variant="outline"
              {...props}
              type="button"
              onclick={toggleAutoRefresh}
            >
              {autoRefresh ? "Pause live" : "Resume live"}
            </Button>
          {/snippet}
        </Hint>
      {/if}
      <Button
        class={tb}
        variant="outline"
        type="button"
        disabled={refreshing}
        onclick={() => void refreshNow()}
      >
        {refreshing ? "Refreshing…" : "Refresh"}
      </Button>
      {#if run}
        {#if active}
          <Button
            class="danger {tb} border-current/45 text-[var(--app-deleted)]"
            variant="outline"
            type="button"
            title="Cancel this run"
            disabled={busy}
            onclick={() => void cancelRun()}
          >
            {busy ? "Cancelling…" : "Cancel"}
          </Button>
        {/if}
        {#if runCanRerun(run)}
          <Button
            class={tb}
            variant="outline"
            type="button"
            title="Rerun all jobs"
            disabled={busy}
            onclick={() => void rerunRun(false)}
          >
            {busy ? "Working…" : "Rerun"}
          </Button>
          {#if runHasFailures(run)}
            <Button
              class={tb}
              variant="outline"
              type="button"
              title="Rerun only the failed jobs"
              disabled={busy}
              onclick={() => void rerunRun(true)}
            >
              Rerun failed
            </Button>
          {/if}
        {/if}
        <!-- M13: AI diagnosis for any failed run (log tail → markdown answer). -->
        {#if runHasFailures(run) && ai.featureMode("diagnose-workflow") !== "off"}
          <AiFeatureButton
            {repoId}
            kind="diagnose-workflow"
            label="AI diagnose"
            title="Diagnose this failed run with AI"
            confirmText={"Send this run's log tail to {backend} for a diagnosis?"}
            errorPrefix="AI diagnose failed"
            gateVisibility={false}
            compact
            disabled={(logText ?? "").trim().length === 0}
            run={runDiagnose}
            retryWithoutTools={diagnoseRetryable
              ? (opts?: AiRunOptions) => runDiagnose({ ...opts, forceSingleShot: true })
              : undefined}
            onResult={onDiagnose}
          />
        {/if}
        <Button class={tb} variant="outline" type="button" onclick={() => void openOnGitHub()}>
          Open on GitHub
        </Button>
      {/if}
    </div>

    {#if detailError && detail}
      <div class="inline-error [overflow-wrap:anywhere] rounded-sm bg-destructive/15 px-2 py-ui-3 text-ui-micro text-destructive" role="alert">
        Could not refresh run details: {detailError}
      </div>
    {/if}
  </header>

  <div class="run-body grid min-h-0 flex-1 grid-cols-[minmax(14rem,19rem)_minmax(0,1fr)] gap-2 p-2 @max-[55rem]:grid-cols-[minmax(0,1fr)] @max-[55rem]:grid-rows-[minmax(7rem,32%)_minmax(0,1fr)] @max-[38rem]:gap-ui-35 @max-[38rem]:p-ui-35 @max-[38rem]:grid-rows-[minmax(6rem,30%)_minmax(0,1fr)]">
    <aside class="jobs-pane flex min-h-0 min-w-0 flex-col overflow-hidden rounded-sm border border-border bg-card @max-[55rem]:min-h-0" aria-label="Workflow jobs">
      <div class="jobs-head flex-none flex flex-wrap items-center gap-ui-4 border-b border-border bg-popover px-2 py-ui-35">
        <h3 class="pane-title m-0 inline-flex min-w-0 items-baseline gap-ui-35 truncate text-xs font-semibold text-foreground">
          Jobs
          {#if jobs.length > 0}<span class="pane-count rounded-full bg-accent px-ui-35 text-ui-micro font-medium text-muted-foreground">{jobs.length}</span>{/if}
        </h3>
        {#if active && jobs.length > 0}
          <Hint label={`${jobsDone} of ${jobs.length} jobs finished`}>
            {#snippet child({ props })}
              <span
                class="job-progress inline-flex items-center gap-ui-3 whitespace-nowrap text-ui-micro text-muted-foreground"
                {...props}
              >
                <span class="job-progress-track block h-[0.3rem] w-[3.2rem] overflow-hidden rounded-full bg-accent" aria-hidden="true">
                  <span class="job-progress-fill block h-full bg-primary transition-[width] duration-[0.35s] ease-out [border-radius:inherit]" style="width: {jobProgressPct}%"></span>
                </span>
                <span class="job-progress-label [font-variant-numeric:tabular-nums]">{jobsDone}/{jobs.length}</span>
              </span>
            {/snippet}
          </Hint>
        {/if}
        {#if failedJobs.length > 0 || failedOnly}
          <Hint label="Show failed jobs and only failed steps in the log">
            {#snippet child({ props })}
              <Toggle
                class="{tb} {failedOnly ? "border-transparent bg-accent text-accent-foreground" : ""} focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-primary focus-visible:ring-0"
                {...props}
                pressed={failedOnly}
                onPressedChange={() => toggleFailedOnly()}
              >
                Failed only
                <span class="filter-count rounded-full bg-current/15 px-ui-3 text-ui-micro">{failedJobs.length}</span>
              </Toggle>
            {/snippet}
          </Hint>
        {/if}
      </div>

      {#if detailLoading && !detail}
        <div class="pane-state flex min-h-0 flex-1 flex-col items-center justify-center gap-ui-4 p-4 text-center text-xs text-muted-foreground" aria-live="polite">
          <span class="state-spinner size-4 animate-spin rounded-full border-2 border-border border-t-primary" aria-hidden="true"></span>
          <p class="m-0">Loading jobs…</p>
        </div>
      {:else if detailError && !detail}
        <div class="pane-state flex min-h-0 flex-1 flex-col items-center justify-center gap-ui-4 p-4 text-center text-xs text-muted-foreground" role="alert">
          <p class="m-0">Could not load this run.</p>
          <p class="state-hint m-0 max-w-[18rem] text-ui-micro leading-[1.4] opacity-85 [overflow-wrap:anywhere]">{detailError}</p>
          <Button class={tb} variant="outline" type="button" onclick={() => void refreshNow()}>
            Try again
          </Button>
        </div>
      {:else if !detail && !listRun}
        <div class="pane-state flex min-h-0 flex-1 flex-col items-center justify-center gap-ui-4 p-4 text-center text-xs text-muted-foreground" aria-live="polite">
          <p class="m-0">This run is no longer available.</p>
          <p class="state-hint m-0 max-w-[18rem] text-ui-micro leading-[1.4] opacity-85 [overflow-wrap:anywhere]">
            It may have been removed, or the run list has not loaded yet.
          </p>
        </div>
      {:else}
        <div class="jobs-list flex min-h-0 flex-1 flex-col gap-ui-1 overflow-y-auto p-1" role="group" aria-label="Jobs in this run">
          <Hint label="Show the combined log of every job">
            {#snippet child({ props })}
              <button
                class="job-row all mb-ui-15 grid w-full cursor-pointer grid-cols-[auto_minmax(0,1fr)_auto] items-center gap-ui-45 rounded-none border border-transparent border-b-border bg-transparent px-2 pb-ui-4 pt-ui-3 text-left text-inherit hover:bg-accent focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary {selectedJobId === null
                  ? "border-primary bg-primary/10"
                  : ""}"
                class:selected={selectedJobId === null}
                {...props}
                type="button"
                aria-pressed={selectedJobId === null}
                onclick={() => selectJob(null)}
              >
                <span class="job-bullet all-bullet inline-flex size-5 flex-none items-center justify-center rounded-full bg-accent text-ui-micro text-muted-foreground" aria-hidden="true">▤</span>
                <span class="job-main flex min-w-0 flex-col">
                  <span class="job-name truncate text-[0.74rem] font-medium text-foreground">All jobs</span>
                  <span class="job-sub truncate text-ui-meta text-muted-foreground">
                    {failedOnly ? "Failed steps across the run" : "Combined log"}
                  </span>
                </span>
              </button>
            {/snippet}
          </Hint>

          {#if visibleJobs.length === 0}
            <p class="pane-note m-[0.5rem_0.4rem] text-ui-micro text-muted-foreground">
              {failedOnly
                ? "No failed jobs in this run."
                : "No jobs reported for this run."}
            </p>
          {/if}

          {#each visibleJobs as job (job.database_id)}
            {@const jobKind = runStateKind({
              status: job.status,
              conclusion: job.conclusion,
            })}
            {@const jobDuration = activityDurationLabel(
              job.started_at,
              job.completed_at,
              job.status,
              now,
            )}
            <Hint label={`Show the log of ${job.name}`}>
              {#snippet child({ props })}
                <button
                  class="job-row grid w-full cursor-pointer grid-cols-[auto_minmax(0,1fr)_auto] items-center gap-ui-45 rounded-sm border border-transparent bg-transparent px-2 py-ui-3 text-left text-inherit hover:bg-accent focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary {selectedJobId === job.database_id
                    ? "border-primary bg-primary/10"
                    : ""}"
                  class:selected={selectedJobId === job.database_id}
                  {...props}
                  type="button"
                  aria-pressed={selectedJobId === job.database_id}
                  onclick={() => selectJob(job.database_id)}
                >
                  <span
                    class="job-bullet inline-flex size-5 flex-none items-center justify-center rounded-full text-ui-micro {stepStateClass(job.conclusion, job.status)} {runTone[stepStateClass(job.conclusion, job.status)] ?? "text-muted-foreground"}"
                    aria-hidden="true"
                  >
                    {runStateIcon(jobKind)}
                  </span>
                  <span class="job-main flex min-w-0 flex-col">
                    <span class="job-name truncate text-[0.74rem] font-medium text-foreground">{job.name}</span>
                    <span class="job-sub truncate text-ui-meta text-muted-foreground">
                      {stepStateLabel(job.conclusion, job.status)}
                      {#if jobDuration} · {jobDuration}{/if}
                    </span>
                  </span>
                  <span class="job-status whitespace-nowrap text-ui-micro {stepStateClass(job.conclusion, job.status)} {runTone[stepStateClass(job.conclusion, job.status)] ?? "text-muted-foreground"}">
                    {stepStateLabel(job.conclusion, job.status)}
                  </span>
                </button>
              {/snippet}
            </Hint>

            {#if selectedJobId === job.database_id && job.steps.length > 0}
              <ol class="steps m-0 list-none flex flex-col gap-ui-1 border-l-2 border-border pb-ui-1 pl-2 pt-ui-1 ml-[0.6rem] mb-1 mt-ui-1" aria-label={`Steps in ${job.name}`}>
                {#each job.steps as step (step.number)}
                  {@const stepKind = runStateKind({
                    status: step.status,
                    conclusion: step.conclusion,
                  })}
                  {@const stepDuration = activityDurationLabel(
                    step.started_at,
                    step.completed_at,
                    step.status,
                    now,
                  )}
                  {@const stepKeyStr = `${job.name}\u0000${step.name}`}
                  <li class="step-item m-0 p-0">
                    <Hint label={`Jump to ${step.name} logs`}>
                      {#snippet child({ props })}
                        <button
                          class="step-row-btn group flex w-full cursor-pointer items-center gap-ui-4 rounded-sm border px-2 py-0.5 text-left text-ui-micro text-inherit transition-[background-color,border-color] duration-150 hover:border-border hover:bg-accent focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-primary {activeStepKey === stepKeyStr
                            ? "border-primary bg-primary/[0.14] font-medium"
                            : "border-transparent bg-transparent"}"
                          class:active={activeStepKey === stepKeyStr}
                          {...props}
                          type="button"
                          onclick={() => jumpToStep(job.name, step.name)}
                        >
                          <span
                            class="step-icon w-[0.8rem] flex-none text-center text-ui-micro {stepStateClass(step.conclusion, step.status)} {runTone[stepStateClass(step.conclusion, step.status)] ?? "text-muted-foreground"}"
                            aria-hidden="true"
                          >
                            {runStateIcon(stepKind)}
                          </span>
                          <Hint label={step.name}>
                            {#snippet child({ props })}
                              <span class="step-name min-w-0 flex-1 truncate text-foreground" {...props}>{step.name}</span>
                            {/snippet}
                          </Hint>
                          <span class="step-meta flex-none text-ui-micro text-muted-foreground opacity-90">
                            {stepStateLabel(step.conclusion, step.status)}
                            {#if stepDuration} · {stepDuration}{/if}
                          </span>
                          <span class="step-jump-icon flex-none text-ui-micro text-muted-foreground opacity-0 transition-[opacity,transform] duration-150 group-hover:translate-x-[2px] group-hover:opacity-80 {activeStepKey === stepKeyStr ? "translate-x-[2px] opacity-80" : ""}" aria-hidden="true">→</span>
                        </button>
                      {/snippet}
                    </Hint>
                  </li>
                {/each}
              </ol>
            {/if}
          {/each}
        </div>
      {/if}
    </aside>

    <section class="log-pane flex min-h-0 min-w-0 flex-col overflow-hidden rounded-sm border border-border bg-card" aria-label="Workflow log">
      <div class="log-head flex-none flex flex-wrap items-center gap-ui-4 border-b border-border bg-popover px-2 py-ui-35">
        <h3 class="pane-title m-0 inline-flex min-w-0 items-baseline gap-ui-35 truncate text-xs font-semibold text-foreground">
          {selectedJob ? selectedJob.name : "All jobs"}
          {#if failedOnly}<span class="scope-chip rounded-full bg-muted px-2 text-ui-micro font-medium text-muted-foreground">failed steps</span>{/if}
        </h3>
        {#if live}
          <span class="live-badge small flex-none inline-flex items-center gap-ui-3 text-ui-micro font-medium text-primary-ink">
            <span class="live-dot size-[0.42rem] animate-pulse rounded-full bg-current" aria-hidden="true"></span>
            Live
          </span>
        {:else if active}
          <span class="paused-chip flex-none rounded-full bg-accent px-2 text-ui-micro text-muted-foreground">Paused</span>
        {/if}
        <span class="spacer ml-auto"></span>
        {#if selectedJob}
          <Hint label="Back to the combined log">
            {#snippet child({ props })}
              <Button
                class={tb}
                variant="outline"
                {...props}
                type="button"
                onclick={() => selectJob(null)}
              >
                All jobs
              </Button>
            {/snippet}
          </Hint>
        {/if}
      </div>

      <div class="log-body flex min-h-0 flex-1 p-ui-4">
        <!-- Remount per run so search, collapse state, and tailing do not leak
             from the previously opened run into this one. -->
        {#key `${repoId}:${runId}`}
          <WorkflowLogViewer
            text={logText}
            jobs={logJobs}
            loading={logLoading}
            error={logError}
            live={live}
            liveConsole={active}
            onOpenLive={() => void openOnGitHub()}
            emptyText={emptyLogText}
            targetStepKey={activeStepKey}
            downloadName={logDownloadName(
              run?.number ?? runId,
              run?.name ?? "workflow",
              selectedJob?.name ?? null,
            )}
          />
        {/key}
      </div>
    </section>
  </div>
</div>
