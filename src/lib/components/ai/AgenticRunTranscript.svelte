<script lang="ts">
  /**
   * Agentic-run progress transcript (ADR 0001 amendment): the live
   * tool-call window, collapsible reasoning stream, tool rows with
   * expandable input/progress/output tails, shell + skill activity,
   * retry/compaction status, live token usage, the run's pending
   * approval cards (oldest first, one decision per card — deliberately
   * no approve-all), the budget indicator and an optional run-cancel.
   * Bound to the job's agentic runtime — reads the controller's
   * reactive state directly, so rows appear as events land.
   *
   * With `snapshot` (a finished chat bubble's frozen progress) it
   * renders the same rows after the run ends — no approvals, budget
   * or cancel. Renders nothing for a job without an agentic runtime
   * and without a snapshot (plain feature/chat runs).
   *
   * Embedded inside the live-turn bubble of the AssistantPanel (now
   * floating-hosted, ADR 0012), and under settled agentic bubbles.
   */
  import AgenticApprovalCard from "./AgenticApprovalCard.svelte";
  import { agenticStepViews } from "$lib/ai/agenticRun.svelte";
  import type { AgenticProgressSnapshot } from "$lib/ai/agenticRun.svelte";
  import type { AiJob } from "$lib/ai/jobs.svelte";
  import { aiElapsedLabel } from "$lib/ai/registry";

  let {
    job,
    snapshot,
    now,
    onCancel,
  }: {
    job?: AiJob;
    /** Frozen progress of a finished turn (settled bubbles). */
    snapshot?: AgenticProgressSnapshot;
    /** Parent ticker (epoch ms) — elapsed, countdowns. */
    now: number;
    /** Run cancel (parent-owned; the panel/chat surface has its own). */
    onCancel?: () => void;
  } = $props();

  const controller = $derived(job?.agentic?.controller ?? null);
  const views = $derived(
    controller !== null ? agenticStepViews(controller.steps) : (snapshot?.steps ?? []),
  );
  const budget = $derived(controller?.budgetView(now) ?? null);
  const pending = $derived(controller?.pending ?? []);
  const reasoningText = $derived(
    controller !== null
      ? (controller.reasoningParts[controller.reasoningParts.length - 1]?.text ?? "")
      : (snapshot?.reasoning ?? ""),
  );
  const reasoningDone = $derived(
    controller !== null
      ? (controller.reasoningParts[controller.reasoningParts.length - 1]?.done ?? true)
      : true,
  );
  const shells = $derived(controller !== null ? controller.shells : (snapshot?.shells ?? []));
  const skills = $derived(controller !== null ? controller.skills : (snapshot?.skills ?? []));
  const liveUsage = $derived(controller?.liveUsage ?? null);
  const retry = $derived(controller?.retry ?? null);
  const compaction = $derived(controller?.compaction ?? null);
  const retryInMs = $derived(retry !== null ? Math.max(0, retry.at - now) : 0);
  const budgetLabel = $derived.by(() => {
    if (budget === null) return null;
    if (budget.budgetStopped && budget.budgetReason === "tool-calls") return "tool-call cap reached";
    if (budget.budgetStopped && budget.budgetReason === "wall-clock") return "time cap reached";
    return null;
  });
  const usageLabel = $derived.by(() => {
    if (liveUsage === null) return null;
    const total =
      liveUsage.totalTokens ??
      (liveUsage.inputTokens ?? 0) + (liveUsage.outputTokens ?? 0);
    return total > 0 ? `${total.toLocaleString()} tokens` : null;
  });

  let expanded = $state<Record<string, boolean>>({});
  function hasDetail(view: { inputText?: string; outputTail?: string }): boolean {
    return (
      (view.inputText !== undefined && view.inputText.length > 0) ||
      (view.outputTail !== undefined && view.outputTail.length > 0)
    );
  }
  function toggleExpanded(id: string): void {
    expanded = { ...expanded, [id]: expanded[id] !== true };
  }
</script>

{#if controller !== null || snapshot !== undefined}
  <div
    class="agentic flex flex-col gap-1.5 border-t border-border pt-1.5"
    role="log"
    aria-label="Agent tool transcript"
  >
    {#if budget !== null}
      <p class="m-0 flex items-baseline gap-2 text-ui-micro text-muted-foreground">
        <span class="min-w-0 flex-1">
          {budget.toolCalls}/{budget.maxToolCalls} tool calls ·
          {aiElapsedLabel(budget.elapsedMs)} of {aiElapsedLabel(budget.maxWallClockMs)} budget
          {#if usageLabel !== null}· {usageLabel}{/if}
        </span>
        {#if budgetLabel !== null}
          <span class="flex-none font-medium text-yellow-600">{budgetLabel}</span>
        {/if}
      </p>
    {/if}
    {#if retry !== null}
      <p class="m-0 text-ui-micro text-amber-600 dark:text-amber-400" role="status">
        Retrying (attempt {retry.attempt}) in {aiElapsedLabel(retryInMs)} — {retry.message}
      </p>
    {/if}
    {#if compaction !== null}
      <p class="m-0 text-ui-micro text-muted-foreground" role="status">
        Compacting context{#if compaction !== "running"}: {compaction}{/if}…
      </p>
    {/if}
    {#if reasoningText.length > 0}
      <details open={!reasoningDone}>
        <summary
          class="cursor-pointer text-ui-micro text-muted-foreground hover:text-foreground"
        >
          Reasoning
        </summary>
        <p
          class="m-0 mt-0.5 max-h-40 overflow-y-auto text-ui-micro whitespace-pre-wrap text-muted-foreground"
        >
          {reasoningText}
        </p>
      </details>
    {/if}
    {#if views.length > 0}
      <ul class="steps m-0 flex list-none flex-col gap-px p-0" aria-label="Tool calls">
        {#each views as view (view.id)}
          <li class="flex flex-col text-ui-micro">
            <span class="flex items-baseline gap-1.5">
              {#if view.sessionID}
                <span class="flex-none text-muted-foreground" title={view.sessionID}>subagent</span>
              {/if}
              <span class="flex-none font-medium text-foreground">{view.tool}</span>
              <span
                class="min-w-0 flex-1 truncate font-mono text-muted-foreground"
                title={view.args}
                >{view.args}</span
              >
              <span
                class="flex-none tabular-nums {view.status === 'failed'
                  ? 'text-destructive'
                  : view.status === 'ok'
                    ? 'text-muted-foreground'
                    : 'text-primary-ink'}"
              >
                {view.status === "called" ? "running" : view.status}
              </span>
              {#if hasDetail(view)}
                <button
                  type="button"
                  class="flex-none cursor-pointer rounded-sm px-0.5 text-muted-foreground hover:bg-accent hover:text-accent-foreground focus-visible:outline-2 focus-visible:outline-primary"
                  aria-expanded={expanded[view.id] === true}
                  aria-label={`Toggle detail for ${view.tool}`}
                  onclick={() => toggleExpanded(view.id)}
                >
                  {expanded[view.id] === true ? "▾" : "▸"}
                </button>
              {/if}
            </span>
            {#if expanded[view.id] === true}
              {#if view.inputText}
                <pre
                  class="m-0 mt-0.5 max-h-32 overflow-auto font-mono text-ui-micro whitespace-pre-wrap text-muted-foreground [overflow-wrap:anywhere]">{view.inputText}</pre>
              {/if}
              {#if view.outputTail}
                <pre
                  class="m-0 mt-0.5 max-h-32 overflow-auto font-mono text-ui-micro whitespace-pre-wrap text-muted-foreground [overflow-wrap:anywhere]">{view.outputTail}</pre>
              {/if}
            {/if}
          </li>
        {/each}
      </ul>
    {/if}
    {#if shells.length > 0}
      <ul class="m-0 flex list-none flex-col gap-px p-0" aria-label="Shell activity">
        {#each shells as shell (shell.id)}
          <li class="flex items-baseline gap-1.5 text-ui-micro">
            <span class="flex-none font-medium text-foreground">shell</span>
            <span
              class="min-w-0 flex-1 truncate font-mono text-muted-foreground"
              title={shell.command}>{shell.command}</span
            >
            <span class="flex-none tabular-nums text-muted-foreground">
              {shell.status}{shell.exit !== null ? ` · exit ${shell.exit}` : ""}
            </span>
          </li>
        {/each}
      </ul>
    {/if}
    {#if skills.length > 0}
      <p class="m-0 text-ui-micro text-muted-foreground">
        Skills: {skills.join(", ")}
      </p>
    {/if}
    {#if controller !== null}
      {#each pending as approval, i (approval.requestID)}
        <AgenticApprovalCard {approval} {controller} {now} firstPending={i === 0} />
      {/each}
    {/if}
    {#if onCancel}
      <button
        class="self-start rounded-sm px-1 py-px text-ui-micro text-foreground underline hover:bg-accent focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
        type="button"
        onclick={onCancel}
      >
        Cancel run
      </button>
    {/if}
  </div>
{/if}
