<!--
  MediaCompare — the old/new body of a binary-flagged diff entry whose
  host supplied preview sources (ADR 0020): each side's File kind (asked
  lazily via the source) picks the rendering. Media kinds render through
  the shared SidePreview panes, small binary/archive sides compare as
  hex with differing bytes marked, and anything else falls back to the
  per-side Fallback preview (SidePreview's fallback path). A side that
  does not exist (added/deleted) renders its labeled placeholder.
-->
<script lang="ts">
  import type { FileDiff } from "$lib/ipc/types";
  import type { DiffSources, SideInfo } from "$lib/preview/sources";
  import {
    HEX_COMPARE_MAX_BYTES,
    formatBytes,
    kindLabel,
  } from "$lib/preview/kind";
  import { describeError } from "$lib/errors";
  import { Spinner } from "$lib/components/ui/spinner/index.js";
  import { fileChangeKind, fileKindLabel, formatGitMode } from "./rowModel";
  import SidePreview from "$lib/components/preview/SidePreview.svelte";
  import HexView from "$lib/components/preview/HexView.svelte";

  let {
    file,
    sources,
    onOpenWithSystemApp = undefined,
  }: {
    file: FileDiff;
    sources: DiffSources;
    /** Per-side "Open with system app" (desktop-local lanes only). */
    onOpenWithSystemApp?: (side: "old" | "new") => (() => void) | null;
  } = $props();

  const oldPath = $derived(file.old_path ?? file.path);
  const change = $derived(fileChangeKind(file));

  let phase = $state<"loading" | "ready">("loading");
  let infoOld = $state<SideInfo | null>(null);
  let infoNew = $state<SideInfo | null>(null);
  let loadError = $state<string | null>(null);
  let hexOld = $state<Uint8Array | null>(null);
  let hexNew = $state<Uint8Array | null>(null);

  /** Both sides exist, are renderer-less binary-ish kinds, and are small
   * enough for a byte compare. */
  const hexMode = $derived(
    infoOld !== null &&
      infoNew !== null &&
      isHexComparePair(infoOld, infoNew) &&
      hexOld !== null &&
      hexNew !== null,
  );

  function isHexKind(kind: SideInfo["kind"]): boolean {
    return kind === "binary" || kind === "archive" || kind === "other";
  }

  function isHexComparePair(a: SideInfo, b: SideInfo): boolean {
    return (
      isHexKind(a.kind) &&
      isHexKind(b.kind) &&
      a.size !== null &&
      b.size !== null &&
      a.size <= HEX_COMPARE_MAX_BYTES &&
      b.size <= HEX_COMPARE_MAX_BYTES
    );
  }

  const marksOld = $derived(hexOld !== null && hexNew !== null ? diffMarks(hexOld, hexNew) : null);
  const marksNew = $derived(hexOld !== null && hexNew !== null ? diffMarks(hexNew, hexOld) : null);

  function diffMarks(a: Uint8Array, b: Uint8Array): Uint8Array {
    const marks = new Uint8Array(a.length);
    for (let i = 0; i < a.length; i++) {
      if (i >= b.length || a[i] !== b[i]) marks[i] = 1;
    }
    return marks;
  }

  $effect(() => {
    const srcs = sources;
    const path = file.path;
    const prev = file.old_path ?? file.path;
    let alive = true;
    phase = "loading";
    infoOld = null;
    infoNew = null;
    loadError = null;
    hexOld = null;
    hexNew = null;
    void (async () => {
      const [a, b] = await Promise.all([
        srcs.old.info(prev).catch(() => null),
        srcs.new.info(path).catch(() => null),
      ]);
      if (!alive) return;
      infoOld = a;
      infoNew = b;
      if (a === null && b === null) {
        // `info` rejects for a side without the path on repo lanes and
        // resolves null on the PR lane; both sides missing at once
        // means the lane itself failed (or the file vanished).
        phase = "ready";
        return;
      }
      const bothHex = a !== null && b !== null && isHexComparePair(a, b);
      if (bothHex) {
        try {
          const [ha, hb] = await Promise.all([
            srcs.old.range(prev, 0, a.size!),
            srcs.new.range(path, 0, b.size!),
          ]);
          if (!alive) return;
          hexOld = ha;
          hexNew = hb;
        } catch (err) {
          if (alive) loadError = describeError(err);
        }
      }
      if (alive) phase = "ready";
    })();
    return () => {
      alive = false;
    };
  });

  const missingOld = $derived(
    change === "added" || change === "untracked" ? "No old version" : "Old side unavailable",
  );
  const missingNew = $derived(
    change === "deleted" ? "No new version" : "New side unavailable",
  );

  function shortOid(oid: string | null | undefined): string | null {
    if (!oid) return null;
    return oid.length > 7 ? oid.slice(0, 7) : oid;
  }
</script>

<div class="media-compare flex h-full min-h-0 min-w-0 flex-col bg-card text-foreground" role="group" aria-label="Compare preview for {file.path}">
  <!-- Metadata strip is content chrome: only once a compare branch is
       actually rendering — never over the init loading state or the
       both-sides-unavailable error below. -->
  {#if phase === "ready" && (infoOld !== null || infoNew !== null)}
    <div class="meta flex shrink-0 flex-wrap items-center gap-x-ui-4 gap-y-1 border-b border-border px-3 py-1 font-mono text-ui-micro text-muted-foreground">
      <span class="font-sans font-medium tracking-wide uppercase">{fileKindLabel(change)}</span>
      {#if file.old_mode != null || file.new_mode != null}
        <span>{file.old_mode != null ? formatGitMode(file.old_mode) : "—"} → {file.new_mode != null ? formatGitMode(file.new_mode) : "—"}</span>
      {/if}
      {#if file.old_size != null || file.new_size != null}
        <span>{file.old_size != null ? formatBytes(file.old_size) : "—"} → {file.new_size != null ? formatBytes(file.new_size) : "—"}</span>
      {/if}
      {#if shortOid(file.old_oid) || shortOid(file.new_oid)}
        <span>{shortOid(file.old_oid) ?? "—"} → {shortOid(file.new_oid) ?? "—"}</span>
      {/if}
      {#if infoOld}<span>Old: {kindLabel(infoOld.kind)}{infoOld.mime ? ` · ${infoOld.mime}` : ""}</span>{/if}
      {#if infoNew}<span>New: {kindLabel(infoNew.kind)}{infoNew.mime ? ` · ${infoNew.mime}` : ""}</span>{/if}
    </div>
  {/if}

  {#if phase === "loading"}
    <p class="state m-auto inline-flex items-center gap-ui-4 text-ui-base text-muted-foreground" role="status"><Spinner class="size-3" role="presentation" aria-hidden="true" /> Loading preview…</p>
  {:else if infoOld === null && infoNew === null}
    <p class="state m-auto px-4 text-center text-ui-base text-muted-foreground">
      Preview unavailable on this lane{loadError ? `: ${loadError}` : "."}
    </p>
  {:else if hexMode && hexOld !== null && hexNew !== null}
    <div class="hexcompare grid min-h-0 flex-1 grid-cols-2 gap-0">
      <figure class="m-0 flex min-h-0 min-w-0 flex-col border-r border-border">
        <figcaption class="shrink-0 truncate border-b border-border px-3 py-1 font-mono text-ui-micro text-muted-foreground">Old — {oldPath}</figcaption>
        <div class="min-h-0 flex-1 overflow-auto p-3">
          <HexView bytes={hexOld} marks={marksOld} label={`Old hex view of ${oldPath}`} />
        </div>
      </figure>
      <figure class="m-0 flex min-h-0 min-w-0 flex-col">
        <figcaption class="shrink-0 truncate border-b border-border px-3 py-1 font-mono text-ui-micro text-muted-foreground">New — {file.path}</figcaption>
        <div class="min-h-0 flex-1 overflow-auto p-3">
          <HexView bytes={hexNew} marks={marksNew} label={`New hex view of ${file.path}`} />
        </div>
      </figure>
    </div>
  {:else}
    <div class="panes grid min-h-0 flex-1 grid-cols-2">
      <figure class="m-0 flex min-h-0 min-w-0 flex-col border-r border-border">
        <figcaption class="shrink-0 truncate border-b border-border px-3 py-1 font-mono text-ui-micro text-muted-foreground">Old — {oldPath}</figcaption>
        {#if infoOld !== null}
          <div class="min-h-0 flex-1">
            <SidePreview source={sources.old} path={oldPath} info={infoOld} name={oldPath} openWith={onOpenWithSystemApp?.("old") ?? null} compact />
          </div>
        {:else}
          <div class="m-3 grid min-h-12 flex-1 place-items-center rounded border border-dashed border-border bg-muted text-ui-base text-muted-foreground">{missingOld}</div>
        {/if}
      </figure>
      <figure class="m-0 flex min-h-0 min-w-0 flex-col">
        <figcaption class="shrink-0 truncate border-b border-border px-3 py-1 font-mono text-ui-micro text-muted-foreground">New — {file.path}</figcaption>
        {#if infoNew !== null}
          <div class="min-h-0 flex-1">
            <SidePreview source={sources.new} path={file.path} info={infoNew} name={file.path} openWith={onOpenWithSystemApp?.("new") ?? null} compact />
          </div>
        {:else}
          <div class="m-3 grid min-h-12 flex-1 place-items-center rounded border border-dashed border-border bg-muted text-ui-base text-muted-foreground">{missingNew}</div>
        {/if}
      </figure>
    </div>
  {/if}
</div>
