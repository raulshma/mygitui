<script lang="ts">
  /**
   * Browser-bundle "open repository folder" dialog: there is no native
   * folder picker outside Tauri (`pickFolder` returns null), so the
   * browser Client browses the SERVING Host's filesystem in-app via
   * the sessionless `host.listDir` op and opens the picked directory
   * as a tab (the browser transport routes every op to that Host and
   * auto-attaches the Session on `repo_open`). App.svelte owns the
   * `open` flag; the picker remounts per open (fresh root listing).
   */
  import * as Dialog from "$lib/components/ui/dialog/index.js";
  import HostPathPicker from "$lib/components/header/HostPathPicker.svelte";
  import { servingHostListDir } from "$lib/ipc/hosts";

  let {
    open = $bindable(false),
    onOpen,
    onCancel,
  }: {
    open?: boolean;
    onOpen: (path: string) => void;
    /** Fires once per open when dismissed without picking (Esc,
     * overlay click, picker's Cancel) — lets App resolve its
     * pending `pickFolder`-shaped promise with `null`. */
    onCancel?: () => void;
  } = $props();

  /** Set by a pick (or the cancel fire) so one open settles once. */
  let settled = false;
  $effect(() => {
    if (open) settled = false;
  });

  function close(): void {
    open = false;
    if (!settled) {
      settled = true;
      onCancel?.();
    }
  }
</script>

<Dialog.Root
  bind:open
  onOpenChange={(next) => {
    if (!next) close();
  }}
>
  <!-- svelte-ignore a11y_click_events_have_key_events -->
  <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
  <Dialog.Overlay
    class="scrim bg-black/50"
    role="presentation"
    onclick={(event) => {
      if (event.target === event.currentTarget) close();
    }}
  />
  <Dialog.Content
    class="dialog w-[min(34rem,calc(100vw-2rem))] max-w-none sm:max-w-none"
    role="dialog"
    aria-modal="true"
    aria-labelledby="open-folder-title"
    interactOutsideBehavior="ignore"
    onOpenAutoFocus={(event) => event.preventDefault()}
    onCloseAutoFocus={(event) => event.preventDefault()}
  >
    <Dialog.Header class="title-row">
      <Dialog.Title id="open-folder-title" class="title flex-1">
        Open repository folder
      </Dialog.Title>
    </Dialog.Header>
    <p class="m-0 text-sm text-muted-foreground">
      Choose a folder on the Host serving this page, or type its path.
    </p>
    {#if open}
      <HostPathPicker
        targetLabel="Host"
        startPath="/"
        leafName=""
        suffixMode="existing-folder"
        listDir={(path) => servingHostListDir(path)}
        onPick={(path) => {
          settled = true;
          close();
          onOpen(path);
        }}
        onCancel={close}
      />
    {/if}
  </Dialog.Content>
</Dialog.Root>
