/**
 * AI layer shared types (M6, lane H1).
 *
 * Two backends, one surface:
 *   - `"opencode"`    — a local opencode server. Two modes (M12): managed
 *     (default) — the app detects the opencode CLI and spawns/owns an
 *     `opencode serve` child on a free 127.0.0.1 port; or attach — the
 *     app talks to a server the user already runs (default
 *     http://127.0.0.1:4096 or a manual URL). Optional basic-auth password
 *     lives in the OS keyring.
 *   - `"openrouter"`  — direct OpenRouter API access with a user API key
 *     (OS keyring), via the Vercel AI SDK + @openrouter/ai-sdk-provider.
 *
 * Secrets (keys, passwords) are NEVER stored in localStorage — only the
 * non-secret config below is. Non-secret config lives under the
 * `"mygitui.ai"` localStorage key (see ai.svelte.ts).
 */

import { describeError } from "$lib/errors";
import type { AgenticProgressSnapshot } from "./agenticRun.svelte";

/** Which AI backend a request should go to. */
export type AiBackend = "opencode" | "openrouter";

/** All backends, canonical order (config UI radio order). */
export const AI_BACKENDS: readonly AiBackend[] = ["opencode", "openrouter"] as const;

/**
 * How the opencode backend finds its server:
 *   - `"managed"` — mygitui detects the CLI and spawns the server itself
 *     (default; the t3-style "enable and it just works" path).
 *   - `"attach"`  — the user runs the server; we discover/attach to it.
 */
export type OpencodeMode = "managed" | "attach";

/** Non-secret AI configuration (persisted; localStorage `mygitui.ai`). */
export interface AiConfig {
  /** Preferred backend for new requests. */
  backend: AiBackend;
  /** opencode server mode; default {@link DEFAULT_OPENCODE_MODE}. */
  opencodeMode?: OpencodeMode;
  /**
   * Master switch for the opencode backend; default `true` (opt-out).
   * `false` mirrors t3's "disabled" state: nothing is probed or spawned
   * and features route to the fallback backend only.
   */
  opencodeEnabled?: boolean;
  /**
   * Attach mode: manual server base URL. When unset the supervisor
   * autodiscovers the default {@link DEFAULT_OPENCODE_URL}.
   */
  opencodeUrl?: string;
  /** OpenCode model id (`provider/model`); unset uses the server default. */
  opencodeModel?: string;
  /** OpenRouter model id (`provider/model`); default when generate has none. */
  openrouterModel?: string;
  /**
   * When the preferred backend is unavailable, allow silently using the
   * other one. Default `true`.
   */
  allowFallback?: boolean;
  /**
   * Master switch for ALL AI features (M13); default `true` (opt-out).
   * `false` hides every AI affordance (feature buttons, health chip,
   * assistant panel, palette entries), refuses runs at the store gate,
   * and cancels in-flight jobs.
   */
  enabled?: boolean;
  /**
   * Per-feature execution modes (M13 chunk 5; glossary "Feature mode"):
   * `"auto"` runs agentically when a v2 opencode path exists (else
   * single-shot), `"single-shot"` never goes agentic, `"off"` disables the
   * feature. Persisted as modes; the parser upgrades legacy booleans
   * (`true` → `"auto"`, `false` → `"off"`) in place. Absent = `"auto"`.
   */
  features?: Record<string, AiFeatureMode>;
  /** Show live AI job rows in the status bar; default `true`. */
  statusBar?: boolean;
  /**
   * Floating-assistant status-pill segments (glossary "Status pill"):
   * which progress details the collapsed pill may show. Absent fields
   * resolve via {@link resolveAssistantPillConfig} (the Standard preset).
   * Approval/error states are never configurable — they always override.
   */
  assistantPill?: AssistantPillConfig;
  /**
   * Agentic-run budget caps (M13 agentic runs); absent fields fall back
   * to {@link AGENTIC_WALL_CLOCK_MS} / {@link AGENTIC_TOOL_CALLS_MAX}.
   */
  agenticBudget?: AiAgenticBudget;
  /**
   * Chat runtime mode (glossary "Runtime mode"): how much the agentic
   * assistant may do without asking. Absent = `"approval-required"`.
   * Only chat turns read it; diagnose runs always use the approval
   * required rules.
   */
  chatRuntimeMode?: AiRuntimeMode;
  /** Per-repository opt-in: AI features stay off until the user allows. */
  repoOptIn: Record<string, boolean>;
  /**
   * Workspaces (real paths) the user chose to keep on the scratch
   * OpenCode workspace after the runtime refused to traverse them
   * (Windows ERROR_UNTRUSTED_MOUNT_POINT through a junction/subst/WSL
   * mount). Remembering a path silences the one-time trust prompt for
   * it; absent = ask once per path.
   */
  untrustedScratchWorkspaces?: string[];
}

/**
 * Which progress segments the floating assistant's status pill may show
 * while a chat run is in flight and the panel is collapsed. Every
 * segment is optional at rest; {@link resolveAssistantPillConfig} fills
 * the Standard preset underneath.
 */
export interface AssistantPillConfig {
  /** Elapsed-time suffix (e.g. "1m 05s"). */
  elapsed?: boolean;
  /** Tail of the streamed reply text. */
  streamPreview?: boolean;
  /** Tail of the latest reasoning ("thinking") part. */
  reasoningPreview?: boolean;
  /** Latest tool name + call count ("grep · 3/40"). */
  toolUsage?: boolean;
  /** Live token-usage total. */
  tokens?: boolean;
}

/** Named pill-segment bundles (Settings → AI → Floating assistant). */
export type AssistantPillPreset = "minimal" | "standard" | "verbose";

/** The preset bundles: Minimal = phase + elapsed; Standard adds tool usage; Verbose adds previews + tokens. */
export const ASSISTANT_PILL_PRESETS: Record<AssistantPillPreset, Required<AssistantPillConfig>> = {
  minimal: {
    elapsed: true,
    streamPreview: false,
    reasoningPreview: false,
    toolUsage: false,
    tokens: false,
  },
  standard: {
    elapsed: true,
    streamPreview: false,
    reasoningPreview: false,
    toolUsage: true,
    tokens: false,
  },
  verbose: {
    elapsed: true,
    streamPreview: true,
    reasoningPreview: true,
    toolUsage: true,
    tokens: true,
  },
};

/** Resolves the effective pill segments: the Standard preset under any persisted overrides. */
export function resolveAssistantPillConfig(
  config: Pick<AiConfig, "assistantPill">,
): Required<AssistantPillConfig> {
  const base = ASSISTANT_PILL_PRESETS.standard;
  const p = config.assistantPill ?? {};
  return {
    elapsed: p.elapsed ?? base.elapsed,
    streamPreview: p.streamPreview ?? base.streamPreview,
    reasoningPreview: p.reasoningPreview ?? base.reasoningPreview,
    toolUsage: p.toolUsage ?? base.toolUsage,
    tokens: p.tokens ?? base.tokens,
  };
}

/**
 * Budget caps for ONE agentic run (both enforced by the run controller:
 * a breach fires a session interrupt and settles the run as
 * budget-stopped — partial text is kept). Overridable in AI settings so
 * users can loosen or tighten the ceiling.
 */
export interface AiAgenticBudget {
  /** Wall-clock cap per run in milliseconds; default {@link AGENTIC_WALL_CLOCK_MS}. */
  maxWallClockMs?: number;
  /** Tool-call cap per run; default {@link AGENTIC_TOOL_CALLS_MAX}. */
  maxToolCalls?: number;
}

/** Default wall-clock cap per agentic run (5 minutes). */
export const AGENTIC_WALL_CLOCK_MS = 5 * 60_000;

/** Default tool-call cap per agentic run (40 calls). */
export const AGENTIC_TOOL_CALLS_MAX = 40;

/** A fully resolved agentic budget (no optional fields). */
export interface AgenticBudget {
  maxWallClockMs: number;
  maxToolCalls: number;
}

/** Resolves the effective agentic budget: config overrides, else defaults. */
export function resolveAgenticBudget(config: AiConfig): AgenticBudget {
  const budget = config.agenticBudget;
  return {
    maxWallClockMs:
      typeof budget?.maxWallClockMs === "number" && budget.maxWallClockMs > 0
        ? budget.maxWallClockMs
        : AGENTIC_WALL_CLOCK_MS,
    maxToolCalls:
      typeof budget?.maxToolCalls === "number" && budget.maxToolCalls > 0
        ? budget.maxToolCalls
        : AGENTIC_TOOL_CALLS_MAX,
  };
}

/**
 * Per-feature execution mode (glossary "Feature mode"): `"auto"` runs
 * agentically when the backend can serve it, `"single-shot"` pins the
 * context-gathered path, `"off"` disables the feature.
 */
export type AiFeatureMode = "auto" | "single-shot" | "off";

/**
 * Runtime mode for agentic chat (glossary "Runtime mode"):
 *   - `"approval-required"` — shell/edit/external tools ask first;
 *   - `"auto-accept-edits"` — edits auto-allow, shell still asks;
 *   - `"full-access"` — every tool auto-allows (session rules are a
 *     single `{*, *, allow}`).
 * The session-rule builder lives in `toolPolicy.ts`.
 */
export type AiRuntimeMode = "approval-required" | "auto-accept-edits" | "full-access";

/** All chat runtime modes, canonical order (settings radio order). */
export const AI_RUNTIME_MODES: readonly AiRuntimeMode[] = [
  "approval-required",
  "auto-accept-edits",
  "full-access",
] as const;

/** Runtime mode used when config does not say. */
export const DEFAULT_CHAT_RUNTIME_MODE: AiRuntimeMode = "approval-required";

/** Resolves the effective chat runtime mode (absent = the default). */
export function resolveChatRuntimeMode(config: AiConfig): AiRuntimeMode {
  return config.chatRuntimeMode ?? DEFAULT_CHAT_RUNTIME_MODE;
}

/** Normalizes one persisted features entry (legacy booleans, junk). */
export function parseFeatureMode(value: unknown): AiFeatureMode {
  if (value === false) return "off";
  if (value === "single-shot" || value === "off") return value;
  // `true`, "auto" and anything unknown normalize to the default ("auto"):
  // the row is kept (the settings checkbox reads it) but never disables or
  // pins a mode the app does not know.
  return "auto";
}

/** opencode mode used when config does not say (managed = just works). */
export const DEFAULT_OPENCODE_MODE: OpencodeMode = "managed";

/**
 * Resolves the effective opencode mode. Legacy configs (M6–M11) only set
 * `opencodeUrl` — an explicit manual URL implies attach; everything else
 * defaults to managed.
 */
export function resolveOpencodeMode(config: AiConfig): OpencodeMode {
  if (config.opencodeMode) return config.opencodeMode;
  if (config.opencodeUrl) return "attach";
  return DEFAULT_OPENCODE_MODE;
}

/**
 * What the opencode provider should do for the next request, decided by
 * the store from config (`disabled` short-circuits everything).
 */
export type OpencodeResolve = "disabled" | "managed" | "attach";

/** Resolves the provider behavior for opencode from config. */
export function resolveOpencode(config: AiConfig): OpencodeResolve {
  if (config.opencodeEnabled === false) return "disabled";
  return resolveOpencodeMode(config);
}

/** Default non-secret config (before the user changes anything). */
export function defaultAiConfig(): AiConfig {
  return { backend: "opencode", allowFallback: true, repoOptIn: {} };
}

/**
 * The AI features mygitui can run: the v1 + M13 builtin kinds plus the
 * user's custom prompt library — each enabled custom entry synthesizes a
 * `` `custom.<entryId>` `` kind (see `ai/customPrompts.svelte.ts` and the
 * registry's query-time merge). Builtin kinds stay a closed union; the
 * template-literal member is the ONE open slot.
 */
export type FeatureKind =
  | "commit-message"
  | "pr-title-body"
  | "explain-hunk"
  | "explain-selection"
  | "review-staged"
  | "stash-message"
  | "branch-name"
  | "explain-commit"
  | "explain-blame"
  | "diagnose-workflow"
  | "diagnose-action"
  | "conflict-assist"
  | "release-notes"
  | "detect-actions"
  | `custom.${string}`;

/** A model offered by a backend (flattened; selection lists + defaults). */
export interface ModelInfo {
  /**
   * Canonical id passed to {@link AiProvider.generate} as `model`.
   * opencode: `"providerID/modelID"`; openrouter: the OpenRouter slug
   * (`"anthropic/claude-sonnet-4.5"`).
   */
  id: string;
  /** Owning provider id when the backend hosts several (opencode). */
  provider?: string;
  /** Human label for pickers (may equal `id`). */
  label?: string;
}

/** Token/usage accounting for one finished run (all fields best-effort). */
export interface AiUsage {
  inputTokens?: number;
  outputTokens?: number;
  totalTokens?: number;
  /** Provider-reported cost in USD when it reports one (OpenRouter). */
  costUsd?: number;
}

/**
 * Lifecycle phase of an AI job (M13): the run machine is
 * `queued → gathering → prompting → generating → parsing → done | cancelled | error`.
 * Declared here (not in `jobs.svelte.ts`) so plain `.ts` feature code can
 * emit phases without importing a runes module.
 */
export type AiJobPhase =
  | "queued"
  | "gathering"
  | "prompting"
  | "generating"
  | "parsing"
  | "done"
  | "cancelled"
  | "error";

/** Successful generation. */
export interface AiResult {
  /** The generated text (backend-specific post-processing already applied). */
  text: string;
  /** Model that answered (resolved id, not just the requested one). */
  model: string;
  /** Backend that actually served the request (fallback aware). */
  backend: AiBackend;
  /** Wall-clock round trip in milliseconds. */
  elapsedMs: number;
  /** Token/usage accounting when the backend reports it. */
  usage?: AiUsage;
  /**
   * opencode session that served an agentic run (chat threads bind one
   * session 1:1; throwaway runs remove theirs). Absent on single-shot.
   */
  sessionID?: string;
  /**
   * Agentic budget outcome (chunk 6): a budget cap fired and the run was
   * interrupted — `text` holds the partial output. Absent otherwise.
   */
  budgetStopped?: boolean;
  /** Tool calls observed before the budget stop (with `budgetStopped`). */
  budgetToolCalls?: number;
  /**
   * Live-progress timeline of an agentic run (tool rows with
   * input/progress/output tails, reasoning tail, shell/skill rows,
   * step/retry/compaction tallies), capped for persistence. Chat
   * bubbles carry it so finished turns keep their progress visible,
   * like T3's completed items. Absent on single-shot runs.
   */
  progress?: AgenticProgressSnapshot;
}

/** Uniform failure for anything AI: which backend and a safe message. */
export class AiError extends Error {
  /** Backend that failed, when one was involved. */
  readonly backend: AiBackend | null;
  /** Static machine-readable kind (UI decides retry vs reconfigure). */
  readonly kind: AiErrorKind;
  /** Underlying error, when there was one (never serialized into `message`). */
  readonly cause?: unknown;

  constructor(
    kind: AiErrorKind,
    message: string,
    options?: { backend?: AiBackend | null; cause?: unknown },
  ) {
    super(message);
    this.name = "AiError";
    this.kind = kind;
    this.backend = options?.backend ?? null;
    this.cause = options?.cause;
  }
}

/** Coarse failure categories. */
export type AiErrorKind =
  /** Backend not reachable / not running. */
  | "unavailable"
  /** Credentials missing or rejected (never names the secret). */
  | "unauthenticated"
  /** User has not opted in for this repository. */
  | "opt-in"
  /** Backend answered but unusably (parse error, empty, non-2xx). */
  | "bad-response"
  /** Request cancelled by an AbortSignal. */
  | "cancelled"
  /** Anything else. */
  | "unknown";

/** True when `err` is an {@link AiError}. */
export function isAiError(err: unknown): err is AiError {
  return err instanceof AiError;
}

/**
 * Whether a failed agentic run may be retried WITHOUT tools (chunk 6):
 * only a POST-start `unavailable`-class failure (connection lost, dead
 * stream). A pre-start refusal already fell back to single-shot, and
 * budget stops, cancellations and other failures are never retried this
 * way. `runStarted` is the caller's `onController` flag.
 */
export function isRetryableWithoutTools(err: unknown, runStarted: boolean): boolean {
  return runStarted && isAiError(err) && err.kind === "unavailable";
}

/** Safe message for toasts/logs: never leaks secret material. */
export function aiErrorMessage(err: unknown): string {
  return describeError(err);
}
