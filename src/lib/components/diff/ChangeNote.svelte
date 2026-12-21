<!--
  ChangeNote — the hunk-less body of a diff entry (ADR 0020): what the
  FileDiff change metadata says when there are no text hunks to show.
  Submodule moves name both commits, symlink/typechange entries reuse
  the SymlinkCard, mode-only changes name both modes, and anything else
  (rename-only, empty adds) says so in words. Pure rendering of the
  payload — no content is read.
-->
<script lang="ts">
  import type { FileDiff } from "$lib/ipc/types";
  import { formatBytes } from "$lib/preview/kind";
  import {
    fileChangeKind,
    fileKindLabel,
    formatGitMode,
    isSymlinkChange,
    modeTypeLabel,
  } from "./rowModel";
  import SymlinkCard from "$lib/components/preview/SymlinkCard.svelte";

  let { file }: { file: FileDiff } = $props();

  const change = $derived(fileChangeKind(file));
  const submodule = $derived(file.submodule ?? null);
  const symlink = $derived(isSymlinkChange(file));
  const oldType = $derived(modeTypeLabel(file.old_mode));
  const newType = $derived(modeTypeLabel(file.new_mode));
  const typeChanged = $derived(
    oldType !== null && newType !== null && oldType !== newType,
  );
  const modeChanged = $derived(
    file.old_mode != null && file.new_mode != null && file.old_mode !== file.new_mode,
  );
  const emptyAdd = $derived(
    file.hunks.length === 0 &&
      (file.new_size === 0 || (change === "added" && file.new_size == null && file.old_size == null)),
  );

  function shortOid(oid: string): string {
    return oid.length > 12 ? `${oid.slice(0, 12)}…` : oid;
  }
</script>

<div
  class="change-note flex h-full min-h-0 flex-col items-start justify-center gap-ui-2 overflow-auto px-4 py-2"
  role="group"
  aria-label="{fileKindLabel(change)}: {file.path}"
>
  {#if submodule}
    <p class="m-0 flex flex-wrap items-center gap-ui-3 text-ui-base" role="figure" aria-label="Submodule commit change for {file.path}">
      <span class="font-medium">Submodule</span>
      {#if submodule.old_commit !== null && submodule.new_commit !== null}
        <span class="rounded-[3px] bg-[var(--app-deleted-bg)] px-1 font-mono text-ui-micro text-[var(--app-deleted)]">{shortOid(submodule.old_commit)}</span>
        <span class="text-muted-foreground" aria-hidden="true">→</span>
        <span class="rounded-[3px] bg-[var(--app-added-bg)] px-1 font-mono text-ui-micro text-[var(--app-added)]">{shortOid(submodule.new_commit)}</span>
      {:else if submodule.new_commit !== null}
        <span class="text-muted-foreground">added at</span>
        <span class="rounded-[3px] bg-[var(--app-added-bg)] px-1 font-mono text-ui-micro text-[var(--app-added)]">{shortOid(submodule.new_commit)}</span>
      {:else if submodule.old_commit !== null}
        <span class="text-muted-foreground">removed (was at</span>
        <span class="rounded-[3px] bg-[var(--app-deleted-bg)] px-1 font-mono text-ui-micro text-[var(--app-deleted)]">{shortOid(submodule.old_commit)}</span>
        <span class="text-muted-foreground">)</span>
      {/if}
    </p>
  {/if}

  {#if symlink}
    <SymlinkCard
      linkTarget={file.link_target ?? ""}
      oldTarget={file.old_link_target ?? null}
      compact
    />
  {/if}

  {#if typeChanged}
    <p class="m-0 text-ui-meta text-muted-foreground">
      Type changed: <span class="font-mono">{oldType}</span>
      <span aria-hidden="true">→</span>
      <span class="font-mono">{newType}</span>
    </p>
  {/if}

  {#if modeChanged}
    <p class="m-0 font-mono text-ui-meta text-muted-foreground">
      Mode {formatGitMode(file.old_mode!)} → {formatGitMode(file.new_mode!)}
    </p>
  {/if}

  {#if file.hunks.length === 0 && !submodule && !symlink && !typeChanged && !modeChanged}
    <p class="m-0 text-ui-meta text-muted-foreground">
      {#if emptyAdd}
        {fileKindLabel(change)} — empty file.
      {:else}
        {fileKindLabel(change)} — no content changes.
      {/if}
    </p>
  {/if}

  {#if (file.old_size != null || file.new_size != null) && file.submodule == null}
    <p class="m-0 font-mono text-ui-micro text-muted-foreground">
      {#if file.old_size != null}{formatBytes(file.old_size)}{:else}—{/if}
      <span aria-hidden="true">→</span>
      {#if file.new_size != null}{formatBytes(file.new_size)}{:else}—{/if}
    </p>
  {/if}
</div>
