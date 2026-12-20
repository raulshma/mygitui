/**
 * Assistant chat store (M13) — the repo-aware Q&A conversation.
 *
 * Conversations are keyed by repo ROOT (not repoId): ids are per-launch,
 * while the root path identifies the repository across restarts — the same
 * insight the actions store reached. Threads persist under the enveloped
 * `mygitui.ai.chat` key, capped at {@link CHAT_MESSAGE_CAP} messages
 * (newest kept), {@link CHAT_MESSAGE_TEXT_CAP} characters per message and
 * {@link CHAT_THREAD_CAP} roots, so a runaway model cannot wedge storage;
 * messages are plain git data + model output, never secrets.
 *
 * A chat turn is its own engine run with its OWN busy slot per root — it
 * does not take the one-feature-at-a-time `AiStore.run` gate — but it
 * respects the same gates: master switch (`enabled`) and per-repo opt-in
 * (`isOptedIn`), both injected by `AiStore` so tests stay hermetic. Every
 * turn also mints an `AiJobTicket` (`feature: "chat"`), so turns are as
 * visible as feature runs: a status-bar row with phase + elapsed + cancel,
 * and an activity-history record afterwards.
 *
 * The contract lives in {@link CHAT_SYSTEM} plus a per-mode line
 * ({@link chatSystemFor}): single-shot turns only explain and suggest
 * from gathered context; agentic turns may use repo tools under the
 * user's runtime-mode permissions and approvals. Gathers are
 * best-effort — a chip whose data cannot be read degrades to a note
 * in the prompt instead of failing the turn.
 *
 * Agentic mode (M13 chunk 3): a thread binds ONE opencode session 1:1
 * PER MACHINE (`ChatThread.opencodeSessionId` for this device,
 * {@link ChatHostSessions} for paired Hosts — AI-machine routing), created
 * lazily on the thread's first agentic message there, persisted on the
 * record, restored across restarts, deleted with the thread. A session
 * is only ever reused on the machine whose server created it: switching
 * a repository's AI machine starts a fresh session there while the
 * earlier one stays bound for switching back. Agentic turns skip the
 * client-side context gather and transcript window — the server session
 * owns history and the agent reads the repo itself; pasted notes are
 * part of the message and always flow. The per-turn assistant bubble
 * records the mode that actually ran (`mode`), the frozen progress
 * timeline (`progress`), and — when Tools was requested but no agentic
 * path can serve (OpenRouter-only backend, 1.x server) — a visible
 * degrade note (`degradedNote`) instead of silently answering
 * single-shot.
 *
 * Lives in a `.svelte.ts` module because `$state` only compiles there.
 */

import { loadVersioned, writeEnvelope } from "$lib/state/persist";
import type { StorageLike } from "$lib/state/persist";
import { parseAiMachineKey, type AiMachineKey } from "./aiTargets.svelte";
import type { DiffSide, FileDiff, LogFilter, LogPage, RepoStatus } from "$lib/ipc/types";
import { AiError } from "./types";
import type { AiBackend, AiResult, AiUsage } from "./types";
import type { FeatureRouter } from "./features";
import { budgetedDiffText } from "./diffBudget";
import { formatFileDiff, gatherCommits } from "./features";
import { aiFeatureLabel } from "./registry";
import { isRetryableWithoutTools } from "./types";
import { describeError } from "$lib/errors";
import { AiJobStore } from "./jobs.svelte";
import type { AiJobTicket } from "./jobs.svelte";
import { AGENTIC_STEP_WINDOW } from "./agenticRun.svelte";
import type {
  AgenticProgressSnapshot,
  AgenticRunController,
  AgenticShellActivity,
  AgenticStepView,
} from "./agenticRun.svelte";

/** localStorage key for the enveloped chat threads. */
export const CHAT_STORAGE_KEY = "mygitui.ai.chat";
/**
 * Sibling envelope for the threads' persistent opencode session bindings
 * (chunk 3 review): kept OUT of the messages payload so old builds'
 * read-modify-write of `mygitui.ai.chat` cannot erase bindings — an old
 * build re-persists the messages array it read, and had the binding lived
 * inside that payload, its next persist would overwrite the whole
 * envelope. Old builds lose only bindings (they re-create sessions),
 * never messages.
 */
export const CHAT_SESSIONS_KEY = "mygitui.ai.chat.sessions";
/**
 * Sibling envelope for the threads' session bindings on PAIRED HOSTS
 * (AI-machine routing): `machine key → repo root → session id`. Kept
 * apart from {@link CHAT_SESSIONS_KEY} so that envelope stays what it
 * always was — this device's bindings.
 */
export const CHAT_HOST_SESSIONS_KEY = "mygitui.ai.chat.sessions.hosts";
/** Stored messages per thread, newest kept (user + assistant together). */
export const CHAT_MESSAGE_CAP = 60;
/** Threads (repo roots) kept, oldest-inserted dropped — storage stays bounded. */
export const CHAT_THREAD_CAP = 20;
/** Character cap per stored message (either role) — mirrors `JOB_TEXT_CAP`
 * so a runaway model cannot wedge the storage envelope. */
export const CHAT_MESSAGE_TEXT_CAP = 20_000;
/** How many trailing messages ride along as the conversation transcript. */
export const CHAT_WINDOW = 12;
/** Character budget for the staged-diff context block. */
export const CHAT_STAGED_CHARS = 24_000;
/** Character budget for a single file's working-copy diff block. */
export const CHAT_FILE_CHARS = 16_000;
/** Recent commits listed by the history context block. */
export const CHAT_COMMIT_COUNT = 10;
/** Deadline for one chat turn (mirrors `runFeature`). */
const CHAT_TIMEOUT_MS = 120_000;

/** The assistant's shared contract + answer style (mode line added per turn). */
export const CHAT_SYSTEM = [
  "You are the assistant inside mygitui, a desktop Git client.",
  "You help the developer understand and work with the currently open repository.",
  "Answer in concise GitHub-flavored markdown; cite file paths and commit shas from the context when they matter.",
  "If the provided context does not contain the answer, say so instead of guessing.",
  "Never include secrets, API keys, tokens, passwords or credentials in your output, even if they appear in the provided data.",
].join(" ");

/**
 * Per-mode system prompt: honest about what this turn can actually do.
 * Agentic turns may use repo tools under the user's runtime-mode
 * permissions and approvals; single-shot turns have no tools at all
 * and must never claim otherwise.
 */
export function chatSystemFor(mode: "agentic" | "single-shot"): string {
  return mode === "agentic"
    ? `${CHAT_SYSTEM} In this conversation you have repository tools (read, search, shell, edit). Tool use is gated by the user's runtime permissions and approvals — anything that needs approval waits for the user to decide. Prefer reading and explaining; edit files or run commands only when the request calls for it, and say plainly what you did.`
    : `${CHAT_SYSTEM} In this conversation you have NO tools and cannot see the repository beyond the provided context: never claim you ran, checked, edited, staged or committed anything. When action is needed, describe exactly what the user could run or click themselves.`;
}

/**
 * Honest-degrade banner text (ADR 0001 amendment): an agentic ("Tools")
 * request that no agentic path can serve answers single-shot — visibly,
 * never silently. Stored on the turn's bubble as `degradedNote`.
 */
export const TOOLS_UNAVAILABLE_NOTE = "Tools unavailable — answered from selected context only";

/** One chat bubble. `role: "assistant"` carries serving metadata. */
export interface ChatMessage {
  id: string;
  role: "user" | "assistant";
  text: string;
  /** Epoch ms when the message was created. */
  at: number;
  // -- assistant only -------------------------------------------------------
  backend?: AiBackend | null;
  model?: string | null;
  /**
   * Name of the machine whose opencode served the turn (AI-machine
   * routing; meaningful with `backend === "opencode"`).
   */
  machine?: string | null;
  /** Round-trip duration of the turn. */
  elapsedMs?: number;
  usage?: AiUsage | null;
  /** Safe failure text; `text` may still hold partial streamed output. */
  error?: string | null;
  /** Turn was cancelled by the user (text = what arrived before cancel). */
  cancelled?: boolean;
  /**
   * Which mode actually served the turn (chunk 3): `"agentic"` (opencode
   * session with repo tools) or `"single-shot"` (context-gathered prompt,
   * including agentic requests that degraded per ADR 0001). Legacy turns
   * carry no marker.
   */
  mode?: "agentic" | "single-shot";
  /**
   * The agentic run hit its budget cap (chunk 6): `text` holds the partial
   * output and the turn is NOT an error — the bubble renders the budget
   * banner. Absent otherwise.
   */
  budgetStopped?: boolean;
  /** Tool calls observed before the budget stop (with `budgetStopped`). */
  budgetToolCalls?: number;
  /**
   * The failed turn is retryable WITHOUT tools (chunk 6): an agentic run
   * failed post-start with an unavailable-class error (connection lost,
   * dead-stream backstop) — the panel offers "Retry without tools".
   * Budget stops (partial output kept) and other failures are not
   * retryable.
   */
  retryable?: boolean;
  /**
   * Tools were requested but unavailable: the turn was answered
   * single-shot from gathered context instead (see
   * {@link TOOLS_UNAVAILABLE_NOTE}). The panel renders it as a notice
   * on the bubble — the degrade is never silent.
   */
  degradedNote?: string;
  /**
   * Frozen live-progress timeline of an agentic turn (tool rows,
   * reasoning tail, shell/skill rows, tallies), capped for storage.
   */
  progress?: AgenticProgressSnapshot;
}

/** Which context chips the user enabled for one turn. */
export interface ChatContextSelection {
  /** Staged diff (budgeted per file). */
  staged: boolean;
  /** Recent commit history (first log page, capped). */
  commits: boolean;
  /** Working-copy diff for this specific path (the center pane's file). */
  path?: string | null;
  /** Free-text paste box content. */
  pasted?: string | null;
}

/** One send request. */
export interface ChatSendOptions {
  repoId: string;
  /** Repo root — the thread key (stable across launches). */
  root: string;
  repoName?: string | null;
  question: string;
  context: ChatContextSelection;
  /**
   * Composer's agentic chip (per-run override; default derived from the
   * per-feature enabled state). When the agentic path cannot serve the
   * turn, it degrades to single-shot with a visible note on the bubble
   * (ADR 0001 as amended).
   */
  agentic?: boolean;
}

/**
 * One conversation thread (per repo root): the persisted messages plus the
 * thread's persistent opencode session binding (agentic chat). A null
 * binding means the thread's next agentic message creates a fresh session.
 */
export interface ChatThread {
  messages: ChatMessage[];
  /** Non-empty opencode session id, or `null` when none is bound yet. */
  opencodeSessionId: string | null;
}

/**
 * Agentic runner seam (chunk 3): wired by `AiStore` to its
 * {@link AiStore.runAgentic} path with the turn's ticket adopted (the
 * caller owns begin + settle). Resolves with the run summary — the
 * `sessionID` is the session that served the turn (possibly re-created
 * after a session-lost retry; the caller persists it).
 */
export interface ChatAgenticInput {
  repoId: string;
  prompt: string;
  /** Advisory contract — folded into the text for sessions the runner creates. */
  system?: string;
  /** Per-run model override (picker choice; reused sessions switch first). */
  model?: string;
  /** The thread's current session binding (`undefined` = create fresh). */
  sessionID?: string;
  /** The turn's already-begun ticket (signal, serving, deltas, agentic runtime). */
  ticket: AiJobTicket;
  /** Feeds the turn's partial-text tracking. NOT a ticket feeder: AiStore
   *  already forwards every delta to the adopted ticket (QA2-#19). */
  onDelta?: (delta: string) => void;
  /**
   * Fires synchronously at dispatch (once the run's session exists and the
   * controller is live) — the caller distinguishes pre-start refusals
   * (degradable per ADR 0001) from mid-run failures (surface honestly).
   */
  onController?: (controller: AgenticRunController) => void;
}

export type ChatAgenticRunner = (
  input: ChatAgenticInput,
) => Promise<AiResult & { sessionID: string }>;

/** Git data providers chat needs (subset of `$lib/ipc/client`). */
export interface ChatGitClient {
  repoDiff(
    repoId: string,
    oldSide: DiffSide,
    newSide: DiffSide,
    paths?: string[],
  ): Promise<FileDiff[]>;
  streamLog(
    repoId: string,
    filter: LogFilter,
    onPage: (page: LogPage) => void,
  ): Promise<void>;
  /** Branch + working-tree status (incl. untracked) for the state block. */
  repoStatus(repoId: string): Promise<RepoStatus>;
}

/** Injectable dependencies (tests). */
export interface ChatStoreDeps {
  /** Storage for the thread envelope; `null` disables persistence. */
  storage?: StorageLike | null;
  /** Job store the turns report into (defaults to an isolated store). */
  jobs?: AiJobStore;
  /** Request routing (defaults to an unroutable stub; tests inject). */
  router?: FeatureRouter;
  /** Git data provider (defaults to the real IPC client, lazily). */
  git?: ChatGitClient;
  /** Master-switch gate; `false` refuses sends (default: on). */
  enabled?: () => boolean;
  /**
   * Per-feature gate (chunk 5): `false` for "chat" refuses sends — the
   * store-level guard so no surface can bypass a disabled feature.
   * Absent = no per-feature gate (tests).
   */
  isFeatureEnabled?: (kind: "chat") => boolean;
  /** Per-repo opt-in gate (default: opted in — tests wire the real one). */
  isOptedIn?: (repoId: string) => boolean;
  /** Epoch-ms clock (tests). */
  now?: () => number;
  /** Message id minting (tests). */
  id?: () => string;
  /**
   * Agentic runner (wired by `AiStore` to its runAgentic path); absent =
   * agentic requests degrade to single-shot (the chip has no effect).
   */
  agentic?: ChatAgenticRunner;
  /**
   * Best-effort persistent-session removal for a deleted thread (wired by
   * `AiStore`; the store swallows every failure). `machine` names the
   * machine whose server owns the session.
   */
  deleteSession?: (sessionID: string, machine: AiMachineKey) => Promise<void>;
  /** Per-repo model override reader (the picker's choice; `null` = default). */
  model?: (repoId: string) => string | null;
  /**
   * Which machine's opencode serves `repoId` (AI-machine routing). Absent
   * = this device. Agentic sessions are bound per machine, so a thread
   * followed onto another machine starts a fresh session there.
   */
  machine?: (repoId: string) => { key: AiMachineKey; label: string } | null;
}

/**
 * Parse-and-drop validation for the persisted MESSAGES payload — the SAME
 * old-format shape as before the agentic work (bare `root → messages`
 * arrays), so old builds' read-modify-write round-trips unaffected; the
 * session bindings live in the sibling {@link CHAT_SESSIONS_KEY} envelope.
 */
export function parseChatThreads(data: unknown): Record<string, ChatMessage[]> | null {
  if (typeof data !== "object" || data === null) return null;
  const out: Record<string, ChatMessage[]> = {};
  for (const [root, raw] of Object.entries(data as Record<string, unknown>)) {
    if (typeof root !== "string" || root === "" || !Array.isArray(raw)) continue;
    const messages: ChatMessage[] = [];
    for (const item of raw) {
      if (typeof item !== "object" || item === null) continue;
      const m = item as Record<string, unknown>;
      if (
        typeof m.id !== "string" ||
        (m.role !== "user" && m.role !== "assistant") ||
        typeof m.text !== "string" ||
        typeof m.at !== "number"
      ) {
        continue;
      }
      messages.push({
        id: m.id,
        role: m.role,
        // Capped at parse too: a payload written before the write-side cap
        // must not wedge the envelope on load.
        text: capSafe(m.text, CHAT_MESSAGE_TEXT_CAP),
        at: m.at,
        backend: m.backend === "opencode" || m.backend === "openrouter" ? m.backend : null,
        model: typeof m.model === "string" ? m.model : null,
        machine: typeof m.machine === "string" && m.machine.length > 0 ? capSafe(m.machine, 120) : undefined,
        elapsedMs: typeof m.elapsedMs === "number" ? m.elapsedMs : undefined,
        usage: typeof m.usage === "object" && m.usage !== null ? (m.usage as AiUsage) : undefined,
        error: typeof m.error === "string" ? m.error : undefined,
        cancelled: m.cancelled === true ? true : undefined,
        mode: m.mode === "agentic" || m.mode === "single-shot" ? m.mode : undefined,
        budgetStopped: m.budgetStopped === true ? true : undefined,
        budgetToolCalls:
          typeof m.budgetToolCalls === "number" && Number.isFinite(m.budgetToolCalls)
            ? Math.max(0, Math.round(m.budgetToolCalls))
            : undefined,
        retryable: m.retryable === true ? true : undefined,
        degradedNote:
          typeof m.degradedNote === "string" && m.degradedNote.length > 0
            ? capSafe(m.degradedNote, 300)
            : undefined,
        progress: parseProgressSnapshot(m.progress),
      });
    }
    if (messages.length > 0) out[root] = messages.slice(-CHAT_MESSAGE_CAP);
  }
  const roots = Object.keys(out);
  for (const stale of roots.slice(0, Math.max(0, roots.length - CHAT_THREAD_CAP))) {
    delete out[stale];
  }
  return Object.keys(out).length > 0 ? out : null;
}

/**
 * Parse-and-drop validation for one persisted progress snapshot:
 * capped step views (extras kept when string-shaped), reasoning tail,
 * shell rows, skill names and numeric tallies. Anything malformed
 * drops to `undefined` (the bubble just renders no timeline).
 */
function parseProgressSnapshot(raw: unknown): AgenticProgressSnapshot | undefined {
  if (typeof raw !== "object" || raw === null) return undefined;
  const r = raw as Record<string, unknown>;
  if (!Array.isArray(r.steps)) return undefined;
  const STATUSES: readonly string[] = ["called", "ok", "failed"];
  const str = (v: unknown, max: number): string =>
    typeof v === "string" ? capSafe(v, max) : "";
  const optStr = (v: unknown, max: number): string | undefined =>
    typeof v === "string" && v.length > 0 ? capSafe(v, max) : undefined;
  const steps: AgenticStepView[] = r.steps
    .filter(
      (s): s is Record<string, unknown> & { id: string } =>
        typeof s === "object" &&
        s !== null &&
        typeof (s as { id?: unknown }).id === "string" &&
        (s as { id: string }).id.length > 0,
    )
    .map((s) => ({
      id: s.id,
      tool: str(s.tool, 80) || "tool",
      args: str(s.args, 500),
      status: STATUSES.includes(s.status as string)
        ? (s.status as AgenticStepView["status"])
        : "called",
      at: typeof s.at === "number" && Number.isFinite(s.at) ? s.at : 0,
      name: optStr(s.name, 80),
      inputText: optStr(s.inputText, 2_000),
      outputTail: optStr(s.outputTail, 2_000),
      sessionID: optStr(s.sessionID, 200),
    }))
    .slice(0, AGENTIC_STEP_WINDOW);
  const shells: AgenticShellActivity[] = Array.isArray(r.shells)
    ? r.shells
        .filter(
          (s): s is Record<string, unknown> & { id: string } =>
            typeof s === "object" &&
            s !== null &&
            typeof (s as { id?: unknown }).id === "string" &&
            (s as { id: string }).id.length > 0,
        )
        .map((s) => ({
          id: s.id,
          command: str(s.command, 500),
          status: str(s.status, 40) || "running",
          exit: typeof s.exit === "number" && Number.isFinite(s.exit) ? s.exit : null,
          outputTail: str(s.outputTail, 2_000),
        }))
        .slice(0, 20)
    : [];
  const skills: string[] = Array.isArray(r.skills)
    ? r.skills.filter((s): s is string => typeof s === "string").slice(0, 20)
    : [];
  const tally = (v: unknown): number =>
    typeof v === "number" && Number.isFinite(v) && v >= 0 ? Math.round(v) : 0;
  return {
    steps,
    reasoning:
      typeof r.reasoning === "string" && r.reasoning.length > 0
        ? capSafe(r.reasoning, 4_000)
        : null,
    shells,
    skills,
    stepCount: tally(r.stepCount),
    retries: tally(r.retries),
    compactions: tally(r.compactions),
  };
}

/**
 * Parse-and-drop validation for the sibling session-bindings envelope:
 * `root → non-empty session id`, everything else dropped.
 */
export function parseChatSessions(data: unknown): Record<string, string> | null {
  if (typeof data !== "object" || data === null) return null;
  const out: Record<string, string> = {};
  for (const [root, raw] of Object.entries(data as Record<string, unknown>)) {
    if (typeof root === "string" && root !== "" && typeof raw === "string" && raw.length > 0) {
      out[root] = raw;
    }
  }
  return Object.keys(out).length > 0 ? out : null;
}

/** Session bindings on paired Hosts: machine key → repo root → session id. */
export type ChatHostSessions = Record<string, Record<string, string>>;

/**
 * Parse-and-drop validation for the Host session-bindings envelope:
 * `machine key → root → non-empty session id`; bindings of unknown
 * machine kinds and everything else are dropped.
 */
export function parseChatHostSessions(data: unknown): ChatHostSessions | null {
  if (typeof data !== "object" || data === null) return null;
  const out: ChatHostSessions = {};
  for (const [machine, raw] of Object.entries(data as Record<string, unknown>)) {
    const parsed = parseAiMachineKey(machine);
    if (parsed === null || parsed === "local") {
      continue;
    }
    if (typeof raw !== "object" || raw === null) continue;
    const sessions: Record<string, string> = {};
    for (const [root, id] of Object.entries(raw as Record<string, unknown>)) {
      if (root !== "" && typeof id === "string" && id.length > 0) sessions[root] = id;
    }
    if (Object.keys(sessions).length > 0) out[machine] = sessions;
  }
  return Object.keys(out).length > 0 ? out : null;
}

function emptyThreads(): Record<string, ChatThread> {
  return {};
}

/** The assistant chat store — owned by `AiStore`; construct for tests. */
export class ChatStore {
  /** Threads by repo root (deep-reactive; persisted on every change). */
  readonly threads = $state<Record<string, ChatThread>>({});
  /** One in-flight turn per root (own slot, separate from feature runs). */
  readonly busy = $state<Record<string, boolean>>({});

  readonly #storage: StorageLike | null;
  readonly #jobs: AiJobStore;
  readonly #router: FeatureRouter;
  readonly #git: ChatGitClient | null;
  readonly #enabled: () => boolean;
  readonly #isFeatureEnabled: ((kind: "chat") => boolean) | null;
  readonly #isOptedIn: (repoId: string) => boolean;
  readonly #now: () => number;
  readonly #mintId: () => string;
  readonly #agentic: ChatAgenticRunner | null;
  readonly #deleteSession: ((sessionID: string, machine: AiMachineKey) => Promise<void>) | null;
  readonly #model: ((repoId: string) => string | null) | null;
  readonly #machine: ((repoId: string) => { key: AiMachineKey; label: string } | null) | null;
  /**
   * Session bindings on paired Hosts (machine key → root → session id);
   * this device's bindings live on the threads themselves.
   */
  #hostSessions: ChatHostSessions = {};
  /** root → in-flight job id (cancel + streaming lookup). */
  readonly #active = new Map<string, string>();

  constructor(deps: ChatStoreDeps = {}) {
    this.#storage = deps.storage === undefined ? defaultStorage() : deps.storage;
    this.#jobs = deps.jobs ?? defaultJobs();
    this.#router = deps.router ?? unroutableRouter();
    this.#git = deps.git ?? null;
    this.#enabled = deps.enabled ?? (() => true);
    this.#isOptedIn = deps.isOptedIn ?? (() => true);
    this.#now = deps.now ?? Date.now;
    this.#mintId =
      deps.id ??
      (() => `chat-${Math.random().toString(36).slice(2, 10)}-${this.#now().toString(36)}`);
    this.#isFeatureEnabled = deps.isFeatureEnabled ?? null;
    this.#agentic = deps.agentic ?? null;
    this.#deleteSession = deps.deleteSession ?? null;
    this.#model = deps.model ?? null;
    this.#machine = deps.machine ?? null;
    this.#hostSessions =
      loadVersioned<ChatHostSessions>({
        storage: this.#storage,
        key: CHAT_HOST_SESSIONS_KEY,
        parse: parseChatHostSessions,
      }) ?? {};
    const loadedThreads =
      loadVersioned<Record<string, ChatMessage[]>>({
        storage: this.#storage,
        key: CHAT_STORAGE_KEY,
        parse: parseChatThreads,
      }) ?? emptyThreads();
    const loadedSessions =
      loadVersioned<Record<string, string>>({
        storage: this.#storage,
        key: CHAT_SESSIONS_KEY,
        parse: parseChatSessions,
      }) ?? {};
    const threads: Record<string, ChatThread> = {};
    for (const [root, messages] of Object.entries(loadedThreads)) {
      threads[root] = { messages, opencodeSessionId: loadedSessions[root] ?? null };
    }
    this.threads = threads;
  }

  /** The thread's messages for `root` (`[]` when none yet — safe for templates). */
  conversationFor(root: string): ChatMessage[] {
    return this.threads[root]?.messages ?? [];
  }

  /**
   * The thread's persistent opencode session binding on `machine`
   * (`null` when unbound there).
   */
  sessionFor(root: string, machine: AiMachineKey = "local"): string | null {
    return machine === "local"
      ? (this.threads[root]?.opencodeSessionId ?? null)
      : (this.#hostSessions[machine]?.[root] ?? null);
  }

  /** The in-flight job id for `root` (status-bar/panel cancel lookup). */
  activeJobId(root: string): string | null {
    return this.#active.get(root) ?? null;
  }

  /**
   * Sends one user turn: appends the bubble, gathers enabled context
   * (best-effort), builds the transcript prompt, and streams the reply
   * through the router. Resolves with the assistant message. Throws
   * `AiError` on gate refusal or request failure — the user bubble stays
   * so the question is never lost, and a failed turn appends an error
   * assistant bubble the panel can offer a retry on.
   */
  async send(opts: ChatSendOptions): Promise<ChatMessage> {
    if (!this.#enabled()) {
      throw new AiError("opt-in", "AI features are turned off in AI settings", {});
    }
    // Per-feature mode gate (chunk 5): "off" refuses at the STORE level —
    // no surface (panel, agent view) can dispatch a run for a feature the
    // user switched off, agentic or single-shot.
    if (this.#isFeatureEnabled !== null && !this.#isFeatureEnabled("chat")) {
      throw new AiError("opt-in", `${aiFeatureLabel("chat")} is turned off in AI settings`, {});
    }
    if (!this.#isOptedIn(opts.repoId)) {
      throw new AiError(
        "opt-in",
        "AI features are not enabled for this repository — allow them when prompted or in AI settings",
        {},
      );
    }
    const question = opts.question.trim();
    if (question.length === 0) {
      throw new AiError("unknown", "the question is empty", {});
    }
    if (this.busy[opts.root]) {
      throw new AiError("unknown", "an assistant request is already running", {});
    }

    // The user bubble lands before anything can fail, so the question
    // survives a gate/gather/generate error for a one-click retry.
    this.#append(opts.root, {
      id: this.#mintId(),
      role: "user",
      text: question,
      at: this.#now(),
    });
    this.busy[opts.root] = true;

    /** The machine this turn's AI runs on (sessions are bound per machine). */
    const machine = this.#machine?.(opts.repoId) ?? { key: "local" as const, label: null };

    const ticket = this.#jobs.begin({
      repoId: opts.repoId,
      root: opts.root,
      repoName: opts.repoName ?? null,
      feature: "chat",
      machine: machine.label,
    });
    this.#active.set(opts.root, ticket.id);
    const startedAt = this.#now();

    // Deadline + external cancel share one controller (runFeature's
    // pattern): whichever fires first aborts, and the catch tells a user
    // cancel apart from the timeout. Declared before the try so EVERY
    // failure below — context gather included — reaches the same terminal
    // transition; a ticket left in `active` would pin its status-bar row
    // forever.
    const controller = new AbortController();
    let timer: ReturnType<typeof setTimeout> | undefined;
    let streamed = "";
    /** Which mode actually produced this turn's output (bubble meta). */
    let mode: ChatMessage["mode"];
    /** The agentic run dispatched (onController fired) — post-start
     * failures surface honestly instead of degrading to single-shot, and
     * are retryable without tools (chunk 6). */
    let runStarted = false;
    /** Honest-degrade note when Tools was requested but unavailable. */
    let degradedNote: string | undefined;
    try {
      if (opts.agentic === true && this.#agentic === null) {
        // No agentic runner wired at all (e.g. a bare store): the chip
        // asked for tools — say so on the bubble instead of silently
        // answering single-shot.
        degradedNote = TOOLS_UNAVAILABLE_NOTE;
      }
      if (opts.agentic === true && this.#agentic !== null) {
        try {
          mode = "agentic";
          ticket.phase("generating");
          // Agentic turns SKIP the client-side gather and transcript
          // window — the server session owns history and the agent reads
          // the repo itself (that is the point of the mode). Pasted notes
          // are part of the message and always flow through.
          const prompt = agenticPrompt(question, opts.context.pasted ?? null);
          ticket.promptPreview(prompt);
          // No chat deadline: the agentic budget (wall clock) bounds the
          // run and the provider's own backstop rejects a dead stream.
          const result = await this.#agentic({
            repoId: opts.repoId,
            prompt,
            system: chatSystemFor("agentic"),
            model: this.#model?.(opts.repoId) ?? undefined,
            sessionID: this.sessionFor(opts.root, machine.key) ?? undefined,
            ticket,
            onDelta: (delta) => {
              // Partial-text tracking only: the AiStore wrapper is the
              // sole feeder of the adopted ticket (feeding it here too
              // doubled every streamed chunk in the live bubble, QA2-#19).
              streamed += delta;
            },
            onController: () => {
              runStarted = true;
            },
          });
          // A budget stop's banner reads the run's own elapsed (the budget
          // window), not the turn clock that also covers store/capability
          // overhead.
          const elapsedMs =
            result.budgetStopped === true ? result.elapsedMs : this.#now() - startedAt;
          const reply: ChatMessage = {
            id: this.#mintId(),
            role: "assistant",
            text: result.text || streamed,
            at: this.#now(),
            backend: result.backend,
            model: result.model,
            machine: machine.label,
            elapsedMs,
            usage: result.usage ?? null,
            mode,
            // A budget stop is NOT an error: the partial text renders as
            // the reply with its own banner (chunk 6) — distinct from
            // cancelled/error turns.
            budgetStopped: result.budgetStopped === true ? true : undefined,
            budgetToolCalls:
              result.budgetStopped === true ? (result.budgetToolCalls ?? 0) : undefined,
            // The frozen progress timeline rides the bubble so a
            // finished turn keeps its tool/reasoning rows visible.
            progress: result.progress,
          };
          ticket.done({
            backend: result.backend,
            model: result.model,
            elapsedMs,
            usage: result.usage ?? null,
            text: reply.text,
          });
          // The append first (it may recreate a thread the user cleared
          // mid-run), THEN the binding — the reverse order would have the
          // recreated null binding overwrite the fresh session id.
          this.#append(opts.root, reply);
          this.#setSession(opts.root, machine.key, result.sessionID);
          return reply;
        } catch (agenticErr) {
          // Pre-run refusal (OpenRouter-only backend, 1.x server):
          // degrade to single-shot per ADR 0001 — but VISIBLY (the
          // bubble carries the note). NEVER after the run dispatched
          // (onController fired) or produced output — a mid-run server
          // failure is not a capability gap, and re-executing the whole
          // request would hide the agentic work and duplicate it.
          if (
            !(agenticErr instanceof AiError && agenticErr.kind === "unavailable") ||
            runStarted ||
            streamed.length > 0
          ) {
            throw agenticErr;
          }
          degradedNote = `${TOOLS_UNAVAILABLE_NOTE} (${describeError(agenticErr)})`;
        }
      }

      mode = "single-shot";
      ticket.phase("gathering", "collecting context");
      const context = await this.#gatherContext(opts.repoId, opts.context);

      ticket.phase("prompting", "building prompt");
      const history = this.conversationFor(opts.root).slice(-CHAT_WINDOW - 1, -1);
      const prompt = chatPrompt(opts.root, history, context, question);
      const singleShotSystem = chatSystemFor("single-shot");
      ticket.promptPreview(`${singleShotSystem}\n\n${prompt}`);

      timer = setTimeout(() => controller.abort(), CHAT_TIMEOUT_MS);
      const onExternalAbort = () => controller.abort();
      if (ticket.signal.aborted) controller.abort();
      else ticket.signal.addEventListener("abort", onExternalAbort, { once: true });

      ticket.phase("generating");
      // The context gather awaited: name the machine the router resolves
      // for this call, not the one chosen when the turn began.
      const servedBy = this.#machine?.(opts.repoId) ?? machine;
      const onDelta = (delta: string): void => {
        streamed += delta;
        ticket.delta(delta);
      };
      const result =
        this.#router.generateStream !== undefined
          ? await this.#router.generateStream(
              {
                system: singleShotSystem,
                prompt,
                sessionKey: opts.repoId,
                signal: controller.signal,
                onServing: (backend, model) => ticket.serving(backend, model),
              },
              onDelta,
            )
          : await this.#router.generate({
              system: singleShotSystem,
              prompt,
              sessionKey: opts.repoId,
              signal: controller.signal,
              onServing: (backend, model) => ticket.serving(backend, model),
            });

      const elapsedMs = this.#now() - startedAt;
      const reply: ChatMessage = {
        id: this.#mintId(),
        role: "assistant",
        text: result.text || streamed,
        at: this.#now(),
        backend: result.backend,
        model: result.model,
        machine: servedBy.label,
        elapsedMs,
        usage: result.usage ?? null,
        mode,
        degradedNote,
      };
      ticket.done({
        backend: result.backend,
        model: result.model,
        elapsedMs,
        usage: result.usage ?? null,
        text: reply.text,
      });
      this.#append(opts.root, reply);
      return reply;
    } catch (err) {
      // Partial output still matters: keep what streamed before the
      // abort so a cancelled long answer is not simply lost.
      const partial = streamed.trim();
      const userCancelled =
        this.#jobs.cancelRequested(ticket.id) ||
        (isAbort(err) && !controller.signal.aborted);
      if (userCancelled) {
        const cancelled: ChatMessage = {
          id: this.#mintId(),
          role: "assistant",
          text: partial,
          at: this.#now(),
          cancelled: true,
          mode,
          degradedNote,
        };
        ticket.cancelled();
        this.#append(opts.root, cancelled);
        throw new AiError("cancelled", "assistant request cancelled", {});
      }
      // The deadline aborts the same controller a user cancel does, but
      // nobody requested a cancel — report the timeout honestly
      // (runFeature's rule) instead of the provider's "AI request
      // cancelled", which would read as if the user had stopped it.
      const deadline = controller.signal.aborted;
      const message = deadline
        ? "the AI backend did not finish in time"
        : describeError(err);
      const failed: ChatMessage = {
        id: this.#mintId(),
        role: "assistant",
        text: partial,
        at: this.#now(),
        error: message,
        mode,
        // Chunk 6: an agentic run that failed POST-start with an
        // unavailable-class error is retryable WITHOUT tools (the
        // panels render "Retry without tools"). Budget stops resolve
        // (partial output, banner) and never reach this path; opt-in,
        // cancelled and ordinary failures are not retryable.
        retryable:
          mode === "agentic" && isRetryableWithoutTools(err, runStarted) ? true : undefined,
        degradedNote,
      };
      ticket.failed(message);
      this.#append(opts.root, failed);
      // The deadline rethrows the honest timeout (runFeature's rule) — the
      // provider's own rejection reads "AI request cancelled", which would
      // blame the user's cancel in the panel's toast.
      throw deadline
        ? new AiError("unavailable", "the AI backend did not finish in time", {})
        : err;
    } finally {
      if (timer !== undefined) clearTimeout(timer);
      this.busy[opts.root] = false;
      this.#active.delete(opts.root);
    }
  }

  /** Cancels the in-flight turn for `root` (no-op when idle). */
  stop(root: string): void {
    const jobId = this.#active.get(root);
    if (jobId !== undefined) this.#jobs.cancel(jobId);
  }

  /**
   * Drops the thread for `root` (memory + storage) — the "new chat"
   * action. The thread's persistent opencode sessions — one per machine
   * it ran on — are removed best-effort (fire-and-forget; a dead server
   * must not block thread deletion), so the next agentic message creates
   * a fresh session.
   */
  clear(root: string): void {
    const bound: Array<[AiMachineKey, string]> = [];
    const local = this.threads[root]?.opencodeSessionId ?? null;
    if (local !== null) bound.push(["local", local]);
    for (const [machine, sessions] of Object.entries(this.#hostSessions)) {
      const remote = sessions[root];
      if (remote !== undefined) bound.push([machine as AiMachineKey, remote]);
    }
    for (const [machine, sessionID] of bound) {
      void this.#deleteSession?.(sessionID, machine).catch(() => {});
    }
    delete this.threads[root];
    this.#persistMessages();
    if (local !== null) this.#persistSessions();
    if (this.#dropHostSessions((_machine, bound) => bound === root)) {
      this.#persistHostSessions();
    }
  }

  // -- internals ---------------------------------------------------------------

  /** Writes the thread's persistent session binding on `machine` (after an agentic run). */
  #setSession(root: string, machine: AiMachineKey, sessionID: string): void {
    if (machine === "local") {
      const thread = this.threads[root];
      if (thread === undefined || thread.opencodeSessionId === sessionID) return;
      this.threads[root] = { ...thread, opencodeSessionId: sessionID };
      this.#persistSessions();
      return;
    }
    const sessions = this.#hostSessions[machine] ?? {};
    if (sessions[root] === sessionID) return;
    this.#hostSessions = { ...this.#hostSessions, [machine]: { ...sessions, [root]: sessionID } };
    this.#persistHostSessions();
  }

  /**
   * Removes Host session bindings matching `drop`; returns whether any
   * went (the caller persists then).
   */
  #dropHostSessions(drop: (machine: AiMachineKey, root: string) => boolean): boolean {
    let changed = false;
    const next: ChatHostSessions = {};
    for (const [machine, sessions] of Object.entries(this.#hostSessions)) {
      const kept: Record<string, string> = {};
      for (const [root, id] of Object.entries(sessions)) {
        if (drop(machine as AiMachineKey, root)) changed = true;
        else kept[root] = id;
      }
      if (Object.keys(kept).length > 0) next[machine] = kept;
    }
    if (changed) this.#hostSessions = next;
    return changed;
  }

  #persistHostSessions(): void {
    writeEnvelope(this.#storage, CHAT_HOST_SESSIONS_KEY, this.#hostSessions);
  }

  #append(root: string, message: ChatMessage): void {
    // Per-message text cap (either role): a runaway model answer or a
    // giant pasted question must not wedge the storage envelope — the
    // stored bubble truncates, the caller's copy stays whole.
    const stored =
      message.text.length > CHAT_MESSAGE_TEXT_CAP
        ? { ...message, text: capSafe(message.text, CHAT_MESSAGE_TEXT_CAP) }
        : message;
    const thread = this.threads[root] ?? { messages: [], opencodeSessionId: null };
    const next = { ...thread, messages: [...thread.messages, stored].slice(-CHAT_MESSAGE_CAP) };
    this.threads[root] = next;
    // Cap the thread count too (oldest-inserted roots drop first), so
    // opening many repositories cannot grow storage without bound.
    const roots = Object.keys(this.threads);
    let evictedSession = false;
    const staleRoots = roots.slice(0, Math.max(0, roots.length - CHAT_THREAD_CAP));
    for (const stale of staleRoots) {
      if (this.threads[stale]?.opencodeSessionId != null) evictedSession = true;
      delete this.threads[stale];
    }
    if (this.#dropHostSessions((_machine, bound) => staleRoots.includes(bound))) {
      evictedSession = true;
      this.#persistHostSessions();
    }
    this.#persistMessages();
    if (evictedSession) this.#persistSessions();
  }

  #persistMessages(): void {
    // The messages payload stays in the OLD format exactly (bare arrays —
    // old builds' read-modify-write round-trips it untouched).
    const messages: Record<string, ChatMessage[]> = {};
    for (const [root, thread] of Object.entries(this.threads)) {
      messages[root] = thread.messages;
    }
    writeEnvelope(this.#storage, CHAT_STORAGE_KEY, messages);
  }

  #persistSessions(): void {
    const sessions: Record<string, string> = {};
    for (const [root, thread] of Object.entries(this.threads)) {
      if (thread.opencodeSessionId !== null) sessions[root] = thread.opencodeSessionId;
    }
    writeEnvelope(this.#storage, CHAT_SESSIONS_KEY, sessions);
  }

  /**
   * Reads the enabled context chips in parallel. Best-effort by design: each
   * block is independent and a read failure downgrades that block to a note
   * rather than failing the whole turn — the assistant still answers from the
   * transcript and the other chips.
   */
  async #gatherContext(
    repoId: string,
    selection: ChatContextSelection,
  ): Promise<string> {
    const git = this.#git ?? (await defaultGitClient());

    // Branch + status (incl. untracked) always ride along: without
    // them the single-shot assistant used to claim it had no branch
    // or status data at all. Best-effort like every other block.
    const stateTask: Promise<string> = Promise.resolve()
      .then(() => git.repoStatus(repoId))
      .then((status) => formatRepoState(status))
      .catch(() => "### Repository state\n\n(not available right now)");

    const stagedTask: Promise<string | null> = selection.staged
      ? git
          .repoDiff(repoId, "head", "index")
          .then((files) => {
            const text = budgetedDiffText(files, {
              maxChars: CHAT_STAGED_CHARS,
              perFileCap: 6_000,
            });
            return `### Staged changes\n\n\`\`\`diff\n${text}\n\`\`\``;
          })
          .catch(() => "### Staged changes\n\n(not available right now)")
      : Promise.resolve(null);

    const commitsTask: Promise<string | null> = selection.commits
      ? gatherCommits(git, repoId)
          .then((all) => {
            const commits = all.slice(0, CHAT_COMMIT_COUNT);
            const lines =
              commits.length > 0
                ? commits.map((c) => `- \`${c.sha.slice(0, 8)}\` ${c.summary}`).join("\n")
                : "(no commits)";
            return `### Recent commits (newest first)\n\n${lines}`;
          })
          .catch(() => "### Recent commits\n\n(not available right now)")
      : Promise.resolve(null);

    const path = selection.path ?? null;
    const pathTask: Promise<string | null> = path
      ? git
          .repoDiff(repoId, "head", "worktree", [path])
          .then((files) => {
            const file = files.find((f) => f.path === path || f.old_path === path);
            if (file === undefined) {
              return `### Current file: \`${path}\`\n\n(no working-copy changes)`;
            }
            const text = capSafe(formatFileDiff(file), CHAT_FILE_CHARS);
            return `### Current file: \`${path}\` (working-copy diff)\n\n\`\`\`diff\n${text}\n\`\`\``;
          })
          .catch(() => `### Current file: \`${path}\`\n\n(not available right now)`)
      : Promise.resolve(null);

    const [stateBlock, stagedBlock, commitsBlock, pathBlock] = await Promise.all([
      stateTask,
      stagedTask,
      commitsTask,
      pathTask,
    ]);

    const blocks: string[] = [stateBlock];
    if (stagedBlock !== null) blocks.push(stagedBlock);
    if (commitsBlock !== null) blocks.push(commitsBlock);
    if (pathBlock !== null) blocks.push(pathBlock);

    const pasted = selection.pasted?.trim();
    if (pasted) {
      blocks.push(`### Pasted notes\n\n${capSafe(pasted, CHAT_FILE_CHARS)}`);
    }

    return blocks.length > 0 ? blocks.join("\n\n") : "(no extra context selected)";
  }
}

// ---------------------------------------------------------------------------
// Prompt assembly (pure)
// ---------------------------------------------------------------------------

/** Renders one prior message for the transcript. */
function transcriptLine(message: ChatMessage): string | null {
  if (message.role === "user") return `user: ${message.text}`;
  // Error/cancelled assistant turns contribute noise, not context — skip
  // them so a failed exchange does not confuse the next answer.
  if (message.error || message.cancelled || message.text.length === 0) return null;
  return `assistant: ${message.text}`;
}

/** Entry cap for the repository-state block (the rest is summarized). */
export const CHAT_STATE_ENTRY_CAP = 40;

/** One-letter status code per ChangeKind (git short-status style). */
function statusKindLetter(kind: string): string {
  switch (kind) {
    case "added":
      return "A";
    case "deleted":
      return "D";
    case "modified":
      return "M";
    case "renamed":
      return "R";
    case "copied":
      return "C";
    case "untracked":
      return "?";
    case "conflicted":
      return "U";
    case "typechanged":
      return "T";
    default:
      return " ";
  }
}

/**
 * Renders the branch + working-tree status block for single-shot
 * context: current branch (or detached HEAD), ahead/behind, any
 * in-progress sequencer state, and changed entries (index/worktree
 * codes, untracked included), capped with an overflow count.
 */
export function formatRepoState(status: RepoStatus): string {
  const lines: string[] = ["### Repository state", ""];
  const head = status.head ? ` at \`${status.head.slice(0, 8)}\`` : "";
  if (status.branch) {
    lines.push(`Branch: \`${status.branch}\`${head}`);
  } else if (status.detached) {
    lines.push(`Detached HEAD${head}`);
  } else {
    lines.push("Branch: (unknown)");
  }
  const position: string[] = [];
  if (status.ahead > 0) position.push(`ahead ${status.ahead}`);
  if (status.behind > 0) position.push(`behind ${status.behind}`);
  if (position.length > 0) lines.push(`Position: ${position.join(", ")}.`);
  const sequencer: string[] = [];
  if (status.merging) sequencer.push("merge in progress");
  if (status.rebasing) sequencer.push("rebase in progress");
  if (status.sequencer) sequencer.push("cherry-pick/revert in progress");
  if (status.bisecting) sequencer.push("bisect in progress");
  if (sequencer.length > 0) lines.push(`In progress: ${sequencer.join(", ")}.`);
  const entries = status.entries.filter(
    (e) => e.index !== "ignored" && e.worktree !== "ignored",
  );
  if (entries.length === 0) {
    lines.push("Working tree: clean (no staged, unstaged or untracked changes).");
  } else {
    lines.push(`Working tree: ${entries.length} changed entr${entries.length === 1 ? "y" : "ies"}:`);
    for (const entry of entries.slice(0, CHAT_STATE_ENTRY_CAP)) {
      const code = `${statusKindLetter(entry.index)}${statusKindLetter(entry.worktree)}`;
      const path = entry.old_path ? `${entry.old_path} → ${entry.path}` : entry.path;
      lines.push(`- \`${code}\` ${path}`);
    }
    if (entries.length > CHAT_STATE_ENTRY_CAP) {
      lines.push(`- …and ${entries.length - CHAT_STATE_ENTRY_CAP} more`);
    }
  }
  return lines.join("\n");
}

/** Builds the user prompt: repo header, context blocks, transcript, question. */
export function chatPrompt(
  root: string,
  history: ChatMessage[],
  context: string,
  question: string,
): string {
  const parts: string[] = [`Repository: ${root}`];
  if (context) parts.push(`Context from the app:\n\n${context}`);
  const transcript = history
    .map(transcriptLine)
    .filter((line): line is string => line !== null)
    .join("\n\n");
  if (transcript) parts.push(`Conversation so far:\n\n${transcript}`);
  parts.push(`Question: ${question}`);
  return parts.join("\n\n");
}

/**
 * Builds the agentic turn's message text: the question plus pasted notes
 * (pasted text is part of the message and always flows through — unlike
 * single-shot, no context blocks and no transcript are prepended; the
 * server session owns history and the agent reads the repo itself).
 */
export function agenticPrompt(question: string, pasted: string | null): string {
  const notes = pasted?.trim();
  if (notes === undefined || notes.length === 0) return question;
  return `${question}\n\n### Pasted notes\n\n${capSafe(notes, CHAT_FILE_CHARS)}`;
}

/** Cap helper that never throws on non-string input. */
function capSafe(text: string, max: number): string {
  return text.length <= max ? text : `${text.slice(0, max)}\n[truncated]`;
}

/** True when `err` is an abort (user cancel or deadline), best-effort. */
function isAbort(err: unknown): boolean {
  return err instanceof DOMException && err.name === "AbortError";
}

/** Lazily wires the real git client (dynamic import keeps tests hermetic). */
async function defaultGitClient(): Promise<ChatGitClient> {
  const client = await import("$lib/ipc/client");
  return {
    repoDiff: (repoId, oldSide, newSide, paths) =>
      client.repoDiff(repoId, oldSide, newSide, paths),
    streamLog: (repoId, filter, onPage) => client.streamLog(repoId, filter, onPage),
    repoStatus: (repoId) => client.repoStatus(repoId),
  };
}

/** Fallback job store when none is injected (isolated, no persistence). */
function defaultJobs(): AiJobStore {
  return new AiJobStore({ storage: null });
}

/** Fallback router that fails loudly — chat without routing is a bug. */
function unroutableRouter(): FeatureRouter {
  return {
    async generate() {
      throw new AiError("unavailable", "no AI backend is configured", {});
    },
  };
}

/** Returns `localStorage` when available, else `null` (never throws). */
function defaultStorage(): StorageLike | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}
