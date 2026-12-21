<script lang="ts">
  /**
   * Machine files screen (ADR 0011): top-level dual-pane file
   * manager across the Local Host, paired Hosts, and legacy Devices.
   * Panes, preview, editor tabs, and the transfers tray compose here;
   * per-pane logic lives in `MachinePane.svelte`, transfer
   * orchestration in `machineFilesStore`.
   *
   * Opening a file that lives in an already-open Checkout tab
   * activates that tab and opens the file there (one shared editor
   * buffer, Q27) instead of duplicating it in a machine editor tab.
   */
  import { onMount, untrack } from "svelte";
  import SplitPane from "$lib/components/layout/SplitPane.svelte";
  import { clampRatio } from "$lib/layout/layoutModel";
  import { readSplitRatio, writeSplitRatio } from "$lib/layout/splitPrefs";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Spinner } from "$lib/components/ui/spinner/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import MachinePane from "./MachinePane.svelte";
  import MachineTransfersTray from "./MachineTransfersTray.svelte";
  import FileEditor from "$lib/components/files/FileEditor.svelte";
  import { editorBufferKey } from "$lib/components/files/editorBufferRegistry";
  import {
    machineFilesStore,
    type MachineOption,
  } from "$lib/stores/machineFiles.svelte";
  import { machineFilesPrefs } from "$lib/stores/machineFilesPrefs.svelte";
  import { fileTransferStore } from "$lib/stores/fileTransfer.svelte";
  import { hostCheckouts } from "$lib/stores/hostCheckouts.svelte";
  import { remoteDevices, remoteDeviceTitle } from "$lib/stores/remoteDevices.svelte";
  import { tabStore } from "$lib/stores/tabs.svelte";
  import { hostsList, hostLocalStatus, type PairedHost } from "$lib/ipc/hosts";
  import { machineRead, machineReadRange, machineStat, machineWrite } from "$lib/machines/client";
  import {
    machineBasename,
    machineKey,
    machineRefForTab,
    sameMachine,
    type MachineEntry,
    type MachineRef,
  } from "$lib/machines/types";
  import { checkpointCreate } from "$lib/ipc/client";
  import type { FileMeta, FileTransferDirection, FileTransferPhase } from "$lib/ipc/types";
  import { isTauri } from "$lib/entry/dragdrop";
  import SidePreview from "$lib/components/preview/SidePreview.svelte";
  import {
    machineEntryInfo,
    machinePreviewSource,
    sniffedInfo,
  } from "$lib/preview/machineSource";
  import { EDITOR_MAX_BYTES, isEditableText } from "$lib/preview/kind";
  import { openWithSystemApp } from "$lib/preview/actions";
  import type { PreviewSource, SideInfo } from "$lib/preview/sources";
  import { emitUiEvent } from "$lib/palette/events";
  import { toast } from "$lib/toast";

  const iconClose = $derived(appIcon("close")!);
  const iconDevices = $derived(appIcon("devices")!);

  /** Legacy-peer head sample for the pre-`file_kind` sniff fallback. */
  const SNIFF_PAGE_BYTES = 8192;

  let hosts = $state<PairedHost[]>([]);
  let localLabel = $state("This machine");
  let splitRatio = $state(readSplitRatio("machine-files", 0.5));

  function onRatio(r: number): void {
    splitRatio = clampRatio(r);
    writeSplitRatio("machine-files", splitRatio);
  }

  function assembleMachines(): MachineOption[] {
    const desktop = isTauri();
    const out: MachineOption[] = [
      {
        ref: { kind: "local" },
        label: localLabel,
        detail: desktop ? "This machine" : "Desktop only",
        online: desktop,
        readonly: false,
      },
    ];
    for (const h of hosts) {
      const tabsOnHost = tabStore.tabs.filter((t) => t.hostId === h.host_id);
      const hasDriver = tabsOnHost.some((t) => t.sessionId);
      const readonly = tabsOnHost.length > 0 && !hasDriver;
      out.push({
        ref: { kind: "host", hostId: h.host_id },
        label: h.display_name || h.host_id,
        detail: readonly ? "Observer" : null,
        online: hostCheckouts.entries[h.host_id]?.online ?? false,
        readonly,
      });
    }
    for (const d of remoteDevices.devices) {
      out.push({
        ref: { kind: "device", deviceId: d.profile.id },
        label: remoteDeviceTitle(d.profile) ?? "Device",
        detail: desktop ? `${d.profile.username}@${d.profile.host}` : "Desktop only",
        online: desktop && d.status === "connected",
        readonly: false,
      });
    }
    return out;
  }

  $effect(() => {
    machineFilesStore.machines = assembleMachines();
  });

  // Durable transfer history (Q31): restore persisted machine
  // history into the shared store once, then mirror changes back.
  //
  // The write runs UNTRACKED: this effect reads prefs.transferHistory
  // (for stable `at` stamps), and writing it inside the tracked scope
  // re-triggered the effect on its own output — new array identity
  // every pass, `Date.now()` churn for not-yet-persisted ids — which
  // could spin the effect/render loop after a successful copy.
  let lastHistoryJson = "";
  $effect(() => {
    const machineHistory = fileTransferStore.history.filter((t) =>
      t.repo_id.startsWith("machine:"),
    );
    const atById = new Map(machineFilesPrefs.transferHistory.map((h) => [h.transferId, h.at]));
    const now = Date.now();
    const entries = machineHistory.map((t) => ({
      transferId: t.transfer_id,
      repoKey: t.repo_id,
      direction: t.direction,
      phase: t.phase,
      currentFile: t.current_file,
      bytesTransferred: t.bytes_transferred,
      totalBytes: t.total_bytes,
      filesCompleted: t.files_completed,
      totalFiles: t.total_files,
      pct: t.pct,
      error: t.error,
      destDir: t.dest_dir,
      createdPaths: t.created_paths,
      sourceLabel: t.sourceLabel,
      destLabel: t.destLabel,
      at: atById.get(t.transfer_id) ?? now,
      retry: machineFilesStore.jobResults[t.transfer_id]?.retryDescriptor ?? null,
    }));
    const json = JSON.stringify(entries);
    if (json !== lastHistoryJson) {
      lastHistoryJson = json;
      untrack(() => machineFilesPrefs.setTransferHistory(entries));
    }
  });

  onMount(async () => {
    fileTransferStore.start();
    if (fileTransferStore.history.length === 0 && machineFilesPrefs.transferHistory.length > 0) {
      fileTransferStore.history = machineFilesPrefs.transferHistory.map((h) => ({
        transfer_id: h.transferId,
        repo_id: h.repoKey,
        direction: h.direction as FileTransferDirection,
        phase: h.phase as FileTransferPhase,
        current_file: h.currentFile,
        bytes_transferred: h.bytesTransferred,
        total_bytes: h.totalBytes,
        files_completed: h.filesCompleted,
        total_files: h.totalFiles,
        pct: h.pct,
        done: true,
        error: h.error,
        dest_dir: h.destDir,
        created_paths: h.createdPaths,
        sourceLabel: h.sourceLabel,
        destLabel: h.destLabel,
      }));
      for (const h of machineFilesPrefs.transferHistory) {
        if (h.retry) machineFilesStore.registerRetryDescriptor(h.transferId, h.retry);
        machineFilesStore.restoreJobResult(h.transferId, {
          created: h.createdPaths,
          skipped: [],
          failed: h.error ? [{ path: h.currentFile, error: h.error }] : [],
          cancelled: h.phase === "cancelled",
          retryDescriptor: h.retry ?? undefined,
        });
      }
    }
    try {
      const list = await hostsList();
      hosts = list.hosts ?? [];
    } catch {
      hosts = [];
    }
    try {
      const status = await hostLocalStatus();
      if (status?.display_name) localLabel = status.display_name;
    } catch {
      // Keep the default label.
    }
    void remoteDevices.load().catch(() => undefined);
    void hostCheckouts.refreshAll(hosts).catch(() => undefined);
    await Promise.all([
      machineFilesStore.loadPane("left"),
      machineFilesStore.loadPane("right"),
    ]).catch(() => undefined);
  });

  // -- Checkout unification -----------------------------------------------------

  function checkoutTabFor(
    ref: MachineRef,
    path: string,
  ): { repoId: string; relPath: string } | null {
    for (const tab of tabStore.tabs) {
      if (tab.openError) continue;
      const tabRef = machineRefForTab(tab);
      if (!sameMachine(tabRef, ref)) continue;
      const root = tab.checkoutPath ?? (tab.deviceId || tab.hostId ? null : tab.root);
      if (!root) continue;
      if (path === root) return { repoId: tab.id, relPath: "" };
      if (path.startsWith(`${root}/`) || path.startsWith(`${root}\\`)) {
        return { repoId: tab.id, relPath: path.slice(root.length + 1).replace(/\\/g, "/") };
      }
    }
    return null;
  }

  async function openFile(ref: MachineRef, entry: MachineEntry, mode: "open" | "preview" | "edit"): Promise<void> {
    if (mode === "preview") {
      machineFilesStore.preview = { ref, path: entry.path };
      return;
    }
    // Unified buffer: a file inside an open Checkout tab opens there.
    const checkout = checkoutTabFor(ref, entry.path);
    if (checkout && checkout.relPath) {
      tabStore.setActive(checkout.repoId);
      emitUiEvent("files-open-path", { repoId: checkout.repoId, path: checkout.relPath });
      return;
    }
    // ADR 0020: the stat's classifier verdict decides edit vs preview —
    // editable UTF-8 text to the editor, everything else (media,
    // fallback kinds, UTF-16, over the editor limit) to the preview.
    // A legacy peer whose stat carries no `file_kind` falls back to
    // sniffing the first page, as before.
    try {
      const st = await machineStat(ref, entry.path);
      const info = machineEntryInfo(st);
      if (info) {
        const editable = isEditableText(info);
        if (!editable) {
          machineFilesStore.preview = { ref, path: entry.path };
          return;
        }
      } else {
        const head = await machineReadRange(ref, entry.path, 0, SNIFF_PAGE_BYTES);
        const sniffed = sniffedInfo(st, head);
        if (
          sniffed.kind !== "text" ||
          (st.size !== null && st.size > EDITOR_MAX_BYTES)
        ) {
          machineFilesStore.preview = { ref, path: entry.path };
          return;
        }
      }
    } catch {
      machineFilesStore.preview = { ref, path: entry.path };
      return;
    }
    machineFilesStore.preview = null;
    machineFilesStore.openEditor(ref, entry.path);
  }

  // -- Editor state ----------------------------------------------------------------

  let editorMetas = $state<Record<string, FileMeta | null>>({});
  const activeTab = $derived(
    machineFilesStore.editorTabs.find((t) => t.id === machineFilesStore.activeEditorId) ?? null,
  );

  $effect(() => {
    const tab = activeTab;
    if (!tab) return;
    if (editorMetas[tab.id] !== undefined) return;
    void (async () => {
      try {
        const st = await machineStat(tab.ref, tab.path);
        editorMetas = {
          ...editorMetas,
          [tab.id]: {
            path: tab.path,
            size: st.size ?? 0,
            kind: "text",
            readonly: st.readonly,
            mtime_ms: st.modified_ms ?? 0,
          },
        };
      } catch (err) {
        toast(String(err), { kind: "error" });
        machineFilesStore.closeEditor(tab.id);
      }
    })();
  });

  function editorIo(tabId: string) {
    const tab = machineFilesStore.editorTabs.find((t) => t.id === tabId)!;
    const checkout = checkoutTabFor(tab.ref, tab.path);
    return {
      read: () => machineRead(tab.ref, tab.path),
      write: async (bytes: Uint8Array, expected: number | null) => {
        const mode = editorMetas[tab.id] ? null : null;
        const saved = await machineWrite(tab.ref, tab.path, bytes, expected, mode);
        return { mtime_ms: saved.modified_ms ?? 0 };
      },
      stat: async () => {
        const st = await machineStat(tab.ref, tab.path);
        return { mtime_ms: st.modified_ms ?? 0 };
      },
      checkpoint:
        checkout && checkout.repoId
          ? async () => {
              await checkpointCreate(checkout.repoId, `edit-file: ${tab.path}`);
            }
          : undefined,
      readonly: machineFilesStore.isReadonly(tab.ref) || (editorMetas[tab.id]?.readonly ?? false),
    };
  }

  // -- Preview ----------------------------------------------------------------------
  // The shared ADR 0020 renderer set (SidePreview) over the machine
  // preview source: the stat classifies on the Machine itself, and a
  // legacy peer without `file_kind` sniffs the first page instead.

  let previewSource = $state<PreviewSource | null>(null);
  let previewInfo = $state<SideInfo | null>(null);
  let previewError = $state<string | null>(null);
  let previewToken = 0;

  $effect(() => {
    const preview = machineFilesStore.preview;
    const token = ++previewToken;
    previewSource = null;
    previewInfo = null;
    previewError = null;
    if (!preview) return;
    const source = machinePreviewSource(preview.ref);
    previewSource = source;
    void (async () => {
      try {
        const info = await source.info(preview.path);
        if (token !== previewToken) return;
        if (info) {
          previewInfo = info;
          return;
        }
        const entry = await machineStat(preview.ref, preview.path);
        if (token !== previewToken) return;
        const head = await source.range(preview.path, 0, SNIFF_PAGE_BYTES);
        if (token !== previewToken) return;
        previewInfo = sniffedInfo(entry, head);
      } catch (err) {
        if (token !== previewToken) return;
        previewError = String(err);
      }
    })();
  });

  /** "Open with system app" only for files on this machine (Local lane). */
  const previewOpenWith = $derived.by(() => {
    const preview = machineFilesStore.preview;
    if (!preview || preview.ref.kind !== "local") return null;
    const absolute = preview.path;
    return () => {
      void openWithSystemApp(absolute);
    };
  });

  function onWindowKeydown(event: KeyboardEvent): void {
    if (event.key !== "Escape") return;
    const target = event.target as HTMLElement | null;
    if (target && (target.tagName === "INPUT" || target.tagName === "TEXTAREA")) return;
    if (machineFilesStore.preview) machineFilesStore.preview = null;
  }
</script>

<svelte:window onkeydown={onWindowKeydown} />

<div class="machine-files flex h-full min-h-0 min-w-0 flex-1 flex-col bg-background text-foreground">
  <!-- Screen header -->
  <header class="flex flex-none items-center gap-2 border-b border-border bg-card px-3 py-2">
    <span class="text-primary-ink"><Icon icon={iconDevices} size={18} /></span>
    <h1 class="text-sm font-semibold tracking-[-0.01em]">Machine files</h1>
    {#if activeTab}
      <Button type="button" variant="ghost" size="xs" onclick={() => (machineFilesStore.activeEditorId = null)}>
        ← Back to files
      </Button>
    {/if}
    <span class="flex-1"></span>
    <div class="inline-flex items-center gap-1" role="group" aria-label="Pane layout">
      <Button
        type="button"
        size="xs"
        variant={machineFilesPrefs.collapsed === "none" ? "secondary" : "ghost"}
        onclick={() => machineFilesPrefs.setCollapsed("none")}
      >
        Both panes
      </Button>
      <Button
        type="button"
        size="xs"
        variant={machineFilesPrefs.collapsed === "right" ? "secondary" : "ghost"}
        onclick={() => machineFilesPrefs.setCollapsed("right")}
      >
        Left only
      </Button>
      <Button
        type="button"
        size="xs"
        variant={machineFilesPrefs.collapsed === "left" ? "secondary" : "ghost"}
        onclick={() => machineFilesPrefs.setCollapsed("left")}
      >
        Right only
      </Button>
    </div>
  </header>

  {#if activeTab}
    <!-- Editor surface (tabs replace the pane area; pane state preserved beneath) -->
    <div class="flex flex-none items-center gap-1 overflow-x-auto border-b border-border bg-muted/40 px-2 py-1" role="tablist" aria-label="Open files">
      {#each machineFilesStore.editorTabs as tab (tab.id)}
        <span
          class="inline-flex flex-none items-center gap-1 rounded px-2 py-1 text-ui-sm {tab.id === activeTab.id ? 'bg-background font-medium shadow-sm' : 'text-muted-foreground hover:bg-accent'}"
          role="presentation"
        >
          <button
            type="button"
            role="tab"
            aria-selected={tab.id === activeTab.id}
            class="max-w-56 truncate"
            title={`${machineFilesStore.machineLabel(tab.ref)}: ${tab.path}`}
            onclick={() => (machineFilesStore.activeEditorId = tab.id)}
          >
            {tab.dirty ? "● " : ""}{machineBasename(tab.path)}
          </button>
          <button
            type="button"
            aria-label={`Close ${machineBasename(tab.path)}`}
            class="rounded p-0.5 hover:bg-accent"
            onclick={() => machineFilesStore.closeEditor(tab.id)}
          >
            <Icon icon={iconClose} size={12} />
          </button>
        </span>
      {/each}
    </div>
    <div class="min-h-0 flex-1">
      {#each machineFilesStore.editorTabs as tab (tab.id)}
        <div class="h-full min-h-0" class:hidden={tab.id !== activeTab.id} role="presentation">
          {#if editorMetas[tab.id] === undefined || editorMetas[tab.id] === null}
            <p class="grid h-full place-content-center text-ui-sm text-muted-foreground" role="status">
              <span class="inline-flex items-center gap-2"><Spinner class="size-4" /> Opening {tab.path}…</span>
            </p>
          {:else}
            {#key tab.id}
              <FileEditor
                repoId=""
                bufferKey={editorBufferKey(machineKey(tab.ref), tab.path)}
                path={tab.path}
                meta={editorMetas[tab.id]!}
                bind:dirty={tab.dirty}
                io={editorIo(tab.id)}
                onSaved={() => {
                  void Promise.all([
                    machineFilesStore.loadPane("left"),
                    machineFilesStore.loadPane("right"),
                  ]).catch(() => undefined);
                }}
              />
            {/key}
          {/if}
        </div>
      {/each}
    </div>
  {:else}
    <div class="flex min-h-0 flex-1">
      <div class="flex min-h-0 min-w-0 flex-1">
        {#if machineFilesPrefs.collapsed === "left"}
          <MachinePane side="right" onOpenFile={openFile} />
        {:else if machineFilesPrefs.collapsed === "right"}
          <MachinePane side="left" onOpenFile={openFile} />
        {:else}
          <SplitPane axis="x" ratio={splitRatio} onRatio={onRatio} label="Resize machine panes">
            {#snippet a()}
              <MachinePane side="left" onOpenFile={openFile} />
            {/snippet}
            {#snippet b()}
              <MachinePane side="right" onOpenFile={openFile} />
            {/snippet}
          </SplitPane>
        {/if}
      </div>

      {#if machineFilesStore.preview}
        <aside class="flex w-80 flex-none flex-col border-l border-border bg-card" aria-label="Preview">
          <div class="flex items-center gap-2 border-b border-border px-2.5 py-2">
            <span class="min-w-0 flex-1 truncate text-ui-sm font-medium" title={machineFilesStore.preview.path}>
              {machineBasename(machineFilesStore.preview.path)}
            </span>
            <Button
              type="button"
              variant="ghost"
              size="icon-xs"
              aria-label="Close preview"
              onclick={() => (machineFilesStore.preview = null)}
            >
              <Icon icon={iconClose} size={14} />
            </Button>
          </div>
          <div class="min-h-0 flex-1 overflow-hidden">
            {#if previewError}
              <p class="p-2.5 text-ui-sm text-destructive [overflow-wrap:anywhere]">{previewError}</p>
            {:else if previewInfo === null || previewSource === null}
              <p class="inline-flex items-center gap-2 p-2.5 text-ui-sm text-muted-foreground"><Spinner class="size-4" /> Loading preview…</p>
            {:else}
              <SidePreview
                source={previewSource}
                path={machineFilesStore.preview.path}
                info={previewInfo}
                name={machineBasename(machineFilesStore.preview.path)}
                openWith={previewOpenWith}
                compact
              />
            {/if}
          </div>
          <div class="flex flex-none items-center gap-2 border-t border-border px-2.5 py-2">
            <span class="min-w-0 flex-1 truncate font-mono text-ui-micro text-muted-foreground" title={machineFilesStore.preview.path}>
              {machineFilesStore.preview.path}
            </span>
          </div>
        </aside>
      {/if}
    </div>
  {/if}

  <MachineTransfersTray />
</div>
