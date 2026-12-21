<!--
  FilePreview — one opened workdir file through the shared renderer set
  (ADR 0020): the SidePreview picks image / SVG (source toggle) / PDF /
  audio / video / font / read-only text / symlink card / Fallback
  preview from the classifier's verdict in `meta` (never the extension).
  Editable text and Markdown never reach here — FileWorkspace routes
  those to FileEditor; UTF-16 text and over-limit text preview
  read-only instead.
-->
<script lang="ts">
  import type { FileMeta } from "$lib/ipc/types";
  import { repoFilesAreLocal } from "$lib/ipc/client";
  import { normalizeKind } from "$lib/preview/kind";
  import { repoSideSource, type SideInfo } from "$lib/preview/sources";
  import { openWithSystemApp } from "$lib/preview/actions";
  import SidePreview from "$lib/components/preview/SidePreview.svelte";

  let {
    repoId,
    root,
    path,
    meta,
    onOpenFile = undefined,
    onEdit = undefined,
  }: {
    repoId: string;
    /** Worktree root (absolute, for the system-app handoff). */
    root: string;
    path: string;
    meta: FileMeta;
    /** Opens a workdir-relative target (symlink "Open target"). */
    onOpenFile?: (path: string) => void;
    /** SVG only: switch this file to the text editor. */
    onEdit?: () => void;
  } = $props();

  const source = $derived(repoSideSource(repoId, "worktree"));

  const info: SideInfo = $derived({
    kind: normalizeKind(meta.kind),
    mime: meta.mime ?? "application/octet-stream",
    size: meta.size,
    linkTarget: meta.link_target ?? "",
  });

  /** Desktop-local handoff only: a paired Host's files are not on this machine. */
  const openWith = $derived.by(() => {
    if (!repoFilesAreLocal(repoId)) return null;
    const absolute = `${root}/${path}`;
    return () => {
      void openWithSystemApp(absolute);
    };
  });

  /** Offered only when the stat resolved the whole chain inside the workdir. */
  const openTarget = $derived.by(() => {
    const target = meta.target_path;
    if (!target || !onOpenFile) return null;
    return () => onOpenFile(target);
  });
</script>

<div class="preview flex h-full min-h-0 flex-col bg-card" role="figure" aria-label="Preview of {path}">
  <SidePreview
    {source}
    {path}
    {info}
    name={path}
    {openWith}
    onOpenTarget={openTarget}
    onEdit={onEdit ?? null}
  />
</div>
