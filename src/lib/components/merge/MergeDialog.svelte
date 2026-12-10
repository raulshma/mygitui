<!--
  MergeDialog (M9 F2) — merge `branch` into the current branch with the
  `git merge` options mygitui exposes: a strategy radio (merge /
  fast-forward-only / --no-ff / squash), --no-commit, an editable merge
  message prefilled with the generated default, and `-X ours/theirs`
  conflict favor.

  The caller provides the branch name; this component owns the options form
  and the merge run. Outcomes toast (squashed / no-commit / merged /
  fast-forward / up-to-date); conflicts land in the existing banner +
  ConflictEditor flow (RepoView reacts to the refreshed status).

  Dirty guard (M12, lane C; collision-aware since 1.16): on open — and again
  fresh at confirm time — the dialog reads `repo_status` plus the incoming
  change set (merge-base → branch, via `repo_merge_base` + `repo_diff`) and
  blocks only when a dirty entry's path intersects the files the merge would
  touch (see mergeModel.ts), naming the colliding files. When the incoming
  set can't be computed it falls back to blocking on any dirty entry.
-->
<script lang="ts">
  import {
    mergeBranch,
    remotes,
    repoDiff,
    repoMergeBase,
    repoStatus,
  } from "$lib/ipc/client";
  import type { MergeResult, StatusEntry } from "$lib/ipc/types";
  import { toast } from "$lib/toast";
  import * as Dialog from "$lib/components/ui/dialog/index.js";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Checkbox } from "$lib/components/ui/checkbox/index.js";
  import { Label } from "$lib/components/ui/label/index.js";
  import { Textarea } from "$lib/components/ui/textarea/index.js";
  import {
    buildMergeOptions,
    collidingDirtyPaths,
    defaultMergeMessage,
    isRemoteTrackingRef,
    summarizePaths,
    touchedPathsFromDiff,
    type MergeStrategy,
  } from "./mergeModel";
  import { describeError } from "$lib/errors";

  let {
    open,
    repoId,
    branch,
    onClose,
    onDone = undefined,
  }: {
    open: boolean;
    repoId: string;
    /** Branch to merge INTO the current one. */
    branch: string;
    /** Close request (cancel or successful merge). */
    onClose: () => void;
    /** Called after the merge settles (any outcome) — owner refreshes. */
    onDone?: (result: MergeResult | null) => void;
  } = $props();

  let strategy = $state<MergeStrategy>("auto");
  let noCommit = $state(false);
  let favor = $state<"none" | "ours" | "theirs">("none");
  /** Editable merge message, prefilled with the generated default. */
  let message = $state("");
  /** True once the user edits the message (the remote-name refinement of the
   *  generated default must not overwrite their text). */
  let messageEdited = $state(false);
  let busy = $state(false);
  /** Latest status entries feeding the dirty guard. */
  let dirtyEntries = $state<StatusEntry[]>([]);
  /** Incoming-change paths (merge-base → branch); `null` = unknown, in which
   *  case the guard conservatively blocks on any dirty entry. */
  let touchedPaths = $state<ReadonlySet<string> | null>(null);
  /** Sequence token so a slow guard fetch from a previous open/branch can
   *  never overwrite the current dialog's state. */
  let guardSeq = 0;

  /** Dirty paths colliding with the merge's incoming changes (banner). */
  const blockingPaths = $derived(
    collidingDirtyPaths(dirtyEntries, touchedPaths),
  );

  async function fetchDirtyEntries(): Promise<StatusEntry[] | null> {
    try {
      return (await repoStatus(repoId)).entries ?? [];
    } catch {
      return null;
    }
  }

  /**
   * The files the merge would touch: paths changed merge-base → branch tip
   * (the incoming side of the three-way merge). `null` when unknown —
   * unrelated histories (no merge base) or any IPC failure.
   */
  async function fetchTouchedPaths(): Promise<Set<string> | null> {
    try {
      const base = await repoMergeBase(repoId, "HEAD", branch);
      if (base === null) return null;
      const files = await repoDiff(repoId, { commit: base }, { commit: branch });
      return touchedPathsFromDiff(files ?? []);
    } catch {
      return null;
    }
  }

  /**
   * Refreshes the guard inputs (status + incoming set) and applies them;
   * returns the applied pair so the confirm-time recheck can decide on
   * exactly what it just read. A failed status read keeps the last known
   * entries (the merge itself surfaces real IPC errors); a failed touched
   * read falls back to "unknown" (block on any dirty entry).
   */
  async function refreshGuard(): Promise<{
    entries: StatusEntry[];
    touched: ReadonlySet<string> | null;
  }> {
    const seq = ++guardSeq;
    const [entries, touched] = await Promise.all([
      fetchDirtyEntries(),
      fetchTouchedPaths(),
    ]);
    if (seq !== guardSeq) {
      return { entries: dirtyEntries, touched: touchedPaths };
    }
    if (entries !== null) dirtyEntries = entries;
    touchedPaths = touched;
    return { entries: dirtyEntries, touched: touchedPaths };
  }

  $effect(() => {
    if (open) {
      strategy = "auto";
      noCommit = false;
      favor = "none";
      messageEdited = false;
      // Prefill with the generated default immediately (local wording), then
      // refine to remote-tracking wording once the remote list arrives —
      // unless the user has already edited the field by then.
      message = defaultMergeMessage(branch, isRemoteTrackingRef(branch, []));
      dirtyEntries = [];
      touchedPaths = null;
      void refreshGuard();
      const forBranch = branch;
      remotes(repoId)
        .then((list) => {
          if (!open || branch !== forBranch || messageEdited) return;
          const names = (Array.isArray(list) ? list : []).map((r) => r.name);
          message = defaultMergeMessage(
            branch,
            isRemoteTrackingRef(branch, names),
          );
        })
        .catch(() => {});
    }
  });

  function outcomeMessage(result: MergeResult): string {
    switch (result.outcome) {
      case "merged":
        return "Merged (merge commit created)";
      case "fast_forward":
        return "Fast-forwarded";
      case "squashed":
        return "Squash-merged — the changes are staged; commit to finish";
      case "no_commit":
        return "Merged — commit to finish (MERGE_HEAD is set)";
      case "up_to_date":
        return "Already up to date";
      case "conflicted":
        return "Conflicts — resolve them, then commit";
    }
  }

  async function run(): Promise<void> {
    if (busy) return;
    busy = true;
    try {
      // Fresh dirty guard at confirm time — the open-time read can be stale
      // (files changed while the dialog sat open). Only proceed when no
      // dirty entry collides with the merge's incoming changes.
      const { entries, touched } = await refreshGuard();
      if (!open) return;
      const blockers = collidingDirtyPaths(entries, touched);
      if (blockers.length > 0) {
        toast(
          `Merge blocked — uncommitted changes would be overwritten: ${summarizePaths(blockers)}`,
          { kind: "error" },
        );
        return;
      }
      const options = buildMergeOptions({ strategy, noCommit, favor, message });
      const result = await mergeBranch(repoId, branch, options);
      toast(
        result.outcome === "conflicted"
          ? outcomeMessage(result)
          : `Merge of ${branch}: ${outcomeMessage(result)}`,
        { kind: result.outcome === "conflicted" ? "error" : "success" },
      );
      onClose();
      onDone?.(result);
    } catch (err) {
      toast(
        `Merge failed: ${describeError(err)}`,
        { kind: "error" },
      );
      onDone?.(null);
    } finally {
      busy = false;
    }
  }
</script>

{#if open}
  <Dialog.Root {open}>
    <!-- svelte-ignore a11y_click_events_have_key_events -->
    <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
    <Dialog.Overlay class="scrim bg-black/40" role="presentation" />
    <Dialog.Content
      class="dialog max-h-[calc(100vh-4rem)] w-[min(28rem,calc(100vw-2rem))] max-w-none overflow-y-auto bg-card text-popover-foreground shadow-lg sm:max-w-none"
      role="dialog"
      aria-modal="true"
      aria-labelledby="merge-title"
      showCloseButton={false}
      escapeKeydownBehavior="ignore"
      interactOutsideBehavior="ignore"
      onkeydown={(e) => {
        if (e.key === "Escape") {
          e.preventDefault();
          onClose();
        }
      }}
    >
      <form
        onsubmit={(e) => {
          e.preventDefault();
          void run();
        }}
      >
        <Dialog.Title id="merge-title" class="mb-1 text-lg font-medium text-foreground">Merge “{branch}”</Dialog.Title>
        <p class="text mb-3 text-muted-foreground">Into the current branch.</p>

        {#if blockingPaths.length > 0}
          <p class="dirty mb-3 rounded-lg bg-destructive/10 px-2.5 py-1.5 text-ui-base text-destructive" role="alert">
            Uncommitted changes would be overwritten by this merge — commit or stash first:
            {summarizePaths(blockingPaths)}
          </p>
        {/if}

        <fieldset class="group mb-3 rounded-xl border border-border px-3 py-2">
          <legend class="px-1 text-ui-meta text-muted-foreground">Merge strategy</legend>
          <Label class="flex cursor-pointer items-center gap-1.5 py-0.5">
            <input class="m-0 accent-primary" type="radio" bind:group={strategy} value="auto" />
            <span>Merge — fast-forward if possible, otherwise a merge commit</span>
          </Label>
          <Label class="flex cursor-pointer items-center gap-1.5 py-0.5">
            <input class="m-0 accent-primary" type="radio" bind:group={strategy} value="ff_only" />
            <span>Fast-forward only (--ff-only)</span>
          </Label>
          <Label class="flex cursor-pointer items-center gap-1.5 py-0.5">
            <input class="m-0 accent-primary" type="radio" bind:group={strategy} value="no_ff" />
            <span>Always create a merge commit (--no-ff)</span>
          </Label>
          <Label class="flex cursor-pointer items-center gap-1.5 py-0.5">
            <input class="m-0 accent-primary" type="radio" bind:group={strategy} value="squash" />
            <span>Squash — stage the result, single-parent commit later</span>
          </Label>
        </fieldset>

        <fieldset class="group mb-3 rounded-xl border border-border px-3 py-2">
          <legend class="px-1 text-ui-meta text-muted-foreground">Result</legend>
          <Label class="flex cursor-pointer items-center gap-1.5 py-0.5">
            <Checkbox
              bind:checked={noCommit}
              disabled={strategy === "ff_only" || strategy === "squash"}
            />
            <span>Stop before committing (--no-commit)</span>
          </Label>
        </fieldset>

        <div class="group mb-3">
          <Label for="merge-message" class="mb-1 block text-ui-meta text-muted-foreground">
            Merge message
          </Label>
          <Textarea
            id="merge-message"
            rows={3}
            bind:value={message}
            oninput={() => (messageEdited = true)}
            disabled={strategy === "ff_only"}
            placeholder="Merge branch '{branch}'"
          />
          {#if strategy === "ff_only"}
            <p class="mt-1 text-ui-meta text-muted-foreground">
              A fast-forward creates no commit, so no message is used.
            </p>
          {:else if strategy === "squash"}
            <p class="mt-1 text-ui-meta text-muted-foreground">
              Seeds the staged squash commit.
            </p>
          {/if}
        </div>

        <fieldset class="group mb-3 rounded-xl border border-border px-3 py-2">
          <legend class="px-1 text-ui-meta text-muted-foreground">Conflicting hunks (-X)</legend>
          <Label class="flex cursor-pointer items-center gap-1.5 py-0.5">
            <input class="m-0 accent-primary" type="radio" bind:group={favor} value="none" />
            <span>Leave conflicts for me to resolve</span>
          </Label>
          <Label class="flex cursor-pointer items-center gap-1.5 py-0.5">
            <input class="m-0 accent-primary" type="radio" bind:group={favor} value="ours" />
            <span>Auto-resolve in favor of the current branch</span>
          </Label>
          <Label class="flex cursor-pointer items-center gap-1.5 py-0.5">
            <input class="m-0 accent-primary" type="radio" bind:group={favor} value="theirs" />
            <span>Auto-resolve in favor of “{branch}”</span>
          </Label>
        </fieldset>

        <div class="actions mt-1 flex justify-end gap-2">
          <Button
            variant="outline"
            class="text-muted-foreground"
            type="button"
            onclick={onClose}
            disabled={busy}
          >
            Cancel
          </Button>
          <!-- Not disabled by the (possibly stale) open-time guard: run()
               re-checks fresh at confirm, so a click must stay possible for
               files cleaned since the dialog opened. -->
          <Button type="submit" disabled={busy}>
            {busy ? "Merging…" : "Merge"}
          </Button>
        </div>
      </form>
    </Dialog.Content>
  </Dialog.Root>
{/if}
