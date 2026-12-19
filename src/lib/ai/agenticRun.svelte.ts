/**
 * Agentic-run controller (ADR 0001, chunk 1 of the agentic-runs design).
 *
 * One instance per agentic run, owned by the opencode provider's
 * `runAgentic` path. It owns the two halves of "the agent acts on the
 * repo with the user in the loop":
 *
 *   - **Approvals**: `permission.asked` events land here as pending
 *     approvals with a {@link AGENTIC_ASK_TIMEOUT_MS} auto-reject timer
 *     per ask (an unanswered ask must never wedge the run). `pending`
 *     is reactive `$state` so approval cards bind to it directly. The
 *     session rules (`toolPolicy.ts`) decide what asks at all; there
 *     is no app-side deny duplicate — every ask that reaches us is the
 *     user's to decide.
 *
 *   - **Live progress**: the finer-grained v2 events (text/reasoning
 *     deltas, tool input streaming + progress, step boundaries, live
 *     usage, retries, compaction, shell/skill activity, child-session
 *     events) accumulate into reactive display state the transcript
 *     renders, capped per part/row. {@link progressSnapshot} freezes
 *     the timeline onto the finished chat message.
 *
 *   - **Budget**: a wall-clock cap and a tool-call cap per run (constants
 *     in `types.ts`, overridable via `AiConfig.agenticBudget`). A breach
 *     fires the session interrupt and settles the run as budget-stopped —
 *     the caller keeps the partial text.
 *
 * Lives in a `.svelte.ts` module because `$state` only compiles there.
 * Timers and the clock are injectable; tests run with fake timers.
 */

import { isTauri } from "$lib/entry/dragdrop";
import { AGENTIC_TOOL_CALLS_MAX, AGENTIC_WALL_CLOCK_MS } from "./types";
import type { AgenticBudget, AiUsage } from "./types";

/** A decision for one pending approval (opencode reply vocabulary). */
export type AgenticDecision = "once" | "always" | "reject";

/** One ask waiting for the user (rendered as an approval card in chunk 2). */
export interface AgenticApproval {
  /** opencode permission request id (`permission.asked` data `id`). */
  requestID: string;
  /** Tool action that asked ("shell", "edit", …). */
  action: string;
  /** Resource patterns the ask names (shell command, path, …). */
  resources: string[];
  /** Epoch ms when the ask arrived. */
  askedAt: number;
  /**
   * Auto-reject deadline length for THIS ask (Milestone 6, spec Q82),
   * snapshotted when the timer armed so the card countdown and the
   * timer always agree even if the preference changes mid-run.
   */
  timeoutMs: number;
  /** Human ask copy from the server (`permission.asked` data `message`), when present. */
  message: string | null;
}

/** Which budget cap fired (both settle the run as budget-stopped). */
export type AgenticBudgetReason = "wall-clock" | "tool-calls";

/** Running totals over one run's approval asks (result summary). */
export interface AgenticApprovalSummary {
  /** Total asks seen (the buckets below should add up to this). */
  asked: number;
  /**
   * Legacy bucket (pre-sessionRules deny duplicate): always 0 now —
   * kept so persisted history rows keep parsing.
   */
  autoRejected: number;
  /** Asks the user allowed ("once" or "always"). */
  approved: number;
  /** Asks the user explicitly rejected. */
  rejected: number;
  /** Asks rejected because the run ended (dispose / budget stop / cancel). */
  cancelled: number;
  /** Asks that hit the {@link AGENTIC_ASK_TIMEOUT_MS} auto-reject. */
  expired: number;
}

function freshApprovalSummary(): AgenticApprovalSummary {
  return { asked: 0, autoRejected: 0, approved: 0, rejected: 0, cancelled: 0, expired: 0 };
}

/**
 * Outcome of one {@link AgenticRunController.respond} call: `"handled"`
 * (reply delivered, ask resolved), `"stale"` (unknown/expired id — the
 * UI only renders pending cards, so this is a stale-click guard), or
 * `"reply-failed"` (the POST did not reach the server — the ask stays
 * pending with a re-armed timer and the card offers a retry).
 */
export type AgenticRespondResult = "handled" | "stale" | "reply-failed";

/** One observed tool call (`session.tool.called` → result events). */
export interface AgenticStep {
  /** Tool-call part id (also the success/failed event's `id`). */
  id: string;
  /** Raw tool input (shell command, file path, …; shape is tool-specific). */
  input: Record<string, unknown>;
  /** Whether the server executed it (`false` while blocked on approval). */
  executed: boolean;
  /** Outcome once the matching success/failed event arrived. */
  status: "ok" | "failed" | null;
  /** Epoch ms the call was observed (transcript timestamps). */
  at: number;
  /** Tool name (`session.tool.input.started` — the only name carrier). */
  name: string | null;
  /** Streaming raw input JSON text (`tool.input.delta`, capped). */
  inputText: string;
  /** Latest progress/output tail text (capped; `tool.progress`/result). */
  outputTail: string;
  /** Session that owns the call (the run's, or a child subagent's). */
  sessionID: string | null;
}

/** One streaming text/reasoning part (live display accumulation). */
export interface AgenticTextPart {
  /** `sessionID:assistantMessageID:ordinal` (stable key). */
  key: string;
  /** Owning session (child subagent sessions prefix their rows). */
  sessionID: string | null;
  /** Accumulated text (capped per part — display only). */
  text: string;
  /** True once the matching `*.ended` event landed. */
  done: boolean;
}

/** One shell invocation streamed by the server (`session.shell.*`). */
export interface AgenticShellActivity {
  /** Shell id (`ShellInfo.id`). */
  id: string;
  /** Command line. */
  command: string;
  /** Lifecycle status (`ShellInfo.status`). */
  status: string;
  /** Exit code once ended. */
  exit: number | null;
  /** Output tail (capped) once ended. */
  outputTail: string;
}

/** One step boundary (`session.step.started` → ended/failed). */
export interface AgenticStepBoundary {
  /** Assistant message id of the step. */
  assistantMessageID: string;
  /** Agent that ran the step ("build", "plan", a subagent, …). */
  agent: string;
  /** Owning session. */
  sessionID: string | null;
  /** Epoch ms the step started. */
  at: number;
  /** Finish reason once ended (`stop`, `tool-calls`, …); `null` live. */
  finish: string | null;
}

/** A scheduled retry (`session.retry.scheduled` / `session.status`). */
export interface AgenticRetry {
  /** Attempt number (1-based). */
  attempt: number;
  /** Epoch ms the retry fires at. */
  at: number;
  /** Human error message. */
  message: string;
}

/** Injectable timer surface (tests; defaults to the globals). */
export interface AgenticTimers {
  /** Arms `handler` after `ms`; returns an opaque handle. */
  set(handler: () => void, ms: number): unknown;
  /** Cancels a handle from {@link AgenticTimers.set}. */
  clear(handle: unknown): void;
}

/** Defaults read the globals at CALL time so fake timers apply. */
const defaultTimers: AgenticTimers = {
  set: (handler, ms) => setTimeout(handler, ms),
  clear: (handle) => clearTimeout(handle as ReturnType<typeof setTimeout>),
};

/** Legacy desktop auto-reject timeout for one pending approval (120 s). */
export const AGENTIC_ASK_TIMEOUT_MS = 120_000;

/**
 * Remote-client (Browser/Android) auto-reject timeout (Milestone 6,
 * spec Q82): five minutes by default — a phone user may reach the
 * approval several minutes after the ask. Expired asks are rejected,
 * never silently approved; the user can be asked again.
 */
export const AGENTIC_REMOTE_ASK_TIMEOUT_MS = 300_000;

/** localStorage key for the user-configured approval timeout (seconds). */
export const APPROVAL_TIMEOUT_PREF_KEY = "mygitui.ai.approvalTimeoutSeconds";

/** Clamp bounds for a user-configured approval timeout. */
const APPROVAL_TIMEOUT_MIN_MS = 5_000;
const APPROVAL_TIMEOUT_MAX_MS = 3_600_000;

/**
 * Resolves the auto-reject timeout for a new ask: the user's
 * configured preference (seconds, clamped) wins; otherwise remote
 * Clients (Browser/Android — anything not a Tauri webview) get five
 * minutes and the desktop webview keeps the legacy 120 s. Storage is
 * injectable for tests; a throwing/absent storage or a non-numeric
 * preference falls through to the defaults rather than wedging asks.
 */
export function resolveAskTimeoutMs(opts?: {
  storage?: Pick<Storage, "getItem"> | null;
  remote?: boolean;
  /** User-configured seconds (AiConfig); wins over the pref key. */
  configuredSeconds?: number | null;
}): number {
  const configured = opts?.configuredSeconds;
  if (
    configured !== undefined &&
    configured !== null &&
    Number.isFinite(configured) &&
    configured > 0
  ) {
    return Math.min(
      APPROVAL_TIMEOUT_MAX_MS,
      Math.max(APPROVAL_TIMEOUT_MIN_MS, Math.round(configured) * 1000),
    );
  }
  const storage =
    opts?.storage ??
    (typeof localStorage === "undefined" ? null : localStorage);
  let raw: string | null = null;
  try {
    raw = storage?.getItem(APPROVAL_TIMEOUT_PREF_KEY) ?? null;
  } catch {
    raw = null;
  }
  if (raw !== null && raw.trim() !== "") {
    const seconds = Number(raw);
    if (Number.isFinite(seconds) && seconds > 0) {
      return Math.min(
        APPROVAL_TIMEOUT_MAX_MS,
        Math.max(APPROVAL_TIMEOUT_MIN_MS, Math.round(seconds) * 1000),
      );
    }
  }
  const remote = opts?.remote ?? !isTauri();
  return remote ? AGENTIC_REMOTE_ASK_TIMEOUT_MS : AGENTIC_ASK_TIMEOUT_MS;
}

/** Per-part cap for streamed text/reasoning display accumulation. */
export const AGENTIC_PART_TEXT_CAP = 8_000;
/** Per-step cap for streamed input JSON / progress output tails. */
export const AGENTIC_STEP_INPUT_CAP = 2_000;
export const AGENTIC_STEP_OUTPUT_CAP = 2_000;
/** Cap for the persisted reasoning tail on a finished message. */
export const AGENTIC_REASONING_SNAPSHOT_CAP = 4_000;
/** Live window for streamed parts (newest kept). */
export const AGENTIC_PART_WINDOW = 12;
/** Live window for shell activities (newest kept). */
export const AGENTIC_SHELL_WINDOW = 20;

/** Reply message used when an approval times out unanswered. */
export function agenticTimeoutMessage(timeoutMs: number): string {
  return `Approval timed out after ${Math.round(timeoutMs / 1000)} seconds; the ask was rejected.`;
}

/** The legacy (120 s) timeout message; kept for existing callers/tests. */
export const AGENTIC_TIMEOUT_MESSAGE = agenticTimeoutMessage(AGENTIC_ASK_TIMEOUT_MS);

/** Reply message used when the run ended with an ask still undecided. */
export const AGENTIC_ENDED_MESSAGE =
  "The run ended before this approval was decided; the ask was rejected.";

/** Injectable dependencies (tests). */
export interface AgenticRunDeps {
  /** The run's opencode session id (used as the observable key). */
  sessionID: string;
  /** POSTs the reply decision for one permission request. */
  reply(requestID: string, decision: AgenticDecision, message?: string | null): Promise<void>;
  /** Interrupts the session (budget breach). */
  interrupt(): Promise<void>;
  /** Budget caps; defaults come from `types.ts` constants. */
  budget?: Partial<AgenticBudget>;
  /** Epoch-ms clock (tests). */
  now?: () => number;
  /** Injectable timers (tests); defaults to `setTimeout`/`clearTimeout`. */
  timers?: AgenticTimers;
  /**
   * Resolves the auto-reject timeout for each new ask (Milestone 6);
   * defaults to {@link resolveAskTimeoutMs} (preference, else remote
   * 300 s / desktop 120 s). Injected in tests to pin timers.
   */
  askTimeoutMs?: () => number;
  /** Notified when a budget cap fires and the interrupt is issued. */
  onBudgetStop?: (reason: AgenticBudgetReason) => void;
}

/**
 * The per-run approval + budget controller. Reactive state (`pending`,
 * `toolCalls`, `steps`, `budgetStopped`, `summary`) is what chunk 2
 * renders; `handlePermissionAsk` / `handleToolCalled` /
 * `handleToolFinished` are the event entry points the provider's event
 * loop feeds.
 */
export class AgenticRunController {
  /**
   * The run's opencode session id. Mutable BY the provider: a session-
   * lost re-create late-binds the controller (and its reply/interrupt
   * closures) to the replacement session.
   */
  sessionID: string;
  /** Pending asks, oldest first (approval cards render these). */
  pending = $state<AgenticApproval[]>([]);
  /** Tool calls observed so far (budget counter + step log). */
  readonly steps = $state<AgenticStep[]>([]);
  /** True once a budget cap fired and the interrupt went out. */
  budgetStopped = $state(false);
  /** Which cap fired (`null` until then). */
  budgetReason = $state<AgenticBudgetReason | null>(null);
  /** Epoch ms when the run started (0 until {@link start}). */
  startedAt = $state(0);
  /** Approval running totals (result summary). */
  readonly summary = $state<AgenticApprovalSummary>(freshApprovalSummary());
  /** Streaming text parts (root + child sessions), oldest first. */
  readonly textParts = $state<AgenticTextPart[]>([]);
  /** Streaming reasoning parts, oldest first (collapsible in the UI). */
  readonly reasoningParts = $state<AgenticTextPart[]>([]);
  /** Step boundaries (one per `session.step.started`), oldest first. */
  readonly stepBoundaries = $state<AgenticStepBoundary[]>([]);
  /** Latest live usage (`session.usage.updated`), cumulative totals. */
  liveUsage = $state<AiUsage | null>(null);
  /** Pending retry (cleared when progress resumes). */
  retry = $state<AgenticRetry | null>(null);
  /** Retries scheduled over the run (persisted tally). */
  retryCount = $state(0);
  /** Compaction in flight (cleared on ended; kept failed with error). */
  compaction = $state<string | null>(null);
  /** Compactions completed over the run (persisted tally). */
  compactionCount = $state(0);
  /** Shell activities, oldest first (window-capped). */
  readonly shells = $state<AgenticShellActivity[]>([]);
  /** Activated skill names, oldest first (window-capped with shells). */
  readonly skills = $state<string[]>([]);
  /** Latest `session.status` type ("busy" | "idle" | "retry"). */
  sessionStatus = $state<string | null>(null);

  readonly #budget: AgenticBudget;
  readonly #now: () => number;
  readonly #timers: AgenticTimers;
  readonly #reply: AgenticRunDeps["reply"];
  readonly #interrupt: AgenticRunDeps["interrupt"];
  readonly #onBudgetStop: AgenticRunDeps["onBudgetStop"];
  readonly #askTimeoutMs: () => number;
  /** Per-ask auto-reject timer handles, keyed by request id. */
  readonly #askTimers = new Map<string, unknown>();
  /** Every ask id seen (duplicate deliveries are ignored, not re-queued). */
  readonly #seenAsks = new Set<string>();
  /** The run-level wall-clock timer handle. */
  #wallClockTimer: unknown = null;
  #disposed = false;

  constructor(deps: AgenticRunDeps) {
    this.sessionID = deps.sessionID;
    // Clamp to the defaults like `resolveAgenticBudget` does: zero or
    // negative caps would either never fire (0/NaN) or fire instantly.
    this.#budget = {
      maxWallClockMs:
        typeof deps.budget?.maxWallClockMs === "number" && deps.budget.maxWallClockMs > 0
          ? deps.budget.maxWallClockMs
          : AGENTIC_WALL_CLOCK_MS,
      maxToolCalls:
        typeof deps.budget?.maxToolCalls === "number" && deps.budget.maxToolCalls > 0
          ? deps.budget.maxToolCalls
          : AGENTIC_TOOL_CALLS_MAX,
    };
    this.#now = deps.now ?? Date.now;
    this.#askTimeoutMs = deps.askTimeoutMs ?? (() => resolveAskTimeoutMs());
    this.#timers = deps.timers ?? defaultTimers;
    this.#reply = deps.reply;
    this.#interrupt = deps.interrupt;
    this.#onBudgetStop = deps.onBudgetStop;
  }

  /** The resolved caps this run enforces. */
  get budget(): AgenticBudget {
    return { ...this.#budget };
  }

  /**
   * Budget-state snapshot for the in-card indicator (tool calls vs cap,
   * elapsed vs wall clock). `elapsedMs` is 0 until {@link start} armed
   * the run clock.
   */
  budgetView(nowMs: number): {
    toolCalls: number;
    maxToolCalls: number;
    elapsedMs: number;
    maxWallClockMs: number;
    budgetStopped: boolean;
    budgetReason: AgenticBudgetReason | null;
  } {
    return {
      toolCalls: this.steps.length,
      maxToolCalls: this.#budget.maxToolCalls,
      elapsedMs: this.startedAt > 0 ? Math.max(0, nowMs - this.startedAt) : 0,
      maxWallClockMs: this.#budget.maxWallClockMs,
      budgetStopped: this.budgetStopped,
      budgetReason: this.budgetReason,
    };
  }

  /**
   * Arms the run-level wall-clock cap. Called once the prompt is about to
   * go out; a breach fires {@link interrupt} and settles budget-stopped.
   */
  start(): void {
    if (this.#wallClockTimer !== null) return;
    this.startedAt = this.#now();
    this.#wallClockTimer = this.#timers.set(() => {
      this.#stopForBudget("wall-clock");
    }, this.#budget.maxWallClockMs);
  }

  /**
   * Entry point for `permission.asked` events. Every ask joins
   * `pending` with its own auto-reject timer (preference, else remote
   * 300 s / desktop 120 s — see {@link resolveAskTimeoutMs}) — the session rules
   * already gated what may auto-run, and there is no app-side deny
   * list: the approval card is the gate. Once budget-stopped, late
   * asks are rejected immediately — the run is over and nothing new
   * should block on the user.
   */
  handlePermissionAsk(data: {
    id: string;
    action: string;
    resources: string[];
    message?: string;
  }): void {
    // Duplicate deliveries of the same request id (redelivered SSE events)
    // must not double-count or overwrite the id's ask timer.
    if (this.#seenAsks.has(data.id)) return;
    this.#seenAsks.add(data.id);
    this.summary.asked += 1;
    if (this.budgetStopped || this.#disposed) {
      // Run already settling: reject so the server is never left hanging.
      this.summary.cancelled += 1;
      void this.#reply(data.id, "reject", AGENTIC_ENDED_MESSAGE).catch(() => {});
      return;
    }
    const timeoutMs = this.#askTimeoutMs();
    const approval: AgenticApproval = {
      requestID: data.id,
      action: data.action,
      resources: data.resources,
      askedAt: this.#now(),
      timeoutMs,
      message: data.message ?? null,
    };
    this.pending.push(approval);
    this.#armAskTimer(data.id, timeoutMs);
  }

  /**
   * Applies the user's decision to one pending ask. The reply POST is
   * awaited BEFORE the ask leaves `pending`: a failed reply (transient
   * server error) keeps the ask queued — the server is still awaiting a
   * decision — re-arms its timer fresh and returns `"reply-failed"` so
   * the card offers a retry; the tally counts only on success. Returns
   * `"stale"` for unknown/expired requests (the UI only renders pending
   * cards, so this is a stale-click guard) — no reply is sent then.
   */
  async respond(
    requestID: string,
    decision: AgenticDecision,
    message?: string | null,
  ): Promise<AgenticRespondResult> {
    const index = this.pending.findIndex((approval) => approval.requestID === requestID);
    if (index === -1) return "stale";
    // Pause the ask's timer while the reply is in flight — it cannot
    // expire mid-POST, and a failed reply re-arms it fresh below.
    const handle = this.#askTimers.get(requestID);
    if (handle !== undefined) {
      this.#timers.clear(handle);
      this.#askTimers.delete(requestID);
    }
    let replyOk = true;
    try {
      await this.#reply(requestID, decision, message ?? null);
    } catch {
      replyOk = false;
    }
    if (!replyOk) {
      // Fresh deadline from NOW (askedAt/timeoutMs refreshed together
      // so the card countdown matches the re-armed timer).
      const timeoutMs = this.#askTimeoutMs();
      const stillPending = this.pending.find(
        (approval) => approval.requestID === requestID,
      );
      if (stillPending) {
        stillPending.askedAt = this.#now();
        stillPending.timeoutMs = timeoutMs;
      }
      this.#armAskTimer(requestID, timeoutMs);
      return "reply-failed";
    }
    // Re-find by id: the queue may have shifted during the await (another
    // ask resolved, or the run settled and cleared it).
    const settled = this.pending.findIndex((approval) => approval.requestID === requestID);
    if (settled !== -1) this.pending.splice(settled, 1);
    if (decision === "reject") this.summary.rejected += 1;
    else this.summary.approved += 1;
    return "handled";
  }

  /** Entry point for `session.tool.called` events (budget counter + log). */
  handleToolCalled(data: {
    id: string;
    input: Record<string, unknown>;
    executed: boolean;
    sessionID?: string;
  }): void {
    const existing = this.#stepById(data.id);
    if (existing !== undefined) {
      // A step seeded early by tool.input.* gets its parsed input now.
      if (Object.keys(existing.input).length === 0) existing.input = data.input;
      if (data.sessionID) existing.sessionID = data.sessionID;
      return;
    }
    this.steps.push({
      id: data.id,
      input: data.input,
      executed: data.executed,
      status: null,
      at: this.#now(),
      name: null,
      inputText: "",
      outputTail: "",
      sessionID: data.sessionID ?? null,
    });
    if (this.steps.length >= this.#budget.maxToolCalls) {
      this.#stopForBudget("tool-calls");
    }
  }

  /** Entry point for `session.tool.success` / `session.tool.failed`. */
  handleToolFinished(id: string, ok: boolean, output?: string): void {
    const step = this.#stepById(id);
    if (step === undefined) return;
    step.status = ok ? "ok" : "failed";
    if (output) step.outputTail = tailText(output, AGENTIC_STEP_OUTPUT_CAP);
  }

  /** `session.tool.input.started` — the only event carrying the tool name. */
  handleToolInputStarted(data: { id: string; name: string; sessionID?: string }): void {
    this.#ensureStep(data.id, data.sessionID).name = data.name;
  }

  /** `session.tool.input.delta` — raw input JSON fragments stream in. */
  handleToolInputDelta(data: { id: string; delta: string; sessionID?: string }): void {
    const step = this.#ensureStep(data.id, data.sessionID);
    step.inputText = headText(step.inputText + data.delta, AGENTIC_STEP_INPUT_CAP);
  }

  /** `session.tool.input.ended` — the full input JSON text. */
  handleToolInputEnded(data: { id: string; text: string; sessionID?: string }): void {
    const step = this.#ensureStep(data.id, data.sessionID);
    step.inputText = headText(data.text, AGENTIC_STEP_INPUT_CAP);
  }

  /**
   * `session.tool.progress` — free-form metadata; keep a readable tail
   * (`output`/`text`/`message`/first string value) for the row expand.
   */
  handleToolProgress(data: {
    id: string;
    metadata: Record<string, unknown>;
    sessionID?: string;
  }): void {
    const step = this.#ensureStep(data.id, data.sessionID);
    const text = progressText(data.metadata);
    if (text !== null) {
      const joined = `${step.outputTail}${step.outputTail ? "\n" : ""}${text}`;
      step.outputTail = tailText(joined, AGENTIC_STEP_OUTPUT_CAP);
    }
  }

  // -- live progress entry points ------------------------------------------------

  /** `session.text.started|delta|ended` (root final text rides the provider). */
  handleTextStarted(data: {
    sessionID?: string;
    assistantMessageID: string;
    ordinal: number;
  }): void {
    this.#ensurePart(this.textParts, data);
  }

  handleTextDelta(data: {
    sessionID?: string;
    assistantMessageID: string;
    ordinal: number;
    delta: string;
  }): void {
    this.retry = null;
    const part = this.#ensurePart(this.textParts, data);
    part.text = tailText(part.text + data.delta, AGENTIC_PART_TEXT_CAP);
  }

  handleTextEnded(data: {
    sessionID?: string;
    assistantMessageID: string;
    ordinal: number;
    text: string;
  }): void {
    const part = this.#ensurePart(this.textParts, data);
    part.text = tailText(data.text, AGENTIC_PART_TEXT_CAP);
    part.done = true;
  }

  /** `session.reasoning.started|delta|ended`. */
  handleReasoningStarted(data: {
    sessionID?: string;
    assistantMessageID: string;
    ordinal: number;
  }): void {
    this.#ensurePart(this.reasoningParts, data);
  }

  handleReasoningDelta(data: {
    sessionID?: string;
    assistantMessageID: string;
    ordinal: number;
    delta: string;
  }): void {
    const part = this.#ensurePart(this.reasoningParts, data);
    part.text = tailText(part.text + data.delta, AGENTIC_PART_TEXT_CAP);
  }

  handleReasoningEnded(data: {
    sessionID?: string;
    assistantMessageID: string;
    ordinal: number;
    text: string;
  }): void {
    const part = this.#ensurePart(this.reasoningParts, data);
    part.text = tailText(data.text, AGENTIC_PART_TEXT_CAP);
    part.done = true;
  }

  /** `session.step.started` — a new model step begins (agent named). */
  handleStepStarted(data: {
    sessionID?: string;
    assistantMessageID: string;
    agent: string;
  }): void {
    this.retry = null;
    this.stepBoundaries.push({
      assistantMessageID: data.assistantMessageID,
      agent: data.agent,
      sessionID: data.sessionID ?? null,
      at: this.#now(),
      finish: null,
    });
    const keep = AGENTIC_PART_WINDOW * 4;
    if (this.stepBoundaries.length > keep) {
      this.stepBoundaries.splice(0, this.stepBoundaries.length - keep);
    }
  }

  /** `session.step.ended` — stamps the finish reason on its boundary. */
  handleStepEnded(data: { assistantMessageID: string; finish: string }): void {
    const boundary = [...this.stepBoundaries]
      .reverse()
      .find((b) => b.assistantMessageID === data.assistantMessageID && b.finish === null);
    if (boundary !== undefined) boundary.finish = data.finish;
  }

  /** `session.usage.updated` — cumulative live totals (provider-converted). */
  handleUsage(usage: AiUsage): void {
    this.liveUsage = usage;
  }

  /** `session.retry.scheduled` — the next attempt is out; show countdown. */
  handleRetry(data: { attempt: number; at: number; message: string }): void {
    this.retry = { attempt: data.attempt, at: data.at, message: data.message };
    this.retryCount += 1;
    this.sessionStatus = "retry";
  }

  /** `session.compaction.started`. */
  handleCompactionStarted(): void {
    this.compaction = "running";
  }

  /** `session.compaction.delta` — summary text streams (kept capped). */
  handleCompactionDelta(text: string): void {
    this.compaction = `running: ${tailText(text, 200)}`;
  }

  /** `session.compaction.ended`. */
  handleCompactionEnded(): void {
    this.compaction = null;
    this.compactionCount += 1;
  }

  /** `session.compaction.failed`. */
  handleCompactionFailed(message: string): void {
    this.compaction = `failed: ${message.slice(0, 200)}`;
  }

  /** `session.shell.started` (`ShellInfo` fields, provider-extracted). */
  handleShellStarted(data: { id: string; command: string; status: string }): void {
    if (this.shells.some((s) => s.id === data.id)) return;
    this.shells.push({
      id: data.id,
      command: data.command,
      status: data.status,
      exit: null,
      outputTail: "",
    });
    if (this.shells.length > AGENTIC_SHELL_WINDOW) this.shells.shift();
  }

  /** `session.shell.ended` — stamps status/exit/output tail. */
  handleShellEnded(data: {
    id: string;
    status: string;
    exit: number | null;
    output: string;
  }): void {
    let shell = this.shells.find((s) => s.id === data.id);
    if (shell === undefined) {
      this.handleShellStarted({ id: data.id, command: "", status: data.status });
      shell = this.shells[this.shells.length - 1];
      if (shell === undefined) return;
    }
    shell.status = data.status;
    shell.exit = data.exit;
    shell.outputTail = tailText(data.output, AGENTIC_STEP_OUTPUT_CAP);
  }

  /** `session.skill.activated` — a skill's instructions entered the run. */
  handleSkillActivated(name: string): void {
    this.skills.push(name);
    if (this.skills.length > AGENTIC_SHELL_WINDOW) this.skills.shift();
  }

  /** `session.status` / `session.idle` — coarse liveness for the header. */
  handleStatus(status: string): void {
    this.sessionStatus = status;
    if (status !== "retry") this.retry = null;
  }

  /**
   * Freezes the run's progress timeline for persistence on the
   * finished chat message: capped step views (with input/progress/
   * output tails and child-session origin), the reasoning tail, shell
   * rows, skill names and the step/retry/compaction tallies.
   */
  progressSnapshot(): AgenticProgressSnapshot {
    const reasoning = [...this.reasoningParts].reverse()[0]?.text ?? null;
    return {
      steps: agenticStepViews(this.steps, AGENTIC_STEP_WINDOW),
      reasoning:
        reasoning !== null && reasoning.length > 0
          ? tailText(reasoning, AGENTIC_REASONING_SNAPSHOT_CAP)
          : null,
      shells: this.shells.slice(-AGENTIC_SHELL_WINDOW).map((shell) => ({ ...shell })),
      skills: [...this.skills],
      stepCount: this.stepBoundaries.length,
      retries: this.retryCount,
      compactions: this.compactionCount,
    };
  }

  /**
   * Tears the controller down at the end of the run: clears every timer
   * (no leaks) and rejects anything still pending so the server is never
   * left hanging on a dead run. Late asks after disposal are ignored.
   */
  dispose(): void {
    this.#disposed = true;
    if (this.#wallClockTimer !== null) {
      this.#timers.clear(this.#wallClockTimer);
      this.#wallClockTimer = null;
    }
    while (this.pending.length > 0) {
      const approval = this.pending[0]!;
      const handle = this.#askTimers.get(approval.requestID);
      if (handle !== undefined) {
        this.#timers.clear(handle);
        this.#askTimers.delete(approval.requestID);
      }
      this.pending.splice(0, 1);
      this.summary.cancelled += 1;
      void this.#reply(approval.requestID, "reject", AGENTIC_ENDED_MESSAGE).catch(() => {});
    }
  }

  // -- internals ----------------------------------------------------------------

  #stepById(id: string): AgenticStep | undefined {
    return this.steps.find((candidate) => candidate.id === id);
  }

  /**
   * Finds (or seeds) the step for a tool id. Input events can precede
   * `tool.called` (the name streams first), so progress handlers seed
   * a placeholder the later `called` fills in; seeded placeholders do
   * not count toward the tool-call budget until called lands.
   */
  #ensureStep(id: string, sessionID?: string): AgenticStep {
    const existing = this.#stepById(id);
    if (existing !== undefined) {
      if (sessionID && existing.sessionID === null) existing.sessionID = sessionID;
      return existing;
    }
    const step: AgenticStep = {
      id,
      input: {},
      executed: false,
      status: null,
      at: this.#now(),
      name: null,
      inputText: "",
      outputTail: "",
      sessionID: sessionID ?? null,
    };
    this.steps.push(step);
    return step;
  }

  #ensurePart(
    parts: AgenticTextPart[],
    data: { sessionID?: string; assistantMessageID: string; ordinal: number },
  ): AgenticTextPart {
    const key = `${data.sessionID ?? ""}:${data.assistantMessageID}:${data.ordinal}`;
    const existing = parts.find((part) => part.key === key);
    if (existing !== undefined) return existing;
    const part: AgenticTextPart = {
      key,
      sessionID: data.sessionID ?? null,
      text: "",
      done: false,
    };
    parts.push(part);
    if (parts.length > AGENTIC_PART_WINDOW) parts.splice(0, parts.length - AGENTIC_PART_WINDOW);
    return part;
  }

  /** Arms (or re-arms) one ask's auto-reject timer for `timeoutMs`. */
  #armAskTimer(requestID: string, timeoutMs: number): void {
    this.#askTimers.set(
      requestID,
      this.#timers.set(() => {
        void this.#expire(requestID);
      }, timeoutMs),
    );
  }

  /** Auto-rejects one ask whose timer fired (never approves silently). */
  async #expire(requestID: string): Promise<void> {
    const index = this.pending.findIndex((approval) => approval.requestID === requestID);
    if (index === -1) return;
    const timeoutMs = this.pending[index]!.timeoutMs;
    this.#askTimers.delete(requestID);
    this.pending.splice(index, 1);
    this.summary.expired += 1;
    await this.#reply(requestID, "reject", agenticTimeoutMessage(timeoutMs)).catch(() => {});
  }

  /**
   * Budget breach: settle as budget-stopped, fire the interrupt (the
   * server answers with `session.execution.interrupted`, which the
   * provider maps to the partial-text result), and clear the queue so no
   * ask outlives the run.
   */
  #stopForBudget(reason: AgenticBudgetReason): void {
    if (this.budgetStopped) return;
    this.budgetStopped = true;
    this.budgetReason = reason;
    // The run is over: the wall-clock cap must not linger (dispose later
    // would clear it too, but budget-stop can outlive that path's caller).
    if (this.#wallClockTimer !== null) {
      this.#timers.clear(this.#wallClockTimer);
      this.#wallClockTimer = null;
    }
    while (this.pending.length > 0) {
      const approval = this.pending[0]!;
      const handle = this.#askTimers.get(approval.requestID);
      if (handle !== undefined) {
        this.#timers.clear(handle);
        this.#askTimers.delete(approval.requestID);
      }
      this.pending.splice(0, 1);
      this.summary.cancelled += 1;
      void this.#reply(approval.requestID, "reject", AGENTIC_ENDED_MESSAGE).catch(() => {});
    }
    void this.#interrupt().catch(() => {});
    this.#onBudgetStop?.(reason);
  }
}

// -- progress text helpers -------------------------------------------------------

/** Keeps the FIRST `max` chars (streamed input JSON reads head-first). */
function headText(text: string, max: number): string {
  return text.length <= max ? text : text.slice(0, max);
}

/** Keeps the LAST `max` chars (outputs/progress read tail-first). */
function tailText(text: string, max: number): string {
  return text.length <= max ? text : text.slice(text.length - max);
}

/**
 * Best-effort readable text from a `session.tool.progress` metadata
 * bag: the conventional keys first, then any string value.
 */
function progressText(metadata: Record<string, unknown>): string | null {
  for (const key of ["output", "text", "message", "chunk", "content"]) {
    const value = metadata[key];
    if (typeof value === "string" && value.length > 0) return value;
  }
  for (const value of Object.values(metadata)) {
    if (typeof value === "string" && value.length > 0) return value;
  }
  return null;
}

// -- transcript views ----------------------------------------------------------

/** Cap for the live transcript window (newest steps kept, oldest dropped). */
export const AGENTIC_STEP_WINDOW = 50;

/**
 * One transcript row (display-ready). The v2 tool-call event carries no
 * tool NAME — only a raw input — so `tool` is a best-effort label derived
 * from the input shape, and `args` a short single-line summary. Display
 * only; never used for decisions.
 */
export interface AgenticStepView {
  /** The tool-call part id (stable key for keyed rendering). */
  id: string;
  /** Best-effort tool label ("shell", "read", "edit", "search", …). */
  tool: string;
  /** Short args summary (the command, path, url, …). */
  args: string;
  /** Outcome: `called` while in flight, then `ok` / `failed`. */
  status: "called" | "ok" | "failed";
  /** Epoch ms the call was observed. */
  at: number;
  /** Server tool name when the input events named it. */
  name?: string;
  /** Streaming raw input JSON tail (expandable row detail). */
  inputText?: string;
  /** Progress/output tail (expandable row detail). */
  outputTail?: string;
  /** Owning session when a child subagent's (row prefix in the UI). */
  sessionID?: string;
}

/** Frozen live-progress timeline persisted on a finished chat message. */
export interface AgenticProgressSnapshot {
  /** Tool rows, oldest first, capped (see {@link agenticStepViews}). */
  steps: AgenticStepView[];
  /** Latest reasoning part tail, capped; `null` when none streamed. */
  reasoning: string | null;
  /** Shell activities, oldest first, capped. */
  shells: AgenticShellActivity[];
  /** Activated skill names, oldest first, capped. */
  skills: string[];
  /** Model steps started over the run. */
  stepCount: number;
  /** Retries scheduled over the run. */
  retries: number;
  /** Compactions completed over the run. */
  compactions: number;
}

/** First present non-empty string among `keys`. */
function firstString(input: Record<string, unknown>, ...keys: string[]): string | null {
  for (const key of keys) {
    const value = input[key];
    if (typeof value === "string" && value.length > 0) return value;
  }
  return null;
}

/** Best-effort display label for one tool-call input (see AgenticStepView). */
function stepLabel(input: Record<string, unknown>): { tool: string; args: string } {
  const command = firstString(input, "command");
  if (command !== null) return { tool: "shell", args: command };
  const url = firstString(input, "url");
  if (url !== null) return { tool: "webfetch", args: url };
  // Search inputs carry the query/pattern (often alongside a scope path —
  // check the pattern first so a grep is not misread as a file read).
  const pattern = firstString(input, "pattern", "query");
  if (pattern !== null) return { tool: "search", args: pattern };
  const path = firstString(input, "path", "file", "filePath");
  if (path !== null) {
    // A content-bearing call mutates the file; a bare path only reads it
    // (snake_case AND camelCase content keys — tools vary).
    const mutating =
      "content" in input ||
      "new_string" in input ||
      "newString" in input ||
      "oldString" in input ||
      "edits" in input;
    return { tool: mutating ? "edit" : "read", args: path };
  }
  const key = Object.keys(input)[0];
  if (key !== undefined) return { tool: key, args: String(input[key]) };
  return { tool: "tool", args: "" };
}

/**
 * Maps raw observed steps to transcript rows, oldest first, capped at
 * `cap` NEWEST entries (a runaway 40-call run stays bounded; the full
 * list still lives on the controller for the budget counter).
 */
export function agenticStepViews(
  steps: readonly AgenticStep[],
  cap: number = AGENTIC_STEP_WINDOW,
): AgenticStepView[] {
  return steps.slice(-Math.max(1, cap)).map((step) => {
    const label = step.name !== null && step.name.length > 0 ? { tool: step.name, args: stepLabel(step.input).args } : stepLabel(step.input);
    return {
      id: step.id,
      ...label,
      status: step.status === "ok" ? "ok" : step.status === "failed" ? "failed" : "called",
      at: step.at,
      ...(step.name !== null ? { name: step.name } : {}),
      ...(step.inputText.length > 0 ? { inputText: step.inputText } : {}),
      ...(step.outputTail.length > 0 ? { outputTail: step.outputTail } : {}),
      ...(step.sessionID !== null ? { sessionID: step.sessionID } : {}),
    };
  });
}

// -- approval decisions --------------------------------------------------------

/**
 * Whether an ask of `action` may offer "Always in this repo". Server-side,
 * `read`/`edit` permission asks persist a PROJECT-WIDE allow rule, so one
 * "always" click would auto-allow every future sensitive-file ask in the
 * project — those asks get allow-once/deny only (defensively enforced by
 * {@link safeDecision}, not just by the card's buttons).
 */
export function offersAlways(action: string): boolean {
  return action !== "read" && action !== "edit";
}

/**
 * Defensive decision map by action: an "always" for a read/edit ask
 * collapses to "once" (see {@link offersAlways}). Every other decision
 * passes through unchanged.
 */
export function safeDecision(action: string, decision: AgenticDecision): AgenticDecision {
  if (decision === "always" && !offersAlways(action)) return "once";
  return decision;
}
