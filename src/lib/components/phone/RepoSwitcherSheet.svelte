<script lang="ts">
  /**
   * Repository switcher sheet (phone): the open repository tabs plus
   * "All repositories". The repo screen's app-bar title opens it — the
   * phone has no tab strip. Switching is instant (the workspaces stay
   * mounted); "All repositories" leaves the repository screen for Home.
   */
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import BottomSheet from "./BottomSheet.svelte";
  import { tabStore } from "$lib/stores/tabs.svelte";

  let { open = $bindable(false) }: { open?: boolean } = $props();

  const icon = $derived({
    repo: appIcon("folder-code")!,
    home: appIcon("home-rounded")!,
    check: appIcon("check")!,
  });

  function choose(id: string): void {
    tabStore.setActive(id);
    open = false;
  }

  function all(): void {
    tabStore.showRecentRepos();
    open = false;
  }
</script>

<BottomSheet bind:open title="Repositories">
  <div class="flex flex-col">
    <button
      class="flex w-full cursor-pointer items-center gap-4 rounded-2xl border-0 bg-transparent px-3 py-3 text-left text-foreground active:bg-muted"
      type="button"
      onclick={all}
      data-testid="phone-switcher-all"
    >
      <span class="grid size-11 flex-none place-items-center rounded-full bg-primary/10 text-primary-ink" aria-hidden="true">
        <Icon icon={icon.home} size={22} />
      </span>
      <span class="flex min-w-0 flex-1 flex-col gap-0.5">
        <span class="text-[1rem] leading-5 font-medium">All repositories</span>
        <span class="text-sm text-muted-foreground">
          {tabStore.tabs.length === 0 ? "Nothing is open" : "Leave the repository screen"}
        </span>
      </span>
    </button>
    {#each tabStore.tabs as tab (tab.id)}
      <button
        class="flex w-full cursor-pointer items-center gap-4 rounded-2xl border-0 bg-transparent px-3 py-3 text-left text-foreground active:bg-muted"
        type="button"
        onclick={() => choose(tab.id)}
        aria-current={tab.id === tabStore.activeId ? "true" : undefined}
        data-testid="phone-switcher-tab"
      >
        <span class="grid size-11 flex-none place-items-center rounded-full bg-primary/10 text-primary-ink" aria-hidden="true">
          <Icon icon={icon.repo} size={22} />
        </span>
        <span class="flex min-w-0 flex-1 flex-col gap-0.5">
          <span class="truncate text-[1rem] leading-5 font-medium">{tab.name}</span>
          <span class="truncate font-mono text-xs text-muted-foreground">{tab.root}</span>
        </span>
        {#if tab.id === tabStore.activeId}
          <span class="flex-none text-primary"><Icon icon={icon.check} size={20} /></span>
        {/if}
      </button>
    {/each}
  </div>
</BottomSheet>
