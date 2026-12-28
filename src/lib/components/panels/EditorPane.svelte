<script lang="ts">
  /**
   * EditorPane — the workspace's center column (VSCode-style editor area).
   *
   * Renders exactly one of:
   * - a custom action run (`ActionRunView`: command, live output, popout),
   * - a GitHub Actions run (`WorkflowRunView`: status, jobs, live logs),
   * - a commit's detail (`CommitDetail`: metadata, changed files, diff),
   * - compare results (`CommitDetail` in compare mode — no commit info),
   * - a working-copy file's diff (`DiffViewer`, with scope-correct hunk
   *   actions: unstaged hunks stage/discard, staged hunks unstage),
   * - the file workspace (`FileWorkspace`: open workdir files as tabs —
   *   viewer/editor via CodeMirror, image/binary previews),
   * - an empty invitation to pick something in the sidebars.
   *
   * Selection state lives in `RepoView` (the layout panel is a normal tree
   * leaf, so this component must be stateless across re-parenting): the
   * sidebar history list reports the commit, the changes list reports the
   * file, and both funnel through here.
   */
  import type { CommitInfo, FileDiff, RepoStatus, StatusEntry } from "$lib/ipc/types";
  import type { CompareResult } from "$lib/components/panels/compare";
  import type { HistoryCommitActions } from "$lib/components/panels/historySidebar";
  import type {
    OpenFileInfo,
    WorkspaceCapture,
  } from "$lib/components/files/FileWorkspace.svelte";
  import type { RevealRequest } from "$lib/components/files/reveal";
  import { diffHunkActions, diffScopeSides, type DiffScope } from "$lib/components/panels/statusModel";
  import {
    fileForDiffTab,
    pinnedDiffSides,
    type DiffTab,
    type PinnedDiff,
  } from "$lib/components/panels/diffTabs";
  import { shortSha } from "$lib/components/panels/panelModel";
  import { createImageLoader } from "$lib/components/diff/imageLoad";
  import { createTextLoader } from "$lib/components/diff/textLoad";
  import { repoDiffSources } from "$lib/preview/sources";
  import { worktreeOpenAction } from "$lib/preview/actions";
  import Icon from "$lib/components/icons/Icon.svelte";
  import EmptyState from "../layout/EmptyState.svelte";
  import UnifiedTabStrip from "$lib/components/layout/UnifiedTabStrip.svelte";
  import OverflowMenu from "$lib/components/layout/OverflowMenu.svelte";
  import EditorEmptyOverview from "$lib/components/panels/EditorEmptyOverview.svelte";
  import { Button } from "$lib/components/ui/button/index.js";
  import * as DropdownMenu from "$lib/components/ui/dropdown-menu/index.js";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import { Spinner } from "$lib/components/ui/spinner/index.js";
  import { appIcon } from "$lib/components/icons/library.svelte";

  const iconPrev = $derived(appIcon("arrow-upward")!);
  const iconNext = $derived(appIcon("arrow-downward")!);
  const iconClose = $derived(appIcon("close")!);
  const iconRetry = $derived(appIcon("refresh")!);

  // The lazy views must keep the *same* promise across updates: `{#await
  // import(...)}` would hand Svelte a fresh promise on every parent update,
  // re-entering the pending branch and remounting the view (losing dirty
  // editor buffers, log scroll, etc.).
  let fileWorkspaceImport: Promise<typeof import("$lib/components/files/FileWorkspace.svelte")> | null =
    null;
  let actionRunImport: Promise<typeof import("$lib/components/actions/ActionRunView.svelte")> | null =
    null;
  let workflowRunImport: Promise<typeof import("$lib/components/forge/WorkflowRunView.svelte")> | null =
    null;
  let issuesCenterImport: Promise<typeof import("$lib/components/issues/IssuesCenter.svelte")> | null =
    null;
  // DiffViewer + CommitDetail load on first render of their branch (the
  // cached-promise pattern above): statically importing them pulled
  // ~150 KiB into every RepoView chunk even for clean repos that only
  // ever show the empty editor.
  let commitDetailImport: Promise<typeof import("$lib/components/panels/CommitDetail.svelte")> | null =
    null;
  let diffViewerImport: Promise<typeof import("$lib/components/diff/DiffViewer.svelte")> | null =
    null;
  function loadCommitDetail() {
    return (commitDetailImport ??= import("$lib/components/panels/CommitDetail.svelte"));
  }
  function loadDiffViewer() {
    return (diffViewerImport ??= import("$lib/components/diff/DiffViewer.svelte"));
  }
  function loadFileWorkspace() {
    return (fileWorkspaceImport ??= import("$lib/components/files/FileWorkspace.svelte"));
  }
  function loadActionRun() {
    return (actionRunImport ??= import("$lib/components/actions/ActionRunView.svelte"));
  }
  function loadWorkflowRun() {
    return (workflowRunImport ??= import("$lib/components/forge/WorkflowRunView.svelte"));
  }
  function loadIssuesCenter() {
    return (issuesCenterImport ??= import("$lib/components/issues/IssuesCenter.svelte"));
  }

  /** CommitDetail instance in commit/compare mode (palette blame toggle). */
  let commitDetailRef = $state<{ toggleBlameFirstFile?: () => boolean } | null>(null);

  /**
   * Palette `history-toggle-blame`: toggle blame on the open commit detail
   * (sidebar layout renders the detail here, not inside HistoryView).
   */
  export function toggleBlameFirstFile(): boolean {
    return commitDetailRef?.toggleBlameFirstFile?.() ?? false;
  }

  let {
    repoId,
    root = "",
    repoName = "",
    commit = null,
    compare = null,
    entry = null,
    diffTabs = [],
    status = null,
    diffFiles = [],
    diffLoading = false,
    diffError = null,
    diffScope = "unstaged",
    diffPinned = null,
    historyActions = null,
    workflowRunId = null,
    actionRunId = null,
    issuesRepoId = null,
    issuesRoot = "",
    issueNumber = null,
    commentId = undefined,
    requestNonce = undefined,
    onSelectIssue = undefined,
    onBackIssues = undefined,
    onCloseIssues = undefined,
    entryIndex = null,
    entryCount = 0,
    files = null,
    onClose = undefined,
    onActivateDiffTab = undefined,
    onCloseDiffTab = undefined,
    onCloseCompare = undefined,
    onCloseWorkflowRun = undefined,
    onCloseActionRun = undefined,
    onSelectParent = undefined,
    onPopoutCommit = undefined,
    onPopoutDiff = undefined,
    onPopoutWorkflowRun = undefined,
    onPopoutActionRun = undefined,
    onMutated = undefined,
    onPrevFile = undefined,
    onNextFile = undefined,
    onStageEntry = undefined,
    stageBusy = false,
    onRetryDiff = undefined,
    onDiscardEntry = undefined,
    onEditEntry = undefined,
    onActivateFile = undefined,
    onCloseFile = undefined,
    onOpenDiffFile = undefined,
    onOpenFirstChange = undefined,
    onBrowseHistory = undefined,
    onScopeChange = undefined,
    filesSeed = null,
    reveal = null,
    onRevealHandled = undefined,
    onFileScroll = undefined,
    attachWorkspace = undefined,
    diffInitialScroll = null,
    diffInitialRow = null,
    onDiffScroll = undefined,
  }: {
    repoId: string;
    /** Worktree root (bookmark persistence); empty in popouts. */
    root?: string;
    /** Submodule or repository display name (shown in diff header). */
    repoName?: string;
    /** Selected commit (history sidebar). */
    commit?: CommitInfo | null;
    /** CompareBar result (history sidebar). */
    compare?: CompareResult | null;
    /** Working-copy change selected in the status sidebar. */
    entry?: StatusEntry | null;
    /**
     * Open working-copy diffs (multi-diff tab model). Empty or a single
     * tab renders the plain header; two or more add the tab strip above
     * it (modeled on the file workspace's).
     */
    diffTabs?: DiffTab[];
    /** Latest repo status (welcome summary when nothing is open). */
    status?: RepoStatus | null;
    /** Streamed diff for `entry`. */
    diffFiles?: FileDiff[];
    diffLoading?: boolean;
    /**
     * Failure message from the last diff load (null = none): renders a
     * distinct error empty state with Retry instead of the "No changes"
     * state, which would read as if the file had no diff.
     */
    diffError?: string | null;
    /**
     * Which working-copy comparison the streamed diff shows (VSCode
     * semantics): `staged` = HEAD→index, `unstaged` = index→worktree.
     * Decides the hunk actions and the empty-state wording.
     */
    diffScope?: DiffScope;
    /**
     * The ACTIVE diff tab's committed view (`diffTabs[i].pinned`): the
     * shown diff is `parent → commit` for a file committed while open.
     * Loaders follow those sides; working-copy actions are withheld.
     */
    diffPinned?: PinnedDiff | null;
    /** Multi-selection action toolbar state from the history sidebar. */
    historyActions?: HistoryCommitActions | null;
    /** Custom action run taking over the editor. */
    actionRunId?: string | null;
    /** GitHub Actions run taking over the editor. */
    workflowRunId?: number | null;
    /** Owning repository for the Issues center (never a diff/submodule target). */
    issuesRepoId?: string | null;
    issuesRoot?: string;
    issueNumber?: number | null;
    commentId?: number | string;
    requestNonce?: number;
    onSelectIssue?: (issueNumber: number) => void;
    onBackIssues?: () => void;
    onCloseIssues?: () => void;
    /** 0-based position of `entry` in the changed-file list (null = n/a). */
    entryIndex?: number | null;
    /** Total changed files (drives prev/next navigation availability). */
    entryCount?: number;
    /**
     * File workspace state (open workdir files): renders the tabbed
     * viewer/editor instead of the diff/commit views when set.
     */
    files?: {
      repoId: string;
      root: string;
      openFiles: OpenFileInfo[];
      active: string | null;
      /** Whether the workspace owns the center pane right now. */
      visible: boolean;
    } | null;
    /** Clears the editor (closes the current commit/diff). */
    onClose?: () => void;
    /** Activates (focuses) an open diff tab. */
    onActivateDiffTab?: (path: string) => void;
    /** Closes one open diff tab (the owner neighbor-activates the rest). */
    onCloseDiffTab?: (path: string) => void;
    onCloseCompare?: () => void;
    /** Closes the GitHub Actions run view. */
    onCloseWorkflowRun?: () => void;
    /** Closes the custom action run view. */
    onCloseActionRun?: () => void;
    onSelectParent?: (sha: string) => void;
    onPopoutCommit?: () => void;
    onPopoutDiff?: () => void;
    /** Opens the run view in its own window. */
    onPopoutWorkflowRun?: () => void;
    /** Opens the action run log in its own window. */
    onPopoutActionRun?: () => void;
    /** Called after a hunk stage/unstage/discard mutated the repo. */
    onMutated?: () => void;
    /** Steps to the previous changed file (wraps around). */
    onPrevFile?: () => void;
    /** Steps to the next changed file (wraps around). */
    onNextFile?: () => void;
    /** Stages (unstage=false) or unstages the open file. */
    onStageEntry?: (unstage: boolean) => void;
    /** True while that stage/unstage IPC is in flight (buttons disable). */
    stageBusy?: boolean;
    /** Re-runs the working-copy diff load after a failure. */
    onRetryDiff?: () => void;
    /** Asks the owner to confirm discarding the open file's changes. */
    onDiscardEntry?: () => void;
    /** Opens the shown file in the file workspace (editor mode). */
    onEditEntry?: () => void;
    /** Activates (focuses) an open file tab. */
    onActivateFile?: (path: string) => void;
    /** Closes an open file tab (after any save guard). */
    onCloseFile?: (path: string) => void;
    /** Opens the working-copy diff for a file from the workspace. */
    onOpenDiffFile?: (path: string) => void;
    /** Welcome state: opens the first changed file. */
    onOpenFirstChange?: () => void;
    /** Welcome state: reveals the history sidebar. */
    onBrowseHistory?: () => void;
    /** Re-opens the working-copy diff at the other scope (staged ↔ unstaged). */
    onScopeChange?: (scope: DiffScope) => void;
    /**
     * Workspace-session restore seed for the file workspace: dirty-buffer
     * doc text + saved scroll positions per `file:<path>` key, consumed by
     * the editors the restore mounts (null = plain open, behave as always).
     */
    filesSeed?: {
      docs: Record<string, string>;
      scrolls: Record<string, number>;
    } | null;
    /** Search-result reveal targeting a file in the file workspace. */
    reveal?: RevealRequest | null;
    onRevealHandled?: (nonce: number) => void;
    /** Scroll capture from an open file's editor (per-path, px). */
    onFileScroll?: (path: string, scrollTop: number) => void;
    /** Attaches the file workspace's capture API (dirty docs at switch time). */
    attachWorkspace?: (api: WorkspaceCapture | null) => void;
    /** Scroll the next-mounted working-copy diff restores (null = top). */
    diffInitialScroll?: number | null;
    /** Saved first-visible-row seed (row restore beats px drift; null = top). */
    diffInitialRow?: number | null;
    /** Scroll capture from the open working-copy diff (px). */
    onDiffScroll?: (scrollTop: number, firstVisibleRow: number) => void;
  } = $props();


  /**
   * Hunk actions mirror the shown scope (see {@link diffHunkActions}): the
   * staged view's hunks are HEAD→index, so they *unstage*; the unstaged
   * view's hunks are index→worktree, so they stage — and only there does
   * hunk discard exist (the backend's discard engine reads index→workdir
   * hunks). Replaces the old `diffHunkable` gate, which approximated the
   * unstaged view with head→worktree and only coincided when nothing was
   * staged.
   */
  const hunkActions = $derived(
    entry && !diffPinned
      ? diffHunkActions(entry, diffScope)
      : { staging: undefined, discard: false },
  );

  /**
   * The sides the shown diff was streamed for: the scope's working-copy
   * pair, or the committed view's `parent → commit`. Every loader below
   * keys off this one derived (identity stable across stream pages).
   */
  const diffSides = $derived.by(() =>
    diffPinned ? pinnedDiffSides(diffPinned) : diffScopeSides(diffScope),
  );

  /**
   * Image-diff URL loader for the working-copy diff, keyed by repo +
   * scope: `$derived` keeps the identity stable across stream pages (a
   * fresh closure per render would reload every image on each page).
   */
  const imageLoader = $derived.by(() => {
    const { oldSide, newSide } = diffSides;
    return createImageLoader(repoId, { old: oldSide, new: newSide });
  });

  const textLoader = $derived.by(() => {
    const { oldSide, newSide } = diffSides;
    return createTextLoader(repoId, { old: oldSide, new: newSide });
  });

  /** ADR 0020 preview sources for the working-copy diff's media bodies. */
  const previewSources = $derived.by(() => {
    const { oldSide, newSide } = diffSides;
    return repoDiffSources(repoId, { old: oldSide, new: newSide });
  });

  /** "Open with system app" for the worktree side, desktop-local lanes only. */
  function openWithFor(file: FileDiff, side: "old" | "new"): (() => void) | null {
    const { newSide } = diffSides;
    return worktreeOpenAction({
      root,
      repoId,
      path: file.path,
      isWorktreeSide: side === "new" && newSide === "worktree",
    });
  }

  /**
   * The scope the empty state can offer instead (`null` when the shown side
   * is the only one with content): an empty diff means the file's change
   * lives entirely on the other side of the index, so the state points
   * there — one clear next action, not a dead end.
   */
  const emptyStateScope = $derived.by<DiffScope | null>(() => {
    if (!entry || diffPinned) return null;
    const other: DiffScope = diffScope === "staged" ? "unstaged" : "staged";
    const otherSideHasChanges =
      other === "staged"
        ? entry.index !== "unmodified"
        : entry.worktree !== "unmodified";
    return otherSideHasChanges ? other : null;
  });

  /**
   * The streamed files the ACTIVE diff tab shows — one diff visible at a
   * time; the stream covers every open path and each tab filters out its
   * own FileDiff list.
   */
  const activeDiffFiles = $derived(
    entry ? fileForDiffTab(diffFiles, entry.path) : [],
  );

  function basename(path: string): string {
    const idx = path.lastIndexOf("/");
    return idx === -1 ? path : path.slice(idx + 1);
  }

  /** Strip items for the multi-diff tab strip (UnifiedTabStrip, §5.7). */
  const diffStripTabs = $derived(
    diffTabs.map((tab) => ({
      id: tab.entry.path,
      label: basename(tab.entry.path),
      scope: tab.scope,
      pinned: tab.pinned ?? null,
      /** Strip caption: the comparison the tab shows. */
      caption: tab.pinned
        ? `Committed ${shortSha(tab.pinned.commit)}`
        : tab.scope === "staged"
          ? "Staged changes"
          : "Unstaged changes",
    })),
  );

  /** Closes only the currently shown diff tab when multi-diff tab handling
   *  is wired, falling back to `onClose` when single-diff/popout. */
  function closeActiveDiff(): void {
    if (entry && onCloseDiffTab) {
      onCloseDiffTab(entry.path);
      return;
    }
    onClose?.();
  }
</script>

<div
  class="editor flex h-full min-h-0 min-w-0 flex-col bg-card [&>*]:min-h-0 [&>*]:flex-1"
  aria-label="Editor"
>
  {#if files}
    <!-- Kept mounted while another center view is shown: unmounting the
         workspace would discard dirty CodeMirror buffers and undo history. -->
    <div class="min-h-0 min-w-0 flex-1" class:hidden={!files.visible}>
      {#await loadFileWorkspace()}
        <p
          class="estate estate-loading m-auto inline-flex items-center gap-ui-4 text-ui-base text-muted-foreground"
          role="status"
        >
          <Spinner class="size-4" role="presentation" aria-hidden="true" />
          Loading workspace…
        </p>
      {:then FileWorkspaceModule}
        <FileWorkspaceModule.default
          repoId={files.repoId}
          root={files.root}
          openFiles={files.openFiles}
          active={files.active}
          visible={files.visible}
          initialDocs={filesSeed?.docs ?? null}
          initialScrolls={filesSeed?.scrolls ?? null}
          onScroll={(path, top) => onFileScroll?.(path, top)}
          attach={attachWorkspace}
          onActivate={(path) => onActivateFile?.(path)}
          onClose={(path) => onCloseFile?.(path)}
          onMutated={onMutated}
          onOpenDiff={(path) => onOpenDiffFile?.(path)}
          {reveal}
          {onRevealHandled}
        />
      {:catch err}
        <p class="estate m-auto text-ui-base text-muted-foreground" role="alert">Failed to load the file workspace: {String(err)}</p>
      {/await}
    </div>
  {/if}
  {#if !(files?.visible)}
  {#if actionRunId !== null}
    {#await loadActionRun()}
      <p
        class="estate estate-loading m-auto inline-flex items-center gap-ui-4 text-ui-base text-muted-foreground"
        role="status"
      >
        <Spinner class="size-4" role="presentation" aria-hidden="true" />
        Loading action run…
      </p>
    {:then ActionRunViewModule}
      <ActionRunViewModule.default
        {repoId}
        runId={actionRunId}
        onClose={onCloseActionRun}
        onPopout={onPopoutActionRun}
      />
    {/await}
  {:else if workflowRunId !== null}
    {#await loadWorkflowRun()}
      <p
        class="estate estate-loading m-auto inline-flex items-center gap-ui-4 text-ui-base text-muted-foreground"
        role="status"
      >
        <Spinner class="size-4" role="presentation" aria-hidden="true" />
        Loading run…
      </p>
    {:then WorkflowRunViewModule}
      <WorkflowRunViewModule.default
        {repoId}
        runId={workflowRunId}
        onClose={onCloseWorkflowRun}
        onPopout={onPopoutWorkflowRun}
      />
    {/await}
  {:else if issuesRepoId !== null}
    {#key `${issuesRepoId}:${issuesRoot}`}
      {#await loadIssuesCenter()}
        <p
          class="estate estate-loading m-auto inline-flex items-center gap-ui-4 text-ui-base text-muted-foreground"
          role="status"
        >
          <Spinner class="size-4" role="presentation" aria-hidden="true" />
          Loading issues…
        </p>
      {:then IssuesCenterModule}
        <IssuesCenterModule.default
          repoId={issuesRepoId}
          root={issuesRoot}
          selectedIssueNumber={issueNumber}
          {commentId}
          {requestNonce}
          onSelectIssue={(number) => onSelectIssue?.(number)}
          onBack={() => onBackIssues?.()}
          onClose={() => onCloseIssues?.()}
        />
      {:catch err}
        <p class="estate m-auto text-ui-base text-muted-foreground" role="alert">Failed to load Issues: {String(err)}</p>
      {/await}
    {/key}
  {:else if commit}
    {#await loadCommitDetail()}
      <p
        class="estate estate-loading m-auto inline-flex items-center gap-ui-4 text-ui-base text-muted-foreground"
        role="status"
      >
        <Spinner class="size-4" role="presentation" aria-hidden="true" />
        Loading commit…
      </p>
    {:then CommitDetailModule}
      <CommitDetailModule.default
        bind:this={commitDetailRef}
        {repoId}
        {root}
        info={commit}
        actionCount={historyActions?.count ?? 1}
        actionBusy={historyActions?.busy ?? false}
        onClose={onClose}
        onSelectParent={onSelectParent}
        onPopout={onPopoutCommit}
        onCherryPick={historyActions?.cherryPick}
        onRevert={historyActions?.revert}
        onRebaseFromHere={historyActions?.rebaseFromHere}
        onCheckout={historyActions?.checkout}
      />
    {/await}
  {:else if compare}
    {#await loadCommitDetail()}
      <p
        class="estate estate-loading m-auto inline-flex items-center gap-ui-4 text-ui-base text-muted-foreground"
        role="status"
      >
        <Spinner class="size-4" role="presentation" aria-hidden="true" />
        Loading compare…
      </p>
    {:then CommitDetailModule}
      <CommitDetailModule.default
        bind:this={commitDetailRef}
        {repoId}
        {root}
        info={null}
        {compare}
        onClose={onClose}
        onCloseCompare={onCloseCompare}
      />
    {/await}
  {:else if entry}
    <div class="file-editor flex min-h-0 min-w-0 flex-col">
      {#if diffTabs.length > 1}
        <!-- Multi-diff tab strip: UnifiedTabStrip (§5.7 — one strip engine
             everywhere). Cell markup keeps the dtab/tname/dscope/tclose
             classes; the strip adds roving-tabindex keyboard nav, scroll
             chrome and the hidden-tab "⋯". The row's trailing actions live
             in the overflow menu. -->
        <div class="dtabs-row flex flex-none items-stretch border-b border-border bg-card">
          <UnifiedTabStrip
            tabs={diffStripTabs}
            activeId={entry.path}
            label="Open diffs"
            class="flex-1"
            stripClass="[scrollbar-width:thin]"
            onActivate={(item) => onActivateDiffTab?.(item.id)}
            overflowLabel="More open diffs"
          >
            {#snippet tab(item, cell)}
              <Hint label={item.id}>
                {#snippet child({ props })}
                  <!-- svelte-ignore a11y_click_events_have_key_events -- keyboard
                       handling lives on the diff header's buttons + prev/next -->
                  <div
                    {...props}
                    {...cell.triggerProps}
                    class="dtab flex h-8 max-w-56 flex-none cursor-pointer items-center gap-ui-3 border-r border-border py-0 pl-2.5 pr-ui-3 whitespace-nowrap select-none text-ui-meta {cell.active
                      ? 'bg-card text-foreground shadow-[inset_0_2px_0_var(--primary)]'
                      : 'text-muted-foreground hover:bg-accent'}"
                    onclick={() => onActivateDiffTab?.(item.id)}
                    onauxclick={(event) => {
                      if (event.button === 1) onCloseDiffTab?.(item.id);
                    }}
                    onmousedown={(event) => {
                      // Middle only: suppress the browser's autoscroll.
                      if (event.button === 1) event.preventDefault();
                    }}
                  >
                    <span class="tname min-w-0 overflow-hidden text-ellipsis">{item.label}</span>
                    <Hint label={item.caption}>
                      {#snippet child({ props: dotProps })}
                        <span
                          {...dotProps}
                          tabindex="-1"
                          class="dscope size-[7px] flex-none rounded-full {item.pinned
                            ? 'bg-primary/45 ring-1 ring-primary/70'
                            : item.scope === 'staged'
                              ? 'bg-primary'
                              : 'bg-muted-foreground/60'}"
                        ></span>
                      {/snippet}
                    </Hint>
                    <Hint label="Close diff (middle-click)">
                      {#snippet child({ props })}
                        <Button
                          {...props}
                          class="tclose size-5 rounded-full text-muted-foreground opacity-65 hover:bg-accent hover:text-accent-foreground hover:opacity-100 [&_svg:not([class*='size-'])]:size-3"
                          variant="ghost"
                          size="icon-sm"
                          type="button"
                          aria-label={`Close ${item.label}`}
                          tabindex={-1}
                          onclick={(event) => {
                            event.stopPropagation();
                            onCloseDiffTab?.(item.id);
                          }}
                        >
                          <Icon icon={iconClose} size={12} />
                        </Button>
                      {/snippet}
                    </Hint>
                  </div>
                {/snippet}
              </Hint>
            {/snippet}
          </UnifiedTabStrip>
          <div class="dtactions flex flex-none items-center gap-0.5 border-l border-border bg-card px-1">
            {#if onClose}
              <Hint label="Close all diffs">
                {#snippet child({ props })}
                  <Button
                    {...props}
                    type="button"
                    class="tact text-muted-foreground hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-3.5"
                    variant="ghost"
                    size="icon-xs"
                    aria-label="Close all diffs"
                    onclick={onClose}
                  >
                    <Icon icon={iconClose} size={14} />
                  </Button>
                {/snippet}
              </Hint>
            {/if}
          </div>
        </div>
      {/if}
      <!-- svelte-ignore a11y_no_static_element_interactions -->
      <!-- Middle-click anywhere on the header row closes the active diff
           (the CommitDetail header idiom); the buttons inside keep their own
           click flow — their events simply bubble up through this row. -->
      <header
        class="ehead flex min-h-7 flex-none items-center gap-ui-4 border-b border-border bg-popover px-2.5 py-0.5 text-ui-base"
        onauxclick={(event) => {
          if (event.button === 1 && (onCloseDiffTab || onClose)) {
            event.preventDefault();
            closeActiveDiff();
          }
        }}
        onmousedown={(event) => {
          // Middle only: suppress the browser's autoscroll affordance. The
          // primary button keeps its default so header buttons stay clickable
          // and focusable as usual.
          if (event.button === 1) event.preventDefault();
        }}
      >
        <Hint label={entry.path}>
          {#snippet child({ props })}
            <span
              class="epath min-w-0 flex-1 overflow-hidden text-ellipsis whitespace-nowrap font-mono text-ui-meta text-foreground"
              {...props}
            >
              {#if entry.old_path}{entry.old_path} → {/if}{entry.path}
            </span>
          {/snippet}
        </Hint>
        {#if repoName}
          <Hint label={`Repository / Submodule: ${repoName}`}>
            {#snippet child({ props })}
              <span
                class="echip chip-repo flex-none whitespace-nowrap rounded-full bg-accent px-2 text-ui-micro leading-[1.5] text-muted-foreground"
                {...props}
              >{repoName}</span>
            {/snippet}
          </Hint>
        {/if}
        {#if diffPinned}
          <!-- A committed view: history, not a pending change. -->
          <Hint label={`Committed in ${diffPinned.commit} — this diff shows the change that landed (its parent → the commit)`}>
            {#snippet child({ props })}
              <span
                class="echip flex-none whitespace-nowrap rounded-full bg-accent px-2 text-ui-micro leading-[1.5] text-accent-foreground"
                {...props}
              >committed · {shortSha(diffPinned.commit)}</span>
            {/snippet}
          </Hint>
        {:else}
          <Hint
            label={entry.index !== "unmodified"
              ? "This file has staged changes"
              : "Changes are not staged"}
          >
            {#snippet child({ props })}
              <span
                class="echip flex-none whitespace-nowrap rounded-full bg-accent px-2 text-ui-micro leading-[1.5] {entry.index !==
                  "unmodified"
                  ? "text-accent-foreground"
                  : "text-muted-foreground"}"
                {...props}
              >
                {entry.index !== "unmodified" ? "staged" : "unstaged"}
              </span>
            {/snippet}
          </Hint>
        {/if}
        {#if !diffPinned && entryCount > 1 && onPrevFile && onNextFile}
          <span class="enav inline-flex flex-none items-center gap-[0.05rem]">
            <Button
              class="text-muted-foreground hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-3.5"
              variant="ghost"
              size="icon-sm"
              type="button"
              aria-label="Previous changed file"
              title="Previous changed file"
              disabled={entryIndex === null}
              onclick={onPrevFile}
            >
              <Icon icon={iconPrev} size={14} />
            </Button>
            <span
              class="epos min-w-[3.2rem] whitespace-nowrap text-center text-ui-micro tabular-nums text-muted-foreground"
              aria-label={`File ${entryIndex === null ? "?" : entryIndex + 1} of ${entryCount}`}
            >
              {(entryIndex ?? 0) + 1} / {entryCount}
            </span>
            <Button
              class="text-muted-foreground hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-3.5"
              variant="ghost"
              size="icon-sm"
              type="button"
              aria-label="Next changed file"
              title="Next changed file"
              disabled={entryIndex === null}
              onclick={onNextFile}
            >
              <Icon icon={iconNext} size={14} />
            </Button>
          </span>
        {/if}
        {#if onStageEntry}
          {#if entry.index === "unmodified"}
            <Hint label="Stage this file (move its changes into the commit)">
              {#snippet child({ props })}
                <Button
                  class="h-5 flex-none rounded-sm px-2 text-ui-micro leading-[1.5] font-normal"
                  variant="outline"
                  type="button"
                  {...props}
                  disabled={stageBusy}
                  onclick={() => onStageEntry?.(false)}
                >
                  Stage
                </Button>
              {/snippet}
            </Hint>
          {:else}
            <Hint label="Unstage this file (keep the worktree changes)">
              {#snippet child({ props })}
                <Button
                  class="h-5 flex-none rounded-sm px-2 text-ui-micro leading-[1.5] font-normal"
                  variant="outline"
                  type="button"
                  {...props}
                  disabled={stageBusy}
                  onclick={() => onStageEntry?.(true)}
                >
                  Unstage
                </Button>
              {/snippet}
            </Hint>
          {/if}
        {/if}
        {#if onEditEntry}
          <Hint label="Edit this file in the file workspace">
            {#snippet child({ props })}
              <Button
                class="h-5 flex-none rounded-sm px-2 text-ui-micro leading-[1.5] font-normal"
                variant="outline"
                type="button"
                {...props}
                onclick={onEditEntry}
              >
                Edit
              </Button>
            {/snippet}
          </Hint>
        {/if}
        {#if (onDiscardEntry && entry.worktree !== "unmodified") || onPopoutDiff}
          <!-- Workstream A §5.7: the secondary file actions (discard —
               destructive and rare, pop out) live in the overflow; Stage/
               Unstage, Edit and Close stay one-click. -->
          <OverflowMenu label="More file actions">
            {#snippet content()}
              {#if onDiscardEntry && entry.worktree !== "unmodified"}
                <DropdownMenu.Item
                  class="cursor-pointer"
                  variant="destructive"
                  onclick={onDiscardEntry}
                >
                  Discard this file's changes…
                </DropdownMenu.Item>
              {/if}
              {#if onPopoutDiff}
                <DropdownMenu.Item
                  class="cursor-pointer"
                  onclick={onPopoutDiff}
                >
                  Pop out diff
                </DropdownMenu.Item>
              {/if}
            {/snippet}
          </OverflowMenu>
        {/if}
        {#if onCloseDiffTab || onClose}
          <Hint label="Close diff">
            {#snippet child({ props })}
              <Button
                class="h-5 flex-none rounded-sm px-1.5 text-ui-micro leading-[1.5] font-normal [&_svg:not([class*='size-'])]:size-3"
                variant="outline"
                type="button"
                {...props}
                aria-label="Close diff"
                onclick={closeActiveDiff}
              >
                <Icon icon={iconClose} size={12} />
              </Button>
            {/snippet}
          </Hint>
        {/if}
      </header>
      <div class="ebody flex min-h-0 flex-1 flex-col overflow-hidden">
        {#if diffLoading}
          <p
            class="estate estate-loading m-auto inline-flex items-center gap-ui-4 text-ui-base text-muted-foreground"
            role="status"
          >
            <Spinner class="size-4" role="presentation" aria-hidden="true" />
            Loading diff…
          </p>
        {:else if diffError !== null}
          <!-- A failed diff load must not fall through to the "No changes"
               state (it would read as if the file had no diff): distinct
               error state + Retry, same affordance as the status panel's
               statusError block. -->
          <div
            class="flex-1 min-h-0 flex flex-col items-center justify-center gap-2 px-4 py-8 text-center text-muted-foreground select-none"
            role="alert"
          >
            <p class="empty-title m-0 text-ui-base font-medium text-foreground">Couldn't load diff</p>
            <p class="m-0 max-w-64 text-ui-xs break-words">{diffError}</p>
            {#if onRetryDiff}
              <Button variant="outline" size="sm" onclick={onRetryDiff}>
                <Icon icon={iconRetry} size={16} />
                Retry
              </Button>
            {/if}
          </div>
        {:else if activeDiffFiles.length === 0}
          <!-- The ACTIVE tab's file list, not the whole stream's: with
               several tabs open, another tab's files must not hide this
               tab's scope-specific empty state. -->
          <EmptyState
            title={diffPinned
              ? "This commit didn't change the file."
              : diffScope === "staged"
                ? "No staged changes for this file."
                : "No unstaged changes for this file."}
          >
            {#if emptyStateScope !== null && onScopeChange}
              <Hint
                label={emptyStateScope === "staged"
                  ? "Show this file's HEAD → index diff"
                  : "Show this file's index → worktree diff"}
              >
                {#snippet child({ props })}
                  <Button
                    {...props}
                    class="h-6 rounded-sm px-2.5 text-ui-meta leading-[1.5] font-normal"
                    variant="outline"
                    type="button"
                    onclick={() => onScopeChange?.(emptyStateScope!)}
                  >
                    View{' '}
                    {emptyStateScope === "staged" ? "staged" : "unstaged"}{' '}
                    changes
                  </Button>
                {/snippet}
              </Hint>
            {/if}
          </EmptyState>
        {:else}
          <!-- Keyed by the active tab's path: a tab switch remounts the
               viewer so its one-shot `initialScrollTop` restore applies
               (the outgoing tab's scroll was captured to the workspace
               session while it was visible). -->
          {#key entry.path}
            {#await loadDiffViewer()}
              <p
                class="estate estate-loading m-auto inline-flex items-center gap-ui-4 text-ui-base text-muted-foreground"
                role="status"
              >
                <Spinner class="size-4" role="presentation" aria-hidden="true" />
                Loading diff view…
              </p>
            {:then DiffViewerModule}
              <DiffViewerModule.default
                files={activeDiffFiles}
                {repoId}
                hunkStaging={hunkActions.staging}
                hunkDiscard={hunkActions.discard}
                {onMutated}
                onLoadImage={imageLoader}
                onLoadText={textLoader}
                sources={previewSources}
                onOpenWithSystemApp={openWithFor}
                initialScrollTop={diffInitialScroll ?? undefined}
                initialRow={diffInitialRow ?? undefined}
                onScrollChange={onDiffScroll}
                onOpenInEditor={onEditEntry ?? undefined}
              />
            {/await}
          {/key}
        {/if}
      </div>
    </div>
  {:else}
    <EditorEmptyOverview
      {repoId}
      {root}
      {repoName}
      {status}
      {onOpenFirstChange}
      {onBrowseHistory}
    />
  {/if}
  {/if}
</div>
