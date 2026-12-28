<!--
  FileEditor — one open text file in the file workspace, backed by
  CodeMirror 6 (imported dynamically inside the mount effect, so the
  ~400KB editor chunk never loads until a text file actually opens).

  Interaction model:
  - Opens read-mode-fast: content is loaded over `repo_read_file` and the
    editor is immediately editable; every doc change flips `dirty`.
  - Ctrl+S (palette `files.save` → `files-save` event, plus an in-editor
    keymap for contexts without the global keybinds) saves through
    `repo_write_file` with the mtime guard; the first save of a dirty
    session snapshots a checkpoint (`edit-file <path>`) so the edit is
    undoable from the Undo panel.
  - "Changed on disk" (external modification while editing) surfaces a
    Reload / Keep-mine dialog; Keep-mine overwrites unconditionally.
  - The per-language grammar loads lazily via @codemirror/language-data;
    the editor theme is built from the app's theme CSS variables so it
    follows the color scheme automatically.
-->
<script module lang="ts">
  import { tags } from "@lezer/highlight";

  // Dynamic CM modules (resolved once per app session, shared across tabs).
  type Cm = {
    EditorView: (typeof import("@codemirror/view"))["EditorView"];
    keymap: (typeof import("@codemirror/view"))["keymap"];
    basicSetup: import("@codemirror/state").Extension;
    lineWrapping: import("@codemirror/state").Extension;
    EditorState: typeof import("@codemirror/state")["EditorState"];
    Compartment: typeof import("@codemirror/state")["Compartment"];
    Prec: typeof import("@codemirror/state")["Prec"];
    HighlightStyle: typeof import("@codemirror/language")["HighlightStyle"];
    syntaxHighlighting: typeof import("@codemirror/language")["syntaxHighlighting"];
    LanguageDescription: typeof import("@codemirror/language")["LanguageDescription"];
    languages: typeof import("@codemirror/language-data")["languages"];
    searchKeymap: readonly import("@codemirror/view").KeyBinding[];
    openSearchPanel: typeof import("@codemirror/search")["openSearchPanel"];
  };

  let cmPromise: Promise<Cm> | null = null;

  function loadCm(): Promise<Cm> {
    if (cmPromise !== null) return cmPromise;
    cmPromise = Promise.all([
      import("codemirror"),
      import("@codemirror/state"),
      import("@codemirror/view"),
      import("@codemirror/language"),
      import("@codemirror/language-data"),
      import("@codemirror/search"),
    ])
      .then(([core, state, viewMod, language, languageData, search]) => ({
        EditorView: core.EditorView,
        keymap: viewMod.keymap,
        basicSetup: core.basicSetup,
        lineWrapping: core.EditorView.lineWrapping,
        EditorState: state.EditorState,
        Compartment: state.Compartment,
        Prec: state.Prec,
        HighlightStyle: language.HighlightStyle,
        syntaxHighlighting: language.syntaxHighlighting,
        LanguageDescription: language.LanguageDescription,
        languages: languageData.languages,
        searchKeymap: search.searchKeymap,
        openSearchPanel: search.openSearchPanel,
      }))
      .catch((err) => {
        cmPromise = null;
        throw err;
      });
    return cmPromise;
  }

  /** Designed editor font size at pinch scale 1 (rem). */
  const EDITOR_BASE_FONT_REM = 0.8125;

  /** Cached app-themed editor + syntax Extension per loaded CM instance. */
  const themeCache = new WeakMap<Cm, import("@codemirror/state").Extension[]>();

  /** App-themed editor + syntax theme (CSS variables → follows theme). */
  function buildTheme(c: Cm): import("@codemirror/state").Extension[] {
    const cached = themeCache.get(c);
    if (cached !== undefined) return cached;
    const editorTheme = c.EditorView.theme({
      "&": {
        color: "var(--foreground)",
        backgroundColor: "var(--card)",
        // Pinch-to-text-size (Q30) scales via this CSS variable on
        // the host element; fallback is the designed base size.
        fontSize: `var(--editor-font-size, ${EDITOR_BASE_FONT_REM}rem)`,
      },
      ".cm-content": {
        caretColor: "var(--primary-ink)",
        fontFamily: "var(--app-font-mono, ui-monospace, Consolas, monospace)",
      },
      ".cm-scroller": {
        fontFamily: "var(--app-font-mono, ui-monospace, Consolas, monospace)",
        lineHeight: "1.5",
      },
      ".cm-gutters": {
        backgroundColor: "var(--muted)",
        color: "var(--muted-foreground)",
        border: "none",
        borderRight: "1px solid var(--border)",
      },
      ".cm-activeLine": {
        backgroundColor:
          "color-mix(in srgb, var(--primary) 7%, transparent)",
      },
      ".cm-activeLineGutter": {
        backgroundColor:
          "color-mix(in srgb, var(--primary) 12%, transparent)",
        color: "var(--foreground)",
      },
      "&.cm-focused .cm-selectionBackground, .cm-selectionBackground":
        {
          backgroundColor:
            "color-mix(in srgb, var(--primary) 22%, transparent) !important",
        },
      ".cm-selectionMatch": {
        backgroundColor:
          "color-mix(in srgb, var(--primary) 14%, transparent)",
      },
      ".cm-searchMatch": {
        backgroundColor:
          "color-mix(in srgb, var(--primary) 22%, transparent)",
        outline: "1px solid color-mix(in srgb, var(--primary) 55%, transparent)",
      },
      ".cm-searchMatch-selected": {
        backgroundColor:
          "color-mix(in srgb, var(--primary) 38%, transparent)",
      },
      ".cm-panels": {
        backgroundColor: "var(--muted)",
        color: "var(--foreground)",
        borderBottom: "1px solid var(--border)",
      },
      ".cm-panel.cm-search input, .cm-panel.cm-search button": {
        background: "var(--card)",
        color: "var(--foreground)",
        border: "1px solid var(--border)",
        borderRadius: "4px",
        font: "inherit",
        padding: "0.05rem 0.3rem",
      },
      ".cm-tooltip": {
        backgroundColor: "var(--popover)",
        color: "var(--popover-foreground)",
        border: "1px solid var(--border)",
      },
    });
    const highlight = c.syntaxHighlighting(
      c.HighlightStyle.define([
        { tag: tags.keyword, color: "var(--primary-ink)" },
        { tag: [tags.controlKeyword, tags.moduleKeyword], color: "var(--primary-ink)" },
        { tag: tags.string, color: "var(--syntax-string)" },
        { tag: tags.number, color: "var(--syntax-number)" },
        {
          tag: tags.comment,
          color: "var(--muted-foreground)",
          fontStyle: "italic",
        },
        { tag: [tags.function(tags.variableName), tags.function(tags.propertyName)], color: "var(--syntax-function)" },
        { tag: [tags.typeName, tags.className], color: "var(--syntax-type)" },
        { tag: [tags.variableName, tags.propertyName], color: "var(--foreground)" },
        { tag: tags.heading, color: "var(--primary-ink)", fontWeight: "bold" },
        { tag: tags.link, color: "var(--primary-ink)", textDecoration: "underline" },
        { tag: tags.invalid, color: "var(--destructive)" },
        // Markdown source + general coverage polish.
        { tag: tags.strong, fontWeight: "600" },
        { tag: tags.emphasis, fontStyle: "italic" },
        { tag: tags.strikethrough, textDecoration: "line-through" },
        { tag: tags.quote, color: "var(--muted-foreground)", fontStyle: "italic" },
        { tag: tags.contentSeparator, color: "var(--primary-ink)" },
        { tag: tags.monospace, fontFamily: "var(--app-font-mono, ui-monospace, Consolas, monospace)" },
        { tag: [tags.escape, tags.regexp], color: "var(--syntax-constant)" },
        { tag: [tags.atom, tags.bool, tags.null], color: "var(--syntax-constant)" },
        { tag: [tags.operator, tags.operatorKeyword], color: "var(--muted-foreground)" },
        { tag: [tags.punctuation, tags.bracket], color: "var(--muted-foreground)" },
        { tag: [tags.namespace, tags.labelName], color: "var(--syntax-type)" },
        { tag: tags.meta, color: "var(--muted-foreground)", fontStyle: "italic" },
      ]),
    );
    const built = [editorTheme, highlight];
    themeCache.set(c, built);
    return built;
  }

  const decoder = new TextDecoder();
  const encoder = new TextEncoder();
</script>

<script lang="ts">
  import { untrack } from "svelte";
  import type { FileMeta } from "$lib/ipc/types";
  import { checkpointCreate, readFile, writeFile } from "$lib/ipc/client";
  import { repoSideSource, sideImageBytes } from "$lib/preview/sources";
  import { isHtmlPath } from "$lib/preview/kind";
  import HtmlPreview from "$lib/components/preview/HtmlPreview.svelte";
  import { emitUiEvent } from "$lib/palette/events";
  import ConfirmDialog from "$lib/components/safety/ConfirmDialog.svelte";
  import { Spinner } from "$lib/components/ui/spinner/index.js";
  import { toast } from "$lib/toast";
  import { editorPrefs } from "./editorPrefs.svelte";
  import type { RevealRequest } from "./reveal";
  import { pinchScale } from "$lib/gestures/pinchScale";
  import { loadCodeTextScale, saveCodeTextScale } from "$lib/gestures/pinch";
  import {
    getEditorBuffer,
    setEditorBuffer,
  } from "./editorBufferRegistry";
  import {
    acquireEditorBuffer,
    pickSeedDoc,
    writeEditorBuffer,
    type BufferSyncTarget,
  } from "./editorBufferSync";

  let {
    repoId,
    path,
    meta,
    dirty = $bindable(false),
    onSaved = undefined,
    previewMode = "off",
    initialDoc = undefined,
    initialScrollTop = undefined,
    onScroll = undefined,
    io = undefined,
    bufferKey = undefined,
    bufferSync = undefined,
    reveal = null,
    onRevealApplied = undefined,
  }: {
    repoId: string;
    /** Workdir-relative path (forward slashes). */
    path: string;
    /** Fresh stat from open time (mtime guard anchor). */
    meta: FileMeta;
    dirty?: boolean;
    /** After a successful save (workspace refreshes status). */
    onSaved?: () => void;
    /** Markdown preview layout (parent decides; markdown files only). */
    previewMode?: "off" | "split" | "preview";
    /**
     * Workspace-session restore: buffer text this editor's FIRST mount
     * shows instead of re-reading the file (the dirty flag flips with it).
     * Read once at init — later changes must not re-seed.
     */
    initialDoc?: string;
    /**
     * Saved scroll position applied once the doc lands (session restore).
     * Read once at init; afterwards the editor tracks its own scrolls.
     */
    initialScrollTop?: number;
    /** Scroll capture (rAF-coalesced with the preview sync below). */
    onScroll?: (scrollTop: number) => void;
    /**
     * Machine-files IO seam (ADR 0011): when present, all file access
     * goes through these callbacks instead of the repo-lane
     * `readFile`/`writeFile`/`statFile`/`checkpointCreate` commands
     * keyed by `repoId`+`path`. `checkpoint` is optional — omit it
     * outside a Checkout (no checkpoint protection there);
     * `readonly` renders the editor non-editable and refuses saves.
     */
    io?: {
      read: () => Promise<ArrayBuffer | Uint8Array>;
      write: (
        bytes: Uint8Array,
        expectedMtimeMs: number | null,
      ) => Promise<{ mtime_ms: number }>;
      stat: () => Promise<{ mtime_ms: number }>;
      checkpoint?: () => Promise<void>;
      readonly?: boolean;
    };
    /**
     * Cross-surface buffer registry key (ADR 0011): when set, a
     * dirty buffer captured on the other surface (repo workspace ⇄
     * Machine files) seeds this editor, and this editor's edits are
     * captured back (debounced) on change.
     */
    bufferKey?: string;
    /**
     * Host shared-buffer sync (spec Q21/Q25): paired-Host repo
     * editors pass their {hostId, sessionId}; the Host persists
     * unsaved content per Session so it survives Client death and
     * seeds the next opener. Absent (local tabs, machine-files IO)
     * keeps the local-only behavior.
     */
    bufferSync?: BufferSyncTarget;
    /** Search-result reveal: select a line/column span once the doc is ready. */
    reveal?: RevealRequest | null;
    /** Called with the applied reveal's nonce so the owner can clear it. */
    onRevealApplied?: (nonce: number) => void;
  } = $props();

  let status = $state<"loading" | "ready" | "error">("loading");
  let errorText = $state("");
  let host: HTMLDivElement | undefined = $state();

  // Apply the persisted pinch scale (shared with the diff viewer)
  // as soon as the host element exists.
  $effect(() => {
    if (host) {
      host.style.setProperty(
        "--editor-font-size",
        `${EDITOR_BASE_FONT_REM * loadCodeTextScale()}rem`,
      );
    }
  });

  /** Bumped on every doc change; drives the (debounced) markdown preview. */
  let docVersion = $state(0);
  /** Current doc size in chars, O(1)-maintained (Text.length) per change. */
  let docLength = $state(0);

  const showPreview = $derived(previewMode !== "off" && status === "ready");

  /**
   * Live buffer text for the HTML preview: the editor's current doc, so a
   * dirty buffer renders what the user sees (the same rule the markdown
   * preview follows). `docVersion` is the change signal — the doc string
   * itself is only pulled when it bumps or the load completes.
   */
  const previewHtml = $derived.by(() => {
    void docVersion;
    return status === "ready" ? getDocText() : "";
  });

  /**
   * Markdown-preview image loader (ADR 0020): side-relative images load
   * through the shared worktree preview source (kind-checked, capped).
   * The machine-files IO seam reads one bound file only, so sibling
   * images stay unresolved there.
   */
  const worktreeSource = $derived(io ? null : repoSideSource(repoId, "worktree"));
  async function resolvePreviewImage(
    relPath: string,
  ): Promise<Uint8Array<ArrayBuffer> | null> {
    const src = worktreeSource;
    if (!src) return null;
    return sideImageBytes(src, relPath);
  }
  /** In "preview" mode the editor column hides but CM stays mounted. */
  const editorHidden = $derived(previewMode === "preview");

  // Mutable editor plumbing (not reactive — the DOM is the source of truth).
  let view: unknown = null;
  /** Current file metadata (mtime updates after each save). */
  // svelte-ignore state_referenced_locally -- the mount-time stat is the
  // intended anchor; reload()/save() update this field explicitly.
  let currentMeta: FileMeta = meta;
  // svelte-ignore state_referenced_locally -- restore seeds are consumed at
  // mount time on purpose (see the props above); later prop updates must
  // never re-seed a live editor.
  /** Buffer text this editor's first mount shows (consumed once). */
  let pendingInitialDoc: string | undefined = initialDoc;
  // svelte-ignore state_referenced_locally -- same mount-time seed rule.
  /** Remembered scroll (seed at mount; every scroll event keeps it fresh). */
  let desiredScrollTop: number | null =
    typeof initialScrollTop === "number" && initialScrollTop > 0
      ? initialScrollTop
      : null;
  /** Checkpoint taken for the current dirty session (one per session). */
  let checkpointed = false;
  /** Debounce timer for cross-surface buffer captures. */
  let bufferWriteTimer = 0;
  /** Host buffer record id once acquired (editorBufferSync lane). */
  let hostBufferId: string | null = null;
  /** Debounce timer for Host buffer write-backs. */
  let hostSyncTimer = 0;
  /** Set after a Host buffer refusal until the next save/open. */
  let hostSyncBroken = false;
  /** Guards the async load against rapid path changes. */
  let loadToken = 0;
  /** Nonce of the last reveal applied to this editor instance. */
  let appliedRevealNonce = 0;
  /** Live markdown preview instance (split/preview modes). */
  let previewRef = $state<PreviewApi | null>(null);
  /** rAF coalescing for editor-scroll → preview sync. */
  let scrollRaf = 0;

  interface PreviewApi {
    syncFromEditor(line: number, fallbackLineHeight: number): void;
  }

  let cm: Cm | null = null;
  let wrapCompartment: import("@codemirror/state").Compartment | null = null;
  let languageCompartment: import("@codemirror/state").Compartment | null = null;

  function basename(path: string): string {
    const idx = path.lastIndexOf("/");
    return idx === -1 ? path : path.slice(idx + 1);
  }

  $effect(() => {
    // `host` is read synchronously so the template ref is a tracked
    // dependency: the effect re-runs once the div exists (and after
    // remounts from reload()). Everything else is untracked: the editor is
    // keyed by path in the workspace, and parent updates (visibility, tab
    // state, status refreshes) must not tear down the CodeMirror view and
    // re-read the file over a dirty buffer.
    const hostEl = host;
    untrack(() => {
      const token = ++loadToken;
      status = "loading";
      void (async () => {
        try {
          let seed = pendingInitialDoc;
          pendingInitialDoc = undefined;
          if (seed === undefined && bufferKey) {
            const registered = getEditorBuffer(bufferKey);
            if (registered?.dirty && registered.mtimeMs === meta.mtime_ms) {
              seed = registered.doc;
            }
          }
          if (seed !== undefined) {
            // Workspace-session buffer restore: skip the read and show the
            // captured text (the dirty flag flips with it).
            const loaded = await loadCm();
            if (token !== loadToken) return;
            cm = loaded;
            currentMeta = meta;
            mount(hostEl, seed);
            dirty = true;
            status = "ready";
            // Still join the Host buffer lane (lock + write-back) so
            // this mount's further edits keep syncing for handoff.
            if (bufferSync && !io) {
              void acquireEditorBuffer(bufferSync, path).then((buf) => {
                if (buf && token === loadToken) {
                  hostBufferId = buf.buffer_id;
                  hostSyncBroken = false;
                }
              });
            }
            return;
          }
          const [loaded, bytes] = await Promise.all([
            loadCm(),
            io ? io.read() : readFile(repoId, path),
          ]);
          if (token !== loadToken) return;
          cm = loaded;
          currentMeta = meta;
          const diskText = decoder.decode(bytes);
          let docText = diskText;
          // Host shared buffer (paired-Host tabs): acquire the lock
          // and seed an unsaved buffer whose base still matches disk.
          if (bufferSync && !io) {
            const buf = await acquireEditorBuffer(bufferSync, path);
            if (token !== loadToken) return;
            if (buf) {
              hostBufferId = buf.buffer_id;
              hostSyncBroken = false;
              const seed = await pickSeedDoc(
                bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes),
                diskText,
                buf,
              );
              if (token !== loadToken) return;
              if (seed !== null) {
                docText = seed;
              }
            }
          }
          mount(hostEl, docText);
          if (docText !== diskText) dirty = true;
          status = "ready";
        } catch (err) {
          if (token !== loadToken) return;
          errorText = String(err);
          status = "error";
        }
      })();
    });
    return () => {
      loadToken++;
      destroyView();
    };
  });

  function destroyView(): void {
    if (bufferWriteTimer !== 0) {
      clearTimeout(bufferWriteTimer);
      bufferWriteTimer = 0;
    }
    if (hostSyncTimer !== 0) {
      clearTimeout(hostSyncTimer);
      hostSyncTimer = 0;
    }
    if (view) {
      const v = view as {
        destroy(): void;
        scrollDOM: HTMLElement;
      };
      v.scrollDOM.removeEventListener("scroll", onEditorScroll);
      v.destroy();
      view = null;
    }
    if (scrollRaf !== 0) {
      cancelAnimationFrame(scrollRaf);
      scrollRaf = 0;
    }
  }

  /** Editor scroll → capture + preview follow (rAF-coalesced). */
  function onEditorScroll(): void {
    if (scrollRaf !== 0) return;
    scrollRaf = requestAnimationFrame(() => {
      scrollRaf = 0;
      const v = view as
        | {
            scrollDOM: { scrollTop: number };
            lineBlockAtHeight(h: number): { from: number };
            defaultLineHeight: number;
            state: { doc: { lineAt(pos: number): { number: number } } };
          }
        | null;
      if (!v) return;
      // Remember where the user is (re-applied when a hidden pane is
      // re-shown) and report upward for session persistence.
      desiredScrollTop = v.scrollDOM.scrollTop;
      onScroll?.(v.scrollDOM.scrollTop);
      if (!previewRef) return;
      const block = v.lineBlockAtHeight(v.scrollDOM.scrollTop);
      const line = v.state.doc.lineAt(block.from).number;
      previewRef.syncFromEditor(line - 1, v.defaultLineHeight);
    });
  }

  /**
   * Search-result reveal: place the selection on the requested 1-based line
   * and UTF-16 column/length, clamping every component to the doc's bounds.
   * Runs once per reveal nonce, after load/mount has produced the doc.
   */
  function revealTarget(target: RevealRequest): void {
    const v = view as
      | {
          dispatch(e: unknown): void;
          focus(): void;
          state: {
            doc: {
              lines: number;
              line(n: number): { from: number; length: number };
            };
          };
        }
      | null;
    if (!v) return;
    const lineNo = Number.isFinite(target.line)
      ? Math.max(1, Math.min(Math.trunc(target.line), v.state.doc.lines))
      : 1;
    const line = v.state.doc.line(lineNo);
    const column = Number.isFinite(target.column)
      ? Math.max(0, Math.min(Math.trunc(target.column), line.length))
      : 0;
    const length = Number.isFinite(target.length)
      ? Math.max(0, Math.min(Math.trunc(target.length), line.length - column))
      : 0;
    desiredScrollTop = null;
    appliedRevealNonce = target.nonce;
    const anchor = line.from + column;
    v.dispatch({
      selection:
        length > 0
          ? { anchor, head: anchor + length }
          : { anchor },
      scrollIntoView: true,
    });
    v.focus();
    onRevealApplied?.(target.nonce);
  }

  $effect(() => {
    const target = reveal;
    if (target === null || target.nonce === appliedRevealNonce) return;
    // A failed load can never apply the reveal: acknowledge it anyway
    // so the owner's pending reveal does not linger and suppress
    // scroll restore for the next file.
    if (status === "error") {
      appliedRevealNonce = target.nonce;
      onRevealApplied?.(target.nonce);
      return;
    }
    if (status !== "ready" || view === null) return;
    revealTarget(target);
  });

  /** Preview click → move the editor cursor to the block's source line. */
  function jumpToLine(line: number): void {
    const v = view as
      | {
          dispatch(e: unknown): void;
          focus(): void;
          state: { doc: { lines: number; line(n: number): { from: number } } };
        }
      | null;
    if (!v) return;
    const n = Math.max(1, Math.min(line + 1, v.state.doc.lines));
    v.dispatch({ selection: { anchor: v.state.doc.line(n).from }, scrollIntoView: true });
    v.focus();
  }

  /** Current editor text (preview render + switch-time buffer capture). */
  export function getDocText(): string {
    const v = view as { state: { doc: { toString(): string } } } | null;
    return v === null ? "" : v.state.doc.toString();
  }

  /**
   * Opens the CodeMirror search panel (palette `files-find`; the global
   * ctrl+f belongs to the diff find, so the main window routes here). The
   * in-editor Mod-f binding covers popouts, which run no keybind engine.
   * No-op (no throw) before the editor has mounted.
   */
  export function find(): void {
    if (view === null || cm === null) return;
    cm.openSearchPanel(view as Parameters<typeof cm.openSearchPanel>[0]);
    (view as { focus(): void }).focus();
  }

  /** Current editor scroll offset (workspace-session capture). */
  export function getScrollTop(): number {
    const v = view as { scrollDOM: { scrollTop: number } } | null;
    return v === null ? 0 : v.scrollDOM.scrollTop;
  }

  /**
   * Re-applies the remembered scroll position (session restore, or a pane
   * coming back from display:none — rAF so the DOM has laid out).
   */
  export function applyDesiredScroll(): void {
    if (desiredScrollTop === null) return;
    const target = desiredScrollTop;
    requestAnimationFrame(() => {
      if (desiredScrollTop !== target) return;
      const v = view as { scrollDOM: HTMLElement } | null;
      if (v) v.scrollDOM.scrollTop = target;
    });
  }

  // Re-measure CM when the preview toggle changes the editor column width
  // (display:none → flex) so wrapping/gutters stay accurate.
  $effect(() => {
    void previewMode;
    if (view) {
      (view as { requestMeasure(): void }).requestMeasure();
    }
  });

  function mount(hostEl: HTMLDivElement | undefined, doc: string): void {
    if (!hostEl || !cm) return;
    destroyView();
    const c = cm;
    wrapCompartment = new c.Compartment();
    languageCompartment = new c.Compartment();
    const extensions: import("@codemirror/state").Extension[] = [
      c.basicSetup,
      ...(io?.readonly ? [c.EditorView.editable.of(false)] : []),
      ...buildTheme(c),
      // Search wiring from @codemirror/search (kept lazy: loaded in loadCm
      // with the rest of the editor chunk). basicSetup already includes
      // highlightSelectionMatches(); pinning searchKeymap keeps the Mod-f
      // panel wired even if basicSetup ever drops it (duplicate keymap
      // entries resolve first-match and are harmless).
      c.keymap.of(c.searchKeymap),
      wrapCompartment.of(editorWrapExt()),
      languageCompartment.of([]),
      c.EditorView.updateListener.of((update) => {
        if (update.docChanged) {
          dirty = true;
          docVersion++;
          // O(1): Text.length is maintained incrementally by CodeMirror —
          // never stringify the doc here (the preview only needs the size).
          docLength = update.state.doc.length;
          if (bufferKey) {
            // Debounced cross-surface capture: stringifying per
            // keystroke would defeat the O(1) docLength above.
            if (bufferWriteTimer !== 0) clearTimeout(bufferWriteTimer);
            bufferWriteTimer = window.setTimeout(() => {
              bufferWriteTimer = 0;
              const v = view as { state: { doc: { toString(): string } } } | null;
              if (v) {
                setEditorBuffer(bufferKey, {
                  doc: v.state.doc.toString(),
                  dirty: true,
                  scrollTop: desiredScrollTop ?? 0,
                  mtimeMs: currentMeta.mtime_ms,
                });
              }
            }, 300);
          }
          if (bufferSync && hostBufferId && !hostSyncBroken) {
            // Host shared-buffer write-back (debounced): persists
            // the unsaved doc on the Host Session so it survives
            // this Client's death and seeds the next opener.
            if (hostSyncTimer !== 0) clearTimeout(hostSyncTimer);
            hostSyncTimer = window.setTimeout(() => {
              hostSyncTimer = 0;
              const v = view as { state: { doc: { toString(): string } } } | null;
              if (v && bufferSync && hostBufferId && !hostSyncBroken) {
                void writeEditorBuffer(
                  bufferSync,
                  hostBufferId,
                  path,
                  v.state.doc.toString(),
                  false,
                ).then((ok) => {
                  if (!ok) hostSyncBroken = true;
                });
              }
            }, 600);
          }
        }
      }),
      // In-editor fallback for contexts without the global keybinds.
      c.Prec.highest(
        c.keymap.of([
          {
            key: "Mod-s",
            preventDefault: true,
            run: () => {
              void save();
              return true;
            },
          },
        ]),
      ),
    ];
    const nextView = new c.EditorView({
      parent: hostEl,
      state: c.EditorState.create({ doc, extensions }),
    });
    view = nextView;
    docLength = nextView.state.doc.length;
    nextView.scrollDOM.addEventListener("scroll", onEditorScroll);
    // Session restore / remembered position, applied once the view has laid
    // out (rAF); a display:none pane clamps to 0 and FileWorkspace re-applies
    // this when the tab becomes visible again.
    applyDesiredScroll();
    // Lazy per-language grammar (async, swapped into its compartment).
    const desc = c.LanguageDescription.matchFilename(c.languages, basename(path));
    if (desc) {
      const targetCompartment = languageCompartment;
      void desc
        .load()
        .then((support) => {
          if (view === nextView && targetCompartment) {
            nextView.dispatch({
              effects: targetCompartment.reconfigure(support),
            });
          }
        })
        .catch(() => {
          // Grammar load failures degrade to plain text silently.
        });
    }
  }

  function editorWrapExt(): import("@codemirror/state").Extension {
    return editorPrefs.wrap ? cm!.lineWrapping : [];
  }

  /** Follows the wrap preference (the toggle lives in the tab strip). */
  $effect(() => {
    const wanted = editorPrefs.wrap;
    if (wrapCompartment && cm && view) {
      (view as { dispatch(e: unknown): void }).dispatch({
        effects: wrapCompartment.reconfigure(wanted ? cm.lineWrapping : []),
      });
    }
  });

  // --- Save / reload -----------------------------------------------------------

  /** Serialize + write. Returns false when a conflict dialog is pending. */
  /**
   * After a successful disk save, force-write the saved text to the
   * Host buffer so the next opener seeds current content (the
   * buffer's base version predates this save, hence force). Best
   * effort — a refusal just stops syncing until the next open.
   */
  function resyncHostBufferAfterSave(text: string): void {
    if (!bufferSync || !hostBufferId) return;
    if (hostSyncTimer !== 0) {
      clearTimeout(hostSyncTimer);
      hostSyncTimer = 0;
    }
    void writeEditorBuffer(bufferSync, hostBufferId, path, text, true).then(
      (ok) => {
        if (!ok) hostSyncBroken = true;
      },
    );
  }

  export async function save(): Promise<boolean> {
    if (!view || !cm || status !== "ready") return false;
    if (io?.readonly) {
      toast("This file is read-only here and cannot be saved.", { kind: "error" });
      return false;
    }
    const text = (view as { state: { doc: { toString(): string } } }).state.doc.toString();
    const bytes = encoder.encode(text);
    try {
      if (!checkpointed) {
        if (io) {
          await io.checkpoint?.();
        } else {
          await checkpointCreate(repoId, `edit-file: ${path}`);
        }
        checkpointed = true;
      }
      const saved = io
        ? await io.write(bytes, currentMeta.mtime_ms)
        : await writeFile(repoId, path, bytes, currentMeta.mtime_ms);
      currentMeta = { ...currentMeta, mtime_ms: saved.mtime_ms };
      if (bufferKey) {
        setEditorBuffer(bufferKey, {
          doc: text,
          dirty: false,
          scrollTop: desiredScrollTop ?? 0,
          mtimeMs: saved.mtime_ms,
        });
      }
      dirty = false;
      resyncHostBufferAfterSave(text);
      onSaved?.();
      return true;
    } catch (err) {
      if (String(err).includes("changed on disk")) {
        conflictOpen = true;
      } else {
        toast(String(err), { kind: "error" });
      }
      return false;
    }
  }

  /** Re-read from disk (conflict dialog "Reload"): fresh stat + remount. */
  export async function reload(): Promise<void> {
    const token = ++loadToken;
    try {
      const [bytes, fresh] = io
        ? [await io.read(), await io.stat()]
        : await Promise.all([
            readFile(repoId, path),
            import("$lib/ipc/client").then((m) => m.statFile(repoId, path)),
          ]);
      if (token !== loadToken) return;
      currentMeta = { ...currentMeta, mtime_ms: fresh.mtime_ms };
      checkpointed = false;
      const text = decoder.decode(bytes);
      mount(host, text);
      if (bufferKey) {
        setEditorBuffer(bufferKey, {
          doc: text,
          dirty: false,
          scrollTop: desiredScrollTop ?? 0,
          mtimeMs: fresh.mtime_ms,
        });
      }
    } catch (err) {
      toast(String(err), { kind: "error" });
    }
  }

  // --- Conflict dialog -----------------------------------------------------------

  let conflictOpen = $state(false);

  function conflictReload(): void {
    conflictOpen = false;
    dirty = false;
    void reload();
  }

  function conflictKeepMine(): void {
    conflictOpen = false;
    void (async () => {
      try {
        const text = (view as { state: { doc: { toString(): string } } }).state.doc.toString();
        const saved = io
          ? await io.write(encoder.encode(text), null)
          : await writeFile(repoId, path, encoder.encode(text), null);
        currentMeta = { ...currentMeta, mtime_ms: saved.mtime_ms };
        if (bufferKey) {
          setEditorBuffer(bufferKey, {
            doc: text,
            dirty: false,
            scrollTop: desiredScrollTop ?? 0,
            mtimeMs: saved.mtime_ms,
          });
        }
        dirty = false;
        resyncHostBufferAfterSave(text);
        onSaved?.();
      } catch (err) {
        toast(String(err), { kind: "error" });
      }
    })();
  }
</script>

<div class="editor flex h-full min-h-0 min-w-0 flex-col bg-card {showPreview ? 'flex-row' : ''}">
  <!-- The host exists for the whole component lifetime (mounting into a
       node that only appears later would oscillate: ready → host binds →
       effect re-runs → loading → host unbinds). Loading/error state is
       an overlay on top of the (hidden) host instead. -->
  {#if status === "loading"}
    <p class="state m-auto inline-flex items-center gap-ui-4 text-ui-base text-muted-foreground" role="status"><Spinner class="size-3" role="presentation" aria-hidden="true" /> Loading {path}…</p>
  {:else if status === "error"}
    <p class="state m-auto inline-flex items-center gap-ui-4 text-ui-base text-destructive" role="alert">{errorText}</p>
  {/if}
  <div
    class="cm-host flex-1 min-h-0 overflow-hidden {showPreview ? 'min-w-0' : ''} {status !== "ready" || editorHidden ? 'hidden' : ''}"
    bind:this={host}
    use:pinchScale={{
      getBaseScale: () => loadCodeTextScale(),
      onScale: (s) => {
        host?.style.setProperty(
          "--editor-font-size",
          `${EDITOR_BASE_FONT_REM * s}rem`,
        );
      },
      onCommit: (s) => saveCodeTextScale(s),
    }}
  ></div>
  {#if showPreview}
    <div class="preview-host flex-[1_1_50%] min-w-0 min-h-0 border-l border-border {editorHidden ? 'border-l-0' : ''}">
      {#if isHtmlPath(path)}
        <!-- Rendered HTML in a sandboxed iframe (no script sanitiser in
             this path; see HtmlPreview). HtmlPreview is dependency-free,
             so unlike the markdown half it needs no lazy chunk. -->
        <HtmlPreview html={previewHtml} label={path} />
      {:else}
        {#await import("./MarkdownPreview.svelte") then { default: Preview }}
          <Preview
            bind:this={previewRef}
            {path}
            getDoc={getDocText}
            version={docVersion}
            docLength={docLength}
            onJumpToLine={jumpToLine}
            resolveImage={io ? undefined : resolvePreviewImage}
            onOpenFile={io
              ? undefined
              : (rel) => emitUiEvent("files-open-path", { repoId, path: rel })}
          />
        {/await}
      {/if}
    </div>
  {/if}

  <ConfirmDialog
    bind:open={conflictOpen}
    title="File changed on disk"
    message="{path} was modified outside this window while you were editing. Reload the on-disk version, or keep your edits and overwrite the file?"
    confirmLabel="Reload from disk"
    cancelLabel="Cancel"
    alternateLabel="Overwrite file"
    alternateDanger
    onConfirm={conflictReload}
    onCancel={() => (conflictOpen = false)}
    onAlternate={conflictKeepMine}
  />
</div>

<style>
  /*
   * Deliberate residual CSS: CodeMirror-generated DOM (`.cm-editor` is
   * created by the CM view, not this template), so the rules can't live in
   * markup utilities. Everything else in this component is Tailwind.
   */
  .cm-host :global(.cm-editor) {
    height: 100%;
  }

  .cm-host :global(.cm-editor.cm-focused) {
    outline: none;
  }
</style>
