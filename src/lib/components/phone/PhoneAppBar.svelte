<script lang="ts">
  /**
   * Phone top app bar: the screen's title, an optional up arrow and a
   * row of touch actions. It pads the status bar itself
   * (`env(safe-area-inset-top)`), so the phone shell draws edge to edge
   * behind the system bars. The up arrow and the system Back button run
   * the same `onBack` — there is no screen where the two differ.
   */
  import type { Snippet } from "svelte";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";

  let {
    title,
    backLabel = "Back",
    onBack,
    onTitleClick,
    actions,
  }: {
    title: string;
    backLabel?: string;
    /** Shows the up arrow; it runs the same action as system Back. */
    onBack?: () => void;
    /** Makes the title a button (a switcher: repository, folder, account…). */
    onTitleClick?: () => void;
    /** Actions, right-aligned (44px touch targets). */
    actions?: Snippet;
  } = $props();

  const iconBack = $derived(appIcon("arrow-back-rounded")!);
  // `chevron-down` is the semantic name; its Material glyph is the
  // title-dropdown arrow.
  const iconExpand = $derived(appIcon("chevron-down")!);
</script>

<header class="flex min-h-16 flex-none items-center gap-1 px-1 pb-1" style="padding-top: env(safe-area-inset-top, 0px)">
  {#if onBack}
    <button
      class="grid size-12 flex-none place-items-center rounded-full bg-transparent text-foreground active:bg-muted"
      type="button"
      onclick={onBack}
      aria-label={backLabel}
    >
      <Icon icon={iconBack} size={24} />
    </button>
  {/if}
  <div class="min-w-0 flex-1 px-2">
    {#if onTitleClick}
      <button
        class="flex max-w-full cursor-pointer items-center gap-1 rounded-lg border-0 bg-transparent p-0 text-foreground active:opacity-70"
        type="button"
        onclick={onTitleClick}
        aria-haspopup="dialog"
      >
        <span class="truncate text-[1.125rem] leading-7 font-medium">{title}</span>
        <Icon icon={iconExpand} size={22} />
      </button>
    {:else}
      <h1 class="m-0 truncate text-[1.125rem] leading-7 font-medium text-foreground">{title}</h1>
    {/if}
  </div>
  {#if actions}
    {@render actions()}
  {/if}
</header>
