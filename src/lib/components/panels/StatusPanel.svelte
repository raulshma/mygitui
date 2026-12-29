<script lang="ts">
  /**
   * Source-control sidebar — VSCode-style working-copy list.
   *
   * Sections come from the pure model in `statusModel.ts` (Staged Changes /
   * Changes, plus the opt-in Ignored group behind the persisted
   * show-ignored toggle — default hidden, collapsed when shown). One path
   * can appear in both groups when it has staged and unstaged edits. The
   * right-side status letter identifies added, modified, typechanged,
   * deleted, untracked, or conflicted files.
   *
   * Interaction is 1-1 with the VS Code source-control view. A row's
   * selection identity is its key (`section:path`), so a path with staged
   * and unstaged edits selects independently in each group. Plain click
   * selects and opens the diff (Conflicted rows go to the optional conflict
   * editor when provided; a submodule path opens as a repository tab);
   * Ctrl-click toggles the row in the multi-selection; Shift-click extends
   * the range from the anchor without opening. Keyboard: arrows / PageUp /
   * PageDown / Home / End move the focus (Shift extends, no wraparound),
   * Ctrl+A selects all, Space toggles the focused row, Enter opens, `s`
   * stages or unstages and `d` discards the selection. Stage/unstage/
   * discard — hover buttons, context menu and keys alike — apply to the
   * whole selection when the target row is part of it, and right-clicking
   * an unselected row collapses the selection to that row first. After a
   * mutation the selection follows files across the group move on refresh.
   *
   * Drag & drop staging (mouse-only accelerator): rows are draggable and
   * the staged/unstaged section headers (plus empty bodies) accept the
   * drop — unstaged → staged stages, staged → unstaged unstages (pure
   * decision in `statusDnd.ts`); a multi-selection drag carries the whole
   * selection, and the drop routes through the same `stageAction` as the
   * buttons, so keyboard paths and conflicted-row rules are untouched.
   *
   * Submodules: `submodules(repoId)` supplies checked-out vs recorded state.
   * A submodule that the superproject's status already reports is enriched
   * in place (folder icon + short "new commits"/"modified"/"untracked"
   * tag); modules with no status entry (uninitialized, broken) appear in the
   * Changes group so they can be initialized/updated from here.
   */
  import { untrack, tick } from "svelte";
  import type {
    ChangeKind,
    RepoStatus,
    StatusEntry,
    SubmoduleInfo,
  } from "$lib/ipc/types";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import { Badge } from "$lib/components/ui/badge/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import * as DropdownMenu from "$lib/components/ui/dropdown-menu/index.js";
  import PanelHeader from "$lib/components/layout/PanelHeader.svelte";
  import OverflowMenu from "$lib/components/layout/OverflowMenu.svelte";
  import OverlayScrollbar from "$lib/components/layout/OverlayScrollbar.svelte";
  import {
    closeRepo,
    checkpoints,
    discard,
    gitignoreAdd,
    openRepo,
    remoteRepoOpen,
    repoStatus,
    stage,
    stageAll,
    stashPush,
    submoduleSync,
    submoduleUpdate,
    submodules as listSubmodules,
  } from "$lib/ipc/client";
  import { onRepoChange } from "$lib/events/repoEvents";
  import { pullRefresh, swipeRow } from "$lib/gestures/swipeRow";
  import { describeError } from "$lib/errors";
  import { device } from "$lib/layout/device.svelte";
  import { copyText } from "$lib/clipboard";
  import { appSettings } from "$lib/state/appSettings.svelte";
  import { pushUndoAction } from "$lib/stores/ops.svelte";
  import { sortNewestFirst } from "$lib/components/safety/safetyModel";
  import {
    openTab,
    parseSshUri,
    refreshStatus,
    repoStatusEqual,
    tabStore,
  } from "$lib/stores/tabs.svelte";
  import { normalizeRepoPath } from "$lib/stores/switcher.svelte";
  import CommitBar, { type CommitScope } from "$lib/components/panels/CommitBar.svelte";
  import { emitUiEvent, onUiEvent } from "$lib/palette/events";
  import { openPath, revealItemInDir } from "@tauri-apps/plugin-opener";
  import { shortcutsHintPrefs } from "./shortcutsHintPrefs.svelte";
  import DialogShell from "$lib/components/safety/DialogShell.svelte";
  import { toast } from "$lib/toast";
  import { patternFor } from "./gitignore";
  import {
    contextMenu,
    showMenuAt,
    type MenuEntry,
  } from "$lib/components/menu/contextMenuStore.svelte";
  import ConfirmDialog from "$lib/components/safety/ConfirmDialog.svelte";
  import GitignoreGallery from "$lib/components/panels/GitignoreGallery.svelte";
  import EmptyState from "../layout/EmptyState.svelte";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { Spinner } from "$lib/components/ui/spinner/index.js";
import {
  fileIconColorForPath,
  fileIconForPath,
  FILE_ICON_THEMES,
} from "$lib/components/icons/fileIcons";
import { fileIconPreferences } from "$lib/components/icons/fileIconPreferences.svelte";
  import { openPanelPopout } from "$lib/layout/popout";
  import { visibleRange } from "$lib/components/graph/layout";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { pullCurrentBranch, pushCurrentBranch } from "$lib/git/sync";
  import {
    buildStatusIndex,
    diffScopeForSection,
    filterSectionsDetailed,
    fuzzyScore,
    groupRows,
    kindLabel,
    kindLetter,
    sortStatusRows,
    splitPath,
    STATUS_KIND_FILTERS,
    submoduleBranchLabel,
    submoduleDisplay,
    submoduleNeedsAttention,
    type DiffScope,
    type GroupedStatusRow,
    type SectionId,
    type StatusFilterMode,
    type StatusIndex,
    type StatusKindFilter,
    type StatusRow,
    type StatusSectionView,
    type StatusSortMode,
  } from "./statusModel";
  import {
    actionRows,
    allSelection,
    countLabel,
    pruneSelection,
    rangeSelection,
    remapSelection,
    selectionActions,
    toggleSelection,
  } from "./statusSelection";
  import {
    countsFor as statusCountsFor,
    ensure as ensureStatusCounts,
    evictStatusCounts,
    formatSideCounts,
  } from "./statusCounts.svelte";
  import {
    STATUS_ROW_DRAG_TYPE,
    dropAction,
    isStatusRowDrag,
    sectionSide,
    type DragOrigin,
  } from "./statusDnd";
  import {
    statusIgnoredPrefs,
    statusTreePrefs,
    statusViewPrefs,
  } from "./statusTreePrefs.svelte";

  let {
    status,
    statusError = null,
    onOpenDiff,
    selected = $bindable([]),
    repoId = null,
    root = "",
    repoName = "",
    hasSubmodules = $bindable(false),
    onAfterMutation = undefined,
    onOpenConflict = undefined,
  }: {
    status: RepoStatus | null;
    /** Why the first `repo_status` failed (null once loaded / on success). */
    statusError?: string | null;
    /**
     * Opens a row's diff. The section decides the scope (VSCode semantics):
     * a Staged Changes row diffs HEAD→index, a Changes row diffs
     * index→worktree (see {@link diffScopeForSection}).
     */
    onOpenDiff: (
      entry: StatusEntry,
      targetRepoId?: string,
      targetRoot?: string,
      targetRepoName?: string,
      scope?: DiffScope,
    ) => void;
    /** Selected row keys (`section:path` or `prefix:section:path`), VS Code multi-select style. */
    selected: string[];
    /** Owning repository; staging controls disable while null. */
    repoId?: string | null;
    /** Worktree root (opening a submodule as a tab). */
    root?: string;
    /** Display name of the repository. */
    repoName?: string;
    /** Whether this repository has any submodules. */
    hasSubmodules?: boolean;
    /** Called after a successful mutation (RepoView refreshes the status). */
    onAfterMutation?: () => void;
    /** Called instead of `onOpenDiff` for Conflicted rows (M3 editor). */
    onOpenConflict?: (entry: StatusEntry) => void;
  } = $props();

  const iconBranch = $derived(appIcon("account-tree")!);
  const iconStage = $derived(appIcon("add")!);
  const iconUnstage = $derived(appIcon("remove")!);
  const iconDiscard = $derived(appIcon("undo")!);
  const iconModule = $derived(appIcon("folder-special")!);
  const iconOpen = $derived(appIcon("open-in-new")!);
  const iconUpdate = $derived(appIcon("download")!);
  const iconSync = $derived(appIcon("sync")!);
  const iconRefresh = $derived(appIcon("refresh")!);
  const iconMore = $derived(appIcon("more-vert")!);
  const iconSearch = $derived(appIcon("search")!);
  const iconClear = $derived(appIcon("close")!);
  const iconCheck = $derived(appIcon("check-circle")!);
  const iconStageAll = $derived(appIcon("done-all")!);
  const iconUnstageAll = $derived(appIcon("remove-done")!);
  const iconTemplates = $derived(appIcon("description")!);
  const iconIgnore = $derived(appIcon("visibility-off")!);
  const iconChevron = $derived(appIcon("chevron-right")!);
  const iconAhead = $derived(appIcon("arrow-upward")!);
  const iconBehind = $derived(appIcon("arrow-downward")!);
  const iconPalette = $derived(appIcon("palette")!);
  const iconInfo = $derived(appIcon("info")!);
  const iconTree = $derived(appIcon("account-tree")!);
  const iconFolder = $derived(appIcon("folder")!);
  const iconFolderOpen = $derived(appIcon("folder-open")!);

  type DisplaySection = StatusSectionView & { modules: SubmoduleInfo[] };

  let filterText = $state("");
  /**
   * PanelHeader filter toggle (plan §6.5): the input expands inline on
   * toggle (Ctrl+F focuses it, routed by focus from `diff.find`) and
   * turning it off drops the query.
   */
  let filterOn = $state(false);
  // null, not undefined: bound via bind:ref on ui Input, whose ref prop has
  // a fallback (`$bindable(null)`).
  let filterInputEl: HTMLInputElement | null = $state(null);
  /**
   * Persisted view prefs (tasks 1.3/1.4, `statusViewPrefs`): folder-tree
   * grouping on/off, row sort, filter match mode. Absent prefs default to
   * list/path/substring — byte-identical to the pre-1.3 panel.
   */
  const viewMode = $derived(statusViewPrefs.view);
  const treeMode = $derived(viewMode === "tree");
  const sortMode = $derived(statusViewPrefs.sort);
  const filterMode = $derived(statusViewPrefs.filterMode);
  /**
   * Kind chips (task 1.4): session-only narrowing state — deliberately not
   * persisted with the view prefs (see statusTreePrefs.svelte.ts). Empty
   * = all kinds; closing the filter box clears it with the query.
   */
  let filterKinds = $state<StatusKindFilter[]>([]);
  /** The panel root (Ctrl+F routing: only the focused panel reacts). */
  let panelEl: HTMLElement | undefined = $state(undefined);
  let collapsed = $state<Record<SectionId, boolean>>({
    staged: false,
    changes: false,
    ignored: true,
  });
  /**
   * Dismiss state of the keyboard-shortcuts hint row, persisted
   * (`shortcutsHintPrefs`, plan §6.4): shown on the first run, default off
   * after the first dismissal, re-openable from the header overflow's
   * "Keyboard shortcuts" item. A phone has none of these keys: there the
   * row and the item that reopens it are left out.
   */
  const shortcutsHintDismissed = $derived(shortcutsHintPrefs.dismissed || device.phone);

  /** Roving focus: key of the focused row (null → first visible row). */
  let focused = $state.raw<{ key: string; index: number } | null>(null);
  /** Index (in visibleRows) of the selection anchor for Shift ranges. */
  let anchorIndex = 0;
  /** Row elements by key (roving-tabindex focus targets — plain non-reactive Map). */
  const rowEls = new Map<string, HTMLElement>();
  function trackRowEl(node: HTMLElement, key: string) {
    let currentKey = key;
    rowEls.set(currentKey, node);
    return {
      update(nextKey: string) {
        if (nextKey !== currentKey) {
          if (rowEls.get(currentKey) === node) rowEls.delete(currentKey);
          currentKey = nextKey;
          rowEls.set(currentKey, node);
        }
      },
      destroy() {
        if (rowEls.get(currentKey) === node) rowEls.delete(currentKey);
      },
    };
  }
  /**
   * Scroll anchoring across data updates: when a watcher refresh inserts
   * or removes rows ABOVE the viewport (a new file sorted above, a
   * section header created by staging the first file), the numeric
   * `scrollTop` stays but every visible row shifts by the delta — the
   * "everything jumps when something arrives" twitch. Captured pre-render
   * (in the `syncTreeWindows` $effect.pre) as the topmost visible row's
   * offset from the container top; the paired post-render effect
   * re-seats `scrollTop` by that row's offset change. Bails when the
   * user (or a programmatic scroll) moved `scrollTop` during the flush,
   * when the anchor row unmounted (collapse of its own section), or at
   * the very top (insertions there should simply appear).
   */
  let treeAnchor: { key: string; delta: number; scrollTop: number } | null = null;
  let treeAnchorEpoch = $state(0);

  function captureTreeAnchor(): void {
    treeAnchor = null;
    const el = treeElement;
    if (!el || el.clientHeight === 0 || el.scrollTop <= 0) return;
    const top = el.getBoundingClientRect().top;
    let best: { key: string; delta: number } | null = null;
    for (const [key, rowEl] of rowEls) {
      const r = rowEl.getBoundingClientRect();
      if (r.height === 0) continue;
      const delta = r.top - top;
      if (delta <= -STATUS_ROW_HEIGHT) continue; // fully above the viewport
      if (best === null || Math.abs(delta) < Math.abs(best.delta)) {
        best = { key, delta };
      }
    }
    if (best) treeAnchor = { ...best, scrollTop: el.scrollTop };
  }

  const STATUS_ROW_HEIGHT = 24;
  // Section headers render `h-6 box-border` — exactly 24px like the rows.
  // (Was 26: +2px of phantom height per section drifted the virtualized
  // spacer/window math in multi-section lists.)
  const STATUS_SECTION_HEIGHT = 24;
  const STATUS_ACCORDION_HEIGHT = 28;
  const STATUS_ROW_OVERSCAN = 12;
  const STATUS_VIRTUALIZE_THRESHOLD = 150;
  let treeElement: HTMLDivElement | undefined = $state();
  let treeScrollTop = 0;
  let treeViewportHeight = 640;
  let windowBounds = $state.raw<Map<string, { first: number; last: number }>>(
    new Map(),
  );
  /** Staging mutation in flight (disables the controls momentarily). */
  let mutating = $state(false);

  /** Submodule metadata for the current repo (paths, state, URLs). */
  let moduleList = $state<SubmoduleInfo[]>([]);
  let moduleError = $state<string | null>(null);
  let moduleLoading = $state(false);
  /** Path of the submodule mutation in flight, if any. */
  let moduleBusy = $state<string | null>(null);
  /** Guards stale submodule refreshes. */
  let moduleToken = 0;

  /**
   * Gitignore quick-add (M4): the row key whose "Ignore" dropdown is open
   * plus the candidate patterns computed from that row's path.
   */
  let ignoreFor = $state<string | null>(null);
  let ignoreChoices = $state<{ label: string; pattern: string }[]>([]);

  /** Candidate ignore patterns for one path: exact, `*.ext`, `dir/`. */
  function choicesFor(path: string): { label: string; pattern: string }[] {
    const opts = patternFor(path);
    const out = [{ label: "exact", pattern: opts.exact }];
    if (opts.ext) out.push({ label: `all ${opts.ext}`, pattern: opts.ext });
    if (opts.dir) out.push({ label: `dir ${opts.dir}`, pattern: opts.dir });
    return out;
  }

  /** Adds the pattern to .gitignore and refreshes the status. */
  async function onIgnore(
    choice: { label: string; pattern: string },
    row?: StatusRow,
  ): Promise<void> {
    const targetRepoId =
      (row?.submodulePath ? submodulesMap[row.submodulePath]?.repoId : repoId) ??
      repoId;
    if (!targetRepoId || !choice.pattern) return;
    const subPath = row?.submodulePath;
    ignoreFor = null;
    try {
      await gitignoreAdd(targetRepoId, choice.pattern);
      toast(`Ignored ${choice.pattern}`, { kind: "success" });
      if (subPath) {
        void loadSubmoduleStatus(subPath);
      } else {
        onAfterMutation?.();
      }
    } catch (err) {
      // Remote repos run gitignore_add as an enqueued "gitignore" op, whose
      // failure the op store also toasts — same wording so the two coalesce
      // (local writes skip the queue; this is then the only toast).
      toast(`Gitignore failed: ${describeError(err)}`, { kind: "error" });
    }
  }

  /** Search index — rebuilt once per status change, not per keystroke. */
  const index: StatusIndex | null = $derived(
    status ? buildStatusIndex(status.entries) : null,
  );
  /** Filter text without surrounding whitespace. */
  const query = $derived(filterText.trim());

  /** Submodule rows keyed by repo path. */
  const moduleByPath = $derived(
    new Map(moduleList.map((info) => [info.path, info])),
  );
  /** Every path the superproject status already reports. */
  const statusPaths = $derived(
    new Set((status?.entries ?? []).map((entry) => entry.path)),
  );
  /**
   * Modules that git status does not already list but that need attention:
   * uninitialized/broken modules (no status entry exists) and dirty modules
   * whose status libgit2 did not surface. Clean modules stay hidden.
   */
  const extraModules = $derived.by(() => {
    if (hasSubmodules || !status) return [] as SubmoduleInfo[];
    const needle = query.toLowerCase();
    // The placeholder module rows follow the same match mode as file rows
    // (an invalid regex hides them, mirroring the empty sections). The
    // kind chips do not apply: these rows have no file-kind sides.
    let regex: RegExp | null = null;
    if (filterMode === "regex" && query !== "") {
      try {
        regex = new RegExp(query, "i");
      } catch {
        return [] as SubmoduleInfo[];
      }
    }
    const matches = (path: string): boolean => {
      if (needle === "") return true;
      if (regex !== null) return regex.test(path);
      if (filterMode === "fuzzy")
        return fuzzyScore(path.toLowerCase(), needle) !== null;
      return path.toLowerCase().includes(needle);
    };
    return moduleList
      .filter((info) => !statusPaths.has(info.path))
      .filter((info) => submoduleNeedsAttention(info))
      .filter((info) => matches(info.path))
      .sort((a, b) => a.path.localeCompare(b.path));
  });

  /** Persisted show-ignored toggle (task 1.7): the Ignored group renders
   *  only while on. Live read so flipping the overflow checkbox (or the
   *  hidden-count hint below) re-renders without a status refetch — the
   *  engine always sends ignored entries. */
  const showIgnored = $derived(statusIgnoredPrefs.show);
  /** Rows that count as changes (Ignored rows never do). */
  const mainChangeCount = $derived(
    (index?.bySection.staged.length ?? 0) +
      (index?.bySection.changes.length ?? 0),
  );
  /** Ignored rows in the main repository (hint-bar count). */
  const ignoredCount = $derived(index?.bySection.ignored.length ?? 0);
  /** The Ignored group would render (toggle on + rows present). */
  const hasVisibleIgnored = $derived(showIgnored && ignoredCount > 0);

  /**
   * Row order after filtering (task 1.3 sort select). `path` keeps the
   * filtered order untouched: snapshots arrive path-sorted from the
   * backend (libgit2 status / porcelain), so that IS the path sort, and
   * keeping it preserves both the byte-identical flat default and the
   * fuzzy ranking. An explicit status/name sort reorders after matching.
   */
  function orderedRows(rows: StatusRow[]): StatusRow[] {
    return sortMode === "path" ? rows : sortStatusRows(rows, sortMode);
  }

  /**
   * Main-repo sections after the needle/mode/kind filter, plus its regex
   * error (the inline hint under the filter box). One scan: the detailed
   * result feeds both `sections` and the error text.
   */
  const mainFiltered = $derived.by(() => {
    if (!index) {
      return { sections: [] as StatusSectionView[], error: null as string | null };
    }
    const result = filterSectionsDetailed(index, filterText, {
      mode: filterMode,
      kinds: filterKinds,
    });
    return {
      sections: result.sections.map((s) => ({
        ...s,
        rows: orderedRows(s.rows),
      })),
      error: result.error,
    };
  });
  const filterError = $derived(mainFiltered.error);

  /** Status sections with exceptional submodules folded into Changes. */
  const sections = $derived.by<DisplaySection[]>(() => {
    const filtered = mainFiltered.sections.filter(
      (s) => s.id !== "ignored" || showIgnored,
    );
    const withModules = filtered.map((section) => ({
      ...section,
      modules: section.id === "changes" ? extraModules : [],
    }));
    if (extraModules.length === 0 || filtered.some((s) => s.id === "changes")) {
      return withModules;
    }
    return [
      ...withModules,
      {
        id: "changes",
        label: "Changes",
        rows: [],
        modules: extraModules,
      },
    ];
  });

  /**
   * Composer scopes (plan §6.1): the owning repository first, then every
   * DIRTY initialized submodule with its change count — these feed the
   * sticky CommitBar's chips, so one composer serves the whole tree
   * instead of one embedded composer per accordion. Clean submodules
   * (nothing to commit) and modules whose backend id hasn't resolved yet
   * stay out; a submodule becoming clean removes its chip again.
   */
  const commitScopes = $derived.by<CommitScope[]>(() => {
    if (!repoId) return [];
    const main: CommitScope = {
      id: "main",
      label: repoName || "repository",
      repoId,
      status,
      path: root || undefined,
    };
    const dirtySubmodules: CommitScope[] = [];
    for (const info of moduleList) {
      if (!info.initialized) continue;
      const sub = submodulesMap[info.path];
      if (
        !sub?.repoId ||
        !sub.index ||
        sub.index.bySection.staged.length +
          sub.index.bySection.changes.length ===
          0
      )
        continue;
      dirtySubmodules.push({
        id: info.path,
        label: splitPath(info.path).base,
        repoId: sub.repoId,
        status: sub.status,
        path: sub.root,
      });
    }
    return [main, ...dirtySubmodules];
  });
  /**
   * One submodule's embed state. The status fetch is its own machine per
   * module path: `loading → (status+index | error)`; a failed fetch nulls
   * status/index (protective — mutation helpers no-op on stale data) and
   * a module-list reload clears the error because every initialized
   * module refetches right after.
   */
  interface SubmoduleData {
    info: SubmoduleInfo;
    /**
     * Resolved lazily: an open tab's repo id, a remote open, or a local
     * open. Cleared again when its backend handle dies ("repo not open"),
     * so the next load re-resolves instead of erroring forever.
     */
    repoId: string | null;
    root: string;
    status: RepoStatus | null;
    index: StatusIndex | null;
    /** A status fetch is in flight (the first fetch included). */
    loading: boolean;
    /** The latest fetch failed; status/index are then null. */
    error: string | null;
  }

  let submodulesMap = $state<Record<string, SubmoduleData>>({});
  const openedRepoIds = new Set<string>();

  let mainRepoCollapsed = $state(false);
  let submoduleCollapsed = $state<Record<string, boolean>>({});
  let subSectionCollapsed = $state<Record<string, boolean>>({});
  /**
   * Tree-mode folder collapse (task 1.3), keyed
   * `<context>:<section>:<dir path>` (context `""` for the main repo,
   * `sub:<path>` inside a submodule) and persisted per repo through the
   * same `statusTreePrefs` map as the submodule accordions
   * (`folder:<key>`).
   */
  let folderCollapsed = $state<Record<string, boolean>>({});

  // Repo switch = rehydrate that repo's persisted collapse state, so the
  // groups reopen the way they were left (also across app restarts). Keys:
  // `section:<id>`, `repo`, `mod:<path>`, `sub:<path>:<section>`,
  // `folder:<context>:<section>:<dir path>`.
  $effect(() => {
    if (!root) return;
    const saved = statusTreePrefs.snapshot(root);
    const modules: Record<string, boolean> = {};
    const subSections: Record<string, boolean> = {};
    const folders: Record<string, boolean> = {};
    for (const [key, value] of Object.entries(saved)) {
      if (key.startsWith("mod:")) modules[key.slice(4)] = value;
      else if (key.startsWith("sub:")) subSections[key.slice(4)] = value;
      else if (key.startsWith("folder:")) folders[key.slice(7)] = value;
    }
    collapsed = {
      staged: saved["section:staged"] ?? false,
      changes: saved["section:changes"] ?? false,
      // Ignored group starts collapsed whenever it is shown (task 1.7).
      ignored: saved["section:ignored"] ?? true,
    };
    mainRepoCollapsed = saved["repo"] ?? false;
    submoduleCollapsed = modules;
    subSectionCollapsed = subSections;
    folderCollapsed = folders;
  });

  /** Persists one collapse flag for the current repo (no-op without a root). */
  function saveCollapsed(key: string, value: boolean): void {
    if (root) statusTreePrefs.set(root, key, value);
  }

  function isSubSectionCollapsed(subPath: string, sectionId: SectionId): boolean {
    // Ignored sections (like the main one) default to collapsed.
    return subSectionCollapsed[`${subPath}:${sectionId}`] ?? sectionId === "ignored";
  }

  function toggleSubSection(subPath: string, sectionId: SectionId): void {
    const key = `${subPath}:${sectionId}`;
    subSectionCollapsed[key] = !subSectionCollapsed[key];
    saveCollapsed(`sub:${key}`, subSectionCollapsed[key]);
  }

  function toggleSubmodule(path: string): void {
    submoduleCollapsed[path] = !submoduleCollapsed[path];
    saveCollapsed(`mod:${path}`, submoduleCollapsed[path]);
  }

  function toggleMainRepo(): void {
    mainRepoCollapsed = !mainRepoCollapsed;
    saveCollapsed("repo", mainRepoCollapsed);
  }

  function folderCollapseKey(
    context: string,
    sectionId: SectionId,
    dirPath: string,
  ): string {
    return `${context}:${sectionId}:${dirPath}`;
  }

  /**
   * Whether a tree folder is collapsed. While the filter narrows the list
   * (needle or kind chips) folders present as expanded — every visible
   * folder contains a match — without touching the persisted flags
   * (the Files-panel filter precedent).
   */
  function isFolderCollapsed(
    context: string,
    sectionId: SectionId,
    dirPath: string,
  ): boolean {
    if (query !== "" || filterKinds.length > 0) return false;
    return folderCollapsed[folderCollapseKey(context, sectionId, dirPath)] ?? false;
  }

  function toggleFolder(
    context: string,
    sectionId: SectionId,
    dirPath: string,
  ): void {
    const key = folderCollapseKey(context, sectionId, dirPath);
    folderCollapsed[key] = !(folderCollapsed[key] ?? false);
    saveCollapsed(`folder:${key}`, folderCollapsed[key]);
  }

  /**
   * Display items for one section view (task 1.3): file items in flat
   * mode (today's rows, in order), grouped folder/file items in tree
   * mode. Grouping is per section — Staged/Changes/Ignored never mix.
   */
  function displayItemsFor(
    rows: StatusRow[],
    context: string,
    sectionId: SectionId,
  ): GroupedStatusRow[] {
    if (!treeMode) return rows.map((row) => ({ type: "file" as const, row, depth: 0 }));
    return groupRows(rows, {
      sort: sortMode,
      collapsed: (dirPath) => isFolderCollapsed(context, sectionId, dirPath),
    });
  }

  function mainBranchLabel(s: RepoStatus): string {
    if (s.branch) return s.branch;
    if (s.detached && s.head) return `detached @ ${s.head.slice(0, 7)}`;
    return s.detached ? "detached" : "HEAD";
  }

  function subIndexCounts(sub: SubmoduleData | undefined): {
    staged: number;
    changes: number;
    total: number;
  } {
    if (!sub?.index) return { staged: 0, changes: 0, total: 0 };
    return {
      staged: sub.index.bySection.staged.length,
      changes: sub.index.bySection.changes.length,
      total: sub.index.total,
    };
  }

  /** Filtered sections per submodule path — computed once per (submodulesMap, filterText). */
  const subSectionsByPath = $derived.by(() => {
    const map = new Map<string, StatusSectionView[]>();
    for (const [subPath, sub] of Object.entries(submodulesMap)) {
      if (sub.index) {
        map.set(
          subPath,
          filterSectionsDetailed(sub.index, filterText, {
            mode: filterMode,
            kinds: filterKinds,
          })
            .sections.map((s) => ({ ...s, rows: orderedRows(s.rows) }))
            .filter((s) => s.id !== "ignored" || showIgnored),
        );
      }
    }
    return map;
  });

  /** Tree/flat display items per main section id (windowing + keyboard). */
  const mainDisplayBySection = $derived.by(() => {
    const map = new Map<SectionId, GroupedStatusRow[]>();
    for (const s of sections) {
      map.set(s.id, displayItemsFor(s.rows, "", s.id));
    }
    return map;
  });

  /**
   * Display items per submodule section, keyed `sub:<path>:<section>` —
   * the same bounds-key shape the windowing walk uses for submodules.
   */
  const subDisplayByKey = $derived.by(() => {
    const map = new Map<string, GroupedStatusRow[]>();
    for (const [subPath, subFiltered] of subSectionsByPath) {
      for (const s of subFiltered) {
        map.set(
          `sub:${subPath}:${s.id}`,
          displayItemsFor(s.rows, `sub:${subPath}`, s.id),
        );
      }
    }
    return map;
  });

  /**
   * File rows actually on screen for key nav / selection ranges:
   * collapsed sections (and collapsed tree folders) excluded, folder
   * header rows never included — keyboard navigation skips them because
   * they simply are not in this list.
   */
  const visibleRows = $derived.by<StatusRow[]>(() => {
    const rows: StatusRow[] = [];
    const pushItems = (items: GroupedStatusRow[] | undefined): void => {
      if (!items) return;
      for (const item of items) {
        if (item.type === "file") rows.push(item.row);
      }
    };
    if (!hasSubmodules) {
      for (const s of sections) {
        if (!collapsed[s.id]) pushItems(mainDisplayBySection.get(s.id));
      }
      return rows;
    }
    if (!mainRepoCollapsed) {
      for (const s of sections) {
        if (!collapsed[s.id]) pushItems(mainDisplayBySection.get(s.id));
      }
    }
    for (const info of moduleList) {
      if (!submoduleCollapsed[info.path]) {
        const subFiltered = subSectionsByPath.get(info.path);
        if (subFiltered) {
          for (const s of subFiltered) {
            if (!isSubSectionCollapsed(info.path, s.id)) {
              pushItems(subDisplayByKey.get(`sub:${info.path}:${s.id}`));
            }
          }
        }
      }
    }
    return rows;
  });

  function computeSectionBounds(
    rowCount: number,
    rowsTop: number,
    scrollTop: number,
    viewportHeight: number,
    isCollapsed: boolean,
  ): { first: number; last: number } {
    if (isCollapsed) return { first: 0, last: 0 };
    if (rowCount <= STATUS_VIRTUALIZE_THRESHOLD) {
      return { first: 0, last: rowCount };
    }
    const rowsBottom = rowsTop + rowCount * STATUS_ROW_HEIGHT;
    const viewportBottom = scrollTop + viewportHeight;
    if (rowsBottom <= scrollTop + STATUS_SECTION_HEIGHT) {
      return { first: rowCount, last: rowCount };
    }
    if (rowsTop >= viewportBottom) {
      return { first: 0, last: 0 };
    }
    const range = visibleRange(
      scrollTop - rowsTop,
      viewportHeight,
      rowCount,
      STATUS_ROW_HEIGHT,
      STATUS_ROW_OVERSCAN,
    );
    const first = Math.min(rowCount, range.first);
    const last = Math.max(first, Math.min(rowCount, range.last));
    return { first, last };
  }

  /**
   * Walks every section's DISPLAY items (file rows plus, in tree mode,
   * folder header rows). Every item occupies exactly STATUS_ROW_HEIGHT:
   * folder rows render at the file-row box (h-6), so the fixed-height
   * spacer arithmetic and the O(1) visibleRange stay exact. Section
   * headers render the same h-6 box (24px); accordions keep their own
   * constant.
   */
  function walkTreeSections<R = void>(
    visit: (
      boundsKey: string,
      items: GroupedStatusRow[],
      rowsTop: number,
      isCollapsed: boolean,
    ) => R | undefined,
  ): R | undefined {
    let offset = 0;
    if (!hasSubmodules) {
      for (const section of sections) {
        const isCollapsed = collapsed[section.id];
        const rowsTop = offset + STATUS_SECTION_HEIGHT;
        const items = mainDisplayBySection.get(section.id) ?? [];
        const hit = visit(section.id, items, rowsTop, isCollapsed);
        if (hit !== undefined) return hit;
        offset =
          rowsTop +
          (isCollapsed
            ? 0
            : (items.length + section.modules.length) * STATUS_ROW_HEIGHT);
      }
      return undefined;
    }
    offset += STATUS_ACCORDION_HEIGHT;
    if (!mainRepoCollapsed) {
      for (const section of sections) {
        const isCollapsed = collapsed[section.id];
        const rowsTop = offset + STATUS_SECTION_HEIGHT;
        const items = mainDisplayBySection.get(section.id) ?? [];
        const hit = visit(section.id, items, rowsTop, isCollapsed);
        if (hit !== undefined) return hit;
        offset =
          rowsTop + (isCollapsed ? 0 : items.length * STATUS_ROW_HEIGHT);
      }
    }
    for (const info of moduleList) {
      offset += STATUS_ACCORDION_HEIGHT;
      if (submoduleCollapsed[info.path]) continue;
      const subSections = subSectionsByPath.get(info.path);
      if (!subSections) continue;
      for (const subSection of subSections) {
        const isCollapsed = isSubSectionCollapsed(info.path, subSection.id);
        const rowsTop = offset + STATUS_SECTION_HEIGHT;
        const items =
          subDisplayByKey.get(`sub:${info.path}:${subSection.id}`) ?? [];
        const hit = visit(
          `sub:${info.path}:${subSection.id}`,
          items,
          rowsTop,
          isCollapsed,
        );
        if (hit !== undefined) return hit;
        offset =
          rowsTop + (isCollapsed ? 0 : items.length * STATUS_ROW_HEIGHT);
      }
    }
    return undefined;
  }

  function syncTreeWindows(): void {
    const next = new Map<string, { first: number; last: number }>();
    walkTreeSections((boundsKey, items, rowsTop, isCollapsed) => {
      next.set(
        boundsKey,
        computeSectionBounds(
          items.length,
          rowsTop,
          treeScrollTop,
          treeViewportHeight,
          isCollapsed,
        ),
      );
    });

    let changed = next.size !== windowBounds.size;
    if (!changed) {
      for (const [k, b] of next) {
        const prev = windowBounds.get(k);
        if (!prev || prev.first !== b.first || prev.last !== b.last) {
          changed = true;
          break;
        }
      }
    }
    if (changed) {
      windowBounds = next;
    }
  }

  $effect.pre(() => {
    void sections;
    Object.values(collapsed);
    void hasSubmodules;
    void mainRepoCollapsed;
    void moduleList;
    Object.values(submoduleCollapsed);
    void subSectionsByPath;
    Object.values(subSectionCollapsed);
    // Tree-mode item lists change with the grouping/sort/folder state
    // even when `sections` itself is untouched (a folder toggle).
    void mainDisplayBySection;
    void subDisplayByKey;
    Object.values(folderCollapsed);
    // Capture the scroll anchor against the PRE-update DOM, then bump
    // the epoch so the post-render effect below re-seats scrollTop.
    untrack(() => {
      captureTreeAnchor();
      treeAnchorEpoch += 1;
      syncTreeWindows();
    });
  });

  $effect(() => {
    void treeAnchorEpoch;
    const anchor = treeAnchor;
    treeAnchor = null;
    if (!anchor) return;
    const el = treeElement;
    if (!el) return;
    // The user (or a programmatic scroll — End key, reveal) moved
    // scrollTop during this flush: their position wins, never fight it.
    if (Math.abs(el.scrollTop - anchor.scrollTop) > 1) return;
    const rowEl = rowEls.get(anchor.key);
    if (!rowEl) return;
    const delta = rowEl.getBoundingClientRect().top - el.getBoundingClientRect().top;
    const shift = delta - anchor.delta;
    if (Math.abs(shift) >= 1) {
      el.scrollTop = anchor.scrollTop + shift;
    }
  });

  /**
   * Task 1.1 (lazy-window rule): fetch +/- counts for the file rows in the
   * CURRENT rendered windows (main repo + submodules), never the whole
   * status. Re-runs when `windowBounds` changes (scroll/resize/collapse,
   * via syncTreeWindows) or a fresh snapshot/repo resolution lands; the
   * walk itself is untracked so counts-cache writes can't retrigger it,
   * and `ensure` no-ops for already-cached paths.
   */
  $effect(() => {
    void windowBounds;
    // Filtering or reordering can replace rows without changing the bounds.
    void mainDisplayBySection;
    void subDisplayByKey;
    void status;
    void submodulesMap;
    untrack(() => {
      const entriesByRepo = new Map<
        string,
        { status: RepoStatus; entries: StatusEntry[] }
      >();
      walkTreeSections((boundsKey, items, _rowsTop, isCollapsed) => {
        if (isCollapsed) return;
        // Use the same bounded first-paint fallback as the rendered rows.
        const { first, last } = displayBounds(items.length, boundsKey);
        const fileEntries: StatusEntry[] = [];
        for (let i = first; i < last; i++) {
          const item = items[i];
          if (item?.type === "file") fileEntries.push(item.row.entry);
        }
        if (fileEntries.length === 0) return;
        let targetRepoId: string | null = repoId;
        let targetStatus: RepoStatus | null = status;
        if (boundsKey.startsWith("sub:")) {
          // Bounds key: `sub:<module path>:<section>` — strip both ends.
          const rest = boundsKey.slice("sub:".length);
          const cut = rest.lastIndexOf(":");
          const subPath = cut >= 0 ? rest.slice(0, cut) : rest;
          const sub = submodulesMap[subPath];
          targetRepoId = sub?.repoId ?? null;
          targetStatus = sub?.status ?? null;
        }
        if (!targetRepoId || !targetStatus) return;
        const existing = entriesByRepo.get(targetRepoId);
        if (existing) existing.entries.push(...fileEntries);
        else
          entriesByRepo.set(targetRepoId, {
            status: targetStatus,
            entries: fileEntries,
          });
      });
      for (const [targetRepoId, entry] of entriesByRepo) {
        ensureStatusCounts(targetRepoId, entry.status, entry.entries);
      }
    });
  });

  function displayBounds(length: number, boundsKey: string) {
    const bounds = windowBounds.get(boundsKey);
    const first = bounds ? Math.min(length, bounds.first) : 0;
    // Missing bounds (first mount before the viewport action syncs, a
    // brand-new section this frame): for a LARGE list, default to one
    // viewport of rows instead of mounting the entire section for a
    // frame — a 10k-row mount janked the first paint. The pre-render
    // sync populates real bounds on the next flush. Small lists keep
    // the render-everything fallback (their bounds are full-range).
    const last = bounds
      ? Math.max(first, Math.min(length, bounds.last))
      : length > STATUS_VIRTUALIZE_THRESHOLD
        ? Math.min(
            length,
            Math.ceil(treeViewportHeight / STATUS_ROW_HEIGHT) + STATUS_ROW_OVERSCAN * 2,
          )
        : length;
    return { first, last };
  }

  /** Slices one section's display items to its measured window. */
  function sliceDisplayWindow(
    items: GroupedStatusRow[],
    boundsKey: string,
    isCollapsed: boolean,
  ): { first: number; last: number; total: number; items: GroupedStatusRow[] } {
    if (isCollapsed) {
      return { first: 0, last: 0, total: items.length, items: [] };
    }
    const { first, last } = displayBounds(items.length, boundsKey);
    return {
      first,
      last,
      total: items.length,
      items: first === 0 && last === items.length ? items : items.slice(first, last),
    };
  }

  /** Keep the full status model, but mount only the viewport for large lists. */
  const sectionWindows = $derived(
    sections.map((section) => ({
      section,
      ...sliceDisplayWindow(
        mainDisplayBySection.get(section.id) ?? [],
        section.id,
        collapsed[section.id],
      ),
    })),
  );
  /** The single tab-reachable row (falls back to the first visible row when
   *  the focused one is filtered out or collapsed away). */
  const focusedIndex = $derived.by(() => {
    if (!focused) return -1;
    // Keyboard navigation already knows the index. Re-resolve by key only
    // when filtering, reordering or refreshing has moved the row.
    const { key, index } = focused;
    return visibleRows[index]?.key === key
      ? index
      : visibleRows.findIndex((row) => row.key === key);
  });
  const tabIndexKey = $derived(visibleRows[Math.max(0, focusedIndex)]?.key ?? null);
  /** Staging controls need a repo and no in-flight mutation. */
  const canMutate = $derived(repoId !== null && !mutating);
  /** At least one non-conflicted working-tree row can be staged. */
  const canStageAll = $derived(
    canMutate &&
      (index?.bySection.changes.some((row) => row.kind !== "conflicted") ?? false),
  );
  /** At least one index-side change can be unstaged. */
  const canUnstageAll = $derived(
    canMutate && index !== null && index.bySection.staged.length > 0,
  );

  async function loadSubmoduleStatus(subPath: string): Promise<void> {
    const entry = submodulesMap[subPath];
    if (!entry) return;
    // One re-resolve pass: a cached id can outlive its backend handle (the
    // repo closed under us — this panel's cleanup racing the load, or the
    // module's own tab closing). Dropping the dead id and re-opening once
    // lets any reload heal the module instead of wedging it on
    // "repo not open" until the next repo switch rebuilds the map.
    for (let attempt = 0; attempt < 2; attempt++) {
      try {
        entry.loading = true;
        let subRepoId = entry.repoId;
        if (!subRepoId) {
          const normRoot = normalizeRepoPath(entry.root);
          const openTab = tabStore.tabs.find(
            (t) => normalizeRepoPath(t.root) === normRoot,
          );
          if (openTab) {
            subRepoId = openTab.id;
          } else {
            // Remote roots are `ssh://<device-id>/<path>` URIs: they must open
            // through `remote_repo_open` — `repo_open` would run a local git2
            // discover on the URI and fail with an OS path error.
            const remote = parseSshUri(entry.root);
            const res = remote
              ? await remoteRepoOpen(remote.deviceId, remote.path)
              : await openRepo(entry.root);
            subRepoId = res.repo_id;
            openedRepoIds.add(res.repo_id);
          }
          entry.repoId = subRepoId;
        }
        try {
          const st = await repoStatus(subRepoId);
          // Same equality gate as the main repo (`refreshStatus`): an
          // unchanged rescan keeps the previous status/index objects so
          // counts and deriveds don't churn on every reload. Without
          // it, each `reloadModules` (every mutation, every watcher
          // full-event) flashed every submodule row's counts.
          if (!repoStatusEqual(entry.status, st) || !entry.index) {
            entry.status = st;
            entry.index = buildStatusIndex(st.entries, entry.info.path, entry.info.path);
          }
          entry.error = null;
          return;
        } catch (err) {
          const staleHandle =
            attempt === 0 &&
            entry.repoId === subRepoId &&
            describeError(err).includes("repo not open");
          if (!staleHandle) throw err;
          entry.repoId = null;
          openedRepoIds.delete(subRepoId);
        }
      } catch (err) {
        entry.error = describeError(err);
        entry.status = null;
        entry.index = null;
        return;
      } finally {
        entry.loading = false;
      }
    }
  }

  /**
   * Coalescing for watcher-driven per-submodule status loads: at most one
   * in-flight fetch per sub path with a trailing re-run when events land
   * mid-flight (the tabStore `refreshStatus` pattern). A burst of watcher
   * events touching a submodule would otherwise queue one full working-copy
   * scan per event — the heaviest command, multiplied.
   */
  const subLoadState = new Map<string, { inFlight: boolean; pending: boolean }>();

  function requestSubmoduleStatus(subPath: string): void {
    const state = subLoadState.get(subPath);
    if (!state) {
      subLoadState.set(subPath, { inFlight: true, pending: false });
      void loadSubmoduleStatus(subPath).finally(() => {
        const s = subLoadState.get(subPath);
        if (!s) return;
        if (s.pending) {
          s.pending = false;
          s.inFlight = true;
          void loadSubmoduleStatus(subPath).finally(() => {
            subLoadState.delete(subPath);
          });
        } else {
          subLoadState.delete(subPath);
        }
      });
      return;
    }
    state.pending = true;
  }

  function cleanupOpenedRepos(): void {
    for (const id of openedRepoIds) {
      if (!tabStore.tabs.some((t) => t.id === id)) {
        // Best-effort teardown: the handle may already be gone ("repo not
        // open") after a routine repo switch — never surface that rejection.
        evictStatusCounts(id);
        void closeRepo(id).catch(() => {});
      }
    }
    openedRepoIds.clear();
  }

  async function reloadModules(manual = false): Promise<void> {
    if (!repoId) {
      moduleToken++;
      moduleList = [];
      moduleError = null;
      moduleLoading = false;
      hasSubmodules = false;
      submodulesMap = {};
      return;
    }
    const token = ++moduleToken;
    // `moduleLoading` spins + disables the header refresh button, so
    // only manual refreshes (and the first load, before anything is on
    // screen) raise it. Background reloads — every mutation and
    // watcher full-event — used to flash the spinner and lock the
    // button several times per operation.
    if (manual || moduleList.length === 0) moduleLoading = true;
    try {
      const list = await listSubmodules(repoId);
      if (token !== moduleToken) return;
      moduleList = list;
      moduleError = null;
      hasSubmodules = list.length > 0;

      const nextMap: Record<string, SubmoduleData> = {};
      for (const info of list) {
        const subRoot = modulePath(info);
        const existing = submodulesMap[info.path];
        nextMap[info.path] = {
          info,
          repoId: existing?.repoId ?? null,
          root: subRoot,
          status: existing?.status ?? null,
          index: existing?.index ?? null,
          // Every initialized module refetches below, so a fresh map entry
          // starts as loading — never reuse `initialized` as a pseudo-
          // loading flag here. A previous ERROR is preserved until the
          // refetch resolves (success clears it in loadSubmoduleStatus):
          // clearing it here while `status` is still null and `loading`
          // false left no template branch rendering — the accordion
          // body collapsed to zero height for the whole refetch, then
          // popped back, shoving everything below it.
          loading: existing ? existing.loading : info.initialized,
          error: existing?.error ?? null,
        };
      }
      submodulesMap = nextMap;

      await Promise.all(
        list.map(async (info) => {
          if (!info.initialized) return;
          await loadSubmoduleStatus(info.path);
        }),
      );
    } catch (err) {
      if (token !== moduleToken) return;
      moduleError = describeError(err);
    } finally {
      if (token === moduleToken) moduleLoading = false;
    }
  }

  // Repo switch = new submodule list. Manual refresh / mutations reload it
  // explicitly; untracked so tabStore.tabs mutations don't trigger reloads.
  $effect(() => {
    void repoId;
    untrack(() => {
      cleanupOpenedRepos();
      void reloadModules();
    });
  });

  $effect(() => {
    // Parent-repo reloads coalesce like FilesPanel's tree refresh: a burst
    // of watcher events (or one touching several submodules) reloads the
    // module list + every submodule status once, not once per event.
    let moduleReloadTimer: ReturnType<typeof setTimeout> | null = null;
    const unregister = onRepoChange({
      handle: (change) => {
        if (change.repo_id === repoId) {
          if (
            change.full ||
            change.paths.some(
              (p) => p === ".gitmodules" || moduleByPath.has(p),
            )
          ) {
            if (moduleReloadTimer) clearTimeout(moduleReloadTimer);
            moduleReloadTimer = setTimeout(() => {
              moduleReloadTimer = null;
              void reloadModules();
            }, 400);
          }
          return;
        }
        for (const [subPath, entry] of Object.entries(submodulesMap)) {
          if (entry.repoId && change.repo_id === entry.repoId) {
            requestSubmoduleStatus(subPath);
          }
        }
      },
    });
    // The pending debounce must die with the panel (FilesPanel's cleanup
    // pattern): left armed it would still fire reloadModules() IPC after
    // unmount, against a repo that may since have been closed.
    return () => {
      if (moduleReloadTimer) clearTimeout(moduleReloadTimer);
      unregister();
    };
  });

  $effect(() => {
    return () => {
      cleanupOpenedRepos();
    };
  });

  function refreshAll(): void {
    onAfterMutation?.();
    // User-initiated (header refresh, commit completion): the refresh
    // button may spin for this one.
    void reloadModules(true);
  }

  const selectedSet = $derived(new Set(selected));

  /** Whether the row (by key) is in the multi-selection. */
  function isSelected(key: string): boolean {
    return selectedSet.has(key);
  }

  // Selection changes reuse the same keys until a status index changes.
  const liveKeys = $derived.by(() => {
    const keys = new Set<string>();
    if (index) for (const row of index.rows) keys.add(row.key);
    if (hasSubmodules) {
      for (const info of moduleList) {
        const sub = submodulesMap[info.path];
        if (sub?.index) for (const row of sub.index.rows) keys.add(row.key);
      }
    }
    return keys;
  });

  /**
   * Stage/unstage remaps queued by mutations: once the refreshed status
   * arrives, selected keys flip section (a staged file moves Changes →
   * Staged Changes) so the selection follows the files, VS Code style.
   *
   * Each remap is tied to the mutation that queued it (registry #12): it
   * applies only on the refresh following a successful mutation — a
   * failed stage drops its remaps instead of letting an unrelated
   * watcher refresh apply them later.
   */
  interface PendingRemap {
    prefix?: string;
    paths: ReadonlySet<string>;
    unstage: boolean;
    /** null while the mutation runs; its result afterwards. */
    ok: boolean | null;
  }
  let pendingRemaps: PendingRemap[] = [];

  /** Queues remaps tied to the mutation about to run. */
  function queueRemaps(
    entries: Array<Omit<PendingRemap, "ok">>,
  ): PendingRemap[] {
    const tracked: PendingRemap[] = entries.map((entry) => ({
      ...entry,
      ok: null,
    }));
    pendingRemaps.push(...tracked);
    return tracked;
  }

  /** Resolves one mutation's remaps; failures drop them immediately. */
  function settleRemaps(remaps: PendingRemap[], ok: boolean): void {
    for (const remap of remaps) remap.ok = ok;
    if (!ok) {
      pendingRemaps = pendingRemaps.filter(
        (remap) => !remaps.includes(remap),
      );
    }
  }

  // Runs on every status refresh: apply the remaps of settled successful
  // mutations, then drop keys whose rows vanished (discarded, committed
  // elsewhere, filtered out upstream).
  $effect(() => {
    const applicable = pendingRemaps.filter((remap) => remap.ok === true);
    if (applicable.length > 0) {
      pendingRemaps = pendingRemaps.filter((remap) => remap.ok !== true);
    }
    if (selected.length === 0) return;
    if (liveKeys.size === 0 && applicable.length === 0) return;
    let next = selected;
    for (const remap of applicable) {
      next = remapSelection(next, remap.paths, remap.unstage, liveKeys, remap.prefix);
    }
    next = pruneSelection(next, liveKeys);
    const changed =
      next.length !== selected.length ||
      next.some((key, i) => key !== selected[i]);
    if (changed) selected = next;
  });

  function focusRow(key: string, index: number): void {
    focused = { key, index };
    const mounted = rowEls.get(key);
    if (mounted?.isConnected) {
      mounted.focus({ preventScroll: true });
      const element = treeElement;
      if (element) {
        const elRect = mounted.getBoundingClientRect();
        const treeRect = element.getBoundingClientRect();
        if (elRect.top < treeRect.top + STATUS_SECTION_HEIGHT) {
          element.scrollTop -= treeRect.top + STATUS_SECTION_HEIGHT - elRect.top;
        } else if (elRect.bottom > treeRect.bottom) {
          element.scrollTop += elRect.bottom - treeRect.bottom;
        }
      }
      return;
    }

    const element = treeElement;
    if (!element) return;

    const rowTop = walkTreeSections<number>(
      (_boundsKey, items, rowsTop, isCollapsed) => {
        if (isCollapsed) return undefined;
        // Item index (folder rows count) — heights are uniform.
        const idx = items.findIndex(
          (item) => item.type === "file" && item.row.key === key,
        );
        return idx !== -1 ? rowsTop + idx * STATUS_ROW_HEIGHT : undefined;
      },
    );
    if (rowTop === undefined) return;

    const stickyTop = element.scrollTop + STATUS_SECTION_HEIGHT;
    const viewportBottom = element.scrollTop + element.clientHeight;
    if (rowTop < stickyTop) {
      element.scrollTop = Math.max(0, rowTop - STATUS_SECTION_HEIGHT);
    } else if (rowTop + STATUS_ROW_HEIGHT > viewportBottom) {
      element.scrollTop = rowTop + STATUS_ROW_HEIGHT - element.clientHeight;
    }
    treeScrollTop = element.scrollTop;
    treeViewportHeight = Math.max(1, element.clientHeight);
    syncTreeWindows();
    requestAnimationFrame(() => rowEls.get(key)?.focus({ preventScroll: true }));
  }

  /**
   * Scroll/focus salvage across tree-container swaps: the multi-repo
   * (submodule) and single-repo markups are separate branches, and the
   * clean/filter-empty states replace the tree with EmptyState — each
   * swap destroyed the scroll container, resetting scrollTop to 0 and
   * dropping focus to <body>. The destroy handler parks scrollTop +
   * the focused row key (scoped to the repo they belong to, so a repo
   * switch never inherits another repo's position); the next mount
   * restores both.
   */
  let savedTreeScrollTop = 0;
  let savedTreeScrollRepoId: string | null = null;
  let savedTreeFocusKey: string | null = null;

  function trackTreeViewport(node: HTMLDivElement) {
    treeElement = node;
    const currentRepoId = repoId ?? null;
    if (savedTreeScrollRepoId === currentRepoId && savedTreeScrollTop > 0) {
      node.scrollTop = savedTreeScrollTop;
    }
    const restoreFocusKey =
      savedTreeScrollRepoId === currentRepoId ? savedTreeFocusKey : null;
    if (restoreFocusKey) {
      requestAnimationFrame(() => {
        if (document.activeElement === document.body) {
          rowEls.get(restoreFocusKey)?.focus({ preventScroll: true });
        }
      });
    }
    let rafId = 0;
    const syncFromNode = () => {
      treeScrollTop = node.scrollTop;
      treeViewportHeight = Math.max(1, node.clientHeight);
      syncTreeWindows();
    };
    const onResize = () => {
      treeViewportHeight = Math.max(1, node.clientHeight);
      syncTreeWindows();
    };
    const onScroll = () => {
      if (rafId !== 0) return;
      rafId = requestAnimationFrame(() => {
        rafId = 0;
        syncFromNode();
      });
    };
    const observer = new ResizeObserver(onResize);
    observer.observe(node);
    node.addEventListener("scroll", onScroll, { passive: true });
    syncFromNode();
    return {
      destroy() {
        if (rafId !== 0) {
          cancelAnimationFrame(rafId);
          rafId = 0;
        }
        observer.disconnect();
        node.removeEventListener("scroll", onScroll);
        if (treeElement === node) treeElement = undefined;
        // Park position for the likely remount (branch swap). A tree
        // with no scrollable overflow (clean/empty) parks 0 — there is
        // no meaningful position to restore into the next dirty tree.
        savedTreeScrollRepoId = repoId ?? null;
        savedTreeScrollTop =
          node.scrollHeight > node.clientHeight ? node.scrollTop : 0;
        const active = document.activeElement as HTMLElement | null;
        savedTreeFocusKey =
          active && node.contains(active) ? (active.dataset.rowKey ?? null) : null;
      },
    };
  }

  function shortSha(sha: string | null): string {
    return sha === null || sha === "" ? "—" : sha.slice(0, 7);
  }

  /** `splitPath` keeps the separator; rows show the folder without it. */
  function dirText(dir: string): string {
    return dir.replace(/[\\/]+$/, "");
  }

  /** Change-kind letter color, mapped straight to the app status tokens
   *  (replaces the former `k-*` scoped classes). */
  const KIND_COLOR: Record<string, string> = {
    added: "text-[color:var(--app-added)]",
    deleted: "text-[color:var(--app-deleted)]",
    modified: "text-[color:var(--app-modified)]",
    renamed: "text-[color:var(--app-renamed)]",
    copied: "text-[color:var(--app-renamed)]",
    typechanged: "text-[color:var(--app-modified)]",
    ignored: "text-muted-foreground",
    untracked: "text-[color:var(--app-untracked)]",
    conflicted: "text-[color:var(--app-conflicted)]",
  };

  function kindColorClass(kind: ChangeKind): string {
    return KIND_COLOR[kind] ?? "text-[color:var(--app-modified)]";
  }

  /** Submodule tag tone color (`submoduleDisplay().tone` → status token). */
  function toneColorClass(tone: "clean" | "dirty" | "danger"): string {
    return tone === "dirty"
      ? "text-[color:var(--app-modified)]"
      : tone === "danger"
        ? "text-[color:var(--app-deleted)]"
        : "";
  }

  /** Absolute worktree path of a submodule (portable separator). */
  function modulePath(info: SubmoduleInfo): string {
    return `${root.replace(/[\\/]+$/, "")}/${info.path}`;
  }

  function moduleTitle(info: SubmoduleInfo): string {
    const display = submoduleDisplay(info);
    const lines = [info.path, display.detail];
    if (info.url) lines.push(info.url);
    lines.push(
      `HEAD ${shortSha(info.head_sha)} · recorded ${shortSha(info.recorded_sha)}`,
    );
    return lines.join("\n");
  }

  function rowTitle(row: StatusRow, info: SubmoduleInfo | undefined): string {
    const lines = [row.entry.path, kindLabel(row.kind)];
    if (row.entry.old_path) lines.push(`from ${row.entry.old_path}`);
    if (info) lines.push(`Submodule: ${submoduleDisplay(info).detail}`);
    if (row.section === "ignored") lines.push("Ignored by .gitignore");
    else if (row.section === "staged") lines.push("S unstage · D discard");
    else if (row.kind !== "conflicted") lines.push("S stage · D discard");
    return lines.join("\n");
  }

  function rowAriaLabel(row: StatusRow, info: SubmoduleInfo | undefined): string {
    const parts = [row.entry.path, kindLabel(row.kind)];
    if (row.entry.old_path) parts.push(`renamed from ${row.entry.old_path}`);
    if (info) parts.push(`submodule, ${submoduleDisplay(info).detail}`);
    return parts.join(", ");
  }

  async function openSubmodule(info: SubmoduleInfo): Promise<void> {
    if (!info.initialized) {
      toast("Submodule is not initialized — update it first", {
        kind: "error",
      });
      return;
    }
    if (!root) {
      toast("This view has no worktree path", { kind: "error" });
      return;
    }
    try {
      await openTab(modulePath(info));
    } catch (err) {
      toast(`Open failed: ${describeError(err)}`, { kind: "error" });
    }
  }

  async function updateSubmodule(info: SubmoduleInfo): Promise<void> {
    if (!repoId || moduleBusy !== null) return;
    moduleBusy = info.path;
    try {
      await submoduleUpdate(repoId, info.path, !info.initialized, false);
      toast(
        info.initialized
          ? `Updated submodule ${info.path}`
          : `Initialized submodule ${info.path}`,
        { kind: "success" },
      );
      onAfterMutation?.();
      await reloadModules();
    } catch (err) {
      // Byte-identical to the op store's toast (backend kind "submodule"):
      // the store coalesces repeats, so any wording difference here would
      // stack a second toast for the same failure.
      toast(`Submodule failed: ${describeError(err)}`, { kind: "error" });
    } finally {
      moduleBusy = null;
    }
  }

  async function syncSubmodule(info: SubmoduleInfo): Promise<void> {
    if (!repoId || moduleBusy !== null) return;
    moduleBusy = info.path;
    try {
      await submoduleSync(repoId, info.path);
      toast(`Synced submodule ${info.path}`, { kind: "success" });
      await reloadModules();
    } catch (err) {
      // Same op-store byte-identity as updateSubmodule above.
      toast(`Submodule failed: ${describeError(err)}`, { kind: "error" });
    } finally {
      moduleBusy = null;
    }
  }

  /**
   * Plain click: select + open (submodule tab, conflict editor, or diff).
   * Ctrl: toggle in the selection (no open). Shift: extend the range from
   * the anchor (no open). All VS Code list behaviors.
   *
   * The row's section decides the diff scope: Staged Changes rows stream
   * HEAD→index, Changes rows index→worktree. Submodule rows are built from
   * the submodule's own status index, so the same rule transfers — the sides
   * are resolved against the submodule repo.
   */
  function openRow(row: StatusRow): void {
    // Ignored rows have no diff — opening one goes to the file itself.
    if (row.section === "ignored") {
      openFileRow(row);
      return;
    }
    const scope = diffScopeForSection(row.section);
    if (row.submodulePath) {
      const sub = submodulesMap[row.submodulePath];
      if (sub && sub.repoId) {
        onOpenDiff(
          row.entry,
          sub.repoId,
          sub.root,
          sub.info.name || sub.info.path,
          scope,
        );
        return;
      }
    }
    const info = moduleByPath.get(row.entry.path);
    if (info) {
      void openSubmodule(info);
      return;
    }
    if (row.kind === "conflicted" && onOpenConflict !== undefined) {
      onOpenConflict(row.entry);
    } else {
      onOpenDiff(row.entry, undefined, undefined, undefined, scope);
    }
  }

  function onRowClick(event: MouseEvent, row: StatusRow, rowIndex: number): void {
    if ((event.target as HTMLElement).closest(".row-actions, .ignore-wrap")) {
      return;
    }
    focused = { key: row.key, index: rowIndex };
    if (event.shiftKey) {
      selected = rangeSelection(visibleRows, anchorIndex, rowIndex);
      return;
    }
    anchorIndex = rowIndex;
    if (event.ctrlKey || event.metaKey) {
      selected = toggleSelection(selected, row.key);
    } else {
      selected = [row.key];
      openRow(row);
    }
  }

  /** The undo-stack label for a stage/unstage action ("stage 3 files"). */
  function undoStageLabel(stagedCount: number, unstagedCount: number): string {
    const noun = (n: number): string => `${n} ${n === 1 ? "file" : "files"}`;
    if (stagedCount > 0 && unstagedCount > 0) {
      return `stage/unstage of ${noun(stagedCount + unstagedCount)}`;
    }
    return unstagedCount > 0 ? `unstage ${noun(unstagedCount)}` : `stage ${noun(stagedCount)}`;
  }

  /**
   * Row action (hover button, context menu, `s`): Staged rows unstage,
   * Changes rows stage. VS Code applies it to the whole selection when the
   * target row is part of it — a selection spanning both groups stages and
   * unstages in one go, each file in its own direction. The visual state
   * follows the refreshed status once the async mutation lands.
   */
  function stageAction(row: StatusRow, event?: MouseEvent): void {
    event?.stopPropagation();
    if (row.kind === "conflicted" || row.section === "ignored") return;
    const targetRepoId = row.submodulePath
      ? submodulesMap[row.submodulePath]?.repoId
      : repoId;
    if (!targetRepoId || mutating) return;

    const targets = actionRows(row, selected, visibleRows).filter(
      (t) => t.section !== "ignored",
    );
    const byRepo = new Map<string | undefined, StatusRow[]>();
    for (const t of targets) {
      const key = t.submodulePath;
      const list = byRepo.get(key) ?? [];
      list.push(t);
      byRepo.set(key, list);
    }

    for (const [subPath, repoTargets] of byRepo.entries()) {
      const rid = subPath ? submodulesMap[subPath]?.repoId : repoId;
      if (!rid) continue;
      const actions = selectionActions(repoTargets);
      const paths = [...actions.unstage, ...actions.stage];
      if (paths.length === 0) continue;
      const queued: Array<Omit<PendingRemap, "ok">> = [];
      if (actions.unstage.length > 0) {
        queued.push({ prefix: subPath ?? "", paths: new Set(actions.unstage), unstage: true });
      }
      if (actions.stage.length > 0) {
        queued.push({ prefix: subPath ?? "", paths: new Set(actions.stage), unstage: false });
      }
      const remaps = queueRemaps(queued);
      const hasModule = !subPath && paths.some((path) => moduleByPath.has(path));
      // "Stage" covers both directions: the backend enqueues unstage as the
      // same "stage" op kind, so the op store's toast says "Stage failed".
      // One request carries both directions (`also_unstage` = the unstages,
      // applied opposite to the primary stage) so a failure reports exactly
      // how many targets landed instead of racing two concurrent calls.
      void mutate(
        "Stage",
        () =>
          stage(rid, {
            targets: actions.stage.map((file) => ({ file })),
            unstage: false,
            also_unstage: actions.unstage.map((file) => ({ file })),
          }),
      ).then((ok) => {
        settleRemaps(remaps, ok);
        if (ok) {
          // Reversible → the UI-undo stack (ctrl+z inverts the selection).
          pushUndoAction(rid, {
            kind: "stage",
            staged: actions.stage,
            unstaged: actions.unstage,
            label: undoStageLabel(actions.stage.length, actions.unstage.length),
          });
          if (subPath) {
            onAfterMutation?.();
            void reloadModules();
          } else {
            if (hasModule) void reloadModules();
          }
        }
      });
    }
  }

  function stageAllSubmodule(subPath: string, unstage: boolean): void {
    const sub = submodulesMap[subPath];
    if (!sub || !sub.repoId) return;
    if (unstage) {
      const remaps = queueRemaps(
        (sub.index?.bySection.staged ?? []).map((r) => ({
          prefix: subPath,
          paths: new Set([r.entry.path]),
          unstage: true,
        })),
      );
      void mutate("Stage", () => stageAll(sub.repoId!, true)).then((ok) => {
        settleRemaps(remaps, ok);
        if (ok) {
          onAfterMutation?.();
          void reloadModules();
        }
      });
    } else {
      const idx = sub.index;
      if (!idx) return;
      const files = idx.bySection.changes
        .filter((r) => r.kind !== "conflicted")
        .map((r) => ({ file: r.entry.path }));
      if (files.length === 0) return;
      const remaps = queueRemaps([
        {
          prefix: subPath,
          paths: new Set(files.map((f) => f.file)),
          unstage: false,
        },
      ]);
      void mutate("Stage", () =>
        stage(sub.repoId!, { targets: files, unstage: false }),
      ).then((ok) => {
        settleRemaps(remaps, ok);
        if (ok) {
          onAfterMutation?.();
          void reloadModules();
        }
      });
    }
  }

  function stageSubmoduleSection(
    subPath: string,
    sectionId: SectionId,
    event: MouseEvent,
  ): void {
    event.stopPropagation();
    if (sectionId === "ignored") return;
    const sub = submodulesMap[subPath];
    if (!sub || !sub.repoId) return;
    const unstage = sectionId === "staged";
    const subIdx = sub.index;
    if (!subIdx) return;
    const rows = subIdx.bySection[sectionId].filter(
      (r) => r.kind !== "conflicted",
    );
    if (rows.length === 0) return;
    const remaps = queueRemaps([
      {
        prefix: subPath,
        paths: new Set(rows.map((r) => r.entry.path)),
        unstage,
      },
    ]);
    void mutate(
      "Stage",
      () =>
        stage(sub.repoId!, {
          targets: rows.map((r) => ({ file: r.entry.path })),
          unstage,
        }),
    ).then((ok) => {
      settleRemaps(remaps, ok);
      if (ok) {
        onAfterMutation?.();
        void reloadModules();
      }
    });
  }

  /** Section-header action: stage Changes or unstage Staged Changes. */
  function stageSection(section: StatusSectionView, event: MouseEvent): void {
    event.stopPropagation();
    if (section.id === "ignored" || !repoId) return;
    const unstage = section.id === "staged";
    const rows = section.rows.filter((row) => row.kind !== "conflicted");
    if (rows.length === 0) return;
    const remaps = queueRemaps([
      {
        prefix: "",
        paths: new Set(rows.map((row) => row.entry.path)),
        unstage,
      },
    ]);
    const hasModule = rows.some((row) => moduleByPath.has(row.entry.path));
    void mutate(
      "Stage",
      () =>
        stage(repoId, {
          targets: rows.map((row) => ({ file: row.entry.path })),
          unstage,
        }),
    ).then((ok) => {
      settleRemaps(remaps, ok);
      if (ok && hasModule) void reloadModules();
    });
  }

  /**
   * Toolbar action. Unstage goes through `stage_all` (index := HEAD); stage
   * targets every non-conflicted Changes row explicitly so conflicts are
   * never auto-resolved by `git add -A`.
   */
  function onStageAll(unstage: boolean): void {
    if (!repoId) return;
    if (unstage) {
      const source = index;
      const remaps = queueRemaps(
        (source?.bySection.staged ?? []).map((row) => ({
          prefix: "",
          paths: new Set([row.entry.path]),
          unstage: true,
        })),
      );
      void mutate("Stage", () => stageAll(repoId, true)).then(
        (ok) => {
          settleRemaps(remaps, ok);
          if (ok && moduleList.length > 0) void reloadModules();
        },
      );
      return;
    }
    const source = index;
    if (source === null) return;
    const paths = new Set<string>();
    for (const row of source.bySection.changes) {
      const path = row.entry.path;
      if (row.kind !== "conflicted") paths.add(path);
    }
    if (paths.size === 0) return;
    const remaps = queueRemaps([{ prefix: "", paths, unstage: false }]);
    const files = [...paths];
    const hasModule = files.some((path) => moduleByPath.has(path));
    void mutate("Stage", () =>
      stage(repoId, {
        targets: files.map((file) => ({ file })),
        unstage: false,
      }),
    ).then((ok) => {
      settleRemaps(remaps, ok);
      if (ok && hasModule) void reloadModules();
    });
  }

  /**
   * Runs one staging/discard mutation: refresh on success, error toast on
   * failure. `opLabel` is the op-store kind label ("Stage", "Discard") —
   * the backend enqueues every one of these as an op, so the op store
   * already toasts `${kindLabel(kind)} failed: <error>` on failure. This
   * toast must be byte-identical to it: the toast store coalesces repeat
   * messages, and any wording difference (file counts, "Unstage …") stacks
   * a second, confusing toast for the same failure instead.
   */
  async function mutate(
    opLabel: string,
    run: () => Promise<void>,
  ): Promise<boolean> {
    mutating = true;
    try {
      await run();
      onAfterMutation?.();
      return true;
    } catch (err) {
      toast(`${opLabel} failed: ${describeError(err)}`, { kind: "error" });
      return false;
    } finally {
      mutating = false;
    }
  }

  // -- menus -----------------------------------------------------------------

  // -- PanelHeader filter (plan §6.5) ------------------------------------------

  /** Shows the filter input (if hidden) and focuses it once mounted. */
  async function openFilter(): Promise<void> {
    filterOn = true;
    await tick();
    filterInputEl?.focus();
  }

  /** PanelHeader filter toggle: off also drops the query and kind chips. */
  async function toggleFilter(next: boolean): Promise<void> {
    filterOn = next;
    if (!next) {
      filterText = "";
      filterKinds = [];
      return;
    }
    await openFilter();
  }

  /** Toggles one kind chip (task 1.4; session-only, see `filterKinds`). */
  function toggleKindFilter(kind: StatusKindFilter): void {
    filterKinds = filterKinds.includes(kind)
      ? filterKinds.filter((k) => k !== kind)
      : [...filterKinds, kind];
  }

  // Ctrl+F follows focus (the keybinds engine owns the combo globally —
  // see the `diff.find` command): inside this panel it filters changes.
  // Keep-alive mounting means several instances are live, so the focus
  // guard picks the one the user is working in.
  $effect(() => {
    return onUiEvent("status-filter", () => {
      if (!panelEl?.contains(document.activeElement)) return;
      void openFilter();
    });
  });

  /**
   * Right-click, kebab button and Menu-key entry point share one menu. VS
   * Code syncs the selection first — opening the menu on an unselected row
   * collapses the selection to that row — and every command then acts on the
   * whole selection; per-file extras (ignore, history, submodule ops) stay
   * single-selection only.
   */
  function syncRowSelection(row: StatusRow): void {
    if (isSelected(row.key)) return;
    selected = [row.key];
    const at = visibleRows.findIndex((r) => r.key === row.key);
    anchorIndex = at === -1 ? 0 : at;
    focused = { key: row.key, index: at };
  }

  /**
   * Repo-relative and absolute worktree paths for one row. Submodule rows
   * are relative to the superproject (`<module path>/<file>`); the absolute
   * path anchors at the module's own worktree root.
   */
  function copyPathsFor(row: StatusRow): { rel: string; abs: string } {
    if (row.submodulePath) {
      const subRoot =
        submodulesMap[row.submodulePath]?.root ??
        `${root.replace(/[\\/]+$/, "")}/${row.submodulePath}`;
      return {
        rel: `${row.submodulePath}/${row.entry.path}`,
        abs: `${subRoot.replace(/[\\/]+$/, "")}/${row.entry.path}`,
      };
    }
    return {
      rel: row.entry.path,
      abs: `${root.replace(/[\\/]+$/, "")}/${row.entry.path}`,
    };
  }

  /**
   * Open File (task 1.6): main-repo rows ride the typed UI bus the Files
   * workspace already listens to (`files-open-path` → RepoView's
   * `openWorkdirFile`), so no new prop/channel is needed. Submodule rows
   * belong to another tab's workspace (their handler would no-op unless
   * that tab is mounted), so they fall back to the OS opener on the
   * absolute path.
   */
  function openFileRow(row: StatusRow): void {
    if (!row.submodulePath && repoId) {
      emitUiEvent("files-open-path", { repoId, path: row.entry.path });
      return;
    }
    const paths = copyPathsFor(row);
    void openPath(paths.abs).catch((err) =>
      toast(`Open failed: ${describeError(err)}`, { kind: "error" }),
    );
  }

  /** Reveal in Explorer (task 1.6): self-contained plugin-opener call on
   *  the row's absolute path (the TabStrip pattern). */
  async function revealRow(row: StatusRow): Promise<void> {
    const paths = copyPathsFor(row);
    try {
      await revealItemInDir(paths.abs);
    } catch (err) {
      toast(`Reveal failed: ${describeError(err)}`, { kind: "error" });
    }
  }

  function rowMenuEntries(row: StatusRow): MenuEntry[] {
    const rid = row.submodulePath
      ? submodulesMap[row.submodulePath]?.repoId
      : repoId;
    if (!rid) return [];

    // Ignored rows have no stage/discard/stash actions — the menu is just
    // the file affordances (task 1.7).
    if (row.section === "ignored") {
      const paths = copyPathsFor(row);
      return [
        {
          id: "open-file",
          label: "Open File",
          run: () => openFileRow(row),
        },
        {
          id: "reveal",
          label: "Reveal in Explorer",
          run: () => void revealRow(row),
        },
        { separator: true },
        {
          id: "copy-path",
          label: "Copy Path",
          run: () => void copyText(paths.rel),
        },
        {
          id: "copy-absolute-path",
          label: "Copy Absolute Path",
          run: () => void copyText(paths.abs),
        },
      ];
    }
    // Ignored rows never take part in stage/unstage/discard/stash actions,
    // even when an expanded Ignored group put them in the selection.
    const targets = actionRows(row, selected, visibleRows).filter(
      (t) => t.section !== "ignored",
    );
    const actions = selectionActions(targets);
    const entries: MenuEntry[] = [];

    if (actions.unstage.length > 0) {
      entries.push({
        id: "unstage",
        label: countLabel("Unstage", actions.unstage.length),
        run: () => stageAction(row),
      });
    }
    if (actions.stage.length > 0) {
      entries.push({
        id: "stage",
        label: countLabel("Stage", actions.stage.length),
        run: () => stageAction(row),
      });
    }

    const discardable = discardableRows(targets);
    if (discardable.length > 0) {
      // One backend discard serves all three shapes (task 1.6): untracked
      // targets are deleted, staged targets reset index + worktree, the
      // rest discard working-tree changes. The label (and the confirm
      // dialog copy) names the shape the selection actually is.
      const allUntracked = discardable.every((r) => r.kind === "untracked");
      const allStaged = discardable.every((r) => r.section === "staged");
      entries.push({
        id: allUntracked ? "delete" : "discard",
        label: allUntracked
          ? discardable.length > 1
            ? `Delete ${discardable.length} untracked files…`
            : "Delete file…"
          : allStaged
            ? discardable.length > 1
              ? `Discard staged changes in ${discardable.length} files…`
              : "Discard staged changes…"
            : discardable.length > 1
              ? `Discard changes in ${discardable.length} files…`
              : "Discard changes…",
        danger: true,
        run: () => {
          discardCandidates = discardable;
          // Same confirm-skip as the hover button / `d` path: with the
          // "confirm before discard" setting off, discard immediately.
          if (!confirmDiscardEnabled) void onDiscardConfirmed();
        },
      });
    }

    // Multi-select stash: pushes ONLY the selected paths (git stash push
    // <pathspec>). Submodule rows stash inside their own repo — excluded
    // here; the menu keeps one repo per invocation (this panel's repo).
    const stashPaths = stashablePaths(targets);
    if (stashPaths.length > 0) {
      entries.push({
        id: "stash-selected",
        label: countLabel("Stash selected", stashPaths.length),
        run: () => {
          stashTargetPaths = stashPaths;
          stashTargetMessage = "";
          stashTargetIncludeUntracked = true;
        },
      });
    }

    const single = targets.length === 1 ? targets[0]! : null;
    if (single !== null) {
      const info = !single.submodulePath
        ? moduleByPath.get(single.entry.path)
        : undefined;
      if (info) {
        entries.push({ separator: true });
        if (info.initialized) {
          entries.push({
            id: "module-open",
            label: "Open submodule",
            run: () => void openSubmodule(info),
          });
        }
        entries.push(
          {
            id: "module-update",
            label: info.initialized
              ? "Update submodule"
              : "Initialize and update submodule",
            run: () => void updateSubmodule(info),
          },
          {
            id: "module-sync",
            label: "Sync submodule URL",
            run: () => void syncSubmodule(info),
          },
          { separator: true },
          {
            id: "open-diff",
            label: "Open gitlink diff",
            run: () =>
              onOpenDiff(
                single.entry,
                undefined,
                undefined,
                undefined,
                diffScopeForSection(single.section),
              ),
          },
        );
      } else {
        if (single.kind === "untracked") {
          for (const choice of choicesFor(single.entry.path)) {
            entries.push({
              id: `ignore-${choice.label}`,
              label: `Ignore ${choice.label} (${choice.pattern})`,
              run: () => void onIgnore(choice, single),
            });
          }
          if (!single.submodulePath) {
            entries.push({
              id: "ignore-templates",
              label: "Ignore templates…",
              run: () => (galleryOpen = true),
            });
          }
        }
        entries.push(
          {
            id: "open-file",
            label: "Open File",
            run: () => openFileRow(single),
          },
          // A deleted worktree file has nothing to reveal.
          ...(single.kind !== "deleted"
            ? [
                {
                  id: "reveal",
                  label: "Reveal in Explorer",
                  run: () => void revealRow(single),
                } as MenuEntry,
              ]
            : []),
          {
            id: "history",
            label: "File history",
            run: () =>
              void openPanelPopout(
                "filehistory",
                rid,
                `History: ${single.entry.path}`,
                { path: single.entry.path },
              ),
          },
          {
            id: "open",
            label: "Open diff",
            run: () => openRow(single),
          },
        );
      }
      const paths = copyPathsFor(single);
      entries.push(
        { separator: true },
        {
          id: "copy-path",
          label: "Copy Path",
          run: () => void copyText(paths.rel),
        },
        {
          id: "copy-absolute-path",
          label: "Copy Absolute Path",
          run: () => void copyText(paths.abs),
        },
      );
    }
    return entries;
  }

  /** Context-menu event: sync the selection, then open beside the pointer. */
  function rowMenu(event: MouseEvent, row: StatusRow): void {
    syncRowSelection(row);
    showMenuAt(event, rowMenuEntries(row));
  }

  /**
   * Kebab button / Menu key: open the same menu anchored to the row.
   * Keyboard users reach it with the Menu key (or Shift+F10) on a focused
   * row — the hover buttons alone are not a keyboard path.
   */
  function openRowMenu(row: StatusRow): void {
    syncRowSelection(row);
    const entries = rowMenuEntries(row);
    if (entries.length === 0) return;
    const el = rowEls.get(row.key);
    const rect = el?.getBoundingClientRect();
    contextMenu.show(
      rect ? rect.right : window.innerWidth / 2,
      rect ? rect.bottom : window.innerHeight / 2,
      entries,
    );
  }

  /** Extra submodule row menu (modules not represented in git status). */
  function submoduleMenu(event: MouseEvent, info: SubmoduleInfo): void {
    if (!repoId) return;
    const entries: MenuEntry[] = [];
    if (info.initialized) {
      entries.push({
        id: "module-open",
        label: "Open submodule",
        run: () => void openSubmodule(info),
      });
    }
    entries.push(
      {
        id: "module-update",
        label: info.initialized
          ? "Update submodule"
          : "Initialize and update submodule",
        run: () => void updateSubmodule(info),
      },
      {
        id: "module-sync",
        label: "Sync submodule URL",
        run: () => void syncSubmodule(info),
      },
      { separator: true },
      {
        id: "module-refresh",
        label: "Refresh submodules",
        run: () => void reloadModules(),
      },
    );
    showMenuAt(event, entries);
  }

  // -- discard / ignore gallery ------------------------------------------------

  let galleryOpen = $state(false);
  /** Rows pending a discard confirmation (whole files; checkpointed upstream). */
  let discardCandidates = $state<StatusRow[]>([]);
  // Live settings reads ($derived so toggling a setting mid-session takes
  // effect without remounting the panel).
  let confirmDiscardEnabled = $derived(appSettings.confirmDiscard);
  let checkpointsEnabled = $derived(appSettings.checkpointsEnabled);

  /**
   * Rows a discard may target: conflicted rows (resolution is an explicit
   * edit), ignored rows (nothing to discard — they are not changes) and
   * superproject gitlinks (they manage the submodule checkout, not a
   * working-tree diff) never discard — one filter shared by the row, menu,
   * `d`-key and section-header paths. Staged rows DO discard (task 1.6):
   * the backend resets index and worktree both, which the confirm dialog
   * copy calls out.
   */
  function isDiscardableRow(row: StatusRow): boolean {
    return (
      row.section !== "ignored" &&
      row.kind !== "conflicted" &&
      (row.submodulePath ? true : !moduleByPath.has(row.entry.path))
    );
  }

  function discardableRows(rows: StatusRow[]): StatusRow[] {
    // A path selected in both Staged Changes and Changes discards once.
    const seen = new Set<string>();
    return rows.filter((row) => {
      if (!isDiscardableRow(row)) return false;
      const key = `${row.submodulePath ?? ""}:${row.entry.path}`;
      if (seen.has(key)) return false;
      seen.add(key);
      return true;
    });
  }

  function hasDiscardableRows(rows: StatusRow[]): boolean {
    return rows.some(isDiscardableRow);
  }

  /**
   * Repo-relative paths a "Stash selected" push would target: this repo's
   * own (non-submodule) non-conflicted rows, deduped across the staged and
   * changes sections (one path can appear in both; the pathspec stashes
   * every change it has). Submodule rows are excluded — their paths are
   * relative to a different repository.
   */
  function stashablePaths(rows: StatusRow[]): string[] {
    const out: string[] = [];
    for (const row of rows) {
      if (row.section === "ignored") continue;
      if (row.kind === "conflicted" || row.submodulePath) continue;
      if (moduleByPath.has(row.entry.path)) continue;
      if (!out.includes(row.entry.path)) out.push(row.entry.path);
    }
    return out;
  }

  // -- "Stash selected" (pathspec stash push) ---------------------------------

  /** Paths of the pending stash-selected push (null = dialog closed). */
  let stashTargetPaths = $state<string[] | null>(null);
  let stashTargetMessage = $state("");
  let stashTargetIncludeUntracked = $state(true);
  let stashTargetBusy = $state(false);

  async function onStashSelectedConfirmed(): Promise<void> {
    const paths = stashTargetPaths;
    if (!repoId || !paths || paths.length === 0 || stashTargetBusy) return;
    stashTargetBusy = true;
    try {
      await stashPush(
        repoId,
        stashTargetMessage.trim() || undefined,
        false,
        stashTargetIncludeUntracked,
        paths,
      );
      stashTargetPaths = null;
      stashTargetMessage = "";
      toast(
        paths.length === 1
          ? `Stashed ${paths[0]}`
          : `Stashed ${paths.length} selected paths`,
        { kind: "success" },
      );
      await refreshStatus(repoId);
      onAfterMutation?.();
    } catch (err) {
      toast(`Stash failed: ${describeError(err)}`, { kind: "error" });
    } finally {
      stashTargetBusy = false;
    }
  }

  /**
   * Section-header action (Changes and Staged groups): discard every
   * discardable change in the section at once. Fills the same confirm
   * dialog — and honors the same confirm-skip setting — as the per-row
   * path; `onDiscardConfirmed` routes each row to its own repository.
   */
  function requestDiscardSection(
    section: StatusSectionView,
    event: MouseEvent,
  ): void {
    event.stopPropagation();
    if (!repoId || mutating) return;
    const candidates = discardableRows(section.rows);
    if (candidates.length === 0) return;
    discardCandidates = candidates;
    if (!confirmDiscardEnabled) void onDiscardConfirmed();
  }

  /**
   * Hover button / `d`: discard the selection when the target row is part
   * of it, otherwise just the row. Staged rows discard too (the backend
   * resets both sides — task 1.6); conflicted, ignored and submodule
   * gitlink rows never do. When the "confirm before discard" setting is
   * off, discards run immediately instead of opening the confirm dialog.
   */
  function requestDiscard(row: StatusRow, event?: MouseEvent): void {
    event?.stopPropagation();
    if (row.section === "ignored" || row.kind === "conflicted") {
      return;
    }
    if (!row.submodulePath && moduleByPath.has(row.entry.path)) return;
    const targetRepoId = row.submodulePath
      ? submodulesMap[row.submodulePath]?.repoId
      : repoId;
    if (!targetRepoId || mutating) return;

    discardCandidates = discardableRows(actionRows(row, selected, visibleRows));
    if (!confirmDiscardEnabled) {
      void onDiscardConfirmed();
    }
  }

  /** Discard confirmed: the backend snapshots a checkpoint first (unless
   * the "checkpoints for git changes" setting is off). */
  async function onDiscardConfirmed(): Promise<void> {
    const candidates = discardCandidates;
    if (candidates.length === 0) return;
    discardCandidates = [];

    const byRepo = new Map<string | undefined, StatusRow[]>();
    for (const c of candidates) {
      const list = byRepo.get(c.submodulePath) ?? [];
      list.push(c);
      byRepo.set(c.submodulePath, list);
    }

    for (const [subPath, repoCandidates] of byRepo.entries()) {
      const rid = subPath ? submodulesMap[subPath]?.repoId : repoId;
      if (!rid) continue;
      // A rename must discard both sides: the new path alone would leave
      // the old path's deletion staged (and `git checkout` would miss it).
      const targets = repoCandidates.flatMap((row) => {
        const list = [{ file: row.entry.path }];
        const old = row.entry.old_path;
        if (old && old !== row.entry.path) list.push({ file: old });
        return list;
      });
      // The discard is NOT directly reversible; with checkpoints on the
      // backend snapshots one first, and the UI-undo stack records
      // "restore checkpoint <id>" against it (a 1s clock slop absorbs the
      // second-resolution timestamp rounding).
      const discardStartedSec = Math.floor(Date.now() / 1000) - 1;
      await mutate(
        "Discard",
        async () => {
          // A non-null warning means the discard succeeded but the undo
          // checkpoint failed (e.g. no git identity) — surface it instead
          // of silently losing the undo point.
          const warning = await discard(rid, targets, {
            checkpoint: checkpointsEnabled,
          });
          if (warning) {
            toast(`Discarded, but the undo checkpoint failed: ${warning}`, {
              kind: "info",
            });
          }
        },
      ).then(async (ok) => {
        if (!ok || !checkpointsEnabled) return;
        try {
          const list = sortNewestFirst(await checkpoints(rid));
          const cp = list.find((entry) => entry.created_at >= discardStartedSec);
          if (cp) {
            pushUndoAction(rid, {
              kind: "checkpoint",
              checkpointId: cp.id,
              label: `discard — restore checkpoint ${cp.id.slice(0, 8)}`,
            });
          }
        } catch {
          // Checkpoint listing failed: the discard stands, just without a
          // UI-undo entry (the Undo panel still lists the checkpoint).
        }
      });
    }
    onAfterMutation?.();
    void reloadModules();
  }

  /**
   * VS Code list keyboard model: plain movement replaces the selection and
   * moves the anchor; Shift extends the range from the anchor; focus clamps
   * at the ends (no wraparound). Ctrl+A selects all; Space toggles the
   * focused row without disturbing the rest; Enter opens without touching
   * the selection; `s` stages/unstages and `d` discards the selection.
   */
  function onTreeKeydown(event: KeyboardEvent): void {
    // The Ignore quick-add controls handle their own keys (Enter/Space must
    // not bubble into row open/toggle).
    if ((event.target as HTMLElement).closest(".ignore-wrap")) return;
    const rows = visibleRows;
    if (rows.length === 0) return;
    const base = Math.max(0, focusedIndex);

    const pageRows = Math.max(
      1,
      Math.floor(treeViewportHeight / STATUS_ROW_HEIGHT) - 1,
    );
    let next: number | null = null;
    if (event.key === "ArrowDown") next = Math.min(base + 1, rows.length - 1);
    else if (event.key === "ArrowUp") next = Math.max(base - 1, 0);
    else if (event.key === "PageDown") {
      next = Math.min(base + pageRows, rows.length - 1);
    } else if (event.key === "PageUp") {
      next = Math.max(base - pageRows, 0);
    } else if (event.key === "Home") next = 0;
    else if (event.key === "End") next = rows.length - 1;

    if (next !== null) {
      event.preventDefault();
      const row = rows[next]!;
      if (event.shiftKey) {
        selected = rangeSelection(rows, anchorIndex, next);
      } else {
        selected = [row.key];
        anchorIndex = next;
      }
      focusRow(row.key, next);
      return;
    }

    if ((event.ctrlKey || event.metaKey) && event.key === "a") {
      event.preventDefault();
      selected = allSelection(rows);
      return;
    }

    if (event.ctrlKey || event.metaKey || event.altKey) return;
    const row = rows[base];
    if (!row) return;

    if (event.key === " ") {
      event.preventDefault();
      anchorIndex = base;
      selected = toggleSelection(selected, row.key);
    } else if (event.key === "Enter") {
      event.preventDefault();
      openRow(row);
    } else if (event.key === "ContextMenu" || (event.shiftKey && event.key === "F10")) {
      event.preventDefault();
      openRowMenu(row);
    } else if (event.key === "s" || event.key === "S") {
      if (row.kind !== "conflicted") {
        event.preventDefault();
        stageAction(row);
      }
    } else if (event.key === "d" || event.key === "D") {
      if (isDiscardableRow(row)) {
        event.preventDefault();
        requestDiscard(row);
      }
    }
  }

  /**
   * ArrowDown in the filter box selects and focuses the first row;
   * Escape clears the query (and closes the input when already empty,
   * matching the FILES panel).
   */
  function onFilterKeydown(event: KeyboardEvent): void {
    if (event.key === "Escape") {
      if (query !== "") {
        filterText = "";
      } else {
        filterOn = false;
      }
      event.stopPropagation();
      return;
    }
    if (event.key === "ArrowDown" && visibleRows.length > 0) {
      event.preventDefault();
      const row = visibleRows[0]!;
      selected = [row.key];
      anchorIndex = 0;
      focusRow(row.key, 0);
    }
  }

  function toggleSection(id: SectionId): void {
    collapsed[id] = !collapsed[id];
    saveCollapsed(`section:${id}`, collapsed[id]);
  }

  // -- drag & drop staging (accelerator for the stage/unstage buttons) -------
  //
  // Rows are draggable; the staged/unstaged section headers and their empty
  // bodies accept the drop. The decision (stage vs unstage vs no-op) is the
  // pure `dropAction(origin, target)` in statusDnd.ts; the actual mutation
  // goes through `stageAction`, so multi-selection carries (VS Code: the
  // whole selection moves when the dragged row is part of it) and conflicted
  // rows stay out — identical to the hover buttons and the `s` key. The
  // handlers only act on drags this panel started (MIME marker), so OS file
  // drops and tab reorders are untouched, and every keyboard path is too.

  /** The row being dragged (in-flight state; dataTransfer is the fallback). */
  let dragRow = $state<StatusRow | null>(null);
  /** Key of the section the pointer is over (drives the header highlight). */
  let dropSectionKey = $state<string | null>(null);

  /** Starts a row drag: marker type first, text/plain fallback (TabStrip idiom). */
  function onRowDragStart(event: DragEvent, row: StatusRow): void {
    dragRow = row;
    event.dataTransfer?.setData(STATUS_ROW_DRAG_TYPE, row.key);
    event.dataTransfer?.setData("text/plain", row.entry.path);
    if (event.dataTransfer) event.dataTransfer.effectAllowed = "move";
  }

  /** Accepts the drag over a section and marks it the current drop target. */
  function onSectionDragOver(event: DragEvent, key: string): void {
    if (dragRow === null || !isStatusRowDrag(event)) return;
    event.preventDefault();
    if (event.dataTransfer) event.dataTransfer.dropEffect = "move";
    dropSectionKey = key;
  }

  /** Drop: stage/unstage per the section pair; same-side drops do nothing. */
  function onSectionDrop(event: DragEvent, key: string, sectionId: string): void {
    if (dragRow === null || !isStatusRowDrag(event)) return;
    // Ignored rows are never a drop target for staging.
    if (sectionId === "ignored") {
      clearDrag();
      return;
    }
    event.preventDefault();
    // In-flight state is primary; the payload key is the fallback should the
    // state ever be lost mid-drag (the TabStrip shape).
    const raw = event.dataTransfer?.getData(STATUS_ROW_DRAG_TYPE) ?? "";
    const row = dragRow ?? visibleRows.find((candidate) => candidate.key === raw) ?? null;
    if (row !== null) {
      const origin: DragOrigin = row.section === "staged" ? "staged" : "unstaged";
      if (dropAction(origin, sectionSide(sectionId)) !== "noop") {
        stageAction(row);
      }
    }
    clearDrag();
  }

  /** Fires on the source row whether or not the drop was accepted. */
  function onRowDragEnd(): void {
    clearDrag();
  }

  function clearDrag(): void {
    dragRow = null;
    dropSectionKey = null;
  }

</script>

<svelte:window
  onkeydown={(event) => {
    if (event.key === "Escape") ignoreFor = null;
  }}
/>

<aside
  aria-label="Source control"
  class="source-control flex flex-1 flex-col h-full min-h-0 min-w-0 overflow-hidden bg-background text-foreground text-ui-base"
  bind:this={panelEl}
>
  {#if status}
    <!-- Workstream B §6.5: one PanelHeader row (title + filter-match count +
         inline filter + refresh + overflow) replaced the toolbar/filter
         stack. Stage/unstage-all + ignore templates + the shortcuts-hint
         reopen live in the overflow; refresh stays visible (same grammar
         as the FILES panel). -->
    <PanelHeader
      title="Source control"
      count={query !== "" || filterKinds.length > 0
        ? visibleRows.length
        : undefined}
      filterOn={filterOn}
      onFilterToggle={(next) => void toggleFilter(next)}
      class="bg-card"
    >
      {#snippet filterInput()}
        {#if filterOn}
          <div
            class="filter flex min-w-16 max-w-56 flex-1 items-center gap-1 rounded-full border border-border bg-background px-1.5 py-px text-muted-foreground"
            role="search"
          >
            <Icon icon={iconSearch} size={14} />
            <!-- svelte-ignore a11y_autofocus -->
            <Input
              type="text"
              bind:ref={filterInputEl}
              class="h-auto min-w-0 flex-1 rounded-none border-none bg-transparent px-0 py-0 text-xs md:text-xs text-foreground shadow-none outline-none focus-visible:ring-0 dark:bg-transparent placeholder:text-muted-foreground"
              placeholder="Filter changes"
              bind:value={filterText}
              aria-label="Filter changed files by path"
              onkeydown={onFilterKeydown}
            />
            {#if filterText}
              <span class="fcount flex-none text-ui-micro tabular-nums text-muted-foreground">{visibleRows.length}</span>
            {/if}
          </div>
        {/if}
      {/snippet}
      {#snippet trailing()}
        <Hint label={treeMode ? "Flat list view" : "Group by folder tree"}>
          {#snippet child({ props })}
            <Button
              {...props}
              class={`relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-3.5 ${treeMode ? "bg-primary/10 text-primary-ink" : ""}`}
              variant="ghost"
              size="icon-xs"
              type="button"
              aria-pressed={treeMode}
              aria-label="Toggle folder tree grouping"
              title="Group by folder tree"
              onclick={() =>
                statusViewPrefs.setView(treeMode ? "list" : "tree")}
            >
              <Icon icon={iconTree} size={16} />
            </Button>
          {/snippet}
        </Hint>
        <select
          class="h-6 max-w-24 rounded-md border border-input bg-background px-1 text-ui-micro text-foreground focus-visible:outline-2 focus-visible:-outline-offset-1 focus-visible:outline-primary"
          aria-label="Sort changed files"
          title="Sort changed files"
          value={sortMode}
          onchange={(event) =>
            statusViewPrefs.setSort(
              (event.currentTarget as HTMLSelectElement).value as StatusSortMode,
            )}
        >
          <option value="path">Path</option>
          <option value="status">Status</option>
          <option value="name">Name</option>
        </select>
        {#if status && (status.ahead > 0 || status.behind > 0)}
          <Hint label={status.behind > 0 ? (status.ahead > 0 ? `Sync: ${status.behind} to pull, ${status.ahead} to push` : `Pull ${status.behind} commit${status.behind === 1 ? "" : "s"}`) : `Push ${status.ahead} commit${status.ahead === 1 ? "" : "s"}`}>
            {#snippet child({ props })}
              <button
                {...props}
                class="sync-pill inline-flex h-6 items-center gap-ui-1 rounded-full px-2 text-ui-micro font-medium tabular-nums text-muted-foreground hover:bg-accent hover:text-accent-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring"
                type="button"
                aria-label={status.behind > 0 ? (status.ahead > 0 ? `${status.behind} to pull, ${status.ahead} to push` : `${status.behind} to pull`) : `${status.ahead} to push`}
                onclick={async () => {
                  if (!repoId) return;
                  try {
                    if (status.behind > 0) {
                      await pullCurrentBranch(repoId, status.branch);
                    } else if (status.ahead > 0) {
                      await pushCurrentBranch(repoId, status.branch);
                    }
                    refreshAll();
                  } catch (e) {
                    toast(`Sync failed: ${describeError(e)}`, { kind: "error" });
                  }
                }}
              >
                <Icon icon={iconSync} size={13} />
                <span class="inline-flex items-center gap-0.5"><Icon icon={iconBehind} size={11} />{status.behind}</span>
                <span class="inline-flex items-center gap-0.5"><Icon icon={iconAhead} size={11} />{status.ahead}</span>
              </button>
            {/snippet}
          </Hint>
        {/if}
        <Hint label="Refresh changes">
          {#snippet child({ props })}
            <Button
              {...props}
              class={`relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground ${mutating || moduleLoading ? "[&_svg]:animate-spin" : ""} [&_svg:not([class*='size-'])]:size-3.5`}
              variant="ghost"
              size="icon-xs"
              type="button"
              aria-label="Refresh changes"
              title="Refresh changes and submodule state"
              disabled={!repoId || mutating || moduleLoading}
              onclick={refreshAll}
            >
              <Icon icon={iconRefresh} size={16} />
            </Button>
          {/snippet}
        </Hint>
        <OverflowMenu label="More source-control actions">
          {#snippet content()}
            <DropdownMenu.Item
              class="cursor-pointer gap-ui-3"
              disabled={!canStageAll}
              onclick={() => onStageAll(false)}
            >
              <span class="pointer-events-none inline-flex flex-none items-center justify-center">
                <Icon icon={iconStageAll} size={16} />
              </span>
              Stage all changes
            </DropdownMenu.Item>
            <DropdownMenu.Item
              class="cursor-pointer gap-ui-3"
              disabled={!canUnstageAll}
              onclick={() => onStageAll(true)}
            >
              <span class="pointer-events-none inline-flex flex-none items-center justify-center">
                <Icon icon={iconUnstageAll} size={16} />
              </span>
              Unstage all changes
            </DropdownMenu.Item>
            <DropdownMenu.Separator />
            <DropdownMenu.Item
              class="cursor-pointer gap-ui-3"
              disabled={!repoId}
              onclick={() => (galleryOpen = true)}
            >
              <span class="pointer-events-none inline-flex flex-none items-center justify-center">
                <Icon icon={iconTemplates} size={16} />
              </span>
              Ignore templates…
            </DropdownMenu.Item>
            <DropdownMenu.CheckboxItem
              class="cursor-pointer"
              checked={showIgnored}
              onCheckedChange={(next) => {
                statusIgnoredPrefs.setShow(next);
                // The toggle now rides the status request (task 1.7):
                // refetch so the snapshot gains/loses its ignored entries.
                if (repoId) void refreshStatus(repoId);
              }}
            >
              Show ignored files
            </DropdownMenu.CheckboxItem>
            <DropdownMenu.CheckboxItem
              class="cursor-pointer"
              checked={treeMode}
              onCheckedChange={(next) =>
                statusViewPrefs.setView(next ? "tree" : "list")}
            >
              Group by folder tree
            </DropdownMenu.CheckboxItem>
            <DropdownMenu.RadioGroup
              value={sortMode}
              onValueChange={(value) =>
                statusViewPrefs.setSort(value as StatusSortMode)}
            >
              <DropdownMenu.RadioItem class="cursor-pointer" value="path">
                Sort by path
              </DropdownMenu.RadioItem>
              <DropdownMenu.RadioItem class="cursor-pointer" value="status">
                Sort by status
              </DropdownMenu.RadioItem>
              <DropdownMenu.RadioItem class="cursor-pointer" value="name">
                Sort by name
              </DropdownMenu.RadioItem>
            </DropdownMenu.RadioGroup>
            {#if !device.phone}
              <DropdownMenu.Item
                class="cursor-pointer gap-ui-3"
                onclick={() => shortcutsHintPrefs.reopen()}
              >
                <span class="pointer-events-none inline-flex flex-none items-center justify-center">
                  <Icon icon={iconInfo} size={16} />
                </span>
                Keyboard shortcuts
              </DropdownMenu.Item>
            {/if}
            <DropdownMenu.Separator />
            {#each FILE_ICON_THEMES as option (option.id)}
              <DropdownMenu.CheckboxItem
                class="cursor-pointer"
                checked={fileIconPreferences.theme === option.id}
                onCheckedChange={(next) => fileIconPreferences.setTheme(option.id)}
              >
                {option.label} file icons
              </DropdownMenu.CheckboxItem>
            {/each}
          {/snippet}
        </OverflowMenu>
      {/snippet}
    </PanelHeader>

    {#if filterOn}
      <!-- Filter tools (task 1.4): match mode + kind chips + the inline
           regex error, on one slim row at header density. Shown while the
           filter box is open so the mode can be picked before typing and
           the chips can filter on their own; the mode persists with the
           view prefs, the chips are session-only. -->
      <div
        class="filter-tools flex flex-wrap items-center gap-1 border-b border-border bg-card px-2 py-1"
      >
        <select
          class="h-5 rounded-md border border-input bg-background px-1 text-ui-micro text-foreground focus-visible:outline-2 focus-visible:-outline-offset-1 focus-visible:outline-primary"
          aria-label="Filter match mode"
          title="Filter match mode"
          value={filterMode}
          onchange={(event) =>
            statusViewPrefs.setFilterMode(
              (event.currentTarget as HTMLSelectElement).value as StatusFilterMode,
            )}
        >
          <option value="substring">Contains</option>
          <option value="fuzzy">Fuzzy</option>
          <option value="regex">Regex</option>
        </select>
        <span
          class="flex flex-wrap items-center gap-1"
          role="group"
          aria-label="Filter by change kind"
        >
          {#each STATUS_KIND_FILTERS as kind (kind)}
            <button
              type="button"
              class={`cursor-pointer rounded-full border px-1.5 py-px text-ui-micro transition-colors focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring ${filterKinds.includes(kind) ? "border-primary/40 bg-primary/10 font-medium text-primary-ink" : "border-border text-muted-foreground hover:bg-accent hover:text-accent-foreground"}`}
              aria-pressed={filterKinds.includes(kind)}
              aria-label={`Filter by ${kindLabel(kind)} changes`}
              onclick={() => toggleKindFilter(kind)}
            >
              {kindLabel(kind)}
            </button>
          {/each}
        </span>
        {#if filterError}
          <span
            role="alert"
            class="min-w-0 flex-1 overflow-hidden text-ellipsis whitespace-nowrap text-ui-micro text-destructive"
            title={filterError}>{filterError}</span
          >
        {/if}
      </div>
    {/if}

    {#if !shortcutsHintDismissed}
      <!-- Dismissible hint banner (same pattern as ReflogPanel's hint);
           persisted via shortcutsHintPrefs (plan §6.4: on for the first
           run, off after the first dismissal), re-openable via the header
           overflow's "Keyboard shortcuts" item. -->
      <div
        class="kbd-hint flex shrink-0 items-center gap-1 border-b border-border bg-primary/10 px-2 py-1 pr-1 text-ui-meta text-foreground"
        role="note"
        aria-label="File list keyboard shortcuts"
      >
        <!-- Wraps instead of truncating: the banner exists to teach the keys,
             so hiding half of them behind an ellipsis defeats its purpose. -->
        <span class="min-w-0 flex-1 leading-snug">
          Shortcuts: <kbd class="font-[inherit] font-semibold">s</kbd> stage /
          unstage ·
          <kbd class="font-[inherit] font-semibold">d</kbd> discard ·
          <kbd class="font-[inherit] font-semibold">Space</kbd> select ·
          <kbd class="font-[inherit] font-semibold">Ctrl+A</kbd> select all ·
          <kbd class="font-[inherit] font-semibold">Menu</kbd> row menu
        </span>
        <Hint label="Dismiss">
          {#snippet child({ props })}
            <Button
              {...props}
              class="size-5 shrink-0 rounded-full p-0 text-muted-foreground hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-3"
              variant="ghost"
              size="icon-xs"
              type="button"
              aria-label="Dismiss keyboard shortcuts hint"
              onclick={() => shortcutsHintPrefs.dismiss()}
            >
              <Icon icon={iconClear} size={12} />
            </Button>
          {/snippet}
        </Hint>
      </div>
    {/if}

    {#if status.merging || status.rebasing || status.sequencer || status.bisecting || status.detached || status.ahead > 0 || status.behind > 0}
      <div class="banners flex flex-wrap gap-1 px-2 py-1 flex-none">
        {#if status.merging}<Badge variant="secondary" class="gap-ui-2 rounded-full px-2 py-px h-auto text-ui-micro bg-muted text-foreground">Merge in progress</Badge>{/if}
        {#if status.rebasing}<Badge variant="secondary" class="gap-ui-2 rounded-full px-2 py-px h-auto text-ui-micro bg-muted text-foreground">Rebase in progress</Badge>{/if}
        {#if status.sequencer}<Badge variant="secondary" class="gap-ui-2 rounded-full px-2 py-px h-auto text-ui-micro bg-muted text-foreground">Cherry-pick / revert in progress</Badge>{/if}
        {#if status.bisecting}<Badge variant="secondary" class="gap-ui-2 rounded-full px-2 py-px h-auto text-ui-micro bg-muted text-foreground">Bisect in progress</Badge>{/if}
        {#if status.detached}<Badge variant="secondary" class="gap-ui-2 rounded-full px-2 py-px h-auto text-ui-micro bg-muted text-foreground">Detached HEAD</Badge>{/if}
        {#if status.ahead > 0}
          <Hint label={`${status.ahead} ${status.ahead === 1 ? "commit" : "commits"} to push — click to push`}>
            {#snippet child({ props })}
              <button
                {...props}
                type="button"
                class="gap-ui-2 inline-flex items-center rounded-full px-2 py-px h-auto text-ui-micro bg-primary/10 text-primary-ink tabular-nums cursor-pointer hover:bg-primary/20 transition-colors border-0"
                aria-label={`${status.ahead} ${status.ahead === 1 ? "commit" : "commits"} to push`}
                onclick={async () => {
                  if (!repoId) return;
                  try {
                    await pushCurrentBranch(repoId, status.branch);
                    refreshAll();
                  } catch (e) {
                    toast(`Push failed: ${describeError(e)}`, { kind: "error" });
                  }
                }}
              >
                <Icon icon={iconAhead} size={12} />
                {status.ahead} to push
              </button>
            {/snippet}
          </Hint>
        {/if}
        {#if status.behind > 0}
          <Hint label={`${status.behind} ${status.behind === 1 ? "commit" : "commits"} to pull — click to pull`}>
            {#snippet child({ props })}
              <button
                {...props}
                type="button"
                class="gap-ui-2 inline-flex items-center rounded-full px-2 py-px h-auto text-ui-micro bg-accent text-accent-foreground tabular-nums cursor-pointer hover:bg-accent/80 transition-colors border-0"
                aria-label={`${status.behind} ${status.behind === 1 ? "commit" : "commits"} to pull`}
                onclick={async () => {
                  if (!repoId) return;
                  try {
                    await pullCurrentBranch(repoId, status.branch);
                    refreshAll();
                  } catch (e) {
                    toast(`Pull failed: ${describeError(e)}`, { kind: "error" });
                  }
                }}
              >
                <Icon icon={iconBehind} size={12} />
                {status.behind} to pull
              </button>
            {/snippet}
          </Hint>
        {/if}
      </div>
    {/if}

    {#if moduleError}
      <Hint label={moduleError}>
        {#snippet child({ props })}
          <Button
            {...props}
            variant="ghost"
            class="mx-2 mb-1 h-auto justify-start border border-[color:var(--app-deleted)] rounded-sm px-1 py-0.5 bg-[color:var(--app-conflicted-bg)] text-[color:var(--app-deleted)] text-left text-ui-micro hover:bg-[color:var(--app-conflicted-bg)] hover:text-[color:var(--app-deleted)] dark:hover:bg-[color:var(--app-conflicted-bg)] dark:hover:text-[color:var(--app-deleted)]"
            onclick={() => void reloadModules()}
          >
            Submodule status unavailable — retry
          </Button>
        {/snippet}
      </Hint>
    {/if}

    {#snippet renderRow(
      row: StatusRow,
      targetRepoId: string | null,
      targetRoot: string,
      subPath?: string,
      depth = 0,
    )}
      {@const info = !subPath ? moduleByPath.get(row.entry.path) : undefined}
      {@const display = info ? submoduleDisplay(info) : null}
      {@const countsText = formatSideCounts(
        targetRepoId ? statusCountsFor(targetRepoId, row.entry.path) : undefined,
        row.section === "staged" ? "index" : row.section === "changes" ? "worktree" : "ignored",
      )}
      <Hint label={rowTitle(row, info)}>
        {#snippet child({ props })}
          <div
            {...props}
            class="row file-row group/row relative flex items-center gap-ui-4 min-w-0 h-6 min-h-6 box-border pl-2 pr-2 cursor-pointer [content-visibility:auto] [contain-intrinsic-size:auto_1.5rem] hover:bg-[color:var(--app-hover)] focus-visible:outline-2 focus-visible:outline-ring focus-visible:-outline-offset-2 [&.selected]:bg-[color:var(--app-active)] [&.selected]:shadow-[inset_2px_0_0_var(--primary)]"
            style:padding-left={treeMode ? `${8 + depth * 12}px` : undefined}
            class:selected={isSelected(row.key)}
            role="treeitem"
            aria-selected={isSelected(row.key)}
            aria-label={rowAriaLabel(row, info)}
            aria-keyshortcuts={row.section === "ignored" ||
            row.kind === "conflicted"
              ? undefined
              : "S D"}
            tabindex={row.key === tabIndexKey ? 0 : -1}
            data-row-key={row.key}
            data-kind={row.kind}
            use:trackRowEl={row.key}
            use:swipeRow={{
              onSwipeRight: () => stageAction(row),
              onSwipeLeft: (x, y) =>
                rowMenu(new MouseEvent("contextmenu", { clientX: x, clientY: y }), row),
              onLongPress: (x, y) =>
                rowMenu(new MouseEvent("contextmenu", { clientX: x, clientY: y }), row),
            }}
            draggable="true"
            ondragstart={(event) => onRowDragStart(event, row)}
            ondragend={onRowDragEnd}
            onkeydown={onTreeKeydown}
            oncontextmenu={(event) => rowMenu(event, row)}
            onclick={(event) =>
              onRowClick(
                event,
                row,
                visibleRows.findIndex((r) => r.key === row.key),
              )}
          >
            {#if info}
              <span class="shrink-0 inline-flex text-muted-foreground opacity-90">
                <Icon icon={iconModule} size={14} />
              </span>
            {:else}
              <span
                class="file-icon shrink-0 inline-flex items-center justify-center leading-none"
                style:color={fileIconColorForPath(row.entry.path, fileIconPreferences.theme)}
              >
                <Icon
                  icon={fileIconForPath(row.entry.path, fileIconPreferences.theme)}
                  size={14}
                />
              </span>
            {/if}
            <span class="path flex-1 basis-auto min-w-0 flex items-baseline gap-ui-35 overflow-hidden text-xs leading-[1.25]">
              <Hint label={row.entry.path}>
                {#snippet child({ props })}
                  <span
                    {...props}
                    class="base min-w-8 overflow-hidden text-ellipsis whitespace-nowrap text-foreground font-normal group-data-[kind=added]/row:text-[color:var(--app-added)] group-data-[kind=untracked]/row:text-[color:var(--app-untracked)] group-data-[kind=modified]/row:text-[color:var(--app-modified)] group-data-[kind=typechanged]/row:text-[color:var(--app-modified)] group-data-[kind=ignored]/row:text-muted-foreground group-data-[kind=renamed]/row:text-[color:var(--app-renamed)] group-data-[kind=copied]/row:text-[color:var(--app-renamed)] group-data-[kind=conflicted]/row:text-[color:var(--app-conflicted)] group-data-[kind=deleted]/row:text-[color:var(--app-deleted)] group-data-[kind=deleted]/row:line-through group-data-[kind=deleted]/row:decoration-1"
                  >{row.base}</span>
                {/snippet}
              </Hint>
              {#if row.dir && !treeMode}
                <Hint label={dirText(row.dir)}>
                  {#snippet child({ props })}
                    <span
                      {...props}
                      class="dir grow min-w-0 max-w-[48%] ml-auto overflow-hidden text-ellipsis whitespace-nowrap text-right text-muted-foreground opacity-70 text-ui-micro"
                    >{dirText(row.dir)}</span>
                  {/snippet}
                </Hint>
              {/if}
            </span>
            {#if info && display && display.tag}
              <Hint label={display.detail}>
                {#snippet child({ props })}
                  <span
                    {...props}
                    class={`module-tag shrink-0 max-w-[6.5rem] overflow-hidden text-ellipsis whitespace-nowrap text-ui-micro leading-[1.35] text-muted-foreground ${toneColorClass(display.tone)}`}
                  >
                    {display.tag}
                  </span>
                {/snippet}
              </Hint>
            {/if}
            <Hint label={`${row.entry.path} · ${kindLabel(row.kind)}`}>
              {#snippet child({ props })}
                <span
                  {...props}
                  class={`kind shrink-0 w-4 inline-flex items-center justify-center text-ui-micro font-bold font-mono leading-none relative z-1 cursor-help ${kindColorClass(row.kind)}`}
                  aria-hidden="true"
                >
                  {kindLetter(row.kind)}
                </span>
              {/snippet}
            </Hint>
            <!-- Task 1.1: lazy per-file +/- counts (index side in Staged,
                 worktree side in Changes; "bin" for binary). Loaded by the
                 CommitBar-driven statusCounts store, keyed by repo+path.
                 The slot always reserves its width (min-w, empty until
                 loaded) so counts landing/vanishing never shifts the
                 path — ignored/conflicted rows never carry counts. -->
            {#if row.section !== "ignored" && row.kind !== "conflicted"}
              <span
                class="counts min-w-[3.75rem] shrink-0 font-mono text-ui-micro tabular-nums text-muted-foreground"
                aria-hidden="true"
              >
                {countsText ?? ""}
              </span>
            {/if}
            <!-- Hover-only on fine pointers; in-flow and always visible on
                 touch. The coarse override needs `translate-none`, not
                 `transform-none`: Tailwind v4 centers with the standalone
                 `translate` property, and a leftover half-height shift is
                 clipped by the row's `content-visibility: auto` paint
                 containment. The same applies to the section actions. -->
            <span class="row-actions absolute right-5 top-1/2 -translate-y-1/2 flex items-center gap-px opacity-0 transition-opacity group-hover/row:opacity-100 group-focus-visible/row:opacity-100 group-has-[:focus-visible]/row:opacity-100 pointer-coarse:static pointer-coarse:translate-none pointer-coarse:opacity-100">
              <span
                aria-hidden="true"
                class={`pointer-events-none absolute -left-4 -top-ui-1 -bottom-ui-1 w-4 pointer-coarse:hidden ${isSelected(row.key)
                  ? "bg-[linear-gradient(to_right,transparent,color-mix(in_srgb,var(--primary)_12%,var(--background)))]"
                  : "bg-[linear-gradient(to_right,transparent,var(--background))] group-hover/row:bg-[linear-gradient(to_right,transparent,color-mix(in_srgb,var(--foreground)_5%,var(--background)))]"}`}
              ></span>
              {#if row.section === "staged"}
                <Button
                  class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                  variant="ghost"
                  size="icon-xs"
                  type="button"
                  aria-label={`Unstage ${row.entry.path}`}
                  title="Unstage this file (S)"
                  tabindex={-1}
                  disabled={!targetRepoId || mutating}
                  onclick={(event) => stageAction(row, event)}
                >
                  <Icon icon={iconUnstage} size={16} />
                </Button>
                {#if !info}
                  <Button
                    class="relative text-destructive after:absolute after:-inset-1 after:content-[''] hover:bg-destructive/10 hover:text-destructive [&_svg:not([class*='size-'])]:size-4"
                    variant="ghost"
                    size="icon-xs"
                    type="button"
                    aria-label={`Discard changes to ${row.entry.path}`}
                    title="Discard staged changes to this file (D)"
                    tabindex={-1}
                    disabled={!targetRepoId || mutating}
                    onclick={(event) => requestDiscard(row, event)}
                  >
                    <Icon icon={iconDiscard} size={16} />
                  </Button>
                {/if}
              {:else if row.section === "ignored"}
                <!-- Ignored rows: no hover actions (the kebab menu carries
                     Open File / Reveal / Copy path). -->
              {:else if row.kind !== "conflicted"}
                <Button
                  class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                  variant="ghost"
                  size="icon-xs"
                  type="button"
                  aria-label={`Stage ${row.entry.path}`}
                  title="Stage this file (S)"
                  tabindex={-1}
                  disabled={!targetRepoId || mutating}
                  onclick={(event) => stageAction(row, event)}
                >
                  <Icon icon={iconStage} size={16} />
                </Button>
                {#if !info}
                  <Button
                    class="relative text-destructive after:absolute after:-inset-1 after:content-[''] hover:bg-destructive/10 hover:text-destructive [&_svg:not([class*='size-'])]:size-4"
                    variant="ghost"
                    size="icon-xs"
                    type="button"
                    aria-label={row.kind === "untracked"
                      ? `Delete ${row.entry.path}`
                      : `Discard changes to ${row.entry.path}`}
                    title={row.kind === "untracked"
                      ? "Delete this file (D)"
                      : "Discard changes to this file (D)"}
                    tabindex={-1}
                    disabled={!targetRepoId || mutating}
                    onclick={(event) => requestDiscard(row, event)}
                  >
                    <Icon icon={iconDiscard} size={16} />
                  </Button>
                {/if}
              {/if}
              {#if info}
                <Button
                  class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                  variant="ghost"
                  size="icon-xs"
                  type="button"
                  aria-label={`Open submodule ${row.entry.path}`}
                  title="Open this submodule as a tab"
                  tabindex={-1}
                  disabled={!info.initialized}
                  onclick={(event) => {
                    event.stopPropagation();
                    void openSubmodule(info);
                  }}
                >
                  <Icon icon={iconOpen} size={16} />
                </Button>
              {/if}
              {#if row.kind === "untracked" && !info && targetRepoId}
                <span class="ignore-wrap relative shrink-0 inline-flex">
                  {#if ignoreFor === row.key}
                    <DropdownMenu.Root
                      open={true}
                      onOpenChange={(open) => {
                        if (!open && ignoreFor === row.key) {
                          ignoreFor = null;
                        }
                      }}
                    >
                      <DropdownMenu.Trigger
                        class="relative inline-flex shrink-0 cursor-pointer items-center justify-center rounded-md border border-transparent bg-transparent p-0 text-muted-foreground transition-colors hover:bg-accent hover:text-accent-foreground focus-visible:outline-2 focus-visible:outline-ring focus-visible:-outline-offset-1 aria-expanded:bg-accent aria-expanded:text-accent-foreground size-6 disabled:cursor-not-allowed disabled:text-muted-foreground/50 disabled:hover:bg-transparent"
                        title="Add to .gitignore"
                        aria-label={`Ignore ${row.entry.path}`}
                        disabled={mutating}
                        tabindex={-1}
                        onclick={(event) => event.stopPropagation()}
                      >
                        <Icon icon={iconIgnore} size={16} />
                      </DropdownMenu.Trigger>
                      <DropdownMenu.Content
                        class="min-w-48 max-w-[calc(100vw-1rem)] rounded-md p-0.5"
                        align="end"
                        aria-label="Ignore pattern choices"
                      >
                        {#each ignoreChoices as choice (choice.pattern)}
                          <DropdownMenu.Item
                            class="whitespace-nowrap rounded-sm px-2 py-1 text-xs"
                            onSelect={() => void onIgnore(choice, row)}
                          >
                            {choice.label}: <code class="font-mono text-ui-micro text-muted-foreground">{choice.pattern}</code>
                          </DropdownMenu.Item>
                        {/each}
                      </DropdownMenu.Content>
                    </DropdownMenu.Root>
                  {:else}
                    <button
                      type="button"
                      class="relative inline-flex shrink-0 cursor-pointer items-center justify-center rounded-md border border-transparent bg-transparent p-0 text-muted-foreground transition-colors hover:bg-accent hover:text-accent-foreground focus-visible:outline-2 focus-visible:outline-ring focus-visible:-outline-offset-1 aria-expanded:bg-accent aria-expanded:text-accent-foreground size-6 disabled:cursor-not-allowed disabled:text-muted-foreground/50 disabled:hover:bg-transparent"
                      title="Add to .gitignore"
                      aria-label={`Ignore ${row.entry.path}`}
                      aria-haspopup="menu"
                      aria-expanded={false}
                      disabled={mutating}
                      tabindex={-1}
                      onclick={(event) => {
                        event.stopPropagation();
                        ignoreFor = row.key;
                        ignoreChoices = choicesFor(row.entry.path);
                      }}
                    >
                      <Icon icon={iconIgnore} size={16} />
                    </button>
                  {/if}
                </span>
              {/if}
              {#if targetRepoId}
                <Hint label="More actions">
                  {#snippet child({ props })}
                    <Button
                      {...props}
                      class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                      variant="ghost"
                      size="icon-xs"
                      type="button"
                      aria-label={`More actions for ${row.entry.path}`}
                      aria-haspopup="menu"
                      tabindex={-1}
                      onclick={(event) => {
                        event.stopPropagation();
                        openRowMenu(row);
                      }}
                    >
                      <Icon icon={iconMore} size={16} />
                    </Button>
                  {/snippet}
                </Hint>
              {/if}
            </span>
          </div>
        {/snippet}
      </Hint>
    {/snippet}

    {#snippet renderFolderRow(
      item: Extract<GroupedStatusRow, { type: "folder" }>,
      context: string,
      sectionId: SectionId,
    )}
      {@const folderCollapsedNow = isFolderCollapsed(context, sectionId, item.path)}
      <button
        type="button"
        class="folder-row flex w-full items-center gap-ui-2 box-border h-6 min-h-6 px-2 cursor-pointer border-0 bg-transparent text-left text-muted-foreground hover:bg-[color:var(--app-hover)] hover:text-foreground focus-visible:outline-2 focus-visible:outline-ring focus-visible:-outline-offset-2"
        style:padding-left={`${8 + item.depth * 12}px`}
        aria-expanded={!folderCollapsedNow}
        aria-label={`${item.path} (${item.fileCount} file${item.fileCount === 1 ? "" : "s"}), ${folderCollapsedNow ? "expand" : "collapse"}`}
        data-folder-path={item.path}
        data-section={sectionId}
        onclick={() => toggleFolder(context, sectionId, item.path)}
      >
        <span
          class="inline-flex items-center justify-center w-4 shrink-0 opacity-80 transition-transform {folderCollapsedNow
            ? 'rotate-0'
            : 'rotate-90'}"
        >
          <Icon icon={iconChevron} size={14} />
        </span>
        <span class="shrink-0 inline-flex text-muted-foreground opacity-90">
          <Icon icon={folderCollapsedNow ? iconFolder : iconFolderOpen} size={14} />
        </span>
        <span class="min-w-0 overflow-hidden text-ellipsis whitespace-nowrap text-xs"
          title={item.path}>{item.name}</span
        >
        <span
          class="shrink-0 min-w-5 ml-auto px-1.5 rounded-full bg-muted text-muted-foreground text-ui-micro font-semibold text-center tabular-nums"
          >{item.fileCount}</span
        >
      </button>
    {/snippet}

    {#if hasSubmodules}
      <div class="relative flex-1 min-h-0 flex flex-col">
      <div
        class="tree multi-repo-tree flex-1 min-h-0 overflow-y-auto no-scrollbar pb-3 outline-none"
        role="tree"
        aria-label="Repositories and submodules"
        use:pullRefresh={{ onRefresh: () => { if (repoId) void refreshStatus(repoId); } }}
        tabindex="-1"
        bind:this={treeElement}
        use:trackTreeViewport
      >
        <!-- Main repository accordion -->
        <div class="repo-accordion border-b border-border">
          <div class="repo-accordion-header group/acc flex items-center w-full min-h-7 px-1 py-0.5 box-border bg-card border-y border-border select-none gap-1">
            <button
              class="repo-accordion-toggle flex-1 min-w-0 flex items-center gap-ui-35 h-6 bg-transparent border-0 text-foreground text-xs font-semibold px-ui-2 cursor-pointer text-left hover:text-primary-ink focus-visible:outline-2 focus-visible:outline-ring focus-visible:-outline-offset-2"
              type="button"
              aria-expanded={!mainRepoCollapsed}
              onclick={toggleMainRepo}
            >
              <span
                class="chevron inline-flex items-center justify-center w-4 shrink-0 opacity-80 transition-transform {mainRepoCollapsed
                  ? 'rotate-0'
                  : 'rotate-90'}"
                class:closed={mainRepoCollapsed}
              >
                <Icon icon={iconChevron} size={14} />
              </span>
              <span class="repo-title overflow-hidden text-ellipsis whitespace-nowrap">{repoName || "repository"}</span>
              {#if status}
                <Hint label={`Branch: ${mainBranchLabel(status)}`}>
                  {#snippet child({ props })}
                    <span
                      {...props}
                      class="branch-pill shrink-0 inline-flex items-center gap-ui-2 px-ui-35 py-px rounded-full bg-muted text-muted-foreground text-ui-micro font-medium max-w-28 overflow-hidden text-ellipsis whitespace-nowrap"
                    >
                      <Icon icon={iconBranch} size={12} />
                      <span>{mainBranchLabel(status)}</span>
                    </span>
                  {/snippet}
                </Hint>
              {/if}
              {#if index && mainChangeCount > 0}
                <span class="count-pill shrink-0 min-w-4 px-ui-35 rounded-full bg-muted text-muted-foreground text-ui-micro font-semibold text-center tabular-nums">{mainChangeCount}</span>
              {/if}
            </button>
            <div class="header-actions flex items-center gap-ui-1 shrink-0 opacity-0 transition-opacity group-hover/acc:opacity-100 group-focus-within/acc:opacity-100">
              <Button
                class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                variant="ghost"
                size="icon-xs"
                type="button"
                aria-label="Stage all repository files"
                title="Stage all repository files"
                disabled={!canStageAll}
                onclick={() => onStageAll(false)}
              >
                <Icon icon={iconStageAll} size={16} />
              </Button>
              <Button
                class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                variant="ghost"
                size="icon-xs"
                type="button"
                aria-label="Unstage all repository files"
                title="Unstage all repository files"
                disabled={!canUnstageAll}
                onclick={() => onStageAll(true)}
              >
                <Icon icon={iconUnstageAll} size={16} />
              </Button>
            </div>
          </div>

          {#if !mainRepoCollapsed}
            {#if index && mainChangeCount === 0 && !hasVisibleIgnored}
              <div class="sub-clean-hint px-3 py-2 text-ui-meta text-muted-foreground italic">No changes in main repository</div>
            {:else if sections.length === 0 && filterText}
              <div class="sub-clean-hint px-3 py-2 text-ui-meta text-muted-foreground italic">No matching changes in main repository</div>
            {:else}
              {#each sections as section, sectionIndex (section.id)}
                <!-- svelte-ignore a11y_no_static_element_interactions -->
                <div
                  class="section"
                  role="group"
                  aria-labelledby={`main-section-${section.id}`}
                  ondragover={(event) => onSectionDragOver(event, `main:${section.id}`)}
                  ondrop={(event) => onSectionDrop(event, `main:${section.id}`, section.id)}
                >
                  <div class="section-header group/header sticky top-0 z-2 flex items-center w-full h-6 box-border bg-card border-b border-border select-none" class:border-t={sectionIndex > 0} style:background-color={dropSectionKey === `main:${section.id}` ? "var(--app-hover)" : null}>
                    <button
                      class="section-toggle flex-1 min-w-0 flex items-center gap-ui-3 h-6 bg-transparent border-0 text-muted-foreground text-ui-meta font-semibold px-2 cursor-pointer text-left hover:text-foreground focus-visible:outline-2 focus-visible:outline-ring focus-visible:-outline-offset-2"
                      type="button"
                      id={`main-section-${section.id}`}
                      aria-expanded={!collapsed[section.id]}
                      onclick={() => toggleSection(section.id)}
                    >
                      <span
                        class="chevron inline-flex items-center justify-center w-4 shrink-0 opacity-80 transition-transform {collapsed[section.id]
                          ? 'rotate-0'
                          : 'rotate-90'}"
                        class:closed={collapsed[section.id]}
                      >
                        <Icon icon={iconChevron} size={14} />
                      </span>
                      <span class="section-name min-w-0 overflow-hidden text-ellipsis whitespace-nowrap leading-[1.2]">{section.label}</span>
                      <span class="count shrink-0 min-w-5 ml-auto px-1.5 rounded-full bg-muted text-muted-foreground text-ui-micro font-semibold text-center tabular-nums transition-opacity group-hover/header:opacity-0 group-focus-within/header:opacity-0 pointer-coarse:hidden">{section.rows.length}</span>
                    </button>
                    {#if repoId !== null && section.id !== "ignored" && (section.id === "staged" || section.rows.some((row) => row.kind !== "conflicted"))}
                      <span class="section-action absolute right-[0.3rem] top-1/2 -translate-y-1/2 inline-flex opacity-0 transition-opacity group-hover/header:opacity-100 group-focus-within/header:opacity-100 pointer-coarse:static pointer-coarse:translate-none pointer-coarse:opacity-100 pointer-coarse:pr-1">
                        <Hint label={`${section.id === "staged" ? "Unstage" : "Stage"} all files in ${section.label}`}>
                          {#snippet child({ props })}
                            <Button
                              {...props}
                              class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                              variant="ghost"
                              size="icon-xs"
                              type="button"
                              aria-label={`${section.id === "staged" ? "Unstage" : "Stage"} all in ${section.label}`}
                              disabled={mutating}
                              onclick={(event) => stageSection(section, event)}
                            >
                              <Icon icon={section.id === "staged" ? iconUnstage : iconStage} size={16} />
                            </Button>
                          {/snippet}
                        </Hint>
                        {#if hasDiscardableRows(section.rows)}
                          <Hint label={`Discard all changes in ${section.label}`}>
                            {#snippet child({ props })}
                              <Button
                                {...props}
                                class="relative text-destructive after:absolute after:-inset-1 after:content-[''] hover:bg-destructive/10 hover:text-destructive [&_svg:not([class*='size-'])]:size-4"
                                variant="ghost"
                                size="icon-xs"
                                type="button"
                                aria-label={`Discard all changes in ${section.label}`}
                                disabled={mutating}
                                onclick={(event) => requestDiscardSection(section, event)}
                              >
                                <Icon icon={iconDiscard} size={16} />
                              </Button>
                            {/snippet}
                          </Hint>
                        {/if}
                      </span>
                    {/if}
                  </div>
                  {#if !collapsed[section.id]}
                    {@const mainWindow = sliceDisplayWindow(
                      mainDisplayBySection.get(section.id) ?? [],
                      section.id,
                      collapsed[section.id],
                    )}
                    {#if mainWindow.first > 0}
                      <div
                        class="row-spacer"
                        aria-hidden="true"
                        style:height={`${mainWindow.first * STATUS_ROW_HEIGHT}px`}
                      ></div>
                    {/if}
                    {#each mainWindow.items as item (item.type === "file" ? item.row.key : item.key)}
                      {#if item.type === "folder"}
                        {@render renderFolderRow(item, "", section.id)}
                      {:else}
                        {@render renderRow(item.row, repoId, root, undefined, item.depth)}
                      {/if}
                    {/each}
                    {#if mainWindow.last < mainWindow.total}
                      <div
                        class="row-spacer"
                        aria-hidden="true"
                        style:height={`${(mainWindow.total - mainWindow.last) * STATUS_ROW_HEIGHT}px`}
                      ></div>
                    {/if}
                  {/if}
                </div>
              {/each}
            {/if}
          {/if}
        </div>

        <!-- Submodule accordions -->
        {#each moduleList as info (info.path)}
          {@const sub = submodulesMap[info.path]}
          {@const isCollapsed = submoduleCollapsed[info.path] ?? false}
          {@const display = submoduleDisplay(info)}
          {@const counts = subIndexCounts(sub)}
          <div class="repo-accordion submodule-accordion border-b border-border">
            <div class="repo-accordion-header group/acc flex items-center w-full min-h-7 px-1 py-0.5 box-border bg-card border-y border-border select-none gap-1">
              <button
                class="repo-accordion-toggle flex-1 min-w-0 flex items-center gap-ui-35 h-6 bg-transparent border-0 text-foreground text-xs font-semibold px-ui-2 cursor-pointer text-left hover:text-primary-ink focus-visible:outline-2 focus-visible:outline-ring focus-visible:-outline-offset-2"
                type="button"
                aria-expanded={!isCollapsed}
                onclick={() => toggleSubmodule(info.path)}
              >
                <span
                  class="chevron inline-flex items-center justify-center w-4 shrink-0 opacity-80 transition-transform {isCollapsed
                    ? 'rotate-0'
                    : 'rotate-90'}"
                  class:closed={isCollapsed}
                >
                  <Icon icon={iconChevron} size={14} />
                </span>
                <Icon icon={iconModule} size={14} />
                <Hint label={info.path}>
                  {#snippet child({ props })}
                    <span {...props} class="repo-title overflow-hidden text-ellipsis whitespace-nowrap">{info.path}</span>
                  {/snippet}
                </Hint>
                <Hint label={`Branch: ${submoduleBranchLabel(info, sub?.status ?? null)}`}>
                  {#snippet child({ props })}
                    <span
                      {...props}
                      class="branch-pill shrink-0 inline-flex items-center gap-ui-2 px-ui-35 py-px rounded-full bg-muted text-muted-foreground text-ui-micro font-medium max-w-28 overflow-hidden text-ellipsis whitespace-nowrap"
                    >
                      <Icon icon={iconBranch} size={12} />
                      <span>{submoduleBranchLabel(info, sub?.status ?? null)}</span>
                    </span>
                  {/snippet}
                </Hint>
                {#if display.tag}
                  <Hint label={display.detail}>
                    {#snippet child({ props })}
                      <span
                        {...props}
                        class={`module-tag shrink-0 max-w-[6.5rem] overflow-hidden text-ellipsis whitespace-nowrap text-ui-micro leading-[1.35] text-muted-foreground ${toneColorClass(display.tone)}`}
                      >
                        {display.tag}
                      </span>
                    {/snippet}
                  </Hint>
                {/if}
                {#if info.initialized && counts.total > 0}
                  <span class="count-pill shrink-0 min-w-4 px-ui-35 rounded-full bg-muted text-muted-foreground text-ui-micro font-semibold text-center tabular-nums">{counts.total}</span>
                {/if}
              </button>
              <div class="header-actions flex items-center gap-ui-1 shrink-0 opacity-0 transition-opacity group-hover/acc:opacity-100 group-focus-within/acc:opacity-100">
                {#if !info.initialized}
                  <Button
                    class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                    variant="ghost"
                    size="icon-xs"
                    type="button"
                    aria-label={`Initialize submodule ${info.path}`}
                    title="Initialize and update submodule"
                    disabled={moduleBusy !== null}
                    onclick={() => void updateSubmodule(info)}
                  >
                    <Icon icon={iconUpdate} size={16} />
                  </Button>
                {:else}
                  <Button
                    class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                    variant="ghost"
                    size="icon-xs"
                    type="button"
                    aria-label={`Stage all in ${info.path}`}
                    title="Stage all files in this submodule"
                    disabled={mutating || counts.changes === 0}
                    onclick={() => stageAllSubmodule(info.path, false)}
                  >
                    <Icon icon={iconStageAll} size={16} />
                  </Button>
                  <Button
                    class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                    variant="ghost"
                    size="icon-xs"
                    type="button"
                    aria-label={`Unstage all in ${info.path}`}
                    title="Unstage all files in this submodule"
                    disabled={mutating || counts.staged === 0}
                    onclick={() => stageAllSubmodule(info.path, true)}
                  >
                    <Icon icon={iconUnstageAll} size={16} />
                  </Button>
                  <Button
                    class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                    variant="ghost"
                    size="icon-xs"
                    type="button"
                    aria-label={`Update submodule ${info.path}`}
                    title="Update submodule (git submodule update)"
                    disabled={moduleBusy !== null}
                    onclick={() => void updateSubmodule(info)}
                  >
                    <Icon icon={iconUpdate} size={16} />
                  </Button>
                  <Button
                    class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                    variant="ghost"
                    size="icon-xs"
                    type="button"
                    aria-label={`Sync submodule ${info.path}`}
                    title="Sync submodule URL"
                    disabled={moduleBusy !== null}
                    onclick={() => void syncSubmodule(info)}
                  >
                    <Icon icon={iconSync} size={16} />
                  </Button>
                  <Hint label="Open submodule as a tab">
                    {#snippet child({ props })}
                      <Button
                        {...props}
                        class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                        variant="ghost"
                        size="icon-xs"
                        type="button"
                        aria-label={`Open submodule ${info.path}`}
                        onclick={() => void openSubmodule(info)}
                      >
                        <Icon icon={iconOpen} size={16} />
                      </Button>
                    {/snippet}
                  </Hint>
                {/if}
              </div>
            </div>

            {#if !isCollapsed}
              {#if !info.initialized}
                <div class="uninitialized-banner flex flex-col items-center gap-ui-4 px-2 py-3 bg-background border-b border-border">
                  <p class="uninit-text m-0 text-xs text-muted-foreground">Submodule is not initialized.</p>
                  <Button
                    variant="outline"
                    size="xs"
                    class="gap-ui-35 rounded-sm px-2.5 py-1 bg-muted text-primary-ink hover:bg-accent hover:text-accent-foreground text-ui-meta dark:bg-muted dark:hover:bg-accent [&_svg:not([class*='size-'])]:size-3.5"
                    onclick={() => void updateSubmodule(info)}
                    disabled={moduleBusy !== null}
                  >
                    <Icon icon={iconUpdate} size={14} />
                    Initialize and update submodule
                  </Button>
                </div>
              {:else if sub?.loading && !sub.status}
                <div class="sub-clean-hint px-3 py-2 text-ui-meta text-muted-foreground italic">
                  <Spinner class="size-3" role="presentation" aria-hidden="true" /> Loading submodule changes…
                </div>
              {:else if sub?.error}
                <Hint label={sub.error}>
                  {#snippet child({ props })}
                    <div
                      {...props}
                      class="module-error mx-2 mb-1 px-1 py-0.5 border border-[color:var(--app-deleted)] rounded-sm bg-[color:var(--app-conflicted-bg)] text-[color:var(--app-deleted)] text-left text-ui-micro"
                    >
                      Submodule error: {sub.error}
                    </div>
                  {/snippet}
                </Hint>
              {:else if sub?.status}
                {@const subFilteredSections = subSectionsByPath.get(info.path) ?? []}
                {#if counts.total === 0 && !(showIgnored && (sub?.index?.bySection.ignored.length ?? 0) > 0)}
                  <div class="sub-clean-hint px-3 py-2 text-ui-meta text-muted-foreground italic">No changes in submodule</div>
                {:else if subFilteredSections.length === 0 && filterText}
                  <div class="sub-clean-hint px-3 py-2 text-ui-meta text-muted-foreground italic">No matching changes in submodule</div>
                {:else}
                  {#each subFilteredSections as subSection, subSectionIndex (subSection.id)}
                    {@const subSecCollapsed = isSubSectionCollapsed(info.path, subSection.id)}
                    <!-- svelte-ignore a11y_no_static_element_interactions -->
                    <div
                      class="section"
                      role="group"
                      aria-labelledby={`sub-${info.path}-${subSection.id}`}
                      ondragover={(event) => onSectionDragOver(event, `sub:${info.path}:${subSection.id}`)}
                      ondrop={(event) => onSectionDrop(event, `sub:${info.path}:${subSection.id}`, subSection.id)}
                    >
                      <div class="section-header group/header sticky top-0 z-2 flex items-center w-full h-6 box-border bg-card border-b border-border select-none" class:border-t={subSectionIndex > 0} style:background-color={dropSectionKey === `sub:${info.path}:${subSection.id}` ? "var(--app-hover)" : null}>
                        <button
                          class="section-toggle flex-1 min-w-0 flex items-center gap-ui-3 h-6 bg-transparent border-0 text-muted-foreground text-ui-meta font-semibold px-2 cursor-pointer text-left hover:text-foreground focus-visible:outline-2 focus-visible:outline-ring focus-visible:-outline-offset-2"
                          type="button"
                          id={`sub-${info.path}-${subSection.id}`}
                          aria-expanded={!subSecCollapsed}
                          onclick={() => toggleSubSection(info.path, subSection.id)}
                        >
                          <span
                            class="chevron inline-flex items-center justify-center w-4 shrink-0 opacity-80 transition-transform {subSecCollapsed
                              ? 'rotate-0'
                              : 'rotate-90'}"
                            class:closed={subSecCollapsed}
                          >
                            <Icon icon={iconChevron} size={14} />
                          </span>
                          <span class="section-name min-w-0 overflow-hidden text-ellipsis whitespace-nowrap leading-[1.2]">{subSection.label}</span>
                          <span class="count shrink-0 min-w-5 ml-auto px-1.5 rounded-full bg-muted text-muted-foreground text-ui-micro font-semibold text-center tabular-nums transition-opacity group-hover/header:opacity-0 group-focus-within/header:opacity-0 pointer-coarse:hidden">{subSection.rows.length}</span>
                        </button>
                        {#if sub.repoId && subSection.id !== "ignored" && (subSection.id === "staged" || subSection.rows.some((row) => row.kind !== "conflicted"))}
                          <span class="section-action absolute right-[0.3rem] top-1/2 -translate-y-1/2 inline-flex opacity-0 transition-opacity group-hover/header:opacity-100 group-focus-within/header:opacity-100 pointer-coarse:static pointer-coarse:translate-none pointer-coarse:opacity-100 pointer-coarse:pr-1">
                            <Button
                              class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                              variant="ghost"
                              size="icon-xs"
                              type="button"
                              aria-label={`${subSection.id === "staged" ? "Unstage" : "Stage"} all in ${subSection.label}`}
                              title={`${subSection.id === "staged" ? "Unstage" : "Stage"} all files in ${subSection.label}`}
                              disabled={mutating}
                              onclick={(event) => stageSubmoduleSection(info.path, subSection.id, event)}
                            >
                              <Icon icon={subSection.id === "staged" ? iconUnstage : iconStage} size={16} />
                            </Button>
                            {#if hasDiscardableRows(subSection.rows)}
                              <Button
                                class="relative text-destructive after:absolute after:-inset-1 after:content-[''] hover:bg-destructive/10 hover:text-destructive [&_svg:not([class*='size-'])]:size-4"
                                variant="ghost"
                                size="icon-xs"
                                type="button"
                                aria-label={`Discard all changes in ${subSection.label}`}
                                title={`Discard all changes in ${subSection.label}`}
                                disabled={mutating}
                                onclick={(event) => requestDiscardSection(subSection, event)}
                              >
                                <Icon icon={iconDiscard} size={16} />
                              </Button>
                            {/if}
                          </span>
                        {/if}
                      </div>
                      {#if !subSecCollapsed}
                        {@const subWindow = sliceDisplayWindow(
                          subDisplayByKey.get(`sub:${info.path}:${subSection.id}`) ?? [],
                          `sub:${info.path}:${subSection.id}`,
                          subSecCollapsed,
                        )}
                        {#if subWindow.first > 0}
                          <div
                            class="row-spacer"
                            aria-hidden="true"
                            style:height={`${subWindow.first * STATUS_ROW_HEIGHT}px`}
                          ></div>
                        {/if}
                        {#each subWindow.items as item (item.type === "file" ? item.row.key : item.key)}
                          {#if item.type === "folder"}
                            {@render renderFolderRow(item, `sub:${info.path}`, subSection.id)}
                          {:else}
                            {@render renderRow(item.row, sub.repoId, sub.root, info.path, item.depth)}
                          {/if}
                        {/each}
                        {#if subWindow.last < subWindow.total}
                          <div
                            class="row-spacer"
                            aria-hidden="true"
                            style:height={`${(subWindow.total - subWindow.last) * STATUS_ROW_HEIGHT}px`}
                          ></div>
                        {/if}
                      {/if}
                    </div>
                  {/each}
                {/if}
              {/if}
            {/if}
          </div>
        {/each}
      </div>
      <OverlayScrollbar viewport={treeElement} />
      </div>
    {:else if index !== null && mainChangeCount === 0 && !hasVisibleIgnored && extraModules.length === 0}
      <EmptyState icon={iconCheck} title="No changes" hint="Your working tree is clean." />
    {:else if sections.length === 0 && extraModules.length === 0}
      <EmptyState title="No matching changes" hint={`Nothing matches “${filterText}”.`} />
    {:else}
      <div class="relative flex-1 min-h-0 flex flex-col">
      <div
        class="tree flex-1 min-h-0 overflow-y-auto no-scrollbar pb-3 outline-none"
        role="tree"
        aria-label="Changed files"
        use:pullRefresh={{ onRefresh: () => { if (repoId) void refreshStatus(repoId); } }}
        tabindex="-1"
        bind:this={treeElement}
        use:trackTreeViewport
      >
        {#each sectionWindows as window, windowIndex (window.section.id)}
          {@const section = window.section}
          <!-- svelte-ignore a11y_no_static_element_interactions -->
          <div
            class="section"
            role="group"
            aria-labelledby={`section-${section.id}`}
            ondragover={(event) => onSectionDragOver(event, section.id)}
            ondrop={(event) => onSectionDrop(event, section.id, section.id)}
          >
            <div class="section-header group/header sticky top-0 z-2 flex items-center w-full h-6 box-border bg-card border-b border-border select-none" class:border-t={windowIndex > 0} style:background-color={dropSectionKey === section.id ? "var(--app-hover)" : null}>
              <button
                class="section-toggle flex-1 min-w-0 flex items-center gap-ui-3 h-6 bg-transparent border-0 text-muted-foreground text-ui-meta font-semibold px-2 cursor-pointer text-left hover:text-foreground focus-visible:outline-2 focus-visible:outline-ring focus-visible:-outline-offset-2"
                type="button"
                id={`section-${section.id}`}
                aria-expanded={!collapsed[section.id]}
                aria-label={`${section.label} (${section.rows.length + section.modules.length}), ${collapsed[section.id] ? "expand" : "collapse"}`}
                onclick={() => toggleSection(section.id)}
              >
                <span
                  class="chevron inline-flex items-center justify-center w-4 shrink-0 opacity-80 transition-transform {collapsed[section.id]
                    ? 'rotate-0'
                    : 'rotate-90'}"
                  class:closed={collapsed[section.id]}
                >
                  <Icon icon={iconChevron} size={14} />
                </span>
                <span class="section-name min-w-0 overflow-hidden text-ellipsis whitespace-nowrap leading-[1.2]">{section.label}</span>
                <span class="count shrink-0 min-w-5 ml-auto px-1.5 rounded-full bg-muted text-muted-foreground text-ui-micro font-semibold text-center tabular-nums transition-opacity group-hover/header:opacity-0 group-focus-within/header:opacity-0 pointer-coarse:hidden">{section.rows.length + section.modules.length}</span>
              </button>
              {#if repoId !== null && section.id !== "ignored" &&
                (section.id === "staged" || section.rows.some((row) => row.kind !== "conflicted"))}
                <span class="section-action absolute right-[0.3rem] top-1/2 -translate-y-1/2 inline-flex opacity-0 transition-opacity group-hover/header:opacity-100 group-focus-within/header:opacity-100 pointer-coarse:static pointer-coarse:translate-none pointer-coarse:opacity-100 pointer-coarse:pr-1">
                  <Hint label={`${section.id === "staged" ? "Unstage" : "Stage"} all files in ${section.label}`}>
                    {#snippet child({ props })}
                      <Button
                        {...props}
                        class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                        variant="ghost"
                        size="icon-xs"
                        type="button"
                        aria-label={`${section.id === "staged" ? "Unstage" : "Stage"} all in ${section.label}`}
                        disabled={mutating}
                        onclick={(event) => stageSection(section, event)}
                      >
                        <Icon icon={section.id === "staged" ? iconUnstage : iconStage} size={16} />
                      </Button>
                    {/snippet}
                  </Hint>
                  {#if hasDiscardableRows(section.rows)}
                    <Hint label={`Discard all changes in ${section.label}`}>
                      {#snippet child({ props })}
                        <Button
                          {...props}
                          class="relative text-destructive after:absolute after:-inset-1 after:content-[''] hover:bg-destructive/10 hover:text-destructive [&_svg:not([class*='size-'])]:size-4"
                          variant="ghost"
                          size="icon-xs"
                          type="button"
                          aria-label={`Discard all changes in ${section.label}`}
                          disabled={mutating}
                          onclick={(event) => requestDiscardSection(section, event)}
                        >
                          <Icon icon={iconDiscard} size={16} />
                        </Button>
                      {/snippet}
                    </Hint>
                  {/if}
                </span>
              {/if}
            </div>
            {#if !collapsed[section.id]}
              {#if window.first > 0}
                <div
                  class="row-spacer"
                  aria-hidden="true"
                  style:height={`${window.first * STATUS_ROW_HEIGHT}px`}
                ></div>
              {/if}
              {#each window.items as item (item.type === "file" ? item.row.key : item.key)}
                {#if item.type === "folder"}
                  {@render renderFolderRow(item, "", section.id)}
                {:else}
                  {@render renderRow(item.row, repoId, root, undefined, item.depth)}
                {/if}
              {/each}
              {#if window.last < window.total}
                <div
                  class="row-spacer"
                  aria-hidden="true"
                  style:height={`${(window.total - window.last) * STATUS_ROW_HEIGHT}px`}
                ></div>
              {/if}

              {#each section.modules as info, moduleIndex (info.path)}
                {@const display = submoduleDisplay(info)}
                {@const parts = splitPath(info.path)}
                <Hint label={moduleTitle(info)}>
                  {#snippet child({ props })}
                    <div
                      {...props}
                      class="row module-row group/row relative flex items-center gap-ui-4 min-w-0 h-6 min-h-6 box-border px-2 cursor-pointer [content-visibility:auto] [contain-intrinsic-size:auto_1.5rem] hover:bg-[color:var(--app-hover)]"
                      role="treeitem"
                      aria-selected="false"
                      aria-setsize={section.rows.length + section.modules.length}
                      aria-posinset={section.rows.length + moduleIndex + 1}
                      tabindex={-1}
                      aria-label={`${info.path}, submodule, ${display.detail}`}
                      oncontextmenu={(event) => submoduleMenu(event, info)}
                      use:swipeRow={{
                        onSwipeLeft: (x, y) =>
                          submoduleMenu(
                            new MouseEvent("contextmenu", { clientX: x, clientY: y }),
                            info,
                          ),
                        onLongPress: (x, y) =>
                          submoduleMenu(
                            new MouseEvent("contextmenu", { clientX: x, clientY: y }),
                            info,
                          ),
                      }}
                    >
                      <Icon icon={iconModule} size={14} />
                      <Hint label={moduleTitle(info)}>
                        {#snippet child({ props })}
                          <button
                            {...props}
                            class="module-open flex-1 basis-auto min-w-0 flex items-center gap-ui-4 bg-transparent border-0 p-0 text-left text-inherit cursor-pointer rounded-xs focus-visible:outline-2 focus-visible:outline-ring focus-visible:outline-offset-1"
                            type="button"
                            onclick={() => void openSubmodule(info)}
                          >
                            <span class="path flex-1 basis-auto min-w-0 flex items-baseline gap-ui-35 overflow-hidden text-xs leading-[1.25]">
                              <Hint label={info.path}>
                                {#snippet child({ props })}
                                  <span {...props} class={`base min-w-8 overflow-hidden text-ellipsis whitespace-nowrap font-normal ${display.tone === "danger" ? "text-[color:var(--app-deleted)]" : "text-foreground"}`}>{parts.base}</span>
                                {/snippet}
                              </Hint>
                              {#if parts.dir}
                                <Hint label={dirText(parts.dir)}>
                                  {#snippet child({ props })}
                                    <span {...props} class="dir grow min-w-0 max-w-[48%] ml-auto overflow-hidden text-ellipsis whitespace-nowrap text-right text-muted-foreground opacity-70 text-ui-micro">{dirText(parts.dir)}</span>
                                  {/snippet}
                                </Hint>
                              {/if}
                            </span>
                            {#if display.tag}
                              <Hint label={display.detail}>
                                {#snippet child({ props })}
                                  <span
                                    {...props}
                                    class={`module-tag shrink-0 max-w-[6.5rem] overflow-hidden text-ellipsis whitespace-nowrap text-ui-micro leading-[1.35] text-muted-foreground ${toneColorClass(display.tone)}`}
                                  >
                                    {display.tag}
                                  </span>
                                {/snippet}
                              </Hint>
                            {/if}
                          </button>
                        {/snippet}
                      </Hint>
                      <Hint label={`${info.path} · ${display.detail}`}>
                        {#snippet child({ props })}
                          <span
                            {...props}
                            class="kind shrink-0 w-4 inline-flex items-center justify-center text-ui-micro font-bold font-mono leading-none relative z-1 cursor-help text-[color:var(--app-modified)]"
                            aria-hidden="true"
                          >
                            S
                          </span>
                        {/snippet}
                      </Hint>
                      <span class="row-actions absolute right-5 top-1/2 -translate-y-1/2 flex items-center gap-px opacity-0 transition-opacity group-hover/row:opacity-100 group-focus-visible/row:opacity-100 group-has-[:focus-visible]/row:opacity-100 pointer-coarse:static pointer-coarse:translate-none pointer-coarse:opacity-100">
                        <span
                          aria-hidden="true"
                          class="pointer-events-none absolute -left-4 -top-ui-1 -bottom-ui-1 w-4 pointer-coarse:hidden bg-[linear-gradient(to_right,transparent,var(--background))] group-hover/row:bg-[linear-gradient(to_right,transparent,color-mix(in_srgb,var(--foreground)_5%,var(--background)))]"
                        ></span>
                        <Button
                          class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                          variant="ghost"
                          size="icon-xs"
                          type="button"
                          aria-label={`${info.initialized ? "Update" : "Initialize"} submodule ${info.path}`}
                          title={info.initialized
                            ? "Check out the commit the superproject records"
                            : "Initialize and update this submodule"}
                          tabindex={-1}
                          disabled={moduleBusy !== null}
                          onclick={() => void updateSubmodule(info)}
                        >
                          <Icon icon={iconUpdate} size={16} />
                        </Button>
                        {#if info.initialized}
                          <Hint label="Open this submodule as a tab">
                            {#snippet child({ props })}
                              <Button
                                {...props}
                                class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                                variant="ghost"
                                size="icon-xs"
                                type="button"
                                aria-label={`Open submodule ${info.path}`}
                                tabindex={-1}
                                onclick={() => void openSubmodule(info)}
                              >
                                <Icon icon={iconOpen} size={16} />
                              </Button>
                            {/snippet}
                          </Hint>
                        {/if}
                        <Button
                          class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                          variant="ghost"
                          size="icon-xs"
                          type="button"
                          aria-label={`Sync submodule ${info.path}`}
                          title="Rewrite the URL from .gitmodules into the repo config"
                          tabindex={-1}
                          disabled={moduleBusy !== null}
                          onclick={() => void syncSubmodule(info)}
                        >
                          <Icon icon={iconSync} size={16} />
                        </Button>
                      </span>
                    </div>
                  {/snippet}
                </Hint>
              {/each}
            {/if}
          </div>
        {/each}
      </div>
      <OverlayScrollbar viewport={treeElement} />
      </div>
    {/if}
  {:else if statusError !== null}
    <!-- The first repo_status failed: an error state with a Retry instead
         of a spinner indistinguishable from a slow first load. -->
    <div class="flex-1 min-h-0 flex flex-col items-center justify-center gap-2 px-4 py-8 text-center text-muted-foreground select-none" role="alert">
      <p class="empty-title m-0 text-ui-base font-medium text-foreground">Couldn't load status</p>
      <p class="m-0 max-w-64 text-ui-xs break-words">{statusError}</p>
      {#if repoId}
        <Button variant="outline" size="sm" onclick={() => void refreshStatus(repoId)}>
          <Icon icon={iconRefresh} size={16} />
          Retry
        </Button>
      {/if}
    </div>
  {:else}
    <div class="empty-state flex-1 min-h-0 flex flex-col items-center justify-center gap-ui-3 px-4 py-8 text-center text-muted-foreground select-none" role="status">
      <Spinner class="size-4" role="presentation" aria-hidden="true" />
      <p class="empty-title m-0 text-ui-base font-medium text-foreground">Loading changes…</p>
    </div>
  {/if}

  {#if !showIgnored && ignoredCount > 0}
    <!-- Ignored entries exist but the group is toggled off (task 1.7):
         one quiet hint row so the toggle is discoverable. -->
    <div class="flex shrink-0 items-center gap-1 border-t border-border px-2 py-1 text-ui-micro text-muted-foreground">
      <span class="min-w-0 flex-1 overflow-hidden text-ellipsis whitespace-nowrap">
        {ignoredCount} ignored file{ignoredCount === 1 ? "" : "s"} hidden
      </span>
      <button
        type="button"
        class="shrink-0 cursor-pointer border-0 bg-transparent p-0 font-medium text-primary-ink hover:underline"
        onclick={() => statusIgnoredPrefs.setShow(true)}
      >
        Show
      </button>
    </div>
  {/if}

  {#if repoId}
    <!-- The ONE sticky composer (plan §6.1): docked to the panel's bottom
         edge while the changes list scrolls above; its scope chips
         (owning repo + every dirty submodule) retarget the message draft,
         staging context and commit action in place. Replaces the embedded
         per-accordion composers. -->
    <CommitBar {repoId} scopes={commitScopes} onCommitted={refreshAll} />
  {/if}
</aside>

<ConfirmDialog
  bind:open={
    () => discardCandidates.length > 0,
    (v) => {
      if (!v) discardCandidates = [];
    }
  }
  title={discardCandidates.length > 0 &&
  discardCandidates.every((c) => c.kind === "untracked")
    ? discardCandidates.length > 1
      ? `Delete ${discardCandidates.length} untracked files?`
      : `Delete ${discardCandidates[0]!.submodulePath ? `${discardCandidates[0]!.submodulePath}/${discardCandidates[0]!.entry.path}` : discardCandidates[0]!.entry.path}?`
    : discardCandidates.length > 1
      ? `Discard changes to ${discardCandidates.length} files?`
      : discardCandidates[0]
        ? `Discard changes to ${discardCandidates[0].submodulePath ? `${discardCandidates[0].submodulePath}/${discardCandidates[0].entry.path}` : discardCandidates[0].entry.path}?`
        : ""}
  message={
    (discardCandidates.length > 0 &&
    discardCandidates.every((c) => c.kind === "untracked")
      ? discardCandidates.length > 1
        ? `These ${discardCandidates.length} untracked files are deleted from the working copy.`
        : "This untracked file is deleted from the working copy."
      : discardCandidates.some((c) => c.section === "staged")
        ? discardCandidates.length > 1
          ? `Changes to these ${discardCandidates.length} files — including staged changes — are discarded: each file resets to HEAD as a whole, index included (untracked files are deleted).`
          : "Changes to this file — including staged changes — are discarded: the file resets to HEAD as a whole, index included (untracked files are deleted)."
        : discardCandidates.length > 1
          ? `Unstaged changes to these ${discardCandidates.length} files are discarded from the working copy. Discarding a file resets it to HEAD as a whole, so staged changes on the same file are discarded too (untracked files are deleted).`
          : "Unstaged changes to this file are discarded from the working copy. Discarding a file resets it to HEAD as a whole, so staged changes on the same file are discarded too (untracked files are deleted).") +
    (checkpointsEnabled
      ? " A checkpoint is created first — restorable from the Undo panel."
      : " No checkpoint is created (checkpoints are disabled in Settings).")
  }
  confirmLabel={discardCandidates.length > 0 &&
  discardCandidates.every((c) => c.kind === "untracked")
    ? "Delete file"
    : "Discard changes"}
  danger
  onConfirm={() => void onDiscardConfirmed()}
/>

{#if stashTargetPaths !== null && repoId}
  <!-- "Stash selected" dialog: pathspec stash push of just the selection
       (message + include-untracked, mirroring the stash panel's form). -->
  <DialogShell
    bind:open={
      () => stashTargetPaths !== null,
      (v) => {
        if (!v) stashTargetPaths = null;
      }
    }
    labelledBy="stash-selected-title"
    width="24rem"
    onsubmit={() => void onStashSelectedConfirmed()}
  >
    {#snippet children()}
      <!-- Snippet bodies don't inherit the outer {#if} narrowing — capture
           the path list into a local and re-guard. -->
      {@const paths = stashTargetPaths}
      {#if paths}
        <h2 id="stash-selected-title" class="sdlg-title">
          Stash {paths.length === 1 ? paths[0] : `${paths.length} selected paths`}?
        </h2>
        <p class="sdlg-message">
          The selected paths' changes move to a stash; the worktree copies
          reset to HEAD.
        </p>
        <Input
          class="mb-2 h-auto w-full rounded px-2 py-1 text-xs"
          type="text"
          placeholder="Stash message (optional)"
          aria-label="Stash message"
          data-autofocus
          bind:value={stashTargetMessage}
        />
        <label class="flex cursor-pointer items-center gap-1.5 text-xs text-muted-foreground">
          <input type="checkbox" class="m-0 accent-primary" bind:checked={stashTargetIncludeUntracked} />
          <span>include untracked files under the selected paths</span>
        </label>
      {/if}
    {/snippet}
    {#snippet actions()}
      <button class="sdlg-secondary" type="button" onclick={() => (stashTargetPaths = null)}>
        Cancel
      </button>
      <button class="sdlg-primary" type="submit" disabled={stashTargetBusy}>
        {stashTargetBusy ? "Stashing…" : "Stash"}
      </button>
    {/snippet}
  </DialogShell>
{/if}

{#if repoId}
  <GitignoreGallery
    bind:open={galleryOpen}
    {repoId}
    onApplied={onAfterMutation}
  />
{/if}

