/**
 * Floating-assistant host state (ADR 0012) — the app-level singleton the
 * workspace, the Overview, the status bar's deep link, and the toaster
 * coordinate through. The panel itself (`AssistantPanel`) stays a dumb
 * per-repo surface; this store owns open/bind/seen bookkeeping:
 *
 * - `open` + `override`: the panel is open, bound to `override` (a
 *   background repo opened from the pill/status bar) or to the context
 *   target the host resolves each frame.
 * - `mounted`: repos whose panel instance has been created (lazy, on
 *   first open) and stays mounted-but-`inert` while untargeted, so
 *   drafts, scroll, and live streams survive collapse/repo switches.
 * - `seenJobIds`/`pillDeadlines`: terminal-run seen-ness per root for
 *   the status pill (unread done/error → pill → dot after the deadline).
 * - `diffPaths`: the workspace publishes its center-pane diff path per
 *   root so the floating panel keeps the current-file context chip.
 */
import { ai } from "$lib/ai/ai.svelte";
import { OverlayLayer, overlayStack } from "$lib/state/overlays.svelte";

export interface AssistantRepoContext {
  repoId: string;
  root: string;
  name: string;
}

/** How the toaster must sit relative to the floating assistant. */
export type AssistantToastMode = "hidden" | "icon" | "pill" | "open";

/** One explicit open (FAB, shortcut, pill, status bar) — nonce-keyed. */
export interface AssistantOpenRequest {
  root: string;
  tab: "chat" | "activity";
  /** Activity record to highlight (status-bar deep link). */
  jobId: string | null;
  /** After opening, scroll to + focus the first pending approval. */
  focusApproval: boolean;
  nonce: number;
}

/** How long a done/error pill holds before collapsing to a dot (ms). */
export const TERMINAL_PILL_HOLD_MS = 30_000;

export class FloatingAssistantStore {
  open = $state(false);
  /** Binding override for background-repo opens; `null` = context target. */
  override = $state<AssistantRepoContext | null>(null);
  /** Context target resolved by the host (workspace active / Overview). */
  contextTarget = $state<AssistantRepoContext | null>(null);
  /** Overview's expanded-row repo, published by OverviewView while shown. */
  overviewTarget = $state<AssistantRepoContext | null>(null);
  /** Last workspace-active repo (Overview fallback target). */
  lastWorkspace = $state<AssistantRepoContext | null>(null);
  /** Lazily mounted panel instances, keyed by root. */
  mounted = $state<Record<string, AssistantRepoContext>>({});
  /** Activity highlight per root (status-bar deep link). */
  highlights = $state<Record<string, string | null>>({});
  /** Center-pane diff path per root, published by RepoView. */
  diffPaths = $state<Record<string, string | null>>({});
  /** Last seen terminal chat job id per root. */
  seenJobIds = $state<Record<string, string>>({});
  /** Root → expiry (epoch ms) of its current terminal pill. */
  pillDeadlines = $state<Record<string, number>>({});
  /** The most recent explicit open request (instances key off `nonce`). */
  request = $state<AssistantOpenRequest | null>(null);
  /** Current visual mode, mirrored for the toaster's stacking. */
  toastMode = $state<AssistantToastMode>("hidden");

  #nonce = 0;

  /** The repo the panel is bound to while open (override ?? context). */
  get bound(): AssistantRepoContext | null {
    return this.override ?? this.contextTarget;
  }

  /** Mounts (once) the panel instance for `ctx`. */
  ensureMounted(ctx: AssistantRepoContext): void {
    if (this.mounted[ctx.root] === undefined) {
      this.mounted = { ...this.mounted, [ctx.root]: { ...ctx } };
    }
  }

  setDiffPath(root: string, path: string | null): void {
    if (this.diffPaths[root] !== path) {
      this.diffPaths = { ...this.diffPaths, [root]: path };
    }
  }

  setOverviewTarget(ctx: AssistantRepoContext | null): void {
    const cur = this.overviewTarget;
    if (cur?.root === ctx?.root && cur?.repoId === ctx?.repoId && cur?.name === ctx?.name) return;
    this.overviewTarget = ctx === null ? null : { ...ctx };
  }

  setLastWorkspace(ctx: AssistantRepoContext): void {
    const cur = this.lastWorkspace;
    if (cur?.root === ctx.root && cur?.repoId === ctx.repoId && cur?.name === ctx.name) return;
    this.lastWorkspace = { ...ctx };
  }

  /** Newest terminal chat job id for `root` (`null` when none). */
  latestTerminalJobId(root: string): string | null {
    for (const record of ai.jobs.history) {
      if (record.feature === "chat" && record.root === root) return record.id;
    }
    return null;
  }

  /** Marks `root`'s newest terminal chat run seen (and drops its pill deadline). */
  markSeen(root: string): void {
    const latest = this.latestTerminalJobId(root);
    if (latest === null) return;
    if (this.seenJobIds[root] !== latest) {
      this.seenJobIds = { ...this.seenJobIds, [root]: latest };
    }
    if (this.pillDeadlines[root] !== undefined) {
      const next = { ...this.pillDeadlines };
      delete next[root];
      this.pillDeadlines = next;
    }
  }

  /**
   * Startup baseline: terminal runs already in history when the host
   * first mounts count as seen, so a reload starts at the icon (a pill
   * only appears for runs that finish during this session).
   */
  baselineSeen(): void {
    const seen = { ...this.seenJobIds };
    let changed = false;
    for (const record of ai.jobs.history) {
      if (record.feature !== "chat" || record.root === null) continue;
      if (seen[record.root] === undefined) {
        seen[record.root] = record.id;
        changed = true;
      }
    }
    if (changed) this.seenJobIds = seen;
  }

  /**
   * Arms the 30s terminal-pill deadline for every unseen terminal chat
   * run that lacks one. Called by the host while closed (or bound
   * elsewhere); runs seen while open are marked seen instead.
   */
  armPillDeadlines(now: number): void {
    const deadlines = { ...this.pillDeadlines };
    let changed = false;
    const rootsCovered = new Set<string>();
    for (const record of ai.jobs.history) {
      if (record.feature !== "chat" || record.root === null) continue;
      if (rootsCovered.has(record.root)) continue;
      rootsCovered.add(record.root);
      // Only the newest record per root can be the unseen candidate.
      if (this.seenJobIds[record.root] === record.id) continue;
      if (deadlines[record.root] === undefined) {
        deadlines[record.root] = now + TERMINAL_PILL_HOLD_MS;
        changed = true;
      }
    }
    if (changed) this.pillDeadlines = deadlines;
  }

  /**
   * Opens the panel bound to `ctx` (a context target or a background
   * repo). Every explicit open mints a fresh request so per-repo tab /
   * highlight / approval-focus follow the deterministic entry rules.
   */
  openFor(
    ctx: AssistantRepoContext,
    opts: {
      tab?: "chat" | "activity";
      jobId?: string | null;
      focusApproval?: boolean;
      /**
       * `false` for opens that don't surface the chat result (e.g. a
       * diagnose approval in Activity) — those must not mark the repo's
       * newest terminal CHAT run seen.
       */
      markSeen?: boolean;
    } = {},
  ): void {
    this.ensureMounted(ctx);
    this.override = ctx.root === this.contextTarget?.root ? null : { ...ctx };
    this.highlights = { ...this.highlights, [ctx.root]: opts.jobId ?? null };
    this.request = {
      root: ctx.root,
      tab: opts.tab ?? "chat",
      jobId: opts.jobId ?? null,
      focusApproval: opts.focusApproval === true,
      nonce: ++this.#nonce,
    };
    this.open = true;
    // Panel-tier overlay registration lives here, synchronously with the
    // open/close transitions: the host's $effect cleanup proved it could
    // be skipped/replayed around the settings-event collapse (menu item
    // -> open-ai-settings), leaving a stale entry that swallowed every
    // Android Back press. open()/close() here keep stack membership and
    // `open` in lockstep by construction.
    overlayStack.open("floating-assistant", OverlayLayer.panel);
    if (opts.markSeen !== false) this.markSeen(ctx.root);
  }

  /** Collapses the panel (instances stay mounted) and drops the override. */
  close(): void {
    this.open = false;
    this.override = null;
    overlayStack.close("floating-assistant");
  }
}

/** The floating-assistant singleton (app-level host state). */
export const floatingAssistant = new FloatingAssistantStore();
