<script lang="ts">
  /**
   * M3 conflict editor (E1 lane): resolves the marker previews the engine
   * writes into the workdir for conflicted paths (see `engine::merge`).
   *
   * Layout: conflicted-file sidebar (✓ = marked resolved, • = unsaved
   * choices) + a main pane that renders the selected file's segments in
   * order — plain context lines and, per conflict, ours/theirs panes side
   * by side with Choose ours / Choose theirs / Edit. Edit swaps the panes
   * for an inline textarea prefilled with the current effective content
   * (ours until edited); typed text is custom content and wins over the
   * buttons wherever no explicit choice was made afterwards.
   *
   * Persistence: "Mark resolved" serializes the file (resolved conflicts →
   * chosen content, unresolved → markers kept verbatim) and calls
   * `conflictResolve(repoId, path, "both", bytes)` — the engine gives the
   * custom bytes precedence, writing + staging + resolving in one step.
   * Any choice change after a mark un-marks the file (the mark would be
   * stale). Files whose workdir copy parses to zero conflicts (binary,
   * already flat) are sent through unchanged so the path still resolves.
   * Resolved writes restore the original file's BOM and dominant
   * line-ending style; files that are not valid UTF-8 are shown lossily and
   * never re-encoded — conflicts in them cannot be resolved in-editor (the
   * write would corrupt their bytes), while zero-conflict files still pass
   * through byte-exactly.
   *
   * Workdir content arrives through `client.readFile` (`repo_read_file`,
   * appended for this lane) once per file, lazily on first selection.
   *
   * Top bar: the conflict source chip (merge / cherry-pick / revert /
   * rebase), "Resolved: k of n" progress, Abort (two-step confirm →
   * the abort command matching the stamped source: mergeAbort /
   * rebaseAbort / sequencerAbort, then `onResolved`) and Done (enabled only when every file is
   * marked → `onResolved`). Keyboard: Ctrl+Enter marks the current file
   * resolved, F3 jumps to the next unresolved conflict (next unmarked file
   * when the current one is clean). Errors toast; resolution is busy-gated
   * per file.
   */
  import { tick } from "svelte";
  import {
    conflictResolve,
    mergeAbort,
    readFile,
    rebaseAbort,
    sequencerAbort,
  } from "$lib/ipc/client";
  import type { ConflictFile } from "$lib/ipc/types";
  import { toast } from "$lib/toast";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Badge } from "$lib/components/ui/badge/index.js";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import { OverlayLayer, overlayStack } from "$lib/state/overlays.svelte";
  import {
    applyResolutions,
    countConflicts,
    decodeUtf8,
    decodeUtf8Strict,
    effectiveContent,
    encodeResolved,
    parseConflicts,
    unresolvedConflicts,
    type ResolutionChoice,
    type Segment,
  } from "./conflictModel";
  import { describeError } from "$lib/errors";
import { ai } from "$lib/ai/ai.svelte";
import type { AiRunOptions } from "$lib/ai/ai.svelte";
import AiFeatureButton from "$lib/components/ai/AiFeatureButton.svelte";
import type { FeatureOutcome } from "$lib/ai/features";

  let {
    repoId,
    files,
    onResolved,
    onClose,
  }: {
    repoId: string;
    files: ConflictFile[];
    /** After all conflicts resolved (parent refreshes status). */
    onResolved: () => void;
    onClose: () => void;
  } = $props();

  // ---------------------------------------------------------------------------
  // State (all keyed by workdir path)
  // ---------------------------------------------------------------------------

  /** Decoded workdir text per file; null/absent = not loaded yet. */
  let texts = $state<Record<string, string | null>>({});
  /** Raw bytes per file (fallback for unparseable / binary content). */
  let rawBytes = $state<Record<string, Uint8Array | null>>({});
  let loadErrors = $state<Record<string, string>>({});
  /** Explicit per-conflict choices: path → (conflict index → choice). */
  let choicesByFile = $state<Record<string, Record<number, ResolutionChoice>>>({});
  /** Custom edited content: path → (conflict index → text). */
  let customsByFile = $state<Record<string, Record<number, string>>>({});
  /** Files pushed through `conflict_resolve` (staged + resolved). */
  let marked = $state<Record<string, boolean>>({});
  /** Conflict ordinal currently open in the Edit textarea, per file. */
  let editing = $state<Record<string, number>>({});
  /**
   * Files whose bytes are not valid UTF-8 (strict decode failed). Their
   * content is shown lossily and never re-encoded — see `ensureLoaded`.
   */
  let nonUtf8 = $state<Record<string, boolean>>({});

  // "" until the validity effect below picks the first file (avoids
  // capturing only the initial `files` value).
  let selectedPath = $state("");
  let cursor = $state(0);
  /**
   * What the editor is doing right now: resolving one file, or aborting
   * the merge. One tagged union — the old encoding doubled a file path
   * with the magic `"::abort"` sentinel, which any real path could
   * collide with and which `busy` alone could not distinguish.
   */
  let busyState = $state<{ kind: "resolve"; path: string } | { kind: "abort" } | null>(
    null,
  );
  let abortArmed = $state(false);

  /** Conflict block elements by ordinal (scroll targets; non-reactive). */
  const blockEls: Record<number, HTMLElement | undefined> = {};

  // ---------------------------------------------------------------------------
  // Derived view of the selected file
  // ---------------------------------------------------------------------------

  const selected = $derived(
    files.find((f) => f.path === selectedPath) ?? files[0] ?? null,
  );
  const text = $derived(
    selected && texts[selected.path] !== undefined ? (texts[selected.path] ?? null) : null,
  );
  const segments = $derived(
    selected && text !== null ? parseConflicts(text, selected.path) : ([] as Segment[]),
  );
  const conflictSegments = $derived(
    segments.flatMap((s) => (s.type === "conflict" ? [s] : [])),
  );
  const choiceMap = $derived(mapOf(choicesByFile, selected?.path));
  const customMap = $derived(mapOf(customsByFile, selected?.path));
  const total = $derived(conflictSegments.length);
  const unresolved = $derived(unresolvedConflicts(segments, choiceMap, customMap));
  const resolvedFiles = $derived(files.filter((f) => marked[f.path]).length);
  const allResolved = $derived(files.length > 0 && resolvedFiles === files.length);
  const busy = $derived(busyState !== null);
  /** Path of the resolve in progress, or null (abort busy has no path). */
  const resolvingPath = $derived(
    busyState?.kind === "resolve" ? busyState.path : null,
  );
  /** Unsaved choices/custom text that a "Mark resolved" has not persisted. */
  const dirty = $derived(
    selected !== null && !marked[selected.path] && fileDirty(selected.path),
  );
  /** The selected file's bytes are not valid UTF-8 (writes gated). */
  const nonUtf8Selected = $derived(selected !== null && nonUtf8[selected.path] === true);
  /** Non-UTF-8 files with conflict markers: nothing can be written from editor text. */
  const writeBlocked = $derived(nonUtf8Selected && total > 0);

  /** Segments in file order with their conflict ordinals attached. */
  const renderItems = $derived.by(() => {
    let ordinal = -1;
    return segments.map((segment, key) => {
      if (segment.type === "line") return { kind: "line" as const, segment, key };
      ordinal += 1;
      return { kind: "conflict" as const, segment, ordinal, key };
    });
  });

  /** Plain record → Map (the pure model works on Maps). */
  function mapOf<T>(
    record: Record<string, Record<number, T>>,
    path: string | undefined,
  ): Map<number, T> {
    const out = new Map<number, T>();
    const inner = path === undefined ? undefined : record[path];
    if (inner !== undefined) {
      for (const key of Object.keys(inner)) {
        const value = inner[Number(key)];
        if (value !== undefined) out.set(Number(key), value);
      }
    }
    return out;
  }

  function errorMessage(err: unknown): string {
    return describeError(err);
  }

  /** Conflict count of a (loaded) file; null while content is unavailable. */
  function fileConflictTotal(path: string): number | null {
    const body = texts[path];
    if (body === null || body === undefined) return null;
    return countConflicts(parseConflicts(body, path));
  }

  /** Sidebar marker: has unpersisted choices / custom edits. */
  function fileDirty(path: string): boolean {
    return (
      Object.keys(choicesByFile[path] ?? {}).length > 0 ||
      Object.keys(customsByFile[path] ?? {}).length > 0
    );
  }

  // ---------------------------------------------------------------------------
  // Loading (readFile once per file)
  // ---------------------------------------------------------------------------

  async function ensureLoaded(path: string): Promise<void> {
    if (texts[path] !== undefined || loadErrors[path] !== undefined) return;
    try {
      const bytes = await readFile(repoId, path);
      // A file the engine lists as conflicted always has marker content on
      // disk, so an empty load means the transport handed us nothing (the
      // QA2-#9 envelope bug). Treating it as loaded would render 0/0
      // conflicts and let "Mark resolved" write the empty buffer back,
      // truncating the file. Surface it as a load error instead.
      if (bytes.length === 0) {
        loadErrors[path] =
          "File loaded empty — the workdir copy should contain conflict markers. Retry the load.";
        return;
      }
      rawBytes[path] = bytes;
      const strict = decodeUtf8Strict(bytes);
      if (strict === null) {
        // not valid UTF-8: the lossy view below keeps marker detection and
        // the byte-exact pass-through working, but re-encoding editor text
        // would replace every invalid byte with U+FFFD, so all resolution
        // writes are gated off for this file (see `writeBlocked`).
        nonUtf8[path] = true;
        texts[path] = decodeUtf8(bytes);
        toast(
          `${path}: not valid UTF-8 — shown lossily; conflict resolution is disabled because re-encoding would corrupt the file`,
          { kind: "error" },
        );
      } else {
        texts[path] = strict;
      }
    } catch (err) {
      loadErrors[path] = errorMessage(err);
    }
  }

  $effect(() => {
    // `selected` falls back to the first file before the selection effect
    // has assigned `selectedPath`; load through it so the initial mount
    // never sits empty at 0/0 conflicts.
    const path = selected?.path ?? "";
    if (path !== "") void ensureLoaded(path);
  });

  // Keep the selection valid when the parent refreshes `files`.
  $effect(() => {
    if (files.length > 0 && !files.some((f) => f.path === selectedPath)) {
      selectedPath = files[0]!.path;
    }
  });

  function retryLoad(path: string): void {
    delete loadErrors[path];
    void ensureLoaded(path);
  }

  // ---------------------------------------------------------------------------
  // Choices, custom edits, navigation
  // ---------------------------------------------------------------------------

  /** Any mutation invalidates a previous mark for that file. */
  function touch(path: string): void {
    if (marked[path]) marked[path] = false;
  }

  function choose(index: number, choice: "ours" | "theirs"): void {
    const path = selected?.path;
    if (path === undefined || resolvingPath === path) return;
    choicesByFile[path] = { ...(choicesByFile[path] ?? {}), [index]: choice };
    if (customsByFile[path]?.[index] !== undefined) {
      const customs = { ...customsByFile[path] };
      delete customs[index];
      customsByFile[path] = customs;
    }
    touch(path);
    cursor = index;
  }

  function startEdit(index: number): void {
    const path = selected?.path;
    if (path === undefined || resolvingPath === path) return;
    const customs = { ...(customsByFile[path] ?? {}) };
    // Prefill with the current effective content (ours until edited).
    if (customs[index] === undefined) {
      customs[index] = conflictSegments[index]?.ours ?? "";
    }
    customsByFile[path] = customs;
    editing[path] = index;
    cursor = index;
    touch(path);
  }

  function stopEdit(): void {
    const path = selected?.path;
    if (path === undefined) return;
    delete editing[path];
  }

  function setCustom(index: number, value: string): void {
    const path = selected?.path;
    if (path === undefined) return;
    customsByFile[path] = { ...(customsByFile[path] ?? {}), [index]: value };
    touch(path);
  }

  /** Bulk-fill every conflict in the current file (quick action). */
  function resolveAll(choice: "ours" | "theirs"): void {
    const path = selected?.path;
    if (path === undefined || resolvingPath === path || total === 0) return;
    const next: Record<number, ResolutionChoice> = { ...(choicesByFile[path] ?? {}) };
    for (let i = 0; i < total; i++) next[i] = choice;
    choicesByFile[path] = next;
    delete editing[path];
    touch(path);
  }

  function conflictStatus(index: number): string {
    if (customMap.has(index)) return "edited";
    const choice = choiceMap.get(index);
    return choice === undefined ? "unresolved" : choice;
  }

  function isResolved(index: number): boolean {
    return customMap.has(index) || choiceMap.has(index);
  }

  function isEditing(index: number): boolean {
    return selected !== null && editing[selected.path] === index;
  }

  /** Draft text for the Edit textarea (custom wins, else effective). */
  function draftFor(index: number): string {
    const conflict = conflictSegments[index];
    if (conflict === undefined || selected === null) return "";
    return effectiveContent(conflict, choiceMap, customMap, index);
  }

  async function reveal(index: number): Promise<void> {
    cursor = index;
    await tick();
    blockEls[index]?.scrollIntoView({ block: "center" });
  }

  /** F3: next unresolved conflict; past the last one, the next unmarked file. */
  async function nextUnresolved(): Promise<void> {
    const upcoming = unresolved.find((index) => index > cursor) ?? unresolved[0];
    if (upcoming !== undefined) {
      await reveal(upcoming);
      return;
    }
    const startIndex = files.findIndex((f) => f.path === selectedPath);
    for (let step = 1; step <= files.length; step++) {
      const file = files[(startIndex + step) % files.length];
      if (file === undefined || marked[file.path]) continue;
      selectedPath = file.path;
      cursor = 0;
      return;
    }
    toast("No unresolved conflicts left", { kind: "info" });
  }

  async function prevConflict(): Promise<void> {
    if (total === 0) return;
    await reveal((cursor - 1 + total) % total);
  }

  // -- M13: AI conflict suggestion ----------------------------------------------

  /** Cap for the surrounding file content sent as context. */
  const SUGGEST_CONTEXT_CHARS = 8_000;

  /** conflict-assist: both sides + the file's (capped) marked content. */
  function runSuggest(index: number, opts?: AiRunOptions): Promise<FeatureOutcome> {
    const path = selected?.path;
    const conflict = conflictSegments[index];
    if (path === undefined || conflict === undefined) {
      return Promise.reject(new Error("this conflict is no longer loaded"));
    }
    const body = text ?? "";
    const context = body.length > SUGGEST_CONTEXT_CHARS ? body.slice(0, SUGGEST_CONTEXT_CHARS) : body;
    return ai.run(
      "conflict-assist",
      { repoId, path, ours: conflict.ours, theirs: conflict.theirs, diff: context },
      undefined,
      opts,
    );
  }

  /**
   * Applies a parsed suggestion into the conflict's custom-text field and
   * opens the Edit textarea on it — advisory by construction: nothing is
   * resolved or staged until the user reviews and marks it resolved.
   */
  function onSuggestion(index: number, outcome: FeatureOutcome): void {
    const path = selected?.path;
    if (path === undefined) return;
    const suggestion = outcome.text ?? "";
    if (suggestion.length === 0) {
      toast("AI returned an empty suggestion", { kind: "info" });
      return;
    }
    customsByFile[path] = { ...(customsByFile[path] ?? {}), [index]: suggestion };
    editing[path] = index;
    cursor = index;
    touch(path);
  }

  function onKeydown(event: KeyboardEvent): void {
    if ((event.ctrlKey || event.metaKey) && event.key === "Enter") {
      event.preventDefault();
      void markResolved();
    } else if (event.key === "F3") {
      event.preventDefault();
      void nextUnresolved();
    }
  }

  // ---------------------------------------------------------------------------
  // Persistence
  // ---------------------------------------------------------------------------

  /**
   * The bytes "Mark resolved" sends: the serialized file with resolutions
   * applied; zero-conflict files go through as the untouched original bytes
   * (re-encoding decoded binary would corrupt it). Non-UTF-8 files are also
   * never re-encoded — `markResolved` gates them before we get here, but the
   * pass-through stands regardless. Everything else goes through
   * `encodeResolved`, which restores the original's BOM and dominant
   * line-ending style.
   */
  function serializeFor(path: string): Uint8Array {
    const body = texts[path];
    const original = rawBytes[path];
    if (body === null || body === undefined) return Uint8Array.from(original ?? []);
    const fileSegments = parseConflicts(body, path);
    if (countConflicts(fileSegments) === 0) return Uint8Array.from(original ?? []);
    if (nonUtf8[path] === true) return Uint8Array.from(original ?? []);
    return encodeResolved(
      applyResolutions(fileSegments, mapOf(choicesByFile, path), mapOf(customsByFile, path)),
      original ?? [],
    );
  }

  async function markResolved(): Promise<void> {
    const file = selected;
    if (file === null || busyState !== null) return;
    if (text === null) {
      toast(`Cannot resolve ${file.path}: content not loaded`, { kind: "error" });
      return;
    }
    if (writeBlocked) {
      toast(
        `${file.path}: not valid UTF-8 — conflicts cannot be resolved here because re-encoding the file would corrupt its bytes`,
        { kind: "error" },
      );
      return;
    }
    if (unresolved.length > 0) {
      toast(
        `${file.path}: ${unresolved.length} conflict${unresolved.length === 1 ? "" : "s"} still unresolved`,
        { kind: "error" },
      );
      return;
    }
    const bytes = serializeFor(file.path);
    const original = rawBytes[file.path];
    // Defense-in-depth (QA2-#9): never write empty bytes over a file that
    // loaded non-empty — that is the truncation failure mode if a future
    // transport regression hands back nothing.
    if (bytes.length === 0 && (original?.length ?? 0) > 0) {
      toast(
        `${file.path}: refusing to write an empty resolution over the loaded file — retry the load`,
        { kind: "error" },
      );
      return;
    }
    busyState = { kind: "resolve", path: file.path };
    try {
      await conflictResolve(repoId, file.path, "both", bytes);
      marked[file.path] = true;
      delete editing[file.path];
      const next = files.find((f) => !marked[f.path]);
      if (next !== undefined && next.path !== file.path) {
        selectedPath = next.path;
        cursor = 0;
      }
    } catch (err) {
      toast(`Resolving ${file.path} failed: ${errorMessage(err)}`, { kind: "error" });
    } finally {
      busyState = null;
    }
  }

  let abortTimer: ReturnType<typeof setTimeout> | undefined;

  // The armed-abort state must not outlive the editor: an unmount between
  // the two clicks would otherwise leave a pending timer writing to dead
  // state and ambiguous semantics on the next mount.
  $effect(() => {
    return () => {
      clearTimeout(abortTimer);
      abortArmed = false;
    };
  });

  // Registry #10: occupy the lowest overlay layer while mounted, so the
  // palette/context-menu Escape arbitration knows this surface exists.
  $effect(() => {
    overlayStack.open("conflict-editor", OverlayLayer.panel);
    return () => overlayStack.close("conflict-editor");
  });

  /**
   * The engine stamps every conflict file with the in-progress op that
   * produced it ("merge" | "rebase" | "cherry-pick" | "revert"); each op
   * has its own backend abort command (QA2-#10 — aborting a rebase via
   * `mergeAbort` errors with "no merge in progress").
   */
  const abortSource = $derived(files[0]?.source ?? "merge");
  const abortNoun = $derived(
    abortSource === "rebase"
      ? "rebase"
      : abortSource === "cherry-pick" || abortSource === "revert"
        ? "cherry-pick/revert"
        : "merge",
  );
  const abortFailureLabel = $derived(
    abortNoun === "merge"
      ? "Merge abort"
      : abortNoun === "rebase"
        ? "Rebase abort"
        : "Cherry-pick/revert abort",
  );

  function dispatchAbort(): Promise<void> {
    if (abortSource === "rebase") return rebaseAbort(repoId);
    if (abortSource === "cherry-pick" || abortSource === "revert") {
      return sequencerAbort(repoId);
    }
    return mergeAbort(repoId);
  }

  /** First click arms (4 s), second click aborts the operation for real. */
  async function abortMerge(): Promise<void> {
    if (!abortArmed) {
      abortArmed = true;
      clearTimeout(abortTimer);
      abortTimer = setTimeout(() => (abortArmed = false), 4_000);
      return;
    }
    abortArmed = false;
    clearTimeout(abortTimer);
    if (busyState !== null) return;
    busyState = { kind: "abort" };
    try {
      await dispatchAbort();
      onResolved();
    } catch (err) {
      toast(`${abortFailureLabel} failed: ${errorMessage(err)}`, { kind: "error" });
    } finally {
      busyState = null;
    }
  }

  /** Classes for the small toolbar buttons (idle vs tonal emphasis). */
  const tbIdle = "text-muted-foreground";
  const tbTonal = "bg-primary/15 font-semibold text-primary-ink hover:bg-primary/25";
</script>

<!-- Shortcuts work anywhere while the editor is mounted (including inside
     the Edit textarea): Ctrl+Enter marks resolved, F3 jumps to the next
     unresolved conflict. -->
<svelte:window onkeydown={onKeydown} />

<div class="root flex h-full min-h-0 flex-col rounded-lg border border-border bg-background text-foreground text-ui-base">
  <header class="topbar flex flex-none items-center gap-2 border-b border-border px-2 py-1.5">
    <Hint label="Operation that produced these conflicts" side="bottom">
      {#snippet child({ props })}
        <Badge
          {...props}
          variant="outline"
          class="source h-auto whitespace-nowrap rounded-full border-transparent bg-primary/10 px-2 py-0.5 text-ui-micro font-semibold uppercase tracking-wider text-primary-ink"
        >
          {files[0]?.source ?? "merge"}
        </Badge>
      {/snippet}
    </Hint>
    <span
      class="progress overflow-hidden text-ellipsis whitespace-nowrap text-xs tabular-nums text-muted-foreground"
      aria-live="polite"
    >
      Resolved: {resolvedFiles} of {files.length} file{files.length === 1 ? "" : "s"}
      {#if selected}
        · {total - unresolved.length}/{total} conflicts in {selected.path}
      {/if}
    </span>
    <span class="spacer flex-1"></span>
    <Button
      variant={abortArmed ? "destructive" : "outline"}
      class={abortArmed ? "" : tbIdle}
      size="xs"
      type="button"
      disabled={busy}
      onclick={() => void abortMerge()}
    >
      {abortArmed ? "Confirm abort?" : `Abort ${abortNoun}`}
    </Button>
    <Button
      variant={!allResolved || busy ? "outline" : "ghost"}
      class={!allResolved || busy ? tbIdle : tbTonal}
      size="xs"
      type="button"
      disabled={!allResolved || busy}
      title={allResolved ? "Finish: every file is resolved and staged" : "Mark every file resolved first"}
      onclick={() => onResolved()}
    >
      Done
    </Button>
    <Button variant="outline" class={tbIdle} size="xs" type="button" aria-label="Close conflict editor" onclick={() => onClose()}>
      Close
    </Button>
  </header>

  <div class="body flex min-h-0 flex-1">
    <aside
      class="files flex w-56 flex-none flex-col gap-px overflow-y-auto border-r border-border py-1"
      aria-label="Conflicted files"
    >
      {#each files as file (file.path)}
        <Button
          variant="ghost"
          class={"file flex w-full min-w-0 justify-start gap-1.5 rounded-none px-2 py-1 text-left font-mono text-xs font-normal" +
            (file.path === selected?.path ? " bg-accent text-accent-foreground" : "") +
            (marked[file.path] ? " marked" : "")}
          type="button"
          aria-current={file.path === selected?.path ? "true" : undefined}
          onclick={() => {
            selectedPath = file.path;
            cursor = 0;
          }}
        >
          <span
            class={"mark w-3.5 flex-none text-center font-bold " +
              (marked[file.path] ? "text-[var(--app-added)]" : "text-primary-ink")}
            aria-hidden="true"
          >
            {#if resolvingPath === file.path}…{:else if marked[file.path]}✓{:else if fileDirty(file.path)}•{/if}
          </span>
          <span
            class={"filepath min-w-0 flex-1 overflow-hidden text-ellipsis whitespace-nowrap" +
              (marked[file.path] ? " line-through opacity-70" : "")}
          >{file.path}</span>
          {#if fileConflictTotal(file.path) !== null}
            <Badge variant="secondary" class="count h-auto flex-none rounded-full bg-muted px-1.5 text-ui-micro tabular-nums">{fileConflictTotal(file.path)}</Badge>
          {/if}
        </Button>
      {/each}
    </aside>

    <section class="main flex min-h-0 min-w-0 flex-1 flex-col" aria-label="Conflict editor">
      {#if selected === null}
        <p class="empty p-4 text-muted-foreground">No conflicted files.</p>
      {:else if loadErrors[selected.path] !== undefined}
        <div class="loaderror p-4 text-muted-foreground" role="alert">
          <p class="mb-2 text-destructive">Could not load {selected.path}: {loadErrors[selected.path]}</p>
          <Button variant="outline" class={tbIdle} size="xs" type="button" onclick={() => retryLoad(selected!.path)}>Retry</Button>
        </div>
      {:else if text === null}
        <p class="empty p-4 text-muted-foreground">Loading {selected.path}…</p>
      {:else}
        {#if !selected.has_base}
          <p class="hint flex-none bg-primary/10 px-2.5 py-1 text-ui-micro text-primary-ink" role="note">
            Base unavailable (rename/add conflict) — showing ours vs theirs only.
          </p>
        {/if}
        {#if nonUtf8Selected}
          <p
            class="hint flex-none bg-destructive/10 px-2.5 py-1 text-ui-micro text-destructive"
            role="alert"
          >
            {#if writeBlocked}
              Not valid UTF-8 — content is shown lossily and conflicts cannot be resolved here:
              re-encoding would replace the file's invalid bytes. Resolve it in an external editor
              instead.
            {:else}
              Not valid UTF-8 — marking resolved writes the original bytes unchanged.
            {/if}
          </p>
        {/if}
        <div class="content min-h-0 flex-1 overflow-auto p-2.5 font-mono text-xs leading-[1.35]">
          {#each renderItems as item (item.key)}
            {#if item.kind === "line"}
              <pre class="ctx m-0 whitespace-pre-wrap break-words text-muted-foreground">{item.segment.text}</pre>
            {:else}
              {@const index = item.ordinal}
              {@const conflict = item.segment}
              {@const st = conflictStatus(index)}
              <div
                class={"conflict my-1.5 overflow-hidden rounded-md border " +
                  (isResolved(index) ? "done border-[var(--app-added)]" : "border-border") +
                  (index === cursor ? " active outline-2 outline-primary" : "")}
                bind:this={blockEls[index]}
              >
                <div class="head flex flex-wrap items-center gap-1.5 border-b border-border bg-muted px-1.5 py-1">
                  <span class="idx tabular-nums text-muted-foreground">#{index + 1}</span>
                  <Badge
                    variant="outline"
                    class={"status h-auto rounded-full border-transparent px-1.5 uppercase tracking-wider " +
                      (st === "unresolved"
                        ? "bg-destructive/10 text-destructive"
                        : st === "edited"
                          ? "bg-secondary text-secondary-foreground"
                          : "bg-primary/15 text-primary-ink")}
                  >{st}</Badge>
                  <span class="head-spacer flex-1"></span>
                  <Button
                    variant="outline"
                    class={tbIdle}
                    size="xs"
                    type="button"
                    disabled={resolvingPath === selected.path || writeBlocked}
                    aria-label={`Choose ours for conflict ${index + 1}`}
                    onclick={() => choose(index, "ours")}>Choose ours</Button
                  >
                  <Button
                    variant="outline"
                    class={tbIdle}
                    size="xs"
                    type="button"
                    disabled={resolvingPath === selected.path || writeBlocked}
                    aria-label={`Choose theirs for conflict ${index + 1}`}
                    onclick={() => choose(index, "theirs")}>Choose theirs</Button
                  >
                  {#if isEditing(index)}
                    <Button
                      variant="outline"
                      class={tbIdle}
                      size="xs"
                      type="button"
                      disabled={resolvingPath === selected.path}
                      onclick={stopEdit}>Done editing</Button
                    >
                  {:else}
                    <Button
                      variant="outline"
                      class={tbIdle}
                      size="xs"
                      type="button"
                      disabled={resolvingPath === selected.path || writeBlocked}
                      aria-label={`Edit conflict ${index + 1}`}
                      onclick={() => startEdit(index)}>Edit</Button
                    >
                  {/if}
                  <!-- M13: AI suggestion lands in the Edit textarea — the
                       user reviews and applies it through the normal flow. -->
                  <AiFeatureButton
                    {repoId}
                    kind="conflict-assist"
                    label="AI suggest"
                    title="Suggest a resolution with AI"
                    confirmText={"Send both sides of this conflict to {backend} for a resolution suggestion?"}
                    errorPrefix="AI suggestion failed"
                    gateVisibility={false}
                    compact
                    disabled={resolvingPath === selected.path || writeBlocked}
                    run={(opts) => runSuggest(index, opts)}
                    onResult={(outcome) => onSuggestion(index, outcome)}
                  />
                </div>
                {#if isEditing(index)}
                  <textarea
                    class="custom block w-full box-border min-h-12 resize-y border-0 border-t border-border bg-card px-1.5 py-1 font-mono text-xs leading-[1.35] text-foreground focus-visible:outline-2 focus-visible:outline-ring focus-visible:-outline-offset-2"
                    aria-label={`Custom resolution for conflict ${index + 1}`}
                    rows={Math.max(3, (customMap.get(index) ?? "").split("\n").length)}
                    value={draftFor(index)}
                    disabled={resolvingPath === selected.path || writeBlocked}
                    oninput={(event) => setCustom(index, event.currentTarget.value)}
                  ></textarea>
                {:else}
                  <div class="panes grid grid-cols-2">
                    <pre
                      class={"pane ours m-0 min-w-0 whitespace-pre-wrap break-words border-r border-border bg-[var(--app-added-bg)] px-1.5 py-1" +
                        (choiceMap.get(index) === "ours" ? " picked shadow-[inset_0_0_0_2px_var(--primary)]" : "")}
                      >{conflict.ours}</pre
                    >
                    <pre
                      class={"pane theirs m-0 min-w-0 whitespace-pre-wrap break-words bg-[var(--app-modified-bg)] px-1.5 py-1" +
                        (choiceMap.get(index) === "theirs" ? " picked shadow-[inset_0_0_0_2px_var(--primary)]" : "")}
                      >{conflict.theirs}</pre
                    >
                  </div>
                {/if}
              </div>
            {/if}
          {/each}
        </div>

        <footer class="filebar flex flex-none flex-wrap items-center gap-1.5 border-t border-border px-2 py-1.5">
          <Button variant="outline" class={tbIdle} size="xs" type="button" disabled={total === 0} onclick={() => void prevConflict()}>
            ‹ Prev
          </Button>
          <Button
            variant="outline"
            class={tbIdle}
            size="xs"
            type="button"
            disabled={total === 0}
            onclick={() => void nextUnresolved()}>Next unresolved (F3)</Button
          >
          <span class="head-spacer flex-1"></span>
          <Button
            variant="outline"
            class={tbIdle}
            size="xs"
            type="button"
            disabled={total === 0 || resolvingPath === selected.path || writeBlocked}
            title="Resolve every conflict in this file with our side"
            onclick={() => resolveAll("ours")}>Resolve all ours</Button
          >
          <Button
            variant="outline"
            class={tbIdle}
            size="xs"
            type="button"
            disabled={total === 0 || resolvingPath === selected.path || writeBlocked}
            title="Resolve every conflict in this file with their side"
            onclick={() => resolveAll("theirs")}>Resolve all theirs</Button
          >
          <span class="head-spacer flex-1"></span>
          {#if dirty}
            <Hint label="Choices not written yet — mark the file resolved to persist" side="top">
              {#snippet child({ props })}
                <Badge
                  {...props}
                  variant="outline"
                  class="unsaved h-auto rounded-full border-transparent bg-primary/10 px-2 py-0.5 text-ui-micro text-primary-ink"
                >
                  unsaved
                </Badge>
              {/snippet}
            </Hint>
          {/if}
          <Button
            variant={resolvingPath === selected.path || text === null || unresolved.length > 0 || writeBlocked ? "outline" : "ghost"}
            class={"primary " + (resolvingPath === selected.path || text === null || unresolved.length > 0 || writeBlocked ? tbIdle : tbTonal)}
            size="xs"
            type="button"
            disabled={resolvingPath === selected.path || text === null || unresolved.length > 0 || writeBlocked}
            title={
              writeBlocked
                ? "Not valid UTF-8 — re-encoding this file would corrupt its bytes"
                : unresolved.length > 0
                  ? `${unresolved.length} conflict(s) still unresolved`
                  : "Write the resolved content, stage and clear the conflict"
            }
            onclick={() => void markResolved()}>Mark resolved (Ctrl+Enter)</Button
          >
        </footer>
      {/if}
    </section>
  </div>
</div>
