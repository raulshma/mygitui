<!--
  FileWorkspace — the center-pane tab strip + bodies for the open-file
  set (RepoView owns the state; this component is the view, mirroring the
  EditorPane split: stateless shell, per-file editors keep their own
  state).

  Interaction model (VS Code-style):
  - One tab per open file: icon, name, dirty dot, close button,
    middle-click closes, click activates.
  - All open files stay MOUNTED (inactive panes are display:none) so
    scroll position / undo history / dirty buffers survive tab switches.
  - Editable UTF-8 text and Markdown render FileEditor (CodeMirror,
    lazy-loaded); every other File kind renders FilePreview (the shared
    ADR 0020 renderer set); UTF-16 text previews read-only.
  - Closing a dirty tab asks Save / Don't save / Esc-cancel first; Save
    delegates to that editor's exported `save()`.
  - Header actions live OUTSIDE the scrolling strip (pinned at the right
    edge, icon-only): Diff cross-link (working-copy diff for the active
    file), wrap toggle, Close-all — visible no matter how many tabs are
    open. Close-all asks first while files have unsaved edits (kept-dirty
    semantics never change); a "Don't ask again" checkbox persists the
    opt-out via editorPrefs.
-->
<script lang="ts">
  import type { FileMeta } from "$lib/ipc/types";
  import FileEditor from "./FileEditor.svelte";
  import FilePreview from "./FilePreview.svelte";
  import DialogShell from "$lib/components/safety/DialogShell.svelte";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Checkbox } from "$lib/components/ui/checkbox/index.js";
  import { Spinner } from "$lib/components/ui/spinner/index.js";
  import { Toggle } from "$lib/components/ui/toggle/index.js";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { fileIconForPath, fileIconColorForPath } from "$lib/components/icons/fileIcons";
  import { fileIconPreferences } from "$lib/components/icons/fileIconPreferences.svelte";
  import { showMenuAt, type MenuEntry } from "$lib/components/menu/contextMenuStore.svelte";
  import { onUiEvent } from "$lib/palette/events";
  import { editorPrefs } from "./editorPrefs.svelte";
  import { editorBufferKey } from "./editorBufferRegistry";
  import { tabStore } from "$lib/stores/tabs.svelte";
  import { machineKey, machineRefForTab } from "$lib/machines/types";
  import { isHtmlPath, isMarkdownPath } from "./markdownPath";
  import { renderedPrefs } from "$lib/preview/renderedPref.svelte";
  import { isEditableText } from "$lib/preview/kind";
  import { toast } from "$lib/toast";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import EmptyState from "../layout/EmptyState.svelte";
  import UnifiedTabStrip from "$lib/components/layout/UnifiedTabStrip.svelte";
  import type { RevealRequest } from "./reveal";

  /** One open file (RepoView state). */
  export interface OpenFileInfo {
    path: string;
    dirty: boolean;
    /** Fresh stat at open time; null while the stat round-trip runs. */
    meta: FileMeta | null;
  }

  /**
   * Capture API the workspace attaches for its owner (RepoView): the
   * pull-based half of workspace-session persistence — dirty editor doc
   * text is read at repo-switch time, while the editors are still mounted.
   */
  export interface WorkspaceCapture {
    /** Current CodeMirror doc text per dirty open file (buffer capture). */
    dirtyDocs(): Record<string, string>;
  }

  /** Editor API captured via bind:this per open file. */
  interface EditorApi {
    save(): Promise<boolean>;
    reload(): Promise<void>;
    getDocText(): string;
    getScrollTop(): number;
    applyDesiredScroll(): void;
    find(): void;
  }

  let {
    repoId,
    root,
    openFiles,
    active = null,
    visible = true,
    initialDocs = null,
    initialScrolls = null,
    onScroll = undefined,
    attach = undefined,
    onActivate,
    onClose,
    onMutated = undefined,
    onOpenDiff = undefined,
    reveal = null,
    onRevealHandled = undefined,
  }: {
    repoId: string;
    /** Worktree root (absolute). */
    root: string;
    openFiles: OpenFileInfo[];
    active: string | null;
    /** False while another center view covers a retained workspace. */
    visible?: boolean;
    /**
     * Workspace-session restore seed: dirty-buffer doc text per path,
     * applied by an editor's FIRST mount (null = plain open). Consumed by
     * FileEditor at init; cleared by the owner once the restore settles.
     */
    initialDocs?: Record<string, string> | null;
    /** Saved scroll positions per `file:<path>` key (session restore). */
    initialScrolls?: Record<string, number> | null;
    /** Scroll capture from an editor (event-driven, rAF-coalesced). */
    onScroll?: (path: string, scrollTop: number) => void;
    /** Attaches the capture API (null on unmount) for switch-time saves. */
    attach?: (api: WorkspaceCapture | null) => void;
    onActivate: (path: string) => void;
    onClose: (path: string) => void;
    /** After a successful save (status refresh). */
    onMutated?: () => void;
    /** Diff cross-link for the active file. */
    onOpenDiff?: (path: string) => void;
    /** Search-result reveal targeting one open file (null = none pending). */
    reveal?: RevealRequest | null;
    /** Called with the reveal nonce once its target was applied or skipped. */
    onRevealHandled?: (nonce: number) => void;
  } = $props();

  /**
   * Files the preview's "Edit source" forced into the editor (SVG):
   * per-path opt-in layered over {@link usesEditor}'s kind rules.
   */
  let forcedEditor = $state<Record<string, boolean>>({});

  const iconClose = $derived(appIcon("close")!);
  const iconDiff = $derived(appIcon("difference")!);
  const iconWrap = $derived(appIcon("wrap-text")!);

  let editorRefs: Record<string, EditorApi> = {};
  // Drop stale refs when files close (cleanup on each render pass).
  $effect(() => {
    const alive = new Set(openFiles.map((f) => f.path));
    for (const key of Object.keys(editorRefs)) {
      if (!alive.has(key)) delete editorRefs[key];
    }
  });

  // Attach the switch-time capture API for the owner (RepoView saves dirty
  // buffers while the old editors are still mounted); detach on unmount.
  $effect(() => {
    attach?.({
      dirtyDocs: () => {
        const out: Record<string, string> = {};
        for (const file of openFiles) {
          if (!file.dirty) continue;
          const text = editorRefs[file.path]?.getDocText();
          if (typeof text === "string") out[file.path] = text;
        }
        return out;
      },
    });
    return () => attach?.(null);
  });

  // A hidden pane (display:none) loses its scroll offset, and a restored
  // editor mounts clamped to 0 while its tab is inactive. When a tab is
  // (re)activated, re-apply the editor's remembered scroll — rAF so the
  // class flip has laid out and clientHeight is real again.
  $effect(() => {
    const path = active;
    if (path === null) return;
    if (reveal !== null && reveal.path === path) return;
    const editor = editorRefs[path];
    if (!editor) return;
    const raf = requestAnimationFrame(() => editor.applyDesiredScroll());
    return () => cancelAnimationFrame(raf);
  });

  // Non-editor previews have no line selection to reveal: acknowledge the
  // request once the file's kind is known so it cannot linger as pending.
  $effect(() => {
    const target = reveal;
    if (target === null || active !== target.path) return;
    const file = openFiles.find((f) => f.path === target.path);
    if (!file || file.meta === null) return;
    if (usesEditor(file.meta) || forcedEditor[file.path]) return;
    onRevealHandled?.(target.nonce);
  });

  // --- Close flow (dirty guard) --------------------------------------------

  let confirmOpen = $state(false);
  /** Paths awaiting the close decision (multi-close fans out one by one). */
  let pendingClose: string[] = [];

  function requestClose(path: string): void {
    const file = openFiles.find((f) => f.path === path);
    if (!file) return;
    if (!file.dirty) {
      onClose(path);
      return;
    }
    pendingClose.push(path);
    if (!confirmOpen) nextCloseConfirm();
  }

  function nextCloseConfirm(): void {
    const path = pendingClose.shift();
    if (path === undefined) {
      confirmOpen = false;
      return;
    }
    confirmPath = path;
    confirmOpen = true;
  }

  let confirmPath = $state<string | null>(null);

  function confirmSave(): void {
    const path = confirmPath;
    confirmOpen = false;
    if (path === null) return;
    void (async () => {
      const editor = editorRefs[path];
      const saved = editor ? await editor.save() : true;
      if (saved) onClose(path);
      if (pendingClose.length > 0) nextCloseConfirm();
    })();
  }

  function confirmDiscard(): void {
    const path = confirmPath;
    confirmOpen = false;
    if (path !== null) onClose(path);
    // Continue any queued close decisions.
    if (pendingClose.length > 0) nextCloseConfirm();
  }

  /** Esc / Cancel button: abort the close (file stays open, edits kept). */
  function confirmCancel(): void {
    confirmOpen = false;
    pendingClose = [];
  }

  function closeAll(): void {
    const dirtyCount = openFiles.filter((f) => f.dirty).length;
    for (const file of [...openFiles]) {
      if (!file.dirty) onClose(file.path);
    }
    if (dirtyCount > 0) {
      toast(
        `Closed saved files; kept ${dirtyCount} with unsaved edits`,
      );
    }
  }

  // --- Close-all confirm (editorPrefs flag) ---------------------------------

  let closeAllOpen = $state(false);
  /** The dialog's "Don't ask again" checkbox for the pending decision. */
  let closeAllDontAsk = $state(false);
  /** Summary of what the close will do (kept-dirty files spelled out). */
  let closeAllSummary = $state("");

  /**
   * Close-all asks first while files have unsaved edits and anything
   * would actually close (kept-dirty semantics: unsaved work is never
   * discarded, with or without the dialog). Opted-out users — or a
   * close where nothing is at stake — run it directly.
   */
  function requestCloseAll(): void {
    const dirtyCount = openFiles.filter((f) => f.dirty).length;
    const savedCount = openFiles.length - dirtyCount;
    if (
      dirtyCount === 0 ||
      savedCount === 0 ||
      !editorPrefs.closeAllConfirm
    ) {
      closeAll();
      return;
    }
    closeAllSummary = `${savedCount} ${savedCount === 1 ? "file" : "files"} will close. ${dirtyCount} ${dirtyCount === 1 ? "file has" : "files have"} unsaved edits and will stay open.`;
    closeAllDontAsk = false;
    closeAllOpen = true;
  }

  function closeAllConfirmed(): void {
    if (closeAllDontAsk) editorPrefs.setCloseAllConfirm(false);
    closeAllOpen = false;
    closeAll();
  }

  function closeAllCancel(): void {
    closeAllOpen = false;
  }

  function tabMenu(event: MouseEvent, path: string): void {
    event.preventDefault();
    const entries: MenuEntry[] = [
      { id: "close", label: "Close", run: () => requestClose(path) },
      {
        id: "close-others",
        label: "Close others",
        run: () => {
          for (const file of [...openFiles]) {
            if (file.path !== path) requestClose(file.path);
          }
        },
      },
      { id: "close-all", label: "Close all", run: closeAll },
    ];
    showMenuAt(event, entries);
  }

  function basename(path: string): string {
    const idx = path.lastIndexOf("/");
    return idx === -1 ? path : path.slice(idx + 1);
  }

  /**
   * Editable text only (ADR 0020): UTF-8 text/Markdown up to the editor
   * limit. UTF-16 BOM text decodes read-only in the preview instead of
   * editing (and lossily re-encoding) here.
   */
  function usesEditor(meta: FileMeta): boolean {
    return isEditableText({ kind: meta.kind, mime: meta.mime ?? "", size: meta.size });
  }

  const activeFile = $derived(
    active !== null ? openFiles.find((f) => f.path === active) ?? null : null,
  );

  // Ctrl+S / palette `files.save`: save the active editor (FileEditor also
  // carries an in-editor Mod-s keymap as a fallback).
  $effect(() => {
    return onUiEvent("files-save", () => {
      if (!visible || active === null) return;
      const editor = editorRefs[active];
      if (editor) void editor.save();
    });
  });

  // Palette `files.find`: open the search panel on the active editor (the
  // global ctrl+f belongs to the diff find; see FileEditor.find).
  $effect(() => {
    return onUiEvent("files-find", () => {
      if (!visible || active === null) return;
      editorRefs[active]?.find();
    });
  });

  // Ctrl+Shift+V / palette `files.markdown-view`: cycle the markdown
  // preview layout (edit → split → preview), persisted via editorPrefs.
  $effect(() => {
    return onUiEvent("files-md-view", () => {
      if (!visible || active === null || !isMarkdownPath(active)) return;
      editorPrefs.cycleMdView();
    });
  });

  const mdActive = $derived(active !== null && isMarkdownPath(active));
  const htmlActive = $derived(active !== null && isHtmlPath(active));

  /**
   * Cross-surface buffer key (ADR 0011): the same Machine+absolute
   * path the Machine-files editor uses, so a dirty buffer captured
   * on either surface seeds the other.
   */
  function bufferKeyFor(path: string): string | undefined {
    const tab = tabStore.tabs.find((t) => t.id === repoId);
    if (!tab) return undefined;
    const ref = machineRefForTab(tab);
    const rootAbs =
      tab.checkoutPath ?? (tab.hostId || tab.deviceId ? null : tab.root);
    if (!rootAbs) return undefined;
    return editorBufferKey(machineKey(ref), `${rootAbs}/${path}`);
  }

  /**
   * Host shared-buffer lane (spec Q21/Q25): paired-Host tabs sync
   * unsaved editor content to the Host Session buffers so it
   * survives Client death and seeds the next opener. Local tabs
   * have no host/session pair and stay local-only.
   */
  const bufferSync = $derived.by(() => {
    const tab = tabStore.tabs.find((t) => t.id === repoId);
    return tab?.hostId && tab?.sessionId
      ? { hostId: tab.hostId, sessionId: tab.sessionId }
      : undefined;
  });

  /**
   * The editor's preview prop: the markdown layout pref, or the persisted
   * per-path HTML render pref ("preview" = rendered, "off" = source).
   * Hidden/inactive tabs force "off" so background preview panes don't
   * mount or re-highlight previews while not visible.
   */
  function previewModeFor(path: string): "off" | "split" | "preview" {
    if (!visible || path !== active) return "off";
    if (isMarkdownPath(path)) {
      const view = editorPrefs.mdView;
      return view === "edit" ? "off" : view;
    }
    if (isHtmlPath(path) && renderedPrefs.htmlFor(path)) return "preview";
    return "off";
  }

  const MD_VIEW_SEGMENTS: Array<{ id: "edit" | "split" | "preview"; label: string; title: string }> = [
    { id: "edit", label: "Edit", title: "Markdown source only" },
    { id: "split", label: "Split", title: "Source and preview side by side" },
    { id: "preview", label: "Preview", title: "Rendered preview only" },
  ];

  const HTML_VIEW_SEGMENTS: Array<{ id: "source" | "preview"; label: string; title: string }> = [
    { id: "source", label: "Source", title: "HTML source only" },
    { id: "preview", label: "Preview", title: "Rendered HTML preview (sandboxed)" },
  ];

  /**
   * Strip items for the shared {@link UnifiedTabStrip}: the open-file info
   * itself (the cell snippet reads `dirty`/`meta`) plus the fields the
   * strip engine needs — `id` (the path) and the ⋯ overflow label.
   */
  type FileStripTab = OpenFileInfo & { id: string; label: string };
  const fileTabs: FileStripTab[] = $derived(
    openFiles.map((file) => ({ ...file, id: file.path, label: basename(file.path) })),
  );
</script>

<div class="workspace flex h-full min-h-0 min-w-0 flex-col bg-card" aria-label="File workspace">
  <!-- Tab strip + header actions: the actions live OUTSIDE the scroll
       container (flex-none at the right edge), so they stay visible no
       matter how many tabs scroll underneath the divider. The strip itself
       is the shared UnifiedTabStrip (plan §4.3) — the engine owns the
       tablist semantics, roving-tabindex keyboard navigation, wheel
       translation and the "⋯" overflow menu for width-hidden tabs; the
       cell markup (file icon, dirty dot, close button), middle-click close
       and the per-tab context menu stay here. -->
  <div class="strip flex flex-none items-stretch border-b border-border bg-card">
    <UnifiedTabStrip
      tabs={fileTabs}
      activeId={active}
      label="Open files"
      class="flex-1"
      stripClass="tscroll gap-0 [scrollbar-width:thin]"
      edgeFades={false}
      onActivate={(item) => onActivate(item.path)}
    >
      {#snippet tab(file, cell)}
        {@const isActive = file.id === active}
        <Hint label={file.path}>
          {#snippet child({ props })}
            <!-- svelte-ignore a11y_click_events_have_key_events -- keyboard
                 handling lives on the tab strip's focusable row buttons + menus -->
            <div
              {...props}
              {...cell.triggerProps}
              class="tab flex h-8 max-w-56 flex-none cursor-pointer items-center gap-ui-3 border-r border-border py-0 pl-2.5 pr-ui-3 whitespace-nowrap select-none text-ui-meta {isActive
                ? 'bg-card text-foreground shadow-[inset_0_2px_0_var(--primary)]'
                : 'text-muted-foreground hover:bg-accent'}"
              class:active={isActive}
              onclick={() => onActivate(file.path)}
              onauxclick={(event) => {
                if (event.button === 1) {
                  event.preventDefault();
                  requestClose(file.path);
                }
              }}
              onmousedown={(event) => {
                // Middle only: suppress the browser's autoscroll (which
                // starts on the overflowing strip and swallows the
                // auxclick above). Primary keeps its default.
                if (event.button === 1) event.preventDefault();
              }}
              oncontextmenu={(event) => tabMenu(event, file.path)}
            >
              <span
                class="ticon inline-flex flex-none"
                style={`color:${fileIconColorForPath(file.path, fileIconPreferences.theme)}`}
              >
                <Icon
                  icon={fileIconForPath(file.path, fileIconPreferences.theme)}
                  size={14}
                />
              </span>
              <span class="tname min-w-0 overflow-hidden text-ellipsis">{basename(file.path)}</span>
              {#if file.dirty}
                <Hint label="Unsaved changes">
                  {#snippet child({ props: dotProps })}
                    <span
                      {...dotProps}
                      tabindex="-1"
                      class="dirty size-[7px] flex-none rounded-full bg-[var(--app-modified)]"
                    ></span>
                  {/snippet}
                </Hint>
              {/if}
              <Hint label="Close (middle-click)">
                {#snippet child({ props })}
                  <Button
                    {...props}
                    class="tclose size-5 rounded-full text-muted-foreground opacity-65 hover:bg-accent hover:text-accent-foreground hover:opacity-100 [&_svg:not([class*='size-'])]:size-3"
                    variant="ghost"
                    size="icon-sm"
                    type="button"
                    aria-label={`Close ${basename(file.path)}`}
                    tabindex={-1}
                    onclick={(event) => {
                      event.stopPropagation();
                      requestClose(file.path);
                    }}
                  >
                    <Icon icon={iconClose} size={12} />
                  </Button>
                {/snippet}
              </Hint>
            </div>
          {/snippet}
        </Hint>
      {/snippet}
    </UnifiedTabStrip>
    <div class="tactions flex flex-none items-center gap-0.5 border-l border-border bg-card px-1">
      {#if mdActive}
        <div class="seg inline-flex flex-none items-center gap-0 rounded-full border border-border px-1" role="group" aria-label="Markdown view">
          {#each MD_VIEW_SEGMENTS as seg (seg.id)}
            <Hint label={seg.title}>
              {#snippet child({ props })}
                <Toggle
                  {...props}
                  class="h-auto rounded-full px-2 py-px text-ui-micro font-normal focus-visible:outline-2 focus-visible:-outline-offset-1 focus-visible:outline-primary focus-visible:ring-0 {editorPrefs.mdView === seg.id
                    ? 'bg-primary text-primary-foreground'
                    : 'text-muted-foreground hover:text-foreground'}"
                  pressed={editorPrefs.mdView === seg.id}
                  onPressedChange={(next) => next && editorPrefs.setMdView(seg.id)}
                >
                  {seg.label}
                </Toggle>
              {/snippet}
            </Hint>
          {/each}
        </div>
      {/if}
      {#if htmlActive && active !== null}
        <div class="seg inline-flex flex-none items-center gap-0 rounded-full border border-border px-1" role="group" aria-label="HTML view">
          {#each HTML_VIEW_SEGMENTS as seg (seg.id)}
            <Hint label={seg.title}>
              {#snippet child({ props })}
                <!-- The toggle writes the persisted per-path pref
                     (renderedPrefs), not local state: the choice survives
                     restarts and applies to every surface showing the path. -->
                <Toggle
                  {...props}
                  class="h-auto rounded-full px-2 py-px text-ui-micro font-normal focus-visible:outline-2 focus-visible:-outline-offset-1 focus-visible:outline-primary focus-visible:ring-0 {renderedPrefs.htmlFor(active)
                    ? 'bg-primary text-primary-foreground'
                    : 'text-muted-foreground hover:text-foreground'}"
                  pressed={seg.id === "preview" ? renderedPrefs.htmlFor(active) : !renderedPrefs.htmlFor(active)}
                  onPressedChange={(next) => next && active !== null && renderedPrefs.setHtml(active, seg.id === "preview")}
                >
                  {seg.label}
                </Toggle>
              {/snippet}
            </Hint>
          {/each}
        </div>
      {/if}
      <Hint label="Open diff">
        {#snippet child({ props })}
          <Button
            {...props}
            type="button"
            class="tact text-muted-foreground hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-3.5"
            variant="ghost"
            size="icon-xs"
            aria-label="Open diff"
            disabled={active === null || onOpenDiff === undefined}
            onclick={() => active !== null && onOpenDiff?.(active)}
          >
            <Icon icon={iconDiff} size={14} />
          </Button>
        {/snippet}
      </Hint>
      <Hint label={editorPrefs.wrap ? "Disable word wrap" : "Enable word wrap"}>
        {#snippet child({ props })}
          <Button
            {...props}
            type="button"
            class="tact text-muted-foreground hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-3.5 {editorPrefs.wrap
              ? 'bg-primary/10 text-primary-ink'
              : ''}"
            variant="ghost"
            size="icon-xs"
            aria-label={editorPrefs.wrap ? "Disable word wrap" : "Enable word wrap"}
            aria-pressed={editorPrefs.wrap}
            onclick={() => editorPrefs.setWrap(!editorPrefs.wrap)}
          >
            <Icon icon={iconWrap} size={14} />
          </Button>
        {/snippet}
      </Hint>
      <Hint label="Close all files">
        {#snippet child({ props })}
          <Button
            {...props}
            type="button"
            class="tact text-muted-foreground hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-3.5"
            variant="ghost"
            size="icon-xs"
            aria-label="Close all files"
            onclick={requestCloseAll}
          >
            <Icon icon={iconClose} size={14} />
          </Button>
        {/snippet}
      </Hint>
    </div>
  </div>

  <div class="bodies flex min-h-0 flex-1 flex-col">
    {#each openFiles as file (file.path)}
      <div class="pane min-h-0 flex-1 [&>*]:h-full" class:hidden={file.path !== active}>
        {#if file.meta === null}
          <p class="state m-auto inline-flex items-center gap-ui-4 text-ui-base text-muted-foreground" role="status"><Spinner class="size-3" role="presentation" aria-hidden="true" /> Reading {file.path}…</p>
        {:else if usesEditor(file.meta) || forcedEditor[file.path]}
          <FileEditor
            bind:this={editorRefs[file.path]}
            {repoId}
            {bufferSync}
            bufferKey={bufferKeyFor(file.path)}
            path={file.path}
            meta={file.meta}
            bind:dirty={file.dirty}
            onSaved={onMutated}
            previewMode={previewModeFor(file.path)}
            initialDoc={initialDocs?.[file.path]}
            initialScrollTop={initialScrolls?.[`file:${file.path}`]}
            onScroll={(top) => onScroll?.(file.path, top)}
            reveal={reveal !== null && reveal.path === file.path ? reveal : null}
            onRevealApplied={onRevealHandled}
          />
        {:else}
          <!-- Non-editor previews (media, fallback, read-only text) render
               in place; their scroll offset is not worth persisting. The
               symlink target opens only when that file is already a tab. -->
          {@const targetOpen = file.meta?.target_path != null && openFiles.some((f) => f.path === file.meta?.target_path)}
          <FilePreview
            {repoId}
            {root}
            path={file.path}
            meta={file.meta}
            onOpenFile={targetOpen ? (p) => onActivate(p) : undefined}
            onEdit={() => {
              forcedEditor = { ...forcedEditor, [file.path]: true };
            }}
          />
        {/if}
      </div>
    {/each}
    {#if activeFile === null && openFiles.length === 0}
      <EmptyState class="m-auto" title="No files open" />
    {/if}
  </div>

  <DialogShell
    bind:open={confirmOpen}
    labelledBy="fw-close-title"
    describedBy="fw-close-body"
    width="22rem"
    onCancel={confirmCancel}
  >
    {#snippet children()}
      <h3 class="dlg-title m-0 mb-ui-4 text-sm font-medium text-foreground" id="fw-close-title">Unsaved changes</h3>
      <p class="dlg-body m-0 break-all font-mono text-ui-base leading-[1.45] text-muted-foreground" id="fw-close-body">
        {confirmPath === null
          ? ""
          : `${confirmPath} has unsaved edits. Save before closing?`}
      </p>
    {/snippet}
    {#snippet actions()}
      <Button
        class="dlg-btn dlg-primary h-auto rounded-full px-3 py-1 text-ui-meta"
        type="button"
        data-autofocus
        onclick={confirmSave}
      >
        Save
      </Button>
      <Button
        class="dlg-btn h-auto rounded-full px-3 py-1 text-ui-meta font-normal"
        variant="outline"
        type="button"
        onclick={confirmDiscard}
      >
        Don't save
      </Button>
      <Button
        class="dlg-btn h-auto rounded-full px-3 py-1 text-ui-meta font-normal"
        variant="outline"
        type="button"
        onclick={confirmCancel}
      >
        Cancel
      </Button>
    {/snippet}
  </DialogShell>

  <!-- Close-all: only while files have unsaved edits (kept-dirty semantics
       are spelled out — unsaved work is never discarded here) and the user
       has not opted out via the persisted "Don't ask again" flag. -->
  <DialogShell
    bind:open={closeAllOpen}
    labelledBy="fw-closeall-title"
    describedBy="fw-closeall-body"
    width="24rem"
    onCancel={closeAllCancel}
  >
    {#snippet children()}
      <h3 class="dlg-title m-0 mb-ui-4 text-sm font-medium text-foreground" id="fw-closeall-title">Close all files?</h3>
      <p class="dlg-body m-0 text-ui-base leading-[1.45] text-muted-foreground" id="fw-closeall-body">
        {closeAllSummary}
      </p>
      <label class="mt-ui-4 flex cursor-pointer items-center gap-2 text-ui-meta font-normal text-muted-foreground">
        <Checkbox bind:checked={closeAllDontAsk} />
        <span>Don't ask again</span>
      </label>
    {/snippet}
    {#snippet actions()}
      <Button
        class="dlg-btn dlg-primary h-auto rounded-full px-3 py-1 text-ui-meta"
        type="button"
        data-autofocus
        onclick={closeAllConfirmed}
      >
        Close saved files
      </Button>
      <Button
        class="dlg-btn h-auto rounded-full px-3 py-1 text-ui-meta font-normal"
        variant="outline"
        type="button"
        onclick={closeAllCancel}
      >
        Cancel
      </Button>
    {/snippet}
  </DialogShell>
</div>
