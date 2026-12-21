<!--
  FontPreview — a web font (WOFF/WOFF2/TTF/OTF/TTC) as a sample (ADR 0020).
  The bytes are loaded as one `FontFace` from binary data (no URL, nothing
  fetched); the face lives on `document.fonts` for exactly as long as this
  component is mounted. A font the webview cannot parse degrades to the
  caller's `onError`.
-->
<script module lang="ts">
  /** Instance counter: every preview registers its face under its own
   * family name, so two panes of a font compare never clobber each other. */
  let nextPreviewId = 0;
</script>

<script lang="ts">
  import { describeError } from "$lib/errors";
  import { Spinner } from "$lib/components/ui/spinner/index.js";

  let {
    bytes,
    mime,
    onError = undefined,
  }: {
    bytes: Uint8Array;
    mime: string;
    onError?: (message: string) => void;
  } = $props();

  const FAMILY = `mygitui-font-preview-${++nextPreviewId}`;
  const SAMPLES = [
    "The quick brown fox jumps over the lazy dog.",
    "Sphinx of black quartz, judge my vow. 0123456789",
    "ABCDEFGHIJKLMNOPQRSTUVWXYZ abcdefghijklmnopqrstuvwxyz",
  ];

  let phase = $state<"loading" | "ready">("loading");

  $effect(() => {
    const data = bytes;
    let face: FontFace | null = null;
    let alive = true;
    phase = "loading";
    void (async () => {
      try {
        face = new FontFace(FAMILY, data.slice());
        await face.load();
        document.fonts.add(face);
        if (alive) phase = "ready";
      } catch (err) {
        if (alive) onError?.(describeError(err));
      }
    })();
    return () => {
      alive = false;
      if (face) document.fonts.delete(face);
    };
  });
</script>

<div class="font flex h-full min-h-0 flex-col gap-ui-3 overflow-auto p-ui-4" role="figure" aria-label="Font preview">
  {#if phase === "loading"}
    <p class="state m-auto inline-flex items-center gap-ui-4 text-ui-base text-muted-foreground" role="status"><Spinner class="size-3" role="presentation" aria-hidden="true" /> Loading font…</p>
  {:else}
    <p class="m-0 font-mono text-ui-micro text-muted-foreground">{mime}</p>
    <div class="flex flex-col gap-ui-3 rounded-md border border-border bg-card p-ui-4">
      {#each SAMPLES as sample, i (i)}
        <p class="m-0 break-words text-foreground" style:font-family={`"${FAMILY}", sans-serif`} style:font-size="{[14, 22, 36][i]}px" style:line-height="1.3">{sample}</p>
      {/each}
      <p class="m-0 break-words text-muted-foreground" style:font-family={`"${FAMILY}", monospace`} style:font-size="18px">0123456789 !@#$%^&amp;*() []&#123;&#125; &lt;&gt; «»“” — ·</p>
    </div>
  {/if}
</div>
