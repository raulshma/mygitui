/**
 * AI job store (M13, lane T1) — the transparency engine.
 *
 * Every AI run (feature or chat) becomes a first-class {@link AiJob} with
 * a visible lifecycle `queued → gathering → prompting → generating →
 * parsing → done | cancelled | error`. The store is the single place the
 * rest of the app observes:
 *
 *   - the status bar renders one row per entry in `active` (phase,
 *     elapsed, cancel — the same treatment git ops get from `op-progress`);
 *   - feature buttons read phase/elapsed for tooltips;
 *   - the assistant panel's Activity tab lists `history` with usage.
 *
 * Active jobs are reactive `$state` (deep) so incremental mutations —
 * phase updates, streamed text — re-render consumers (streamed deltas are
 * coalesced per animation frame before they land). Terminal states are
 * moved to a capped `history` ring (newest first) persisted under
 * `mygitui.ai.activity` in the versioned envelope
 * (`$lib/state/persist`). Stored text is capped (responses 20k, prompt
 * previews 2k) and never contains secrets — prompts are git data and
 * instructions only, per `features.ts` guardrails.
 *
 * Elapsed time is NOT ticked here: consumers derive it from `startedAt`
 * with their own 1s `now` ticker (the WorkflowRunView pattern), so an
 * idle store costs nothing.
 *
 * Lives in a `.svelte.ts` module because `$state` only compiles there.
 * Tests construct isolated instances with an in-memory storage.
 */

import { loadVersioned, writeEnvelope } from "$lib/state/persist";
import type { StorageLike } from "$lib/state/persist";
import { agenticStepViews } from "./agenticRun.svelte";
import type {
  AgenticApprovalSummary,
  AgenticBudgetReason,
  AgenticRunController,
  AgenticStepView,
} from "./agenticRun.svelte";
import type { AiBackend, AiJobPhase, AiUsage } from "./types";
import type { AiFeatureTag } from "./registry";

// Re-exported for consumers that think of jobs as the source of these.
export type { AiJobPhase, AiUsage } from "./types";

/** Terminal status of a history record. */
export type AiJobStatus = "done" | "cancelled" | "error";

/** Cap for a stored/live agentic transcript (newest steps kept). */
export const JOB_AGENTIC_STEP_CAP = 50;

/**
 * Streamed-delta flush window (ms): token chunks arrive 50–200/s and each
 * used to land as its own deep-reactive write to `streamedText`. Chunks
 * buffer in a plain string and land in one write per animation frame, with
 * this timer as the backstop for hidden windows (where rAF pauses).
 */
export const JOB_STREAM_FLUSH_MS = 40;

/**
 * Live agentic runtime attached to an in-flight job (agentic runs only,
 * bound via {@link AiJobStore.bindAgentic} once the run's session exists).
 * The controller's reactive state (`pending`, `steps`, `summary`,
 * `budgetStopped`) is read THROUGH this reference by the transcript and
 * approval cards — no copies, so cards update as controller events fire.
 */
export interface AiJobAgentic {
  controller: AgenticRunController;
}

/** One in-flight AI run (reactive; mutate only via {@link AiJobTicket}). */
export interface AiJob {
  id: string;
  repoId: string;
  /**
   * Repo root at start time (`null` when the caller could not resolve
   * one). The floating assistant's status pill keys runs by root —
   * the stable per-repo identity — so chat runs always carry it.
   */
  root: string | null;
  /** Tab name at start time (`null` when the tab is already gone). */
  repoName: string | null;
  /** Which feature (or `"chat"`) this run serves. */
  feature: AiFeatureTag;
  phase: AiJobPhase;
  /** Human phase detail ("reading staged diff"), `null` when none. */
  message: string | null;
  /** Epoch ms when the run began. */
  startedAt: number;
  /** Progressive output while streaming (`null` until the first delta). */
  streamedText: string | null;
  backend: AiBackend | null;
  model: string | null;
  /** Name of the machine the run was sent to (AI-machine routing). */
  machine: string | null;
  usage: AiUsage | null;
  error: string | null;
  /** Live agentic runtime; `null` until the run's session exists. */
  agentic: AiJobAgentic | null;
}

/** One finished AI run (frozen summary; the Activity tab's rows). */
export interface AiJobRecord {
  id: string;
  repoId: string;
  /** Repo root at start time (`null` on records persisted before root tracking). */
  root: string | null;
  repoName: string | null;
  feature: AiFeatureTag;
  status: AiJobStatus;
  startedAt: number;
  /** Wall-clock duration of the whole run. */
  elapsedMs: number;
  backend: AiBackend | null;
  model: string | null;
  /**
   * Name of the machine the run was sent to (AI-machine routing; `null`
   * on records from before machines were tracked).
   */
  machine: string | null;
  usage: AiUsage | null;
  /** Safe failure message when `status === "error"`. */
  error: string | null;
  /** Final generated text, capped at {@link JOB_TEXT_CAP}. */
  text: string | null;
  /** Start of the prompt (what was sent), capped at {@link JOB_PROMPT_PREVIEW_CAP}. */
  promptPreview: string | null;
  /**
   * Agentic transcript snapshot (agentic runs only; `null` otherwise):
   * capped step views, approval tallies and the budget outcome.
   */
  agentic: AiJobRecordAgentic | null;
}

/** Frozen agentic outcome stored on a history record. */
export interface AiJobRecordAgentic {
  /** Transcript rows, oldest first, capped at {@link JOB_AGENTIC_STEP_CAP}. */
  steps: AgenticStepView[];
  /** Approval tallies over the run (asked/auto-rejected/approved/rejected/expired). */
  approvals: AgenticApprovalSummary;
  /** True when a budget cap fired and the run was interrupted. */
  budgetStopped: boolean;
  /** Which cap fired (`null` when the run finished normally). */
  budgetReason: AgenticBudgetReason | null;
}

/** localStorage key for the capped history envelope. */
export const JOB_HISTORY_KEY = "mygitui.ai.activity";
/** History ring size (newest kept). */
export const JOB_HISTORY_CAP = 200;
/** Cap for a stored response body (characters). */
export const JOB_TEXT_CAP = 20_000;
/** Cap for a stored prompt preview (characters). */
export const JOB_PROMPT_PREVIEW_CAP = 2_000;
/** Cap for live streamed text on a job (characters; UI safety valve). */
export const JOB_STREAM_CAP = 500_000;

/** Injectable dependencies (tests). */
export interface AiJobStoreDeps {
  /** Storage for the history envelope; `null` disables persistence. */
  storage?: StorageLike | null;
  /** Job id minting (tests; default counter + random salt). */
  id?: () => string;
  /** Epoch-ms clock (tests). */
  now?: () => number;
}

/** Parse-and-drop validation for one history record's agentic snapshot. */
function parseAgenticRecord(raw: unknown): AiJobRecordAgentic | null {
  if (typeof raw !== "object" || raw === null) return null;
  const r = raw as Record<string, unknown>;
  if (!Array.isArray(r.steps)) return null;
  const STATUSES: readonly string[] = ["called", "ok", "failed"];
  const steps: AgenticStepView[] = r.steps
    .filter((step): step is Record<string, unknown> => typeof step === "object" && step !== null)
    // A step without a usable id cannot key the history list's {#each}
    // (two id-less steps collide the "" key and crash Svelte's keyed
    // each) — drop it, same parse-survives style as the object filter.
    .filter((step): step is Record<string, unknown> & { id: string } => {
      // A step without a usable id cannot key the history list's {#each}
      // (two id-less steps collide the "" key and crash Svelte's keyed
      // each) — drop it, same parse-survives style as the object filter.
      return typeof step.id === "string" && step.id.length > 0;
    })
    .map((step) => {
      const extra = (value: unknown, max: number): string | undefined =>
        typeof value === "string" && value.length > 0 ? value.slice(0, max) : undefined;
      return {
        id: step.id,
        tool: typeof step.tool === "string" && step.tool.length > 0 ? step.tool : "tool",
        args: typeof step.args === "string" ? step.args.slice(0, 500) : "",
        status: STATUSES.includes(step.status as string)
          ? (step.status as AgenticStepView["status"])
          : "called",
        at: typeof step.at === "number" && Number.isFinite(step.at) ? step.at : 0,
        name: extra(step.name, 80),
        inputText: extra(step.inputText, 2_000),
        outputTail: extra(step.outputTail, 2_000),
        sessionID: extra(step.sessionID, 200),
      };
    })
    .slice(0, JOB_AGENTIC_STEP_CAP);
  const approvals =
    typeof r.approvals === "object" && r.approvals !== null
      ? (r.approvals as Record<string, unknown>)
      : {};
  const tally = (value: unknown): number =>
    typeof value === "number" && Number.isFinite(value) && value >= 0 ? value : 0;
  return {
    steps,
    approvals: {
      asked: tally(approvals.asked),
      autoRejected: tally(approvals.autoRejected),
      approved: tally(approvals.approved),
      rejected: tally(approvals.rejected),
      cancelled: tally(approvals.cancelled),
      expired: tally(approvals.expired),
    },
    budgetStopped: r.budgetStopped === true,
    budgetReason:
      r.budgetReason === "wall-clock" || r.budgetReason === "tool-calls" ? r.budgetReason : null,
  };
}

/** Parse-and-drop validation for persisted history. */
export function parseJobHistory(data: unknown): AiJobRecord[] | null {
  if (!Array.isArray(data)) return null;
  const STATUSES: readonly string[] = ["done", "cancelled", "error"];
  const records: AiJobRecord[] = [];
  for (const raw of data) {
    if (typeof raw !== "object" || raw === null) continue;
    const r = raw as Record<string, unknown>;
    if (
      typeof r.id !== "string" ||
      typeof r.repoId !== "string" ||
      typeof r.feature !== "string" ||
      !STATUSES.includes(r.status as string) ||
      typeof r.startedAt !== "number" ||
      typeof r.elapsedMs !== "number"
    ) {
      continue;
    }
    records.push({
      id: r.id,
      repoId: r.repoId,
      root: typeof r.root === "string" && r.root.length > 0 ? r.root : null,
      repoName: typeof r.repoName === "string" ? r.repoName : null,
      feature: r.feature as AiJobRecord["feature"],
      status: r.status as AiJobStatus,
      startedAt: r.startedAt,
      elapsedMs: r.elapsedMs,
      backend: r.backend === "opencode" || r.backend === "openrouter" ? r.backend : null,
      model: typeof r.model === "string" ? r.model : null,
      machine: typeof r.machine === "string" && r.machine.length > 0 ? cap(r.machine, 120) : null,
      usage: typeof r.usage === "object" && r.usage !== null ? (r.usage as AiUsage) : null,
      error: typeof r.error === "string" ? r.error : null,
      // Capped at parse too: a payload written before the write-side cap
      // (or by a buggy build) must not wedge storage on load.
      text: typeof r.text === "string" ? cap(r.text, JOB_TEXT_CAP) : null,
      promptPreview:
        typeof r.promptPreview === "string" ? cap(r.promptPreview, JOB_PROMPT_PREVIEW_CAP) : null,
      agentic: parseAgenticRecord(r.agentic),
    });
  }
  return records.slice(0, JOB_HISTORY_CAP);
}

function cap(text: string, max: number): string {
  return text.length <= max ? text : text.slice(0, max);
}

/** Handle a runner uses to advance one job through its lifecycle. */
export interface AiJobTicket {
  readonly id: string;
  /** Aborts when the user cancels (or `cancelAll` fires) — wire to fetch. */
  readonly signal: AbortSignal;
  /** Advances the phase (and optional human detail). */
  phase(phase: AiJobPhase, message?: string): void;
  /** Records which backend/model ended up serving (routing resolved). */
  serving(backend: AiBackend, model: string | null): void;
  /** Appends one streamed chunk to `streamedText`. */
  delta(text: string): void;
  /** Replaces the usage snapshot (may arrive once, at the end). */
  usage(usage: AiUsage): void;
  /** Sets the prompt preview (what the Activity detail will show). */
  promptPreview(text: string): void;
  /** Terminal: success. Moves the job to history. */
  done(outcome: {
    backend: AiBackend | null;
    model: string | null;
    elapsedMs: number;
    usage: AiUsage | null;
    text: string | null;
  }): void;
  /** Terminal: cancelled (user abort or provider-side interrupt). */
  cancelled(): void;
  /** Terminal: failed with a safe message. */
  failed(message: string): void;
}

/** Aggregated usage over a time window (Activity tab summary). */
export interface AiUsageSummary {
  runs: number;
  inputTokens: number;
  outputTokens: number;
  totalTokens: number;
  costUsd: number;
  /** Per-feature runs + token totals. */
  byFeature: Record<string, { runs: number; totalTokens: number }>;
}

/** The AI job store — one per app (owned by `AiStore`); construct for tests. */
export class AiJobStore {
  /** In-flight jobs by id (deep-reactive). */
  readonly active = $state<Record<string, AiJob>>({});
  /**
   * Finished runs, newest first, capped at {@link JOB_HISTORY_CAP}.
   * `$state.raw`: records are frozen snapshots replaced wholesale (finished
   * jobs never mutate again), and `usageSince`'s aggregation plus the
   * persisted envelope write would otherwise walk 200 records through
   * proxies.
   */
  history = $state.raw<AiJobRecord[]>([]);

  readonly #storage: StorageLike | null;
  readonly #mintId: () => string;
  readonly #now: () => number;
  readonly #controllers = new Map<string, AbortController>();
  readonly #cancelRequested = new Set<string>();
  /** Buffered stream chunks per job id (flushed per frame; see `delta`). */
  readonly #deltaBuffers = new Map<string, string>();
  /** Pending rAF handles per job id. */
  readonly #deltaFrames = new Map<string, number>();
  /** Backstop timers per job id (rAF pauses in hidden windows). */
  readonly #deltaTimers = new Map<string, ReturnType<typeof setTimeout>>();

  constructor(deps: AiJobStoreDeps = {}) {
    this.#storage = deps.storage === undefined ? defaultStorage() : deps.storage;
    this.#mintId =
      deps.id ??
      (() => {
        // Process-unique: counter for sortability, salt for safety.
        return `ai-${jobIdCounter.next().value!.toString(36)}-${Math.random().toString(36).slice(2, 6)}`;
      });
    this.#now = deps.now ?? Date.now;
    const loaded = loadVersioned<AiJobRecord[]>({
      storage: this.#storage,
      key: JOB_HISTORY_KEY,
      parse: parseJobHistory,
    });
    if (loaded !== null) this.history = loaded;
  }

  // -- lifecycle ----------------------------------------------------------------

  /**
   * Starts tracking one run: adds an `queued` job to `active` and returns
   * the ticket the runner advances. The caller owns terminal transition —
   * exactly one of `done` / `cancelled` / `failed` per ticket.
   */
  begin(init: {
    repoId: string;
    root?: string | null;
    repoName?: string | null;
    feature: AiFeatureTag;
    /** Name of the machine the run is sent to (AI-machine routing). */
    machine?: string | null;
  }): AiJobTicket {
    const id = this.#mintId();
    const job: AiJob = {
      id,
      repoId: init.repoId,
      root: init.root ?? null,
      repoName: init.repoName ?? null,
      feature: init.feature,
      phase: "queued",
      message: null,
      startedAt: this.#now(),
      streamedText: null,
      backend: null,
      model: null,
      machine: init.machine ?? null,
      usage: null,
      error: null,
      agentic: null,
    };
    this.active[id] = job;
    const controller = new AbortController();
    this.#controllers.set(id, controller);
    const store = this;
    const ticket: AiJobTicket = {
      id,
      signal: controller.signal,
      phase(phase, message) {
        const job = store.active[id];
        if (job === undefined) return;
        job.phase = phase;
        job.message = message ?? null;
      },
      serving(backend, model) {
        const job = store.active[id];
        if (job === undefined) return;
        job.backend = backend;
        job.model = model;
      },
      delta(text) {
        const job = store.active[id];
        if (job === undefined) return;
        // Coalesced: chunks accumulate in a plain buffer and land in one
        // `streamedText` write per frame (rAF, {@link JOB_STREAM_FLUSH_MS}
        // backstop) — or immediately where no frame loop exists. The
        // JOB_STREAM_CAP rule applies per chunk against live + buffered
        // text so earlier valid chunks in the same frame are preserved.
        const buffered = store.#deltaBuffers.get(id);
        const currentLen = (job.streamedText?.length ?? 0) + (buffered?.length ?? 0);
        if (currentLen + text.length > JOB_STREAM_CAP) return;
        store.#deltaBuffers.set(id, buffered === undefined ? text : buffered + text);
        store.#scheduleDeltaFlush(id);
      },
      usage(usage) {
        const job = store.active[id];
        if (job === undefined) return;
        job.usage = usage;
      },
      promptPreview(text) {
        store.#prompts.set(id, cap(text, JOB_PROMPT_PREVIEW_CAP));
      },
      done(outcome) {
        // Terminal flush: nothing streamed is left pending past the run.
        store.#flushDelta(id);
        store.#finish(id, "done", {
          backend: outcome.backend,
          model: outcome.model,
          elapsedMs: outcome.elapsedMs,
          usage: outcome.usage,
          error: null,
          text: outcome.text,
        });
      },
      cancelled() {
        // Flush BEFORE reading `streamedText` — the buffered chunks are
        // part of the partial text the history record keeps.
        store.#flushDelta(id);
        const job = store.active[id];
        store.#finish(id, "cancelled", {
          backend: job?.backend ?? null,
          model: job?.model ?? null,
          elapsedMs: store.#now() - (job?.startedAt ?? store.#now()),
          usage: job?.usage ?? null,
          error: null,
          text: job?.streamedText ?? null,
        });
      },
      failed(message) {
        store.#flushDelta(id);
        const job = store.active[id];
        store.#finish(id, "error", {
          backend: job?.backend ?? null,
          model: job?.model ?? null,
          elapsedMs: store.#now() - (job?.startedAt ?? store.#now()),
          usage: job?.usage ?? null,
          error: message,
          text: job?.streamedText ?? null,
        });
      },
    };
    return ticket;
  }

  /**
   * User-initiated cancel: aborts the ticket's signal and flags the job.
   * The runner observes the abort through its provider and reports the
   * terminal transition (`cancelled()`). For agentic runs the provider's
   * abort path fires the session interrupt, and the controller's dispose
   * rejects anything still pending — the run settles with its partial
   * text (the streamed deltas) kept.
   */
  cancel(jobId: string): void {
    this.#cancelRequested.add(jobId);
    this.#controllers.get(jobId)?.abort();
  }

  /**
   * Binds a started agentic run's controller to its job — the live source
   * the transcript, approval cards and budget indicator read through.
   * Called from the run glue's `onController` callback (the controller
   * only exists once the run's session has been created). Ignored for an
   * already-finished job.
   */
  bindAgentic(jobId: string, controller: AgenticRunController): void {
    const job = this.active[jobId];
    if (job === undefined || job.agentic !== null) return;
    job.agentic = { controller };
  }

  /** Cancels every active job (master switch off, repo closed, …). */
  cancelAll(): void {
    for (const id of Object.keys(this.active)) this.cancel(id);
  }

  /** True when `cancel(jobId)` was called (runner decides the terminal). */
  cancelRequested(jobId: string): boolean {
    return this.#cancelRequested.has(jobId);
  }

  // -- queries --------------------------------------------------------------------

  /** Active jobs for one repo, oldest first. */
  activeForRepo(repoId: string): AiJob[] {
    return Object.values(this.active).filter((job) => job.repoId === repoId);
  }

  /**
   * The active job for `repoId` (optionally narrowed to one feature).
   * Feature runs are one-per-repo (the `AiStore.run` gate); chat carries
   * its own slot, so callers pass `feature` when they mean a specific one.
   */
  activeJob(repoId: string, feature?: AiFeatureTag): AiJob | null {
    const jobs = this.activeForRepo(repoId);
    if (feature === undefined) return jobs[0] ?? null;
    return jobs.find((job) => job.feature === feature) ?? null;
  }

  /** Clears persisted + in-memory history. */
  clearHistory(): void {
    this.history = [];
    writeEnvelope(this.#storage, JOB_HISTORY_KEY, this.history);
  }

  /** Aggregates usage over history entries that started after `cutoffMs`. */
  usageSince(cutoffMs: number): AiUsageSummary {
    const summary: AiUsageSummary = {
      runs: 0,
      inputTokens: 0,
      outputTokens: 0,
      totalTokens: 0,
      costUsd: 0,
      byFeature: {},
    };
    for (const record of this.history) {
      if (record.startedAt < cutoffMs) continue;
      summary.runs += 1;
      summary.inputTokens += record.usage?.inputTokens ?? 0;
      summary.outputTokens += record.usage?.outputTokens ?? 0;
      summary.totalTokens += record.usage?.totalTokens ?? 0;
      summary.costUsd += record.usage?.costUsd ?? 0;
      const bucket = (summary.byFeature[record.feature] ??= { runs: 0, totalTokens: 0 });
      bucket.runs += 1;
      bucket.totalTokens += record.usage?.totalTokens ?? 0;
    }
    return summary;
  }

  // -- internals --------------------------------------------------------------------

  /** Prompt previews keyed by id (moved into the record at finish). */
  readonly #prompts = new Map<string, string>();

  /** Arms the frame flush for a job's delta buffer (idempotent per frame). */
  #scheduleDeltaFlush(id: string): void {
    if (this.#deltaFrames.has(id) || this.#deltaTimers.has(id)) return;
    if (typeof requestAnimationFrame !== "function") {
      // No frame loop (tests / non-browser): apply synchronously.
      this.#flushDelta(id);
      return;
    }
    this.#deltaFrames.set(
      id,
      requestAnimationFrame(() => this.#flushDelta(id)),
    );
    // rAF pauses while the window is hidden — a token stream must still land.
    this.#deltaTimers.set(
      id,
      setTimeout(() => this.#flushDelta(id), JOB_STREAM_FLUSH_MS),
    );
  }

  /** Lands one job's buffered chunks into `streamedText` in one write. */
  #flushDelta(id: string): void {
    this.#clearDeltaHandles(id);
    const buffered = this.#deltaBuffers.get(id);
    if (buffered === undefined) return;
    this.#deltaBuffers.delete(id);
    const job = this.active[id];
    if (job === undefined) return;
    const next = (job.streamedText ?? "") + buffered;
    // Same cap rule as the per-chunk path: keep the last-good text.
    job.streamedText = next.length > JOB_STREAM_CAP ? job.streamedText : next;
  }

  #clearDeltaHandles(id: string): void {
    const frame = this.#deltaFrames.get(id);
    if (frame !== undefined) {
      cancelAnimationFrame(frame);
      this.#deltaFrames.delete(id);
    }
    const timer = this.#deltaTimers.get(id);
    if (timer !== undefined) {
      clearTimeout(timer);
      this.#deltaTimers.delete(id);
    }
  }

  /** Drops one job's pending stream buffer + handles (job finished). */
  #dropDelta(id: string): void {
    this.#clearDeltaHandles(id);
    this.#deltaBuffers.delete(id);
  }

  #finish(
    id: string,
    status: AiJobStatus,
    fields: {
      backend: AiBackend | null;
      model: string | null;
      elapsedMs: number;
      usage: AiUsage | null;
      error: string | null;
      text: string | null;
    },
  ): void {
    const job = this.active[id];
    if (job === undefined) return; // already finished — ignore late calls
    delete this.active[id];
    this.#controllers.delete(id);
    this.#cancelRequested.delete(id);
    this.#dropDelta(id);
    const record: AiJobRecord = {
      id,
      repoId: job.repoId,
      root: job.root,
      repoName: job.repoName,
      feature: job.feature,
      status,
      startedAt: job.startedAt,
      elapsedMs: Math.max(0, fields.elapsedMs),
      backend: fields.backend,
      model: fields.model,
      machine: job.machine,
      usage: fields.usage,
      error: fields.error,
      // Capped on EVERY terminal path: cancelled/failed records carry the
      // live `streamedText` (up to JOB_STREAM_CAP), and 200 such records
      // would blow past the localStorage quota uncapped.
      text: fields.text === null ? null : cap(fields.text, JOB_TEXT_CAP),
      promptPreview: this.#prompts.get(id) ?? null,
      // Frozen snapshot: the live controller dies with the run, so the
      // history record carries capped step views + tallies, never the
      // reactive reference.
      agentic:
        job.agentic === null
          ? null
          : {
              steps: agenticStepViews(job.agentic.controller.steps, JOB_AGENTIC_STEP_CAP),
              approvals: { ...job.agentic.controller.summary },
              budgetStopped: job.agentic.controller.budgetStopped,
              budgetReason: job.agentic.controller.budgetReason,
            },
    };
    this.#prompts.delete(id);
    this.history = [record, ...this.history].slice(0, JOB_HISTORY_CAP);
    writeEnvelope(this.#storage, JOB_HISTORY_KEY, this.history);
  }
}

/** Module-level id counter (stable across store instances in tests). */
const jobIdCounter: Generator<number, number, unknown> = (function* () {
  let n = 0;
  while (true) yield n++;
})();

/** Returns `localStorage` when available, else `null` (never throws). */
function defaultStorage(): StorageLike | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}
