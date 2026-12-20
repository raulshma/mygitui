/**
 * opencode backend adapter (M6, lane H1; M12 adds managed serve).
 *
 * Resolution order for the server base URL (the `resolve` option, wired
 * from config by the store):
 *   - `"managed"`  — the app owns the server: ask the Rust side for the
 *     managed `opencode serve` state and lazily start it when not running
 *     (t3-style: detect the CLI, spawn on a free port, done). Requires
 *     Tauri; the store only selects this mode when IPC is available.
 *   - `"disabled"` — opencode is switched off in settings: fail fast with
 *     an actionable message, never probing or spawning anything.
 *   - `"attach"`   — probe the manual base URL from settings, then the
 *     default `http://127.0.0.1:4096`. Candidates are strictly identified
 *     (JSON `/api/info` or `/global/health`, 2s timeout) — a 200 alone
 *     does not make an opencode server.
 *
 * Both server generations are supported (t3-style runtime routing by probe,
 * see `probeOpencodeServer`): 1.x through `@opencode-ai/sdk`
 * (`createOpencodeClient`, sync prompt round trip) and 2.x through
 * `@opencode/client` (promise client, temp-session prompt + `/api/event`
 * wait — 2.x `generate` endpoints 403 on the free tier, so one-shot
 * generation prompts in a temporary session like t3's `textGeneration`).
 * The health/discovery probes use plain fetch because neither SDK surface
 * has a health endpoint.
 *
 * Auth: every request carries `Authorization: Basic base64("opencode:" +
 * password)` — injected by wrapping the fetch instance handed to the SDKs,
 * so no secret is stored on the client objects or logged anywhere. In
 * managed mode a 2.x server's generated `OPENCODE_PASSWORD` (Rust serve
 * registry) takes precedence over the keyring password; 1.x managed
 * servers carry no password and the keyring value is used as-is.
 *
 * SSE liveness: the provider owns the event-stream subscription
 * ({@link OpenCodeProvider.subscribeLiveness}) — it resolves the whole
 * connection fresh per attempt (rotated managed passwords included) and
 * picks the generation-specific stream path (`/event` v1, `/api/event`
 * v2); `opencodeEvents.ts` only frames the SSE bytes.
 *
 * Sessions: 1.x sessions are reused per `sessionKey` (features pass the
 * repoId), titled "mygitui". 2.x generations run in a temporary session
 * that is removed afterwards (free-tier-safe). Text generation on 1.x is
 * the synchronous prompt round trip (`POST /session/{id}/message`): the
 * response already contains the assistant parts, so no event stream is
 * needed for one-shot features.
 *
 * Every SDK/fetch call is wrapped; failures surface as
 * `AiError{backend: "opencode"}` with safe (secret-free) messages.
 */

// Client-only subpath: the package root also re-exports ./server.js, whose
// node-only deps (`which`, cross-spawn) read bare `process` at module scope
// and crash the webview bundle.
//
// Both SDK modules are imported dynamically (see the factories below):
// statically they would be parsed on every app launch — including launches
// that never touch an AI feature — because the providers are constructed
// eagerly by the AI store.
import type { OpencodeClient } from "@opencode-ai/sdk/client";
import type { OpenCode as OpenCodeV2Namespace } from "@opencode/client";
import { DEFAULT_OPENCODE_URL } from "./provider";
import type {
  AiGenerateRequest,
  AiProvider,
  AiProbeResult,
  ResolvedConnection,
  Unsubscribe,
} from "./provider";
import { subscribeOpencodeEvents, type OpencodeEventSession } from "./opencodeEvents";
import { AgenticRunController, resolveAskTimeoutMs } from "./agenticRun.svelte";
import type {
  AgenticApprovalSummary,
  AgenticBudgetReason,
  AgenticProgressSnapshot,
  AgenticStep,
} from "./agenticRun.svelte";
import { agentFor, agentPathRules, sameRules, sessionRules } from "./toolPolicy";
import type { SessionPermissionRule } from "./toolPolicy";
import { AiError } from "./types";
import type {
  AgenticBudget,
  AiBackend,
  AiResult,
  AiRuntimeMode,
  AiUsage,
  ModelInfo,
  OpencodeResolve,
} from "./types";
import { usageFromSdk } from "./openrouter";
import { describeError } from "$lib/errors";

/** v2 promise-client type (resolved through {@link v2MakeFactory}). */
export type OpenCodeV2Client = ReturnType<
  typeof OpenCodeV2Namespace.make
>;

/** Memoized SDK factory (dynamic import resolves once, then caches). */
let createOpencodeClient: typeof import("@opencode-ai/sdk/client")["createOpencodeClient"] | null =
  null;

/** Resolves `createOpencodeClient`, importing the SDK on first use. */
async function sdkClientFactory(): Promise<
  NonNullable<typeof createOpencodeClient>
> {
  if (!createOpencodeClient) {
    const sdk = await import("@opencode-ai/sdk/client");
    createOpencodeClient = sdk.createOpencodeClient;
  }
  return createOpencodeClient;
}

/** Memoized v2 client factory (dynamic import resolves once, then caches). */
let makeV2Client: typeof OpenCodeV2Namespace.make | null = null;

/** Resolves the v2 `OpenCode.make`, importing `@opencode/client` on first use. */
async function v2MakeFactory(): Promise<NonNullable<typeof makeV2Client>> {
  if (!makeV2Client) {
    const mod = await import("@opencode/client");
    makeV2Client = mod.OpenCode.make;
  }
  return makeV2Client;
}

/** Test/seeding helper: forgets both memoized SDK factories. */
export function __resetOpencodeClientFactories(): void {
  createOpencodeClient = null;
  makeV2Client = null;
}

/** Health probe timeout (ms) — the server is local; slow means absent. */
export const HEALTH_TIMEOUT_MS = 2_000;

/** v2 one-shot generation timeout (ms) — t3's `GENERATION_TIMEOUT`. */
export const V2_GENERATION_TIMEOUT_MS = 3 * 60_000;

/**
 * Grace added ON TOP of the agentic wall-clock budget for the last-resort
 * backstop timeout ({@link withTimeout}): the budget controller fires the
 * session interrupt at the cap itself, and the server confirms with
 * `session.execution.interrupted` — the backstop only rejects when that
 * confirmation never arrives (dead stream), so it must never fire first.
 */
export const V2_AGENTIC_BACKSTOP_GRACE_MS = 10_000;

/**
 * v2 model-list retry budget (ms) — t3's `makeOpenCode2ModelLoader`: a
 * server loads its catalog lazily and lists nothing for its first few
 * hundred milliseconds (a managed spawn is always fresh), so an empty
 * list is re-read for a while instead of surfacing as "no models".
 */
export const V2_MODEL_LIST_TIMEOUT_MS = 5_000;

/** Spacing (ms) between empty v2 model-list re-reads — t3's `250 millis`. */
export const V2_MODEL_LIST_RETRY_MS = 250;

/**
 * Empty agent-list retry budget (ms) — t3's agent loader: a freshly
 * spawned server lists no agents for its first moments, so an empty
 * `agent.list` is re-read (~250 ms spacing) for up to ~5 s before the
 * run proceeds without preserved agent path rules.
 */
export const V2_AGENT_LIST_TIMEOUT_MS = 5_000;

/**
 * v2 one-shot permissions (t3's `GENERATION_PERMISSIONS`): nothing in a
 * text generation needs a tool, so every tool asks and asks are rejected
 * as they arrive. Denying outright gets the session refused on free-tier
 * models; an unanswered ask would hang the wait.
 */
const V2_GENERATION_PERMISSIONS = [
  { action: "*", resource: "*", effect: "ask" },
] as const;

/**
 * One saved "always" allow rule (opencode v2, project-scoped). The
 * server scopes rules to the project it created them in; the client side
 * never mints project ids (the server resolves them from the session
 * directory), so `list` passes NO project filter — the settings surface
 * shows `projectID` per row so a rule from another project is visible.
 */
export interface SavedPermission {
  id: string;
  /** Server-side project the rule is scoped to. */
  projectID: string;
  /** Tool action the rule allows (e.g. "shell"). */
  action: string;
  /** Resource pattern the rule allows (e.g. "git status *"). */
  resource: string;
}

/** Options for one agentic run ({@link OpenCodeProvider.runAgentic}). */
export interface AgenticRunOptions {
  /** System prompt (instructions); folded into the text like single-shot. */
  system?: string;
  /** The user prompt (task). */
  prompt: string;
  /** `provider/model` override; default is the configured/settings model. */
  model?: string;
  /**
   * Session affinity hint (repo id) — resolves the workspace directory
   * the same way single-shot generation does.
   */
  sessionKey?: string;
  /**
   * REUSE an existing persistent session (chat threads bind one opencode
   * session 1:1): no `session.create`, no teardown — the run prompts into
   * the given session and leaves it alive. A session-lost failure
   * (deleted server-side, reinstall) downgrades gracefully: a fresh
   * session is created and the prompt retried once, with the NEW id in
   * the result for the caller to persist.
   */
  sessionID?: string;
  /**
   * CREATE-and-keep: the run makes its own policy-injected session and
   * leaves it alive, returning the id for the caller to bind (the FIRST
   * message of a persistent thread — the binding only exists after the
   * first run). With `sessionID` present this flag is implied. Neither
   * `sessionID` nor `keepSession`: throwaway mode — create + remove at
   * the end (chunk 4's per-invocation features).
   */
  keepSession?: boolean;
  /** Cancellation. */
  signal?: AbortSignal;
  /**
   * Called once routing resolved which model serves the run (the job
   * store's live "via <backend>" badge, mirroring single-shot timing).
   */
  onServing?: (backend: AiBackend, model: string | null) => void;
  /**
   * Streams partial text per completed `session.text.ended` part (same
   * incremental chunks as single-shot streaming) — feeds the job ticket's
   * live preview so a cancelled run keeps what arrived before the abort.
   */
  onDelta?: (delta: string) => void;
  /**
   * Per-run budget cap override; absent fields fall back to the
   * provider's configured budget (itself defaulting to the `types.ts`
   * constants).
   */
  budget?: Partial<AgenticBudget>;
  /**
   * Invoked once the run's {@link AgenticRunController} exists (before
   * the prompt goes out) so the caller can bind its reactive state
   * (pending approvals, steps) while the run is in flight.
   */
  onController?: (controller: AgenticRunController) => void;
  /**
   * Chat runtime mode for this run's session rules (see
   * `toolPolicy.sessionRules`); absent = approval-required. Wired by
   * `AiStore` from config for chat turns; diagnose runs omit it.
   */
  runtimeMode?: AiRuntimeMode;
  /**
   * Plan interaction: names the "plan" agent and denies edits in the
   * session rules. Absent = the "build" agent.
   */
  plan?: boolean;
  /** Extra roots auto-allowed for `external_directory` in the rules. */
  extraRoots?: readonly string[];
}

/** Result of one agentic run ({@link OpenCodeProvider.runAgentic}). */
export interface AgenticRunResult {
  /** The generated text (partial when budget-stopped). */
  text: string;
  /** Model that served the run (resolved id). */
  model: string;
  /** Token/usage accounting when the server reports it. */
  usage: AiUsage | undefined;
  /** Tool calls observed, in order (id, input, executed, outcome). */
  steps: AgenticStep[];
  /** True when a budget cap fired and the run was interrupted. */
  budgetStopped: boolean;
  /** Which cap fired (`null` when the run finished normally). */
  budgetReason: AgenticBudgetReason | null;
  /** Approval tallies over the run (asked/auto-rejected/approved/rejected/expired). */
  approvals: AgenticApprovalSummary;
  /** The run's controller (reactive `pending`/`steps`; disposed at end). */
  controller: AgenticRunController;
  /** The opencode session the run executed in (removed at the end for now). */
  sessionID: string;
  /** Wall-clock round trip in milliseconds. */
  elapsedMs: number;
  /** Frozen live-progress timeline (persisted on the chat bubble). */
  progress: AgenticProgressSnapshot;
}

/** Title given to sessions mygitui creates on the server. */
export const SESSION_TITLE = "mygitui";

/** Minimal fetch surface used here (subset of DOM fetch; injectable). */
export type FetchLike = typeof fetch;

/**
 * Managed-serve state (Rust IPC). `password` is the generated
 * `OPENCODE_PASSWORD` of a running managed 2.x server (`null`/absent on
 * 1.x servers, which carry no password). In-memory only, never persisted.
 */
export interface ManagedServeState {
  running: boolean;
  url: string | null;
  error: string | null;
  password?: string | null;
}

/**
 * Managed-serve surface (Rust IPC). Injectable so tests exercise the
 * managed path without a Tauri runtime.
 */
export interface ManagedServe {
  /** Current managed-server state (starts nothing). */
  status(): Promise<ManagedServeState>;
  /** Starts the managed server (idempotent) / returns its state. */
  start(): Promise<ManagedServeState>;
}

/** Options for building an {@link OpenCodeProvider}. */
export interface OpenCodeOptions {
  /**
   * Decides how to reach the server (see the module doc). Defaults to
   * `"attach"` (tests).
   */
  resolve?: () => OpencodeResolve;
  /**
   * Attach mode: manual base URL (settings override). When unset,
   * {@link discover} probes {@link DEFAULT_OPENCODE_URL}. A setter so the
   * adapter survives settings changes without being rebuilt.
   */
  url?: string | (() => string | undefined | null);
  /**
   * Managed-mode bridge to the Rust serve registry. Required only when
   * `resolve` can return `"managed"`.
   */
  managed?: () => ManagedServe | null;
  /** Maps a session key (repo id) to its workspace directory for SDK calls. */
  directory?: (sessionKey?: string) => string | undefined;
  /**
   * Resolves the basic-auth password (keyring read), or `null` when none
   * is configured. Lazy so generate/check always see the current secret.
   */
  password?: () => Promise<string | null>;
  /** Selected model id, or `undefined` to use OpenCode's server default. */
  defaultModel?: string | (() => string | null | undefined);
  /**
   * Resolves the agentic-run budget caps from config (M13), read live per
   * run. Absent → the `types.ts` constants apply.
   */
  agenticBudget?: () => AgenticBudget | undefined;
  /**
   * Resolves the configured approval auto-reject timeout (seconds)
   * from config (M6), read live per ask. Absent → client defaults
   * (remote 300 s / desktop 120 s).
   */
  approvalTimeoutSeconds?: () => number | undefined;
  /** Injectable fetch (tests); defaults to `globalThis.fetch`. */
  fetchImpl?: FetchLike;
  /**
   * Routes one call to the opencode on ANOTHER machine (the AI-machine
   * choice, `aiTargets.svelte.ts`): returns that machine's options plus a
   * cache key, or `null` for this device. Read per call with the call's
   * session key, so the same adapter serves every repository on whichever
   * machine the user chose.
   */
  machine?: (sessionKey?: string, machineKey?: string) => OpencodeRoute | null;
}

/** One machine's provider wiring (see {@link OpenCodeOptions.machine}). */
export interface OpencodeRoute {
  /** Stable machine identity — one provider instance is kept per key. */
  key: string;
  /** Human name of the machine (activity records, refusals). */
  label?: string;
  options: OpenCodeOptions;
  /** Message refusing an agentic run on this route (`null` = allowed). */
  refuseAgentic?: (sessionKey?: string) => string | null;
}

/**
 * Health/discovery probing, t3-style (versionProbe.ts): a candidate base
 * URL only counts as an opencode server when an endpoint answers
 * `application/json` with a body that decodes to a known shape —
 * `/api/info` `{version, pid}` for 2.x servers, `/global/health`
 * `{healthy: true, version}` for 1.x. A 200 alone is NOT enough: opencode
 * servers serve their web UI's HTML with a 200 on unknown paths, so a
 * lenient probe misclassifies any server (and unrelated local services)
 * as "opencode".
 */

/** Which server API generation answered the probe. */
export type OpencodeServerKind = "v1" | "v2";

/** A server that identified itself as opencode. */
export interface OpencodeServer {
  base: string;
  kind: OpencodeServerKind;
  /** Server-reported `x.y.z`, when parseable. */
  version: string | null;
}

/** Outcome of probing one candidate base URL. */
export type OpencodeProbe =
  | { state: "ok"; server: OpencodeServer }
  | { state: "unauthorized"; status: number }
  | { state: "absent"; status: number };

/** True when the content type advertises JSON (HTML web-UI replies fail). */
export function isJsonContentType(contentType: string | null): boolean {
  return contentType !== null && /application\/(?:json|\S*json)/i.test(contentType);
}

/** Decodes the v1 `/global/health` body; resolves the version or `null`. */
export function decodeHealthV1(text: string): string | null {
  try {
    const parsed: unknown = JSON.parse(text);
    if (
      typeof parsed === "object" &&
      parsed !== null &&
      (parsed as { healthy?: unknown }).healthy === true &&
      typeof (parsed as { version?: unknown }).version === "string"
    ) {
      return (parsed as { version: string }).version;
    }
    return null;
  } catch {
    return null;
  }
}

/** Decodes the v2 `/api/info` body; resolves the version or `null`. */
export function decodeInfoV2(text: string): string | null {
  try {
    const parsed: unknown = JSON.parse(text);
    if (
      typeof parsed === "object" &&
      parsed !== null &&
      typeof (parsed as { version?: unknown }).version === "string" &&
      typeof (parsed as { pid?: unknown }).pid === "number"
    ) {
      return (parsed as { version: string }).version;
    }
    return null;
  } catch {
    return null;
  }
}

/** One GET with an abort timeout; `null` on network failure. Never throws. */
async function fetchText(
  url: URL,
  fetchImpl: FetchLike,
  timeoutMs: number,
  password?: string | null,
): Promise<{ status: number; contentType: string | null; text: string } | null> {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  try {
    const response = await fetchImpl(url, {
      signal: controller.signal,
      ...(password ? { headers: { Authorization: basicAuthHeader(password) } } : {}),
    });
    let text = "";
    try {
      text = await response.text();
    } catch {
      text = "";
    }
    const contentType = response.headers?.get?.("content-type") ?? null;
    return { status: response.status, contentType, text };
  } catch {
    return null;
  } finally {
    clearTimeout(timer);
  }
}

/**
 * Probes `base` for an opencode server, t3-order: `/api/info` (2.x) first,
 * then `/global/health` (1.x). A 401/403 with a JSON body means an
 * opencode server is listening but needs the basic-auth password —
 * reported as `unauthorized`. A 401/403 without JSON (an unrelated
 * guarded service's login page) is NOT opencode: the probe continues to
 * the next path instead of misidentifying it. Only a 200 JSON reply
 * with a decodable body identifies the server (see the module probe doc).
 */
export async function probeOpencodeServer(
  base: string,
  fetchImpl: FetchLike = fetch,
  timeoutMs = HEALTH_TIMEOUT_MS,
  password?: string | null,
): Promise<OpencodeProbe> {
  let lastStatus = 0;
  let root: URL;
  try {
    root = new URL(base);
  } catch {
    return { state: "absent", status: 0 };
  }
  if (root.protocol !== "http:" && root.protocol !== "https:") {
    return { state: "absent", status: 0 };
  }
  for (const path of ["/api/info", "/global/health"] as const) {
    // Keep reverse-proxy path prefixes and routing queries from the configured URL.
    const endpoint = new URL(root);
    endpoint.pathname = `${endpoint.pathname.replace(/\/+$/, "")}${path}`;
    const reply = await fetchText(endpoint, fetchImpl, timeoutMs, password);
    if (!reply) return { state: "absent", status: 0 };
    lastStatus = reply.status;
    if (reply.status === 401 || reply.status === 403) {
      if (isJsonContentType(reply.contentType)) {
        return { state: "unauthorized", status: reply.status };
      }
      continue;
    }
    if (reply.status === 200 && isJsonContentType(reply.contentType)) {
      const version = path === "/api/info" ? decodeInfoV2(reply.text) : decodeHealthV1(reply.text);
      if (version !== null) {
        return {
          state: "ok",
          server: { base, kind: path === "/api/info" ? "v2" : "v1", version },
        };
      }
    }
  }
  return { state: "absent", status: lastStatus };
}

/** What {@link discoverOpencode} found across its candidates. */
export interface Discovery {
  /** The first candidate that identified itself as opencode. */
  server: OpencodeServer | null;
  /** First candidate that answered 401/403 (server present, auth needed). */
  unauthorizedBase: string | null;
}

/**
 * Autodiscovers a running opencode server. Order: manual `url` (when set),
 * then {@link DEFAULT_OPENCODE_URL}; each candidate is strictly identified
 * by {@link probeOpencodeServer}.
 */
export async function discoverOpencode(
  manualUrl?: string | null,
  fetchImpl: FetchLike = fetch,
  password?: string | null,
): Promise<Discovery> {
  const candidates = manualUrl
    ? [...new Set([manualUrl, DEFAULT_OPENCODE_URL])]
    : [DEFAULT_OPENCODE_URL];
  let unauthorizedBase: string | null = null;
  for (const base of candidates) {
    const probe = await probeOpencodeServer(base, fetchImpl, HEALTH_TIMEOUT_MS, password);
    if (probe.state === "ok") return { server: probe.server, unauthorizedBase };
    if (probe.state === "unauthorized" && unauthorizedBase === null) {
      unauthorizedBase = base;
    }
  }
  return { server: null, unauthorizedBase };
}

/** Builds the `Authorization: Basic …` header value for a password. */
export function basicAuthHeader(password: string): string {
  // Basic auth is UTF-8 on OpenCode servers; browser btoa accepts only bytes.
  const bytes = new TextEncoder().encode(`opencode:${password}`);
  let binary = "";
  for (let offset = 0; offset < bytes.length; offset += 0x8000) {
    binary += String.fromCharCode(...bytes.subarray(offset, offset + 0x8000));
  }
  const token = typeof btoa === "function" ? btoa(binary) : Buffer.from(bytes).toString("base64");
  return `Basic ${token}`;
}

/**
 * Normalizes a workspace directory for server calls. OpenCode 1.x resolves
 * the `x-opencode-directory` value with forward slashes only: a Windows
 * backslash path (git2's `C:\repo`, or Rust's canonicalized `\\?\C:\repo`)
 * is mis-parsed into a garbage project directory and every prompt fails
 * with a 500 "Unexpected server error". Verified against opencode 1.18.35:
 * `C:/repo` works, `C:\repo` and `\\?\C:\repo` do not.
 *
 * URI-form roots (`ssh://<device-id>/<path>` — a remote tab) yield
 * `undefined`: the opencode server is a local process and can never
 * resolve a remote device's filesystem, so such a "directory" makes every
 * call fail with `LocationNotFoundError` (verified against opencode
 * 2.2.1). Omitting the directory entirely lets the server's default
 * location — and its global model catalog — apply. Windows drive letters
 * (`C:/repo`) don't match the `scheme://` shape and stay untouched.
 */
export function normalizeDirectory(directory: string | null | undefined): string | undefined {
  if (!directory) return undefined;
  if (/^[a-z][a-z0-9+.-]*:\/\//i.test(directory)) return undefined;
  const stripped = directory.replace(/^\\\\\?\\/, "");
  const normalized = stripped.replace(/\\/g, "/");
  return normalized.length > 0 ? normalized : undefined;
}

/**
 * Wraps `fetch` so every request to the opencode base carries the basic
 * auth header. Request/init headers are merged (the SDK passes a `Request`
 * with its own headers); requests to other origins pass through untouched.
 */
export function authedFetch(
  base: string,
  password: () => Promise<string | null>,
  fetchImpl: FetchLike,
): FetchLike {
  return async (input, init?) => {
    const url =
      typeof input === "string"
        ? input
        : input instanceof URL
          ? input.toString()
          : input.url;
    const sameOrigin = url.startsWith(base);
    const secret = sameOrigin ? await password() : null;
    if (!sameOrigin || !secret) return fetchImpl(input, init);
    const headers = new Headers(input instanceof Request ? input.headers : undefined);
    for (const [key, value] of new Headers(init?.headers)) headers.set(key, value);
    headers.set("Authorization", basicAuthHeader(secret));
    return fetchImpl(input, { ...init, headers });
  };
}

/** True when `part` looks like an opencode text part. */
function isTextPart(part: unknown): part is { type: "text"; text: string } {
  return (
    typeof part === "object" &&
    part !== null &&
    (part as { type?: unknown }).type === "text" &&
    typeof (part as { text?: unknown }).text === "string"
  );
}

/**
 * Concatenates the text parts of an opencode message-parts array (the
 * sync prompt response's `parts`). Non-text parts (tool calls, reasoning,
 * step markers) are ignored; `null` when no text parts exist.
 */
export function partsToText(parts: unknown): string | null {
  if (!Array.isArray(parts)) return null;
  const chunks = parts.filter(isTextPart).map((p) => p.text);
  const joined = chunks.join("").trim();
  return joined.length > 0 ? joined : null;
}

/** Flattens the `/config/providers` reply into {@link ModelInfo} list. */
export function providersToModels(reply: unknown): ModelInfo[] {
  const out: ModelInfo[] = [];
  const providers = (reply as { providers?: unknown } | null)?.providers;
  if (!Array.isArray(providers)) return out;
  for (const provider of providers) {
    const providerID = (provider as { id?: unknown })?.id;
    if (typeof providerID !== "string" || providerID.length === 0) continue;
    const models = (provider as { models?: unknown })?.models;
    const entries = Array.isArray(models)
      ? models.map((m) => (m as { id?: unknown })?.id)
      : models && typeof models === "object"
        ? Object.keys(models as Record<string, unknown>)
        : [];
    for (const modelID of entries) {
      if (typeof modelID !== "string" || modelID.length === 0) continue;
      out.push({
        id: `${providerID}/${modelID}`,
        provider: providerID,
        label: `${providerID}/${modelID}`,
      });
    }
  }
  return out;
}

/**
 * Parses a `provider/model` slug into its parts (`null` when malformed).
 * Shared by both generations: v1 splits the same way for its prompt body,
 * v2 needs a `Model.Ref`-shaped `{providerID, id}` (t3's
 * `parseOpenCodeModelSlug`).
 */
export function parseModelSlug(slug: string | null | undefined): {
  providerID: string;
  modelID: string;
} | null {
  if (typeof slug !== "string") return null;
  const trimmed = slug.trim();
  const separator = trimmed.indexOf("/");
  if (separator <= 0 || separator === trimmed.length - 1) return null;
  return {
    providerID: trimmed.slice(0, separator),
    modelID: trimmed.slice(separator + 1),
  };
}

/**
 * Flattens a v2 `model.list` reply into a {@link ModelInfo} list
 * (t3's `loadOpenCode2Catalog` shape: `{providerID, id, name?}` entries;
 * `providerNames` is decoration from the optional `provider.list` read).
 * Ids stay `providerID/id` so selection/splitting matches v1.
 */
export function v2ModelsToInfos(
  models: ReadonlyArray<{
    providerID?: unknown;
    id?: unknown;
    name?: unknown;
  }>,
  providerNames?: ReadonlyMap<string, string>,
): ModelInfo[] {
  const out: ModelInfo[] = [];
  for (const model of models) {
    const providerID = (model as { providerID?: unknown })?.providerID;
    const modelID = (model as { id?: unknown })?.id;
    if (typeof providerID !== "string" || providerID.length === 0) continue;
    if (typeof modelID !== "string" || modelID.length === 0) continue;
    const providerName = providerNames?.get(providerID);
    const name = (model as { name?: unknown })?.name;
    const label =
      providerName && typeof name === "string" && name.length > 0
        ? `${name} (${providerID}/${modelID})`
        : `${providerID}/${modelID}`;
    out.push({ id: `${providerID}/${modelID}`, provider: providerID, label });
  }
  return out;
}

/** A resolved server plus the password that authenticates it. */
export interface ResolvedOpencodeServer {
  server: OpencodeServer;
  /** Basic-auth password (`null` when none). Never logged. */
  password: string | null;
}

/**
 * Shared tail of attach/managed server resolution: accept a probed server
 * of either generation, else throw the actionable `AiError` for the
 * outcome. The copy thunks keep the attach ("where it probed") and
 * managed ("try Re-check") wording site-specific and only evaluate on
 * the failing branch.
 */
function requireServer(
  outcome:
    | { state: "ok"; server: OpencodeServer }
    | { state: "unauthorized" }
    | { state: "absent" },
  copy: {
    unauthorized: () => string;
    absent: () => string;
  },
): OpencodeServer {
  if (outcome.state === "ok") return outcome.server;
  if (outcome.state === "unauthorized") {
    throw new AiError("unauthenticated", copy.unauthorized(), {
      backend: "opencode",
    });
  }
  throw new AiError("unavailable", copy.absent(), { backend: "opencode" });
}

/**
 * opencode {@link AiProvider} implementation. One instance per app is
 * enough (URL/password are read through setters, sessions keyed per
 * `sessionKey`).
 */
export class OpenCodeProvider implements AiProvider {
  readonly id = "opencode" as const;

  readonly #options: OpenCodeOptions;
  readonly #fetch: FetchLike;
  /** Lazily built v1 SDK client (rebuilt when the base URL changes). */
  #client: OpencodeClient | null = null;
  #clientKey: string | null = null;
  /** Lazily built v2 promise client (rebuilt when the base URL changes). */
  #clientV2: OpenCodeV2Client | null = null;
  #clientKeyV2: string | null = null;
  /** sessionKey → opencode session id, v1 only (in-memory only). */
  readonly #sessions = new Map<string, string>();
  /**
   * Managed 2.x server password from the Rust serve registry (in-memory
   * only). Refreshed on every managed resolution; v1 managed servers
   * carry none (`null`).
   */
  #managedPassword: string | null = null;
  /**
   * Last non-empty v2 model list (in-memory only). t3's loader keeps the
   * last loaded catalog standing in when a fresh read still lists nothing
   * after the retry budget, so the picker never flickers to empty.
   */
  #lastV2Models: ModelInfo[] = [];
  /**
   * Agent path rules per workspace directory (`agent.list`, in-memory
   * only). A server lists agents lazily like models, so only non-empty
   * reads are cached — an empty read after the retry budget must not
   * pin "no agent paths" forever.
   */
  readonly #agentPathsCache = new Map<string, SessionPermissionRule[]>();
  /**
   * Session rules last applied per opencode session id, so a reused
   * persistent session only gets a `session.update` when its rules
   * actually changed (runtime mode / grants / agent config drift).
   */
  readonly #appliedRules = new Map<string, SessionPermissionRule[]>();

  constructor(options: OpenCodeOptions = {}) {
    this.#options = options;
    this.#fetch = options.fetchImpl ?? fetch.bind(globalThis);
  }

  /** Current manual base URL (settings), if any. */
  #manualUrl(): string | undefined {
    const url = this.#options.url;
    if (typeof url === "function") return url() ?? undefined;
    return url ?? undefined;
  }

  /** Managed-serve bridge, or `null` when none is wired. */
  #managed(): ManagedServe | null {
    return this.#options.managed?.() ?? null;
  }

  /** Keyring password (attach auth, and managed fallback on 1.x). */
  async #keyringPassword(): Promise<string | null> {
    return (await this.#options.password?.().catch(() => null)) ?? null;
  }

  /**
   * Password for requests to `base`: the managed 2.x password when in
   * managed mode and one is known, else the keyring password. Dynamic so
   * SDK fetch wrappers always send the current secret without rebuilding
   * clients when it changes.
   */
  async #authPassword(): Promise<string | null> {
    if ((this.#options.resolve?.() ?? "attach") === "managed" && this.#managedPassword) {
      return this.#managedPassword;
    }
    return this.#keyringPassword();
  }

  /**
   * Managed mode: return the running server's state, lazily starting it when
   * needed (the CLI-detection failure copy comes from the Rust side).
   * Remembers the managed 2.x password for subsequent requests. Reuses
   * {@link ManagedServeState} (narrowed to a live URL) instead of a second
   * ad-hoc `{url, password}` shape.
   */
  async #managedConnection(
    managed: ManagedServe,
    startIfStopped = true,
  ): Promise<(ManagedServeState & { url: string }) | null> {
    const live = await managed.status().catch(() => null);
    if (live?.running && live.url) {
      this.#managedPassword = live.password ?? null;
      return { ...live, url: live.url, password: this.#managedPassword };
    }
    if (!startIfStopped) {
      this.#managedPassword = null;
      return null;
    }
    const started = await managed.start().catch(() => null);
    if (started?.running && started.url) {
      this.#managedPassword = started.password ?? null;
      return { ...started, url: started.url, password: this.#managedPassword };
    }
    this.#managedPassword = null;
    throw new AiError(
      "unavailable",
      started?.error ?? live?.error ?? "failed to reach the managed opencode server",
      { backend: "opencode" },
    );
  }

  /** Attach mode: strict autodiscovery over manual URL + default. */
  async #attachServer(): Promise<ResolvedOpencodeServer> {
    const manual = this.#manualUrl();
    const password = await this.#keyringPassword();
    const { server, unauthorizedBase } = await discoverOpencode(manual, this.#fetch, password);
    return {
      server: requireServer(
        server
          ? { state: "ok", server }
          : unauthorizedBase !== null
            ? { state: "unauthorized" }
            : { state: "absent" },
        {
          unauthorized: () =>
            `opencode server at ${unauthorizedBase} requires the basic-auth password (AI settings)`,
          absent: () =>
            manual
              ? `opencode server not reachable at ${manual} (health probe failed) — start it, clear the URL, or switch to Managed in AI settings`
              : `no opencode server found (probed ${DEFAULT_OPENCODE_URL}) — start one or switch to Managed in AI settings`,
        },
      ),
      password,
    };
  }

  /**
   * Resolves a server that identified itself as opencode per the
   * configured mode, plus the password that authenticates it. Throws
   * `AiError` (`unavailable`/`unauthenticated`) with safe, actionable
   * copy otherwise.
   */
  async #resolveServer(startIfStopped = true): Promise<ResolvedOpencodeServer> {
    const mode = this.#options.resolve?.() ?? "attach";
    if (mode === "disabled") {
      throw new AiError("unavailable", "opencode is disabled in AI settings", {
        backend: "opencode",
      });
    }
    if (mode === "managed") {
      const managed = this.#managed();
      if (!managed) {
        throw new AiError(
          "unavailable",
          "managed opencode requires the desktop app — switch to attach mode or another backend",
          { backend: "opencode" },
        );
      }
      const conn = await this.#managedConnection(managed, startIfStopped);
      if (!conn) {
        throw new AiError("unavailable", "managed opencode server is stopped", {
          backend: "opencode",
        });
      }
      const { url, password: managedPassword } = conn;
      // A managed 2.x server only accepts its generated password; a
      // managed 1.x server carries none, so the keyring value applies.
      const password = managedPassword ?? (await this.#keyringPassword());
      const probe = await probeOpencodeServer(url, this.#fetch, HEALTH_TIMEOUT_MS, password);
      return {
        server: requireServer(
          probe.state === "ok"
            ? probe
            : probe.state === "unauthorized"
              ? { state: "unauthorized" }
              : { state: "absent" },
          {
            unauthorized: () =>
              managedPassword
                ? "the managed opencode server rejected our request — restart it with Re-check in AI settings"
                : "the managed opencode server rejected our request — clear or fix the stored password in AI settings",
            absent: () =>
              "the managed opencode server did not answer a valid health probe — try Re-check in AI settings",
          },
        ),
        password,
      };
    }
    return this.#attachServer();
  }

  /** v1 SDK client for a base URL (rebuilt when the URL changes). */
  async #clientFor(base: string, rawDirectory?: string): Promise<OpencodeClient> {
    // Backslash directories (Windows paths, \\?\ canonical forms) break the
    // server's project resolution — see normalizeDirectory.
    const directory = normalizeDirectory(rawDirectory);
    const clientKey = `${base}\0${directory ?? ""}`;
    if (this.#client && this.#clientKey === clientKey) return this.#client;
    const createOpencodeClient = await sdkClientFactory();
    this.#client = createOpencodeClient({
      baseUrl: base,
      ...(directory ? { directory } : {}),
      fetch: authedFetch(base, () => this.#authPassword(), this.#fetch) as typeof fetch,
    });
    this.#clientKey = clientKey;
    return this.#client;
  }

  /** v2 promise client for a base URL (rebuilt when the URL changes). */
  async #clientForV2(base: string): Promise<OpenCodeV2Client> {
    if (this.#clientV2 && this.#clientKeyV2 === base) return this.#clientV2;
    const make = await v2MakeFactory();
    this.#clientV2 = make({
      baseUrl: base,
      fetch: authedFetch(base, () => this.#authPassword(), this.#fetch) as typeof fetch,
    });
    this.#clientKeyV2 = base;
    return this.#clientV2;
  }

  /**
   * Reachability probe: strict server identification + status mapping
   * (supervisor). `unauthenticated` means an opencode server answered but
   * rejected the request (basic auth).
   */
  async check(options?: { passive?: boolean }): Promise<AiProbeResult> {
    const mode = this.#options.resolve?.() ?? "attach";
    if (options?.passive && mode === "managed") {
      const managed = this.#managed();
      if (!managed) return { status: "unknown" };
      const live = await managed.status().catch(() => null);
      if (!live?.running || !live.url) {
        this.#managedPassword = null;
        return { status: "unknown" };
      }
    }
    try {
      await this.#resolveServer(!options?.passive);
      return { status: "ok" };
    } catch (err) {
      if (err instanceof AiError && err.kind === "unauthenticated") {
        return { status: "unauthenticated", error: err.message };
      }
      return {
        status: "down",
        error: describeError(err),
      };
    }
  }

  /**
   * Resolves the whole server connection — base URL, built auth header
   * (password included), API generation — in one call. Rejects with the
   * actionable `AiError` on any failure. Callers (the SSE liveness
   * subscription) invoke it FRESH per (re)connection attempt: managed
   * servers rotate their generated password on restart, so the header is
   * re-derived from the current serve-registry/keyring state, never cached
   * across a restart.
   */
  async connection(startIfStopped = true): Promise<ResolvedConnection> {
    const resolved = await this.#resolveServer(startIfStopped);
    return {
      baseUrl: resolved.server.base,
      authHeader: resolved.password ? basicAuthHeader(resolved.password) : null,
      serverKind: resolved.server.kind,
    };
  }

  /**
   * Provider-owned SSE liveness ({@link AiProvider.subscribeLiveness}):
   * resolves the connection fresh per subscription attempt (so a restart's
   * rotated password is picked up), picks the stream path by server
   * generation (1.x `/event`, 2.x `/api/event`), and maps transport
   * signals onto `handler` — `false` per decoded event, `true` when the
   * stream ends or the connection fails. Never reconnects itself and never
   * spawns a stopped managed server: the store drops the subscription and
   * re-subscribes on the supervisor's next ok transition.
   */
  subscribeLiveness(handler: (down: boolean) => void): Unsubscribe {
    let session: OpencodeEventSession | null = null;
    let stopped = false;
    void (async () => {
      let conn: ResolvedConnection;
      try {
        conn = await this.connection(false);
      } catch {
        // Nothing to subscribe to (down/unauthenticated): report down; the
        // store resubscribes after the next successful probe.
        handler(true);
        return;
      }
      if (stopped) return;
      // 1.x servers stream at /event; 2.x moved the stream to /api/event.
      const eventPath = conn.serverKind === "v2" ? "/api/event" : "/event";
      session = subscribeOpencodeEvents({
        url: new URL(eventPath, conn.baseUrl).toString(),
        ...(conn.authHeader ? { authHeader: conn.authHeader } : {}),
        onEvent: () => handler(false),
        onEnded: () => handler(true),
        fetchImpl: this.#fetch,
      });
      if (stopped) session.stop();
    })();
    return () => {
      stopped = true;
      session?.stop();
    };
  }

  async available(): Promise<boolean> {
    try {
      await this.#resolveServer();
      return true;
    } catch {
      return false;
    }
  }

  async listModels(): Promise<ModelInfo[]> {
    try {
      const resolved = await this.#resolveServer();
      if (resolved.server.kind === "v2") {
        return await this.#listModelsV2(resolved.server.base, this.#options.directory?.());
      }
      const client = await this.#clientFor(resolved.server.base, this.#options.directory?.());
      const response = await client.config.providers();
      if (response.error) {
        throw new AiError(
          "bad-response",
          `opencode rejected the provider list request: ${summarizeError(response.error)}`,
          { backend: "opencode" },
        );
      }
      return providersToModels(response.data);
    } catch (err) {
      if (err instanceof AiError) throw err;
      throw toAiError(err);
    }
  }

  /**
   * v2 model catalog (t3's `loadOpenCode2Catalog` + `makeOpenCode2ModelLoader`):
   * `model.list` plus the optional `provider.list` read for display names.
   * A provider read that never answers must not hold the models back, so it
   * is bounded and its failure only drops the name decoration. An empty
   * model list is re-read for {@link V2_MODEL_LIST_TIMEOUT_MS} (the server
   * loads its catalog lazily — a freshly spawned managed server always
   * lists nothing at first); when the budget expires the last non-empty
   * list stands in, if any.
   */
  async #listModelsV2(base: string, rawDirectory?: string): Promise<ModelInfo[]> {
    const client = await this.#clientForV2(base);
    const directory = normalizeDirectory(rawDirectory);
    const location = directory ? { location: { directory } } : undefined;
    let models: Array<{ providerID: string; id: string; name: string }> = [];
    const deadline = Date.now() + V2_MODEL_LIST_TIMEOUT_MS;
    for (;;) {
      try {
        const out = await client.model.list(location);
        models = (out.data ?? []) as typeof models;
      } catch (err) {
        throw v2ErrorToAiError(err, "model.list");
      }
      if (models.length > 0 || Date.now() >= deadline) break;
      await delay(V2_MODEL_LIST_RETRY_MS);
    }
    let providerNames: Map<string, string> | undefined;
    try {
      const providers = await withTimeout(
        client.provider.list(location),
        3_000,
        () => undefined,
      );
      if (providers) {
        providerNames = new Map(
          (providers.data as Array<{ id: string; name: string }>).map((p) => [p.id, p.name]),
        );
      }
    } catch {
      providerNames = undefined;
    }
    const infos = v2ModelsToInfos(models, providerNames);
    if (infos.length > 0) {
      this.#lastV2Models = infos;
      return infos;
    }
    return this.#lastV2Models;
  }

  /**
   * Returns (creating if needed) the v1 session id for `key`. Sessions are
   * titled "mygitui"; a session that vanished server-side (404 on prompt)
   * is recreated once by the caller path.
   */
  async #sessionId(client: OpencodeClient, key: string): Promise<string> {
    const known = this.#sessions.get(key);
    if (known) return known;
    const response = await client.session.create({ body: { title: SESSION_TITLE } });
    if (response.error || !response.data?.id) {
      throw new AiError(
        "bad-response",
        `opencode refused to create a session${response.error ? `: ${summarizeError(response.error)}` : ""}`,
        { backend: "opencode" },
      );
    }
    this.#sessions.set(key, response.data.id);
    return response.data.id;
  }

  async generate(req: AiGenerateRequest): Promise<AiResult> {
    return this.#run(req);
  }

  async generateStream(
    req: AiGenerateRequest,
    onDelta: (delta: string) => void,
  ): Promise<AiResult> {
    return this.#run(req, onDelta);
  }

  /**
   * Agentic run (M13, ADR 0001 as amended): prompts on a v2 session
   * that names an opencode agent ("build"/"plan") and carries
   * T3-style {@link sessionRules} — runtime-mode base asks, then the
   * server's saved grants, then the agent's preserved path rules.
   * `permission.asked` events forward into a per-run
   * {@link AgenticRunController} as pending approvals (120 s
   * auto-reject each); the finer progress events (deltas, reasoning,
   * tool input/progress, steps, usage, retry, compaction, shell,
   * skills, child sessions) feed its live transcript state. Budget
   * caps (wall-clock, tool calls) are enforced by the controller; a
   * breach interrupts the session and the run settles with the
   * partial text kept. Single-shot generation is UNCHANGED: same
   * neutered permissions, asks rejected inline.
   *
   * The session is still removed at the end for now (persistent chat
   * sessions come later — see {@link #teardownV2Session}). UI wiring and
   * the approval cards are chunk 2; `onController` hands the caller the
   * reactive state while the run is in flight.
   */
  async runAgentic(req: AgenticRunOptions): Promise<AgenticRunResult> {
    const started = Date.now();
    const directory = this.#options.directory?.(req.sessionKey);
    let resolved: ResolvedOpencodeServer;
    try {
      resolved = await this.#resolveServer();
    } catch (err) {
      if (err instanceof AiError) throw err;
      throw toAiError(err);
    }
    if (resolved.server.kind !== "v2") {
      throw new AiError(
        "unavailable",
        "agentic runs need a 2.x opencode server — this one is 1.x",
        { backend: "opencode" },
      );
    }

    const configuredModel = this.#options.defaultModel;
    const defaultModel =
      (typeof configuredModel === "function" ? configuredModel() : configuredModel)?.trim() ||
      undefined;
    const model = req.model ?? defaultModel ?? "opencode/default";
    req.onServing?.("opencode", model === "opencode/default" ? null : model);

    const client = await this.#clientForV2(resolved.server.base);
    const normDirectory = normalizeDirectory(directory);
    const parsed = model === "opencode/default" ? null : parseModelSlug(model);
    if (model !== "opencode/default" && !parsed) {
      throw new AiError(
        "bad-response",
        `OpenCode model '${model}' must use provider/model format`,
        { backend: "opencode" },
      );
    }
    // Session persistence is EXPLICIT at the seam: `sessionID` present =
    // REUSE (prompt into the bound session, leave it alive); `keepSession`
    // without an id = CREATE-and-keep (a persistent thread's FIRST message
    // binds the returned id); neither = throwaway (create + remove). A
    // reused session's model was fixed at its create, so an explicit
    // per-run model switches first (switch-then-prompt).
    const persistent = req.sessionID !== undefined || req.keepSession === true;
    let sessionID: string | undefined = req.sessionID;
    // `created` marks sessions THIS run made — the v2 prompt carries no
    // system field, so the system folds into the text only for a session
    // with no prior memory (fresh create, incl. every re-create below).
    let created = !persistent;
    // Sessions a persistent run created itself stay alive only when the
    // run succeeds (the caller binds them); a failure would leak them.
    let createdDuringRun = false;
    let succeeded = false;
    // Named agent + T3-style session rules (ADR 0001 amendment): the
    // agent is named at create (and switched on reuse), saved "always"
    // grants and the agent's own path rules ride along best-effort —
    // a failed gather degrades to the base asks, never blocks the run.
    const agentName = agentFor(req.plan);
    const rules = sessionRules({
      runtimeMode: req.runtimeMode,
      plan: req.plan,
      grants: await this.#savedGrants(client),
      agentPaths: await this.#agentPaths(client, normDirectory),
      extraRoots: req.extraRoots,
    });
    try {
      if (sessionID === undefined) {
        sessionID = await this.#createV2Session(client, normDirectory, parsed, rules, agentName);
        created = true;
        createdDuringRun = persistent;
        this.#appliedRules.set(sessionID, rules);
      } else if (persistent) {
        try {
          await client.session
            .switchAgent({ sessionID, agent: agentName })
            .catch((err: unknown) => {
              throw v2ErrorToAiError(err, "session.switchAgent");
            });
          if (parsed !== null) {
            await client.session
              .switchModel({
                sessionID,
                model: { providerID: parsed.providerID, id: parsed.modelID },
              })
              .catch((err: unknown) => {
                throw v2ErrorToAiError(err, "session.switchModel");
              });
          }
          // Reused sessions keep the rules they were created with; push
          // the current ones only when they actually changed (runtime
          // mode flip, new saved grant, agent config drift).
          const applied = this.#appliedRules.get(sessionID);
          if (applied === undefined || !sameRules(applied, rules)) {
            await client.session
              .update({ sessionID, permissions: rules })
              .catch((err: unknown) => {
                throw v2ErrorToAiError(err, "session.update");
              });
            this.#appliedRules.set(sessionID, rules);
          }
        } catch (err) {
          // A stale binding fails the switch the same way the prompt
          // would: recreate-with-model-at-create instead of surfacing it
          // (outside the retry boundary this would wedge every turn).
          if (!isSessionLost(err, sessionID)) throw err;
          sessionID = await this.#createV2Session(client, normDirectory, parsed, rules, agentName);
          created = true;
          createdDuringRun = true;
          this.#appliedRules.set(sessionID, rules);
        }
      }
    } catch (err) {
      if (err instanceof AiError) throw err;
      throw v2ErrorToAiError(err, "session.create");
    }
    const textFor = (): string =>
      created && req.system ? `${req.system}\n\n${req.prompt}` : req.prompt;

    // Budget: per-run override > configured caps > types.ts constants
    // (the controller fills per-field defaults for anything left unset).
    const budget: Partial<AgenticBudget> = {
      ...this.#options.agenticBudget?.(),
      ...req.budget,
    };
    // Child-session ask routing: a subagent's permission ask must be
    // replied to on the CHILD session, not the run's root session.
    const askSessions = new Map<string, string>();
    const controller = new AgenticRunController({
      // Guaranteed assigned by the resolution block above; a session-lost
      // re-create mutates it (and this field) before any reply can flow.
      sessionID: sessionID as string,
      budget,
      // Approval deadline (M6): configured seconds win; else remote
      // 300 s / desktop 120 s. Read live per ask via the resolver.
      askTimeoutMs: () =>
        resolveAskTimeoutMs({
          configuredSeconds: this.#options.approvalTimeoutSeconds?.(),
        }),
      // The closures read the MUTABLE id: a session-lost re-create late-
      // binds replies/interrupts to the replacement session.
      reply: (requestID, decision, message) =>
        client.permission
          .reply({
            sessionID: askSessions.get(requestID) ?? (sessionID as string),
            requestID,
            decision,
            message: message ?? undefined,
          })
          .then(() => undefined),
      interrupt: () =>
        client.session.interrupt({ sessionID: sessionID as string }).then(() => undefined),
    });
    req.onController?.(controller);
    controller.start();

    try {
      let text = textFor();
      let run: {
        text: string;
        usage: AiUsage | undefined;
        budgetStopped: boolean;
        budgetReason: AgenticBudgetReason | null;
      };
      try {
        run = await this.#awaitV2Execution(
          client,
          sessionID as string,
          text,
          req.signal,
          req.onDelta,
          { controller, askSessions },
        );
      } catch (err) {
        // A persisted session can vanish server-side (user deleted it in
        // opencode, server reinstall): degrade gracefully — create a fresh
        // policy-injected session and retry ONCE. The retry's session is
        // persistent too (the caller binds the new id from the result).
        if (!persistent || !isSessionLost(err, sessionID as string)) throw err;
        sessionID = await this.#createV2Session(client, normDirectory, parsed, rules, agentName);
        this.#appliedRules.set(sessionID, rules);
        created = true;
        createdDuringRun = true;
        controller.sessionID = sessionID;
        text = textFor();
        run = await this.#awaitV2Execution(
          client,
          sessionID,
          text,
          req.signal,
          req.onDelta,
          { controller, askSessions },
        );
      }
      succeeded = true;
      return {
        text: run.text,
        model,
        usage: run.usage,
        steps: [...controller.steps],
        budgetStopped: run.budgetStopped,
        budgetReason: run.budgetReason,
        approvals: { ...controller.summary },
        controller,
        sessionID,
        elapsedMs: Date.now() - started,
        progress: controller.progressSnapshot(),
      };
    } catch (err) {
      if (req.signal?.aborted) {
        throw new AiError("cancelled", "AI request cancelled", { backend: "opencode" });
      }
      if (err instanceof AiError) throw err;
      throw toAiError(err);
    } finally {
      controller.dispose();
      // Throwaway runs always remove their session; persistent runs keep
      // it for the thread's next message — EXCEPT sessions the run
      // created itself when the run failed (nothing will ever bind them).
      if (!persistent || (createdDuringRun && !succeeded)) {
        await this.#teardownV2Session(client, sessionID);
      }
    }
  }

  /**
   * Creates one agent-named, session-rule-injected session with the
   * run's workspace directory and model — shared by the throwaway and
   * session-lost-retry paths.
   */
  async #createV2Session(
    client: OpenCodeV2Client,
    normDirectory: string | undefined,
    parsed: { providerID: string; modelID: string } | null,
    rules: readonly SessionPermissionRule[],
    agentName: string,
  ): Promise<string> {
    const session = await client.session.create({
      title: SESSION_TITLE,
      agent: agentName,
      ...(normDirectory ? { location: { directory: normDirectory } } : {}),
      ...(parsed ? { model: { providerID: parsed.providerID, id: parsed.modelID } } : {}),
      permissions: [...rules],
    });
    return session.id;
  }

  /**
   * The server's saved "always" allow rules as session-rule grants
   * (best-effort: any failure reads as no grants — the asks still
   * surface as approvals, they just don't pre-allow).
   */
  async #savedGrants(client: OpenCodeV2Client): Promise<SessionPermissionRule[]> {
    try {
      const saved = await client.permission.saved.list({});
      return (saved ?? []).map((rule) => ({
        action: rule.action,
        resource: rule.resource,
        effect: "allow" as const,
      }));
    } catch {
      return [];
    }
  }

  /**
   * The named agent's preserved path rules for one directory
   * (`agent.list`, t3's empty-list retry, cached per directory).
   * Best-effort: a failed list skips path rules (logged) rather than
   * blocking the run — the base session asks still apply.
   */
  async #agentPaths(
    client: OpenCodeV2Client,
    normDirectory: string | undefined,
  ): Promise<SessionPermissionRule[]> {
    const cacheKey = normDirectory ?? "";
    const cached = this.#agentPathsCache.get(cacheKey);
    if (cached !== undefined) return cached;
    const location = normDirectory ? { location: { directory: normDirectory } } : undefined;
    const deadline = Date.now() + V2_AGENT_LIST_TIMEOUT_MS;
    let agents: Array<{ permissions?: unknown }> = [];
    try {
      for (;;) {
        const out = await client.agent.list(location);
        agents = (out?.data ?? []) as typeof agents;
        if (agents.length > 0 || Date.now() >= deadline) break;
        await delay(V2_MODEL_LIST_RETRY_MS);
      }
    } catch (err) {
      console.warn(
        `[ai] agent.list failed; session rules skip agent path preservation (${describeError(err)})`,
      );
      return [];
    }
    const paths: SessionPermissionRule[] = [];
    for (const agent of agents) {
      const permissions = Array.isArray(agent.permissions)
        ? (agent.permissions as SessionPermissionRule[])
        : [];
      paths.push(...agentPathRules(permissions));
    }
    if (agents.length > 0) this.#agentPathsCache.set(cacheKey, paths);
    return paths;
  }

  /**
   * Best-effort removal of one persistent agentic session (a chat thread
   * was deleted). Callers fire-and-forget with a swallow-all catch — a
   * dead server must never make thread deletion fail.
   */
  async deleteAgenticSession(sessionID: string): Promise<void> {
    const resolved = await this.#resolveServer();
    if (resolved.server.kind !== "v2") return;
    const client = await this.#clientForV2(resolved.server.base);
    await client.session.remove({ sessionID });
  }

  /**
   * Lists the server's saved "always" allow rules (opencode v2,
   * project-scoped — persisted by "Always in this repo" replies). Uses the
   * pinned client's typed `permission.saved.list` (PermissionSavedInfo:
   * id/action/resource/time; auth headers flow through the same
   * authedFetch wrapper every client call uses). Non-v2 servers list
   * nothing.
   */
  async listSavedPermissions(): Promise<SavedPermission[]> {
    const resolved = await this.#resolveServer();
    if (resolved.server.kind !== "v2") return [];
    const client = await this.#clientForV2(resolved.server.base);
    // No project filter: the client never mints project ids (the server
    // resolves them from the session directory), and PermissionSavedInfo
    // carries projectID so foreign rules stay visible in the settings
    // surface rather than being silently mixed in.
    const saved = await client.permission.saved.list({});
    return (saved ?? []).map((rule) => ({
      id: rule.id,
      projectID: rule.projectID,
      action: rule.action,
      resource: rule.resource,
    }));
  }

  /** Removes one saved allow rule (v2; see {@link listSavedPermissions}). */
  async deleteSavedPermission(id: string): Promise<void> {
    const resolved = await this.#resolveServer();
    if (resolved.server.kind !== "v2") return;
    const client = await this.#clientForV2(resolved.server.base);
    await client.permission.saved.remove({ id });
  }

  /**
   * Shared generation path. `onDelta` (M13) streams on v2 servers: each
   * `session.text.ended` part is appended as it completes (parts arrive
   * one by one as the model writes). Unrecognized cumulative-update
   * events are deliberately ignored — appending their full-part text
   * would duplicate what the part-completion deltas already delivered.
   * v1 servers have no incremental path — the one-shot answer is
   * delivered as a single delta so stream UIs still render.
   */
  async #run(req: AiGenerateRequest, onDelta?: (delta: string) => void): Promise<AiResult> {
    const started = Date.now();
    const directory = this.#options.directory?.(req.sessionKey);
    let resolved: ResolvedOpencodeServer;
    try {
      resolved = await this.#resolveServer();
    } catch (err) {
      if (err instanceof AiError) throw err;
      throw toAiError(err);
    }

    const configuredModel = this.#options.defaultModel;
    const defaultModel =
      (typeof configuredModel === "function" ? configuredModel() : configuredModel)?.trim() ||
      undefined;
    const model = req.model ?? defaultModel ?? "opencode/default";
    req.onServing?.("opencode", model === "opencode/default" ? null : model);

    try {
      if (resolved.server.kind === "v2") {
        const { text, usage } = await this.#generateV2(
          resolved.server.base,
          directory,
          model,
          req,
          onDelta,
        );
        return {
          text,
          model,
          backend: "opencode",
          elapsedMs: Date.now() - started,
          ...(usage !== undefined ? { usage } : {}),
        };
      }
      const text = await this.#generateV1(resolved.server.base, directory, model, req);
      if (onDelta !== undefined && text.length > 0) onDelta(text);
      return { text, model, backend: "opencode", elapsedMs: Date.now() - started };
    } catch (err) {
      if (req.signal?.aborted) {
        throw new AiError("cancelled", "AI request cancelled", { backend: "opencode" });
      }
      if (err instanceof AiError) throw err;
      throw toAiError(err);
    }
  }

  /** v1 one-shot generation: shared titled session + sync prompt round trip. */
  async #generateV1(
    base: string,
    directory: string | undefined,
    model: string,
    req: AiGenerateRequest,
  ): Promise<string> {
    const client = await this.#clientFor(base, directory);
    const key = `${normalizeDirectory(directory) ?? ""}\0${req.sessionKey ?? "default"}`;
    const body: {
      parts: Array<{ type: "text"; text: string }>;
      system?: string;
      model?: { providerID: string; modelID: string };
    } = { parts: [{ type: "text", text: req.prompt }] };
    if (req.system) body.system = req.system;
    if (model && model !== "opencode/default") {
      const [providerID, ...rest] = model.split("/");
      const modelID = rest.join("/");
      body.model =
        providerID && modelID
          ? { providerID, modelID }
          : { providerID: model, modelID: model };
    }

    let sessionId = await this.#sessionId(client, key);
    let response = await client.session.prompt({
      path: { id: sessionId },
      body,
    });
    // Session known to us but gone server-side (restart): recreate once.
    if (response.error && this.#sessions.has(key)) {
      this.#sessions.delete(key);
      sessionId = await this.#sessionId(client, key);
      response = await client.session.prompt({
        path: { id: sessionId },
        body,
      });
    }
    if (response.error) {
      throw new AiError(
        "bad-response",
        `opencode prompt failed: ${summarizeError(response.error)}`,
        { backend: "opencode" },
      );
    }
    const text = partsToText(response.data?.parts);
    if (text === null) {
      // 200 with no text usually carries the failure on info.error (e.g.
      // the model's provider has no API key on the server) — surface it
      // instead of a generic "no text" that hides the actual cause.
      const info = describeInfoError(response.data?.info);
      if (info) {
        throw new AiError(
          info.kind === "unauthenticated" ? "unauthenticated" : "bad-response",
          `opencode model failed: ${info.message} — check the model/API key in AI settings or opencode`,
          { backend: "opencode" },
        );
      }
      throw new AiError(
        "bad-response",
        "opencode returned no text output for the prompt",
        { backend: "opencode" },
      );
    }
    return text;
  }

  /**
   * v2 one-shot generation (t3's `textGeneration`): the `generate`
   * endpoints 403 on the free tier, so each request prompts in a temporary
   * session and waits on `/api/event` for its execution end, then removes
   * the session. Permission asks are rejected (nothing in a generation
   * needs a tool).
   */
  async #generateV2(
    base: string,
    rawDirectory: string | undefined,
    model: string,
    req: AiGenerateRequest,
    onDelta?: (delta: string) => void,
  ): Promise<{ text: string; usage: AiUsage | undefined }> {
    const client = await this.#clientForV2(base);
    const directory = normalizeDirectory(rawDirectory);
    const parsed =
      model === "opencode/default" ? null : parseModelSlug(model);
    if (model !== "opencode/default" && !parsed) {
      throw new AiError(
        "bad-response",
        `OpenCode model '${model}' must use provider/model format`,
        { backend: "opencode" },
      );
    }
    // v2 prompts carry no `system` field — fold it into the text.
    const text = req.system ? `${req.system}\n\n${req.prompt}` : req.prompt;

    let sessionID: string;
    try {
      const session = await client.session.create({
        title: SESSION_TITLE,
        ...(directory ? { location: { directory } } : {}),
        ...(parsed ? { model: { providerID: parsed.providerID, id: parsed.modelID } } : {}),
        permissions: [...V2_GENERATION_PERMISSIONS],
      });
      sessionID = session.id;
    } catch (err) {
      throw v2ErrorToAiError(err, "session.create");
    }

    try {
      return await this.#awaitV2Execution(client, sessionID, text, req.signal, onDelta);
    } finally {
      await this.#teardownV2Session(client, sessionID);
    }
  }

  /**
   * Ends a v2 run's session. Both single-shot and agentic runs use
   * temporary sessions for now (free-tier-safe); chunk 3's persistent
   * chat sessions will keep the session alive here instead of removing
   * it — this is the one seam to change.
   */
  async #teardownV2Session(client: OpenCodeV2Client, sessionID: string): Promise<void> {
    this.#appliedRules.delete(sessionID);
    await client.session.remove({ sessionID }).catch(() => {});
  }

  /**
   * Subscribes to the v2 `/api/event` stream before prompting (the stream
   * is volatile — the reply only arrives on it), prompts, then waits for
   * this session's execution end while collecting its `session.text.ended`
   * parts. Shared machinery for BOTH modes: single-shot passes no
   * `agentic` hooks (permission asks auto-rejected, 3-minute one-shot
   * timeout — unchanged behavior); agentic runs pass the run's
   * {@link AgenticRunController}, which receives permission asks and tool
   * events, and whose budget caps shorten the backstop timeout.
   */
  async #awaitV2Execution(
    client: OpenCodeV2Client,
    sessionID: string,
    text: string,
    signal?: AbortSignal,
    onDelta?: (delta: string) => void,
    agentic?: { controller: AgenticRunController; askSessions?: Map<string, string> },
  ): Promise<{
    text: string;
    usage: AiUsage | undefined;
    budgetStopped: boolean;
    budgetReason: AgenticBudgetReason | null;
  }> {
    if (signal?.aborted) {
      throw new AiError("cancelled", "AI request cancelled", { backend: "opencode" });
    }
    const controller = new AbortController();
    const onAbort = (): void => {
      controller.abort();
      // A user cancel must also stop the SERVER-side execution, not just
      // the local wait — fire the session interrupt best-effort; the
      // client-side abort settles the run regardless of whether the
      // confirmation event arrives.
      void client.session.interrupt({ sessionID }).catch(() => {});
    };
    signal?.addEventListener("abort", onAbort, { once: true });
    let settled = false;
    const finish = (): void => {
      if (settled) return;
      settled = true;
      controller.abort();
      signal?.removeEventListener("abort", onAbort);
    };

    const outcome = new Promise<{
      text: string;
      usage: AiUsage | undefined;
      budgetStopped: boolean;
      budgetReason: AgenticBudgetReason | null;
    }>((resolve, reject) => {
      void (async () => {
        const texts = new Map<string, string>();
        // Child (subagent) session ids rooted in this run, learned from
        // session.created/forked parent chains — their progress events
        // feed the transcript (prefixed), never the settled answer.
        const childSessions = new Set<string>();
        let v2Usage: AiUsage | undefined;
        try {
          // Subscribed first: the reply arrives only on this stream.
          const events = client.event.subscribe({ signal: controller.signal });
          client.session
            .prompt({ sessionID, text }, { signal: controller.signal })
            .catch((err: unknown) => {
              // A budget-stopped run's prompt promise rejects as part of
              // the controller's interrupt; the `execution.interrupted`
              // event settles the run (partial text kept) — don't
              // pre-empt that settlement with a prompt error.
              if (agentic?.controller.budgetStopped) return;
              finish();
              reject(v2ErrorToAiError(err, "session.prompt"));
            });
          for await (const event of events) {
            if (settled) return;
            const data = (event as { data?: { sessionID?: string } }).data;
            if (!data) continue;
            // Learn child sessions before the root filter: a created/
            // forked child whose parent chain roots in this run joins
            // the family; every other session's events stay dropped
            // (the SSE stream is server-global).
            if (event.type === "session.created" || event.type === "session.forked") {
              const parentID = (data as { parentID?: string }).parentID;
              if (
                typeof data.sessionID === "string" &&
                (parentID === sessionID || childSessions.has(parentID ?? ""))
              ) {
                childSessions.add(data.sessionID);
              }
              continue;
            }
            const isChild = childSessions.has(data.sessionID ?? "");
            if (data.sessionID !== sessionID && !isChild) continue;
            // Origin passed to the controller: undefined = root session.
            const origin = isChild ? data.sessionID : undefined;
            const runController = agentic?.controller;
            switch (event.type) {
              case "session.text.started": {
                if (runController) {
                  const d = data as { assistantMessageID: string; ordinal: number };
                  runController.handleTextStarted({ ...d, sessionID: origin });
                }
                break;
              }
              case "session.text.delta": {
                if (runController) {
                  const d = data as { assistantMessageID: string; ordinal: number; delta: string };
                  runController.handleTextDelta({ ...d, sessionID: origin });
                }
                break;
              }
              case "session.text.ended": {
                const d = data as { assistantMessageID: string; ordinal: number; text: string };
                if (runController) runController.handleTextEnded({ ...d, sessionID: origin });
                // Child-session text is subagent-internal: it feeds the
                // transcript but never the settled answer or its stream.
                if (isChild) break;
                texts.set(`${d.assistantMessageID}:${d.ordinal}`, d.text);
                // Each part completing is a real incremental chunk — parts
                // arrive one by one as the model writes them.
                if (d.text.length > 0) onDelta?.(d.text);
                break;
              }
              case "session.reasoning.started": {
                if (runController) {
                  const d = data as { assistantMessageID: string; ordinal: number };
                  runController.handleReasoningStarted({ ...d, sessionID: origin });
                }
                break;
              }
              case "session.reasoning.delta": {
                if (runController) {
                  const d = data as { assistantMessageID: string; ordinal: number; delta: string };
                  runController.handleReasoningDelta({ ...d, sessionID: origin });
                }
                break;
              }
              case "session.reasoning.ended": {
                if (runController) {
                  const d = data as { assistantMessageID: string; ordinal: number; text: string };
                  runController.handleReasoningEnded({ ...d, sessionID: origin });
                }
                break;
              }
              case "session.tool.input.started": {
                if (runController) {
                  const d = data as { id: string; name: string };
                  runController.handleToolInputStarted({ ...d, sessionID: origin });
                }
                break;
              }
              case "session.tool.input.delta": {
                if (runController) {
                  const d = data as { id: string; delta: string };
                  runController.handleToolInputDelta({ ...d, sessionID: origin });
                }
                break;
              }
              case "session.tool.input.ended": {
                if (runController) {
                  const d = data as { id: string; text: string };
                  runController.handleToolInputEnded({ ...d, sessionID: origin });
                }
                break;
              }
              case "session.tool.progress": {
                if (runController) {
                  const d = data as { id: string; metadata: Record<string, unknown> };
                  runController.handleToolProgress({ ...d, sessionID: origin });
                }
                break;
              }
              case "session.step.started": {
                if (runController) {
                  const d = data as { assistantMessageID: string; agent: string };
                  runController.handleStepStarted({ ...d, sessionID: origin });
                }
                break;
              }
              case "session.step.streamed": {
                if (runController) runController.handleStatus("busy");
                break;
              }
              case "session.step.ended": {
                const d = data as {
                  assistantMessageID: string;
                  finish?: string;
                  cost?: unknown;
                  tokens?: unknown;
                };
                if (d.finish) runController?.handleStepEnded({ assistantMessageID: d.assistantMessageID, finish: d.finish });
                const stepUsage = usageFromV2Tokens(d.cost, d.tokens);
                if (stepUsage) {
                  v2Usage = stepUsage;
                  runController?.handleUsage(stepUsage);
                }
                break;
              }
              case "session.step.failed": {
                const d = data as { assistantMessageID: string };
                runController?.handleStepEnded({ assistantMessageID: d.assistantMessageID, finish: "failed" });
                break;
              }
              case "session.usage.updated": {
                const d = data as { cost?: unknown; tokens?: unknown };
                const usage = usageFromV2Tokens(d.cost, d.tokens);
                if (usage) {
                  v2Usage = usage;
                  runController?.handleUsage(usage);
                }
                break;
              }
              case "session.retry.scheduled": {
                const d = data as { attempt: number; at: number; error?: unknown };
                runController?.handleRetry({
                  attempt: d.attempt,
                  at: d.at,
                  message: summarizeError(d.error ?? "retry scheduled"),
                });
                break;
              }
              case "session.compaction.started": {
                runController?.handleCompactionStarted();
                break;
              }
              case "session.compaction.delta": {
                const d = data as { text?: string };
                if (d.text) runController?.handleCompactionDelta(d.text);
                break;
              }
              case "session.compaction.ended": {
                runController?.handleCompactionEnded();
                break;
              }
              case "session.compaction.failed": {
                const d = data as { error?: unknown };
                runController?.handleCompactionFailed(summarizeError(d.error ?? "compaction failed"));
                break;
              }
              case "session.shell.started": {
                const d = data as { shell?: { id: string; command: string; status: string } };
                if (d.shell) {
                  runController?.handleShellStarted({
                    id: d.shell.id,
                    command: d.shell.command,
                    status: d.shell.status,
                  });
                }
                break;
              }
              case "session.shell.ended": {
                const d = data as {
                  shell?: { id: string; status: string; exit?: number | null };
                  output?: { output?: string };
                };
                if (d.shell) {
                  runController?.handleShellEnded({
                    id: d.shell.id,
                    status: d.shell.status,
                    exit: typeof d.shell.exit === "number" ? d.shell.exit : null,
                    output: d.output?.output ?? "",
                  });
                }
                break;
              }
              case "session.skill.activated": {
                const d = data as { name?: string };
                if (d.name) runController?.handleSkillActivated(d.name);
                break;
              }
              case "session.status": {
                const d = data as {
                  status?: { type?: string; attempt?: number; next?: number; message?: string };
                };
                const statusType = d.status?.type;
                // The scheduled-retry event carries the countdown; the
                // status event only flips the label (both firing for one
                // retry must not double-count).
                if (runController && statusType) {
                  runController.handleStatus(statusType);
                }
                break;
              }
              case "session.idle": {
                runController?.handleStatus("idle");
                break;
              }
              case "permission.asked": {
                if (agentic) {
                  // Agentic: asks queue as pending approvals for the
                  // user. A child session's ask is remembered so the
                  // reply lands on the child, not the root session.
                  const d = data as { id: string; action: string; resources: string[] };
                  if (isChild && typeof data.sessionID === "string") {
                    agentic.askSessions?.set(d.id, data.sessionID);
                  }
                  agentic.controller.handlePermissionAsk(d);
                  break;
                }
                const d = data as { id: string; sessionID: string };
                await client.permission
                  .reply({
                    sessionID: d.sessionID,
                    requestID: d.id,
                    decision: "reject",
                    message: "Tools are not available while generating text.",
                  })
                  .catch(() => {});
                break;
              }
              case "session.tool.called": {
                if (agentic) {
                  const d = data as { id: string; input: Record<string, unknown>; executed: boolean };
                  agentic.controller.handleToolCalled({ ...d, sessionID: origin });
                }
                break;
              }
              case "session.tool.success": {
                if (agentic) {
                  const d = data as { id: string };
                  agentic.controller.handleToolFinished(d.id, true, toolOutputText(data));
                }
                break;
              }
              case "session.tool.failed": {
                if (agentic) {
                  const d = data as { id: string; error?: unknown };
                  agentic.controller.handleToolFinished(
                    d.id,
                    false,
                    toolOutputText(data) ?? summarizeError(d.error ?? "tool failed"),
                  );
                }
                break;
              }
              case "session.execution.succeeded": {
                // Only the ROOT session settles the run — a child
                // subagent finishing must not end the parent's wait.
                if (isChild) break;
                const d = data as { usage?: unknown; tokens?: unknown };
                v2Usage = usageFromSdk(d.usage) ?? usageFromSdk(d.tokens) ?? v2Usage;
                const joined = [...texts.values()].join("\n").trim();
                if (joined.length === 0) {
                  reject(
                    new AiError("bad-response", "opencode returned no text output for the prompt", {
                      backend: "opencode",
                    }),
                  );
                } else {
                  resolve({ text: joined, usage: v2Usage, budgetStopped: false, budgetReason: null });
                }
                return;
              }
              case "session.execution.failed": {
                if (isChild) break;
                const d = data as { error?: unknown };
                reject(
                  new AiError(
                    "bad-response",
                    `opencode prompt failed: ${summarizeError(d.error ?? "execution failed")} — check the model/API key in AI settings or opencode`,
                    { backend: "opencode" },
                  ),
                );
                return;
              }
              case "session.execution.interrupted": {
                if (isChild) break;
                // Agentic: an interrupt fired by the budget controller
                // settles the run as budget-stopped — partial text is
                // kept for the caller. Any other interrupt (user abort)
                // stays a cancellation, as in single-shot.
                if (agentic?.controller.budgetStopped) {
                  resolve({
                    text: [...texts.values()].join("\n").trim(),
                    usage: v2Usage,
                    budgetStopped: true,
                    budgetReason: agentic.controller.budgetReason,
                  });
                  return;
                }
                reject(new AiError("cancelled", "AI request cancelled", { backend: "opencode" }));
                return;
              }
              default:
                break;
            }
          }
          reject(
            new AiError("bad-response", "The OpenCode event stream ended before the reply arrived.", {
              backend: "opencode",
            }),
          );
        } catch (err) {
          if (controller.signal.aborted || signal?.aborted) {
            reject(new AiError("cancelled", "AI request cancelled", { backend: "opencode" }));
          } else {
            reject(err instanceof AiError ? err : v2ErrorToAiError(err, "event.subscribe"));
          }
        }
      })();
    });

    try {
      // Agentic: the controller's wall-clock cap fires the interrupt at
      // the cap itself, so the backstop only guards a dead confirmation —
      // give it the cap plus grace. Single-shot keeps t3's fixed timeout.
      const timeoutMs = agentic
        ? agentic.controller.budget.maxWallClockMs + V2_AGENTIC_BACKSTOP_GRACE_MS
        : V2_GENERATION_TIMEOUT_MS;
      return await withTimeout(outcome, timeoutMs, () =>
        client.session.interrupt({ sessionID }).catch(() => {}),
      );
    } finally {
      finish();
    }
  }

  /** Test/teardown helper: forgets cached sessions and both SDK clients. */
  reset(): void {
    this.#sessions.clear();
    this.#client = null;
    this.#clientKey = null;
    this.#clientV2 = null;
    this.#clientKeyV2 = null;
    this.#managedPassword = null;
    this.#lastV2Models = [];
    this.#agentPathsCache.clear();
    this.#appliedRules.clear();
  }
}

/**
 * Converts a v2 `{cost, tokens}` pair (`session.usage.updated`,
 * `session.step.ended`) to {@link AiUsage} via the shared SDK mapper
 * (tokens carry `input`/`output`; cost is a USD number).
 */
function usageFromV2Tokens(cost: unknown, tokens: unknown): AiUsage | undefined {
  const t = (tokens ?? {}) as { input?: unknown; output?: unknown };
  return usageFromSdk({
    inputTokens: t.input,
    outputTokens: t.output,
    costUsd: typeof cost === "number" ? cost : undefined,
  });
}

/**
 * Joined text content of a `session.tool.success|failed` payload
 * (`content: [{type:"text", text}, …]`), when present.
 */
function toolOutputText(data: unknown): string | undefined {
  const content = (data as { content?: unknown } | null)?.content;
  if (!Array.isArray(content)) return undefined;
  const texts = content
    .filter(
      (part): part is { type: "text"; text: string } =>
        typeof part === "object" &&
        part !== null &&
        (part as { type?: unknown }).type === "text" &&
        typeof (part as { text?: unknown }).text === "string",
    )
    .map((part) => part.text);
  return texts.length > 0 ? texts.join("\n") : undefined;
}

/** Resolves after `ms` (spacing for the v2 model-list empty retry). */
function delay(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/** Last-error text from an SDK error object (safe, no request dump). */
function summarizeError(err: unknown): string {
  if (typeof err === "string") return err.slice(0, 300);
  // Non-2xx bodies decode to NamedError POJOs (`{name, data: {message, ref}}`)
  // — there is no top-level `.message`, so read both shapes.
  const shape = err as
    | { name?: unknown; message?: unknown; data?: { message?: unknown; ref?: unknown } }
    | null;
  const message =
    typeof shape?.message === "string" && shape.message.length > 0
      ? shape.message
      : typeof shape?.data?.message === "string" && shape.data.message.length > 0
        ? shape.data.message
        : null;
  const name = typeof shape?.name === "string" && shape.name.length > 0 ? shape.name : null;
  const ref = typeof shape?.data?.ref === "string" && shape.data.ref.length > 0 ? shape.data.ref : null;
  let out = message ?? name ?? "unknown server error";
  if (name && message) out = `${name}: ${message}`;
  if (ref) out = `${out} (ref ${ref})`;
  return out.slice(0, 300);
}

/**
 * Renders the `info.error` field of a successful prompt reply (200 with a
 * failed model call). `null` when the reply carries no error info.
 */
function describeInfoError(
  info: unknown,
): { kind: "unauthenticated" | "bad-response"; message: string } | null {
  const error = (info as { error?: unknown } | null)?.error;
  if (typeof error !== "object" || error === null) return null;
  const shape = error as { name?: unknown; data?: { message?: unknown } };
  const message =
    typeof shape.data?.message === "string" && shape.data.message.length > 0
      ? shape.data.message
      : typeof shape.name === "string"
        ? shape.name
        : null;
  if (message === null) return null;
  return {
    kind: shape.name === "ProviderAuthError" ? "unauthenticated" : "bad-response",
    message,
  };
}

/**
 * True when a v2 failure means the session id no longer exists
 * server-side (user deleted it in opencode, server reinstall) — the
 * signal for runAgentic's graceful fresh-session retry.
 */
function isSessionLost(err: unknown, sessionID: string): boolean {
  const shape = err as
    | { name?: unknown; message?: unknown; data?: { message?: unknown } }
    | null;
  const name = typeof shape?.name === "string" ? shape.name : "";
  const text = [name, shape?.message, shape?.data?.message]
    .filter((value): value is string => typeof value === "string")
    .join(" ");
  // Match the DECLARED tag — bare (declared-status errors carry the
  // body's `_tag` as name, verified for 2.0.26) or inside the wrapped
  // summary ("opencode session.prompt failed: SessionNotFoundError").
  // Never a bare "not found": that also matches ModelNotFoundError
  // ("model X not found"), API-key errors, … and would wrongly re-run
  // the task into a fresh session. The tag-less fallback must ALSO name
  // the prompted session id.
  if (text.includes("SessionNotFoundError")) return true;
  return text.includes(sessionID) && /not\s*found/i.test(text);
}

/** Maps an arbitrary thrown value to an {@link AiError} for this backend. */
function toAiError(err: unknown): AiError {
  if (err instanceof AiError) return err;
  const message = describeError(err);
  return new AiError("unavailable", `opencode request failed: ${message}`, {
    backend: "opencode",
    cause: err,
  });
}

/**
 * Maps a v2 promise-client failure to an {@link AiError}. Auth-shaped
 * failures (401/`UnauthorizedError`) become `unauthenticated` so the
 * supervisor shows the password state; transport failures stay
 * `unavailable`; everything else is `bad-response` with the operation
 * named but no secret material.
 */
export function v2ErrorToAiError(err: unknown, operation: string): AiError {
  if (err instanceof AiError) return err;
  const shape = err as {
    name?: unknown;
    message?: unknown;
    status?: unknown;
    cause?: { status?: unknown };
  } | null;
  const name = typeof shape?.name === "string" ? shape.name : null;
  const status =
    typeof shape?.status === "number"
      ? shape.status
      : typeof shape?.cause?.status === "number"
        ? shape.cause.status
        : null;
  const message = typeof shape?.message === "string" ? shape.message : String(err);
  if (status === 401 || name === "UnauthorizedError" || /unauthorized|401/i.test(message)) {
    return new AiError("unauthenticated", "the opencode server rejected the password", {
      backend: "opencode",
      cause: err,
    });
  }
  if (/transport|fetch failed|load failed|network|ECONNREFUSED|not reachable/i.test(message)) {
    return new AiError("unavailable", `opencode request failed: ${message.slice(0, 200)}`, {
      backend: "opencode",
      cause: err,
    });
  }
  return new AiError(
    "bad-response",
    `opencode ${operation} failed: ${summarizeError(err)}`,
    { backend: "opencode", cause: err },
  );
}

/**
 * Awaits `promise`, running `onTimeout` (e.g. session interrupt) and
 * rejecting when `ms` elapses first. Resolves with `undefined` when
 * `onTimeout` handles the wait (interrupt path resolves via the outcome).
 */
export function withTimeout<T>(
  promise: Promise<T>,
  ms: number,
  onTimeout?: () => unknown,
): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | null = null;
  const timeout = new Promise<never>((_, reject) => {
    timer = setTimeout(() => {
      try {
        void onTimeout?.();
      } catch {
        // Interrupt is best-effort; the timeout error below carries the failure.
      }
      reject(
        new AiError("unavailable", "OpenCode did not finish generating in time.", {
          backend: "opencode",
        }),
      );
    }, ms);
  });
  return Promise.race([promise, timeout]).finally(() => {
    if (timer !== null) clearTimeout(timer);
  }) as Promise<T>;
}
