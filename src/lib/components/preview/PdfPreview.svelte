<!--
  PdfPreview — one PDF rendered by the bundled pdf.js viewer (ADR 0020).
  Pages stack vertically at the container's width; each is painted lazily
  when it scrolls near the viewport, so a long document costs what is
  looked at. Failures (an unreadable file, a webview the viewer cannot run
  in) go to `onError` — the host then shows the Fallback preview with the
  reason.

  Exposed to the host (`bind:this`): the page count and the page-anchored
  scroll positions the side-by-side PDF compare syncs on.
-->
<script lang="ts">
  import { tick } from "svelte";
  import { SvelteSet } from "svelte/reactivity";
  import type {
    PDFDocumentLoadingTask,
    PDFDocumentProxy,
    PDFPageProxy,
  } from "pdfjs-dist";
  import { describeError } from "$lib/errors";
  import { Spinner } from "$lib/components/ui/spinner/index.js";
  import { loadPdfjs } from "./pdfjs";

  let {
    bytes,
    onError = undefined,
  }: {
    bytes: Uint8Array;
    onError?: (message: string) => void;
  } = $props();

  interface PageBox {
    width: number;
    height: number;
  }

  /** Widest a page is laid out (a maximized window would else blow it up). */
  const MAX_PAGE_WIDTH_PX = 1100;
  /** Pages within this margin of the viewport are painted ahead. */
  const PAINT_OVERSCAN_PX = 800;

  let phase = $state<"loading" | "ready">("loading");
  let pageCount = $state(0);
  let boxes = $state<PageBox[]>([]);
  const painted = new SvelteSet<number>();
  let availableWidth = $state(0);

  let container = $state<HTMLDivElement>();
  let scroller = $state<HTMLDivElement>();
  let pageEls: HTMLDivElement[] = [];
  let canvases = new Map<number, HTMLCanvasElement>();

  let doc: PDFDocumentProxy | null = null;
  let task: PDFDocumentLoadingTask | null = null;
  let scale = 1;
  let observer: IntersectionObserver | null = null;
  const dpr = Math.min(window.devicePixelRatio || 1, 2);

  // Load on first mount; a later width change re-layouts, it never reloads.
  $effect(() => {
    const data = bytes;
    let alive = true;
    let loading: PDFDocumentLoadingTask | null = null;
    phase = "loading";
    void (async () => {
      try {
        const pdfjs = await loadPdfjs();
        // pdf.js takes ownership of (detaches) its input buffer: hand it a copy.
        loading = pdfjs.getDocument({
          data: data.slice().buffer as ArrayBuffer,
          verbosity: 0,
          // ADR 0020: no active content and no network — bytes only, and
          // the worker never fetches (CMaps/fonts/wasm are not bundled,
          // so those reads simply fail over to fallbacks). pdf.js 6.x has
          // no eval switch to flip: the core renderer never evals, and
          // script/annotation layers are never mounted here — only
          // `page.render` paints onto canvas.
          useWorkerFetch: false,
        });
        task = loading;
        const loaded = await loading.promise;
        if (!alive) {
          void loading.destroy();
          return;
        }
        doc = loaded;
        pageCount = loaded.numPages;
        await relayout();
        if (!alive) return;
        phase = "ready";
      } catch (err) {
        if (!alive) return;
        onError?.(describeError(err));
      }
    })();
    return () => {
      alive = false;
      observer?.disconnect();
      observer = null;
      painted.clear();
      near.clear();
      canvases = new Map();
      void loading?.destroy();
      task = null;
      doc = null;
    };
  });

  /** Page boxes at the current width. Every page is sized like the first
   * until it paints and reports its own. */
  async function relayout(): Promise<void> {
    const loaded = doc;
    if (!loaded) return;
    const first = await loaded.getPage(1);
    const base = first.getViewport({ scale: 1 });
    const width =
      availableWidth > 0 ? Math.min(availableWidth, MAX_PAGE_WIDTH_PX) : base.width;
    scale = width / base.width;
    const viewport = first.getViewport({ scale });
    const box: PageBox = { width: Math.floor(viewport.width), height: Math.floor(viewport.height) };
    boxes = Array.from({ length: loaded.numPages }, () => box);
  }

  // Width tracking (rAF-coalesced) → re-layout; painted pages repaint.
  $effect(() => {
    const el = container;
    if (!el || typeof ResizeObserver === "undefined") return;
    let frame = 0;
    const ro = new ResizeObserver(() => {
      if (frame) cancelAnimationFrame(frame);
      frame = requestAnimationFrame(() => {
        frame = 0;
        const width = el.clientWidth;
        if (width > 0 && Math.abs(width - availableWidth) > 1) availableWidth = width;
      });
    });
    ro.observe(el);
    return () => {
      ro.disconnect();
      if (frame) cancelAnimationFrame(frame);
    };
  });

  $effect(() => {
    const width = availableWidth;
    if (!width) return;
    void relayout().then(() => {
      painted.clear();
      canvases = new Map();
      // The observer only reports crossings: pages already in view repaint here.
      for (const index of near) void paint(index);
    });
  });

  /** Page indexes currently inside the paint margin (observer crossings). */
  const near = new Set<number>();

  // Lazy painting: an observer rooted at the scroller paints a page when
  // it comes near the viewport. Rebuilt when the page list is rebuilt.
  $effect(() => {
    const root = scroller;
    const count = boxes.length;
    if (!root || phase !== "ready" || count === 0 || typeof IntersectionObserver === "undefined") {
      return;
    }
    observer?.disconnect();
    near.clear();
    observer = new IntersectionObserver(
      (entries) => {
        for (const entry of entries) {
          const index = Number((entry.target as HTMLElement).dataset.page);
          if (entry.isIntersecting) {
            near.add(index);
            void paint(index);
          } else {
            near.delete(index);
          }
        }
      },
      { root, rootMargin: `${PAINT_OVERSCAN_PX}px` },
    );
    for (const el of pageEls) if (el) observer.observe(el);
    return () => {
      observer?.disconnect();
      observer = null;
    };
  });

  async function paint(index: number): Promise<void> {
    const loaded = doc;
    if (!loaded || painted.has(index)) return;
    // Marking first mounts the canvas the page paints into.
    painted.add(index);
    try {
      const page: PDFPageProxy = await loaded.getPage(index + 1);
      await tick();
      const canvas = canvases.get(index);
      if (!canvas) return;
      const viewport = page.getViewport({ scale: scale * dpr });
      canvas.width = Math.max(1, Math.floor(viewport.width));
      canvas.height = Math.max(1, Math.floor(viewport.height));
      await page.render({ canvas, viewport }).promise;
      // A page of its own size (mixed page sizes) takes its real box.
      const css = page.getViewport({ scale });
      const current = boxes[index];
      if (current && Math.abs(current.height - css.height) > 1) {
        const next = boxes.slice();
        next[index] = { width: Math.floor(css.width), height: Math.floor(css.height) };
        boxes = next;
      }
    } catch (err) {
      painted.delete(index);
      onError?.(describeError(err));
    }
  }

  /** Action: keeps `canvases` pointed at the live canvas of page `index`. */
  function canvasFor(el: HTMLCanvasElement, index: number): {
    update(next: number): void;
    destroy(): void;
  } {
    canvases.set(index, el);
    return {
      update: (next: number) => {
        canvases.delete(index);
        index = next;
        canvases.set(index, el);
      },
      destroy: () => {
        if (canvases.get(index) === el) canvases.delete(index);
      },
    };
  }

  // -- Host API (PDF compare scroll sync) --------------------------------------

  function clampIndex(index: number): number {
    return Math.max(0, Math.min(index, pageCount - 1));
  }

  /** Top of page `index` (0-based) inside the scroll content, in px. */
  export function pageTop(index: number): number {
    const el = pageEls[clampIndex(index)];
    return el ? el.offsetTop : 0;
  }

  export function pageHeight(index: number): number {
    return boxes[clampIndex(index)]?.height ?? 0;
  }

  /** Scrolls so page `index` sits `fraction` of its height below the top edge. */
  export function scrollToPage(index: number, fraction: number): void {
    if (!scroller) return;
    const i = clampIndex(index);
    scroller.scrollTop = pageTop(i) + pageHeight(i) * fraction;
  }

  /** The page at the top edge and how far into it the edge is. */
  export function visiblePage(): { index: number; fraction: number } | null {
    if (!scroller || pageCount === 0) return null;
    const top = scroller.scrollTop;
    let index = 0;
    for (let i = 0; i < pageCount; i++) {
      if (pageTop(i) <= top) index = i;
      else break;
    }
    const height = pageHeight(index);
    return { index, fraction: height > 0 ? Math.max(0, (top - pageTop(index)) / height) : 0 };
  }
</script>

<div class="pdf flex h-full min-h-0 min-w-0 flex-col" bind:this={container}>
  {#if phase !== "ready"}
    <p class="state m-auto inline-flex items-center gap-ui-4 text-ui-base text-muted-foreground" role="status"><Spinner class="size-3" role="presentation" aria-hidden="true" /> Opening PDF…</p>
  {:else}
    <div class="pages flex min-h-0 flex-1 flex-col items-center gap-ui-4 overflow-auto px-ui-4 py-ui-4" bind:this={scroller}>
      {#each boxes as box, i (i)}
        <div
          class="page relative shrink-0 overflow-hidden rounded-sm border border-border bg-white shadow-sm"
          data-page={i}
          bind:this={pageEls[i]}
          style:width="{box.width}px"
          style:height="{box.height}px"
          role="img"
          aria-label="Page {i + 1} of {pageCount} of the document"
        >
          {#if painted.has(i)}
            <canvas class="block h-full w-full" use:canvasFor={i}></canvas>
          {:else}
            <span class="num absolute right-1 bottom-1 rounded bg-white/85 px-1 font-mono text-[11px] text-black/70">{i + 1} / {pageCount}</span>
          {/if}
        </div>
      {/each}
    </div>
  {/if}
</div>
