<!--
  FallbackPreview — the one preview for content without a renderer, content
  that failed to load, or content over a cap (ADR 0020): a metadata card,
  the first 16 KiB as hex with a "Load more" step, "Save a copy…" (desktop),
  and — when the host passes `openWith` — "Open with system app". Nothing
  here decides *why* it is shown; `reason` / `error` come from the caller.
-->
<script lang="ts">
  import type { PreviewSource, SideInfo } from "$lib/preview/sources";
  import {
    EDITOR_MAX_BYTES,
    formatBytes,
    HEX_MAX_LOADED_BYTES,
    HEX_PAGE_BYTES,
    kindLabel,
    PREVIEW_MAX_BYTES,
    type FallbackReason,
  } from "$lib/preview/kind";
  import { canSaveCopy, saveACopy } from "$lib/preview/actions";
  import { describeError } from "$lib/errors";
  import { toast } from "$lib/toast";
  import { Spinner } from "$lib/components/ui/spinner/index.js";
  import { Button } from "$lib/components/ui/button/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import HexView from "./HexView.svelte";

  let {
    source,
    path,
    info,
    name,
    reason = "no-renderer",
    error = null,
    openWith = null,
    compact = false,
  }: {
    source: PreviewSource;
    path: string;
    info: SideInfo;
    /** File name for the save dialog and the card. */
    name: string;
    reason?: FallbackReason;
    /** Load-failure text; the card then explains the failure instead. */
    error?: string | null;
    /** "Open with system app" — passed only on desktop-local lanes. */
    openWith?: (() => void) | null;
    /** Tighter layout inside a diff row. */
    compact?: boolean;
  } = $props();

  const iconOpen = $derived(appIcon("open-in-new")!);
  const iconSave = $derived(appIcon("save")!);

  let hex = $state<Uint8Array | null>(null);
  let hexPhase = $state<"loading" | "ready" | "error">("loading");
  let hexError = $state("");
  /** No further page exists (end of content, the 1 MiB bound, or a failed page). */
  let hexDone = $state(false);
  let loadingMore = $state(false);
  let saving = $state(false);

  // First hex page: a range read, so it works for a file of any size on
  // every lane that pages (the worktree, a Machine file); a lane without
  // partial reads for this content (a packed blob over the cap, a PR blob
  // past its limit) reports why instead.
  $effect(() => {
    const src = source;
    const target = path;
    const size = info.size;
    let alive = true;
    hex = null;
    hexDone = false;
    hexError = "";
    hexPhase = "loading";
    void src.range(target, 0, HEX_PAGE_BYTES).then(
      (bytes) => {
        if (!alive) return;
        hex = bytes;
        hexDone = isLastPage(bytes.length, size);
        hexPhase = "ready";
      },
      (err: unknown) => {
        if (!alive) return;
        hexError = describeError(err);
        hexPhase = "error";
      },
    );
    return () => {
      alive = false;
    };
  });

  function isLastPage(pageBytes: number, size: number | null): boolean {
    return (
      pageBytes < HEX_PAGE_BYTES ||
      (size !== null && pageBytes >= size)
    );
  }

  async function loadMore(): Promise<void> {
    if (hex === null || loadingMore || hexDone) return;
    const loaded = hex.length;
    const size = info.size;
    loadingMore = true;
    try {
      const bytes = await source.range(path, loaded, HEX_PAGE_BYTES);
      const next = new Uint8Array(loaded + bytes.length);
      if (hex !== null) next.set(hex);
      next.set(bytes, loaded);
      hex = next;
      hexDone =
        bytes.length === 0 ||
        next.length >= HEX_MAX_LOADED_BYTES ||
        isLastPage(bytes.length, size);
    } catch (err) {
      toast(`Hex view: ${describeError(err)}`, { kind: "error" });
      hexDone = true;
    } finally {
      loadingMore = false;
    }
  }

  async function saveCopy(): Promise<void> {
    if (saving) return;
    saving = true;
    try {
      await saveACopy(name, () => source.read(path));
    } finally {
      saving = false;
    }
  }

  const size = $derived(info.size);
  const overCap = $derived(size !== null && size > PREVIEW_MAX_BYTES);
  const showSave = $derived(canSaveCopy() && !overCap);

  const heading = $derived.by(() => {
    if (error !== null) return "Could not load this file";
    if (reason === "over-cap") return "Too large to preview";
    if (reason === "editor-limit") return "Text file above the editor limit";
    if (info.kind === "binary") return "Binary file";
    if (info.kind === "archive") return "Archive";
    return "No inline preview";
  });

  const detail = $derived.by(() => {
    if (error !== null) return error;
    if (size === null) return "";
    if (reason === "over-cap") return `${formatBytes(size)} — the preview cap is ${formatBytes(PREVIEW_MAX_BYTES)}.`;
    if (reason === "editor-limit") {
      return `${formatBytes(size)} — the text editor opens files up to ${formatBytes(EDITOR_MAX_BYTES)}.`;
    }
    return "";
  });
</script>

<div class="fallback flex {compact ? 'flex-row flex-wrap items-start gap-ui-4' : 'flex-col items-center gap-ui-45'} {compact ? 'px-3 py-2' : 'p-6'} text-foreground" role="group" aria-label="{heading}: {name}">
  <div class="card flex flex-col items-start gap-ui-3 rounded-md border border-border bg-card px-[1.2rem] py-[0.9rem] {compact ? '' : 'text-center'}">
    <p class="m-0 text-sm font-medium">{heading}</p>
    <p class="m-0 font-mono text-ui-micro break-all text-muted-foreground">
      {name} · {kindLabel(info.kind)}{info.mime ? ` · ${info.mime}` : ""}{size !== null ? ` · ${formatBytes(size)}` : ""}
    </p>
    {#if detail !== ""}
      <p class="m-0 text-ui-meta text-muted-foreground">{detail}</p>
    {/if}
    <div class="actions flex flex-wrap items-center gap-ui-3">
      {#if showSave}
        <Button
          class="h-auto gap-ui-35 rounded-full px-3 py-1 text-ui-meta font-normal"
          variant="outline"
          type="button"
          disabled={saving}
          onclick={saveCopy}
        >
          <Icon icon={iconSave} size={14} />
          Save a copy…
        </Button>
      {/if}
      {#if openWith !== null}
        <Button
          class="h-auto gap-ui-35 rounded-full px-3 py-1 text-ui-meta font-normal"
          variant="outline"
          type="button"
          onclick={openWith}
        >
          <Icon icon={iconOpen} size={14} />
          Open with system app
        </Button>
      {/if}
    </div>
  </div>

  <div class="hexpane flex min-w-0 flex-1 flex-col gap-ui-2">
    {#if hexPhase === "loading"}
      <p class="state m-0 inline-flex items-center gap-ui-4 text-ui-micro text-muted-foreground" role="status"><Spinner class="size-3" role="presentation" aria-hidden="true" /> Reading bytes…</p>
    {:else if hexPhase === "error"}
      <p class="state m-0 text-ui-micro text-muted-foreground">No hex view on this lane: {hexError}</p>
    {:else if hex !== null}
      <HexView bytes={hex} label={`Hex view of ${name}`} />
      <div class="flex items-center gap-ui-3">
        {#if !hexDone}
          <Button
            class="h-auto rounded-full px-3 py-1 text-ui-micro font-normal"
            variant="outline"
            type="button"
            disabled={loadingMore}
            onclick={loadMore}
          >{loadingMore ? "Loading…" : "Load more"}</Button>
        {:else if hex.length >= HEX_MAX_LOADED_BYTES}
          <p class="m-0 text-ui-micro text-muted-foreground">Hex view stops at {formatBytes(HEX_MAX_LOADED_BYTES)}.</p>
        {/if}
        {#if hex.length > 0}
          <p class="m-0 text-ui-micro tabular-nums text-muted-foreground">{formatBytes(hex.length)} shown</p>
        {/if}
      </div>
    {/if}
  </div>
</div>
