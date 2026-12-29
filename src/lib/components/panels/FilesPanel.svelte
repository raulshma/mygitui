<!--
  FilesPanel — the workdir file browser (the `files` panel).

  VS Code-explorer interaction model:
  - Lazy gitignore-aware tree: expanding a directory lists exactly that
    level (`repo_list_dir`); listings are cached in the tree model.
  - Status badges roll up from the repo status (built once per snapshot,
    never per render) with VS Code-style folder dots.
  - Click selects; clicking a file opens it (typed `files-open-path` event
    handled by RepoView); chevron/Enter toggles dirs; submodules open as
    their own repo tab.
  - Keyboard: arrows/Home/End navigate, Right/Left expand/collapse,
    Enter opens, F2 renames, Delete deletes, typing jumps to the filter
    (Ctrl+F too, routed through the keybinds engine while the tree holds
    focus).
  - Virtualized: fixed 24px rows via the shared VirtualList (spacer +
    absolutely-positioned window, overscan), like BlameView.
  - Context menu: open, diff (when changed), file history, blame, copy
    paths, reveal in status, external editor, new/rename/delete.
  - Workstream A §5.6: one PanelHeader row (title + inline filter on
    toggle + refresh + overflow) replaced the toolbar stack; per-row file
    sizes are hidden by default (toggle in the overflow, persisted).
-->
<script lang="ts">
  import { tick } from "svelte";
  import type {
    ConflictPolicy,
    FileTransferDirection,
    RepoStatus,
  } from "$lib/ipc/types";
  import { onRepoChange } from "$lib/events/repoEvents";
  import {
    checkTransferConflicts,
    closeRepoDirect,
    copyEntries,
    createEntry,
    deleteEntry,
    exportEntries,
    hostRelayExport,
    hostRelayImport,
    importEntries,
    listDir,
    openRepoDirect,
    pickFiles,
    pickFolder,
    remoteRepoOpenDirect,
    renameEntry,
    stagingCleanupDir,
  } from "$lib/ipc/client";
  import {
    basenameOf,
    fileTransferStore,
    formatTransferBytes,
    formatTransferPercent,
    joinLocalPath,
    nextTransferId,
    type FileClipboardState,
    type MachineKind,
  } from "$lib/stores/fileTransfer.svelte";
  import { Progress } from "$lib/components/ui/progress/index.js";
  import {
    buildStatusBadges,
    createRoot,
    filterRows,
    findNode,
    flattenVisible,
    insertEntry,
    insertListing,
    insertPendingDestinationRows,
    removeEntry,
    renameEntry as renameNode,
    restoreExpanded,
    type BadgeKind,
    type FileNode,
    type FlatRow,
    type PendingDestinationEntry,
  } from "./fileTreeModel";
  import { fileTreePrefs } from "./fileTreePrefs.svelte";
  import { hostRemovePath, pickExistingFolderDestination } from "$lib/stores/hostClone";
  import VirtualList from "$lib/components/layout/VirtualList.svelte";
  import PanelHeader from "$lib/components/layout/PanelHeader.svelte";
  import OverflowMenu from "$lib/components/layout/OverflowMenu.svelte";
  import { fileIconForPath, fileIconColorForPath, type FileIconTheme } from "$lib/components/icons/fileIcons";
  import { fileIconPreferences } from "$lib/components/icons/fileIconPreferences.svelte";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { Spinner } from "$lib/components/ui/spinner/index.js";
  import EmptyState from "../layout/EmptyState.svelte";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import * as DropdownMenu from "$lib/components/ui/dropdown-menu/index.js";
  import { contextMenu, type MenuEntry } from "$lib/components/menu/contextMenuStore.svelte";
  import { showMenuAt } from "$lib/components/menu/contextMenuStore.svelte";
  import ConfirmDialog from "$lib/components/safety/ConfirmDialog.svelte";
  import PromptDialog from "$lib/components/safety/PromptDialog.svelte";
  import { emitUiEvent, onUiEvent } from "$lib/palette/events";
  import { openPath } from "@tauri-apps/plugin-opener";
  import { tempDir } from "@tauri-apps/api/path";
  import { isTauri, pathsFromDataTransfer } from "$lib/entry/dragdrop";
  import { openTab, parseHostUri, parseSshUri, tabStore } from "$lib/stores/tabs.svelte";
  import { machineFilesStore } from "$lib/stores/machineFiles.svelte";
  import { machineFilesPrefs } from "$lib/stores/machineFilesPrefs.svelte";
  import { overviewStore } from "$lib/overview/overviewStore.svelte";
  import { toast } from "$lib/toast";
  import { copyText } from "$lib/clipboard";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { closedDialog, openDialog, type DialogState } from "$lib/state/dialog";

  let {
    repoId,
    root,
    status = null,
    /** Whether this repository lives on a remote SSH device. */
    remote = false,
    /** Path of the file open in the center workspace (reveal button). */
    activeFile = null,
    /** Path to reveal once initial hydration finishes (e.g. first lazy switch with a diff open). */
    initialRevealPath = null,
  }: {
    repoId: string;
    /** Worktree root (absolute; for opening submodules as repo tabs). */
    root: string;
    status?: RepoStatus | null;
    remote?: boolean;
    activeFile?: string | null;
    initialRevealPath?: string | null;
  } = $props();

  const isRemote = $derived(
    remote || root.startsWith("ssh://") || root.startsWith("host://"),
  );

  /**
   * A machine address resolved from a tab root URI — the one resolver
   * behind every `"local" | "device" | "host"` cascade in this panel
   * (this repo's machine, a clipboard source's machine). `checkoutPath`
   * is the repo's absolute path ON that machine; ids are null on the
   * lanes that don't use them.
   */
  interface MachineAddress {
    kind: MachineKind;
    deviceId: string | null;
    hostId: string | null;
    checkoutPath: string;
  }
  function machineAddressOf(rootUri: string): MachineAddress {
    if (rootUri.startsWith("ssh://")) {
      const parsed = parseSshUri(rootUri);
      return {
        kind: "device",
        deviceId: parsed?.deviceId ?? null,
        hostId: null,
        checkoutPath: parsed?.path ?? rootUri,
      };
    }
    if (rootUri.startsWith("host://")) {
      const parsed = parseHostUri(rootUri);
      return {
        kind: "host",
        deviceId: null,
        hostId: parsed?.hostId ?? null,
        checkoutPath: parsed?.path ?? rootUri,
      };
    }
    return { kind: "local", deviceId: null, hostId: null, checkoutPath: rootUri };
  }

  /** Machine this panel's repo lives on (inter-host paste routing). */
  const machine = $derived(machineAddressOf(root));
  const machineKind = $derived(machine.kind);
  const machineDeviceId = $derived(machine.deviceId);
  const machineHostId = $derived(machine.hostId);
  const checkoutPath = $derived(machine.checkoutPath);

  const iconAddFile = $derived(appIcon("post-add")!);
  const iconAddFolder = $derived(appIcon("create-new-folder")!);
  const iconChevronDown = $derived(appIcon("chevron-down")!);
  const iconChevronRight = $derived(appIcon("chevron-right")!);
  const iconClose = $derived(appIcon("close")!);
  const iconCollapseAll = $derived(appIcon("collapse-all")!);
  const iconDownload = $derived(appIcon("download")!);
  const iconExpandAll = $derived(appIcon("expand-all")!);
  const iconFolder = $derived(appIcon("folder")!);
  const iconFolderOpen = $derived(appIcon("folder-open")!);
  const iconRefresh = $derived(appIcon("refresh")!);
  const iconReveal = $derived(appIcon("file-open")!);
  const iconSearch = $derived(appIcon("search")!);
  const iconSubmodule = $derived(appIcon("alt-route")!);
  const iconUpload = $derived(appIcon("upload")!);

  // --- Tree state -----------------------------------------------------------

  const FILE_ROW_HEIGHT = 24;
  const ROW_OVERSCAN = 12;
  const INDENT_PX = 12;
  /** Safety caps for recursive Expand all / Expand subtree on huge repos. */
  const MAX_EXPAND_DIRS = 200;
  const MAX_EXPAND_DEPTH = 10;

  let tree = $state<FileNode>(createRoot());
  /** Local filter query ("" = plain tree view). */
  let filter = $state("");
  /**
   * Filter input visibility (Workstream A §5.6): the input expands inline
   * in the PanelHeader row on toggle instead of squatting in the toolbar.
   */
  let filterOn = $state(false);
  // null, not undefined: bound via bind:ref on ui Input, whose ref prop has
  // a fallback (`$bindable(null)`) — Svelte 5 throws `props_invalid_value`
  // when a parent binds an undefined variable to it.
  let filterInputEl: HTMLInputElement | null = $state(null);
  /** The panel root (Ctrl+F routing: only the focused panel reacts). */
  let panelEl: HTMLElement | undefined = $state(undefined);
  let rootLoading = $state(false);
  let expandingAll = $state(false);
  let loadError = $state<string | null>(null);
  /** Path of the single selected row (selection model = one). */
  let selectedPath = $state("");
  /** Flash highlight target for reveal actions (cleared after a beat). */
  let revealHighlight = $state<string | null>(null);
  /** Queued reveal target if a reveal arrived before the initial root listing landed. */
  let pendingRevealPath: string | null = null;

  /** Status badges per path/dir — one build per status snapshot. */
  const badges = $derived(buildStatusBadges(status?.entries ?? []));

  /**
   * Pending destination rows for THIS repo's transfers: files /
   * folders being copied in appear in the tree immediately (row fills
   * with the transfer percentage) instead of only materializing when
   * the post-transfer refresh lands. Sources are the backend's planned
   * `created_paths` (post-conflict-resolution); during the scan phase
   * the requested label stands in until the plan arrives. Exports to a
   * machine folder (`from_repo`) never placeholder here.
   */
  const pendingDestinationEntries = $derived.by((): PendingDestinationEntry[] => {
    const out: PendingDestinationEntry[] = [];
    const seen = new Set<string>();
    for (const tx of fileTransferStore.transfersFor(repoId)) {
      if (tx.direction === "from_repo") continue;
      const destDir = tx.dest_dir ?? "";
      const planned =
        tx.created_paths && tx.created_paths.length > 0
          ? tx.created_paths
          : tx.phase === "scanning" && tx.current_file
            ? [
                destDir
                  ? `${destDir}/${basenameOf(tx.current_file)}`
                  : basenameOf(tx.current_file),
              ]
            : [];
      for (const p of planned) {
        if (!p || p.startsWith("/") || p.includes("://") || seen.has(p)) continue;
        seen.add(p);
        const base = basenameOf(p);
        const isDir = tx.current_file.startsWith(`${base}/`);
        out.push({
          path: p,
          kind: isDir ? "dir" : "file",
          transferId: tx.transfer_id,
        });
      }
    }
    return out;
  });
  const pendingPaths = $derived(new Set(pendingDestinationEntries.map((entry) => entry.path)));

  /** Rows on display: filter view or the flattened expanded tree (+ pending). */
  const visibleRows = $derived(flattenVisible(tree));
  const rows = $derived.by(() => {
    if (filter.trim() !== "") return filterRows(tree, filter);
    return insertPendingDestinationRows(tree, visibleRows, pendingDestinationEntries);
  });

  // Keyboard navigation already knows the index. Recheck the path because
  // expansion, filtering and incoming transfers can shift rows underneath it.
  let selectionHint = $state(-1);
  const selectedIndex = $derived.by(() => {
    if (!selectedPath) return -1;
    if (rows[selectionHint]?.node.path === selectedPath) return selectionHint;
    return rows.findIndex((row) => row.node.path === selectedPath);
  });

  // --- Viewport (virtualization) --------------------------------------------
  //
  // The shared VirtualList owns the viewport tracking + windowing; the
  // panel only drives it for keyboard nav (scrollToIndex) and focus
  // hand-off from the filter box (element()). Rows render through its
  // snippet with the original ids (files-row-<index>) so the
  // aria-activedescendant tree keeps working.

  /** The VirtualList instance surface this panel drives. */
  interface VirtualListApi {
    scrollToIndex(index: number, align?: "nearest" | "center"): void;
    viewportSize(): number;
    viewportScrollTop(): number;
    element(): HTMLDivElement | null;
  }

  let list = $state<VirtualListApi | undefined>(undefined);

  // --- Expand / collapse all & per-subtree ----------------------------------

  /** Every directory node beneath `node` (optionally including `node`). */
  function collectDirs(node: FileNode, includeSelf = false, out: FileNode[] = []): FileNode[] {
    if (includeSelf && node.kind === "dir" && node.path !== "") {
      out.push(node);
    }
    if (node.children === null) return out;
    for (const child of node.children) {
      if (child.kind === "dir") {
        out.push(child);
        collectDirs(child, false, out);
      }
    }
    return out;
  }

  /** Whether any directory under root is currently expanded. */
  const anyExpanded = $derived.by(() => {
    function walk(node: FileNode): boolean {
      if (node.children === null) return false;
      for (const child of node.children) {
        if (child.kind === "dir" && child.expanded) return true;
        if (child.kind === "dir" && child.children !== null && walk(child)) return true;
      }
      return false;
    }
    return walk(tree);
  });

  /** Collapses every directory in the tree and clears persisted expansion. */
  function collapseAll(): void {
    for (const dir of collectDirs(tree)) {
      dir.expanded = false;
    }
    fileTreePrefs.clearExpanded(root);
    if (selectedPath !== "" && selectedIndex === -1) {
      selectedPath = "";
    }
  }

  /** Collapses a directory and all of its expanded descendants. */
  function collapseSubtree(target: FileNode): void {
    if (target.kind !== "dir") return;
    const collapsedPaths: string[] = [];
    for (const dir of collectDirs(target, true)) {
      if (dir.expanded) {
        dir.expanded = false;
        collapsedPaths.push(dir.path);
      }
    }
    if (collapsedPaths.length > 0) {
      fileTreePrefs.setManyExpanded(root, collapsedPaths, false);
    }
  }

  /**
   * Expands directories breadth-first starting from `scope` (root for Expand
   * all, or a single folder for Expand subtree), listing unloaded directories
   * in parallel per level up to `MAX_EXPAND_DIRS` / `MAX_EXPAND_DEPTH`.
   */
  async function expandSubtree(scope: FileNode): Promise<void> {
    if (scope.kind !== "dir") return;
    const token = ++listToken;
    expandingAll = true;
    const expandedPaths: string[] = [];
    let count = 0;
    let capped = false;
    try {
      let frontier: FileNode[] =
        scope.path === ""
          ? (scope.children ?? []).filter((c) => c.kind === "dir")
          : [scope];
      for (let depth = 0; depth < MAX_EXPAND_DEPTH && frontier.length > 0; depth++) {
        if (token !== listToken) return;
        const batch: FileNode[] = [];
        for (const dir of frontier) {
          if (count >= MAX_EXPAND_DIRS) {
            capped = true;
            break;
          }
          count += 1;
          batch.push(dir);
        }
        if (batch.length === 0) break;

        const unlisted = batch.filter((d) => d.children === null);
        if (unlisted.length > 0) {
          const listings = await Promise.all(
            unlisted.map(async (dir) => {
              try {
                return { dir, result: await listDir(repoId, dir.path, fileTreePrefs.showIgnored) };
              } catch {
                return { dir, result: null };
              }
            }),
          );
          if (token !== listToken) return;
          for (const entry of listings) {
            if (entry.result !== null) {
              insertListing(tree, entry.result);
            }
          }
        }

        const nextFrontier: FileNode[] = [];
        for (const dir of batch) {
          const live = findNode(tree, dir.path);
          if (!live || live.kind !== "dir") continue;
          if (!live.expanded) {
            live.expanded = true;
            expandedPaths.push(live.path);
          }
          if (live.children !== null) {
            for (const child of live.children) {
              if (child.kind === "dir") nextFrontier.push(child);
            }
          }
        }
        frontier = nextFrontier;
        if (capped) break;
      }
      if (expandedPaths.length > 0) {
        fileTreePrefs.setManyExpanded(root, expandedPaths, true);
      }
      if (capped) {
        toast(`Expanded first ${MAX_EXPAND_DIRS} folders`, { kind: "info" });
      }
    } finally {
      if (token === listToken) expandingAll = false;
    }
  }

  function expandAll(): Promise<void> {
    return expandSubtree(tree);
  }

  // --- Listing --------------------------------------------------------------

  /** Stale-response guard: listings from an older repo (or a superseded
   * refresh) never touch the tree. */
  let listToken = 0;

  async function listInto(path: string, expand: boolean): Promise<void> {
    const token = ++listToken;
    try {
      const result = await listDir(repoId, path, fileTreePrefs.showIgnored);
      if (token !== listToken) return;
      const node = insertListing(tree, result);
      if (node && expand) {
        node.expanded = true;
        fileTreePrefs.setExpanded(root, path, true);
      }
      loadError = null;
    } catch (err) {
      if (token !== listToken) return;
      loadError = String(err);
    }
  }

  /** Re-list the root and every already-listed expanded dir (refresh). */
  async function refreshTree(): Promise<void> {
    const token = ++listToken;
    // Snapshot expanded dirs BEFORE insertListing replaces tree.children.
    const expandedPaths = collectExpanded(tree);
    rootLoading = true;
    try {
      const result = await listDir(repoId, "", fileTreePrefs.showIgnored);
      if (token !== listToken) return;
      insertListing(tree, result);
      loadError = null;
    } catch (err) {
      if (token !== listToken) return;
      loadError = String(err);
    } finally {
      if (token === listToken) rootLoading = false;
    }
    // Expanded dirs refresh in parallel after the root lands: a deep tree
    // used to pay 1 sequential IPC round-trip per dir per refresh. Errors
    // are silent (a dir may have been deleted externally — it disappears
    // on collapse/expand). Sort parents before children so inserting a
    // parent listing never overwrites a child's children.
    if (expandedPaths.length === 0) return;
    expandedPaths.sort((a, b) => a.split("/").length - b.split("/").length);
    const results = await Promise.all(
      expandedPaths.map(async (path) => {
        try {
          return { path, result: await listDir(repoId, path, fileTreePrefs.showIgnored) };
        } catch {
          return { path, result: null };
        }
      }),
    );
    if (token !== listToken) return;
    for (const entry of results) {
      if (entry.result === null) {
        removeEntry(tree, entry.path);
      } else {
        const node = insertListing(tree, entry.result);
        if (node) node.expanded = true;
      }
    }
  }

  function collectExpanded(node: FileNode): string[] {
    const out: string[] = [];
    if (node.children === null) return out;
    for (const child of node.children) {
      if (
        (child.kind === "dir") &&
        child.expanded &&
        child.children !== null
      ) {
        out.push(child.path);
        out.push(...collectExpanded(child));
      }
    }
    return out;
  }

  function toggleDir(node: FileNode): void {
    if (pendingPaths.has(node.path)) return; // pending destination row
    if (node.kind !== "dir" && node.kind !== "submodule") return;
    if (node.kind === "submodule") {
      // Submodules are separate repos: open them as a tab (SubmodulePanel
      // precedent) instead of browsing another repo's tree inline.
      void openTab(`${root}/${node.path}`);
      return;
    }
    if (node.children === null) {
      void listInto(node.path, true);
    } else {
      node.expanded = !node.expanded;
      fileTreePrefs.setExpanded(root, node.path, node.expanded);
    }
  }

  function openFile(node: FileNode): void {
    if (pendingPaths.has(node.path)) return; // still copying in
    emitUiEvent("files-open-path", { repoId, path: node.path });
  }

  function activate(node: FileNode): void {
    if (pendingPaths.has(node.path)) return; // pending destination row
    selectedPath = node.path;
    if (node.kind === "dir" || node.kind === "submodule") {
      toggleDir(node);
    } else {
      openFile(node);
    }
  }

  // --- Hydration / external refresh ----------------------------------------

  // Rebuild when the repo tab changes; hydrate the persisted expanded set
  // first (never inside `$derived` — the store writes `$state`).
  $effect(() => {
    fileTreePrefs.ensure(root);
  });

  let hydratedRootFor = $state<string | null>(null);
  $effect(() => {
    // New repo tab: fresh tree, then expand whatever was persisted.
    if (hydratedRootFor === repoId) return;
    hydratedRootFor = repoId;
    listToken++;
    tree = createRoot();
    selectedPath = "";
    filter = "";
    void (async () => {
      rootLoading = true;
      await refreshTree();
      // Persisted expansion restores to a fixed point: after the root
      // lists, only level-1 dirs are visible and each restored level
      // reveals the next (restoreExpanded lists levels in parallel).
      const token = listToken;
      await restoreExpanded(
        tree,
        (path) => fileTreePrefs.isExpanded(root, path),
        async (path) => {
          try {
            return await listDir(repoId, path, fileTreePrefs.showIgnored);
          } catch {
            return null; // dir deleted since it was persisted — skip
          }
        },
        () => token !== listToken,
      );
      if (token !== listToken) return;
      const queued = pendingRevealPath ?? initialRevealPath;
      pendingRevealPath = null;
      if (queued) void revealPath(queued);
    })();
  });

  // External changes (backend watcher/poller): re-list the visible tree.
  // Debounced — one mutation can surface as a burst of events, and each
  // refresh costs one listing per expanded dir — AND throttled to one full
  // refresh per window: under continuous writes the watcher force-flushes a
  // batch every 2s (watcher.rs MAX_WINDOW), so an SSH-backed repo would
  // otherwise pay one SFTP round-trip per expanded dir every ~2.5s for a
  // tree that rarely changed. `full` resyncs and an unlisted (empty) tree
  // bypass the throttle; manual refreshes call refreshTree directly and are
  // never throttled.
  const WATCHER_REFRESH_MIN_MS = 3_000;
  let repoChangeTimer: ReturnType<typeof setTimeout> | null = null;
  /** When the last watcher-driven refresh ran (throttle window start). */
  let lastWatcherRefreshAt = 0;
  /** The current burst contained a `full` resync (lifts the throttle). */
  let burstHasFull = false;

  function runWatcherRefresh(): void {
    repoChangeTimer = null;
    const treeEmpty = tree.children === null || tree.children.length === 0;
    const sinceLast = Date.now() - lastWatcherRefreshAt;
    if (!burstHasFull && !treeEmpty && sinceLast < WATCHER_REFRESH_MIN_MS) {
      // Inside the window: hold the refresh for the trailing edge so the
      // burst is still applied, just not at watcher speed.
      repoChangeTimer = setTimeout(
        runWatcherRefresh,
        WATCHER_REFRESH_MIN_MS - sinceLast,
      );
      return;
    }
    burstHasFull = false;
    lastWatcherRefreshAt = Date.now();
    void refreshTree();
  }

  $effect(() => {
    const unregister = onRepoChange({
      filter: (change) => change.repo_id === repoId,
      handle: (change) => {
        burstHasFull = burstHasFull || change.full;
        if (repoChangeTimer) clearTimeout(repoChangeTimer);
        repoChangeTimer = setTimeout(runWatcherRefresh, 500);
      },
    });
    return () => {
      unregister();
      if (repoChangeTimer) {
        clearTimeout(repoChangeTimer);
        repoChangeTimer = null;
      }
    };
  });

  // Status refreshes (watcher-driven) re-roll badges automatically via the
  // derived; the tree itself only refreshes on explicit user action.

  // --- Reveal ---------------------------------------------------------------

  /** Reveal + flash-highlight a path (palette command / status menus). */
  async function revealPath(path: string): Promise<void> {
    if (tree.children === null) {
      pendingRevealPath = path;
      return;
    }
    if (filter.trim() !== "") filter = "";
    const segments = path.split("/");
    for (let i = 1; i < segments.length; i++) {
      const dir = segments.slice(0, i).join("/");
      const dirNode = findNode(tree, dir);
      if (!dirNode) return;
      if (dirNode.children === null) {
        await listInto(dir, true);
      } else if (!dirNode.expanded) {
        dirNode.expanded = true;
        fileTreePrefs.setExpanded(root, dir, true);
      }
    }
    selectedPath = path;
    revealHighlight = path;
    setTimeout(() => {
      if (revealHighlight === path) revealHighlight = null;
    }, 1600);

    // Wait for Svelte to flush newly-expanded rows into VirtualList's spacer
    // before computing scrollTop; retry once on the next frame if the panel
    // was just revealed and hasn't been laid out yet.
    const scrollToRevealed = (): boolean => {
      const index = rows.findIndex((row) => row.node.path === path);
      if (index === -1 || !list) return false;
      const viewHeight = list.viewportSize();
      list.scrollToIndex(index, "center");
      return viewHeight > 0;
    };
    await tick();
    if (!scrollToRevealed() && typeof requestAnimationFrame === "function") {
      requestAnimationFrame(() => {
        scrollToRevealed();
      });
    }
  }

  $effect(() => {
    return onUiEvent("files-reveal-path", (detail) => {
      if (detail.repoId !== repoId) return;
      const target = detail.path ?? activeFile;
      if (target) void revealPath(target);
    });
  });

  // Ctrl+F follows focus (the keybinds engine owns the combo globally —
  // see the `diff.find` command): inside this panel it filters files. Keep
  // -alive mounting means several instances are live, so the focus guard
  // picks the one the user is working in.
  $effect(() => {
    return onUiEvent("files-filter", () => {
      if (!panelEl?.contains(document.activeElement)) return;
      void openFilter();
    });
  });

  // --- File ops ---------------------------------------------------------------

  /** One file-tree prompt dialog: args (incl. the submit action) travel with open. */
  let prompt = $state<
    DialogState<{
      title: string;
      message: string;
      placeholder: string;
      initial: string;
      confirmLabel: string;
      onSubmit: (value: string) => void | Promise<void>;
    }>
  >(closedDialog());
  /** One file-tree confirm dialog: args travel with open. */
  let confirm = $state<
    DialogState<{
      title: string;
      message: string;
      confirmLabel?: string;
      danger?: boolean;
      onConfirm: () => void | Promise<void>;
    }>
  >(closedDialog());
  /** Where a pending New File/Folder should land. */
  let newEntryDir = $state("");
  /** Highlighted drop destination directory (`""` = repo root, `null` = not dragging). */
  let dropTargetDir = $state<string | null>(null);

  $effect(() => {
    fileTransferStore.start();
  });

  const activeTransfers = $derived(fileTransferStore.transfersFor(repoId));
  const selectedNode = $derived.by(() => {
    const row = rows[selectedIndex];
    if (row) return row.pendingDestinationTransferId === undefined ? row.node : null;
    return selectedPath ? findNode(tree, selectedPath) : null;
  });
  const canCopySelected = $derived(
    selectedNode !== null && selectedNode.kind !== "submodule",
  );

  function parentDirOf(path: string): string {
    const idx = path.lastIndexOf("/");
    return idx === -1 ? "" : path.slice(0, idx);
  }

  function targetDirForNode(node: FileNode | null): string {
    if (!node) return "";
    return node.kind === "dir" ? node.path : parentDirOf(node.path);
  }

  function targetDirForSelection(): string {
    return targetDirForNode(selectedNode);
  }

  function transferVerb(direction: FileTransferDirection): string {
    switch (direction) {
      case "to_repo":
        return "Copying to repo";
      case "from_repo":
        return "Copying to machine";
      case "within_repo":
        return "Copying";
    }
  }

  function countLabel(n: number): string {
    return `${n} item${n === 1 ? "" : "s"}`;
  }

  async function refreshAfterRepoTransfer(
    destDir: string,
    createdPaths: string[],
  ): Promise<void> {
    if (destDir !== "") {
      const dirNode = findNode(tree, destDir);
      if (dirNode && dirNode.kind === "dir") {
        dirNode.expanded = true;
        fileTreePrefs.setExpanded(root, destDir, true);
      }
    }
    await refreshTree();
    if (createdPaths.length > 0 && createdPaths[0]) {
      selectedPath = createdPaths[0];
    }
  }

  async function confirmOverwriteIfNeeded(
    destRepoId: string | null,
    destDir: string,
    names: string[],
    run: (policy: ConflictPolicy) => Promise<void>,
    // Machine-destination transfers (`destRepoId === null`) route the
    // conflict check through this repo so it stats the destination on
    // the same machine the export writes to (paired-Host tabs).
    routeRepoId?: string,
  ): Promise<void> {
    let conflicts: string[] = [];
    try {
      conflicts = await checkTransferConflicts(destRepoId, destDir, names, {
        absoluteDestDir: destRepoId === null,
        routingRepoId: routeRepoId ?? null,
      });
    } catch {
      conflicts = [];
    }
    if (conflicts.length === 0) {
      await run("rename");
      return;
    }
    const preview =
      conflicts.length <= 3
        ? conflicts.map((c) => `\`${c}\``).join(", ")
        : `${conflicts
            .slice(0, 3)
            .map((c) => `\`${c}\``)
            .join(", ")} and ${conflicts.length - 3} more`;
    const destLabel =
      destRepoId === null
        ? destDir
        : destDir === ""
          ? "repository root"
          : `\`${destDir}\``;
    confirm = openDialog({
      title:
        conflicts.length === 1
          ? `Replace ${conflicts[0]}?`
          : `Replace ${conflicts.length} existing items?`,
      message: `${preview} already ${conflicts.length === 1 ? "exists" : "exist"} in ${destLabel}. Replace existing files and merge folders?`,
      confirmLabel: "Replace",
      danger: true,
      onConfirm: () => run("overwrite"),
    });
  }

  /** Machine addressing recorded with every copy/cut (inter-host paste). */
  function machineInfo(operation: "copy" | "cut"): {
    kind: "local" | "device" | "host";
    deviceId?: string | null;
    hostId?: string | null;
    checkoutPath?: string;
    operation: "copy" | "cut";
  } {
    return {
      kind: machineKind,
      deviceId: machineDeviceId,
      hostId: machineHostId,
      checkoutPath,
      operation,
    };
  }

  async function copyNode(node: FileNode): Promise<void> {
    if (node.kind === "submodule") return;
    await fileTransferStore.copyFromRepo(repoId, root, isRemote, [
      { path: node.path, name: node.name, kind: node.kind },
    ], machineInfo("copy"));
    toast(`Copied ${node.name}`, { kind: "info" });
  }

  /** Cut = move: paste deletes the sources after a successful copy. */
  async function cutNode(node: FileNode): Promise<void> {
    if (node.kind === "submodule") return;
    await fileTransferStore.copyFromRepo(repoId, root, isRemote, [
      { path: node.path, name: node.name, kind: node.kind },
    ], machineInfo("cut"));
    toast(`Cut ${node.name} — paste to move it`, { kind: "info" });
  }

  async function runImportFromMachine(
    sources: string[],
    destDir: string,
  ): Promise<void> {
    if (sources.length === 0) return;
    if (machineKind === "host" && !machineHostId) {
      toast("This Host repository has no paired Host to transfer with", {
        kind: "error",
      });
      return;
    }
    const names = sources.map(basenameOf).filter(Boolean);
    await confirmOverwriteIfNeeded(repoId, destDir, names, async (policy) => {
      const transferId = nextTransferId();
      const firstLabel = names[0] ?? "files";
      fileTransferStore.beginTransfer(transferId, repoId, "to_repo", firstLabel, {
        destDir,
      });
      try {
        // Paired-Host destination: picked/dragged paths live on THIS
        // machine; relay-import streams them chunk-by-chunk to the
        // Host (host.fileRelay.v1) instead of resolving them on the
        // Host's filesystem.
        const res =
          machineKind === "host" && machineHostId
            ? await hostRelayImport(
                machineHostId,
                sources,
                joinLocalPath(checkoutPath, destDir),
                destDir,
                transferId,
                policy,
              )
            : await importEntries(repoId, sources, destDir, transferId, policy);
        if (res.cancelled) {
          toast("Transfer cancelled", { kind: "info" });
          await refreshTree();
        } else {
          await refreshAfterRepoTransfer(destDir, res.created_paths);
          toast(
            `Copied ${countLabel(res.created_paths.length || sources.length)} to ${destDir || "repository root"}`,
            { kind: "success" },
          );
        }
      } catch (err) {
        toast(`Copy to repository failed: ${String(err)}`, { kind: "error" });
      } finally {
        fileTransferStore.finishTransfer(repoId, transferId);
      }
    });
  }

  /** Raised when a staging leg is cancelled (the paste aborts cleanly). */
  class StagingCancelledError extends Error {
    constructor() {
      super("Transfer cancelled");
    }
  }

  interface StagedSource {
    /** Absolute Client paths ready to import into the destination. */
    stagedPaths: string[];
    /**
     * True when staging actually copied bytes (Device SFTP export or
     * Host relay export): leg A already filled 0–50% of the shared
     * transfer, so leg B must scale 50→100 instead of restarting at
     * 0%. Local in-place sources are false (single full-range leg).
     */
    legAShaped: boolean;
    /** Deletes the copied sources (cut/move semantics); best-effort per entry. */
    deleteSources: () => Promise<void>;
    /** Removes the staging dir and closes any headless source repo. Run after `deleteSources`. */
    cleanup: () => Promise<void>;
  }

  /**
   * Stages a paste source onto THIS machine so the destination leg
   * can import it — the byte bridge for cross-machine paste
   * (including a source whose tab was closed after copying):
   * - local: sources are already Client paths — no copy at all;
   * - device: headless-open (when needed) + export to a Client temp
   *   staging dir over SFTP;
   * - host: relay-export chunk-by-chunk to the staging dir, with
   *   progress shaped into the first half of the destination
   *   transfer (`host.fileRelay.v1`).
   * Cut deletes run through `deleteSources` (repo delete when a tab
   * backs the source; a headless repo for local/device; the daemon
   * `host.removePath` lane for a closed Host tab).
   */
  async function stageSourceToClientTemp(args: {
    clip: FileClipboardState;
    srcMachine: MachineAddress;
    sourcePaths: string[];
    destDir: string;
    transferId: string;
  }): Promise<StagedSource> {
    const { clip, sourcePaths, transferId } = args;
    const srcKind = args.srcMachine.kind;
    const srcCheckout = args.srcMachine.checkoutPath;
    const sourceTabOpen = tabStore.tabs.some((tab) => tab.id === clip.sourceRepoId);

    const deleteViaRepo = async (repoIdToDeleteFrom: string): Promise<void> => {
      for (const p of sourcePaths) {
        try {
          await deleteEntry(repoIdToDeleteFrom, p);
        } catch {
          // Best-effort: the copy landed; a lingering source is
          // visible and manually deletable.
        }
      }
    };

    if (srcKind === "local") {
      let openedRepoId: string | null = null;
      return {
        stagedPaths: sourcePaths.map((p) => joinLocalPath(srcCheckout, p)),
        legAShaped: false,
        deleteSources: async () => {
          if (sourceTabOpen) {
            await deleteViaRepo(clip.sourceRepoId);
            return;
          }
          // Cut from a closed local tab: reopen headlessly to delete.
          const info = await openRepoDirect(srcCheckout);
          openedRepoId = info.repo_id;
          await deleteViaRepo(info.repo_id);
        },
        cleanup: async () => {
          if (openedRepoId) await closeRepoDirect(openedRepoId).catch(() => {});
        },
      };
    }

    const base = (await tempDir()).replace(/[\\/]+$/, "");
    const staging = `${base}/mygitui-paste-${transferId}`;

    if (srcKind === "device") {
      // Shape leg A onto the destination transfer (0–50%, re-addressed
      // to this repo with the planned destination paths) — without
      // this the export reports under the headless source repo at
      // 0–100% and leg B restarts the percentage from zero.
      fileTransferStore.setTransferShaping(transferId, {
        repoId,
        destDir: args.destDir,
        createdPaths: clip.entries.map((e) =>
          args.destDir ? `${args.destDir}/${e.name}` : e.name,
        ),
        direction: "within_repo",
        pctOffset: 0,
        pctScale: 0.5,
        suppressTerminal: true,
      });
      const info = await remoteRepoOpenDirect(args.srcMachine.deviceId ?? "", srcCheckout);
      const sourceRepoId = info.repo_id;
      const tabBacked = tabStore.tabs.some((tab) => tab.id === sourceRepoId);
      const closeAfter = !tabBacked;
      const exported = await exportEntries(
        sourceRepoId,
        sourcePaths,
        staging,
        transferId,
        "rename",
      );
      if (exported.cancelled) {
        await stagingCleanupDir(staging).catch(() => {});
        if (closeAfter) await closeRepoDirect(sourceRepoId).catch(() => {});
        throw new StagingCancelledError();
      }
      return {
        stagedPaths: exported.created_paths,
        legAShaped: true,
        deleteSources: () => deleteViaRepo(sourceRepoId),
        cleanup: async () => {
          await stagingCleanupDir(staging).catch(() => {});
          if (closeAfter) await closeRepoDirect(sourceRepoId).catch(() => {});
        },
      };
    }

    // Host source: relay-export the checkout paths to staging here.
    const hostId = args.srcMachine.hostId;
    if (!hostId) {
      throw new Error(
        "Source Host is unknown — copy the item again from its Host tab",
      );
    }
    const plannedDestPaths = clip.entries.map((e) =>
      args.destDir ? `${args.destDir}/${e.name}` : e.name,
    );
    const exported = await hostRelayExport(
      hostId,
      sourcePaths.map((p) => joinLocalPath(srcCheckout, p)),
      staging,
      transferId,
      "rename",
      true,
      {
        eventRepoId: repoId,
        eventDestDir: args.destDir,
        eventCreatedPaths: plannedDestPaths,
        eventDirection: "within_repo",
        pctOffset: 0,
        pctScale: 0.5,
        emitTerminal: false,
      },
    );
    if (exported.cancelled) {
      await stagingCleanupDir(staging).catch(() => {});
      throw new StagingCancelledError();
    }
    return {
      stagedPaths: exported.created_paths,
      legAShaped: true,
      deleteSources: async () => {
        if (sourceTabOpen) {
          await deleteViaRepo(clip.sourceRepoId);
          return;
        }
        for (const entry of clip.entries) {
          try {
            await hostRemovePath(
              hostId,
              joinLocalPath(srcCheckout, entry.path),
              entry.kind === "dir",
            );
          } catch {
            // Best-effort, as with repo deletes above.
          }
        }
      },
      cleanup: async () => {
        await stagingCleanupDir(staging).catch(() => {});
      },
    };
  }

  async function runCopyFromRepo(
    clip: FileClipboardState,
    destDir: string,
  ): Promise<void> {
    const sourcePaths = clip.entries.map((e) => e.path);
    const names = clip.entries.map((e) => e.name);
    const isSameDir =
      clip.sourceRepoId === repoId &&
      clip.entries.every((e) => parentDirOf(e.path) === destDir);

    // Machine addressing (legacy clips without it re-derive from the
    // source root URI through the same resolver as this panel's repo).
    const srcMachine: MachineAddress = clip.sourceMachine
      ? {
          kind: clip.sourceMachine.kind,
          deviceId: clip.sourceMachine.deviceId ?? null,
          hostId: clip.sourceMachine.hostId ?? null,
          checkoutPath: clip.sourceMachine.checkoutPath ?? clip.sourceRoot,
        }
      : machineAddressOf(clip.sourceRoot);
    const sameMachine =
      srcMachine.kind === machineKind &&
      (machineKind === "local" ||
        (machineKind === "device" && srcMachine.deviceId === machineDeviceId) ||
        (machineKind === "host" && srcMachine.hostId === machineHostId));

    const execute = async (policy: ConflictPolicy): Promise<void> => {
      const transferId = nextTransferId();
      fileTransferStore.beginTransfer(
        transferId,
        repoId,
        "within_repo",
        names[0] ?? "files",
        { destDir },
      );
      let staged: StagedSource | null = null;
      let deleteSources: (() => Promise<void>) | null = null;
      try {
        let res: Awaited<ReturnType<typeof copyEntries>>;

        // Destination leg for a staged source: bytes already live on
        // this machine, so a Host destination takes the relay import.
        const importStaged = async (
          stagedSource: StagedSource,
          policyInner: ConflictPolicy,
        ): Promise<Awaited<ReturnType<typeof copyEntries>>> => {
          if (machineKind === "host") {
            if (!machineHostId) {
              throw new Error(
                "This Host repository has no paired Host to transfer with",
              );
            }
            return hostRelayImport(
              machineHostId,
              stagedSource.stagedPaths,
              joinLocalPath(checkoutPath, destDir),
              destDir,
              transferId,
              policyInner,
              stagedSource.legAShaped
                ? {
                    eventRepoId: repoId,
                    eventDirection: "within_repo",
                    pctOffset: 50,
                    pctScale: 0.5,
                    emitTerminal: true,
                  }
                : { eventRepoId: repoId, eventDirection: "within_repo" },
            );
          }
          if (stagedSource.legAShaped) {
            // Leg A filled 0–50% (Device export shaping above, or the
            // Host relay's Rust-side shaping): continue 50→100 on this
            // leg instead of restarting the percentage at zero.
            fileTransferStore.setTransferShaping(transferId, {
              pctOffset: 50,
              pctScale: 0.5,
            });
          }
          return importEntries(
            repoId,
            stagedSource.stagedPaths,
            destDir,
            transferId,
            policyInner,
          );
        };

        const stage = (): Promise<StagedSource> =>
          stageSourceToClientTemp({
            clip,
            srcMachine,
            sourcePaths,
            destDir,
            transferId,
          });

        if (sameMachine) {
          try {
            res = await copyEntries(
              clip.sourceRepoId,
              sourcePaths,
              repoId,
              destDir,
              transferId,
              policy,
            );
            deleteSources = async () => {
              for (const p of sourcePaths) {
                try {
                  await deleteEntry(clip.sourceRepoId, p);
                } catch {
                  // Best-effort, as in the staged delete paths.
                }
              }
            };
          } catch {
            // Source tab closed after copying? Stage through this
            // machine (all kinds: local paths are already here,
            // Device exports over SFTP, Host relay-exports).
            staged = await stage();
            deleteSources = staged.deleteSources;
            res = await importStaged(staged, policy);
          }
        } else {
          // Cross-machine paste: stage the source onto this machine,
          // then import into the destination (relay leg when the
          // destination is a paired Host).
          staged = await stage();
          deleteSources = staged.deleteSources;
          res = await importStaged(staged, policy);
        }
        if (res.cancelled) {
          toast("Transfer cancelled", { kind: "info" });
          await refreshTree();
        } else {
          if (clip.sourceMachine?.operation === "cut" && deleteSources) {
            // Move semantics: sources go away only after a clean
            // copy, and before the refresh so no stale rows linger.
            await deleteSources();
            if (fileTransferStore.clipboard === clip) {
              fileTransferStore.clipboard = null;
            }
          }
          await refreshAfterRepoTransfer(destDir, res.created_paths);
          toast(
            clip.sourceMachine?.operation === "cut"
              ? `Moved ${countLabel(res.created_paths.length || sourcePaths.length)}`
              : `Pasted ${countLabel(res.created_paths.length || sourcePaths.length)}`,
            { kind: "success" },
          );
        }
      } catch (err) {
        if (err instanceof StagingCancelledError) {
          toast("Transfer cancelled", { kind: "info" });
          await refreshTree();
        } else {
          toast(`Paste failed: ${String(err)}`, { kind: "error" });
        }
      } finally {
        await staged?.cleanup().catch(() => {});
        fileTransferStore.finishTransfer(repoId, transferId);
      }
    };

    if (isSameDir) {
      await execute("rename");
    } else {
      await confirmOverwriteIfNeeded(repoId, destDir, names, execute);
    }
  }

  async function pasteInto(destDir: string): Promise<void> {
    const source = await fileTransferStore.resolvePasteSource();
    if (!source) {
      toast("No files or folders in clipboard to paste", { kind: "info" });
      return;
    }
    if (source.kind === "os") {
      await runImportFromMachine(source.paths, destDir);
    } else {
      await runCopyFromRepo(source.clipboard, destDir);
    }
  }

  async function importFilesFromMachine(destDir: string): Promise<void> {
    const picked = await pickFiles("Choose files to copy to repository");
    if (picked.length === 0) return;
    await runImportFromMachine(picked, destDir);
  }

  async function importFolderFromMachine(destDir: string): Promise<void> {
    const picked = await pickFolder("Choose folder to copy to repository");
    if (!picked) return;
    await runImportFromMachine([picked], destDir);
  }

  async function exportNodeToMachine(node: FileNode): Promise<void> {
    if (node.kind === "submodule") return;
    if (machineKind === "host") {
      // Copy to THIS machine: native picker + chunked relay export
      // off the Host (host.fileRelay.v1). The conflict check stays
      // unrouted so it stats the Client folder locally. (Host-local
      // copies remain available via in-app copy+paste within the
      // Host.)
      const hostId = machineHostId;
      if (!hostId) {
        toast("This Host repository has no paired Host to transfer with", {
          kind: "error",
        });
        return;
      }
      const destDir = await pickFolder("Choose destination folder on this machine");
      if (!destDir) return;
      await confirmOverwriteIfNeeded(null, destDir, [node.name], async (policy) => {
        const transferId = nextTransferId();
        fileTransferStore.beginTransfer(transferId, repoId, "from_repo", node.name);
        try {
          const res = await hostRelayExport(
            hostId,
            [joinLocalPath(checkoutPath, node.path)],
            destDir,
            transferId,
            policy,
            false,
          );
          if (res.cancelled) {
            toast("Transfer cancelled", { kind: "info" });
          } else {
            toast(`Copied ${node.name} to ${destDir}`, { kind: "success" });
          }
        } catch (err) {
          toast(`Copy to machine failed: ${String(err)}`, { kind: "error" });
        } finally {
          fileTransferStore.finishTransfer(repoId, transferId);
        }
      });
      return;
    }
    // Local/Device tabs: the export lane streams bytes to the
    // picked folder on this machine.
    const destDir = await pickExistingFolderDestination({
      repoId,
      title: "Choose destination folder",
    });
    if (!destDir) return;
    await confirmOverwriteIfNeeded(null, destDir, [node.name], async (policy) => {
      const transferId = nextTransferId();
      fileTransferStore.beginTransfer(
        transferId,
        repoId,
        "from_repo",
        node.name,
      );
      try {
        const res = await exportEntries(
          repoId,
          [node.path],
          destDir,
          transferId,
          policy,
        );
        if (res.cancelled) {
          toast("Transfer cancelled", { kind: "info" });
        } else {
          toast(`Copied ${node.name} to ${destDir}`, { kind: "success" });
        }
      } catch (err) {
        toast(`Copy to machine failed: ${String(err)}`, { kind: "error" });
      } finally {
        fileTransferStore.finishTransfer(repoId, transferId);
      }
    }, repoId);
  }

  function isExternalFileDrag(event: DragEvent): boolean {
    return event.dataTransfer?.types.includes("Files") ?? false;
  }

  function onPanelDragOver(event: DragEvent, targetDir = ""): void {
    if (!isExternalFileDrag(event)) return;
    event.preventDefault();
    event.stopPropagation();
    if (event.dataTransfer) event.dataTransfer.dropEffect = "copy";
    dropTargetDir = targetDir;
  }

  function onPanelDragLeave(event: DragEvent): void {
    const current = event.currentTarget as HTMLElement | null;
    const related = event.relatedTarget as Node | null;
    if (current && related && current.contains(related)) return;
    dropTargetDir = null;
  }

  function onPanelDrop(event: DragEvent, targetDir = ""): void {
    if (!isExternalFileDrag(event)) return;
    event.preventDefault();
    event.stopPropagation();
    dropTargetDir = null;
    const paths = pathsFromDataTransfer(event.dataTransfer);
    if (paths.length > 0) {
      void runImportFromMachine(paths, targetDir);
    }
  }

  function startCreate(kind: "file" | "dir"): void {
    // Land in the selected dir (when a dir is selected) or its parent.
    const selected = selectedNode;
    let dir = "";
    if (selected) {
      dir =
        selected.kind === "dir" && selected.children !== null
          ? selected.path
          : parentDirOf(selected.path);
    }
    newEntryDir = dir;
    prompt = openDialog({
      title: kind === "file" ? "New file" : "New folder",
      message:
        dir === "" ? "Created at the repository root" : `Created in ${dir}/`,
      placeholder: kind === "file" ? "path/to/file.ts" : "folder-name",
      initial: "",
      confirmLabel: "Create",
      onSubmit: async (value: string) => {
        const name = value.replace(/\\/g, "/").replace(/\/+$/, "");
        if (!name) return;
        const target = dir === "" ? name : `${dir}/${name}`;
        try {
          await createEntry(repoId, target, kind);
          insertEntry(tree, dir, { name, kind });
          selectedPath = target;
          if (kind === "file") openFileByPath(target);
        } catch (err) {
          toast(String(err), { kind: "error" });
        }
      },
    });
  }

  function openFileByPath(path: string): void {
    emitUiEvent("files-open-path", { repoId, path });
  }

  function startRename(node: FileNode): void {
    prompt = openDialog({
      title: `Rename ${node.name}`,
      message: node.path,
      placeholder: "",
      initial: node.name,
      confirmLabel: "Rename",
      onSubmit: async (value: string) => {
        const name = value.replace(/\\/g, "/").replace(/\/+$/, "");
        if (!name || name === node.name) return;
        const newPath =
          parentDirOf(node.path) === ""
            ? name
            : `${parentDirOf(node.path)}/${name}`;
        try {
          await renameEntry(repoId, node.path, newPath);
          renameEntryInTree(node.path, newPath);
          selectedPath = newPath;
        } catch (err) {
          toast(String(err), { kind: "error" });
        }
      },
    });
  }

  function renameEntryInTree(path: string, newPath: string): void {
    renameNode(tree, path, newPath);
  }

  function startDelete(node: FileNode): void {
    confirm = openDialog({
      title: `Delete ${node.name}?`,
      message:
        node.kind === "dir"
          ? "`" + node.path + "` and everything inside it will be deleted. A checkpoint is created first, so this is undoable from the Undo panel."
          : "`" + node.path + "` will be deleted. A checkpoint is created first, so this is undoable from the Undo panel.",
      onConfirm: async () => {
        try {
          await deleteEntry(repoId, node.path);
          removeEntry(tree, node.path);
          if (selectedPath === node.path) selectedPath = "";
          toast(`Deleted ${node.path}`);
        } catch (err) {
          toast(String(err), { kind: "error" });
        }
      },
    });
  }

  // --- Context menu -----------------------------------------------------------

  function rowMenu(event: MouseEvent, node: FileNode): void {
    event.preventDefault();
    event.stopPropagation();
    if (pendingPaths.has(node.path)) return; // pending destination row: no actions yet
    selectedPath = node.path;
    const entries: MenuEntry[] = [];
    const changed = badges.has(node.path);
    if (node.kind === "file" || node.kind === "symlink") {
      entries.push(
        { id: "open", label: "Open", run: () => openFile(node) },
        {
          id: "diff",
          label: "Open diff",
          disabled: !changed,
          run: () => emitUiEvent("files-open-diff", { repoId, path: node.path }),
        },
        { separator: true },
        {
          id: "history",
          label: "File history",
          run: () =>
            emitUiEvent("open-file-history", { path: node.path, repoId }),
        },
        { separator: true },
      );
    } else if (node.kind === "dir") {
      entries.push(
        {
          id: "toggle-dir",
          label: node.expanded ? "Collapse" : "Expand",
          run: () => toggleDir(node),
        },
        {
          id: "toggle-subtree",
          label: node.expanded ? "Collapse all inside" : "Expand all inside",
          run: () =>
            node.expanded ? collapseSubtree(node) : void expandSubtree(node),
        },
        { separator: true },
        {
          id: "new-file",
          label: "New file…",
          run: () => {
            selectedPath = node.path;
            startCreate("file");
          },
        },
        {
          id: "new-dir",
          label: "New folder…",
          run: () => {
            selectedPath = node.path;
            startCreate("dir");
          },
        },
        { separator: true },
        {
          id: "import-files",
          label: "Copy files from machine…",
          run: () => void importFilesFromMachine(node.path),
        },
        {
          id: "import-folder",
          label: "Copy folder from machine…",
          run: () => void importFolderFromMachine(node.path),
        },
        { separator: true },
      );
    } else if (node.kind === "submodule") {
      entries.push({
        id: "open-sub",
        label: "Open as repository",
        run: () => void openTab(`${root}/${node.path}`),
      });
    }
    entries.push(
      {
        id: "copy-entry",
        label: "Copy",
        disabled: node.kind === "submodule",
        run: () => void copyNode(node),
      },
      {
        id: "cut-entry",
        label: "Cut",
        disabled: node.kind === "submodule",
        run: () => void cutNode(node),
      },
      {
        id: "paste-entry",
        label: "Paste",
        disabled: node.kind === "submodule",
        run: () => void pasteInto(targetDirForNode(node)),
      },
      {
        id: "copy-to-machine",
        label: "Copy to machine…",
        disabled: node.kind === "submodule",
        run: () => void exportNodeToMachine(node),
      },
      {
        id: "open-in-machine-files",
        label: "Open in Machine files",
        icon: appIcon("devices") ?? undefined,
        run: () => {
          const addr = machineAddressOf(root);
          const ref =
            addr.kind === "local"
              ? ({ kind: "local" } as const)
              : addr.kind === "host" && addr.hostId
                ? ({ kind: "host", hostId: addr.hostId } as const)
                : addr.kind === "device" && addr.deviceId
                  ? ({ kind: "device", deviceId: addr.deviceId } as const)
                  : null;
          if (!ref) return;
          const parent = parentDirOf(node.path);
          const target =
            node.kind === "dir"
              ? `${addr.checkoutPath}/${node.path}`
              : parent === ""
                ? addr.checkoutPath
                : `${addr.checkoutPath}/${parent}`;
          overviewStore.disable();
          machineFilesPrefs.setEnabled(true);
          void machineFilesStore.navigate("left", ref, target);
        },
      },
      { separator: true },
      {
        id: "external",
        label: "Open with system app",
        disabled: isRemote,
        run: () => {
          if (!isTauri() || isRemote) return;
          openPath(`${root}/${node.path}`).catch((err) =>
            toast(String(err), { kind: "error" }),
          );
        },
      },
      { separator: true },
      {
        id: "copy-path",
        label: "Copy path",
        run: () => void copyText(`${root}/${node.path}`),
      },
      {
        id: "copy-rel",
        label: "Copy relative path",
        run: () => void copyText(node.path),
      },
      { separator: true },
      {
        id: "rename",
        label: "Rename…",
        disabled: node.kind === "submodule",
        run: () => startRename(node),
      },
      {
        id: "delete",
        label: "Delete…",
        danger: true,
        disabled: node.kind === "submodule",
        run: () => startDelete(node),
      },
    );
    showMenuAt(event, entries);
  }

  function treeAreaMenu(event: MouseEvent): void {
    event.preventDefault();
    const entries: MenuEntry[] = [
      {
        id: "paste-root",
        label: "Paste",
        run: () => void pasteInto(""),
      },
      { separator: true },
      {
        id: "import-files-root",
        label: "Copy files from machine…",
        run: () => void importFilesFromMachine(""),
      },
      {
        id: "import-folder-root",
        label: "Copy folder from machine…",
        run: () => void importFolderFromMachine(""),
      },
      { separator: true },
      {
        id: "new-file-root",
        label: "New file…",
        run: () => {
          selectedPath = "";
          startCreate("file");
        },
      },
      {
        id: "new-dir-root",
        label: "New folder…",
        run: () => {
          selectedPath = "";
          startCreate("dir");
        },
      },
    ];
    showMenuAt(event, entries);
  }

  // --- Keyboard ---------------------------------------------------------------

  /** Shows the filter input (if hidden) and focuses it once mounted. */
  async function openFilter(): Promise<void> {
    filterOn = true;
    await tick();
    filterInputEl?.focus();
  }

  /** PanelHeader filter toggle: off also drops the query. */
  async function toggleFilter(next: boolean): Promise<void> {
    filterOn = next;
    if (!next) {
      filter = "";
      return;
    }
    await openFilter();
  }

  function focusFilter(): void {
    if (!filterOn) {
      void openFilter();
      return;
    }
    filterInputEl?.focus();
  }

  function onTreeKeydown(event: KeyboardEvent): void {
    const primary = (event.ctrlKey || event.metaKey) && !event.altKey && !event.shiftKey;
    if (primary) {
      const lower = event.key.toLowerCase();
      if (lower === "c") {
        const textSelection =
          typeof window !== "undefined" ? window.getSelection()?.toString() ?? "" : "";
        if (textSelection === "" && selectedNode && selectedNode.kind !== "submodule") {
          event.preventDefault();
          void copyNode(selectedNode);
        }
        return;
      }
      if (lower === "v") {
        event.preventDefault();
        void pasteInto(targetDirForSelection());
        return;
      }
      if (lower === "x") {
        const textSelection =
          typeof window !== "undefined" ? window.getSelection()?.toString() ?? "" : "";
        if (textSelection === "" && selectedNode && selectedNode.kind !== "submodule") {
          event.preventDefault();
          void cutNode(selectedNode);
        }
        return;
      }
    }
    if (rows.length === 0) return;
    const currentIndex = selectedIndex;
    const at = currentIndex === -1 ? 0 : currentIndex;
    const move = (index: number) => {
      const target = Math.max(0, Math.min(rows.length - 1, index));
      selectAndScroll(rows[target]!.node.path, target);
    };
    switch (event.key) {
      case "ArrowDown":
        move(at + 1);
        break;
      case "ArrowUp":
        move(at - 1);
        break;
      case "Home":
        move(0);
        break;
      case "End":
        move(rows.length - 1);
        break;
      case "PageDown":
        move(at + Math.floor((list?.viewportSize() ?? 0) / FILE_ROW_HEIGHT));
        break;
      case "PageUp":
        move(at - Math.floor((list?.viewportSize() ?? 0) / FILE_ROW_HEIGHT));
        break;
      case "ArrowRight": {
        const row = rows[at]!;
        if (row.node.kind === "dir" && !row.node.expanded) toggleDir(row.node);
        else move(at + 1);
        break;
      }
      case "ArrowLeft": {
        const row = rows[at]!;
        if (row.node.kind === "dir" && row.node.expanded) toggleDir(row.node);
        else {
          const parent = parentDirOf(row.node.path);
          if (parent !== "") selectAndScroll(parent);
        }
        break;
      }
      case "Enter": {
        const row = rows[at]!;
        activate(row.node);
        break;
      }
      case "F2": {
        const row = rows[at]!;
        if (row.node.kind !== "submodule") startRename(row.node);
        break;
      }
      case "Delete": {
        const row = rows[at]!;
        if (row.node.kind !== "submodule") startDelete(row.node);
        break;
      }
      case "Escape":
        if (filter !== "") {
          filter = "";
          event.stopPropagation();
        }
        break;
      default:
        // Printable characters: jump to the filter box (VS Code behavior).
        if (event.key.length === 1 && !event.ctrlKey && !event.altKey && !event.metaKey) {
          focusFilter();
        }
        return;
    }
    event.preventDefault();
  }

  function selectAndScroll(path: string, indexHint = -1): void {
    selectionHint = indexHint;
    selectedPath = path;
    const index = selectedIndex;
    if (index !== -1) list?.scrollToIndex(index);
  }

  // --- Render helpers ----------------------------------------------------------

  // Fallbacks mirror the light-scheme values in app.css — the tokens are
  // always defined, so these only matter if the stylesheet failed to load.
  const BADGE_VAR: Record<BadgeKind, string> = {
    added: "var(--app-added, #1a7f37)",
    modified: "var(--app-modified, #9a6700)",
    deleted: "var(--app-deleted, #cf222e)",
    renamed: "var(--app-renamed, #8250df)",
    conflicted: "var(--app-conflicted, #cf222e)",
    untracked: "var(--app-untracked, #1a7f37)",
  };

  function formatSize(size: number | null): string {
    if (size === null) return "";
    if (size < 1024) return `${size} B`;
    if (size < 1024 * 1024) return `${(size / 1024).toFixed(1)} KB`;
    return `${(size / (1024 * 1024)).toFixed(1)} MB`;
  }

  const activeFilePath = $derived(selectedPath);
</script>

<div
  class="files flex h-full min-h-0 min-w-0 flex-col bg-background text-ui-base text-foreground {dropTargetDir === '' ? 'ring-1 ring-inset ring-primary/60' : ''}"
  role="region"
  aria-label="Files panel"
  bind:this={panelEl}
  ondragover={(event) => onPanelDragOver(event, "")}
  ondragleave={onPanelDragLeave}
  ondrop={(event) => onPanelDrop(event, "")}
>
  <!-- Workstream A §5.6: one PanelHeader row (title + filter-match count +
       inline filter + refresh + overflow) replaced the toolbar/filter
       stack. New file/folder + reveal + sizes + icon themes live in the
       overflow; the tree itself is unchanged. -->
  <PanelHeader
    title="Files"
    count={filter.trim() !== "" ? rows.length : undefined}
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
            placeholder="Filter files"
            bind:value={filter}
            aria-label="Filter files"
            onkeydown={(event) => {
              if (event.key === "Escape") {
                if (filter !== "") {
                  filter = "";
                } else {
                  filterOn = false;
                }
                event.stopPropagation();
              }
              if (event.key === "ArrowDown") {
                list?.element()?.focus();
                event.preventDefault();
              }
            }}
          />
          {#if filter !== ""}
            <span class="fcount flex-none text-ui-micro tabular-nums text-muted-foreground">{rows.length}</span>
          {/if}
        </div>
      {/if}
    {/snippet}
    {#snippet trailing()}
      <Hint label="Expand all folders">
        {#snippet child({ props })}
          <Button
            class="text-muted-foreground hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-3.5"
            variant="ghost"
            size="icon-xs"
            type="button"
            {...props}
            aria-label="Expand all"
            disabled={rootLoading || expandingAll || (tree.children?.length ?? 0) === 0}
            onclick={() => void expandAll()}
          >
            <Icon icon={iconExpandAll} size={14} />
          </Button>
        {/snippet}
      </Hint>
      <Hint label="Collapse all folders">
        {#snippet child({ props })}
          <Button
            class="text-muted-foreground hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-3.5"
            variant="ghost"
            size="icon-xs"
            type="button"
            {...props}
            aria-label="Collapse all"
            disabled={!anyExpanded}
            onclick={collapseAll}
          >
            <Icon icon={iconCollapseAll} size={14} />
          </Button>
        {/snippet}
      </Hint>
      <Hint label="Refresh tree">
        {#snippet child({ props })}
          <Button
            class="text-muted-foreground hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-3.5"
            variant="ghost"
            size="icon-xs"
            type="button"
            {...props}
            aria-label="Refresh"
            onclick={() => void refreshTree()}
          >
            <Icon icon={iconRefresh} size={14} />
          </Button>
        {/snippet}
      </Hint>
      <OverflowMenu label="File options">
        {#snippet content()}
          <DropdownMenu.Item
            class="cursor-pointer gap-ui-3"
            onclick={() => startCreate("file")}
          >
            <span class="pointer-events-none inline-flex flex-none items-center justify-center">
              <Icon icon={iconAddFile} size={16} />
            </span>
            New file…
          </DropdownMenu.Item>
          <DropdownMenu.Item
            class="cursor-pointer gap-ui-3"
            onclick={() => startCreate("dir")}
          >
            <span class="pointer-events-none inline-flex flex-none items-center justify-center">
              <Icon icon={iconAddFolder} size={16} />
            </span>
            New folder…
          </DropdownMenu.Item>
          <DropdownMenu.Separator />
          <DropdownMenu.Item
            class="cursor-pointer gap-ui-3"
            onclick={() => void importFilesFromMachine(targetDirForSelection())}
          >
            <span class="pointer-events-none inline-flex flex-none items-center justify-center">
              <Icon icon={iconUpload} size={16} />
            </span>
            Copy files from machine…
          </DropdownMenu.Item>
          <DropdownMenu.Item
            class="cursor-pointer gap-ui-3"
            onclick={() => void importFolderFromMachine(targetDirForSelection())}
          >
            <span class="pointer-events-none inline-flex flex-none items-center justify-center">
              <Icon icon={iconUpload} size={16} />
            </span>
            Copy folder from machine…
          </DropdownMenu.Item>
          <DropdownMenu.Item
            class="cursor-pointer gap-ui-3"
            disabled={!canCopySelected}
            onclick={() => {
              if (selectedNode) void exportNodeToMachine(selectedNode);
            }}
          >
            <span class="pointer-events-none inline-flex flex-none items-center justify-center">
              <Icon icon={iconDownload} size={16} />
            </span>
            Copy selected to machine…
          </DropdownMenu.Item>
          <DropdownMenu.Item
            class="cursor-pointer gap-ui-3"
            disabled={!canCopySelected}
            onclick={() => {
              if (selectedNode) void copyNode(selectedNode);
            }}
          >
            Copy selected
          </DropdownMenu.Item>
          <DropdownMenu.Item
            class="cursor-pointer gap-ui-3"
            disabled={!canCopySelected}
            onclick={() => {
              if (selectedNode) void cutNode(selectedNode);
            }}
          >
            Cut selected (move on paste)
          </DropdownMenu.Item>
          <DropdownMenu.Item
            class="cursor-pointer gap-ui-3"
            onclick={() => void pasteInto(targetDirForSelection())}
          >
            <span class="pointer-events-none inline-flex flex-none items-center justify-center">
              <Icon icon={iconAddFile} size={16} />
            </span>
            Paste
          </DropdownMenu.Item>
          <DropdownMenu.Separator />
          <DropdownMenu.Item
            class="cursor-pointer gap-ui-3"
            disabled={activeFile === null}
            onclick={() => {
              if (activeFile !== null) {
                emitUiEvent("files-reveal-path", { repoId, path: activeFile });
              }
            }}
          >
            <span class="pointer-events-none inline-flex flex-none items-center justify-center">
              <Icon icon={iconReveal} size={16} />
            </span>
            Reveal active file
          </DropdownMenu.Item>
          <DropdownMenu.Separator />
          <DropdownMenu.CheckboxItem
            class="cursor-pointer"
            checked={fileTreePrefs.showIgnored}
            onCheckedChange={(next) => {
              fileTreePrefs.setShowIgnored(next === true);
              void refreshTree();
            }}
          >
            Show ignored files
          </DropdownMenu.CheckboxItem>
          <DropdownMenu.CheckboxItem
            class="cursor-pointer"
            checked={fileTreePrefs.showSizes}
            onCheckedChange={(next) => fileTreePrefs.setShowSizes(next === true)}
          >
            Show file sizes
          </DropdownMenu.CheckboxItem>
          <DropdownMenu.Separator />
          <DropdownMenu.RadioGroup
            value={fileIconPreferences.theme}
            onValueChange={(value) => fileIconPreferences.setTheme(value as FileIconTheme)}
          >
            <DropdownMenu.RadioItem class="cursor-pointer" value="colorful">
              Colorful file icons
            </DropdownMenu.RadioItem>
            <DropdownMenu.RadioItem class="cursor-pointer" value="material">
              Material file icons
            </DropdownMenu.RadioItem>
            <DropdownMenu.RadioItem class="cursor-pointer" value="minimal">
              Minimal file icons
            </DropdownMenu.RadioItem>
          </DropdownMenu.RadioGroup>
        {/snippet}
      </OverflowMenu>
    {/snippet}
  </PanelHeader>

  {#if activeTransfers.length > 0}
    <div
      class="transfer-strip flex flex-none flex-col gap-1.5 border-b border-border bg-card/80 px-2.5 py-2"
      role="status"
      aria-live="polite"
      aria-label="File transfer progress"
    >
      {#each activeTransfers as tx (tx.transfer_id)}
        {@const pctVal = tx.pct !== null ? Math.round(tx.pct) : 0}
        <div class="flex flex-col gap-1" data-transfer-id={tx.transfer_id}>
          <div class="flex items-center gap-1.5 text-ui-meta">
            <Spinner class="size-3 flex-none text-primary" role="presentation" aria-hidden="true" />
            <span
              class="min-w-0 flex-1 truncate font-medium text-foreground"
              title={tx.current_file}
            >
              {transferVerb(tx.direction)}{tx.current_file ? ` · ${tx.current_file}` : ""}
            </span>
            <span class="transfer-pct flex-none font-semibold tabular-nums text-foreground">
              {tx.phase === "scanning" ? "Scanning…" : formatTransferPercent(tx.pct)}
            </span>
            <Hint label="Cancel transfer">
              {#snippet child({ props })}
                <Button
                  {...props}
                  variant="ghost"
                  size="icon-xs"
                  type="button"
                  class="size-4 flex-none p-0 text-muted-foreground hover:text-destructive [&_svg:not([class*='size-'])]:size-3"
                  aria-label="Cancel transfer"
                  disabled={tx.cancelling}
                  onclick={() => void fileTransferStore.cancel(repoId, tx.transfer_id)}
                >
                  <Icon icon={iconClose} size={12} />
                </Button>
              {/snippet}
            </Hint>
          </div>
          <Progress value={pctVal} max={100} class="h-1.5 w-full bg-muted" />
          {#if tx.phase === "transferring" && (tx.total_bytes > 0 || tx.total_files > 1)}
            <div class="flex items-center justify-between text-ui-micro tabular-nums text-muted-foreground">
              <span>
                {#if tx.total_bytes > 0}
                  {formatTransferBytes(tx.bytes_transferred)} / {formatTransferBytes(tx.total_bytes)}
                {/if}
              </span>
              {#if tx.total_files > 1}
                <span>{tx.files_completed} / {tx.total_files} files</span>
              {/if}
            </div>
          {/if}
        </div>
      {/each}
    </div>
  {/if}

  {#if dropTargetDir !== null}
    <div
      class="drop-banner flex flex-none items-center gap-1.5 border-b border-primary/30 bg-primary/10 px-2.5 py-1 text-ui-meta font-medium text-primary"
    >
      <Icon icon={iconUpload} size={13} />
      <span class="truncate">
        Drop to copy into {dropTargetDir === "" ? "repository root" : `${dropTargetDir}/`}
      </span>
    </div>
  {/if}

  {#snippet row(entry: FlatRow, index: number)}
    {@const node = entry.node}
    {@const badge = badges.get(node.path)}
    {@const isDir = node.kind === "dir" || node.kind === "submodule"}
    {@const pendingTx =
      entry.pendingDestinationTransferId !== undefined
        ? activeTransfers.find((t) => t.transfer_id === entry.pendingDestinationTransferId)
        : undefined}
    <!-- svelte-ignore a11y_interactive_supports_focus -->
    <!-- svelte-ignore a11y_click_events_have_key_events -->
    <!-- aria-activedescendant tree: the container carries focus + keys -->
    <div
      id={`files-row-${index}`}
      class="row group/row relative flex h-full cursor-pointer items-center gap-1 overflow-hidden whitespace-nowrap pr-2 text-foreground hover:bg-[color:var(--app-hover)] aria-selected:bg-[color:var(--app-active)] [&.disabled]:text-muted-foreground {node.path === revealHighlight ? 'animate-[files-flash_1.5s_ease-out]' : ''} {node.kind === 'dir' && dropTargetDir === node.path ? 'bg-primary/15 ring-1 ring-inset ring-primary/60' : ''} {entry.pendingDestinationTransferId !== undefined ? 'cursor-progress' : ''}"
      class:sel={node.path === selectedPath}
      class:disabled={node.kind === "submodule"}
      role="treeitem"
      aria-label={node.name}
      aria-selected={node.path === selectedPath}
      aria-expanded={isDir && node.kind === "dir" ? node.expanded : undefined}
      aria-level={entry.depth + 1}
      style={`padding-left:${entry.depth * INDENT_PX + 6}px`}
      onclick={() => activate(node)}
      ondblclick={() => node.kind === "file" && openFile(node)}
      oncontextmenu={(event) => rowMenu(event, node)}
      ondragover={(event) => {
        if (node.kind === "dir") onPanelDragOver(event, node.path);
      }}
      ondrop={(event) => {
        if (node.kind === "dir") onPanelDrop(event, node.path);
      }}
    >
      {#if pendingTx}
        <!-- In-flight destination: the row itself fills up with the
             transfer percentage while bytes land. -->
        <span
          class="pending-fill pointer-events-none absolute inset-y-0 left-0 bg-primary/15"
          style="width: {Math.max(0, Math.min(100, pendingTx.pct ?? 0))}%"
          aria-hidden="true"
        ></span>
      {/if}
      <span class="chev inline-flex w-3.5 flex-none justify-center">
        {#if node.kind === "dir"}
          <Hint label={node.expanded ? "Collapse" : "Expand"}>
            {#snippet child({ props })}
              <Button
                {...props}
                variant="ghost"
                size="icon-xs"
                class="chev-btn size-3.5 rounded-none p-0 text-muted-foreground hover:bg-transparent hover:text-foreground dark:hover:bg-transparent [&_svg:not([class*='size-'])]:size-3.5"
                tabindex={-1}
                aria-label={node.expanded ? `Collapse ${node.name}` : `Expand ${node.name}`}
                onclick={(event) => {
                  event.stopPropagation();
                  toggleDir(node);
                }}
              >
                <Icon icon={node.expanded ? iconChevronDown : iconChevronRight} size={14} />
              </Button>
            {/snippet}
          </Hint>
        {/if}
      </span>
      <span
        class="ficon inline-flex flex-none items-center"
        style={`color:${node.kind === "dir" || node.kind === "submodule" ? "var(--primary)" : fileIconColorForPath(node.path, fileIconPreferences.theme)}`}
      >
        <Icon
          icon={node.kind === "dir"
            ? (node.expanded ? iconFolderOpen : iconFolder)
            : node.kind === "submodule"
              ? iconSubmodule
              : fileIconForPath(node.path, fileIconPreferences.theme)}
          size={14}
        />
      </span>
      <Hint label={node.path}>
        {#snippet child({ props })}
          <!-- svelte-ignore a11y_no_noninteractive_tabindex (aria-activedescendant tree: rows must stay out of tab order) -->
          <span class="name min-w-0 flex-1 overflow-hidden text-ellipsis" {...props} tabindex={-1}>{node.name}</span>
        {/snippet}
      </Hint>
      {#if pendingTx}
        <span class="pending-pct flex-none text-ui-meta font-semibold tabular-nums text-primary-ink">
          {pendingTx.phase === "scanning" ? "…" : formatTransferPercent(pendingTx.pct)}
        </span>
      {/if}
      {#if node.kind === "dir" && pendingTx === undefined}
        <Hint label={node.expanded ? `Collapse ${node.name}` : `Expand ${node.name}`}>
          {#snippet child({ props })}
            <Button
              {...props}
              variant="ghost"
              size="icon-xs"
              type="button"
              class="dir-toggle size-4 flex-none rounded-sm p-0 text-muted-foreground opacity-0 transition-opacity hover:bg-accent hover:text-accent-foreground group-hover/row:opacity-100 focus-visible:opacity-100 [&_svg:not([class*='size-'])]:size-3"
              tabindex={-1}
              aria-label={node.expanded ? `Collapse ${node.name} tree` : `Expand ${node.name} tree`}
              onclick={(event) => {
                event.stopPropagation();
                if (node.expanded) {
                  collapseSubtree(node);
                } else {
                  void expandSubtree(node);
                }
              }}
            >
              <Icon icon={node.expanded ? iconCollapseAll : iconExpandAll} size={12} />
            </Button>
          {/snippet}
        </Hint>
      {/if}
      {#if node.kind === "file" && node.size !== null && !isDir && fileTreePrefs.showSizes}
        <!-- Sizes are opt-in (§5.6: per-row sizes are noise; the toggle
             lives in the panel header's overflow, persisted). -->
        <span class="size flex-none text-ui-meta tabular-nums text-muted-foreground">{formatSize(node.size)}</span>
      {/if}
      {#if node.truncated}
        <Hint label="Listing capped — some entries are missing">
          {#snippet child({ props })}
            <!-- svelte-ignore a11y_no_noninteractive_tabindex (aria-activedescendant tree: rows must stay out of tab order) -->
            <span class="trunc flex-none text-muted-foreground" {...props} tabindex={-1}>…</span>
          {/snippet}
        </Hint>
      {/if}
      {#if badge}
        <Hint label={`Git: ${badge}`}>
          {#snippet child({ props })}
            <!-- svelte-ignore a11y_no_noninteractive_tabindex (aria-activedescendant tree: rows must stay out of tab order) -->
            <span
              class="badge size-2 flex-none rounded-full"
              {...props}
              tabindex={-1}
              style={`background:${BADGE_VAR[badge]}`}
            ></span>
          {/snippet}
        </Hint>
      {/if}
    </div>
  {/snippet}

  <VirtualList
    bind:this={list}
    items={rows}
    rowHeight={FILE_ROW_HEIGHT}
    overscan={ROW_OVERSCAN}
    scrollerClass="tree min-h-0 flex-1 select-none overflow-auto pb-3 outline-none focus-visible:shadow-[inset_0_0_0_2px_var(--ring)]"
    scrollerProps={{
      role: "tree",
      "aria-label": "Repository files",
      tabindex: 0,
      "aria-activedescendant":
        selectedIndex !== -1 ? `files-row-${selectedIndex}` : undefined,
      onkeydown: onTreeKeydown,
      oncontextmenu: treeAreaMenu,
    }}
    {row}
  >
    {#snippet empty()}
      {#if rootLoading}
        <p class="state inline-flex items-center gap-1.5 p-4 text-xs text-muted-foreground" role="status"><Spinner class="size-4" role="presentation" aria-hidden="true" /> Reading files…</p>
      {:else if loadError !== null}
        <p class="state state-error inline-flex items-center gap-1.5 p-4 text-xs text-destructive" role="alert">{loadError}</p>
      {:else}
        <EmptyState title={filter !== "" ? "No matches" : "Empty repository"} />
      {/if}
    {/snippet}
  </VirtualList>

  <PromptDialog
    bind:open={
      () => prompt.open,
      (v) => {
        if (!v) prompt = closedDialog();
      }
    }
    title={prompt.open ? prompt.title : ""}
    message={prompt.open ? prompt.message : ""}
    placeholder={prompt.open ? prompt.placeholder : ""}
    initial={prompt.open ? prompt.initial : ""}
    confirmLabel={prompt.open ? prompt.confirmLabel : "Create"}
    onSubmit={(value) => {
      if (prompt.open) void prompt.onSubmit(value);
    }}
  />
  <ConfirmDialog
    bind:open={
      () => confirm.open,
      (v) => {
        if (!v) confirm = closedDialog();
      }
    }
    title={confirm.open ? confirm.title : ""}
    message={confirm.open ? confirm.message : ""}
    confirmLabel={confirm.open ? (confirm.confirmLabel ?? "Delete") : "Delete"}
    danger={confirm.open ? (confirm.danger ?? true) : true}
    onConfirm={() => {
      if (confirm.open) void confirm.onConfirm();
    }}
  />
</div>

