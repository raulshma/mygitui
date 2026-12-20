<script lang="ts">
  /**
   * Bottom sheet: the phone's dialog. Built on the vaul drawer the
   * desktop shell already styles (drag handle, scrim, Escape/drag-to-
   * dismiss), flush with the screen's bottom edge instead of the
   * floating inset card. Escape — and so system Back — closes it.
   */
  import type { Snippet } from "svelte";
  import {
    Drawer,
    DrawerContent,
    DrawerDescription,
    DrawerFooter,
    DrawerHeader,
    DrawerTitle,
  } from "$lib/components/ui/drawer/index.js";

  let {
    open = $bindable(false),
    title = "",
    description = null,
    children,
    footer = null,
  }: {
    open?: boolean;
    title?: string;
    description?: string | null;
    children: Snippet;
    /** Sticky bottom row (primary actions). */
    footer?: Snippet | null;
  } = $props();
</script>

<Drawer bind:open shouldScaleBackground={false}>
  <DrawerContent
    class="mx-auto max-w-xl before:inset-x-0 before:bottom-0 before:rounded-b-none"
    data-testid="phone-sheet"
  >
    {#if title !== ""}
      <DrawerHeader class="text-left">
        <DrawerTitle>{title}</DrawerTitle>
        {#if description}
          <DrawerDescription class="text-left">{description}</DrawerDescription>
        {/if}
      </DrawerHeader>
    {/if}
    <div class="max-h-[70dvh] overflow-y-auto px-1 pb-[max(0.5rem,env(safe-area-inset-bottom,0px))]">
      {@render children()}
    </div>
    {#if footer}
      <DrawerFooter class="px-1 pb-[max(0.25rem,env(safe-area-inset-bottom,0px))] pt-2">
        {@render footer()}
      </DrawerFooter>
    {/if}
  </DrawerContent>
</Drawer>
