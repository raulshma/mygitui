<script lang="ts">
  /**
   * Command-palette affordance: a ghost icon button (bolt glyph, the
   * palette's `app.palette` icon) in the title-bar status cluster and
   * the zero-tabs Overview header, so the Ctrl/Cmd+K surface is
   * discoverable without knowing the shortcut. The tooltip names the
   * EFFECTIVE binding (rebinds in Settings flow through), and the
   * click toggles the same overlay the keybind engine drives.
   */
  import { Button } from "$lib/components/ui/button/index.js";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { togglePalette } from "$lib/palette/palette.svelte";
  import { formatCombo, getBinding } from "$lib/palette/keybinds";

  const icon = $derived(appIcon("bolt")!);
  const combo = $derived(getBinding("app.palette"));
  const label = $derived(
    combo !== null
      ? `Command palette (${formatCombo(combo)})`
      : "Command palette",
  );
</script>

<Hint {label}>
  {#snippet child({ props })}
    <Button
      {...props}
      class="command-palette-button"
      variant="ghost"
      size="icon-sm"
      type="button"
      aria-label={label}
      onclick={() => togglePalette()}
    >
      <Icon {icon} size={16} />
    </Button>
  {/snippet}
</Hint>
