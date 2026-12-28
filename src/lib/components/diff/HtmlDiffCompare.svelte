<!--
  HtmlDiffCompare — rendered HTML diff block inside DiffViewer when an
  .html file's header toggle is switched to Rendered.

  Follows DiffViewer's Split / Unified mode:
  - Split: the Original and Modified documents rendered side by side
    (two sandboxed HtmlPreview iframes, mirroring MarkdownDiffCompare's
    two-column layout).
  - Unified: a single iframe of the NEW side.

  The documents load through the shared `onLoadText` loader (512 KiB
  cap enforced there and by the row model); the sandboxed iframes keep
  the content off the app origin, so no sanitiser sits in this path.
-->
<script lang="ts">
  import { describeError } from "$lib/errors";
  import { Spinner } from "$lib/components/ui/spinner/index.js";
  import { Button } from "$lib/components/ui/button/index.js";
  import { fileChangeKind, type DiffMode } from "./rowModel";
  import type { FileDiff } from "$lib/ipc/types";
  import type { LoadTextFn } from "./markdownPath";
  import HtmlPreview from "$lib/components/preview/HtmlPreview.svelte";

  let {
    file,
    mode,
    onLoadText = undefined,
    onSwitchToSource = undefined,
    onMeasure = undefined,
  }: {
    file: FileDiff;
    mode: DiffMode;
    onLoadText?: LoadTextFn;
    onSwitchToSource?: () => void;
    onMeasure?: (heightPx: number) => void;
  } = $props();

  let rootEl = $state<HTMLDivElement>();
  let loading = $state(true);
  let error = $state<string | null>(null);
  /** Old/new side text (`""` for the missing side of an add/delete). */
  let oldText = $state("");
  let newText = $state("");
  let generation = 0;

  // Measure height whenever DOM updates (load, mode change, resize).
  // The iframes carry a fixed CSS height, so this stays stable — it
  // exists to keep the virtualizer's row height DOM-true like the
  // markdown compare's.
  $effect(() => {
    const el = rootEl;
    if (!el || !onMeasure || loading) return;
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

  // Load both sides' text. Added/untracked files have no old side;
  // deleted files have no new side (same rule as MarkdownDiffCompare).
  $effect(() => {
    const currentFile = file;
    const loader = onLoadText;
    const gen = ++generation;

    if (!loader) {
      loading = false;
      error = "Rendered HTML preview is unavailable for this diff surface.";
      return;
    }

    loading = true;
    error = null;

    const kind = fileChangeKind(currentFile);
    const oldPath = currentFile.old_path ?? currentFile.path;

    Promise.all([
      kind === "added" || kind === "untracked"
        ? Promise.resolve("")
        : loader(oldPath, true),
      kind === "deleted" ? Promise.resolve("") : loader(currentFile.path, false),
    ])
      .then(([loadedOld, loadedNew]) => {
        if (gen !== generation) return;
        oldText = loadedOld ?? "";
        newText = loadedNew ?? "";
        loading = false;
      })
      .catch((err: unknown) => {
        if (gen !== generation) return;
        error = describeError(err);
        loading = false;
      });
  });
</script>

<div class="html-diff w-full border-b border-[var(--diff-divider)] bg-background text-foreground" bind:this={rootEl}>
  {#if loading}
    <div class="flex items-center gap-2 px-4 py-6 text-ui-meta text-muted-foreground">
      <Spinner class="size-4" />
      <span>Rendering HTML preview…</span>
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
  {:else if mode === "split"}
    <div class="html-diff-split grid grid-cols-2">
      <div class="bg-muted/20 px-4 py-1 text-ui-micro font-semibold uppercase tracking-wider text-muted-foreground">Original</div>
      <div class="bg-muted/20 px-4 py-1 text-ui-micro font-semibold uppercase tracking-wider text-muted-foreground">Modified</div>
      <div class="h-[460px] min-h-0 border-r border-t border-[var(--diff-divider)]">
        <HtmlPreview html={oldText} label="Original" />
      </div>
      <div class="h-[460px] min-h-0 border-t border-[var(--diff-divider)]">
        <HtmlPreview html={newText} label="Modified" />
      </div>
    </div>
  {:else}
    <div class="bg-muted/20 px-4 py-1 text-ui-micro font-semibold uppercase tracking-wider text-muted-foreground">Modified</div>
    <div class="h-[460px] min-h-0 border-t border-[var(--diff-divider)]">
      <HtmlPreview html={newText} label="Modified" />
    </div>
  {/if}
</div>
