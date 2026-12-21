<script lang="ts">
  /**
   * CommitDetail — the commit detail pane, shared by HistoryView's
   * list↔detail split and the `?panel=commitdetail` popout window.
   *
   * Owns everything selection-independent about one commit's detail: the
   * selected-parent→sha diff stream (token-guarded, per-consumer stream
   * slot; the empty tree→sha for a root commit, parents[i]→sha for a
   * merge commit's chosen parent),
   * `git describe`, the full-message fetch, and the blame tab. Everything
   * that needs the surrounding view — closing, parent navigation, cherry-
   * pick/revert/rebase/checkout, popping out — arrives as optional
   * callbacks, so the popout can wire single-commit versions and omit the
   * rest (close button, bookmark star when `root` is empty).
   *
   * Palette support: `history-toggle-blame` needs the loaded file list,
   * which is private — the exported `toggleBlameFirstFile()` reimplements
   * the old HistoryView handler and reports whether it did anything.
   *
   * Workstream C layout (plan §7): the meta summary is ONE header row
   * (avatar · author · relative time · sha chip that copies on click ·
   * signature icon when signed · summary); the rest of the metadata
   * (committer, clickable parents, describe, refs, signature truth, the
   * trailer-stripped message, notes) lives in a `Details` popover, so raw
   * trailers (e.g. `T3-Head-Moved-At`) never render inline. Visible action
   * buttons are Cherry-pick + Revert + the AI sparkle; everything else
   * (rebase from here, checkout, copy sha) sits in the row's OverflowMenu.
   * Below, a changed-files column sits beside the diff (wide container) or
   * collapses into a horizontal chip strip above it (<700px container —
   * the same threshold that flips DiffViewer to its narrow defaults via
   * `containerNarrow`); file rows keep the status letter + path + ±stats
   * always visible while Blame/History appear on hover/focus (and in the
   * row context menu; keyboard `b`/`h` on a focused row).
   */
  import { streamDiff, describe, commitMessage, commitNotes, noteAdd, noteRemove } from "$lib/ipc/client";
  import type { CommitInfo, FileDiff, NoteInfo } from "$lib/ipc/types";
  import DiffViewer from "$lib/components/diff/DiffViewer.svelte";
  import { fileChangeKind, fileKindLabel, fileKindLetter } from "$lib/components/diff/rowModel";
  import { createImageLoader } from "$lib/components/diff/imageLoad";
  import { createTextLoader } from "$lib/components/diff/textLoad";
  import { repoDiffSources } from "$lib/preview/sources";
  import { worktreeOpenAction } from "$lib/preview/actions";
  import BlameView from "$lib/components/panels/BlameView.svelte";
  import type { CompareResult } from "$lib/components/panels/compare";
  import { openPanelPopout } from "$lib/layout/popout";
  import SplitPane from "$lib/components/layout/SplitPane.svelte";
  import VirtualList from "$lib/components/layout/VirtualList.svelte";
  import OverflowMenu from "$lib/components/layout/OverflowMenu.svelte";
  import SignatureBadge from "$lib/components/commit/SignatureBadge.svelte";
  import { bookmarks as bookmarkStore } from "$lib/components/graph/bookmarks.svelte";
  import { showMenuAt, type MenuEntry } from "$lib/components/menu/contextMenuStore.svelte";
  import { readSplitRatio, writeSplitRatio } from "$lib/layout/splitPrefs";
  import { createWidthTracker } from "$lib/layout/containerWidth.svelte";
  import { splitTrailers } from "$lib/commit/trailers";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import { Textarea } from "$lib/components/ui/textarea/index.js";
  import * as Popover from "$lib/components/ui/popover/index.js";
  import * as DropdownMenu from "$lib/components/ui/dropdown-menu/index.js";
  import {
    classifyRef,
    formatDateTime,
    formatRelativeTime,
    isCheckpointSummary,
    shortRefName,
  } from "$lib/git/format";
  import { toast } from "$lib/toast";
  import { describeError } from "$lib/errors";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { ai } from "$lib/ai/ai.svelte";
  import type { AiRunOptions } from "$lib/ai/ai.svelte";
  import AiFeatureButton from "$lib/components/ai/AiFeatureButton.svelte";
  import { budgetedDiffText, statSummaryText } from "$lib/ai/diffBudget";
  import { aiResultMeta } from "$lib/ai/usage";
  import { emitUiEvent } from "$lib/palette/events";
  import { diffPrefs } from "$lib/diff/diffPrefs.svelte";
  import AuthorAvatar from "$lib/components/panels/AuthorAvatar.svelte";
  import {
    fileIconColorForPath,
    fileIconForPath,
  } from "$lib/components/icons/fileIcons";
  import { fileIconPreferences } from "$lib/components/icons/fileIconPreferences.svelte";
  import { splitPath } from "$lib/components/panels/statusModel";

  const iconClose = $derived(appIcon("close")!);
  const iconStar = $derived(appIcon("star")!);
  const iconStarOutline = $derived(appIcon("star-outline")!);
  const iconInfo = $derived(appIcon("info")!);
  const iconBlame = $derived(appIcon("person")!);
  const iconFileHistory = $derived(appIcon("history")!);
  const iconRebase = $derived(appIcon("call-split")!);
  const iconCheckout = $derived(appIcon("fork-right")!);

  /** Basename tint per change kind (mirrors the StatusPanel rows). */
  const COMMIT_KIND_TEXT: Record<string, string> = {
    added: "text-[color:var(--app-added)]",
    deleted: "text-[color:var(--app-deleted)]",
    renamed: "text-[color:var(--app-renamed)]",
    modified: "text-[color:var(--app-modified)]",
  };
  /** `splitPath` keeps the trailing separator; rows show the bare folder. */
  function commitDirText(dir: string): string {
    return dir.replace(/[\\/]+$/, "");
  }

  let {
    repoId,
    info,
    compare = null,
    root = "",
    /** Multi-selection size for the action labels (popout: 1). */
    actionCount = 1,
    /** True while a cherry-pick/revert IPC is in flight (owner's state). */
    actionBusy = false,
    /** Backend stream-slot id for the commit diff (popouts pass their own). */
    diffConsumerId = "commit-detail",
    onClose,
    onCloseCompare,
    onPopout,
    onSelectParent,
    onCherryPick,
    onRevert,
    onRebaseFromHere,
    onCheckout,
  }: {
    repoId: string;
    info: CommitInfo | null;
    /** CompareBar results render in the same body (HistoryView only). */
    compare?: CompareResult | null;
    /** Worktree root (bookmark persistence key); empty hides the star. */
    root?: string;
    actionCount?: number;
    actionBusy?: boolean;
    diffConsumerId?: string;
    onClose?: () => void;
    onCloseCompare?: () => void;
    onPopout?: () => void;
    onSelectParent?: (sha: string) => void;
    onCherryPick?: () => void;
    onRevert?: () => void;
    onRebaseFromHere?: () => void;
    /** VSCode-parity "checkout this commit" (owner opens the confirm dialog). */
    onCheckout?: () => void;
  } = $props();

  // -- narrow-container measurement (plan §7.5/§7.6) ---------------------------
  //
  // The detail's own width, not the window mode, decides the layout: under
  // 700px the file list collapses into a horizontal chip strip above the
  // diff (single column) and the diff viewers get their narrow defaults
  // (Unified auto-selected, wrap off — DiffViewer owns the overrides).

  const panel = createWidthTracker();

  // -- diff for the shown commit (streamed, token-guarded) --------------------

  let detailFiles = $state.raw<FileDiff[] | null>(null);
  let detailLoading = $state(false);
  let detailError = $state<string | null>(null);
  /**
   * Partial-stream failure (task 2.16): pages had already landed when the
   * stream died, so they stay rendered and this carries the failure for
   * the inline "stream incomplete" notice. Mutually exclusive with
   * `detailError` (the zero-pages full error state) per stream run.
   */
  let detailIncomplete = $state<string | null>(null);
  let diffToken = 0;
  /** Bumped by the error state's Retry to re-run the streaming effect. */
  let diffReload = $state(0);
  let blameTarget = $state<{ path: string; from: string } | null>(null);
  /** The rendered diff viewer (file rows/chips reveal a file's header). */
  let diffViewer = $state<ReturnType<typeof DiffViewer> | null>(null);
  /** Fixed row height (px) for the virtualized wide changed-files column. */
  const FILE_ROW_HEIGHT = 26;
  // Narrow chip strip cannot share VirtualList's vertical geometry — keep a
  // page + "+N more" guard there so merge commits stay light on narrow views.
  const FILELIST_PAGE = 200;
  let fileShowAll = $state(false);
  const listedFiles = $derived(
    detailFiles !== null && !fileShowAll && detailFiles.length > FILELIST_PAGE
      ? detailFiles.slice(0, FILELIST_PAGE)
      : detailFiles,
  );

  /**
   * Well-known oid of git's empty tree. A root commit has no parent to
   * diff against, so its diff streams empty-tree→sha (every file added)
   * instead of a dead end; the backend materializes the empty-tree
   * object when the repo's odb does not carry it yet (`side_tree` in
   * `engine/libgit2.rs`).
   */
  const EMPTY_TREE_OID = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

  /**
   * Merge-commit parent choice, keyed by sha: the selection applies only
   * to the commit it was made on, so showing another commit falls back
   * to its first parent (derived below) without mutating state inside
   * the streaming effect.
   */
  let parentSelection = $state<{ sha: string; index: number } | null>(null);
  const effectiveParentIndex = $derived.by(() => {
    if (!info || info.parents.length === 0) return 0;
    const chosen =
      parentSelection && parentSelection.sha === info.sha ? parentSelection.index : 0;
    return Math.min(chosen, info.parents.length - 1);
  });
  /** The diff's old side: the chosen parent, first parent by default, the empty tree for a root. */
  const diffOldCommit = $derived(
    info ? (info.parents[effectiveParentIndex] ?? EMPTY_TREE_OID) : EMPTY_TREE_OID,
  );
  /** Names the compared-against side for the empty-diff state. */
  const emptyDiffMessage = $derived(
    !info
      ? "Diff unavailable."
      : info.parents.length === 0
        ? "No changes against the empty tree."
        : effectiveParentIndex === 0
          ? "No changes against first parent."
          : `No changes against parent ${effectiveParentIndex + 1}.`,
  );

  function selectParent(index: number): void {
    const sha = info?.sha;
    if (!sha) return;
    parentSelection = { sha, index };
  }

  $effect(() => {
    const current = info;
    void repoId; // reload on repo switch
    void diffReload; // the error state's Retry re-runs the stream
    // Whitespace mode + hunk context (tasks 1.8/1.9): reading the shared
    // prefs here re-streams with the new backend options when the toolbar
    // flips them (previously this surface only FE-filtered whitespace).
    const wsMode = diffPrefs.wsMode;
    const contextLines = diffPrefs.contextLines;
    blameTarget = null;
    fileShowAll = false;
    const token = ++diffToken;
    if (!current) {
      detailFiles = null;
      detailLoading = false;
      detailError = null;
      detailIncomplete = null;
      return;
    }
    // Root commits diff against the empty tree (`diffOldCommit`); merge
    // commits against the chosen parent. Reading the derived makes the
    // effect re-stream (token-guarded, scroll back to the top via the
    // fresh empty list) when the parent selector switches.
    const oldCommit = diffOldCommit;
    detailLoading = true;
    // NO `detailFiles = []` here: the previous commit's files stay
    // rendered (dimmed via aria-busy on `.dbody`) until this stream's
    // first page lands and swaps them atomically below. Clearing up
    // front collapsed the pane into the bare "Loading diff…" branch on
    // every selection change (every j/k step, click, parent switch) —
    // a full-surface flash for what is usually a <100ms load. `landed`
    // (effect-local) tracks THIS stream's first page so it REPLACES
    // the retained files instead of appending to them.
    detailError = null;
    detailIncomplete = null;
    let landed = false;
    // Streamed like every other large diff (RepoView/PopoutDiff): pages of
    // ~50 files accumulate, so huge merge commits render incrementally
    // instead of waiting on one multi-megabyte response. Page 1 flushes
    // immediately for instant first paint; subsequent pages buffer and flush
    // at most once per animation frame so bursts don't rebuild the diff view
    // per IPC message. Replacing the array via shallow copy keeps earlier
    // FileDiff object references intact (`files[0]` identity is DiffViewer's
    // append fingerprint, preserving scroll position). The popout passes its
    // own consumer id so the two windows' streams never supersede each other.
    let pending: FileDiff[] = [];
    let flushRaf = 0;
    const cancelDiffFlush = () => {
      if (flushRaf !== 0) {
        cancelAnimationFrame(flushRaf);
        flushRaf = 0;
      }
    };
    const flush = () => {
      flushRaf = 0;
      if (token !== diffToken || pending.length === 0) return;
      const batch = pending;
      pending = [];
      detailFiles = [...(detailFiles ?? []), ...batch];
    };
    streamDiff(
      repoId,
      { commit: oldCommit },
      { commit: current.sha },
      (page) => {
        if (token !== diffToken) return;
        if (page.length === 0) return;
        if (!landed) {
          // First non-empty page paints synchronously for instant first
          // paint — replacing any retained previous-commit files.
          landed = true;
          detailFiles = [...page];
          return;
        }
        pending.push(...page);
        if (flushRaf === 0) {
          flushRaf = requestAnimationFrame(flush);
        }
      },
      undefined,
      diffConsumerId,
      wsMode !== "all",
      { contextLines, whitespace: wsMode },
    )
      .then(() => {
        if (token !== diffToken) return;
        cancelDiffFlush();
        flush();
        // An empty diff lands no page at all: drop the retained files
        // so the empty-diff message shows instead of the last commit's.
        if (!landed) detailFiles = [];
        detailLoading = false;
      })
      .catch((err: unknown) => {
        if (token !== diffToken) return;
        cancelDiffFlush();
        const message = describeError(err);
        if (landed || pending.length > 0) {
          // Partial stream (task 2.16): pages that already landed stay
          // rendered (flush the rAF-buffered ones too) and the failure
          // degrades to the inline "stream incomplete" notice instead of
          // blanking the surface. (The backend aborts the whole stream on
          // a per-file error — per-file isolation there is a separate
          // follow-up; FE degradation is the fix here.)
          flush();
          detailIncomplete = message;
        } else {
          pending = [];
          detailFiles = [];
          detailError = message;
        }
        detailLoading = false;
      });
    return () => {
      diffToken++;
      cancelDiffFlush();
      pending = [];
    };
  });

  /**
   * Image-diff URL loaders for both hosts in this pane, keyed by what
   * feeds the diff: the streamed commit reads the same old→sha sides the
   * stream uses (chosen parent, or the empty tree for a root), the
   * compare reads base→target (base may carry the range's `^` parent
   * marker, which `DiffSide::Commit` resolves). `$derived` keeps the
   * identity stable across stream pages (a fresh closure per render
   * would reload every image on each page).
   */
  const detailImageLoader = $derived(
    info
      ? createImageLoader(repoId, {
          old: { commit: diffOldCommit },
          new: { commit: info.sha },
        })
      : undefined,
  );
  const detailTextLoader = $derived(
    info
      ? createTextLoader(repoId, {
          old: { commit: diffOldCommit },
          new: { commit: info.sha },
        })
      : undefined,
  );
  const compareImageLoader = $derived(
    compare
      ? createImageLoader(repoId, {
          // CompareBar results carry their exact sides (three-dot bases and
          // worktree/index/head targets are not plain commits); range
          // compares fall back to the base→target commit sides.
          old: compare.sides?.old ?? { commit: compare.base },
          new: compare.sides?.new ?? { commit: compare.target },
        })
      : undefined,
  );
  const compareTextLoader = $derived(
    compare
      ? createTextLoader(repoId, {
          old: compare.sides?.old ?? { commit: compare.base },
          new: compare.sides?.new ?? { commit: compare.target },
        })
      : undefined,
  );

  /** ADR 0020 preview sources mirroring the loaders above. */
  const detailSources = $derived(
    info
      ? repoDiffSources(repoId, {
          old: { commit: diffOldCommit },
          new: { commit: info.sha },
        })
      : undefined,
  );
  const compareSources = $derived(
    compare
      ? repoDiffSources(repoId, {
          old: compare.sides?.old ?? { commit: compare.base },
          new: compare.sides?.new ?? { commit: compare.target },
        })
      : undefined,
  );

  /** "Open with system app" when a compare side is this machine's worktree. */
  function compareOpenWith(file: FileDiff, side: "old" | "new"): (() => void) | null {
    const wanted = side === "old" ? compare?.sides?.old : compare?.sides?.new;
    return worktreeOpenAction({
      root,
      repoId,
      path: file.path,
      isWorktreeSide: wanted === "worktree",
    });
  }

  // -- describe line (decorative) ---------------------------------------------

  let describeText = $state<string | null>(null);
  let describeToken = 0;

  $effect(() => {
    const sha = info?.sha;
    void repoId;
    describeText = null;
    if (!sha || !info) return;
    const token = ++describeToken;
    describe(repoId, sha)
      .then((text) => {
        if (token === describeToken) describeText = text;
      })
      .catch(() => {
        /* describe is decorative */
      });
  });

  // Compare results take over the files pane — drop any blame tab.
  $effect(() => {
    if (compare) blameTarget = null;
  });

  // -- git notes (Phase 5) ------------------------------------------------------
  //
  // One notes section inside the Details popover: the commit's notes listed
  // (ref + text), a compact add form (textarea) and per-note remove. The
  // popover stays closed by default — the Details trigger shows the note
  // count when notes exist, and the add form opens on demand (palette
  // `notes.add-to-head` routes here too via the ui event below).

  /** Notes of the shown commit (`null` until the first read lands). */
  let notes = $state<NoteInfo[] | null>(null);
  /** Whether the composer is open (auto-opens when notes exist). */
  let notesOpen = $state(false);
  let noteDraft = $state("");
  let noteBusy = $state(false);
  let notesToken = 0;

  /** Whether the Details popover is open (the popover is the meta pane). */
  let detailsOpen = $state(false);

  $effect(() => {
    const sha = info?.sha;
    void repoId; // reload on repo switch
    notes = null;
    noteDraft = "";
    if (!sha) return;
    const token = ++notesToken;
    commitNotes(repoId, sha)
      .then((list) => {
        if (token !== notesToken) return;
        notes = list;
        if (list.length > 0) notesOpen = true;
      })
      .catch(() => {
        // Notes are additive detail — a failed read stays collapsed.
        if (token === notesToken) notes = [];
      });
  });

  /** Opens the composer (external request: palette notes command). */
  export function openNoteComposer(): void {
    detailsOpen = true;
    notesOpen = true;
  }

  async function onNoteAdd(): Promise<void> {
    const sha = info?.sha;
    const text = noteDraft.trim();
    if (!sha || !text || noteBusy) return;
    noteBusy = true;
    try {
      await noteAdd(repoId, sha, text);
      noteDraft = "";
      const list = await commitNotes(repoId, sha).catch(() => null);
      if (list !== null) notes = list;
      toast("Note added", { kind: "success" });
    } catch (err) {
      toast(`Note add failed: ${describeError(err)}`, { kind: "error" });
    } finally {
      noteBusy = false;
    }
  }

  async function onNoteRemove(note: NoteInfo): Promise<void> {
    const sha = info?.sha;
    if (!sha || noteBusy) return;
    noteBusy = true;
    try {
      await noteRemove(repoId, sha, note.ref);
      const list = await commitNotes(repoId, sha).catch(() => null);
      if (list !== null) notes = list;
      toast("Note removed", { kind: "success" });
    } catch (err) {
      toast(`Note remove failed: ${describeError(err)}`, { kind: "error" });
    } finally {
      noteBusy = false;
    }
  }

  // -- full commit message (fetched on demand) --------------------------------

  /**
   * Full `summary` + body of the shown commit. Log pages carry only the
   * summary; until the fetch lands (or when it fails) the meta pane shows
   * the summary — for single-line messages, the common case, they are the
   * same text. The body renders trailer-stripped (plan §7.1): raw trailer
   * lines (`T3-Head-Moved-At: …`, `Signed-off-by: …`) never render inline;
   * the Details popover lists them as structured rows.
   */
  let fullMessage = $state<string | null>(null);
  let messageToken = 0;

  $effect(() => {
    const sha = info?.sha;
    void repoId; // reload on repo switch
    fullMessage = null;
    if (!sha) return;
    const token = ++messageToken;
    commitMessage(repoId, sha)
      .then((message) => {
        if (token === messageToken && message !== null) fullMessage = message;
      })
      .catch(() => {
        /* the summary stays shown — the body is additive detail */
      });
  });

  const messageParts = $derived(splitTrailers(fullMessage ?? info?.summary ?? ""));

  function openBlame(path: string): void {
    const sha = info?.sha;
    if (!sha) return;
    blameTarget = { path, from: sha };
  }

  /**
   * Palette `history-toggle-blame`: closes an open blame tab, else blames
   * the first changed file. Returns false when there is nothing to blame
   * (the caller toasts the explanatory message).
   */
  export function toggleBlameFirstFile(): boolean {
    if (blameTarget) {
      blameTarget = null;
      return true;
    }
    if (info && detailFiles && detailFiles.length > 0) {
      openBlame(detailFiles[0]!.path);
      return true;
    }
    return false;
  }

  // -- resizable panes (files ↔ diff, persisted as a global pref) --------------

  const FILES_RATIO_KEY = "commit-detail-files";
  let filesRatio = $state(readSplitRatio(FILES_RATIO_KEY, 0.26));

  function setFilesRatio(ratio: number): void {
    filesRatio = ratio;
    writeSplitRatio(FILES_RATIO_KEY, ratio);
  }

  // -- M12: bookmark star on the detail header --------------------------------

  /** Whether the shown commit is bookmarked (drives the star toggle). */
  const bookmarked = $derived(
    root !== "" && info !== null && bookmarkStore.has(root, info.sha),
  );

  // Bookmark state is lazy per root — hydrate outside derived reads.
  $effect(() => {
    if (root !== "") bookmarkStore.ensure(root);
  });

  function toggleBookmark(sha: string): void {
    if (root === "") return;
    bookmarkStore.ensure(root);
    const added = bookmarkStore.toggle(root, sha);
    toast(added ? "Commit bookmarked" : "Bookmark removed", {
      kind: "success",
    });
  }

  // -- actions ------------------------------------------------------------------

  // -- M13: AI explain (commit) / release notes (compare range) -----------------

  /** explain-commit: the loaded commit + its diff (chosen parent, or the empty tree for a root), budgeted. */
  async function runExplainCommit(opts?: AiRunOptions) {
    const current = info;
    const files = detailFiles;
    if (!current || files === null || files.length === 0) {
      return Promise.reject(new Error("this commit has no loaded diff to explain"));
    }
    // Log pages carry only the summary; the AI prompt gets the full body
    // (usually already fetched for the meta pane — reuse it).
    let message = fullMessage;
    if (message === null) {
      message = await commitMessage(repoId, current.sha).catch(() => null);
    }
    return ai.run(
      "explain-commit",
      {
        repoId,
        sha: current.sha,
        description: message ?? current.summary,
        diff: budgetedDiffText(files),
      },
      undefined,
      opts,
    );
  }

  function onExplainCommit(outcome: import("$lib/ai/features").FeatureOutcome): void {
    const sha = info?.sha;
    emitUiEvent("ai-show-result", {
      title: `Commit ${(sha ?? "").slice(0, 7)}`,
      text: outcome.text ?? outcome.result.text,
      meta: aiResultMeta(outcome.result),
    });
  }

  /** release-notes: the compare range's commits + aggregate file stats. */
  function runReleaseNotes(opts?: AiRunOptions) {
    const current = compare;
    if (!current || current.commits === undefined || current.commits.length === 0) {
      return Promise.reject(new Error("release notes need the range's commits"));
    }
    return ai.run(
      "release-notes",
      {
        repoId,
        range: `${current.base}..${current.target}`,
        commits: current.commits,
        diff: statSummaryText(current.files),
      },
      undefined,
      opts,
    );
  }

  function onReleaseNotes(outcome: import("$lib/ai/features").FeatureOutcome): void {
    const current = compare;
    emitUiEvent("ai-show-result", {
      title: `Release notes: ${current?.base ?? ""}..${current?.target ?? ""}`,
      text: outcome.text ?? outcome.result.text,
      meta: aiResultMeta(outcome.result),
    });
  }

  async function copySha(): Promise<void> {
    if (!info) return;
    try {
      await navigator.clipboard.writeText(info.sha);
      toast("SHA copied to clipboard", { kind: "success" });
    } catch {
      toast("Could not copy the SHA", { kind: "error" });
    }
  }

  /** Changed-file right-click: per-file actions. */
  function fileMenu(event: MouseEvent, path: string): void {
    const entries: MenuEntry[] = [
      { id: "history", label: "File history", run: () => void openPanelPopout("filehistory", repoId, `History: ${path}`, { path }) },
      { id: "blame", label: "Blame", run: () => openBlame(path) },
    ];
    showMenuAt(event, entries);
  }

  /**
   * File-row keyboard actions (plan §7.3): `b` blames, `h` opens the file
   * history popout. Skipped when a nested button/menu holds focus (Enter/
   * Space flow there; `b`/`h` typed while a button has focus would re-run
   * the row action under the pointer).
   */
  function fileRowKey(event: KeyboardEvent, path: string): void {
    if (event.ctrlKey || event.metaKey || event.altKey) return;
    if (
      event.target instanceof HTMLElement &&
      event.target.closest("button, [role='menu'], [role='menuitem']")
    ) {
      return;
    }
    if (event.key === "b") {
      event.preventDefault();
      openBlame(path);
    } else if (event.key === "h") {
      event.preventDefault();
      void openPanelPopout("filehistory", repoId, `History: ${path}`, { path });
    }
  }

  /** Row/chip click: scroll the diff to the file's header row. */
  function revealFile(path: string): void {
    diffViewer?.revealFile(path);
  }
</script>

<div
  class="detail @container flex min-h-0 flex-col bg-card"
  aria-label="Commit detail"
  bind:this={panel.el}
>
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <!-- Middle-click anywhere on the header row closes the detail (the
       TabStrip tab idiom); the buttons inside keep their own click flow —
       their events simply bubble up through this row. -->
  <header
    class="dhead flex items-center gap-2 border-b border-border bg-popover px-2.5 py-1 text-ui-base"
    onauxclick={(event) => {
      if (event.button === 1 && onClose) {
        event.preventDefault();
        onClose();
      }
    }}
    onmousedown={(event) => {
      // Middle only: suppress the browser's autoscroll affordance. The
      // primary button keeps its default so header buttons stay clickable
      // and focusable as usual.
      if (event.button === 1) event.preventDefault();
    }}
  >
    {#if info}
      <!-- Meta summary line (plan §7.1): avatar · author · relative time ·
           sha chip (click = copy) · signature icon · summary. One row. -->
      <Hint label={`${info.author.name}${info.author.email ? ` <${info.author.email}>` : ""}`}>
        {#snippet child({ props })}
          <span {...props} class="flex min-w-0 flex-none cursor-help items-center gap-1.5">
            <AuthorAvatar name={info?.author.name ?? ""} email={info?.author.email ?? ""} />
            <span class="dauthor hidden max-w-36 min-w-0 truncate text-ui-meta text-foreground @min-[28rem]:inline">
              {info.author.name}
            </span>
          </span>
        {/snippet}
      </Hint>
      <Hint label={formatDateTime(info.author.time)}>
        {#snippet child({ props })}
          <span {...props} class="dtime flex-none cursor-help whitespace-nowrap text-ui-micro tabular-nums text-muted-foreground">
            {formatRelativeTime(info.author.time)}
          </span>
        {/snippet}
      </Hint>
      <Hint label={`Copy sha ${info.sha}`}>
        {#snippet child({ props })}
          <button
            {...props}
            type="button"
            class="dsha flex-none cursor-pointer rounded-sm border border-border bg-muted px-1.5 py-px font-mono text-ui-micro text-primary-ink hover:bg-accent hover:text-accent-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring"
            onclick={copySha}
            aria-label={`Copy sha ${info.sha}`}
          >{info.sha.slice(0, 7)}</button>
        {/snippet}
      </Hint>
      <SignatureBadge {repoId} sha={info.sha} variant="icon" />
      <Hint label={info.summary}>
        {#snippet child({ props })}
          <span class="dsummary inline-flex min-w-0 flex-1 items-center gap-1 truncate font-medium text-foreground" {...props}>
            <span class="min-w-0 truncate">{info?.summary ?? ""}</span>
            {#if info && isCheckpointSummary(info.summary)}
              <span
                class="checkpoint-badge flex-none rounded-sm border border-border bg-muted px-1 font-normal text-ui-micro leading-[1.4] text-muted-foreground"
                title="mygitui checkpoint snapshot"
                >checkpoint</span
              >
            {/if}
          </span>
        {/snippet}
      </Hint>
      {#if root !== ""}
        <!-- M12: bookmark star (same store mutation as the menu item). -->
        <Hint label={bookmarked ? "Remove bookmark" : "Bookmark commit"}>
          {#snippet child({ props })}
            <Button
              class="h-auto flex-none rounded-sm px-1.5 py-[0.05rem] [&_svg:not([class*='size-'])]:size-3 {bookmarked
                ? 'border-primary bg-transparent text-primary-ink'
                : 'border-border bg-transparent text-muted-foreground'}"
              variant="outline"
              {...props}
              aria-pressed={bookmarked}
              aria-label={bookmarked
                ? "Remove bookmark from this commit"
                : "Bookmark this commit"}
              onclick={() => {
                // Snippet narrowing doesn't reach the callback closure.
                const sha = info?.sha;
                if (sha) toggleBookmark(sha);
              }}
            >
              <Icon icon={bookmarked ? iconStar : iconStarOutline} size={12} />
            </Button>
          {/snippet}
        </Hint>
      {/if}
      {#if onPopout}
        <Hint label="Open this commit's detail in its own window">
          {#snippet child({ props })}
            <Button
              class="h-auto rounded-sm px-2 py-px text-ui-meta font-normal text-muted-foreground"
              variant="outline"
              {...props}
              onclick={onPopout}
            >
              Pop out
            </Button>
          {/snippet}
        </Hint>
      {/if}
    {:else}
      <span class="dsha font-mono text-primary-ink">diff</span>
      <span class="dsummary min-w-0 flex-1 truncate font-medium text-foreground">{compare?.base} → {compare?.target}</span>
    {/if}
    {#if onClose}
      <Button class="h-auto rounded-sm px-1.5 py-px text-ui-meta font-normal text-muted-foreground [&_svg:not([class*='size-'])]:size-3" variant="outline" onclick={onClose} aria-label="Close detail">
        <Icon icon={iconClose} size={12} />
      </Button>
    {/if}
  </header>
  {#if info}
    <!-- Action row (plan §7.2): Cherry-pick and Revert visible, the AI
         sparkle visible, everything else demoted — Details popover for the
         metadata, overflow for rebase/checkout/copy-sha. -->
    <div class="cactions flex flex-none flex-wrap items-center gap-1.5 border-b border-border bg-muted/50 px-3 py-1 text-ui-meta" role="toolbar" aria-label="Commit actions">
      {#if onCherryPick}
        <Button class="h-auto rounded-full px-2.5 py-0.5 text-ui-meta font-normal" variant="secondary" onclick={onCherryPick} disabled={actionBusy}>
          Cherry-pick{actionCount > 1 ? ` (${actionCount})` : ""}
        </Button>
      {/if}
      {#if onRevert}
        <Button class="h-auto rounded-full px-2.5 py-0.5 text-ui-meta font-normal" variant="secondary" onclick={onRevert} disabled={actionBusy}>
          Revert{actionCount > 1 ? ` (${actionCount})` : ""}
        </Button>
      {/if}
      {#if info.parents.length > 1}
        <!-- Merge commit: pick which parent this diff is against (first
             parent by default = the pre-selector behaviour). Switching
             re-streams token-guarded against parents[i]. -->
        <div class="flex flex-none items-center gap-1" role="group" aria-label="Diff against parent">
          {#each info.parents as parentSha, i (parentSha)}
            <Button
              class="h-auto rounded-full px-2.5 py-0.5 text-ui-meta font-normal {i === effectiveParentIndex
                ? 'border-primary bg-primary/10 text-primary-ink'
                : 'border-border bg-transparent text-muted-foreground'}"
              variant="outline"
              type="button"
              aria-pressed={i === effectiveParentIndex}
              aria-label={`vs parent ${i + 1} (${parentSha.slice(0, 7)})`}
              onclick={() => selectParent(i)}
            >
              vs parent {i + 1}
            </Button>
          {/each}
        </div>
      {/if}
      <!-- M13: AI explain (sparkle stays visible — plan §7.2; disabled
           until the diff is loaded — a root commit's empty-tree diff
           loads like any other, so it explains too). -->
      <AiFeatureButton
        {repoId}
        kind="explain-commit"
        label="AI explain"
        ariaLabel="AI explain this commit"
        title="Explain this commit with AI"
        confirmText={"Send this commit's message and diff to {backend} for an explanation?"}
        errorPrefix="AI explain failed"
        gateVisibility={false}
        icon
        disabled={detailFiles === null || detailFiles.length === 0}
        run={runExplainCommit}
        onResult={onExplainCommit}
      />
      <Popover.Root bind:open={detailsOpen}>
        <Popover.Trigger
          class="details-trigger inline-flex h-auto cursor-pointer items-center gap-1 rounded-full border border-border bg-transparent px-2 py-0.5 text-ui-meta font-normal text-muted-foreground hover:bg-accent hover:text-accent-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring"
          aria-label="Commit details"
        >
          <Icon icon={iconInfo} size={13} />
          Details{notes !== null && notes.length > 0
            ? ` · ${notes.length}`
            : ""}
        </Popover.Trigger>
        <Popover.Content
          class="h-max max-h-[min(34rem,calc(100vh-6rem))] w-[26rem] max-w-[calc(100vw-2rem)] overflow-y-auto rounded-lg p-3 text-ui-meta"
          align="start"
        >
          <dl class="m-0 grid grid-cols-[auto_1fr] gap-x-3 gap-y-1">
            <dt class="pt-0.5 text-ui-micro uppercase tracking-[0.02em] text-muted-foreground">Author</dt>
            <dd class="m-0 text-foreground">
              {info.author.name}
              <span class="muted text-muted-foreground">&lt;{info.author.email}&gt;</span><br />
              {formatDateTime(info.author.time)}
              <span class="muted text-muted-foreground">({formatRelativeTime(info.author.time)})</span>
            </dd>
            <dt class="pt-0.5 text-ui-micro uppercase tracking-[0.02em] text-muted-foreground">Committer</dt>
            <dd class="m-0 text-foreground">
              {info.committer.name}<br />
              {formatDateTime(info.committer.time)}
              <span class="muted text-muted-foreground">({formatRelativeTime(info.committer.time)})</span>
            </dd>
            <dt class="pt-0.5 text-ui-micro uppercase tracking-[0.02em] text-muted-foreground">Parents</dt>
            <dd class="m-0 text-foreground">
              {#if info.parents.length === 0}
                <em>root</em>
              {:else}
                {#each info.parents as p (p)}
                  <Hint label={"Go to " + p}>
                    {#snippet child({ props })}
                      <Button
                        class="mr-1 h-auto rounded-sm px-ui-3 py-[0.05rem] font-mono text-ui-micro font-normal"
                        variant="outline"
                        {...props}
                        onclick={() => onSelectParent?.(p)}
                        disabled={!onSelectParent}
                      >
                        {p.slice(0, 7)}
                      </Button>
                    {/snippet}
                  </Hint>
                {/each}
              {/if}
            </dd>
            <dt class="pt-0.5 text-ui-micro uppercase tracking-[0.02em] text-muted-foreground">Describe</dt>
            <dd class="m-0 text-foreground">
              {#if describeText}
                <code>{describeText}</code>
              {:else}
                <span class="muted text-muted-foreground">…</span>
              {/if}
            </dd>
            {#if info.refs.length > 0}
              <dt class="pt-0.5 text-ui-micro uppercase tracking-[0.02em] text-muted-foreground">Refs</dt>
              <dd class="drefs m-0 flex flex-wrap gap-1 text-foreground">
                {#each info.refs as ref (ref)}
                  {@const kind = classifyRef(ref)}
                  <span class="ref ref-{kind} inline-flex max-w-36 items-center overflow-hidden whitespace-nowrap rounded-sm border px-1 text-ui-micro leading-[1.4] text-ellipsis {kind === "local"
                    ? "border-transparent bg-primary/10 text-primary-ink"
                    : kind === "remote"
                      ? "border-border text-muted-foreground"
                      : kind === "tag"
                        ? "border-transparent bg-accent text-accent-foreground"
                        : "border-primary bg-primary/10 text-primary-ink"}">{shortRefName(ref)}</span>
                {/each}
              </dd>
            {/if}
            <!-- M12: commit-signature verification badge. hideUnsigned=false:
                 the grid always renders this row's label, so an unsigned
                 commit must show the truthful "Unsigned" chip. -->
            <dt class="pt-0.5 text-ui-micro uppercase tracking-[0.02em] text-muted-foreground">Signature</dt>
            <dd class="m-0 text-foreground"><SignatureBadge {repoId} sha={info.sha} hideUnsigned={false} /></dd>
          </dl>
          {#if messageParts.trailers.length > 0}
            <!-- Structured trailers (plan §7.1): raw trailer lines never
                 render inline in the message below. -->
            <div class="trailers mt-2" aria-label="Commit trailers">
              <span class="text-ui-micro font-semibold uppercase tracking-[0.02em] text-muted-foreground">Trailers</span>
              <dl class="m-0 mt-1 grid grid-cols-[auto_1fr] gap-x-3 gap-y-0.5">
                {#each messageParts.trailers as trailer (trailer.token + trailer.value)}
                  <dt class="m-0 min-w-0 truncate font-mono text-ui-micro text-muted-foreground" title={trailer.token}>{trailer.token}</dt>
                  <dd class="m-0 min-w-0 break-words font-mono text-ui-micro text-foreground [overflow-wrap:anywhere]">{trailer.value}</dd>
                {/each}
              </dl>
            </div>
          {/if}
          <pre class="msg mt-2 whitespace-pre-wrap rounded-sm border border-border bg-muted p-2 font-mono text-ui-meta text-foreground [overflow-wrap:anywhere]">{messageParts.body || info.summary}</pre>
          <!-- Notes section (compact): collapsed to one toggle line while
               empty; lists ref + text and offers add / per-note remove. -->
          <div class="notes mt-2" aria-label="Commit notes">
            {#if notesOpen}
              <div class="notes-head mb-1 flex items-center gap-1">
                <span class="text-ui-micro font-semibold uppercase tracking-[0.02em] text-muted-foreground">Notes</span>
                <Button
                  class="h-auto rounded-sm px-1.5 py-px text-ui-meta font-normal text-muted-foreground [&_svg:not([class*='size-'])]:size-3"
                  variant="outline"
                  type="button"
                  onclick={() => (notesOpen = false)}
                  aria-label="Collapse notes"
                >
                  <Icon icon={iconClose} size={12} />
                </Button>
              </div>
              {#if notes === null}
                <p class="m-0 text-ui-meta text-muted-foreground" role="status">Loading notes…</p>
              {:else if notes.length === 0}
                <p class="m-0 mb-1 text-ui-meta text-muted-foreground">No notes on this commit.</p>
              {:else}
                {#each notes as note (note.ref)}
                  <div class="note mb-1 rounded-sm border border-border bg-muted p-1.5">
                    <div class="note-head flex items-center gap-1.5">
                      <Hint label={`Notes ref: ${note.ref}`}>
                        {#snippet child({ props })}
                          <span {...props} class="min-w-0 flex-1 truncate font-mono text-ui-meta text-muted-foreground">{note.ref}</span>
                        {/snippet}
                      </Hint>
                      <Button
                        class="h-auto rounded-sm px-1.5 py-px text-ui-meta font-normal text-destructive"
                        variant="outline"
                        type="button"
                        disabled={noteBusy}
                        onclick={() => void onNoteRemove(note)}
                        aria-label={`Remove note under ${note.ref}`}
                      >
                        Remove
                      </Button>
                    </div>
                    <pre class="m-0 mt-1 whitespace-pre-wrap font-mono text-ui-meta text-foreground [overflow-wrap:anywhere]">{note.text}</pre>
                  </div>
                {/each}
              {/if}
              <Textarea
                class="h-auto min-h-0 w-full resize-y rounded-sm border border-border bg-background px-2 py-1 font-mono text-ui-meta focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-ring md:text-xs"
                rows={2}
                bind:value={noteDraft}
                placeholder="Add a note (git notes)…"
                aria-label="New note text"
                spellcheck="false"
              ></Textarea>
              <Button
                class="mt-1 h-auto rounded-full px-2.5 py-0.5 text-ui-meta font-normal"
                variant="secondary"
                type="button"
                disabled={noteBusy || noteDraft.trim() === ""}
                onclick={() => void onNoteAdd()}
              >
                {noteBusy ? "Adding…" : "Add note"}
              </Button>
            {:else}
              <button
                class="notes-toggle cursor-pointer border-0 bg-transparent p-0 text-ui-micro text-muted-foreground hover:text-foreground"
                type="button"
                onclick={() => (notesOpen = true)}
              >
                Notes{notes !== null && notes.length > 0 ? ` (${notes.length})` : ""}…
              </button>
            {/if}
          </div>
        </Popover.Content>
      </Popover.Root>
      <OverflowMenu label="More commit actions">
        {#snippet content()}
          {#if onRebaseFromHere}
            <DropdownMenu.Item class="cursor-pointer gap-ui-3" onclick={onRebaseFromHere} disabled={actionBusy}>
              <span class="pointer-events-none inline-flex flex-none items-center justify-center">
                <Icon icon={iconRebase} size={16} />
              </span>
              Rebase from here
            </DropdownMenu.Item>
          {/if}
          {#if onCheckout}
            <DropdownMenu.Item class="cursor-pointer gap-ui-3" onclick={onCheckout}>
              <span class="pointer-events-none inline-flex flex-none items-center justify-center">
                <Icon icon={iconCheckout} size={16} />
              </span>
              Checkout commit
            </DropdownMenu.Item>
          {/if}
          <DropdownMenu.Item class="cursor-pointer gap-ui-3" onclick={copySha}>
            Copy sha
          </DropdownMenu.Item>
        {/snippet}
      </OverflowMenu>
      <span class="cinfo ml-auto text-ui-micro text-muted-foreground" role="status">
        {#if actionCount > 1}
          {actionCount} commits selected (shift-click to extend)
        {/if}
      </span>
    </div>
  {/if}
  <div
    class="dbody flex min-h-0 flex-1 flex-col transition-opacity duration-100 [&>*]:min-w-0 {detailLoading &&
    detailFiles !== null &&
    detailFiles.length > 0
      ? 'opacity-60'
      : ''}"
    aria-busy={detailLoading}
  >
    {#snippet fileMeta(file: FileDiff)}
      {@const kind = fileChangeKind(file)}
      <Hint label={fileKindLabel(kind)}>
        {#snippet child({ props })}
          <span
            {...props}
            class="fstat flex-none cursor-help"
            aria-label={fileKindLabel(kind)}
          ><span class="inline-flex h-4 w-4 items-center justify-center rounded-[3px] font-mono text-ui-micro leading-none font-bold {kind === "added"
            ? "text-[var(--app-added)] bg-[var(--app-added-bg)]"
            : kind === "deleted"
              ? "text-[var(--app-deleted)] bg-[var(--app-deleted-bg)]"
              : kind === "renamed"
                ? "text-[var(--app-renamed)] bg-[var(--app-renamed-bg)]"
                : "text-[var(--app-modified)] bg-[var(--app-modified-bg)]"}">{fileKindLetter(kind)}</span></span>
        {/snippet}
      </Hint>
    {/snippet}
    {#snippet filesPane()}
    <!-- min-h-0 keeps the flex chain confined: without it the body grows to
         the diff's full content height (the viewport then matches it —
         nothing to scroll, and the virtualizer mounts every row, which is
         the whole-app lag when a large commit is opened). -->
    <div class="dfiles flex min-h-0 min-w-0 flex-1 flex-col">
      {#if detailIncomplete !== null && !blameTarget && !compare}
        <!-- Partial-stream notice (task 2.16): landed pages stay rendered
             above; Retry re-runs the whole stream via the reload tick. -->
        <div
          class="dincomplete flex flex-none items-center gap-2 border-b border-border bg-muted px-3 py-1 text-ui-meta text-muted-foreground"
          role="alert"
        >
          <span class="min-w-0 flex-1 truncate" title={detailIncomplete}>
            Stream incomplete — showing {detailFiles?.length ?? 0}
            {(detailFiles?.length ?? 0) === 1 ? "file" : "files"} loaded so far. {detailIncomplete}
          </span>
          <Button
            class="h-auto flex-none rounded-full px-2.5 py-0.5 text-ui-meta font-normal"
            variant="outline"
            onclick={() => (diffReload += 1)}
          >Retry</Button>
        </div>
      {/if}
      {#if blameTarget}
        <div class="dtab flex flex-none items-center gap-2 border-b border-border bg-muted py-0.5 pr-2 pl-3 text-ui-meta text-foreground">
          <span class="min-w-0 flex-1 truncate font-mono">Blame: {blameTarget.path}</span>
          <Button
            class="h-auto rounded-sm px-1.5 py-px text-ui-meta font-normal text-muted-foreground [&_svg:not([class*='size-'])]:size-3"
            variant="outline"
            onclick={() => (blameTarget = null)}
            aria-label="Close blame">
            <Icon icon={iconClose} size={12} />
          </Button>
        </div>
        <div class="dtabbody flex min-h-0 flex-1 flex-col">
          <BlameView {repoId} path={blameTarget.path} from={blameTarget.from} />
        </div>
      {:else if compare}
        <div class="dtab flex flex-none items-center gap-2 border-b border-border bg-muted py-0.5 pr-2 pl-3 text-ui-meta text-foreground">
          <span class="min-w-0 flex-1 truncate font-mono">Compare: {compare.base} → {compare.target} ({compare.files.length} files)</span>
          <!-- M13: release notes for the compared range (needs the range's
               commits, which HistoryView attaches to the compare result). -->
          {#if compare.commits !== undefined && compare.commits.length > 0}
            <AiFeatureButton
              {repoId}
              kind="release-notes"
              label="AI release notes"
              title="Write release notes for this range"
              confirmText={"Send the range's commits and file stats to {backend} to draft release notes?"}
              errorPrefix="AI release notes failed"
              gateVisibility={false}
              compact
              run={runReleaseNotes}
              onResult={onReleaseNotes}
            />
          {/if}
          {#if onCloseCompare}
            <Button class="h-auto rounded-sm px-1.5 py-px text-ui-meta font-normal text-muted-foreground [&_svg:not([class*='size-'])]:size-3" variant="outline" onclick={onCloseCompare} aria-label="Close compare">
              <Icon icon={iconClose} size={12} />
            </Button>
          {/if}
        </div>
        <div class="dtabbody flex min-h-0 flex-1 flex-col">
          <DiffViewer files={compare.files} onLoadImage={compareImageLoader} onLoadText={compareTextLoader} sources={compareSources} onOpenWithSystemApp={compareOpenWith} containerNarrow={panel.narrow} />
        </div>
      {:else if detailError}
        <div class="dstate m-auto flex flex-col items-center gap-2 text-ui-base text-muted-foreground">
          <p role="alert">Diff failed: {detailError}</p>
          <Button
            class="h-auto rounded-full px-2.5 py-0.5 text-ui-meta font-normal"
            variant="outline"
            onclick={() => (diffReload += 1)}
          >Retry</Button>
        </div>
      {:else if detailLoading && (detailFiles === null || detailFiles.length === 0)}
        <p class="dstate m-auto text-ui-base text-muted-foreground" role="status">Loading diff…</p>
      {:else if detailFiles === null}
        <p class="dstate m-auto text-ui-base text-muted-foreground">Diff unavailable.</p>
      {:else if detailFiles.length === 0}
        <p class="dstate m-auto text-ui-base text-muted-foreground">{emptyDiffMessage}</p>
      {:else if panel.narrow}
        <!-- Narrow container (plan §7.5): the file list collapses into a
             horizontal chip strip above the diff instead of a side column.
             The class stays `.filelist` (DOM contract); chips show
             basename + muted dir like the wide Status-style rows (full
             path in the tooltip). -->
        <ul class="filelist flex flex-none items-center gap-1 overflow-x-auto border-b border-border bg-muted/40 py-1 pr-2 pl-2 text-ui-meta" aria-label="Changed files">
          {#each listedFiles as file (file.path)}
            {@const kind = fileChangeKind(file)}
            {@const parts = splitPath(file.path)}
            <li class="fchip flex-none">
              <button
                type="button"
                class="flex max-w-48 cursor-pointer items-center gap-1.5 rounded-full border border-border bg-card px-2 py-0.5 text-ui-meta hover:bg-accent focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring"
                title={`${file.path} · ${fileKindLabel(kind)} · +${file.additions} −${file.deletions}`}
                onclick={() => revealFile(file.path)}
                oncontextmenu={(e) => fileMenu(e, file.path)}
              >
                <span class="fstat fk-{kind} flex-none font-mono text-ui-micro font-bold {kind === "added"
                  ? "text-[var(--app-added)]"
                  : kind === "deleted"
                    ? "text-[var(--app-deleted)]"
                    : kind === "renamed"
                      ? "text-[var(--app-renamed)]"
                      : "text-[var(--app-modified)]"}">{fileKindLetter(kind)}</span>
                <span
                  class="file-icon inline-flex shrink-0 items-center justify-center leading-none"
                  style:color={fileIconColorForPath(file.path, fileIconPreferences.theme)}
                  aria-hidden="true"
                >
                  <Icon
                    icon={fileIconForPath(file.path, fileIconPreferences.theme)}
                    size={12}
                  />
                </span>
                <span class="flex min-w-0 items-baseline gap-1 font-mono">
                  <span class="truncate text-foreground">{parts.base}</span>
                  {#if parts.dir}
                    <span class="truncate text-ui-micro text-muted-foreground"
                      >{commitDirText(parts.dir)}</span
                    >
                  {/if}
                </span>
              </button>
            </li>
          {/each}
          {#if listedFiles !== detailFiles}
            <li class="flex-none">
              <button
                type="button"
                class="cursor-pointer whitespace-nowrap text-ui-meta text-muted-foreground underline-offset-2 hover:underline"
                onclick={() => (fileShowAll = true)}
              >
                +{detailFiles.length - (listedFiles?.length ?? 0)} more
              </button>
            </li>
          {/if}
        </ul>
        <div class="ddiff min-h-0 flex-1 overflow-auto">
          <DiffViewer
            bind:this={diffViewer}
            files={detailFiles}
            onLoadImage={detailImageLoader}
            onLoadText={detailTextLoader}
            sources={detailSources}
            containerNarrow={panel.narrow}
          />
        </div>
      {:else}
        <!-- Wide container (plan §7.6): changed-files column | diff, the
             files column user-resizable. File rows show status letter +
             path + ±stats; Blame/History surface on hover/focus only
             (and in the row context menu; keyboard `b`/`h`). -->
        <SplitPane
          axis="x"
          ratio={filesRatio}
          onRatio={setFilesRatio}
          label="Resize changed files and diff"
        >
          {#snippet a()}
            <VirtualList
              items={detailFiles!}
              rowHeight={FILE_ROW_HEIGHT}
              overscan={12}
              scrollerClass="filelist m-0 h-full min-h-0 min-w-0 overflow-y-auto py-0.5 text-ui-meta"
              ariaRole="list"
              ariaLabel="Changed files"
            >
              {#snippet row(file)}
                {@const parts = splitPath(file.path)}
                {@const kind = fileChangeKind(file)}
                {@const fullLabel =
                  file.old_path && file.old_path !== file.path
                    ? `${file.old_path} → ${file.path}`
                    : file.path}
                <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
                <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
                <!-- The row itself is keyboard-actuable: roving focus for
                     plan §7.3's `b`/`h` shortcuts (click reveals the file
                     in the diff below). -->
                <li
                  class="frow group relative flex h-full w-full cursor-pointer list-none items-center gap-2 px-3 py-0.5 focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
                  role="listitem"
                  tabindex="0"
                  onclick={() => revealFile(file.path)}
                  oncontextmenu={(e) => fileMenu(e, file.path)}
                  onkeydown={(e) => fileRowKey(e, file.path)}
                >
                  <!-- Status-style row (parity with StatusPanel): file-type
                       icon, basename primary, muted dir label right-aligned,
                       reserved counts slot, kind badge last. -->
                  <span
                    class="file-icon inline-flex shrink-0 items-center justify-center leading-none"
                    style:color={fileIconColorForPath(file.path, fileIconPreferences.theme)}
                    aria-hidden="true"
                  >
                    <Icon
                      icon={fileIconForPath(file.path, fileIconPreferences.theme)}
                      size={14}
                    />
                  </span>
                  <span class="path flex min-w-0 flex-1 items-baseline gap-ui-35 overflow-hidden text-xs leading-[1.25]">
                    <Hint label={fullLabel}>
                      {#snippet child({ props })}
                        <span
                          {...props}
                          class="base min-w-8 truncate font-normal {COMMIT_KIND_TEXT[kind] ?? ''} {kind === 'deleted' ? 'line-through' : ''}"
                          >{parts.base}</span
                        >
                      {/snippet}
                    </Hint>
                    {#if parts.dir}
                      <Hint label={commitDirText(parts.dir)}>
                        {#snippet child({ props })}
                          <span
                            {...props}
                            class="dir ml-auto min-w-0 max-w-[48%] truncate text-right text-ui-micro text-muted-foreground opacity-70"
                            >{commitDirText(parts.dir)}</span
                          >
                        {/snippet}
                      </Hint>
                    {/if}
                  </span>
                  <span class="counts min-w-[3.75rem] shrink-0 text-right font-mono text-ui-micro tabular-nums">
                    {#if !file.binary}
                      <span class="add text-[color:var(--app-added)]">+{file.additions}</span>
                      <span class="del text-[color:var(--app-deleted)]">−{file.deletions}</span>
                    {:else}
                      <span class="muted text-muted-foreground">bin</span>
                    {/if}
                  </span>
                  {@render fileMeta(file)}
                  <!-- Hover/focus-revealed row actions (plan §7.3): absolute
                       overlay (StatusPanel idiom) so they never consume
                       layout width from the path/counts. -->
                  <span class="factions absolute top-1/2 right-5 flex -translate-y-1/2 items-center gap-0.5 rounded-md bg-popover/95 px-0.5 opacity-0 shadow-sm group-hover:opacity-100 group-focus-within:visible group-focus-within:opacity-100 group-focus-visible:visible group-focus-visible:opacity-100 group-hover:visible">
                    <Hint label={`Blame ${file.path}`}>
                      {#snippet child({ props })}
                        <Button
                          {...props}
                          class="size-5.5 rounded-sm px-0 text-muted-foreground hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-3.5"
                          variant="ghost"
                          size="icon-sm"
                          type="button"
                          onclick={() => openBlame(file.path)}
                          aria-label={`Blame ${file.path}`}
                        >
                          <Icon icon={iconBlame} size={14} />
                        </Button>
                      {/snippet}
                    </Hint>
                    <Hint label={`History of ${file.path} (popout)`}>
                      {#snippet child({ props })}
                        <Button
                          {...props}
                          class="size-5.5 rounded-sm px-0 text-muted-foreground hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-3.5"
                          variant="ghost"
                          size="icon-sm"
                          type="button"
                          onclick={() =>
                            void openPanelPopout("filehistory", repoId, `History: ${file.path}`, { path: file.path })}
                          aria-label={`History of ${file.path}`}
                        >
                          <Icon icon={iconFileHistory} size={14} />
                        </Button>
                      {/snippet}
                    </Hint>
                  </span>
                </li>
              {/snippet}
            </VirtualList>
          {/snippet}
          {#snippet b()}
            <div class="ddiff min-h-0 min-w-0 flex-1 overflow-auto">
              <!-- Snippet bodies don't inherit the {:else} chain's narrowing
                   — asserted (the chain renders this branch only when the
                   streamed file list is non-null). -->
              <DiffViewer
                bind:this={diffViewer}
                files={detailFiles!}
                onLoadImage={detailImageLoader}
                onLoadText={detailTextLoader}
                sources={detailSources}
                containerNarrow={panel.narrow}
              />
            </div>
          {/snippet}
        </SplitPane>
      {/if}
    </div>
    {/snippet}

    {@render filesPane()}
  </div>
</div>
