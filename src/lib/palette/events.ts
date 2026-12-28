/**
 * Typed document-level event bus (M9 F1) — the contract between palette
 * commands, context menus, and the owning panels.
 *
 * Palette commands and context-menu actions dispatch here; panels subscribe
 * with {@link onUiEvent} in `$effect`s. Everything is a DOM CustomEvent on
 * `document` (so popout windows keep their own bus) with typed payloads.
 *
 * Pure data + thin DOM wrappers, unit-testable like the rest of `palette/`.
 */

/** All bus event names with their payload types. */
export interface UiEventMap {
  /**
   * Focus a panel stack tab: `{ panel, repoId, tab? }` — `tab` optionally
   * selects a sub-tab inside the target panel (E2: `panel: "forge"` +
   * `tab: "actions"` lands on the runs list from a run view's breadcrumb).
   */
  "focus-panel": { panel: string; repoId: string | null; tab?: string };
  /** Focus the history filter input. */
  "history-focus-filter": undefined;
  /** Clear the history filter. */
  "history-clear-filter": undefined;
  /** Restart the history stream. */
  "history-refresh": undefined;
  /** Toggle the blame view. */
  "history-toggle-blame": undefined;
  /**
   * Open the interactive rebase planner for the selected commit:
   * `{ repoId }` — only the owning HistoryView handles it.
   */
  "history-interactive-rebase": { repoId: string };
  /**
   * Select a commit in history: `{ sha, repoId?, toastOnMiss? }` — the
   * handler selects + scrolls once the commit reaches the loaded log
   * (parking the request while the stream may still deliver it). When
   * `toastOnMiss` is set and the stream exhausts without the commit, the
   * panel toasts kind "info" instead of failing silently ("Show in History"
   * from BranchPanel/StashPanel uses this).
   */
  "history-select-commit": { sha: string; repoId?: string; toastOnMiss?: boolean };
  /**
   * Open the history commit context menu from the graph canvas:
   * `{ sha, clientX, clientY }` — emitted by GraphCanvas on a right-click
   * that hit-tests to a commit row; HistoryView (which owns the commit
   * menu actions) opens its usual commit menu at that position.
   */
  "graph-open-context-menu": { sha: string; clientX: number; clientY: number };
  /** Toggle split/unified diff mode. */
  "diff-toggle-mode": undefined;
  /** Toggle diff line wrapping (persisted; every mounted viewer flips). */
  "diff-toggle-wrap": undefined;
  /**
   * Open the diff viewer's find bar (Ctrl/Cmd+F; every mounted viewer
   * opens its own — the focused tab's is the one the user sees).
   */
  "diff-find": undefined;
  /** Jump to the next hunk-header row in every mounted diff viewer. */
  "diff-next-hunk": undefined;
  /** Jump to the previous hunk-header row in every mounted diff viewer. */
  "diff-prev-hunk": undefined;
  /** Jump to the next file-header row in every mounted diff viewer. */
  "diff-next-file": undefined;
  /** Jump to the previous file-header row in every mounted diff viewer. */
  "diff-prev-file": undefined;
  /** Scroll every mounted diff viewer back to its first change. */
  "diff-first-change": undefined;
  /**
   * The ignore-whitespace diff query preference flipped: `{ ignore }`.
   * Emitted by the diff toolbar toggle; streaming parents re-run their
   * diff fetches so the backend strips ws-only deltas. Kept for compat;
   * the generalized `diff-prefs-changed` (tasks 1.8/1.9) supersedes it for
   * the whitespace-mode and context-lines prefs.
   */
  "diff-ignore-ws-changed": { ignore: boolean };
  /**
   * A backend-affecting diff preference changed (whitespace mode or hunk
   * context lines, tasks 1.8/1.9): `{ wsMode, contextLines }`. Emitted by
   * the diff toolbar controls; streaming parents (RepoView) re-run their
   * diff query so the backend rebuilds hunks with the new options.
   * CommitDetail/PopoutDiff instead read `diffPrefs` reactively in their
   * streaming effects and need no bus hop.
   */
  "diff-prefs-changed": { wsMode: string; contextLines: number };
  /**
   * Open the history panel's jump-to-SHA input (SHA / short SHA / branch
   * / tag); every mounted HistoryView shows its own inline input.
   */
  "history-jump-to-sha": undefined;
  /** Open the conflict editor (optionally for one repo's tab). */
  "open-conflicts": { repoId?: string };
  /** Open the status bar's op-log overlay for a repo (recovery "show output"). */
  "op-log-open": { repoId: string };
  /** Re-scan merge conflicts. */
  "conflicts-recheck": undefined;
  /** Focus the branch-create form. */
  "branches-focus-create": undefined;
  /** Focus the branch switch/search affordance. */
  "branches-focus-switch": undefined;
  /** Open the merged-branch cleanup wizard (BranchPanel). */
  "branches-cleanup": undefined;
  /**
   * Open the header branch switcher popover: `{ repoId?, mode? }` — the
   * switcher ignores events carrying another repo's id; `mode: "create"`
   * opens like a plain switch (the search input doubles as the create
   * field, so it is already focused for typing).
   */
  "branch-switcher-open": { repoId?: string; mode?: "switch" | "create" };
  /** Open the bisect start form (BisectBanner). */
  "bisect-open-start": undefined;
  /** Open file history for a path: `{ path, repoId? }`. */
  "open-file-history": { path: string; repoId?: string };
  /** Request a commit action from anywhere: `{ sha, action }`. */
  "commit-action": {
    sha: string;
    action: "cherry-pick" | "revert" | "bookmark" | "checkout";
  };
  /** Open the AI settings dialog (M12 AiHealthChip / anywhere). */
  "open-ai-settings": undefined;
  /** Open the appearance customizer (App owns the dialog). */
  "open-appearance": undefined;
  /**
   * Open the settings hub (App owns the dialog), optionally landing on a
   * section (`general` | `appearance` | `repo` | `git` | `forge` |
   * `editor` | `terminal` | `openwith` | `machines` | `ai` | `updates` |
   * `keybinds` | `performance` | `advanced` — the SettingsDialog `SectionId` union,
   * kept a plain string here so this types-only module stays cycle-free).
   */
  "open-settings": { section?: string };
  /** Open the Add-device dialog (App owns it; palette command). */
  "open-add-device": undefined;
  /**
   * Open the edit dialog of a registered SSH machine (App owns it):
   * `deviceId` names the machine. Emitted by the phone's machine detail,
   * which has no inline edit form.
   */
  "open-edit-device": { deviceId: string };
  /**
   * Ask to delete a registered SSH machine (App owns the confirmation
   * dialog): `deviceId` names it.
   */
  "remove-device": { deviceId: string };
  /**
   * Show the Machine files screen (ADR 0011). The desktop shell has a
   * title-bar toggle for it; screens without one (the phone shell) emit
   * this instead.
   */
  "open-machine-files": undefined;
  /**
   * Open the remote Host setup wizard (App owns it): `deviceId` names
   * the SSH Device to set up; without it the wizard asks first.
   */
  "open-host-setup": { deviceId?: string };
  /**
   * Focus the commit message box: the Status panel's CommitBar moves the
   * caret into its textarea (and the palette first focuses the panel).
   */
  "commit-focus": undefined;
  /** M12: open the accent-seed picker (App owns the dialog). */
  "open-seed-dialog": undefined;
  /** Open the clone-repository dialog (App owns the dialog; palette command). */
  "open-clone-dialog": undefined;
  /**
   * Toggle the command palette. Dispatched by `commands.ts` rather than
   * importing the palette store directly (the store imports the registry —
   * importing back would cycle); this map is types-only, so routing the
   * event through here stays cycle-free. App owns the listener.
   */
  "toggle-command-palette": undefined;
  /**
   * Open the software-update popover (UpdateChip owns it; the "update
   * available" toast's View action routes here).
   */
  "open-updates": undefined;
  /**
   * Ask the mounted RepoView's AI bridge to generate a PR title/body
   * (CreatePrDialog prefill): `{ repoId, commits, template }` — up to 10
   * recent commit summaries as context (may be empty) plus the repo's
   * pull-request template when one exists (the answer should follow it).
   */
  "ai-generate-pr": {
    repoId: string;
    commits: { sha: string; summary: string }[];
    template?: string | null;
  };
  /** AI bridge answer: the generated PR title + body. */
  "ai-pr-result": { subject: string; body: string };
  /** AI bridge failure: human-readable reason (dialog clears its wait). */
  "ai-pr-error": { message: string };
  /**
   * Present a finished AI result in the shared result dialog (M13; App
   * owns the dialog). Palette-initiated AI runs route their output here —
   * headless by design, so the result surfaces no matter which panel is
   * open.
   */
  "ai-show-result": { title: string; text: string; meta?: string };
  /**
   * Open the floating assistant on its Activity tab, bound to the clicked
   * job's repo with that record highlighted (M13; the floating host owns
   * the panel). Emitted by the status bar's AI job rows; both fields are
   * optional for legacy emitters (falls back to the current context repo).
   */
  "ai-open-activity": { repoId?: string; jobId?: string };
  /**
   * Toggle the floating assistant (palette command + `Ctrl+Alt+A`).
   * The floating host resolves the target repo; no-op without one.
   */
  "assistant-toggle": undefined;
  /**
   * A `mygitui://pair?…` payload arrived by deep link (Android QR
   * scan / cold start, Milestone 5). The Hosts panel prefills its
   * pairing payload field; validation happens on use.
   */
  "host-pair-payload": { url: string };
  /**
   * Open the recent-operations popover for a repo (the status bar owns the
   * popover + its anchor; emitted by the quick-targets dialog's
   * last-operation footer, the adapted mini-mode history click-through).
   */
  "op-history-open": { repoId: string };
  /**
   * Open a GitHub Actions run in the main editor:
   * `{ repoId, runId }`. Emitted by the forge sidebar's Actions tab.
   */
  "workflow-run-open": { repoId: string; runId: number };
  /**
   * Open a custom action run in the main editor:
   * `{ repoId, runId }` (run ids are backend strings like `act-1f`).
   * Emitted by the actions panel when a run starts or is selected.
   */
  "action-run-open": { repoId: string; runId: string };
  /** Open the repository's Issues center, optionally targeting an issue/comment. */
  "issues-open": {
    repoId: string;
    issueNumber?: number;
    commentId?: number;
    requestNonce?: number;
  };
  /**
   * Open a workdir file in the file workspace: `{ repoId, path }`
   * (workdir-relative, forward slashes). Emitted by the Files panel tree,
   * quick-open, diff "Edit" cross-links, and search results; RepoView owns
   * the handler. Optional `line` (1-based) + `column`/`length` (0-based
   * UTF-16 within the line) reveal a match once the editor is ready.
   */
  "files-open-path": {
    repoId: string;
    path: string;
    line?: number;
    column?: number;
    length?: number;
  };
  /**
   * Reveal + highlight a path in the Files tree: `{ repoId, path? }` —
   * `path` omitted reveals the panel's own active file. Emitted by the
   * palette command and status context menus.
   */
  "files-reveal-path": { repoId: string; path?: string };
  /**
   * Open the FILES panel's filter input: Ctrl/Cmd+F routed by focus from
   * the `diff.find` command (see the comment there). Only the panel whose
   * tree holds focus reacts.
   */
  "files-filter": undefined;
  /**
   * Open the STATUS panel's filter input: Ctrl/Cmd+F routed by focus from
   * the `diff.find` command (same grammar as `files-filter`). Only the
   * panel whose tree holds focus reacts.
   */
  "status-filter": undefined;
  /**
   * Focus the HISTORY panel's search input: Ctrl/Cmd+F routed by focus
   * from the `diff.find` command (same grammar as `files-filter` /
   * `status-filter`, Workstream D §8.4). Only the panel whose list holds
   * focus reacts.
   */
  "history-filter": undefined;
  /** Open the quick-open dialog (fuzzy file finder, Ctrl+P). */
  "files-quick-open": undefined;
  /**
   * Focus the SEARCH panel's search input: Ctrl/Cmd+F routed by focus from
   * the `diff.find` command (same grammar as `files-filter`). Only the
   * panel holding focus reacts.
   */
  "search-focus": undefined;
  /** Save the active file in the file workspace (Ctrl+S / palette). */
  "files-save": undefined;
  /**
   * Open the CodeMirror search panel on the active editor (palette). The
   * global `ctrl+f` is owned by the diff find (`diff.find`), so the main
   * window's editor search is palette-routed; popouts (no keybind engine)
   * keep the in-editor Mod-f binding.
   */
  "files-find": undefined;
  /**
   * Cycle the markdown preview layout (edit → split → preview) for the
   * active file (Ctrl+Shift+V / palette; no-op when it isn't markdown).
   */
  "files-md-view": undefined;
  /**
   * Open the working-copy diff for a workdir path: `{ repoId, path }`
   * (Files tree context menu + workspace "Diff" cross-link; the handler
   * no-ops when the path has no working-copy changes).
   */
  "files-open-diff": { repoId: string; path: string };
  /**
   * A Machine-files pane action (ADR 0011): palette commands and the
   * keybind capture's F5 preempt dispatch these; the active machine
   * pane answers (rename/preview/edit/copy-to-other/move-to-other/
   * new-folder/delete).
   */
  "machine-pane-action": { action: MachinePaneActionName };
}

/** Machine-files pane action names (see `machine-pane-action`). */
export type MachinePaneActionName =
  | "rename"
  | "preview"
  | "edit"
  | "copy-to-other"
  | "move-to-other"
  | "new-folder"
  | "delete";

export type UiEventName = keyof UiEventMap;

/** Dispatch a typed UI event on `document`. */
export function emitUiEvent<K extends UiEventName>(
  name: K,
  ...detail: UiEventMap[K] extends undefined ? [] : [UiEventMap[K]]
): void {
  document.dispatchEvent(new CustomEvent(name, { detail: detail[0] }));
}

/** Subscribe to a typed UI event; returns the unlisten function. */
export function onUiEvent<K extends UiEventName>(
  name: K,
  cb: (detail: UiEventMap[K]) => void,
): () => void {
  const handler = (event: Event): void => {
    cb((event as CustomEvent<UiEventMap[K]>).detail);
  };
  document.addEventListener(name, handler);
  return () => document.removeEventListener(name, handler);
}
