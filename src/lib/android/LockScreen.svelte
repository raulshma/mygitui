<script lang="ts">
  /**
   * App-lock gate overlay (Milestone 5, spec Q64). Shown by App.svelte
   * when the Android app returns from background with app lock on;
   * stays up until the system biometric prompt succeeds. Failures
   * (cancel, unavailable) keep the gate closed with a retry — the
   * app never unlocks on a failed authentication.
   */
  import { Button } from "$lib/components/ui/button/index.js";
  import { authenticateForUnlock } from "$lib/android/lock";

  let { onUnlocked }: { onUnlocked: () => void } = $props();

  let busy = $state(false);
  let error = $state("");

  async function unlock(): Promise<void> {
    busy = true;
    error = "";
    const result = await authenticateForUnlock();
    busy = false;
    if (result.authenticated) {
      onUnlocked();
      return;
    }
    error = result.unavailable
      ? "No biometric or device credential is set up on this device, so the app can't unlock. Add one in Android Settings, or turn off app lock from a desktop Client."
      : (result.error ?? "Authentication failed — try again.");
  }
</script>

<div
  class="fixed inset-0 z-[100] flex flex-col items-center justify-center gap-3 bg-background px-6 text-center"
  role="dialog"
  aria-modal="true"
  aria-label="App locked"
>
  <p class="text-base font-semibold">mygitui is locked</p>
  <p class="text-ui-base text-muted-foreground">
    Authenticate to continue on this device.
  </p>
  <Button disabled={busy} onclick={() => void unlock()}>
    {busy ? "Waiting for authentication…" : "Unlock"}
  </Button>
  {#if error}
    <p class="max-w-sm text-ui-base text-destructive" role="alert">{error}</p>
  {/if}
</div>
