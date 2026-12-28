<script module lang="ts">
  type MdCompareComponent = typeof import("./MarkdownDiffCompare.svelte").default;
  let cachedMdCompare: MdCompareComponent | null = null;
  let mdComparePromise: Promise<MdCompareComponent> | null = null;

  function loadMdCompare(): Promise<MdCompareComponent> {
    if (!mdComparePromise) {
      mdComparePromise = import("./MarkdownDiffCompare.svelte").then((m) => {
        cachedMdCompare = m.default;
        return m.default;
      });
    }
    return mdComparePromise;
  }

  // HtmlDiffCompare stays out of the diff chunk until an html-preview row
  // actually mounts, like the markdown compare above (bundle hygiene).
  type HtmlCompareComponent = typeof import("./HtmlDiffCompare.svelte").default;
  let cachedHtmlCompare: HtmlCompareComponent | null = null;
  let htmlComparePromise: Promise<HtmlCompareComponent> | null = null;

  function loadHtmlCompare(): Promise<HtmlCompareComponent> {
    if (!htmlComparePromise) {
      htmlComparePromise = import("./HtmlDiffCompare.svelte").then((m) => {
        cachedHtmlCompare = m.default;
        return m.default;
      });
    }
    return htmlComparePromise;
  }

  // MediaCompare pulls the whole preview renderer set (pdf.js loads
  // lazily inside it); keep it out of the diff chunk until a media row
  // actually mounts, like the markdown compare above.
  type MediaCompareComponent = typeof import("./MediaCompare.svelte").default;
  let cachedMediaCompare: MediaCompareComponent | null = null;
  let mediaComparePromise: Promise<MediaCompareComponent> | null = null;

  function loadMediaCompare(): Promise<MediaCompareComponent> {
    if (!mediaComparePromise) {
      mediaComparePromise = import("./MediaCompare.svelte").then((m) => {
        cachedMediaCompare = m.default;
        return m.default;
      });
    }
    return mediaComparePromise;
  }
</script>

<script lang="ts">
  /**
   * One virtualized row of the diff (see rowModel.ts for the row kinds).
   * Heights are inline — from ROW_HEIGHTS by default, or the viewer's
   * wrap-aware estimate/correction via `heightPx` — so CSS can never
   * disagree with the virtualizer's uniform-height buckets.
   *
   * Layout:
   *   split    [ old# | - | text ][ new# | + | text ]  (equal halves)
   *   context  [ old# | text ][ new# | text ]  (same line, clipped per half)
   *   single   [ line# | sign | text ]  (one-sided file, full width)
   *   unified  [ old# | new# | sign | text ]
   */
  import type { DiffLine, FileDiff } from "$lib/ipc/types";
  import type { DiffSources } from "$lib/preview/sources";
  import { applyHighlights } from "$lib/components/diff/bytes";
  import {
    fileChangeKind,
    fileKindLabel,
    fileKindLetter,
    rowHeight,
    type DiffRow,
    type FindMatch,
    type FindSpan,
    type LoadImageFn,
  } from "$lib/components/diff/rowModel";
  import {
    LINE_NUMBER_W,
    LINE_NUMBER_PAD_R,
    SIGN_W,
    TEXT_PAD_R,
  } from "$lib/components/diff/metrics";
  import {
    cachedTokens,
    type SupportedLang,
    type TokenSpan,
  } from "$lib/diff/highlight";
  import { observeRowMeasure } from "$lib/components/diff/rowMeasure";
  import ChangeNote from "$lib/components/diff/ChangeNote.svelte";
  import ImageCompare from "$lib/components/diff/ImageCompare.svelte";
  import {
    isHtmlPath,
    isMarkdownPath,
    MAX_RENDERED_DIFF_BYTES,
    type LoadImageBytesFn,
    type LoadTextFn,
  } from "$lib/components/diff/markdownPath";
  import { Hint } from "$lib/components/ui/tooltip/index.js";

  /**
   * Gutter cell geometry, inline from diff/metrics.ts (border-box): the
   * line-number cell width comes from the viewer's `lineNumberW` prop
   * (sized to the diff's largest line number — see `gutterFor`), falling
   * back to the widest legacy width. wrapHeights' wrap arithmetic sums
   * the same geometry, so the DOM and the estimates cannot drift.
   */
  let {
    row,
    /**
     * Pinch-to-text-size scale (Q30): scales code-line row heights
     * and text sizes; chrome/media rows stay fixed. Default 1.
     */
    textScale = 1,
    wrap = false,
    /** Global row index (with `onMeasure`, for wrap-height correction). */
    rowIndex = undefined,
    /** Explicit row height (wrap mode); default = the fixed rowHeight(). */
    heightPx = undefined,
    /** Wrap mode: report this row's rendered text height (rAF-batched upstream). */
    onMeasure = undefined,
    onToggleCollapse,
    onLoadImage,
    onLoadText = undefined,
    /** ADR 0020 preview sources: `media` rows render through them. */
    sources = undefined,
    /** Side-relative Markdown image bytes (ADR 0020), from sources. */
    onLoadImageBytes = undefined,
    /** Per-file/side "Open with system app" for media rows (desktop-local). */
    onOpenWithSystemApp = undefined,
    markdownPreview = false,
    onToggleMarkdownPreview = undefined,
    /** Measured heights for rendered preview rows (markdown + HTML). */
    onMeasurePreview = undefined,
    /** HTML paths toggled to the rendered preview diff. */
    htmlPreview = false,
    onToggleHtmlPreview = undefined,
    onStageHunk,
    onDiscardHunk,
    /** Owning file path (syntax highlighting); null disables it. */
    filePath = null,
    /**
     * File-level shebang language hint (task 2.15): resolved by the
     * viewer from the file's first line; covers extensionless scripts
     * whose path detects no language.
     */
    highlightLang = undefined,
    /** Token-cache revision: bumping it repaints rows once parses land. */
    syntaxRevision = 0,
    /** Word-level highlight rendering (diff toolbar preference; default on). */
    wordHighlights = true,
    /** Find-in-diff spans for THIS row (viewer resolves; undefined = none). */
    findSpans = undefined,
    /** Active find match when it lands on THIS row (avoids rebuilding findSpansByRow on step). */
    activeFindMatch = undefined,
    /** Row context menu (copy line / hunk patch / file patch / path). */
    onRowMenu = undefined,
    /** Hunk-header staging button label ("Unstage hunk" when unstaging). */
    stageLabel = "Stage hunk",
    /** M12 line selection: O(1) membership check for a hunk line index. */
    selectedAt = undefined,
    /** M12 line selection: a gutter was clicked (extend = shift-click). */
    onGutterClick = undefined,
    /** M12 line selection: lines selected in THIS hunk (0 = none). */
    selectionCount = 0,
    /** M12 line selection: stage/unstage button label for the selection. */
    selectionStageLabel = "Stage selected",
    /** M12 line selection: stage/unstage the selected ranges of this hunk. */
    onStageSelection = undefined,
    /** M12 line selection: discard the selected ranges of this hunk. */
    onDiscardSelection = undefined,
    /** M12 AI: explain this hunk (viewer opens its explain panel). */
    onExplainHunk = undefined,
    /** A hunk mutation is in flight — positional targets may be stale. */
    actionBusy = false,
    /**
     * Task 1.10 roving tabindex: this row is the keyboard-active line, so
     * its designated (new-side) gutter is the ONE gutter Tab stop in the
     * whole viewer; every other gutter stays tabindex=-1 (clickable and
     * programmatically focusable, never a Tab stop).
     */
    activeLine = false,
    /** Task 1.10: stage/unstage EVERY hunk of this file in one IPC call. */
    onStageAllHunks = undefined,
    /** File-header stage-all button label ("Unstage all hunks" mirrors hunkStaging). */
    stageAllLabel = "Stage all hunks",
    /** Compact line-number cell width (px) for this diff; widest default. */
    lineNumberW = LINE_NUMBER_W,
  }: {
    row: DiffRow;
    /** Pinch-to-text-size scale (Q30); default 1. */
    textScale?: number;
    wrap?: boolean;
    rowIndex?: number;
    heightPx?: number;
    onMeasure?: (rowIndex: number, textHeight: number) => void;
    onToggleCollapse?: (path: string) => void;
    onLoadImage?: LoadImageFn;
    onLoadText?: LoadTextFn;
    /** Preview sources for `media` rows (ADR 0020); absent = legacy rows. */
    sources?: DiffSources;
    /** Markdown image byte loader for preview rows (ADR 0020). */
    onLoadImageBytes?: LoadImageBytesFn;
    /** Resolves the system-app opener for one media side, when local. */
    onOpenWithSystemApp?: (file: FileDiff, side: "old" | "new") => (() => void) | null;
    markdownPreview?: boolean;
    onToggleMarkdownPreview?: (path: string) => void;
    onMeasurePreview?: (path: string, mode: "split" | "unified", heightPx: number) => void;
    htmlPreview?: boolean;
    onToggleHtmlPreview?: (path: string) => void;
    /** Stage/unstage this hunk. */
    onStageHunk?: (fileIndex: number, hunkIndex: number) => void;
    /** Discard this hunk (workdir-only; checkpointed upstream). */
    onDiscardHunk?: (fileIndex: number, hunkIndex: number) => void;
    filePath?: string | null;
    /** File-level shebang hint for extensionless scripts (see prop doc). */
    highlightLang?: SupportedLang | null;
    syntaxRevision?: number;
    wordHighlights?: boolean;
    findSpans?: readonly FindSpan[] | undefined;
    activeFindMatch?: FindMatch | undefined;
    onRowMenu?: ((event: MouseEvent, row: DiffRow) => void) | undefined;
    stageLabel?: string;
    selectedAt?:
      | ((fileIndex: number, hunkIndex: number, lineIndex: number | null) => boolean)
      | undefined;
    onGutterClick?:
      | ((fileIndex: number, hunkIndex: number, lineIndex: number, extend: boolean) => void)
      | undefined;
    selectionCount?: number;
    selectionStageLabel?: string;
    onStageSelection?: ((fileIndex: number, hunkIndex: number) => void) | undefined;
    onDiscardSelection?: ((fileIndex: number, hunkIndex: number) => void) | undefined;
    onExplainHunk?: ((fileIndex: number, hunkIndex: number) => void) | undefined;
    actionBusy?: boolean;
    activeLine?: boolean;
    onStageAllHunks?: ((fileIndex: number) => void) | undefined;
    stageAllLabel?: string;
    /** Compact line-number cell width (px); defaults to the widest cell. */
    lineNumberW?: number;
  } = $props();

  const signStyle = $derived(
    `width: ${SIGN_W}px; font-size: ${12 * textScale}px; line-height: ${20 * textScale}px;`,
  );
  const txtStyle = $derived(
    `padding-right: ${TEXT_PAD_R}px; font-size: ${12 * textScale}px; line-height: ${20 * textScale}px;`,
  );
  const noStyle = $derived(
    `min-width: ${lineNumberW}px; padding-right: ${LINE_NUMBER_PAD_R}px; font-size: ${11 * textScale}px; line-height: ${20 * textScale}px;`,
  );

  /**
   * Syntax tokens when Shiki has them cached (M11): replaces word-level
   * highlights for that line. Synchronous only — the render path never
   * awaits; DiffViewer schedules the background parse.
   */
  function syntax(line: DiffLine): TokenSpan[] | null {
    // Render-time dependency on the token revision: background parses only
    // land in the cache (non-reactive), so rows must be told to repaint.
    void syntaxRevision;
    if (filePath === null) return null;
    return cachedTokens(line.text, filePath, highlightLang ?? null);
  }

  /** Task 1.10: roving tab stop — only the active row's designated gutter. */
  function gutterTabIndex(designated: boolean): number {
    return designated && activeLine ? 0 : -1;
  }

  /** Focus ring for the active gutter even without a click handler (read-only viewers). */
  const activeFocusCls =
    "focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary";

  /** M12: gutter click → selection start/extend (rows carry their owner). */
  function gutter(fileIndex: number, hunkIndex: number, lineIndex: number, event: MouseEvent): void {
    if (!onGutterClick) return;
    onGutterClick(fileIndex, hunkIndex, lineIndex, event.shiftKey);
  }

  /** M12: membership check bound to this row's hunk. */
  function selectedInRow(lineIndex: number | null): boolean {
    if (lineIndex === null || !selectedAt) return false;
    if (row.kind !== "line" && row.kind !== "single" && row.kind !== "context" && row.kind !== "pair") return false;
    return selectedAt(row.fileIndex, row.hunkIndex, lineIndex);
  }

  /**
   * Find spans for one half of the row (pair rows address their halves;
   * whole-text rows use null). Undefined when nothing matches that half.
   */
  function findFor(side: "left" | "right" | null): readonly FindSpan[] | undefined {
    if (findSpans === undefined || findSpans.length === 0) return undefined;
    const hits = findSpans.filter((span) => span.side === side);
    return hits.length > 0 ? hits : undefined;
  }

  function isSpanActive(span: FindSpan): boolean {
    if (span.active) return true;
    return (
      activeFindMatch !== undefined &&
      activeFindMatch.side === span.side &&
      activeFindMatch.start === span.start &&
      activeFindMatch.end === span.end
    );
  }

  /**
   * Non-zero bitmask when wrap measurement is active. Pair rows encode which
   * halves are mounted so toggling left/right re-attaches the ResizeObserver
   * to the current `.txt` spans without allocating per render.
   */
  const measureMask = $derived(
    wrap
      ? row.kind === "pair"
        ? (row.left !== null ? 1 : 0) | (row.right !== null ? 2 : 0)
        : 1
      : 0,
  );

  /**
   * Wrap-height correction: the row root's height is forced inline (the
   * virtualizer's contract), so the natural height is the tallest `.txt`
   * span. Attached only while `wrap` is enabled so unwrapped diffs never
   * register ResizeObservers.
   */
  function measure(
    node: HTMLElement,
    mask: number,
  ): { update: (next: number) => void; destroy: () => void } {
    let current = mask;
    let stop: (() => void) | null = null;
    const report = (max: number): void => {
      if (!onMeasure || rowIndex === undefined) return;
      if (max > 0) onMeasure(rowIndex, max);
    };
    const attach = (): void => {
      if (stop) return;
      stop = observeRowMeasure(node, report);
    };
    const detach = (): void => {
      if (!stop) return;
      stop();
      stop = null;
    };
    if (current !== 0) attach();
    return {
      update(next: number) {
        if (next === current) return;
        current = next;
        detach();
        if (next !== 0) attach();
      },
      destroy: detach,
    };
  }

  /**
   * Line wash + stronger gutter tint for add/del rows, as Tailwind arbitrary
   * utilities targeting the row's/half's children (replaces the old
   * `.add > *` / `.add > .no` scoped selectors).
   */
  function washCls(kind: "add" | "del"): string {
    return kind === "add"
      ? "[&>*]:bg-[var(--diff-add-bg)] [&>.no]:bg-[var(--diff-add-gutter)]"
      : "[&>*]:bg-[var(--diff-del-bg)] [&>.no]:bg-[var(--diff-del-gutter)]";
  }

  /** M12 selected-line wash — overrides the add/del wash on every child. */
  function selCls(active: boolean): string {
    return active ? "[&>*]:bg-[var(--diff-sel-bg)]!" : "";
  }
  let mdCompare = $state<MdCompareComponent | null>(cachedMdCompare);
  $effect(() => {
    if (row.kind === "markdown-preview" && !mdCompare) {
      void loadMdCompare().then((c) => {
        mdCompare = c;
      });
    }
  });
  let htmlCompare = $state<HtmlCompareComponent | null>(cachedHtmlCompare);
  $effect(() => {
    if (row.kind === "html-preview" && !htmlCompare) {
      void loadHtmlCompare().then((c) => {
        htmlCompare = c;
      });
    }
  });
  let mediaCompare = $state<MediaCompareComponent | null>(cachedMediaCompare);
  $effect(() => {
    if (row.kind === "media" && !mediaCompare) {
      void loadMediaCompare().then((c) => {
        mediaCompare = c;
      });
    }
  });
</script>

<!-- Line text: find-match spans win over everything (they must stay
     visible under syntax tokens), then syntax tokens, then the word-level
     highlights (gated by the `wordHighlights` preference). Kept on one
     line: the cells are white-space:pre, so stray template whitespace
     would render as spaces. -->
{#snippet text(line: DiffLine, spans?: readonly FindSpan[])}
  {@const tokens = syntax(line)}
  {#if spans !== undefined && spans.length > 0}
    {#each spans as span, i}{#if i === 0 && span.start > 0}{line.text.slice(0, span.start)}{/if}{#if i > 0}{line.text.slice(spans[i - 1]?.end ?? 0, span.start)}{/if}<span class="hl rounded-[2px] {isSpanActive(span) ? "bg-[var(--diff-find-active-bg)]" : "bg-[var(--diff-find-bg)]"}">{line.text.slice(span.start, span.end)}</span>{#if i === spans.length - 1 && span.end < line.text.length}{line.text.slice(span.end)}{/if}{/each}
  {:else if tokens !== null}
    {#each tokens as token}{#if token.color}<span style:color={token.color}>{token.text}</span>{:else}{token.text}{/if}{/each}
  {:else if wordHighlights && line.highlights.length > 0}
    {#each applyHighlights(line.text, line.highlights) as seg}{#if seg.hl}<span class="hl rounded-[2px] bg-[var(--diff-hl-bg)]">{seg.text}</span>{:else}{seg.text}{/if}{/each}
  {:else}
    {line.text}
  {/if}
{/snippet}

{#if row.kind === "file-header"}
  {@const change = fileChangeKind(row.file)}
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div class="row file-header flex w-full box-border items-center gap-ui-4 border-y border-[var(--diff-divider)] bg-[var(--diff-file-bg)] py-0 pl-1 pr-3 shadow-[inset_3px_0_var(--diff-file-accent)]" style:height={`${rowHeight(row)}px`} oncontextmenu={(e) => onRowMenu?.(e, row)}>
    <button
      type="button"
      class="collapse grid h-[22px] w-[22px] shrink-0 cursor-pointer place-items-center rounded-[4px] border-0 bg-transparent p-0 text-[12px] text-muted-foreground hover:bg-accent focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-primary"
      aria-expanded={!row.collapsed}
      aria-label={row.collapsed ? `Expand ${row.file.path}` : `Collapse ${row.file.path}`}
      onclick={() => onToggleCollapse?.(row.file.path)}
    ><span class="chev" aria-hidden="true">{row.collapsed ? "▸" : "▾"}</span></button>
    <Hint label={fileKindLabel(change)}>
      {#snippet child({ props })}
        <span
          {...props}
          tabindex="-1"
          class={`fkind fk-${change} inline-flex h-[1.05rem] w-[1.05rem] shrink-0 items-center justify-center rounded-[3px] font-mono text-ui-micro leading-none font-bold ${
            change === "added"
              ? "text-[var(--app-added)] bg-[var(--app-added-bg)]"
              : change === "deleted" || change === "conflicted"
                ? "text-[var(--app-deleted)] bg-[var(--app-deleted-bg)]"
                : change === "renamed" || change === "copied"
                  ? "text-[var(--app-renamed)] bg-[var(--app-renamed-bg)]"
                  : change === "untracked"
                    ? "text-muted-foreground bg-muted"
                    : "text-[var(--app-modified)] bg-[var(--app-modified-bg)]"
          }`}
          aria-label={fileKindLabel(change)}
        >{fileKindLetter(change)}</span>
      {/snippet}
    </Hint>
    <Hint label={row.file.path}>
      {#snippet child({ props })}
        <span
          {...props}
          tabindex="-1"
          class="path min-w-0 flex-1 overflow-hidden text-ellipsis whitespace-nowrap font-mono text-ui-base font-semibold"
        >
          {#if row.file.old_path && row.file.old_path !== row.file.path}
            <span class="old-path text-muted-foreground">{row.file.old_path}</span><span class="arrow text-muted-foreground" aria-hidden="true"> → </span>{row.file.path}
          {:else}{row.file.path}{/if}
        </span>
      {/snippet}
    </Hint>
    {#if row.file.is_image}<span class="chip shrink-0 rounded-full border border-border px-2 text-ui-micro leading-[1.4] uppercase tracking-[0.04em] text-muted-foreground">image</span>{/if}
    {#if row.file.binary}<span class="chip shrink-0 rounded-full border border-border px-2 text-ui-micro leading-[1.4] uppercase tracking-[0.04em] text-muted-foreground">binary</span>{/if}
    {#if !row.file.binary && !row.file.is_image && isMarkdownPath(row.file.path) && onLoadText}
      <div class="inline-flex shrink-0 overflow-hidden rounded border border-border bg-background text-ui-micro" role="group" aria-label={`Diff view for ${row.file.path}`}>
        <button
          type="button"
          class={`cursor-pointer border-0 px-2 py-0.5 leading-[1.3] transition-colors ${!markdownPreview ? "bg-accent font-medium text-foreground" : "bg-transparent text-muted-foreground hover:text-foreground"}`}
          aria-pressed={!markdownPreview}
          onclick={() => { if (markdownPreview) onToggleMarkdownPreview?.(row.file.path); }}
        >Source</button>
        <button
          type="button"
          class={`cursor-pointer border-0 border-l border-l-border px-2 py-0.5 leading-[1.3] transition-colors ${markdownPreview ? "bg-accent font-medium text-foreground" : "bg-transparent text-muted-foreground hover:text-foreground"}`}
          aria-pressed={markdownPreview}
          onclick={() => { if (!markdownPreview) onToggleMarkdownPreview?.(row.file.path); }}
        >Preview</button>
      </div>
    {/if}
    {#if !row.file.binary && !row.file.is_image && isHtmlPath(row.file.path) && onLoadText}
      {@const maxSize = Math.max(row.file.old_size ?? 0, row.file.new_size ?? 0)}
      {@const htmlOverCap = maxSize > MAX_RENDERED_DIFF_BYTES}
      <div class="inline-flex shrink-0 overflow-hidden rounded border border-border bg-background text-ui-micro" role="group" aria-label={`Diff view for ${row.file.path}`}>
        <button
          type="button"
          class={`cursor-pointer border-0 px-2 py-0.5 leading-[1.3] transition-colors ${!htmlPreview ? "bg-accent font-medium text-foreground" : "bg-transparent text-muted-foreground hover:text-foreground"}`}
          aria-pressed={!htmlPreview}
          onclick={() => { if (htmlPreview) onToggleHtmlPreview?.(row.file.path); }}
        >Source</button>
        <button
          type="button"
          disabled={htmlOverCap}
          title={htmlOverCap ? "File is too large for rendered preview (> 512 KiB)" : undefined}
          class={`border-0 border-l border-l-border px-2 py-0.5 leading-[1.3] transition-colors ${htmlOverCap ? "cursor-not-allowed text-muted-foreground opacity-50" : "cursor-pointer"} ${htmlPreview ? "bg-accent font-medium text-foreground" : "bg-transparent text-muted-foreground hover:text-foreground"}`}
          aria-pressed={htmlPreview}
          onclick={() => { if (!htmlPreview) onToggleHtmlPreview?.(row.file.path); }}
        >Rendered</button>
      </div>
    {/if}
    {#if onStageAllHunks && row.file.hunks.length > 0}
      <button
        type="button"
        class="stage-all-hunks shrink-0 cursor-pointer rounded-lg border border-border bg-background px-2 py-px font-sans text-ui-meta text-foreground disabled:cursor-not-allowed disabled:opacity-50"
        disabled={actionBusy}
        aria-label={`${stageAllLabel} in ${row.file.path}`}
        onclick={() => onStageAllHunks?.(row.fileIndex)}
      >{stageAllLabel}</button>
    {/if}
    <span class="counts flex shrink-0 gap-ui-3 font-mono text-ui-micro tabular-nums">
      <span class="adds rounded-[3px] px-1 text-[var(--app-added)] bg-[var(--app-added-bg)]">+{row.file.additions}</span>
      <span class="dels rounded-[3px] px-1 text-[var(--app-deleted)] bg-[var(--app-deleted-bg)]">−{row.file.deletions}</span>
    </span>
  </div>

{:else if row.kind === "hunk-header"}
  <!-- Hunk headers are deliberate keyboard focus stops (spec'd a11y):
       tabbing through a diff lands on each hunk boundary. -->
  <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
  <div
    class="row hunk-header group/hh flex w-full box-border items-center gap-2 border-b border-[var(--diff-divider)] bg-[var(--diff-hunk-bg)] px-3 shadow-[inset_2px_0_var(--diff-hunk-accent)] focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
    class:has-selection={selectionCount > 0}
    data-row-index={rowIndex}
    style:height={`${rowHeight(row)}px`}
    oncontextmenu={(e) => onRowMenu?.(e, row)}
    tabindex="0"
    role="heading"
    aria-level="3"
    aria-label={`Hunk: old lines ${row.oldStart} to ${row.oldStart + row.oldCount - 1}, new lines ${row.newStart} to ${row.newStart + row.newCount - 1}`}
  >
    <span class="hh overflow-hidden text-ellipsis whitespace-nowrap font-mono text-[11px] leading-[20px] font-medium text-muted-foreground [tab-size:8] group-hover/hh:text-foreground">@@ -{row.oldStart},{row.oldCount} +{row.newStart},{row.newCount} @@</span>
    {#if selectionCount > 0}
      <span class="sel-count shrink-0 whitespace-nowrap text-ui-micro tabular-nums text-primary-ink" aria-live="polite">{selectionCount} selected</span>
    {/if}
    <span class="hunk-actions ml-auto shrink-0 items-center gap-1 {selectionCount > 0 ? "inline-flex" : "hidden"} group-hover/hh:inline-flex group-focus-within/hh:inline-flex group-focus-visible/hh:inline-flex">
      {#if selectionCount > 0 && onStageSelection}
        <button
          type="button"
          class="sel cursor-pointer rounded-lg border border-primary bg-background px-2 py-px font-sans text-ui-meta font-semibold text-primary-ink disabled:cursor-not-allowed disabled:opacity-50"
          disabled={actionBusy}
          aria-keyshortcuts="S"
          onclick={(e) => {
            e.stopPropagation();
            onStageSelection?.(row.fileIndex, row.hunkIndex);
          }}
        >{selectionStageLabel}</button>
      {/if}
      {#if selectionCount > 0 && onDiscardSelection}
        <button
          type="button"
          class="sel discard cursor-pointer rounded-lg border border-primary bg-background px-2 py-px font-sans text-ui-meta font-semibold text-destructive disabled:cursor-not-allowed disabled:opacity-50"
          disabled={actionBusy}
          onclick={(e) => {
            e.stopPropagation();
            onDiscardSelection?.(row.fileIndex, row.hunkIndex);
          }}
        >Discard selected</button>
      {/if}
      {#if onStageHunk}
        <button
          type="button"
          class="cursor-pointer rounded-lg border border-border bg-background px-2 py-px font-sans text-ui-meta text-foreground disabled:cursor-not-allowed disabled:opacity-50"
          disabled={actionBusy}
          aria-keyshortcuts="S"
          onclick={() => onStageHunk?.(row.fileIndex, row.hunkIndex)}
        >{stageLabel}</button>
      {/if}
      {#if onDiscardHunk}
        <button
          type="button"
          class="discard cursor-pointer rounded-lg border border-border bg-background px-2 py-px font-sans text-ui-meta text-destructive disabled:cursor-not-allowed disabled:opacity-50"
          disabled={actionBusy}
          onclick={() => onDiscardHunk?.(row.fileIndex, row.hunkIndex)}
        >Discard hunk</button>
      {/if}
      {#if onExplainHunk}
        <Hint label="Explain this change with AI">
          {#snippet child({ props })}
            <button
              {...props}
              type="button"
              class="explain cursor-pointer rounded-lg border border-border bg-background px-2 py-px font-sans text-ui-meta text-[var(--app-renamed)]"
              onclick={(e) => {
                e.stopPropagation();
                onExplainHunk?.(row.fileIndex, row.hunkIndex);
              }}
            >Explain</button>
          {/snippet}
        </Hint>
      {/if}
    </span>
  </div>

{:else if row.kind === "context"}
  {@const sel = selectedInRow(row.lineIndex)}
  {@const ctxFind = findFor(null)}
  <!-- Context renders the line in BOTH halves (like GitHub/VS Code split):
       each side clips at the divider, so text never crosses into the other
       section. The empty sign spacer keeps text columns aligned with the
       pair rows directly above/below. `data-row-index` addresses the row
       for the viewer's split-selection highlights. -->
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div
    class="row line context flex w-full box-border"
    data-row-index={rowIndex}
    style:height={`${heightPx ?? rowHeight(row, textScale)}px`}
    use:measure={measureMask}
    oncontextmenu={(e) => onRowMenu?.(e, row)}
  >
    <div
      class="half flex min-w-0 flex-[1_1_50%] {selCls(sel)}"
      class:selected={sel}
    >
      <button
        type="button"
        style={noStyle} class="no m-0 shrink-0 select-none overflow-hidden border-0 bg-transparent p-0 text-right font-mono text-[11px] leading-[20px] text-clip whitespace-pre [tab-size:8] text-muted-foreground {onGutterClick !== undefined
          ? "click cursor-pointer hover:text-foreground hover:underline focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
          : ""} {activeLine ? activeFocusCls : ""}"
        tabindex={gutterTabIndex(false)}
        data-gutter-side="old"
        aria-label="Select line {row.line.old_no ?? ""}"
        onclick={(e) => {
          e.stopPropagation();
          gutter(row.fileIndex, row.hunkIndex, row.lineIndex, e);
        }}
      >{row.line.old_no ?? ""}</button>
      <span style={signStyle} class="sign shrink-0 select-none text-center font-mono text-[12px] leading-[20px] whitespace-pre [tab-size:8]" aria-hidden="true"></span>
      <span style={txtStyle} class="txt min-w-0 flex-1 overflow-hidden font-mono text-[12px] leading-[20px] [tab-size:8] {wrap ? "whitespace-pre-wrap break-words" : "whitespace-pre"}" class:wrap={wrap}>{@render text(row.line, ctxFind)}</span>
    </div>
    <div
      class="half right flex min-w-0 flex-[1_1_50%] border-l border-[var(--diff-divider)] {selCls(sel)}"
      class:selected={sel}
    >
      <button
        type="button"
        style={noStyle} class="no m-0 shrink-0 select-none overflow-hidden border-0 bg-transparent p-0 text-right font-mono text-[11px] leading-[20px] text-clip whitespace-pre [tab-size:8] text-muted-foreground {onGutterClick !== undefined
          ? "click cursor-pointer hover:text-foreground hover:underline focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
          : ""} {activeLine ? activeFocusCls : ""}"
        tabindex={gutterTabIndex(true)}
        data-gutter-side="new"
        aria-label="Select line {row.line.new_no ?? ""}"
        onclick={(e) => {
          e.stopPropagation();
          gutter(row.fileIndex, row.hunkIndex, row.lineIndex, e);
        }}
      >{row.line.new_no ?? ""}</button>
      <span style={signStyle} class="sign shrink-0 select-none text-center font-mono text-[12px] leading-[20px] whitespace-pre [tab-size:8]" aria-hidden="true"></span>
      <span style={txtStyle} class="txt min-w-0 flex-1 overflow-hidden font-mono text-[12px] leading-[20px] [tab-size:8] {wrap ? "whitespace-pre-wrap break-words" : "whitespace-pre"}" class:wrap={wrap}>{@render text(row.line, ctxFind)}</span>
    </div>
  </div>

{:else if row.kind === "pair"}
  {@const leftSel = row.left !== null && selectedInRow(row.leftIndex)}
  {@const rightSel = row.right !== null && selectedInRow(row.rightIndex)}
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div
    class="row line pair flex w-full box-border"
    data-row-index={rowIndex}
    style:height={`${heightPx ?? rowHeight(row, textScale)}px`}
    use:measure={measureMask}
    oncontextmenu={(e) => onRowMenu?.(e, row)}
  >
    <div
      class="half flex min-w-0 flex-[1_1_50%] {row.left
        ? `del ${washCls("del")} ${selCls(leftSel)}`
        : "filler bg-[var(--diff-empty-bg)]"}"
      class:selected={leftSel}
    >
      {#if row.left}
        <button
          type="button"
          style={noStyle} class="no m-0 shrink-0 select-none overflow-hidden border-0 bg-transparent p-0 text-right font-mono text-[11px] leading-[20px] text-clip whitespace-pre [tab-size:8] text-muted-foreground {onGutterClick !== undefined
            ? "click cursor-pointer hover:text-foreground hover:underline focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
            : ""} {activeLine ? activeFocusCls : ""}"
          tabindex={gutterTabIndex(row.right === null)}
          data-gutter-side="old"
          aria-label="Select line {row.left.old_no ?? ""}"
          onclick={(e) => {
            e.stopPropagation();
            gutter(row.fileIndex, row.hunkIndex, row.leftIndex ?? -1, e);
          }}
        >{row.left.old_no ?? ""}</button>
        <span style={signStyle} class="sign del shrink-0 select-none text-center font-mono text-[12px] leading-[20px] font-bold whitespace-pre [tab-size:8] text-[var(--app-deleted)]" aria-hidden="true">−</span>
        <span style={txtStyle} class="txt min-w-0 flex-1 overflow-hidden font-mono text-[12px] leading-[20px] [tab-size:8] {wrap ? "whitespace-pre-wrap break-words" : "whitespace-pre"}" class:wrap={wrap}>{@render text(row.left, findFor("left"))}</span>
      {/if}
    </div>
    <div
      class="half right flex min-w-0 flex-[1_1_50%] border-l border-[var(--diff-divider)] {row.right
        ? `add ${washCls("add")} ${selCls(rightSel)}`
        : "filler bg-[var(--diff-empty-bg)]"}"
      class:selected={rightSel}
    >
      {#if row.right}
        <button
          type="button"
          style={noStyle} class="no m-0 shrink-0 select-none overflow-hidden border-0 bg-transparent p-0 text-right font-mono text-[11px] leading-[20px] text-clip whitespace-pre [tab-size:8] text-muted-foreground {onGutterClick !== undefined
            ? "click cursor-pointer hover:text-foreground hover:underline focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
            : ""} {activeLine ? activeFocusCls : ""}"
          tabindex={gutterTabIndex(true)}
          data-gutter-side="new"
          aria-label="Select line {row.right.new_no ?? ""}"
          onclick={(e) => {
            e.stopPropagation();
            gutter(row.fileIndex, row.hunkIndex, row.rightIndex ?? -1, e);
          }}
        >{row.right.new_no ?? ""}</button>
        <span style={signStyle} class="sign add shrink-0 select-none text-center font-mono text-[12px] leading-[20px] font-bold whitespace-pre [tab-size:8] text-[var(--app-added)]" aria-hidden="true">+</span>
        <span style={txtStyle} class="txt min-w-0 flex-1 overflow-hidden font-mono text-[12px] leading-[20px] [tab-size:8] {wrap ? "whitespace-pre-wrap break-words" : "whitespace-pre"}" class:wrap={wrap}>{@render text(row.right, findFor("right"))}</span>
      {/if}
    </div>
  </div>

{:else if row.kind === "single"}
  {@const isAdd = row.line.origin === "+"}
  {@const isDel = row.line.origin === "-"}
  {@const lineNo = row.side === "old" ? row.line.old_no : row.line.new_no}
  {@const sel = selectedInRow(row.lineIndex)}
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div
    class="row line single{isAdd ? " add" : isDel ? " del" : ""} flex w-full box-border {isAdd || isDel ? washCls(isAdd ? "add" : "del") : ""} {selCls(sel)}"
    class:selected={sel}
    data-row-index={rowIndex}
    style:height={`${heightPx ?? rowHeight(row, textScale)}px`}
    use:measure={measureMask}
    oncontextmenu={(e) => onRowMenu?.(e, row)}
  >
    <button
      type="button"
      style={noStyle} class="no m-0 shrink-0 select-none overflow-hidden border-0 bg-transparent p-0 text-right font-mono text-[11px] leading-[20px] text-clip whitespace-pre [tab-size:8] text-muted-foreground {onGutterClick !== undefined
        ? "click cursor-pointer hover:text-foreground hover:underline focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
        : ""} {activeLine ? activeFocusCls : ""}"
      tabindex={gutterTabIndex(true)}
      data-gutter-side={row.side}
      aria-label="Select line {lineNo ?? ""}"
      onclick={(e) => {
        e.stopPropagation();
        gutter(row.fileIndex, row.hunkIndex, row.lineIndex, e);
      }}
    >{lineNo ?? ""}</button>
    <span style={signStyle} class="sign{isAdd ? " add" : isDel ? " del" : ""} shrink-0 select-none text-center font-mono text-[12px] leading-[20px] whitespace-pre [tab-size:8] {isAdd ? "font-bold text-[var(--app-added)]" : isDel ? "font-bold text-[var(--app-deleted)]" : ""}" aria-hidden="true">{row.line.origin.trim()}</span>
    <span style={txtStyle} class="txt min-w-0 flex-1 overflow-hidden font-mono text-[12px] leading-[20px] [tab-size:8] {wrap ? "whitespace-pre-wrap break-words" : "whitespace-pre"}" class:wrap={wrap}>{@render text(row.line, findFor(null))}</span>
  </div>

{:else if row.kind === "line"}
  {@const isAdd = row.line.origin === "+"}
  {@const isDel = row.line.origin === "-"}
  {@const sel = selectedInRow(row.lineIndex)}
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div
    class="row line single{isAdd ? " add" : isDel ? " del" : ""} flex w-full box-border {isAdd || isDel ? washCls(isAdd ? "add" : "del") : ""} {selCls(sel)}"
    class:selected={sel}
    data-row-index={rowIndex}
    style:height={`${heightPx ?? rowHeight(row, textScale)}px`}
    use:measure={measureMask}
    oncontextmenu={(e) => onRowMenu?.(e, row)}
  >
    <button
      type="button"
      style={noStyle} class="no m-0 shrink-0 select-none overflow-hidden border-0 bg-transparent p-0 text-right font-mono text-[11px] leading-[20px] text-clip whitespace-pre [tab-size:8] text-muted-foreground {onGutterClick !== undefined
        ? "click cursor-pointer hover:text-foreground hover:underline focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
        : ""} {activeLine ? activeFocusCls : ""}"
      tabindex={gutterTabIndex(false)}
      data-gutter-side="old"
      aria-label="Select line {row.line.old_no ?? ""}"
      onclick={(e) => {
        e.stopPropagation();
        gutter(row.fileIndex, row.hunkIndex, row.lineIndex, e);
      }}
    >{row.line.old_no ?? ""}</button>
    <button
      type="button"
      style={noStyle} class="no m-0 shrink-0 select-none overflow-hidden border-0 bg-transparent p-0 text-right font-mono text-[11px] leading-[20px] text-clip whitespace-pre [tab-size:8] text-muted-foreground {onGutterClick !== undefined
        ? "click cursor-pointer hover:text-foreground hover:underline focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
        : ""} {activeLine ? activeFocusCls : ""}"
      tabindex={gutterTabIndex(true)}
      data-gutter-side="new"
      aria-label="Select line {row.line.new_no ?? ""}"
      onclick={(e) => {
        e.stopPropagation();
        gutter(row.fileIndex, row.hunkIndex, row.lineIndex, e);
      }}
    >{row.line.new_no ?? ""}</button>
    <span style={signStyle} class="sign{isAdd ? " add" : isDel ? " del" : ""} shrink-0 select-none text-center font-mono text-[12px] leading-[20px] whitespace-pre [tab-size:8] {isAdd ? "font-bold text-[var(--app-added)]" : isDel ? "font-bold text-[var(--app-deleted)]" : ""}" aria-hidden="true">{row.line.origin.trim()}</span>
    <span style={txtStyle} class="txt min-w-0 flex-1 overflow-hidden font-mono text-[12px] leading-[20px] [tab-size:8] {wrap ? "whitespace-pre-wrap break-words" : "whitespace-pre"}" class:wrap={wrap}>{@render text(row.line, findFor(null))}</span>
  </div>

{:else if row.kind === "binary"}
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div class="row binary flex w-full box-border items-center justify-center" style:height={`${rowHeight(row)}px`} oncontextmenu={(e) => onRowMenu?.(e, row)}>
    <span class="binary-note text-ui-base text-muted-foreground">Binary file — changes not shown</span>
  </div>

{:else if row.kind === "media"}
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div class="row media block w-full" style:height={`${rowHeight(row)}px`} oncontextmenu={(e) => onRowMenu?.(e, row)}>
    {#if sources && mediaCompare}
      {@const MediaCmp = mediaCompare}
      <MediaCmp
        file={row.file}
        {sources}
        onOpenWithSystemApp={(side) => onOpenWithSystemApp?.(row.file, side) ?? null}
      />
    {:else}
      <div class="px-4 py-4 text-ui-meta text-muted-foreground">Loading preview…</div>
    {/if}
  </div>

{:else if row.kind === "change-note"}
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div class="row change-note block w-full border-b border-[var(--diff-divider)]" style:height={`${rowHeight(row)}px`} oncontextmenu={(e) => onRowMenu?.(e, row)}>
    <ChangeNote file={row.file} />
  </div>

{:else if row.kind === "image"}
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div class="row image block w-full" style:height={`${rowHeight(row)}px`} oncontextmenu={(e) => onRowMenu?.(e, row)}>
    <ImageCompare file={row.file} {onLoadImage} />
  </div>

{:else if row.kind === "markdown-preview"}
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div class="row markdown-preview block w-full" oncontextmenu={(e) => onRowMenu?.(e, row)}>
    {#if mdCompare}
      {@const MdCompare = mdCompare}
      <MdCompare
        file={row.file}
        mode={row.mode}
        {onLoadText}
        {onLoadImageBytes}
        onSwitchToSource={() => onToggleMarkdownPreview?.(row.file.path)}
        onMeasure={(h) => {
          onMeasurePreview?.(row.file.path, row.mode, h);
        }}
      />
    {:else}
      <div class="px-4 py-4 text-ui-meta text-muted-foreground">Loading markdown preview…</div>
    {/if}
  </div>

{:else if row.kind === "html-preview"}
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div class="row html-preview block w-full" oncontextmenu={(e) => onRowMenu?.(e, row)}>
    {#if htmlCompare}
      {@const HtmlCompare = htmlCompare}
      <HtmlCompare
        file={row.file}
        mode={row.mode}
        {onLoadText}
        onSwitchToSource={() => onToggleHtmlPreview?.(row.file.path)}
        onMeasure={(h) => {
          onMeasurePreview?.(row.file.path, row.mode, h);
        }}
      />
    {:else}
      <div class="px-4 py-4 text-ui-meta text-muted-foreground">Loading HTML preview…</div>
    {/if}
  </div>
{/if}
