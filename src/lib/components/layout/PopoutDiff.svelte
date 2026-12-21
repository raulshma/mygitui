<script lang="ts">
  /**
   * PopoutDiff — the `?panel=diff` popout window's whole content.
   *
   * The in-workspace diff pane shows the selected file's diff streamed by
   * RepoView; a popped-out window has no RepoView state, so this component
   * wires its own: it streams the full working-tree diff (HEAD → worktree)
   * on mount, re-streams when the backend announces repo changes, and via
   * the Refresh button. Renders DiffViewer alone, filling the window.
   */
  import { cancelDiffStream, streamDiff } from "$lib/ipc/client";
  import type { FileDiff, RepoId } from "$lib/ipc/types";
  import { onRepoChange } from "$lib/events/repoEvents";
  import DiffViewer from "$lib/components/diff/DiffViewer.svelte";
  import { createTextLoader } from "$lib/components/diff/textLoad";
  import { repoDiffSources } from "$lib/preview/sources";
  import { worktreeOpenAction } from "$lib/preview/actions";
  import { repoRootFor } from "$lib/stores/tabs.svelte";
  import { Button } from "$lib/components/ui/button/index.js";
  import { describeError } from "$lib/errors";
  import { diffPrefs } from "$lib/diff/diffPrefs.svelte";

  let { repoId }: { repoId: RepoId } = $props();

  const textLoader = $derived(
    createTextLoader(repoId, { old: "head", new: "worktree" }),
  );

  /** ADR 0020 preview sources (head → worktree, the streamed pair). */
  const previewSources = $derived(
    repoDiffSources(repoId, { old: "head", new: "worktree" }),
  );

  let files = $state<FileDiff[]>([]);
  let loading = $state(false);
  let error = $state<string | null>(null);
  /** Generation counter; bumping re-triggers the streaming effect. */
  let reload = $state(0);
  /**
   * The cleanup-time backend cancel of the previous run, while still in
   * flight. `$effect` cleanup cannot be awaited, so the replacement run
   * awaits this promise before opening its stream — otherwise the
   * late-arriving cancel lands on the NEW stream (same `popout-diff`
   * consumer slot) and blanks the popout (review finding; RepoView
   * awaits its cancel before re-streaming for the same reason).
   */
  let pendingCancel: Promise<void> | null = null;

  $effect(() => {
    const id = repoId;
    const generation = reload;
    // Whitespace mode + hunk context (tasks 1.8/1.9): reading the shared
    // prefs here re-streams with the new backend options on toolbar flips.
    const wsMode = diffPrefs.wsMode;
    const contextLines = diffPrefs.contextLines;
    // Stream the whole worktree diff; pages accumulate into `files`.
    files = [];
    loading = true;
    error = null;
    const priorCancel = pendingCancel;
    pendingCancel = null;
    void (async () => {
      // Sequence after the previous run's cancel (see pendingCancel): on
      // first mount there is none and the stream opens immediately.
      if (priorCancel !== null) await priorCancel.catch(() => {});
      if (generation !== reload) return;
      await streamDiff(
        id,
        "head",
        "worktree",
        (page) => {
          // Stale-page guard, twin of RepoView's `diffToken` check in its diff
          // stream callback: a debounced `reload` bump re-runs this effect and
          // resets `files` while the previous stream may still be paging —
          // without the generation gate its late pages interleave into the
          // fresh array as duplicates.
          if (generation !== reload) return;
          files = [...files, ...page];
        },
        undefined,
        // Own stream slot so the popout never supersedes the workspace's
        // diff stream (per-consumer slots backend-side).
        "popout-diff",
        wsMode !== "all",
        { contextLines, whitespace: wsMode },
      )
        .then(() => {
          if (generation === reload) loading = false;
        })
        .catch((err: unknown) => {
          if (generation !== reload) return;
          loading = false;
          error = describeError(err);
        });
    })();
    return () => {
      // Explicit backend cancel for this popout's own slot (the workspace
      // stream is a different consumer and stays untouched): without it
      // the backend keeps building patches until a replacement stream
      // supersedes this one. Recorded (not just fired) so a replacement
      // run can await it above; on unmount the window/repo may already
      // be gone, hence the swallowed rejection.
      pendingCancel = cancelDiffStream(id, "popout-diff")
        .then(() => undefined)
        .catch(() => {});
    };
  });

  // The popout has no tab store; register with the shared event module.
  // Policy: this pane streams the whole worktree diff, so ANY backend change
  // for this repo (workdir churn, head moves, resyncs) may alter it — but a
  // save bursts several watcher events and each would restart the entire
  // stream (blanking the view and re-walking every page). Coalesce to one
  // trailing re-stream, same policy as FilesPanel's tree refresh.
  let repoChangeTimer: ReturnType<typeof setTimeout> | null = null;
  $effect(() => {
    const id = repoId;
    const unregister = onRepoChange({
      filter: (change) => change.repo_id === id,
      handle: () => {
        if (repoChangeTimer) clearTimeout(repoChangeTimer);
        repoChangeTimer = setTimeout(() => {
          repoChangeTimer = null;
          reload += 1;
        }, 500);
      },
    });
    return () => {
      unregister();
      if (repoChangeTimer) {
        clearTimeout(repoChangeTimer);
        repoChangeTimer = null;
      }
    };
  });
</script>

<section
  class="popout-diff flex h-dvh min-h-0 flex-col bg-card text-card-foreground"
>
  <header
    class="bar flex flex-none items-center gap-2 border-b border-border bg-popover px-2.5 py-1 text-ui-base"
  >
    <span class="title font-medium">Working tree diff</span>
    <span class="spacer flex-1"></span>
    {#if loading}
      <span class="state text-muted-foreground" role="status">Loading…</span>
    {:else if error}
      <span class="state err text-destructive" role="alert">{error}</span>
    {:else}
      <span class="state text-muted-foreground" role="status"
        >{files.length} file{files.length === 1 ? "" : "s"}</span
      >
    {/if}
    <Button
      class="refresh h-auto flex-none rounded-full px-2.5 py-px text-ui-meta hover:bg-accent hover:text-accent-foreground focus-visible:bg-accent focus-visible:text-accent-foreground focus-visible:outline-2 focus-visible:outline-primary focus-visible:-outline-offset-2 focus-visible:ring-0"
      variant="outline"
      size="sm"
      type="button"
      onclick={() => (reload += 1)}
    >
      Refresh
    </Button>
  </header>

  {#if error && files.length === 0}
    <p class="empty px-4 py-8 text-center text-muted-foreground">
      Could not load the diff.
    </p>
  {:else}
    <div class="viewer flex min-h-0 flex-1 flex-col [&>*]:min-h-0 [&>*]:flex-1">
      <DiffViewer {files} onLoadText={textLoader} sources={previewSources} onOpenWithSystemApp={(file, diffSide) => worktreeOpenAction({ root: repoRootFor(repoId), repoId, path: file.path, isWorktreeSide: diffSide === "new" })} />
    </div>
  {/if}
</section>
