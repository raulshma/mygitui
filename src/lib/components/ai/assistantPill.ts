/**
 * Floating-assistant status pill (ADR 0012) — pure selection + text.
 *
 * The collapsed FAB becomes a pill while a run needs attention.
 * Priority: pending approval > unread error > running in the current
 * context repo > running in a background repo > unread done/cancelled.
 * Done/error pills expire (the host's deadline map) into a dot on the
 * icon; expired candidates still count for that dot but never win the
 * pill over a live run.
 *
 * Scope: pending approvals from ANY agentic job participate — chat and
 * the diagnose features alike — because the Activity tab now renders
 * live approval cards for any job, so the pill is always actionable
 * (this closes the diagnose dead-end where approvals auto-rejected
 * with no interactive surface). Running/error/done pill states stay
 * chat-only; other features keep their status-bar rows.
 */
import type { AiJob, AiJobRecord } from "$lib/ai/jobs.svelte";
import { AGENTIC_ASK_TIMEOUT_MS } from "$lib/ai/agenticRun.svelte";
import { aiElapsedLabel, aiPhaseLabel, type AiFeatureTag } from "$lib/ai/registry";
import type { AssistantPillConfig } from "$lib/ai/types";

export type AssistantPillKind = "approval" | "error" | "running" | "done";

export interface AssistantPillSelection {
  kind: AssistantPillKind;
  root: string;
  repoId: string;
  repoName: string | null;
  /**
   * Owning feature. Approvals may come from any agentic feature
   * (non-`chat` approvals open the Activity tab's live cards; `chat`
   * approvals open Chat); every other kind is `chat`.
   */
  feature: AiFeatureTag;
  job: AiJob | null;
  record: AiJobRecord | null;
  /** Pending approval count (`kind === "approval"`). */
  approvalCount: number;
  /** Epoch ms the oldest pending approval auto-rejects (`kind === "approval"`). */
  approvalExpiresAt: number | null;
}

export interface AssistantPillResult {
  pill: AssistantPillSelection | null;
  /** Root whose terminal chat run finished unseen (dot on the icon when no pill shows). */
  unseenDotRoot: string | null;
}

export interface AssistantPillInput {
  jobs: readonly AiJob[];
  history: readonly AiJobRecord[];
  /** Context repo root (binding target before any pill override). */
  currentRoot: string | null;
  /** Last seen terminal chat job id per root. */
  seenJobIds: Readonly<Record<string, string>>;
  /** Root → terminal-pill expiry (epoch ms) for that root's current unseen record. */
  pillDeadlines: Readonly<Record<string, number>>;
  now: number;
}

function approvalOf(job: AiJob): { count: number; expiresAt: number } | null {
  const pending = job.agentic?.controller.pending ?? [];
  if (pending.length === 0) return null;
  const oldest = Math.min(...pending.map((p) => p.askedAt));
  return { count: pending.length, expiresAt: oldest + AGENTIC_ASK_TIMEOUT_MS };
}

export function selectAssistantPill(input: AssistantPillInput): AssistantPillResult {
  const chatJobs = input.jobs.filter((j) => j.feature === "chat" && j.root !== null);

  // Unseen terminal runs, newest per root (history is newest-first). The
  // newest unseen record per root is that root's candidate; an expired
  // candidate only feeds the dot.
  const unseenByRoot = new Map<string, AiJobRecord>();
  for (const record of input.history) {
    if (record.feature !== "chat" || record.root === null) continue;
    if (input.seenJobIds[record.root] === record.id) continue;
    if (!unseenByRoot.has(record.root)) unseenByRoot.set(record.root, record);
  }
  const dotRecord = [...unseenByRoot.values()].sort((a, b) => b.startedAt - a.startedAt)[0] ?? null;
  const liveTerminals = [...unseenByRoot.values()].filter((record) => {
    const deadline = input.pillDeadlines[record.root!];
    return deadline === undefined || input.now < deadline;
  });

  const byContextFirst = <T extends { root: string | null; startedAt: number }>(a: T, b: T): number => {
    const aCurrent = a.root !== null && a.root === input.currentRoot ? 0 : 1;
    const bCurrent = b.root !== null && b.root === input.currentRoot ? 0 : 1;
    return aCurrent - bCurrent || b.startedAt - a.startedAt;
  };

  const base = (job: AiJob): AssistantPillSelection => ({
    kind: "running",
    root: job.root!,
    repoId: job.repoId,
    repoName: job.repoName,
    feature: job.feature,
    job,
    record: null,
    approvalCount: 0,
    approvalExpiresAt: null,
  });

  // 1. Pending approvals from ANY agentic job (earliest expiry wins;
  // context repo breaks ties) — approvals are the one universal pill
  // state: they are time-boxed (120s auto-reject) and actionable from
  // the Activity tab's live cards regardless of feature.
  const approvals = input.jobs
    .filter((j) => j.root !== null)
    .map((job) => ({ job, approval: approvalOf(job) }))
    .filter((x): x is { job: AiJob; approval: { count: number; expiresAt: number } } => x.approval !== null)
    .sort((a, b) => a.approval.expiresAt - b.approval.expiresAt || byContextFirst(a.job, b.job));
  if (approvals.length > 0) {
    const { job, approval } = approvals[0]!;
    return {
      pill: { ...base(job), kind: "approval", approvalCount: approval.count, approvalExpiresAt: approval.expiresAt },
      unseenDotRoot: dotRecord?.root ?? null,
    };
  }

  // 2. Unread errors.
  const error = liveTerminals.filter((r) => r.status === "error").sort(byContextFirst)[0];
  if (error) {
    return {
      pill: {
        kind: "error",
        root: error.root!,
        repoId: error.repoId,
        repoName: error.repoName,
        feature: error.feature,
        job: null,
        record: error,
        approvalCount: 0,
        approvalExpiresAt: null,
      },
      unseenDotRoot: dotRecord?.root ?? null,
    };
  }

  // 3. Running chat turns (context repo first, then most recent).
  const running = [...chatJobs].sort(byContextFirst)[0];
  if (running) {
    return { pill: base(running), unseenDotRoot: dotRecord?.root ?? null };
  }

  // 4. Unread done/cancelled.
  const done = liveTerminals.sort(byContextFirst)[0];
  if (done) {
    return {
      pill: {
        kind: "done",
        root: done.root!,
        repoId: done.repoId,
        repoName: done.repoName,
        feature: done.feature,
        job: null,
        record: done,
        approvalCount: 0,
        approvalExpiresAt: null,
      },
      unseenDotRoot: dotRecord?.root ?? null,
    };
  }

  return { pill: null, unseenDotRoot: dotRecord?.root ?? null };
}

// ---------------------------------------------------------------------------
// Pill text
// ---------------------------------------------------------------------------

/** Collapses whitespace and keeps the LAST `max` chars (the freshest tail). */
export function tailPreview(text: string, max = 80): string {
  const flat = text.replace(/\s+/g, " ").trim();
  if (flat.length <= max) return flat;
  return `…${flat.slice(-max)}`;
}

function latestToolName(job: AiJob): string | null {
  const steps = job.agentic?.controller.steps ?? [];
  for (let i = steps.length - 1; i >= 0; i -= 1) {
    const step = steps[i]!;
    if (step.name) return step.name;
  }
  return null;
}

function phaseSegment(job: AiJob): string {
  const controller = job.agentic?.controller ?? null;
  if (controller !== null) {
    if (controller.compaction !== null) return "Compacting context";
    if (controller.retry !== null) return `Retrying (attempt ${controller.retry.attempt})`;
    if (controller.sessionStatus === "retry") return "Retrying";
    const lastReasoning = controller.reasoningParts[controller.reasoningParts.length - 1];
    if (lastReasoning !== undefined && !lastReasoning.done && lastReasoning.text.trim().length > 0) {
      return "Thinking";
    }
  }
  return job.message ?? aiPhaseLabel(job.phase) ?? "Generating";
}

function tokenTotal(job: AiJob): number {
  const usage = job.agentic?.controller.liveUsage ?? job.usage;
  if (usage === null) return 0;
  return usage.totalTokens ?? (usage.inputTokens ?? 0) + (usage.outputTokens ?? 0);
}

/**
 * The rotating main-slot segments for a running job, in priority order:
 * current tool → streamed-reply tail → reasoning tail → phase → tokens.
 * Only enabled-and-active segments appear; the phase segment always
 * does, so the list is never empty.
 */
export function pillMainSegments(
  job: AiJob,
  config: Required<AssistantPillConfig>,
  now: number,
): string[] {
  const segments: string[] = [];
  const controller = job.agentic?.controller ?? null;

  if (config.toolUsage && controller !== null) {
    const name = latestToolName(job);
    if (name !== null) segments.push(name);
  }
  if (config.streamPreview && job.streamedText !== null && job.streamedText.trim().length > 0) {
    segments.push(tailPreview(job.streamedText));
  }
  if (config.reasoningPreview && controller !== null) {
    const last = controller.reasoningParts[controller.reasoningParts.length - 1];
    if (last !== undefined && last.text.trim().length > 0) segments.push(tailPreview(last.text));
  }
  segments.push(phaseSegment(job));
  if (config.tokens) {
    const total = tokenTotal(job);
    if (total > 0) segments.push(`${total.toLocaleString()} tokens`);
  }
  void now;
  return segments;
}

/** Fixed suffix slots: elapsed and tool-call count (`3/40`), when enabled. */
export function pillSuffixSegments(
  job: AiJob,
  config: Required<AssistantPillConfig>,
  now: number,
): string[] {
  const parts: string[] = [];
  if (config.elapsed) parts.push(aiElapsedLabel(now - job.startedAt));
  if (config.toolUsage && job.agentic !== null) {
    const budget = job.agentic.controller.budgetView(now);
    if (budget.toolCalls > 0) parts.push(`${budget.toolCalls}/${budget.maxToolCalls}`);
  }
  return parts;
}

/** `M:SS` countdown for an approval expiry (clamped at 0:00). */
export function approvalCountdown(expiresAt: number, now: number): string {
  const totalSeconds = Math.max(0, Math.floor((expiresAt - now) / 1000));
  const minutes = Math.floor(totalSeconds / 60);
  const seconds = totalSeconds % 60;
  return `${minutes}:${String(seconds).padStart(2, "0")}`;
}
