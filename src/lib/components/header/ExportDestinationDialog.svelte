<script lang="ts">
  /**
   * ExportDestinationDialog — the App-mounted host for
   * {@link exportDestination} requests: shows the Host path picker in
   * the request's suffix mode (plain file name for export files,
   * whose daemon writers create files not intermediate folders;
   * multi-segment folder suffixes for worktree destinations; the
   * picked existing folder itself for copy-to-machine) and settles
   * the pending promise with the picked absolute path on the Host,
   * or `null` on cancel.
   */
  import * as Dialog from "$lib/components/ui/dialog/index.js";
  import HostPathPicker from "$lib/components/header/HostPathPicker.svelte";
  import { basenameOfHostPath } from "$lib/stores/hostClone";
  import { exportDestination } from "$lib/stores/exportDestination.svelte";

  const request = $derived(exportDestination.request);

  function cancel(): void {
    exportDestination.settle(null);
  }

  function onDialogKeydown(event: KeyboardEvent): void {
    if (event.key === "Escape") {
      event.preventDefault();
      cancel();
    }
  }
</script>

{#if request}
  <Dialog.Root
    open
    onOpenChange={(next) => {
      if (!next) cancel();
    }}
  >
    <!-- svelte-ignore a11y_click_events_have_key_events -->
    <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
    <Dialog.Overlay
      class="scrim bg-black/50"
      role="presentation"
      onclick={(event) => {
        if (event.target === event.currentTarget) cancel();
      }}
    />
    <Dialog.Content
      class="dialog max-h-[92vh] w-[min(32rem,calc(100vw-2rem))] max-w-none overflow-y-auto sm:max-w-none"
      role="dialog"
      aria-modal="true"
      aria-labelledby="export-destination-title"
      escapeKeydownBehavior="ignore"
      interactOutsideBehavior="ignore"
      onOpenAutoFocus={(event) => event.preventDefault()}
      onCloseAutoFocus={(event) => event.preventDefault()}
      onkeydown={onDialogKeydown}
    >
      <Dialog.Header class="title-row">
        <Dialog.Title id="export-destination-title" class="title flex-1">
          {request.title} on {request.label}
        </Dialog.Title>
      </Dialog.Header>

      <HostPathPicker
        hostId={request.hostId}
        targetLabel={request.label}
        startPath={request.suggestedPath}
        leafName={basenameOfHostPath(request.suggestedPath)}
        suffixMode={request.suffixMode ?? "file-name"}
        onPick={(path) => exportDestination.settle(path)}
        onCancel={cancel}
      />
    </Dialog.Content>
  </Dialog.Root>
{/if}
