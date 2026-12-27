<!--
  ContextMenu (M9 F1) — the single global right-click menu.

  State lives in `contextMenuStore.svelte` (unchanged public API); this
  component renders it through bits-ui's DropdownMenu primitives in
  controlled mode (`open` follows the store). A virtual anchor at the
  stored pointer position replaces a real trigger: the floating engine
  positions the menu there and collision-flips/clamps it to the viewport
  (replacing the old manual clamp pass). Keyboard: ArrowUp/Down move,
  Home/End jump, Enter/Space run, Escape closes — all handled by the
  primitive; focus returns to the opener via the captured
  `document.activeElement`. Clicking elsewhere closes (the layer's
  outside-pointerdown behavior); a window blur closes too.
-->
<script lang="ts">
  import * as DropdownMenu from "$lib/components/ui/dropdown-menu/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import {
    contextMenu,
    isSeparator,
    type MenuItem,
  } from "./contextMenuStore.svelte";

  let restoreFocusTo: Element | null = null;

  /** Virtual anchor at the store's pointer position (measured lazily). */
  const anchor = {
    getBoundingClientRect: () => ({
      x: contextMenu.x,
      y: contextMenu.y,
      top: contextMenu.y,
      left: contextMenu.x,
      bottom: contextMenu.y,
      right: contextMenu.x,
      width: 0,
      height: 0,
      toJSON: () => ({}),
    }),
  };

  function close(): void {
    contextMenu.hide();
    if (restoreFocusTo instanceof HTMLElement) restoreFocusTo.focus();
    restoreFocusTo = null;
  }

  /** Item activation: close first (restore opener focus), then run. */
  function run(item: MenuItem): void {
    close();
    item.run();
  }

  /** Every bits-ui close path (outside press, Escape, selection) lands here. */
  function onOpenChange(next: boolean): void {
    if (!next) close();
  }

  /**
   * Focus stays with the opener; the primitive's own auto-focus (it would
   * target the non-existent trigger) is suppressed.
   */
  function onCloseAutoFocus(event: Event): void {
    event.preventDefault();
    if (restoreFocusTo instanceof HTMLElement) restoreFocusTo.focus();
    restoreFocusTo = null;
  }

  /** Remember the opener whenever the menu opens. */
  $effect(() => {
    if (contextMenu.open) {
      restoreFocusTo = document.activeElement;
    }
  });

  /**
   * Enter on the roving-focused item. Bits-UI normally synthesizes a click
   * from the item's own keydown handler, but under WebKitGTK that path only
   * closes the menu; handling the focused item at capture time keeps Enter
   * activation reliable in every webview (buttons inside items — the
   * trailing action — keep their native Enter behavior).
   */
  function onMenuEnter(event: KeyboardEvent): void {
    if (event.key !== "Enter" || event.defaultPrevented) return;
    const target = event.target;
    if (!(target instanceof HTMLElement)) return;
    if (target.closest("button, input, textarea, select, [contenteditable]")) return;
    const itemEl = target.closest<HTMLElement>('[data-slot="dropdown-menu-item"]');
    if (!itemEl) return;
    const content = itemEl.closest('[data-slot="dropdown-menu-content"]');
    if (!content) return;
    const items = Array.from(
      content.querySelectorAll<HTMLElement>('[data-slot="dropdown-menu-item"]'),
    );
    const entry = contextMenu.entries.filter((e) => !isSeparator(e))[items.indexOf(itemEl)];
    if (!entry || isSeparator(entry) || entry.disabled) return;
    event.preventDefault();
    event.stopImmediatePropagation();
    run(entry);
  }

  $effect(() => {
    if (!contextMenu.open) return;
    window.addEventListener("keydown", onMenuEnter, true);
    return () => window.removeEventListener("keydown", onMenuEnter, true);
  });

  /** Entry-local trailing action (e.g. pin); does not trigger the entry. */
  function runAction(entry: MenuItem, event: Event): void {
    event.preventDefault();
    event.stopPropagation();
    if (entry.disabled || !entry.action) return;
    close();
    entry.action.run();
  }
</script>

<svelte:window onblur={() => contextMenu.open && close()} />

<DropdownMenu.Root open={contextMenu.open} {onOpenChange}>
  <DropdownMenu.Content
    customAnchor={anchor}
    align={contextMenu.align}
    class={contextMenu.entries.some((e) => !isSeparator(e) && e.detail)
      ? "menu z-1000 w-96 max-w-[calc(100vw-1rem)]"
      : "menu z-1000 w-auto min-w-44 max-w-80"}
    {onCloseAutoFocus}
  >
    {#each contextMenu.entries as entry, index (!isSeparator(entry) && entry.detail ? entry.id : index)}
      {#if isSeparator(entry)}
        <DropdownMenu.Separator />
      {:else}
        {#if entry.heading}
          <DropdownMenu.Label class="flex items-center gap-2 text-sm font-semibold text-foreground">
            {#if entry.headingIcon}<Icon icon={entry.headingIcon} size={16} />{/if}
            <span class="min-w-0 truncate" title={entry.heading}>{entry.heading}</span>
          </DropdownMenu.Label>
        {/if}
        <DropdownMenu.Item
          aria-label={entry.ariaLabel}
          aria-current={entry.current ? "true" : undefined}
          class={entry.current ? "data-disabled:pointer-events-auto data-disabled:opacity-100" : undefined}
          title={entry.title}
          variant={entry.danger ? "destructive" : "default"}
          disabled={entry.disabled}
          onSelect={() => run(entry)}
        >
          {#if entry.icon}
            <span class="icon inline-flex shrink-0" aria-hidden="true">
              <Icon icon={entry.icon} />
            </span>
          {/if}
          {#if entry.detail}
            <span class="min-w-0 flex-1" title={entry.title ? undefined : entry.detail}>
              <span class="flex items-center gap-2">
                <span class="label min-w-0 flex-1 truncate font-medium">{entry.label}</span>
                {#if entry.badge}
                  <span class="shrink-0 rounded bg-secondary px-1.5 py-0.5 text-xs text-secondary-foreground">{entry.badge}</span>
                {/if}
              </span>
              <span class="flex items-center gap-2 text-xs">
                <span class="min-w-0 flex-1 truncate text-muted-foreground">{entry.detail}</span>
                {#if entry.current}<span class="shrink-0 font-medium text-primary">✓ Current</span>{/if}
              </span>
            </span>
          {:else}
            <span class="label min-w-0 flex-1 overflow-hidden text-ellipsis" title={entry.label}>{entry.label}</span>
          {/if}
          {#if entry.action}
            {@const action = entry.action}
            <Hint label={action.label} side="left">
              {#snippet child({ props })}
                <button
                  {...props}
                  type="button"
                  class="entry-action -mr-1.5 inline-flex size-6 shrink-0 cursor-pointer items-center justify-center rounded-sm border-0 bg-transparent p-0 text-xs text-inherit [font:inherit] opacity-65 hover:bg-accent hover:opacity-100 focus-visible:bg-accent focus-visible:opacity-100 focus-visible:outline-2 focus-visible:outline-offset-[-2px] focus-visible:outline-ring group-data-[disabled]/dropdown-menu-item:pointer-events-none group-data-[disabled]/dropdown-menu-item:opacity-30"
                  aria-label={action.label}
                  onclick={(event) => runAction(entry, event)}
                  onkeydown={(event) => {
                    if (event.key === "Enter" || event.key === " ") {
                      runAction(entry, event);
                    }
                  }}
                >
                  {#if action.icon}
                    <Icon icon={action.icon} />
                  {:else}
                    {action.label}
                  {/if}
                </button>
              {/snippet}
            </Hint>
          {/if}
        </DropdownMenu.Item>
      {/if}
    {/each}
  </DropdownMenu.Content>
</DropdownMenu.Root>
