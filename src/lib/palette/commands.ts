/**
 * Global command registry (M4 F2) — the backing store of the command
 * palette (Ctrl/Cmd+K) and the keybind engine.
 *
 * A {@link Command} is one palette entry: a stable id (also the keybind
 * override key), a title, a section for grouping, optional keywords for
 * fuzzy search, an optional `when` predicate over the active-tab context
 * (commands that need a repository hide on the home view) and `run(ctx)`.
 *
 * Two kinds of commands live here:
 *   1. Real ones — they call tab-store / op-store / safety-store APIs,
 *      `$lib/ipc/client` wrappers or the theme module directly (stage all,
 *      fetch, checkpoint, theme toggle…).
 *   2. Wiring hints — features whose UI lives in panels that have no
 *      programmatic API yet. These dispatch documented DOM CustomEvents the
 *      owning panel is expected to listen for (see each command's doc):
 *      `focus-panel` `{panel, repoId}`, `diff-toggle-mode`,
 *      `open-conflicts`, `conflicts-recheck`, `history-focus-filter`,
 *      `history-clear-filter`, `history-refresh`, `history-toggle-blame`,
 *      `open-clone-dialog` (listened for by App.svelte today) and
 *      `branch-switcher-open` `{repoId?, mode?}` (header BranchSwitcher).
 *      (The former `theme-toggle` window event is gone: the theme module
 *      gained a real API — commands call it directly now. The legacy
 *      `branches-focus-create` / `branches-focus-switch` events remain in
 *      the event map — BranchPanel still consumes them for panel-internal
 *      focus — but the palette branch commands open the header switcher
 *      instead of dispatching them.)
 *
 * The registry is plain data + closures (no runes) so it is unit-testable
 * without a component; `visibleCommands` applies the `when` filters.
 */

import {
  checkpointGc,
  commitMessage,
  pickFolder,
  repoBundle,
  repoDiff,
  stashApply,
  stashList,
  stashPush,
  stageAll,
  streamLog,
} from "$lib/ipc/client";
import type { CommitInfo, LogFilter } from "$lib/ipc/types";
import {
  fetchDefaultRemote,
  pullCurrentBranch,
  pushCurrentBranch,
  syncSkipMessage,
  syncSuccessMessage,
  type SyncOutcome,
  type SyncVerb,
} from "$lib/git/sync";
import { syncRecovery } from "$lib/recovery/sync";
import { toast } from "$lib/toast";
import { emitUiEvent, type MachinePaneActionName } from "$lib/palette/events";
import {
  closeTab,
  openTab,
  recentRepos,
  refreshStatus,
  tabStore,
} from "$lib/stores/tabs.svelte";
import { overviewStore } from "$lib/overview/overviewStore.svelte";
import { appSettings } from "$lib/state/appSettings.svelte";
import { machineFilesPrefs } from "$lib/stores/machineFilesPrefs.svelte";
import { OVERVIEW_FILTERS } from "$lib/overview/overviewModel";
import {
  diffPrefs,
  setContextLines,
  setWsMode,
  WHITESPACE_MODES,
  WHITESPACE_MODE_LABELS,
  type WhitespaceMode,
} from "$lib/diff/diffPrefs.svelte";
import { terminals } from "$lib/terminal/terminalStore.svelte";
import { pickExportDestination } from "$lib/stores/hostClone";
import { busy as opBusy, kindLabel, runUndoFor, undoCountFor } from "$lib/stores/ops.svelte";
import { openSwitcher, toggleSwitcher } from "$lib/stores/switcher.svelte";
import { favoriteRepos } from "$lib/stores/favoriteRepos.svelte";
import { guardNow, loadUndo } from "$lib/stores/safety.svelte";
import { resetBindings } from "$lib/palette/keybinds";
import { openShortcuts } from "$lib/components/help/shortcuts.svelte";
import {
  currentScheme,
  getThemePreference,
  initTheme,
  setThemePreference,
  type ThemePreference,
} from "$lib/theme";
import { openAboutDialog } from "$lib/components/aboutDialog";
import { describeError } from "$lib/errors";
import { ai } from "$lib/ai/ai.svelte";
import { aiFeatureDef } from "$lib/ai/registry";
import { customPrompts } from "$lib/ai/customPrompts.svelte";
import { budgetedDiffText } from "$lib/ai/diffBudget";
import { aiResultMeta } from "$lib/ai/usage";

/** What a command knows about the active tab when it runs. */
export interface CommandCtx {
  /** Active tab's repo id, or `null` on the home view. */
  repoId: string | null;
  /** Active tab's repository root, or `null`. */
  root: string | null;
}

/** One palette command / keybind target. */
export interface Command {
  /** Stable id (also the keybind override key). */
  id: string;
  /** Palette label. */
  title: string;
  /** Section heading commands group under. */
  section: string;
  /** Extra fuzzy-search terms. */
  keywords?: string[];
  /** Visibility predicate (default: always visible). */
  when?: (ctx: CommandCtx) => boolean;
  /**
   * Go-to entry (dynamic tab/repository jumps): hidden from the default
   * command list, shown only under the `@` prefix mode. Panel-focus
   * commands are go-to by id prefix (see `isGotoCommand`).
   */
  goto?: boolean;
  /** The action. Errors propagate to the palette (which toasts). */
  run: (ctx: CommandCtx) => void | Promise<void>;
  /** Default keybinding (canonical combo), when the command has one. */
  shortcut?: string;
}

// ---------------------------------------------------------------------------
// Event-dispatch helpers (documented CustomEvent contracts)
// ---------------------------------------------------------------------------

/** Focuses a left panel stack tab (`detail: {panel, repoId}`). */
export function dispatchFocusPanel(
  panel: string,
  repoId: string | null,
): void {
  document.dispatchEvent(
    new CustomEvent("focus-panel", { detail: { panel, repoId } }),
  );
}

/** Dispatches a named CustomEvent on `document` (optional payload). */
function dispatch(name: string, detail?: unknown): void {
  document.dispatchEvent(new CustomEvent(name, { detail }));
}

/** Pane actions for the Machine files screen (ADR 0011). */
export type MachinePaneAction = MachinePaneActionName;

/**
 * Dispatches a Machine-files pane action on the typed UI bus (the
 * keybind capture preempt for F5 uses the same event name). No-ops
 * outside the screen: panes self-guard on the active side when mounted.
 */
export function dispatchMachinePaneAction(action: MachinePaneAction): void {
  emitUiEvent("machine-pane-action", { action });
}

// ---------------------------------------------------------------------------
// Shared run helpers
// ---------------------------------------------------------------------------

/** Deadline for the log page `ai.explain-commit` reads (gatherCommits'). */
const HEAD_LOG_TIMEOUT_MS = 10_000;

/** The empty filter that streams plain history (first page = from HEAD). */
const EMPTY_LOG_FILTER: LogFilter = {
  text: null,
  regex: false,
  author: null,
  path: null,
  refs: [],
  follow: false,
};

/**
 * The current tip commit (first row of the first log page). Bounded like
 * `gatherCommits` in features.ts: a stream superseded before its first
 * page would otherwise pend forever and wedge the command.
 */
async function headCommit(repoId: string): Promise<CommitInfo | null> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const first = new Promise<CommitInfo | null>((resolve, reject) => {
    timer = setTimeout(
      () => reject(new Error("timed out reading the repository history")),
      HEAD_LOG_TIMEOUT_MS,
    );
    void streamLog(repoId, EMPTY_LOG_FILTER, (page) => {
      resolve(page.commits[0] ?? null);
    }).catch(reject);
  });
  try {
    return await first;
  } finally {
    clearTimeout(timer);
  }
}

/** Toasts `message` (success kind). */
function ok(message: string): void {
  toast(message, { kind: "success" });
}

function errorMessage(err: unknown): string {
  return describeError(err);
}

/** Offers a fix for a precondition skip; otherwise toasts the completed sync. */
function reportOutcome(
  repoId: string,
  verb: SyncVerb,
  outcome: SyncOutcome,
  branch: string | null = null,
): void {
  if (outcome.kind === "skipped") {
    toast(syncSkipMessage(outcome.reason, verb), syncRecovery(repoId, outcome.reason));
    return;
  }
  ok(syncSuccessMessage(verb, outcome, branch));
}

/**
 * Sync-runner guard: the header/status-bar surfaces disable their buttons
 * while a sync op runs (the op store's `activeOps`), but a palette/keybind
 * trigger has no button to disable — without this check it would enqueue a
 * duplicate op behind the backend's per-repo serial queue. Toasts info and
 * returns true when the verb is already running for the repo.
 */
function syncAlreadyRunning(verb: SyncVerb, repoId: string): boolean {
  if (!opBusy(repoId, verb)) return false;
  toast(`${kindLabel(verb)} is already running`, { kind: "info" });
  return true;
}

/** Fetches the repo's primary remote (`prune` toggles --prune). */
async function runFetch(ctx: CommandCtx, prune: boolean): Promise<void> {
  const repoId = ctx.repoId;
  if (repoId === null) return;
  if (syncAlreadyRunning("fetch", repoId)) return;
  reportOutcome(repoId, "fetch", await fetchDefaultRemote(repoId, prune));
}

/** Pulls (ff-only) the current branch from its default remote. */
async function runPull(ctx: CommandCtx): Promise<void> {
  const repoId = ctx.repoId;
  if (repoId === null) return;
  if (syncAlreadyRunning("pull", repoId)) return;
  const branch = tabStore.active?.status?.branch ?? null;
  reportOutcome(repoId, "pull", await pullCurrentBranch(repoId, branch), branch);
}

/** Pushes the current branch to its default remote. */
async function runPush(ctx: CommandCtx): Promise<void> {
  const repoId = ctx.repoId;
  if (repoId === null) return;
  if (syncAlreadyRunning("push", repoId)) return;
  const branch = tabStore.active?.status?.branch ?? null;
  reportOutcome(repoId, "push", await pushCurrentBranch(repoId, branch), branch);
}

/** Focuses a panel via the documented `focus-panel` event. */
function focusPanel(panel: string, ctx: CommandCtx): void {
  dispatchFocusPanel(panel, ctx.repoId);
}

/**
 * Loads the Overview data manager lazily: the registry stays out of the
 * Overview chunk graph (the manager pulls the forge/host lanes), and
 * Overview commands run only on demand.
 */
async function loadOverviewData() {
  const { overviewData } = await import("$lib/overview/overviewData.svelte");
  return overviewData;
}

/** Shows the Overview (zero-tabs landing already shows it) before a data op. */
function showOverview(): void {
  overviewStore.enable();
}

/** The ws mode a cycle command switches TO (next in toolbar order). */
function nextWsMode(): WhitespaceMode {
  const index = WHITESPACE_MODES.indexOf(diffPrefs.wsMode);
  return WHITESPACE_MODES[(index + 1) % WHITESPACE_MODES.length]!;
}

/** Applies a diff-prefs change and notifies streaming parents (RepoView). */
function applyDiffPrefs(): void {
  emitUiEvent("diff-prefs-changed", {
    wsMode: diffPrefs.wsMode,
    contextLines: diffPrefs.contextLines,
  });
}

/** Context presets the cycle command walks (toolbar parity: 3/5/10/All). */
const CONTEXT_CYCLE = [3, 5, 10, 1_000_000] as const;

/** The context size a cycle switches TO (next preset, wrapping). */
function nextContextLines(): number {
  const current = diffPrefs.contextLines;
  const next = CONTEXT_CYCLE.find((n) => n > current);
  return next ?? CONTEXT_CYCLE[0]!;
}

/**
 * Shortcuts for the panels outside the Ctrl+1–8 sidebar numbering (the
 * index-based fallback below would hand History "ctrl+10", a combo no key
 * produces). Ctrl+9 reaches the Terminal; History takes the row's last
 * free slot, Ctrl+0. (The floating assistant is not a panel; its
 * Ctrl+Alt+A lives on the `assistant.toggle` command below.)
 */
const PANEL_SHORTCUTS: Record<string, string> = {
  search: "ctrl+shift+f",
  terminal: "ctrl+9",
  history: "ctrl+0",
  // The GitHub panel (E1, §9.2): every digit slot was taken; forge takes
  // Ctrl+Shift+G ("G" for GitHub).
  forge: "ctrl+shift+g",
};

// ---------------------------------------------------------------------------
// Theme commands (M7 I2) — direct calls into $lib/theme, no event hop
// ---------------------------------------------------------------------------

/** The scheme a toggle switches TO: the opposite of what is applied now. */
function oppositeScheme(): ThemePreference {
  return currentScheme() === "dark" ? "light" : "dark";
}

/** Palette label for the toggle command; reflects the live theme state. */
function themeToggleTitle(): string {
  const target = oppositeScheme();
  const preference = getThemePreference();
  const suffix = preference === "system" ? " (system)" : "";
  return `Switch to ${target} theme${suffix}`;
}

/** Runs the light↔dark toggle, remembering the choice. */
function runThemeToggle(): void {
  const target = oppositeScheme();
  setThemePreference(target);
  ok(`Theme set to ${target}`);
}

// ---------------------------------------------------------------------------
// The registry
// ---------------------------------------------------------------------------

/** Every registered command, in display order. */
export const COMMANDS: Command[] = [
  // -- Repo -----------------------------------------------------------------
  {
    id: "repo.open",
    title: "Open repository…",
    section: "Repo",
    keywords: ["quick switcher", "switch repo", "cmd+shift+k"],
    run: () => openSwitcher(),
  },
  {
    id: "repo.open-folder",
    title: "Open folder from disk…",
    section: "Repo",
    keywords: ["browse", "pick folder"],
    run: async () => {
      const path = await pickFolder();
      if (path !== null) await openTab(path);
    },
  },
  {
    id: "repo.clone",
    title: "Clone repository…",
    section: "Repo",
    keywords: ["download", "url"],
    run: () => emitUiEvent("open-clone-dialog"),
  },
  {
    // Headless bundle export (Phase 5 `repo_bundle`): the save picker's
    // default name is `<repo-name>-<date>.bundle`; all refs (`--all`). The
    // RepoPanel's Bundle section offers the ref-picking dialog variant.
    id: "repo.bundle-export",
    title: "Export bundle (all refs)…",
    section: "Repo",
    keywords: ["bundle", "export", "pack", "backup", "archive"],
    when: (ctx) => ctx.repoId !== null,
    run: async (ctx) => {
      const repoId = ctx.repoId!;
      const name = tabStore.active?.name ?? "repo";
      const day = new Date().toISOString().slice(0, 10);
      const destination = await pickExportDestination({
        repoId,
        title: "Export bundle",
        defaultFilename: `${name}-${day}.bundle`,
        filters: [{ name: "Git bundle", extensions: ["bundle"] }],
      });
      if (destination === null) return;
      await repoBundle(repoId, destination, [], true);
      ok(`Bundle written to ${destination}`);
    },
  },
  {
    id: "repo.refresh",
    title: "Refresh repository status",
    section: "Repo",
    keywords: ["reload"],
    shortcut: "f5",
    when: (ctx) => ctx.repoId !== null,
    run: (ctx) => refreshStatus(ctx.repoId!),
  },
  {
    id: "repo.refresh-all",
    title: "Refresh all tabs",
    section: "Repo",
    keywords: ["reload every"],
    when: (ctx) => ctx.repoId !== null,
    run: () => {
      for (const tab of tabStore.tabs) void refreshStatus(tab.id);
    },
  },
  {
    id: "tab.next",
    title: "Next tab",
    section: "Repo",
    keywords: ["cycle"],
    shortcut: "ctrl+alt+arrowright",
    run: () => {
      const tabs = tabStore.tabs;
      if (tabs.length < 2) return;
      const index = tabs.findIndex((tab) => tab.id === tabStore.activeId);
      tabStore.setActive(tabs[(index + 1) % tabs.length]!.id);
    },
  },
  {
    id: "tab.prev",
    title: "Previous tab",
    section: "Repo",
    keywords: ["cycle"],
    shortcut: "ctrl+alt+arrowleft",
    run: () => {
      const tabs = tabStore.tabs;
      if (tabs.length < 2) return;
      const index = tabs.findIndex((tab) => tab.id === tabStore.activeId);
      tabStore.setActive(tabs[(index - 1 + tabs.length) % tabs.length]!.id);
    },
  },
  {
    id: "repo.close-tab",
    title: "Close current tab",
    section: "Repo",
    keywords: ["close repo"],
    when: (ctx) => ctx.repoId !== null,
    run: (ctx) => closeTab(ctx.repoId!),
  },
  {
    id: "tab.close-all",
    title: "Close all tabs",
    section: "Repo",
    keywords: ["close every repo"],
    run: () => {
      for (const tab of [...tabStore.tabs]) void closeTab(tab.id);
    },
  },
  {
    // Minimal UI undo (batch B item 41): pops the per-repo reversible-action
    // stack (stage/unstage selections invert; a discard restores the
    // discard's checkpoint). ctrl+z is exempted from editable targets in the
    // keybind engine, so typing text keeps its native undo.
    id: "edit.undo",
    get title() {
      const repoId = tabStore.activeId;
      const count = repoId !== null ? undoCountFor(repoId) : 0;
      return count > 0 ? `Undo last action (${count} pending)` : "Undo last action";
    },
    section: "Edit",
    keywords: ["undo", "stage", "unstage", "discard", "checkpoint", "revert", "ctrl+z"],
    shortcut: "ctrl+z",
    when: (ctx) => ctx.repoId !== null,
    run: async (ctx) => {
      const repoId = ctx.repoId!;
      const entry = await runUndoFor(repoId);
      if (entry !== null) await refreshStatus(repoId);
    },
  },
  {
    id: "repos.toggle-favorite",
    // Getter: the palette label mirrors the current favorite state, like
    // the theme toggle mirrors the scheme.
    get title() {
      const root = tabStore.active?.root ?? null;
      const suffix =
        root !== null && favoriteRepos.has(root) ? " (favorited — removes)" : "";
      return `Toggle favorite for this repository${suffix}`;
    },
    section: "Repo",
    keywords: ["star", "favorite", "quick switcher", "launch"],
    when: (ctx) => ctx.root !== null,
    run: (ctx) => {
      const root = ctx.root!;
      const name = tabStore.active?.name ?? root;
      const now = favoriteRepos.toggle(root);
      ok(
        now
          ? `Added ${name} to favorites`
          : `Removed ${name} from favorites`,
      );
    },
  },

  // -- Overview (multi-repo dashboard) ---------------------------------------
  {
    id: "overview.toggle",
    title: "Toggle Overview (all repositories)",
    section: "Overview",
    keywords: ["dashboard", "home", "library", "all repos", "recents"],
    shortcut: "ctrl+shift+o",
    run: () => {
      overviewStore.toggle();
    },
  },
  // -- Machine files (ADR 0011) ---------------------------------------------
  // Pane actions dispatch a window event the active machine pane
  // answers (F5 copy is pane-local — repo.refresh owns F5 globally,
  // and the keybind capture preempts it inside machine panes).
  {
    id: "machine.toggle",
    title: "Toggle Machine files (all machines)",
    section: "Machine files",
    keywords: ["files", "file manager", "hosts", "devices", "dual pane", "transfer"],
    shortcut: "ctrl+shift+m",
    run: () => {
      if (machineFilesPrefs.enabled) {
        machineFilesPrefs.setEnabled(false);
      } else {
        overviewStore.disable();
        machineFilesPrefs.setEnabled(true);
      }
    },
  },
  {
    id: "machine.rename",
    title: "Machine files: Rename selected",
    section: "Machine files",
    keywords: ["rename", "files"],
    shortcut: "f2",
    run: () => dispatchMachinePaneAction("rename"),
  },
  {
    id: "machine.preview",
    title: "Machine files: Preview selected",
    section: "Machine files",
    keywords: ["preview", "view file"],
    shortcut: "f3",
    run: () => dispatchMachinePaneAction("preview"),
  },
  {
    id: "machine.edit",
    title: "Machine files: Edit selected",
    section: "Machine files",
    keywords: ["edit file", "editor"],
    shortcut: "f4",
    run: () => dispatchMachinePaneAction("edit"),
  },
  {
    id: "machine.move-to-other",
    title: "Machine files: Move selected to other pane",
    section: "Machine files",
    keywords: ["move", "cut paste", "transfer"],
    shortcut: "f6",
    run: () => dispatchMachinePaneAction("move-to-other"),
  },
  {
    id: "machine.new-folder",
    title: "Machine files: New folder",
    section: "Machine files",
    keywords: ["new folder", "mkdir"],
    shortcut: "f7",
    run: () => dispatchMachinePaneAction("new-folder"),
  },
  {
    id: "machine.delete",
    title: "Machine files: Delete selected",
    section: "Machine files",
    keywords: ["delete", "remove"],
    shortcut: "delete",
    run: () => dispatchMachinePaneAction("delete"),
  },
  {
    id: "overview.refresh",
    title: "Overview: Refresh scan",
    section: "Overview",
    keywords: ["rescan", "reload", "repo_summary", "status"],
    run: async () => {
      showOverview();
      const data = await loadOverviewData();
      await data.refresh();
    },
  },
  {
    id: "overview.add-folder",
    title: "Overview: Add folder to library…",
    section: "Overview",
    keywords: ["library", "add repo", "track"],
    run: async () => {
      const path = await pickFolder();
      if (path === null) return;
      showOverview();
      const data = await loadOverviewData();
      const added = await data.addFolder(path);
      if (added) ok(`Added ${path} to the library`);
      else toast(`${path} is not a git repository — not added`, { kind: "error" });
    },
  },
  {
    id: "overview.remove-current",
    title: "Overview: Remove current repository from library",
    section: "Overview",
    keywords: ["library", "remove", "forget", "hide repo"],
    when: (ctx) => ctx.root !== null,
    run: async (ctx) => {
      const data = await loadOverviewData();
      data.removeFromLibrary(ctx.root!);
      ok("Removed from the Overview library (tab stays open)");
    },
  },
  {
    id: "overview.discover-devices",
    title: "Overview: Discover repositories on connected devices",
    section: "Overview",
    keywords: ["scan", "ssh", "remote", "devices", "enumerate"],
    run: async () => {
      showOverview();
      toast("Scanning connected devices for repositories…", { kind: "info" });
      const data = await loadOverviewData();
      await data.discoverConnectedDevices();
    },
  },
  ...OVERVIEW_FILTERS.map(
    (filter): Command => ({
      id: `overview.filter-${filter.id}`,
      title: `Overview: Show only — ${filter.label}`,
      section: "Overview",
      keywords: ["filter", "preset", filter.id],
      run: () => {
        showOverview();
        overviewStore.setFilter(filter.id);
      },
    }),
  ),
  {
    id: "overview.filter-clear",
    title: "Overview: Clear filter (show all)",
    section: "Overview",
    keywords: ["filter", "reset", "all repositories"],
    run: () => {
      showOverview();
      overviewStore.setFilter(null);
    },
  },

  // -- Status ---------------------------------------------------------------
  {
    id: "status.stage-all",
    title: "Stage all changes",
    section: "Status",
    keywords: ["git add", "index"],
    when: (ctx) => ctx.repoId !== null,
    run: async (ctx) => {
      await stageAll(ctx.repoId!, false);
      await refreshStatus(ctx.repoId!);
      ok("Staged all changes");
    },
  },
  {
    id: "status.unstage-all",
    title: "Unstage all changes",
    section: "Status",
    keywords: ["git reset", "index"],
    when: (ctx) => ctx.repoId !== null,
    run: async (ctx) => {
      await stageAll(ctx.repoId!, true);
      await refreshStatus(ctx.repoId!);
      ok("Unstaged all changes");
    },
  },
  {
    id: "status.stash",
    title: "Stash changes",
    section: "Status",
    keywords: ["stash push", "shelve", "wip"],
    when: (ctx) => ctx.repoId !== null,
    run: async (ctx) => {
      const repoId = ctx.repoId!;
      await stashPush(repoId, "WIP (command palette)");
      await refreshStatus(repoId);
      ok("Stashed working-copy changes");
    },
  },
  {
    id: "status.stash-pop",
    title: "Pop latest stash",
    section: "Status",
    keywords: ["apply stash", "unshelve"],
    when: (ctx) => ctx.repoId !== null,
    run: async (ctx) => {
      const repoId = ctx.repoId!;
      const list = await stashList(repoId);
      if (list.length === 0) {
        toast("No stashes to pop", { kind: "info" });
        return;
      }
      await stashApply(repoId, 0, true);
      await refreshStatus(repoId);
      ok("Popped stash@{0}");
    },
  },

  {
    // Focuses the Status panel, then the CommitBar moves the caret into
    // the commit message box (`commit-focus` event; CommitBar listens).
    id: "status.commit-focus",
    title: "Commit: Focus commit message",
    section: "Status",
    keywords: ["write commit", "message", "composer", "ctrl+enter"],
    when: (ctx) => ctx.repoId !== null,
    run: (ctx) => {
      focusPanel("status", ctx);
      emitUiEvent("commit-focus");
    },
  },

  // -- Branches -------------------------------------------------------------
  {
    id: "branches.create",
    title: "Create branch…",
    section: "Branches",
    keywords: ["new branch", "checkout -b"],
    when: (ctx) => ctx.repoId !== null,
    // Opens the header BranchSwitcher popover; BranchPanel's panel-internal
    // `branches-focus-create` listener is no longer driven from the palette.
    // `null` maps to `undefined` = any-repo event (the switcher only
    // ignores events carrying a concrete foreign id).
    run: (ctx) =>
      emitUiEvent("branch-switcher-open", {
        repoId: ctx.repoId ?? undefined,
        mode: "create",
      }),
  },
  {
    id: "branches.switch",
    title: "Switch branch…",
    section: "Branches",
    keywords: ["checkout", "switcher"],
    when: (ctx) => ctx.repoId !== null,
    // Opens the header BranchSwitcher popover; BranchPanel's panel-internal
    // `branches-focus-switch` listener is no longer driven from the palette.
    run: (ctx) =>
      emitUiEvent("branch-switcher-open", {
        repoId: ctx.repoId ?? undefined,
        mode: "switch",
      }),
  },
  {
    id: "branches.copy-current",
    title: "Copy current branch name",
    section: "Branches",
    keywords: ["clipboard", "copy"],
    when: (ctx) => ctx.repoId !== null && (tabStore.active?.status?.branch ?? "") !== "",
    run: async (ctx) => {
      const branch = tabStore.active?.status?.branch ?? "";
      if (branch === "") return;
      await navigator.clipboard.writeText(branch);
      ok(`Copied “${branch}”`);
    },
  },
  {
    id: "branches.fetch",
    title: "Fetch from remote",
    section: "Branches",
    keywords: ["git fetch", "sync"],
    when: (ctx) => ctx.repoId !== null,
    run: (ctx) => runFetch(ctx, false),
  },
  {
    id: "branches.fetch-prune",
    title: "Fetch from remote (prune)",
    section: "Branches",
    keywords: ["git fetch --prune", "gc refs"],
    when: (ctx) => ctx.repoId !== null,
    run: (ctx) => runFetch(ctx, true),
  },
  {
    id: "branches.pull",
    title: "Pull current branch",
    section: "Branches",
    keywords: ["git pull", "update"],
    when: (ctx) => ctx.repoId !== null,
    run: (ctx) => runPull(ctx),
  },
  {
    id: "branches.push",
    title: "Push current branch",
    section: "Branches",
    keywords: ["git push", "publish"],
    when: (ctx) => ctx.repoId !== null,
    run: (ctx) => runPush(ctx),
  },
  {
    id: "branches.clean-merged",
    title: "Delete merged branches…",
    section: "Branches",
    keywords: ["cleanup", "prune branches", "delete merged"],
    when: (ctx) => ctx.repoId !== null,
    run: () => dispatch("branches-cleanup"),
  },
  {
    id: "bisect.start",
    title: "Start bisect…",
    section: "Branches",
    keywords: ["binary search", "find bad commit", "debug"],
    when: (ctx) => ctx.repoId !== null,
    run: () => dispatch("bisect-open-start"),
  },

  // -- History --------------------------------------------------------------
  {
    id: "history.focus-filter",
    title: "Focus history filter",
    section: "History",
    keywords: ["search log", "find commit"],
    when: (ctx) => ctx.repoId !== null,
    run: () => dispatch("history-focus-filter"),
  },
  {
    id: "history.clear-filter",
    title: "Clear history filter",
    section: "History",
    keywords: ["reset search"],
    when: (ctx) => ctx.repoId !== null,
    run: () => dispatch("history-clear-filter"),
  },
  {
    id: "history.refresh",
    title: "Refresh history",
    section: "History",
    keywords: ["reload log"],
    when: (ctx) => ctx.repoId !== null,
    run: () => dispatch("history-refresh"),
  },
  {
    id: "history.toggle-blame",
    title: "Toggle blame view",
    section: "History",
    keywords: ["annotate", "who wrote"],
    when: (ctx) => ctx.repoId !== null,
    run: () => dispatch("history-toggle-blame"),
  },
  {
    id: "history.jump-to-sha",
    title: "Jump to commit…",
    section: "History",
    keywords: ["go to sha", "short sha", "branch", "tag", "quick open"],
    when: (ctx) => ctx.repoId !== null,
    run: () => dispatch("history-jump-to-sha"),
  },
  {
    id: "history.interactive-rebase",
    title: "Interactive rebase from selected commit…",
    section: "History",
    keywords: ["rebase", "squash", "reword", "edit history", "planner"],
    when: (ctx) => ctx.repoId !== null,
    run: (ctx) => {
      if (ctx.repoId === null) return;
      emitUiEvent("history-interactive-rebase", { repoId: ctx.repoId });
    },
  },

  // -- Diff -----------------------------------------------------------------
  {
    id: "diff.toggle-mode",
    title: "Toggle split / unified diff",
    section: "Diff",
    keywords: ["side by side", "inline"],
    when: (ctx) => ctx.repoId !== null,
    run: () => dispatch("diff-toggle-mode"),
  },
  {
    id: "diff.toggle-wrap",
    title: "Toggle diff line wrapping",
    section: "Diff",
    keywords: ["wrap", "scroll", "long lines"],
    when: (ctx) => ctx.repoId !== null,
    run: () => dispatch("diff-toggle-wrap"),
  },
  {
    id: "diff.find",
    title: "Find in diff",
    section: "Diff",
    keywords: ["search", "locate", "ctrl+f", "filter rows"],
    shortcut: "ctrl+f",
    when: (ctx) => ctx.repoId !== null,
    // Ctrl+F follows focus: inside the FILES panel's tree it opens the
    // file filter (Workstream A §5.6), inside the STATUS panel's list the
    // change filter (Workstream B §6.5), inside the HISTORY panel's list
    // the commit search (Workstream D §8.4), anywhere else it finds in the
    // diff.
    run: () => {
      const filesRoot = document.activeElement?.closest?.(".files");
      if (filesRoot) dispatch("files-filter");
      else if (document.activeElement?.closest?.(".source-control")) dispatch("status-filter");
      else if (document.activeElement?.closest?.(".history")) dispatch("history-filter");
      else if (document.activeElement?.closest?.(".search-panel")) {
        emitUiEvent("search-focus");
      } else dispatch("diff-find");
    },
  },
  {
    id: "diff.next-hunk",
    title: "Go to next hunk",
    section: "Diff",
    keywords: ["jump", "change", "navigate", "down"],
    shortcut: "alt+pagedown",
    when: (ctx) => ctx.repoId !== null,
    run: () => dispatch("diff-next-hunk"),
  },
  {
    id: "diff.prev-hunk",
    title: "Go to previous hunk",
    section: "Diff",
    keywords: ["jump", "change", "navigate", "up"],
    shortcut: "alt+pageup",
    when: (ctx) => ctx.repoId !== null,
    run: () => dispatch("diff-prev-hunk"),
  },
  {
    id: "diff.next-file",
    title: "Go to next file in diff",
    section: "Diff",
    keywords: ["jump", "navigate", "down"],
    shortcut: "alt+shift+pagedown",
    when: (ctx) => ctx.repoId !== null,
    run: () => dispatch("diff-next-file"),
  },
  {
    id: "diff.prev-file",
    title: "Go to previous file in diff",
    section: "Diff",
    keywords: ["jump", "navigate", "up"],
    shortcut: "alt+shift+pageup",
    when: (ctx) => ctx.repoId !== null,
    run: () => dispatch("diff-prev-file"),
  },
  {
    id: "diff.first-change",
    title: "Jump to first change in diff",
    section: "Diff",
    keywords: ["jump", "top", "navigate", "beginning"],
    shortcut: "alt+home",
    when: (ctx) => ctx.repoId !== null,
    run: () => dispatch("diff-first-change"),
  },

  {
    get title() {
      return `Diff: Switch whitespace handling to “${WHITESPACE_MODE_LABELS[nextWsMode()]}”`;
    },
    id: "diff.cycle-ws-mode",
    section: "Diff",
    keywords: ["whitespace", "ignore", "ws", "eol", "blank lines", "mode"],
    when: (ctx) => ctx.repoId !== null,
    run: () => {
      setWsMode(nextWsMode());
      applyDiffPrefs();
      ok(`Diff whitespace: ${WHITESPACE_MODE_LABELS[diffPrefs.wsMode]}`);
    },
  },
  {
    get title() {
      const next = nextContextLines();
      return `Diff: Switch context lines to ${next >= 1_000_000 ? "All" : next}`;
    },
    id: "diff.cycle-context",
    section: "Diff",
    keywords: ["context", "hunk", "unified", "lines", "3", "5", "10"],
    when: (ctx) => ctx.repoId !== null,
    run: () => {
      setContextLines(nextContextLines());
      applyDiffPrefs();
      ok(
        `Diff context: ${diffPrefs.contextLines >= 1_000_000 ? "All" : diffPrefs.contextLines} lines`,
      );
    },
  },

  // -- Conflicts ------------------------------------------------------------
  {
    id: "conflicts.open",
    title: "Open conflict editor",
    section: "Conflicts",
    keywords: ["merge", "resolve"],
    when: (ctx) => ctx.repoId !== null,
    run: () => dispatch("open-conflicts", {}),
  },
  {
    id: "conflicts.recheck",
    title: "Re-check merge conflicts",
    section: "Conflicts",
    keywords: ["rescan", "status"],
    when: (ctx) => ctx.repoId !== null,
    run: () => dispatch("conflicts-recheck"),
  },

  // -- Safety ---------------------------------------------------------------
  {
    id: "safety.checkpoint-now",
    title: "Create checkpoint now",
    section: "Safety",
    keywords: ["snapshot", "backup", "guard"],
    when: (ctx) => ctx.repoId !== null,
    run: async (ctx) => {
      const cp = await guardNow(ctx.repoId!, "manual checkpoint");
      ok(`Checkpoint ${cp.id} created`);
    },
  },
  {
    id: "safety.gc",
    title: "GC checkpoints (older than 30 days)",
    section: "Safety",
    keywords: ["cleanup", "prune", "disk"],
    when: (ctx) => ctx.repoId !== null,
    run: async (ctx) => {
      const removed = await checkpointGc(ctx.repoId!, 30);
      ok(`GC removed ${removed} checkpoint${removed === 1 ? "" : "s"}`);
    },
  },
  {
    id: "safety.reload-undo",
    title: "Reload undo checkpoints",
    section: "Safety",
    keywords: ["refresh list"],
    when: (ctx) => ctx.repoId !== null,
    run: (ctx) => loadUndo(ctx.repoId!),
  },

  // -- Panels ---------------------------------------------------------------
  ...(
    [
      ["status", "Status"],
      ["branches", "Branches"],
      ["remotes", "Remotes"],
      ["stashes", "Stashes"],
      ["worktrees", "Worktrees"],
      ["reflog", "Reflog"],
      ["undo", "Undo"],
      ["files", "Files"],
      ["search", "Search"],
      ["terminal", "Terminal"],
      ["history", "History"],
      ["forge", "GitHub"],
    ] as const
  ).map(([panel, label], index): Command => ({
    id: `panel.focus-${panel}`,
    title: `Focus ${label} panel`,
    section: "Panels",
    keywords: ["show", "goto", "open"],
    when: (ctx) => ctx.repoId !== null,
    shortcut: PANEL_SHORTCUTS[panel] ?? `ctrl+${index + 1}`,
    run: (ctx) => focusPanel(panel, ctx),
  })),

  {
    // The floating assistant (ADR 0012): not a layout panel, so it gets
    // its own toggle command instead of a `panel.focus-*` slot. The host
    // resolves the target repo (workspace active tab, or the Overview's
    // expanded/last-active repo) and no-ops without one.
    id: "assistant.toggle",
    title: "Toggle AI assistant",
    section: "AI",
    keywords: ["assistant", "chat", "agent", "ask"],
    shortcut: "ctrl+alt+a",
    run: () => emitUiEvent("assistant-toggle"),
  },

  {
    id: "issues.open",
    title: "Open Issues",
    section: "Panels",
    keywords: ["github", "browse", "issue"],
    when: (ctx) => ctx.repoId !== null,
    run: (ctx) => emitUiEvent("issues-open", { repoId: ctx.repoId! }),
  },

  // -- Terminal ---------------------------------------------------------------
  {
    id: "terminal.new",
    title: "Terminal: New terminal",
    section: "Terminal",
    keywords: ["shell", "console", "pty", "xterm", "new tab"],
    when: (ctx) => ctx.repoId !== null,
    run: (ctx) => {
      focusPanel("terminal", ctx);
      const remote = (tabStore.active?.deviceId ?? null) !== null;
      terminals.create(ctx.repoId!, remote);
    },
  },
  {
    id: "terminal.restart",
    title: "Terminal: Restart active terminal",
    section: "Terminal",
    keywords: ["shell", "console", "respawn", "reload"],
    when: (ctx) => ctx.repoId !== null,
    run: (ctx) => {
      focusPanel("terminal", ctx);
      const remote = (tabStore.active?.deviceId ?? null) !== null;
      terminals.restart(ctx.repoId!, remote);
    },
  },

  // -- Files (workdir browser / viewer / editor) -----------------------------
  {
    id: "files.quick-open",
    title: "Go to file…",
    section: "Files",
    keywords: ["quick open", "fuzzy", "search file", "ctrl+p"],
    shortcut: "ctrl+p",
    when: (ctx) => ctx.repoId !== null,
    run: () => emitUiEvent("files-quick-open"),
  },
  {
    id: "files.reveal-active",
    title: "Files: Reveal active file in tree",
    section: "Files",
    keywords: ["show", "locate", "scroll to"],
    when: (ctx) => ctx.repoId !== null,
    run: (ctx) => emitUiEvent("files-reveal-path", { repoId: ctx.repoId! }),
  },
  {
    id: "files.save",
    title: "Save file",
    section: "Files",
    keywords: ["write", "persist"],
    shortcut: "ctrl+s",
    when: (ctx) => ctx.repoId !== null,
    run: () => emitUiEvent("files-save"),
  },
  {
    // No default combo: the global ctrl+f belongs to the diff find. Users
    // can bind this from the keybind settings; popout editors keep their
    // in-editor Mod-f (no keybind engine there).
    id: "files.find",
    title: "Find in file…",
    section: "Files",
    keywords: ["search", "editor", "ctrl+f", "replace"],
    when: (ctx) => ctx.repoId !== null,
    run: () => emitUiEvent("files-find"),
  },
  {
    id: "files.markdown-view",
    title: "Markdown: cycle edit / split / preview",
    section: "Files",
    keywords: ["markdown", "preview", "render", "ctrl+shift+v"],
    shortcut: "ctrl+shift+v",
    when: (ctx) => ctx.repoId !== null,
    run: () => emitUiEvent("files-md-view"),
  },

  // -- AI (M13; registry-driven) ---------------------------------------------
  // Headless by design: runs present their output in the shared result
  // dialog (`ai-show-result`), so they work no matter which panel is open.
  ...(
    [
      {
        kind: "commit-message" as const,
        resultTitle: "Generated commit message",
        run: async (repoId: string) => {
          const outcome = await ai.generateCommitMessage(repoId);
          const m = outcome.message ?? { subject: outcome.result.text, body: "" };
          return m.body ? `${m.subject}\n\n${m.body}` : m.subject;
        },
      },
      {
        kind: "review-staged" as const,
        resultTitle: "Staged changes review",
        run: async (repoId: string) => (await ai.run("review-staged", { repoId })).result.text,
      },
    ] as const
  ).map(({ kind, resultTitle, run }): Command => {
    const def = aiFeatureDef(kind)!;
    return {
      id: `ai.${kind}`,
      title: `AI: ${def.title}`,
      section: "AI",
      keywords: def.keywords.split(" "),
      when: (ctx) =>
        ctx.repoId !== null &&
        ai.isEnabled() &&
        ai.isFeatureEnabled(kind) &&
        !ai.jobs.activeJob(ctx.repoId),
      run: async (ctx) => {
        try {
          const text = await run(ctx.repoId!);
          emitUiEvent("ai-show-result", { title: resultTitle, text });
        } catch (err) {
          toast(`AI ${def.title.toLowerCase()} failed: ${describeError(err)}`, { kind: "error" });
        }
      },
    };
  }),
  {
    // Headless like the mapped commands above, but it gathers its own
    // subject: the palette has no selected commit, so it explains the
    // current tip (first row of the first log page — the stream walks
    // from HEAD). Registry-driven per the M13 contract.
    id: "ai.explain-commit",
    get title() {
      return `AI: ${aiFeatureDef("explain-commit")!.title}`;
    },
    section: "AI",
    keywords: aiFeatureDef("explain-commit")!.keywords.split(" "),
    when: (ctx) =>
      ctx.repoId !== null &&
      ai.isEnabled() &&
      ai.isFeatureEnabled("explain-commit") &&
      !ai.jobs.activeJob(ctx.repoId),
    run: async (ctx) => {
      try {
        const head = await headCommit(ctx.repoId!);
        if (head === null) {
          toast("No commits to explain", { kind: "info" });
          return;
        }
        if (head.parents.length === 0) {
          toast("Root commit — nothing to diff against", { kind: "info" });
          return;
        }
        const files = await repoDiff(ctx.repoId!, { commit: head.parents[0] }, { commit: head.sha });
        // Log pages carry only the summary; the AI prompt gets the full body.
        const message = await commitMessage(ctx.repoId!, head.sha).catch(() => null);
        const outcome = await ai.run("explain-commit", {
          repoId: ctx.repoId!,
          sha: head.sha,
          description: message ?? head.summary,
          diff: budgetedDiffText(files),
        });
        emitUiEvent("ai-show-result", {
          title: `Commit ${head.sha.slice(0, 7)}`,
          text: outcome.text ?? outcome.result.text,
          meta: aiResultMeta(outcome.result),
        });
      } catch (err) {
        toast(`AI explain failed: ${describeError(err)}`, { kind: "error" });
      }
    },
  },
  {
    id: "ai.open-activity",
    title: "AI: Open activity (runs & usage)",
    section: "AI",
    keywords: ["activity", "history", "jobs", "usage", "tokens"],
    when: (ctx) => ctx.repoId !== null && ai.isEnabled(),
    run: (ctx) => emitUiEvent("ai-open-activity", { repoId: ctx.repoId ?? undefined }),
  },
  {
    id: "ai.settings",
    title: "AI: Settings",
    section: "AI",
    keywords: ["provider", "openrouter", "opencode", "model", "enable", "disable", "api key"],
    // Always visible: the path back in when AI itself is switched off.
    run: () => emitUiEvent("open-ai-settings"),
  },

  // -- App ------------------------------------------------------------------
  {
    // Own section ("Help") so the cheatsheet command groups visibly at the
    // end of the palette; the overlay itself is store-driven (openShortcuts)
    // because the registry must not statically import Svelte components.
    id: "help.shortcuts",
    title: "Keyboard shortcuts (cheatsheet)",
    section: "Help",
    keywords: ["keybindings", "hotkeys", "help", "?", "reference"],
    // Default combo shift+? (pressing ? produces event.key "?" with Shift
    // held — see DEFAULT_BINDINGS.help.shortcuts). The global keybind engine
    // routes this id back here; shift-only combos are ignored while typing,
    // so ? keeps typing its character in inputs.
    shortcut: "shift+?",
    run: () => openShortcuts(),
  },
  {
    id: "app.quick-switcher",
    title: "Toggle quick switcher",
    section: "App",
    keywords: ["repositories", "tabs", "cmd+shift+k"],
    shortcut: "ctrl+shift+k",
    run: () => toggleSwitcher(),
  },
  {
    id: "app.palette",
    title: "Toggle command palette",
    section: "App",
    keywords: ["commands", "shortcuts", "cmd+k"],
    shortcut: "ctrl+k",
    // Dispatched rather than imported: the palette store imports this
    // registry, and App.svelte owns the "toggle-command-palette" listener.
    // The typed bus (palette/events.ts) is pure types — no cycle.
    run: () => emitUiEvent("toggle-command-palette"),
  },
  {
    // Getter (not a static string) so the palette label always reflects the
    // live preference — sections are recomputed on open / per keystroke.
    id: "app.theme-toggle",
    get title() {
      return themeToggleTitle();
    },
    section: "App",
    keywords: ["appearance", "dark mode", "light mode", "scheme", "toggle"],
    run: () => runThemeToggle(),
  },
  {
    id: "app.theme-system",
    title: "Theme: follow system setting",
    section: "App",
    keywords: ["appearance", "auto", "match os", "scheme", "reset"],
    run: () => {
      setThemePreference("system");
      ok(`Theme follows the system (${currentScheme()})`);
    },
  },
  {
    id: "app.appearance",
    title: "Customize appearance…",
    section: "App",
    keywords: [
      "style",
      "base color",
      "theme",
      "chart",
      "font",
      "icons",
      "radius",
      "menu",
      "shadcn",
      "customizer",
    ],
    run: () => emitUiEvent("open-appearance"),
  },
  {
    id: "app.settings",
    title: "Open settings",
    section: "App",
    keywords: ["preferences", "options", "configuration", "hub", "dialog"],
    shortcut: "ctrl+comma",
    // Same routing as open-appearance: App.svelte owns the dialog; the
    // typed bus keeps the registry import-cycle-free.
    run: () => emitUiEvent("open-settings", {}),
  },
  ...(
    [
      ["general", "General", "preferences"],
      ["appearance", "Appearance", "theme style fonts"],
      ["repo", "Repository", "autofetch history pins"],
      ["git", "Git", "checkpoints commit template"],
      ["forge", "GitHub / Forge", "pull requests actions issues cadence"],
      ["editor", "Editor", "files editing view"],
      ["terminal", "Terminal", "shell font"],
      ["openwith", "Open With", "custom apps"],
      ["machines", "Machines", "hosts discovery network pairing machines"],
      ["ai", "AI", "provider model prompts"],
      ["updates", "Updates", "version upgrade"],
      ["keybinds", "Keyboard Shortcuts", "keybindings rebind hotkeys"],
      ["performance", "Performance", "host resources footer polls"],
      ["advanced", "Advanced", "experimental flags"],
    ] as const
  ).map(([section, label, words]): Command => ({
    id: `settings.section-${section}`,
    title: `Settings: ${label}`,
    section: "Settings",
    keywords: ["preferences", "options", "configuration", ...words.split(" ")],
    run: () => emitUiEvent("open-settings", { section }),
  })),
  {
    id: "app.open-updates",
    title: "Check for updates",
    section: "App",
    keywords: ["update", "upgrade", "version", "release"],
    // UpdateChip owns the popover (mounted in the tab strip / Overview
    // header); the event opens it wherever it is mounted.
    run: () => emitUiEvent("open-updates"),
  },
  {
    id: "app.add-device",
    title: "Add device…",
    section: "App",
    keywords: ["ssh", "remote", "device", "machine", "connect"],
    run: () => emitUiEvent("open-add-device"),
  },
  {
    id: "app.setup-host",
    title: "Set up a Host over SSH…",
    section: "App",
    keywords: ["host", "install", "ssh", "daemon", "remote access", "pair", "machine"],
    run: () => emitUiEvent("open-host-setup", {}),
  },
  {
    id: "app.show-quick-targets",
    title: "Show quick targets menu for this repository",
    section: "App",
    keywords: ["quick targets", "hosts", "devices", "menu", "footer", "hidden", "unhide", "mini"],
    when: (ctx) => ctx.root !== null,
    run: (ctx) => {
      appSettings.setQuickTargetHidden(ctx.root!, false);
      ok("Quick targets menu shown for this repository");
    },
  },
  {
    id: "app.keybinds-reset",
    title: "Reset keyboard shortcuts to defaults",
    section: "App",
    keywords: ["keybindings", "rebind", "overrides"],
    run: () => {
      resetBindings();
      ok("Keyboard shortcuts reset to defaults");
    },
  },
  {
    id: "app.about",
    title: "About mygitui",
    section: "App",
    keywords: ["version", "license", "info", "credits"],
    // The about-dialog host is plain TS (see aboutDialog.ts): the registry
    // stays free of static Svelte-component imports, like the theme calls.
    run: () => openAboutDialog(),
  },
];

// -- AI custom prompts (query-time registry merge) ---------------------------
// Each enabled custom prompt entry becomes a headless AI command, mirroring
// the mapped builtin entries above (result dialog + failure toast). Built

/** The headless run commands for the enabled custom prompt entries. */
function customPromptCommands(): Command[] {
  return customPrompts.enabled().map((entry): Command => ({
    id: `ai.custom.${entry.id}`,
    // Live getter: renames in AI settings apply without a reload.
    get title() {
      return `AI: ${customPrompts.get(entry.id)?.name ?? entry.name}`;
    },
    section: "AI",
    keywords: ["custom", "prompt", ...entry.name.split(/\s+/)],
    when: (ctx) =>
      ctx.repoId !== null &&
      ai.isEnabled() &&
      customPrompts.get(entry.id)?.enabled === true &&
      !ai.jobs.activeJob(ctx.repoId),
    run: async (ctx) => {
      // Resolve the entry LIVE: it may have been edited, disabled or
      // removed since the list rendered.
      const current = customPrompts.get(entry.id);
      if (current === undefined || !current.enabled) {
        toast("This custom prompt no longer exists", { kind: "info" });
        return;
      }
      try {
        const outcome = await ai.run(`custom.${current.id}`, {
          repoId: ctx.repoId!,
          customTemplate: current.template,
        });
        emitUiEvent("ai-show-result", {
          title: current.name,
          text: outcome.result.text,
          meta: aiResultMeta(outcome.result),
        });
      } catch (err) {
        toast(`AI ${current.name.toLowerCase()} failed: ${describeError(err)}`, {
          kind: "error",
        });
      }
    },
  }));
}

/** Max dynamic repository jumps in the `@` go-to list (recents tail). */
export const GOTO_REPOSITORY_CAP = 25;

/**
 * Dynamic go-to entries (query-time, like custom prompts): one per open
 * tab, then favorites + recents not already open. Tagged `goto` so they
 * surface only under `@` (plus panel jumps). Titles carry the root path
 * in keywords so `@ alpha` / `@ repos/alpha` find the repository.
 */
function gotoCommands(): Command[] {
  const commands: Command[] = [];
  const openRoots = new Set<string>();
  for (const tab of tabStore.tabs) {
    openRoots.add(tab.root.toLowerCase());
    commands.push({
      id: `goto.tab.${tab.id}`,
      title: `Tab: ${tab.name}`,
      section: "Go to",
      goto: true,
      keywords: ["tab", "switch", "repository", tab.root],
      run: () => {
        tabStore.setActive(tab.id);
      },
    });
  }
  let repositories = 0;
  const pushRepository = (root: string): void => {
    if (repositories >= GOTO_REPOSITORY_CAP) return;
    const key = root.toLowerCase();
    if (openRoots.has(key)) return;
    openRoots.add(key);
    repositories += 1;
    const name = root.split(/[\\/]/).filter(Boolean).pop() ?? root;
    commands.push({
      id: `goto.repo.${repositories}`,
      title: `Repository: ${name}`,
      section: "Go to",
      goto: true,
      keywords: ["repository", "open", "recent", "favorite", root],
      run: async () => {
        await openTab(root);
      },
    });
  };
  for (const favorite of favoriteRepos.favorites) pushRepository(favorite);
  for (const recent of recentRepos.list()) pushRepository(recent.path);
  return commands;
}

/**
 * The full command list: the static builtin registry plus the custom
 * prompt library's run commands and the dynamic go-to entries
 * (query-time — tabs/recents/favorites/prompts added, renamed or
 * removed appear without a reload).
 */
export function allCommands(): Command[] {
  return [...COMMANDS, ...customPromptCommands(), ...gotoCommands()];
}

// ---------------------------------------------------------------------------
// Registry queries
// ---------------------------------------------------------------------------

/** The context for the active tab right now. */
export function activeCtx(): CommandCtx {
  const active = tabStore.active;
  return active === null
    ? { repoId: null, root: null }
    : { repoId: active.id, root: active.root };
}

/** Commands whose `when` passes for `ctx` (registry order). */
export function visibleCommands(
  commands: readonly Command[],
  ctx: CommandCtx,
): Command[] {
  return commands.filter((command) => command.when?.(ctx) ?? true);
}

/** Command by id, or `undefined`. */
export function commandById(
  commands: readonly Command[],
  id: string,
): Command | undefined {
  return commands.find((command) => command.id === id);
}

/**
 * Runs a command by id against the current active-tab context: no-op (with
 * an info toast) for unknown ids. Errors propagate to the caller.
 */
export async function runCommandById(
  commands: readonly Command[],
  id: string,
): Promise<void> {
  const command = commandById(commands, id);
  if (command === undefined) return;
  await command.run(activeCtx());
}

