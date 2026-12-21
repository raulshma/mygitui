<!--
  MarkdownDiffCompare — rendered markdown diff block inside DiffViewer when a
  markdown file's header toggle is switched to Preview.

  Follows DiffViewer's Split / Unified mode:
  - Unified: inline rich diff (word-level <del>/<ins> inside modified prose
    blocks; stacked before/after for fences, tables, and structural changes).
  - Split: block-aligned side-by-side rendered pairs (Old left, New right).

  Distant unchanged sections collapse with a click-to-expand bar. The
  markdown-it + DOMPurify model loads lazily so non-markdown diffs pay zero
  bundle cost.
-->
<script module lang="ts">
  import type { FileDiff as FileDiffType } from "$lib/ipc/types";
  import type { LoadTextFn as LoadTextFnType } from "./markdownPath";
  import type { MarkdownDiffResult as MdDiffResultType } from "./markdownDiffModel";

  interface CachedMdDiff {
    loader: LoadTextFnType;
    diff: MdDiffResultType;
    expandedIds: Set<number>;
    expandAll: boolean;
  }

  /** Keyed by FileDiff identity so re-streams invalidate automatically. */
  const mdDiffCache = new WeakMap<FileDiffType, CachedMdDiff>();
</script>

<script lang="ts">
  import { openUrl } from "@tauri-apps/plugin-opener";
  import type { FileDiff } from "$lib/ipc/types";
  import { describeError } from "$lib/errors";
  import { Spinner } from "$lib/components/ui/spinner/index.js";
  import { Button } from "$lib/components/ui/button/index.js";
  import { fileChangeKind, type DiffMode } from "./rowModel";
  import type { LoadImageBytesFn, LoadTextFn } from "./markdownPath";
  import { rewriteMarkdownImages } from "$lib/preview/markdownImages";
  import type { MarkdownDiffResult } from "./markdownDiffModel";
  import type { MdFence } from "$lib/components/files/markdownModel";

  let {
    file,
    mode,
    onLoadText = undefined,
    onLoadImageBytes = undefined,
    onSwitchToSource = undefined,
    onMeasure = undefined,
  }: {
    file: FileDiff;
    mode: DiffMode;
    onLoadText?: LoadTextFn;
    /** Side-relative image bytes (ADR 0020); absent = images stay authored. */
    onLoadImageBytes?: LoadImageBytesFn;
    onSwitchToSource?: () => void;
    onMeasure?: (heightPx: number) => void;
  } = $props();

  let rootEl = $state<HTMLDivElement>();
  let loading = $state(true);
  let error = $state<string | null>(null);
  let diff = $state<MarkdownDiffResult | null>(null);
  let expandedIds = $state<Set<number>>(new Set());
  let expandAll = $state(false);
  let generation = 0;

  const hasCollapsed = $derived(
    diff ? diff.unified.some((i) => i.kind === "collapsed") : false,
  );

  // Measure height whenever DOM updates (load, expand, mode change, resize).
  // Skip while loading so the spinner's tiny height never shrinks the row.
  $effect(() => {
    const el = rootEl;
    if (!el || !onMeasure || loading || !diff) return;
    const report = () => {
      const h = el.offsetHeight;
      if (h > 0) onMeasure(Math.ceil(h / 20) * 20);
    };
    report();
    if (typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver(report);
    ro.observe(el);
    return () => ro.disconnect();
  });

  // Load old/new text and build the markdown diff lazily.
  $effect(() => {
    const currentFile = file;
    const loader = onLoadText;
    const gen = ++generation;

    if (!loader) {
      loading = false;
      diff = null;
      error = "Markdown preview is unavailable for this diff surface.";
      return;
    }

    const cached = mdDiffCache.get(currentFile);
    if (cached && cached.loader === loader) {
      diff = cached.diff;
      expandedIds = new Set(cached.expandedIds);
      expandAll = cached.expandAll;
      error = null;
      loading = false;
      return;
    }

    loading = true;
    error = null;
    diff = null;
    expandedIds = new Set();
    expandAll = false;

    const kind = fileChangeKind(currentFile);
    const oldPath = currentFile.old_path ?? currentFile.path;

    Promise.all([
      kind === "added" || kind === "untracked"
        ? Promise.resolve("")
        : loader(oldPath, true),
      kind === "deleted" ? Promise.resolve("") : loader(currentFile.path, false),
      import("./markdownDiffModel"),
    ])
      .then(([oldText, newText, mod]) => {
        if (gen !== generation) return;
        const result = mod.buildMarkdownDiff(oldText ?? "", newText ?? "");
        mdDiffCache.set(currentFile, {
          loader,
          diff: result,
          expandedIds: new Set(),
          expandAll: false,
        });
        diff = result;
        loading = false;
      })
      .catch((err: unknown) => {
        if (gen !== generation) return;
        error = describeError(err);
        loading = false;
      });
  });

  // Highlight fenced code blocks asynchronously after render.
  $effect(() => {
    const currentDiff = diff;
    const el = rootEl;
    // Re-run when expanded sections reveal hidden fences.
    void expandedIds;
    void expandAll;
    void mode;
    if (!currentDiff || currentDiff.fences.length === 0 || !el) return;

    let cancelled = false;
    const fences: MdFence[] = currentDiff.fences;

    import("$lib/components/files/markdownModel").then(
      async ({ getCachedFenceHighlight, highlightFence }) => {
        if (cancelled) return;
        for (const fence of fences) {
          if (cancelled) return;
          if (!fence.lang) continue;
          const target = el.querySelector<HTMLElement>(
            `pre[data-fence-id="${fence.id}"] > code`,
          );
          if (!target || target.dataset.highlighted === "1") continue;
          let html = getCachedFenceHighlight(fence.lang, fence.code);
          if (html === undefined) {
            html = await highlightFence(fence.lang, fence.code);
          }
          if (cancelled) return;
          if (html !== null) {
            target.innerHTML = html;
          }
          target.dataset.highlighted = "1";
        }
      },
    );

    return () => {
      cancelled = true;
    };
  });

  // Side-relative images (ADR 0020): after each render (or expand),
  // resolve `<img>` sources through the side's loader — split panes per
  // side (`data-md-side`), unified against the new side with an old-side
  // fallback for deleted-only images. Blob URLs revoke on re-run/unmount.
  $effect(() => {
    void diff;
    void expandedIds;
    void expandAll;
    void mode;
    const el = rootEl;
    const load = onLoadImageBytes;
    const currentFile = file;
    if (!el || !diff || !load) return;
    let alive = true;
    const revokes: Array<() => void> = [];
    void (async () => {
      if (mode === "split") {
        for (const side of ["old", "new"] as const) {
          const base =
            side === "old" ? (currentFile.old_path ?? currentFile.path) : currentFile.path;
          for (const cell of el.querySelectorAll(`[data-md-side="${side}"]`)) {
            revokes.push(
              await rewriteMarkdownImages(cell, base, (rel) =>
                load(rel, side === "old"),
              ),
            );
            if (!alive) break;
          }
          if (!alive) break;
        }
      } else {
        revokes.push(
          await rewriteMarkdownImages(el, currentFile.path, async (rel) =>
            (await load(rel, false)) ?? (await load(rel, true)),
          ),
        );
      }
      if (!alive) for (const revoke of revokes) revoke();
    })();
    return () => {
      alive = false;
      for (const revoke of revokes) revoke();
    };
  });

  function isExpanded(id: number): boolean {
    return expandAll || expandedIds.has(id);
  }

  function toggleCollapsed(id: number): void {
    const next = new Set(expandedIds);
    if (next.has(id)) next.delete(id);
    else next.add(id);
    expandedIds = next;
    const cached = mdDiffCache.get(file);
    if (cached) cached.expandedIds = next;
  }

  function toggleExpandAll(): void {
    expandAll = !expandAll;
    const cached = mdDiffCache.get(file);
    if (cached) cached.expandAll = expandAll;
  }

  function onContentClick(event: MouseEvent): void {
    const target = event.target as HTMLElement | null;
    const anchor = target?.closest("a");
    if (!anchor) return;
    const href = anchor.getAttribute("href");
    if (!href) return;
    event.preventDefault();
    if (/^https?:\/\//i.test(href)) {
      void openUrl(href);
    }
  }
</script>

<!-- svelte-ignore a11y_click_events_have_key_events -->
<!-- svelte-ignore a11y_no_static_element_interactions -->
<div
  class="md-diff w-full border-b border-[var(--diff-divider)] bg-background text-foreground"
  bind:this={rootEl}
  onclick={onContentClick}
>
  {#if loading}
    <div class="flex items-center gap-2 px-4 py-6 text-ui-meta text-muted-foreground">
      <Spinner class="size-4" />
      <span>Rendering markdown diff…</span>
    </div>
  {:else if error}
    <div class="flex items-center justify-between gap-3 bg-muted/40 px-4 py-3 text-ui-meta text-muted-foreground">
      <span>{error}</span>
      {#if onSwitchToSource}
        <Button variant="outline" size="sm" class="h-6 px-2 text-ui-micro" onclick={onSwitchToSource}>
          Show source diff
        </Button>
      {/if}
    </div>
  {:else if diff}
    <div class="flex items-center justify-between gap-2 border-b border-[var(--diff-divider)] bg-muted/30 px-4 py-1 text-ui-micro text-muted-foreground">
      <div class="flex items-center gap-2 font-mono">
        {#if !diff.hasChanges}
          <span>No rendered changes</span>
        {:else}
          {#if diff.stats.added > 0}
            <span class="rounded px-1 text-[var(--app-added)] bg-[var(--app-added-bg)]">+{diff.stats.added} block{diff.stats.added === 1 ? "" : "s"}</span>
          {/if}
          {#if diff.stats.deleted > 0}
            <span class="rounded px-1 text-[var(--app-deleted)] bg-[var(--app-deleted-bg)]">−{diff.stats.deleted} block{diff.stats.deleted === 1 ? "" : "s"}</span>
          {/if}
          {#if diff.stats.modified > 0}
            <span class="rounded px-1 text-[var(--app-modified)] bg-[var(--app-modified-bg)]">~{diff.stats.modified} modified</span>
          {/if}
        {/if}
      </div>
      {#if hasCollapsed}
        <button
          type="button"
          class="cursor-pointer rounded border border-border bg-background px-2 py-0.5 text-ui-micro text-foreground hover:bg-accent"
          onclick={toggleExpandAll}
        >
          {expandAll ? "Collapse unchanged" : "Expand all unchanged"}
        </button>
      {/if}
    </div>

    {#if mode === "unified"}
      <div class="md mx-auto max-w-[54rem] px-6 py-4 text-sm leading-[1.65] [overflow-wrap:break-word]">
        {#each diff.unified as item, idx (idx)}
          {#if item.kind === "collapsed"}
            {#if isExpanded(item.id)}
              <div class="md-diff-block md-diff-equal">{@html item.html}</div>
            {:else}
              <button
                type="button"
                class="my-2 flex w-full cursor-pointer items-center justify-center gap-2 rounded border border-dashed border-border bg-muted/30 px-3 py-1.5 text-ui-micro text-muted-foreground hover:bg-muted/60 hover:text-foreground"
                onclick={() => toggleCollapsed(item.id)}
              >
                <span>⋯ {item.count} unchanged block{item.count === 1 ? "" : "s"} — Click to expand</span>
              </button>
            {/if}
          {:else}
            <div class={`md-diff-block md-diff-${item.status}`}>
              {@html item.html}
            </div>
          {/if}
        {/each}
      </div>
    {:else}
      <div class="md-diff-split grid grid-cols-2">
        <div class="border-r border-[var(--diff-divider)] bg-muted/20 px-4 py-1 text-ui-micro font-semibold uppercase tracking-wider text-muted-foreground">Old</div>
        <div class="bg-muted/20 px-4 py-1 text-ui-micro font-semibold uppercase tracking-wider text-muted-foreground">New</div>
        {#each diff.split as item, idx (idx)}
          {#if item.kind === "collapsed"}
            {#if isExpanded(item.id)}
              <div class="md col-span-2 border-t border-[var(--diff-divider)] px-5 py-2 text-sm leading-[1.65] [overflow-wrap:break-word]">
                {@html item.html}
              </div>
            {:else}
              <div class="col-span-2 border-t border-[var(--diff-divider)] px-4 py-1.5">
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center justify-center rounded border border-dashed border-border bg-muted/30 px-3 py-1 text-ui-micro text-muted-foreground hover:bg-muted/60 hover:text-foreground"
                  onclick={() => toggleCollapsed(item.id)}
                >
                  <span>⋯ {item.count} unchanged block{item.count === 1 ? "" : "s"} — Click to expand</span>
                </button>
              </div>
            {/if}
          {:else}
            <div
              data-md-side="old"
              class={`md border-t border-r border-[var(--diff-divider)] px-5 py-2 text-sm leading-[1.65] [overflow-wrap:break-word] ${
                item.leftHtml === null
                  ? "bg-muted/25"
                  : item.status === "deleted" || item.status === "modified"
                    ? "md-diff-cell-del"
                    : ""
              }`}
            >
              {#if item.leftHtml !== null}
                {@html item.leftHtml}
              {/if}
            </div>
            <div
              data-md-side="new"
              class={`md border-t border-[var(--diff-divider)] px-5 py-2 text-sm leading-[1.65] [overflow-wrap:break-word] ${
                item.rightHtml === null
                  ? "bg-muted/25"
                  : item.status === "added" || item.status === "modified"
                    ? "md-diff-cell-add"
                    : ""
              }`}
            >
              {#if item.rightHtml !== null}
                {@html item.rightHtml}
              {/if}
            </div>
          {/if}
        {/each}
      </div>
    {/if}
  {/if}
</div>

<style>
  /* -- Diff block accents -------------------------------------------------- */
  .md-diff-block {
    padding: 0.15rem 0.65rem;
    margin: 0.25rem 0;
    border-radius: var(--radius-sm);
    border-left: 3px solid transparent;
  }

  .md-diff-added {
    background: var(--diff-add-bg, rgba(46, 160, 67, 0.12));
    border-left-color: var(--app-added);
  }

  .md-diff-deleted {
    background: var(--diff-del-bg, rgba(248, 81, 73, 0.12));
    border-left-color: var(--app-deleted);
  }

  .md-diff-modified {
    border-left-color: var(--app-modified);
    background: color-mix(in srgb, var(--app-modified-bg, transparent) 35%, transparent);
  }

  .md-diff-cell-del {
    background: var(--diff-del-bg, rgba(248, 81, 73, 0.1));
  }

  .md-diff-cell-add {
    background: var(--diff-add-bg, rgba(46, 160, 67, 0.1));
  }

  .md :global(del.md-diff-del) {
    background: var(--diff-del-word-bg, rgba(248, 81, 73, 0.28));
    color: var(--foreground);
    text-decoration: line-through;
    border-radius: 2px;
    padding: 0 2px;
  }

  .md :global(ins.md-diff-ins) {
    background: var(--diff-add-word-bg, rgba(46, 160, 67, 0.28));
    color: var(--foreground);
    text-decoration: none;
    border-radius: 2px;
    padding: 0 2px;
  }

  .md :global(li.md-diff-li-del) {
    background: var(--diff-del-bg, rgba(248, 81, 73, 0.14));
    border-radius: 2px;
  }

  .md :global(li.md-diff-li-ins) {
    background: var(--diff-add-bg, rgba(46, 160, 67, 0.14));
    border-radius: 2px;
  }

  /* -- Markdown prose (mirrors MarkdownPreview.svelte) --------------------- */
  .md :global(h1),
  .md :global(h2),
  .md :global(h3),
  .md :global(h4),
  .md :global(h5),
  .md :global(h6) {
    color: var(--foreground);
    font-weight: 600;
    line-height: 1.3;
    margin: 0.7em 0 0.4em;
  }
  .md :global(h1) { font-size: 1.5rem; }
  .md :global(h2) { font-size: 1.2rem; padding-bottom: 0.2rem; border-bottom: 1px solid var(--border); }
  .md :global(h3) { font-size: 1.05rem; }
  .md :global(h4) { font-size: 0.95rem; }
  .md :global(h5) { font-size: 0.875rem; }
  .md :global(h6) { font-size: 0.8125rem; color: var(--muted-foreground); }
  .md :global(p) { margin: 0.4em 0; }
  .md :global(a) { color: var(--primary-ink); text-decoration: none; }
  .md :global(a:hover) { text-decoration: underline; }
  .md :global(ul),
  .md :global(ol) { margin: 0.4em 0; padding-left: 1.5em; }
  .md :global(li) { margin: 0.2em 0; }
  .md :global(blockquote) {
    margin: 0.5em 0;
    padding: 0.1em 1em;
    border-left: 3px solid var(--border);
    color: var(--muted-foreground);
  }
  .md :global(hr) { border: none; border-top: 1px solid var(--border); margin: 1em 0; }
  .md :global(code) { font-family: var(--app-font-mono, ui-monospace, Consolas, monospace); font-size: 0.8125rem; }
  .md :global(:not(pre) > code) { background: var(--muted); border-radius: var(--radius-sm); padding: 0.1em 0.35em; }
  .md :global(pre) {
    background: var(--muted);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    padding: 0.7rem 0.9rem;
    overflow-x: auto;
    margin: 0.5em 0;
  }
  .md :global(pre code) { font-size: 0.78rem; line-height: 1.55; }
  .md :global(table) { border-collapse: collapse; margin: 0.5em 0; font-size: 0.8125rem; }
  .md :global(th),
  .md :global(td) { border: 1px solid var(--border); padding: 0.3em 0.7em; text-align: left; }
  .md :global(th) { background: var(--muted); font-weight: 600; }
  .md :global(img) { max-width: 100%; border-radius: var(--radius-sm); }
  .md :global(input[type="checkbox"]) { accent-color: var(--primary); margin-right: 0.35em; }

  .md :global(.tok-keyword),
  .md :global(.tok-controlKeyword),
  .md :global(.tok-moduleKeyword) { color: var(--primary-ink); }
  .md :global(.tok-string) { color: var(--syntax-string); }
  .md :global(.tok-number) { color: var(--syntax-number); }
  .md :global(.tok-bool),
  .md :global(.tok-atom),
  .md :global(.tok-null),
  .md :global(.tok-regexp),
  .md :global(.tok-escape) { color: var(--syntax-constant); }
  .md :global(.tok-comment) { color: var(--muted-foreground); font-style: italic; }
  .md :global(.tok-definition),
  .md :global(.tok-function) { color: var(--syntax-function); }
  .md :global(.tok-typeName),
  .md :global(.tok-className),
  .md :global(.tok-namespace) { color: var(--syntax-type); }
  .md :global(.tok-variableName),
  .md :global(.tok-propertyName),
  .md :global(.tok-labelName) { color: var(--foreground); }
  .md :global(.tok-operator),
  .md :global(.tok-punctuation),
  .md :global(.tok-bracket),
  .md :global(.tok-separator) { color: var(--muted-foreground); }
  .md :global(.tok-meta) { color: var(--muted-foreground); font-style: italic; }
  .md :global(.tok-heading) { color: var(--primary-ink); font-weight: 600; }
  .md :global(.tok-strong) { font-weight: 600; }
  .md :global(.tok-emphasis) { font-style: italic; }
  .md :global(.tok-strikethrough) { text-decoration: line-through; }
  .md :global(.tok-link),
  .md :global(.tok-url) { color: var(--primary-ink); text-decoration: underline; }
  .md :global(.tok-quote) { color: var(--muted-foreground); font-style: italic; }
  .md :global(.tok-invalid) { color: var(--destructive); }
</style>
