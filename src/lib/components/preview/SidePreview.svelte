<!--
  SidePreview — ONE side's content through the renderer its File kind
  selects (ADR 0020): image, SVG (rendered through a blob `<img>`, with a
  source toggle), PDF (pdf.js), audio and video (native players), font
  (sample), a symlink card, read-only text — and the Fallback preview for
  everything else, for content over a cap, and for anything that fails to
  load. The host supplies a `PreviewSource`, the classifier's verdict and
  the desktop-local actions; nothing here names a lane.

  Used by the File workspace, the Machine files preview, and as the
  one-sided body of a diff (Media compare / hex compare have their own).
-->
<script lang="ts">
  import type { PreviewSource, SideInfo } from "$lib/preview/sources";
  import {
    baseName,
    chooseRenderer,
    EDITOR_MAX_BYTES,
    formatBytes,
    kindLabel,
    PREVIEW_MAX_BYTES,
    type FallbackReason,
    type Renderer,
  } from "$lib/preview/kind";
  import { decodeText, decodeTextLossy } from "$lib/preview/text";
  import { describeError } from "$lib/errors";
  import { canSaveCopy, saveACopy } from "$lib/preview/actions";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Toggle } from "$lib/components/ui/toggle/index.js";
  import { Spinner } from "$lib/components/ui/spinner/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import FallbackPreview from "./FallbackPreview.svelte";
  import FontPreview from "./FontPreview.svelte";
  import PdfPreview from "./PdfPreview.svelte";
  import SymlinkCard from "./SymlinkCard.svelte";

  let {
    source,
    path,
    info,
    name = baseName(path),
    openWith = null,
    onOpenTarget = null,
    onEdit = null,
    compact = false,
  }: {
    source: PreviewSource;
    path: string;
    info: SideInfo;
    name?: string;
    /** "Open with system app" — passed only on desktop-local lanes. */
    openWith?: (() => void) | null;
    /** Symlinks only: opens the target; the host passes it only when the
     * target resolves inside the workdir. */
    onOpenTarget?: (() => void) | null;
    /** SVG only: switch the host to the text editor for this path. */
    onEdit?: (() => void) | null;
    /** Tighter layout inside a diff row. */
    compact?: boolean;
  } = $props();

  const LOADS_BYTES: ReadonlySet<Renderer> = new Set<Renderer>([
    "image",
    "svg",
    "pdf",
    "audio",
    "video",
    "font",
    "editor",
  ]);

  const choice = $derived(chooseRenderer(info));
  const renderer = $derived(choice.renderer);

  let phase = $state<"loading" | "ready" | "error">("loading");
  let errorText = $state("");
  /** A renderer that loaded its bytes but could not show them. */
  let renderError = $state<string | null>(null);
  let url = $state<string | null>(null);
  let bytes = $state<Uint8Array | null>(null);
  let text = $state<string | null>(null);
  let viewSource = $state(false);
  let naturalSize = $state<{ w: number; h: number } | null>(null);
  let saving = $state(false);
  /** Read-only text above the editor limit shows as the fallback. */
  let overTextLimit = $state(false);

  const iconOpen = $derived(appIcon("open-in-new")!);
  const iconSave = $derived(appIcon("save")!);
  const iconEdit = $derived(appIcon("edit")!);
  const iconCode = $derived(appIcon("description")!);

  $effect(() => {
    const src = source;
    const target = path;
    const which = renderer;
    const mime = info.mime;
    let alive = true;
    let objectUrl: string | null = null;
    bytes = null;
    url = null;
    text = null;
    renderError = null;
    naturalSize = null;
    viewSource = false;
    overTextLimit = false;
    if (!LOADS_BYTES.has(which)) {
      phase = "ready";
      return;
    }
    phase = "loading";
    void (async () => {
      try {
        const data = await src.read(target);
        if (!alive) return;
        if (which === "editor") {
          if (data.length > EDITOR_MAX_BYTES) {
            overTextLimit = true;
          } else {
            overTextLimit = false;
            text = decodeText(data, mime);
          }
        } else if (which === "svg") {
          text = decodeTextLossy(data, mime);
          bytes = data;
          objectUrl = URL.createObjectURL(new Blob([data], { type: mime }));
          url = objectUrl;
        } else if (which === "pdf" || which === "font") {
          bytes = data;
        } else {
          objectUrl = URL.createObjectURL(new Blob([data], { type: mime }));
          url = objectUrl;
        }
        phase = "ready";
      } catch (err) {
        if (!alive) return;
        errorText = describeError(err);
        phase = "error";
      }
    })();
    return () => {
      alive = false;
      if (objectUrl !== null) URL.revokeObjectURL(objectUrl);
    };
  });

  const showFallback = $derived(
    renderer === "fallback" || phase === "error" || renderError !== null || overTextLimit,
  );
  const fallbackReason = $derived.by((): FallbackReason => {
    if (renderer === "editor" && overTextLimit) return "editor-limit";
    return choice.reason ?? "no-renderer";
  });

  const showSave = $derived(
    canSaveCopy() &&
      (info.size === null || info.size <= PREVIEW_MAX_BYTES) &&
      renderer !== "symlink",
  );

  async function saveCopy(): Promise<void> {
    if (saving) return;
    saving = true;
    try {
      await saveACopy(name, () => source.read(path));
    } finally {
      saving = false;
    }
  }

  function decodeFailed(): void {
    renderError = `This webview cannot decode ${info.mime} content.`;
  }
</script>

<div class="side flex h-full min-h-0 min-w-0 flex-col overflow-hidden bg-card">
  {#if showFallback}
    <div class="min-h-0 flex-1 overflow-auto">
      <FallbackPreview
        {source}
        {path}
        {info}
        {name}
        reason={fallbackReason}
        error={phase === "error" ? errorText : renderError}
        {openWith}
        {compact}
      />
    </div>
  {:else if renderer === "symlink"}
    <div class="grid min-h-0 flex-1 place-items-center overflow-auto p-ui-4" role="figure" aria-label="Symbolic link {name}">
      <SymlinkCard linkTarget={info.linkTarget} onOpenTarget={onOpenTarget ?? null} {compact} />
    </div>
  {:else if phase === "loading"}
    <p class="state m-auto inline-flex items-center gap-ui-4 text-ui-base text-muted-foreground" role="status"><Spinner class="size-3" role="presentation" aria-hidden="true" /> Loading {name}…</p>
  {:else}
    <div class="toolbar flex shrink-0 flex-wrap items-center gap-ui-3 border-b border-border px-ui-4 {compact ? 'py-1' : 'py-ui-3'} text-ui-micro text-muted-foreground">
      <span class="kind font-medium tracking-wide uppercase">{kindLabel(info.kind)}</span>
      <span class="meta font-mono">{info.mime}{info.size !== null ? ` · ${formatBytes(info.size)}` : ""}{naturalSize ? ` · ${naturalSize.w}×${naturalSize.h}` : ""}</span>
      <span class="grow"></span>
      {#if renderer === "svg"}
        {#if onEdit}
          <Button class="h-auto gap-ui-35 rounded-full px-3 py-1 text-ui-micro font-normal" variant="outline" type="button" onclick={onEdit}>
            <Icon icon={iconEdit} size={12} />
            Edit source
          </Button>
        {/if}
        <Toggle
          class="h-auto rounded-full border border-border px-3 py-1 font-normal text-ui-micro text-muted-foreground aria-pressed:border-transparent aria-pressed:text-foreground aria-pressed:bg-accent focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-primary focus-visible:ring-0"
          pressed={viewSource}
          onPressedChange={(next) => (viewSource = next)}
        >
          <Icon icon={iconCode} size={12} />
          Source
        </Toggle>
      {/if}
      {#if showSave}
        <Button class="h-auto gap-ui-35 rounded-full px-3 py-1 text-ui-micro font-normal" variant="outline" type="button" disabled={saving} onclick={saveCopy}>
          <Icon icon={iconSave} size={12} />
          Save a copy…
        </Button>
      {/if}
      {#if openWith !== null}
        <Button class="h-auto gap-ui-35 rounded-full px-3 py-1 text-ui-micro font-normal" variant="outline" type="button" onclick={openWith}>
          <Icon icon={iconOpen} size={12} />
          Open with system app
        </Button>
      {/if}
    </div>

    {#if renderer === "image" || (renderer === "svg" && !viewSource)}
      <!-- svelte-ignore a11y_img_redundant_alt -->
      <div class="stage grid min-h-0 flex-1 place-items-center overflow-auto p-ui-4 [background:repeating-conic-gradient(var(--muted)_0%_25%,var(--card)_0%_50%)] [background-position:50%] [background-size:16px_16px]">
        <img
          class="max-h-full max-w-full rounded-sm border border-border object-contain"
          src={url ?? undefined}
          alt={name}
          loading="eager"
          decoding="async"
          onload={(event) => {
            const el = event.currentTarget as HTMLImageElement;
            naturalSize = { w: el.naturalWidth, h: el.naturalHeight };
          }}
          onerror={decodeFailed}
        />
      </div>
    {:else if renderer === "svg"}
      <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
      <pre class="source m-0 min-h-0 flex-1 select-text overflow-auto p-ui-4 font-mono text-ui-micro leading-[1.5] text-foreground" tabindex="0" aria-label="SVG source of {name}">{text}</pre>
    {:else if renderer === "pdf" && bytes !== null}
      <PdfPreview bytes={bytes} onError={(message: string) => (renderError = message)} />
    {:else if renderer === "font" && bytes !== null}
      <FontPreview bytes={bytes} mime={info.mime} onError={(message: string) => (renderError = message)} />
    {:else if renderer === "audio" && url !== null}
      <div class="grid min-h-0 flex-1 place-items-center p-ui-6">
        <!-- svelte-ignore a11y_media_has_caption -->
        <audio class="w-full max-w-[36rem]" controls preload="metadata" src={url} aria-label="Audio {name}" onerror={decodeFailed}></audio>
      </div>
    {:else if renderer === "video" && url !== null}
      <div class="grid min-h-0 flex-1 place-items-center overflow-auto p-ui-4">
        <!-- svelte-ignore a11y_media_has_caption -->
        <video class="max-h-full max-w-full rounded-sm border border-border bg-black" controls preload="metadata" src={url} aria-label="Video {name}" onerror={decodeFailed}></video>
      </div>
    {:else if renderer === "editor"}
      <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
      <pre class="source m-0 min-h-0 flex-1 select-text overflow-auto p-ui-4 font-mono text-ui-micro leading-[1.5] text-foreground whitespace-pre-wrap break-words" tabindex="0" aria-label="Text of {name}">{text ?? ""}</pre>
    {/if}
  {/if}
</div>
