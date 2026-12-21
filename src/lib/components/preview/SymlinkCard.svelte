<!--
  SymlinkCard — a symbolic link's target(s) (ADR 0020). A link is its own
  File kind and is never followed by a preview: the card shows the stored
  link text, the old → new pair on a diff, and offers "Open target" only
  where the host knows the target resolves inside the workdir (the File
  browser's stat says so; a diff knows only the text).
-->
<script lang="ts">
  import { Button } from "$lib/components/ui/button/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";

  let {
    linkTarget,
    oldTarget = null,
    onOpenTarget = undefined,
    compact = false,
  }: {
    /** The link's stored text on the new side (or the only side). */
    linkTarget: string;
    /** The old side's stored text when that side was a link too. */
    oldTarget?: string | null;
    /** Offered only when the target resolves inside the workdir. */
    onOpenTarget?: (() => void) | null;
    compact?: boolean;
  } = $props();

  const iconLink = $derived(appIcon("link")!);
  const iconOpen = $derived(appIcon("folder-open")!);
  const changed = $derived(oldTarget !== null && oldTarget !== linkTarget);
</script>

<div class="card inline-flex max-w-full flex-col items-start gap-ui-3 rounded-md border border-border bg-card px-[1.2rem] py-[0.9rem] {compact ? '' : 'min-w-[18rem]'}" role="group" aria-label="Symbolic link to {linkTarget}">
  <p class="m-0 inline-flex items-center gap-ui-3 text-sm font-medium text-foreground">
    <Icon icon={iconLink} size={14} />
    Symbolic link
  </p>
  {#if changed}
    <p class="m-0 flex flex-wrap items-center gap-ui-3 font-mono text-ui-micro">
      <span class="text-[var(--app-deleted)] bg-[var(--app-deleted-bg)] break-all">{oldTarget}</span>
      <span class="text-muted-foreground" aria-hidden="true">→</span>
      <span class="text-[var(--app-added)] bg-[var(--app-added-bg)] break-all">{linkTarget}</span>
    </p>
  {:else}
    <p class="m-0 break-all font-mono text-ui-micro text-muted-foreground">{linkTarget}</p>
  {/if}
  {#if onOpenTarget}
    <Button
      class="h-auto gap-ui-35 rounded-full px-3 py-1 text-ui-meta font-normal"
      variant="outline"
      type="button"
      onclick={onOpenTarget}
    >
      <Icon icon={iconOpen} size={14} />
      Open target
    </Button>
  {/if}
</div>
