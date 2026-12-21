<!--
  MarkdownPreview — the rendered half of the markdown editor (split /
  preview modes). Lives in its own lazy chunk (markdown-it + DOMPurify +
  the Lezer fence highlighter load only when a markdown preview is first
  shown) and stays cheap per keystroke:

  - FileEditor bumps `version` on doc changes; renders are debounced
    (180 ms, 350 ms past 300 KB) and swap the sanitized HTML in place —
    no spinner flicker after the first paint.
  - Fences highlight asynchronously AFTER first paint (idle-sliced,
    grammar-loaded via the editor's @codemirror/language-data set).
  - Scroll sync is anchor-interpolated: top-level blocks carry
    `data-source-line` stamps from the pure model; syncFromEditor maps
    the editor's top line to a preview offset in O(log n). Clicking a
    block jumps the editor cursor to its source line (plain clicks only;
    http(s) links open via the system opener).
-->
<script lang="ts">
  import { openUrl } from "@tauri-apps/plugin-opener";
  import { Spinner } from "$lib/components/ui/spinner/index.js";
  import {
    getCachedFenceHighlight,
    highlightFence,
    offsetForLine,
    renderMarkdown,
    type LineAnchor,
    type MdFence,
  } from "./markdownModel";
  import {
    resolveMarkdownImagePath,
    rewriteMarkdownImages,
  } from "$lib/preview/markdownImages";

  let {
    path,
    getDoc,
    version,
    docLength,
    onJumpToLine = undefined,
    resolveImage = undefined,
    onOpenFile = undefined,
  }: {
    /** Workdir-relative path (the base side-relative images resolve against). */
    path: string;
    /** Loads a side-relative image's bytes (preview sources); absent = unresolved. */
    resolveImage?: (relPath: string) => Promise<Uint8Array<ArrayBuffer> | null>;
    /** Worktree-relative link target (ADR 0020): opens in the File workspace. */
    onOpenFile?: (relPath: string) => void;
    /** Current editor text (reads the CM doc — untracked by design). */
    getDoc: () => string;
    /** Bumped by the editor on every doc change. */
    version: number;
    /** Current doc length, maintained by the editor (O(1) per keystroke).
     * Used for the debounce decision; reading `getDoc().length` here would
     * materialize the whole document string per keystroke just to throw it
     * away. Falls back to the doc when absent (tests). */
    docLength?: number | undefined;
    /** Plain click on a rendered block → its source line. */
    onJumpToLine?: (line: number) => void;
  } = $props();

  let scrollEl = $state<HTMLDivElement>();
  let host = $state<HTMLDivElement>();
  let ready = $state(false);

  /** Measured block anchors (source line → box), refreshed per render. */
  let anchors: LineAnchor[] = [];
  /** Guards in-flight renders / fence highlights against re-renders. */
  let generation = 0;
  let debounceTimer: ReturnType<typeof setTimeout> | null = null;
  /** Idle-callback handle for the fence highlight pump (0 = none). */
  let idleHandle = 0;
  let fenceQueue: MdFence[] = [];

  const IDLE_FALLBACK_MS = 80;
  const FENCES_PER_SLICE = 4;

  /** Idle scheduling with the (optional) native API, setTimeout fallback. */
  const idleWindow = window as Window & {
    requestIdleCallback?: (
      cb: () => void,
      opts?: { timeout?: number },
    ) => number;
    cancelIdleCallback?: (handle: number) => void;
  };

  function scheduleIdle(callback: () => void): void {
    if (idleWindow.requestIdleCallback) {
      idleHandle = idleWindow.requestIdleCallback(callback, { timeout: 300 });
    } else {
      idleHandle = window.setTimeout(callback, IDLE_FALLBACK_MS) as unknown as number;
    }
  }

  function cancelIdle(): void {
    if (idleHandle === 0) return;
    if (idleWindow.cancelIdleCallback) {
      idleWindow.cancelIdleCallback(idleHandle);
    } else {
      clearTimeout(idleHandle);
    }
    idleHandle = 0;
  }

  $effect(() => {
    const v = version; // tracked: re-render on doc change
    const gen = ++generation;
    if (debounceTimer !== null) {
      clearTimeout(debounceTimer);
      debounceTimer = null;
    }
    if (!ready) {
      // First paint immediate — the preview must feel instant on open.
      void renderNow(gen);
    } else {
      const size = docLength ?? getDoc().length;
      debounceTimer = setTimeout(
        () => {
          debounceTimer = null;
          void renderNow(gen);
        },
        size > 300_000 ? 350 : 180,
      );
    }
    return () => {
      generation++;
      if (debounceTimer !== null) clearTimeout(debounceTimer);
      cancelIdle();
      fenceQueue = [];
      revokeImages?.();
      revokeImages = null;
    };
  });

  /** Revokes the previous render's image blob URLs (null = none live). */
  let revokeImages: (() => void) | null = null;

  async function renderNow(gen: number): Promise<void> {
    const { html, fences } = renderMarkdown(getDoc());
    if (gen !== generation) return;
    if (host) host.innerHTML = html;
    // Side-relative images (ADR 0020): resolve through the host loader
    // and swap in blob URLs; stale generations revoke on arrival.
    revokeImages?.();
    revokeImages = null;
    if (resolveImage && host) {
      const load = resolveImage;
      void rewriteMarkdownImages(host, path, load).then((revoke) => {
        if (gen !== generation) {
          revoke();
          return;
        }
        revokeImages = revoke;
      });
    }
    const pending: MdFence[] = [];
    for (const fence of fences) {
      const cached = getCachedFenceHighlight(fence.lang, fence.code);
      if (cached !== undefined) {
        if (cached !== null) {
          const el = host?.querySelector(`code[data-fence-id="${fence.id}"]`) ?? null;
          if (el !== null) el.innerHTML = cached;
        }
      } else {
        pending.push(fence);
      }
    }
    ready = true;
    measureAnchors();
    fenceQueue = pending;
    pumpFences(gen);
  }

  function measureAnchors(): void {
    const list: LineAnchor[] = [];
    const nodes = host?.querySelectorAll<HTMLElement>("[data-source-line]");
    if (nodes) {
      for (const el of nodes) {
        const line = Number(el.getAttribute("data-source-line"));
        if (!Number.isFinite(line)) continue;
        list.push({ line, top: el.offsetTop, height: el.offsetHeight });
      }
      list.sort((a, b) => a.line - b.line);
    }
    anchors = list;
  }

  /** Idle-sliced fence highlighting: a few grammars-pending blocks per slice. */
  function pumpFences(gen: number): void {
    if (idleHandle !== 0 || fenceQueue.length === 0) return;
    scheduleIdle(() => {
      idleHandle = 0;
      if (gen !== generation) return;
      const batch = fenceQueue.splice(0, FENCES_PER_SLICE);
      void highlightBatch(batch, gen);
      if (fenceQueue.length > 0) pumpFences(gen);
    });
  }

  async function highlightBatch(batch: MdFence[], gen: number): Promise<void> {
    for (const fence of batch) {
      const el = host?.querySelector(`code[data-fence-id="${fence.id}"]`) ?? null;
      if (el === null || gen !== generation) continue;
      const html = await highlightFence(fence.lang, fence.code);
      if (gen !== generation || el.isConnected === false) continue;
      if (html !== null) el.innerHTML = html;
    }
  }

  // --- editor ↔ preview sync -------------------------------------------------

  /** Editor scroll follow: put source `line` (0-based) at the viewport top. */
  export function syncFromEditor(line: number, fallbackLineHeight: number): void {
    if (!scrollEl) return;
    const target = offsetForLine(line, anchors, fallbackLineHeight);
    scrollEl.scrollTop = Math.max(0, target - 8);
  }

  function onClick(event: MouseEvent): void {
    const target = event.target instanceof Element ? event.target : null;
    const link = target?.closest("a");
    if (link) {
      event.preventDefault();
      const href = link.getAttribute("href") ?? "";
      if (/^https?:/i.test(href)) {
        void openUrl(href).catch(() => {});
      } else if (onOpenFile) {
        // Worktree-relative link (ADR 0020): open the target file in the
        // File workspace instead of navigating the webview nowhere.
        const rel = resolveMarkdownImagePath(path, href);
        if (rel !== null) onOpenFile(rel);
      }
      return;
    }
    const block = target?.closest<HTMLElement>("[data-source-line]");
    if (block && onJumpToLine) {
      const line = Number(block.getAttribute("data-source-line"));
      if (Number.isFinite(line)) onJumpToLine(line);
    }
  }
</script>

<div class="preview flex h-full min-h-0 min-w-0 flex-col bg-card" aria-label="Markdown preview of {path}">
  {#if !ready}
    <p class="state absolute inset-0 inline-flex items-center justify-center gap-ui-4 text-ui-base text-muted-foreground" role="status"><Spinner class="size-3" role="presentation" aria-hidden="true" /> Rendering preview…</p>
  {/if}
  <!-- svelte-ignore a11y_click_events_have_key_events -- the pane is a
       read-only render; the editor owns the keyboard, clicks are bonus
       navigation (links / jump-to-line) -->
  <!-- svelte-ignore a11y_no_static_element_interactions -- same rationale -->
  <div class="scroll relative min-h-0 flex-1 overflow-y-auto" bind:this={scrollEl} onclick={onClick}>
    <div class="md mx-auto max-w-[52rem] px-[1.75rem] pt-[1.25rem] pb-16 text-sm leading-[1.65] text-foreground [overflow-wrap:break-word]" bind:this={host}></div>
  </div>
</div>

<style>
  /* -- typography ---------------------------------------------------------- */

  .md :global(h1),
  .md :global(h2),
  .md :global(h3),
  .md :global(h4),
  .md :global(h5),
  .md :global(h6) {
    color: var(--foreground);
    font-weight: 600;
    line-height: 1.3;
    margin: 1.6em 0 0.6em;
  }

  .md :global(h1:first-child),
  .md :global(h2:first-child) {
    margin-top: 0.2em;
  }

  .md :global(h1) { font-size: 1.55rem; }
  .md :global(h2) { font-size: 1.25rem; padding-bottom: 0.25rem; border-bottom: 1px solid var(--border); }
  .md :global(h3) { font-size: 1.05rem; }
  .md :global(h4) { font-size: 0.95rem; }
  .md :global(h5) { font-size: 0.875rem; }
  .md :global(h6) { font-size: 0.8125rem; color: var(--muted-foreground); }

  .md :global(p) { margin: 0.65em 0; }

  .md :global(a) { color: var(--primary-ink); text-decoration: none; }
  .md :global(a:hover) { text-decoration: underline; }

  .md :global(ul),
  .md :global(ol) { margin: 0.65em 0; padding-left: 1.5em; }
  .md :global(li) { margin: 0.25em 0; }
  .md :global(li > p) { margin: 0.15em 0; }

  .md :global(blockquote) {
    margin: 0.8em 0;
    padding: 0.1em 1em;
    border-left: 3px solid var(--border);
    color: var(--muted-foreground);
  }

  .md :global(hr) {
    border: none;
    border-top: 1px solid var(--border);
    margin: 1.6em 0;
  }

  .md :global(code) {
    font-family: var(--app-font-mono, ui-monospace, Consolas, monospace);
    font-size: 0.8125rem;
  }

  /* Inline code only (fenced blocks are inside pre). */
  .md :global(:not(pre) > code) {
    background: var(--muted);
    border-radius: var(--radius-sm);
    padding: 0.1em 0.35em;
  }

  .md :global(pre) {
    background: var(--muted);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    padding: 0.75rem 1rem;
    overflow-x: auto;
    margin: 0.8em 0;
  }

  .md :global(pre code) { font-size: 0.78rem; line-height: 1.55; }

  .md :global(table) {
    border-collapse: collapse;
    margin: 0.8em 0;
    font-size: 0.8125rem;
  }

  .md :global(th),
  .md :global(td) {
    border: 1px solid var(--border);
    padding: 0.3em 0.7em;
    text-align: left;
  }

  .md :global(th) {
    background: var(--muted);
    font-weight: 600;
  }

  .md :global(img) { max-width: 100%; border-radius: var(--radius-sm); }
  .md :global(input[type="checkbox"]) { accent-color: var(--primary); margin-right: 0.35em; }

  /* -- Lezer token classes (mirrors the editor's HighlightStyle) ----------- */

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

  .md :global(.tok-comment) {
    color: var(--muted-foreground);
    font-style: italic;
  }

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
