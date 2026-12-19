<script lang="ts">
  /**
   * PwaChip — Browser Client install/update affordance (Milestone 3).
   * Self-hiding like UpdateChip: renders only when the browser has
   * offered installation (`beforeinstallprompt`) or an updated
   * service worker is waiting. The desktop/Tauri Client never shows
   * it (`initPwa` stays inert there). Compact mode (the tab-strip
   * trailing cluster) is icon + tooltip; the label stays a visible
   * text alternative in the tooltip.
   */
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import { Button } from "$lib/components/ui/button/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { applyUpdate, promptInstall, pwaState } from "$lib/pwa.svelte";
  import iconDownload from "@ktibow/iconset-material-symbols/download";
  import iconRestart from "@ktibow/iconset-material-symbols/restart-alt";

  let { compact = false }: { compact?: boolean } = $props();

  const update = $derived(pwaState.updateAvailable);
  const installable = $derived(pwaState.installable);

  const label = $derived(
    update
      ? "A new version of mygitui is ready — reload to apply"
      : "Install mygitui as an app",
  );

  function activate(): void {
    if (update) applyUpdate();
    else void promptInstall();
  }
</script>

{#if update || installable}
  <Hint label={label} side="bottom">
    {#snippet child()}
      <Button
        type="button"
        variant="ghost"
        size={compact ? "icon-sm" : "sm"}
        class="relative flex-none"
        aria-label={label}
        onclick={activate}
      >
        <Icon icon={update ? iconRestart : iconDownload} size={14} />
        {#if !compact}
          <span>{update ? "Update ready" : "Install app"}</span>
        {/if}
        {#if update}
          <span
            class="badge absolute -right-0.5 -top-0.5 size-1.5 animate-pulse rounded-full bg-primary"
          ></span>
        {/if}
      </Button>
    {/snippet}
  </Hint>
{/if}
