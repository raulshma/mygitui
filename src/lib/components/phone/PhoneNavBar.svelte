<script lang="ts">
  /**
   * Phone bottom navigation (Material): the three root destinations.
   * Switching never builds history; a pushed detail screen hides the bar
   * (that screen has its own up arrow), which is why it reads
   * `phoneNav.inDetail` instead of taking a prop. Pads the gesture
   * navigation inset itself, and never less than half a rem: with
   * three-button navigation the inset is zero and the labels would sit
   * on the window edge.
   */
  import type { IconifyIcon } from "@iconify/types";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { dockBottom } from "$lib/layout/bottomDock.svelte";
  import { PHONE_TABS, phoneNav, type PhoneTab } from "$lib/layout/phoneNav.svelte";

  const icons = $derived(
    Object.fromEntries(PHONE_TABS.map((tab) => [tab.id, appIcon(tab.icon)!])) as Record<
      PhoneTab,
      IconifyIcon
    >,
  );
</script>

{#if !phoneNav.inDetail}
  <nav
    class="flex flex-none justify-around border-t border-border bg-background px-2 pt-2"
    style="padding-bottom: max(env(safe-area-inset-bottom, 0px), 0.5rem)"
    aria-label="Primary"
    data-testid="phone-nav-bar"
    use:dockBottom={true}
  >
    {#each PHONE_TABS as tab (tab.id)}
      {@const active = phoneNav.tab === tab.id}
      <button
        class="flex min-w-20 cursor-pointer flex-col items-center gap-0.5 rounded-full border-0 bg-transparent px-3 pt-2 pb-1.5 text-muted-foreground active:bg-muted"
        type="button"
        onclick={() => phoneNav.setTab(tab.id)}
        aria-current={active ? "page" : undefined}
        data-phone-tab={tab.id}
      >
        <span
          class="grid h-8 min-w-16 place-items-center rounded-full px-4 transition-colors {active
            ? 'bg-primary/15 text-primary-ink'
            : ''}"
        >
          <Icon icon={icons[tab.id]} size={24} />
        </span>
        <span class="text-xs leading-4 font-medium {active ? 'text-primary-ink' : ''}">
          {tab.label}
        </span>
      </button>
    {/each}
  </nav>
{/if}
