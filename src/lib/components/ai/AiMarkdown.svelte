<script module lang="ts">
  type RenderMarkdownFn = typeof import("$lib/components/files/markdownModel")["renderMarkdown"];

  /** Bounded LRU cache of sanitized markdown HTML keyed by source text. */
  export const AI_MARKDOWN_CACHE_MAX = 128;
  const htmlCache = new Map<string, string>();

  let resolvedRender: RenderMarkdownFn | null = null;
  let renderPromise: Promise<RenderMarkdownFn> | null = null;

  function loadRenderMarkdown(): Promise<RenderMarkdownFn> {
    if (resolvedRender !== null) return Promise.resolve(resolvedRender);
    if (renderPromise !== null) return renderPromise;
    renderPromise = import("$lib/components/files/markdownModel")
      .then((m) => {
        resolvedRender = m.renderMarkdown;
        return m.renderMarkdown;
      })
      .catch((err) => {
        renderPromise = null;
        throw err;
      });
    return renderPromise;
  }

  function getCachedHtml(source: string): string | undefined {
    const hit = htmlCache.get(source);
    if (hit === undefined) return undefined;
    // Refresh recency: Map iterates in insertion order, oldest first.
    htmlCache.delete(source);
    htmlCache.set(source, hit);
    return hit;
  }

  function setCachedHtml(source: string, rendered: string): void {
    if (htmlCache.has(source)) {
      htmlCache.delete(source);
    } else if (htmlCache.size >= AI_MARKDOWN_CACHE_MAX) {
      const oldest = htmlCache.keys().next().value;
      if (oldest !== undefined) htmlCache.delete(oldest);
    }
    htmlCache.set(source, rendered);
  }

  function renderCached(source: string, render: RenderMarkdownFn): string {
    const hit = getCachedHtml(source);
    if (hit !== undefined) return hit;
    const rendered = render(source).html;
    setCachedHtml(source, rendered);
    return rendered;
  }

  /** Test helper: clears the HTML LRU cache (and optionally module state). */
  export function __resetAiMarkdownCacheForTests(resetModule = false): void {
    htmlCache.clear();
    if (resetModule) {
      resolvedRender = null;
      renderPromise = null;
    }
  }
</script>

<script lang="ts">
  /**
   * AiMarkdown (M13) — renders AI text safely.
   *
   * While `streaming`, the text renders as plain pre-wrapped characters
   * with a blinking cursor: markdown-it re-parsing on every delta would
   * burn CPU on the one thing the user is watching. When the text
   * settles, it renders through the app's sanitized pipeline
   * (`markdownModel.renderMarkdown` — markdown-it + DOMPurify, lazily
   * imported once per session and cached in a 128-entry HTML LRU so
   * remounts / tab switches paint synchronously without flash or re-parse).
   * External links open through the opener plugin — the webview itself
   * never navigates.
   *
   * This component contains NO AI logic — the assistant panel, the
   * explain panel, the review modal and the new M13 features all share
   * it so AI output looks and behaves the same everywhere.
   */
  import { openUrl } from "@tauri-apps/plugin-opener";

  let {
    text,
    streaming = false,
    /** Extra classes on the rendered root (typography hooks). */
    class: klass = "",
  }: {
    text: string;
    streaming?: boolean;
    class?: string;
  } = $props();

  let asyncHtml = $state<{ source: string; html: string } | null>(null);

  // Synchronous hit path avoids plain-text flash when cached or once the
  // markdown chunk has resolved; falls back to async state on cold first load.
  const html = $derived.by(() => {
    if (streaming) return null;
    const hit = getCachedHtml(text);
    if (hit !== undefined) return hit;
    if (resolvedRender !== null) return renderCached(text, resolvedRender);
    return asyncHtml !== null && asyncHtml.source === text ? asyncHtml.html : null;
  });

  // Load the markdown module lazily on first settled render; plain text while
  // streaming (see doc).
  $effect(() => {
    if (streaming) {
      asyncHtml = null;
      return;
    }
    const source = text;
    if (getCachedHtml(source) !== undefined || resolvedRender !== null) {
      return;
    }
    let cancelled = false;
    void loadRenderMarkdown()
      .then((render) => {
        if (cancelled) return;
        const rendered = renderCached(source, render);
        asyncHtml = { source, html: rendered };
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  });

  /** External links go to the OS browser; the webview never navigates. */
  function onClick(event: MouseEvent): void {
    const anchor = (event.target as HTMLElement | null)?.closest("a") ?? null;
    if (anchor === null) return;
    const href = anchor.getAttribute("href") ?? "";
    if (/^https?:/i.test(href)) {
      event.preventDefault();
      void openUrl(href).catch(() => {});
    }
  }
</script>

{#if html !== null}
  <!-- svelte-ignore a11y_no_static_element_interactions, a11y_click_events_have_key_events -->
  <div
    class="ai-md {klass} [&_a]:text-primary-ink [&_a]:underline [&_blockquote]:border-l-2 [&_blockquote]:border-border [&_blockquote]:pl-2 [&_blockquote]:text-muted-foreground [&_code]:rounded [&_code]:bg-muted [&_code]:px-1 [&_code]:py-px [&_h1]:mb-1 [&_h1]:mt-2 [&_h1]:text-base [&_h1]:font-semibold [&_h2]:mb-1 [&_h2]:mt-2 [&_h2]:font-semibold [&_h3]:mb-1 [&_h3]:mt-1 [&_h3]:font-medium [&_hr]:border-border [&_li]:my-px [&_ol]:list-decimal [&_ol]:pl-5 [&_p]:my-1 [&_pre]:my-1 [&_pre]:overflow-x-auto [&_pre]:rounded-md [&_pre]:bg-muted [&_pre]:p-2 [&_pre_code]:bg-transparent [&_pre_code]:p-0 [&_strong]:font-semibold [&_table]:w-full [&_td]:border [&_td]:border-border [&_td]:px-1 [&_td]:py-px [&_th]:border [&_th]:border-border [&_th]:px-1 [&_ul]:list-disc [&_ul]:pl-5"
    onclick={onClick}
  >
    {@html html}
  </div>
{:else}
  <div class={klass}>
    <p class="m-0 whitespace-pre-wrap leading-[1.45] [overflow-wrap:anywhere]">{text}</p>
    {#if streaming}
      <span class="ml-px inline-block animate-pulse text-primary-ink" aria-hidden="true">▍</span>
    {/if}
  </div>
{/if}
