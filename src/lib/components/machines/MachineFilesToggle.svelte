<script lang="ts">
  /**
   * Header toggle for Machine files (ADR 0011), mirroring
   * OverviewToggle: enabling it leaves the Overview (mutually
   * exclusive top-level screens); the persisted flag lives in
   * `machineFilesPrefs`.
   */
  import { Button } from "$lib/components/ui/button/index.js";
  import * as Tooltip from "$lib/components/ui/tooltip/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { machineFilesPrefs } from "$lib/stores/machineFilesPrefs.svelte";
  import { overviewStore } from "$lib/overview/overviewStore.svelte";

  const icon = $derived(appIcon("devices")!);
  const label = $derived(
    machineFilesPrefs.enabled
      ? "Exit Machine files — back to the workspace"
      : "Machine files — browse files on all your machines",
  );

  function toggle(): void {
    if (machineFilesPrefs.enabled) {
      machineFilesPrefs.setEnabled(false);
    } else {
      overviewStore.disable();
      machineFilesPrefs.setEnabled(true);
    }
  }
</script>

<Tooltip.Provider>
  <Tooltip.Root>
    <Tooltip.Trigger aria-label={label}>
      {#snippet child({ props })}
        <Button
          {...props}
          class="machine-files-toggle{machineFilesPrefs.enabled ? ' text-primary-ink' : ''}"
          variant="ghost"
          size="icon-sm"
          type="button"
          aria-pressed={machineFilesPrefs.enabled}
          onclick={toggle}
        >
          <Icon {icon} size={16} />
        </Button>
      {/snippet}
    </Tooltip.Trigger>
    <Tooltip.Content>{label}</Tooltip.Content>
  </Tooltip.Root>
</Tooltip.Provider>
