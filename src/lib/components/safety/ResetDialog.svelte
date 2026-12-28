<script lang="ts">
  /**
   * Reset dialog (M3 safety) — move the current branch with a live preview
   * and pushed-commit awareness.
   *
   * Above the mode radio sits an information section computed when the
   * dialog opens (async, token-guarded): where the branch moves from/to,
   * which commits leave it (each badged when a remote already holds them),
   * and what the chosen mode does to the worktree. The "already pushed"
   * notice explains the one thing a reset can never do — remove commits
   * from the remote — so a reset over pushed work needs an explicit ack,
   * and (destructive modes only) a type-to-confirm of the branch name.
   * Unknown/failed verification falls back to the cautious ack path.
   *
   * Mode radio (soft / mixed / keep / merge / hard, plain-language), a
   * target ref input with a datalist of branches + tags, and a live
   * `ops_preview` of the reset impact (what would change on disk), refreshed
   * on open and on target change (debounced 300ms, stale responses dropped).
   *
   * Confirm flows:
   *   - hard/keep/merge (destructive): `guard_checkpoint("pre-<mode>-reset")`
   *     → `reset` → success toast quoting the checkpoint id ("undo
   *     available") → `onDone()`;
   *   - soft/mixed: single confirm, no checkpoint (recoverable via reflog)
   *     → `onDone()`.
   * Cancel / Escape → `onClose()`. The dialog never closes itself: the
   * owner flips `open` in its `onDone`/`onClose` handlers (and refreshes).
   */
  import {
    branches,
    guardCheckpoint,
    opsPreview,
    repoMergeBase,
    repoRefs,
    repoRemoteContains,
    resetRepo,
    streamLog,
  } from "$lib/ipc/client";
  import type { CommitInfo, LogPage, PreviewInfo, ResetKind } from "$lib/ipc/types";
  import { toast } from "$lib/toast";
  import { tabStore } from "$lib/stores/tabs.svelte";
  import { entryHasChange } from "$lib/changeKind";
  import { shortSha } from "$lib/components/panels/panelModel";
  import * as Dialog from "$lib/components/ui/dialog/index.js";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import { Checkbox } from "$lib/components/ui/checkbox/index.js";
  import {
    buildResetParams,
    buildResetPreviewParams,
    RESET_MODES,
    RESET_PREVIEW_KIND,
    previewSummaryLines,
    resetIsDestructive,
  } from "./safetyModel";
  import {
    cautiousResetPlan,
    computeResetPlan,
    gatherResetFacts,
    type ResetFacts,
    type ResetPlanIpc,
  } from "./resetPlan";
  import { describeError } from "$lib/errors";

  let {
    repoId,
    open,
    defaultTarget = undefined,
    defaultMode = undefined,
    onClose,
    onDone,
  }: {
    repoId: string;
    /** Rendered only when true — mounting is opening. */
    open: boolean;
    /** Initial target ref (branch name, tag, sha…); defaults to HEAD. */
    defaultTarget?: string;
    /** Pre-selected reset mode (the radio stays so the user can switch). */
    defaultMode?: ResetKind;
    onClose: () => void;
    /** Called after a successful reset (owner refreshes status + closes). */
    onDone: () => void;
  } = $props();

  let mode = $state<ResetKind>("hard");
  let target = $state("HEAD");
  let suggestions = $state<string[]>([]);
  let previewInfo = $state<PreviewInfo | null>(null);
  let previewError = $state<string | null>(null);
  let previewing = $state(false);
  let running = $state(false);
  let targetField = $state<HTMLInputElement | null>(null);
  let cancelButton = $state<HTMLElement | null>(null);

  // Pushed-awareness facts + the confirmation gate they drive.
  let facts = $state<ResetFacts | null>(null);
  let factsError = $state<string | null>(null);
  let ackChecked = $state(false);
  let phrase = $state("");

  /** Real IPC surface for the fact gathering (injectable in the model). */
  const resetPlanIpc: ResetPlanIpc = {
    mergeBase: (id, a, b) => repoMergeBase(id, a, b),
    remoteContains: (id, shas) => repoRemoteContains(id, shas),
    branches: (id) => branches(id),
    // Capped one-shot log walk over the stream API. Settles on the final
    // page's null cursor; the invoke promise can outrun the last page's
    // >8KB channel delivery (docs/contracts.md), so a resolve without a
    // page gets a short grace window before finishing.
    logCommits: (id, filter) =>
      new Promise<LogPage>((resolve, reject) => {
        const commits: CommitInfo[] = [];
        let settled = false;
        let lastPageAt = 0;
        const finish = () => {
          if (settled) return;
          settled = true;
          resolve({ commits, rows: [], next_cursor: null, generation: 0 });
        };
        streamLog(id, filter, (page) => {
          commits.push(...page.commits);
          lastPageAt = Date.now();
          if (page.next_cursor === null) finish();
        })
          .then(() => {
            window.setTimeout(finish, Math.max(0, lastPageAt + 400 - Date.now()));
          })
          .catch((err: unknown) => {
            if (!settled) reject(err);
          });
      }),
  };

  // Fresh state + focus + suggestion load on every open.
  $effect(() => {
    if (!open) return;
    mode = defaultMode ?? "hard";
    target = defaultTarget && defaultTarget !== "" ? defaultTarget : "HEAD";
    previewInfo = null;
    previewError = null;
    running = false;
    facts = null;
    factsError = null;
    ackChecked = false;
    phrase = "";
    void loadSuggestions();
    // Focus the least destructive affordance first: Cancel on a destructive
    // mode (a reflexive Enter must not destroy work), the target field
    // otherwise (ConfirmDialog's rule).
    const destructiveAtOpen = resetIsDestructive(mode);
    requestAnimationFrame(() => (destructiveAtOpen ? cancelButton : targetField)?.focus());
  });

  // Facts: on open + target change, debounced 300ms. The request counter
  // drops responses that race (typing fast or a rapid close/reopen).
  let factsSeq = 0;
  $effect(() => {
    if (!open) return;
    const to = target.trim();
    const seq = ++factsSeq;
    facts = null;
    factsError = null;
    if (!to) return;
    const timer = window.setTimeout(() => {
      gatherResetFacts(repoId, to, resetPlanIpc)
        .then((next) => {
          if (seq === factsSeq) {
            facts = next;
            factsError = null;
          }
        })
        .catch((err: unknown) => {
          if (seq === factsSeq) {
            facts = null;
            factsError = describeError(err);
          }
        });
    }, 300);
    return () => window.clearTimeout(timer);
  });

  // The confirmation gate is per (target, mode): switching either
  // invalidates a ticked ack or a typed phrase.
  $effect(() => {
    if (!open) return;
    void target;
    void mode;
    ackChecked = false;
    phrase = "";
  });

  // Live preview: on open + target change, debounced 300ms. The request
  // counter drops responses that race (typing fast).
  let previewSeq = 0;
  $effect(() => {
    if (!open) return;
    const to = target;
    const seq = ++previewSeq;
    previewing = true;
    const timer = window.setTimeout(() => {
      opsPreview(repoId, RESET_PREVIEW_KIND, buildResetPreviewParams(to))
        .then((info) => {
          if (seq === previewSeq) {
            previewInfo = info;
            previewError = null;
          }
        })
        .catch((err: unknown) => {
          if (seq === previewSeq) {
            previewInfo = null;
            previewError = describeError(err);
          }
        })
        .finally(() => {
          if (seq === previewSeq) previewing = false;
        });
    }, 300);
    return () => window.clearTimeout(timer);
  });

  async function loadSuggestions(): Promise<void> {
    const names = new Set<string>();
    try {
      const list = await branches(repoId);
      for (const b of list) names.add(b.name);
    } catch {
      // Datalist is best-effort.
    }
    try {
      const refs = await repoRefs(repoId);
      for (const [ref] of refs) {
        if (ref.startsWith("refs/tags/")) names.add(ref.slice("refs/tags/".length));
      }
    } catch {
      // Datalist is best-effort.
    }
    suggestions = [...names].sort((a, b) => a.localeCompare(b));
  }

  const lines = $derived(previewInfo ? previewSummaryLines(previewInfo) : []);

  /** Real change entries in the tab's status (ignored rows are not changes). */
  const dirtyPaths = $derived(
    tabStore.tabs.find((t) => t.id === repoId)?.status?.entries.filter(entryHasChange)
      .length ?? 0,
  );

  /** Facts are in flight (or debounce pending) — no target data to show. */
  const checking = $derived(facts === null && factsError === null);

  const plan = $derived(
    facts === null
      ? // Loading or failed: the cautious plan demands the ack until facts
        // prove otherwise (a failure keeps it — see `cautiousResetPlan`).
        cautiousResetPlan(mode)
      : computeResetPlan({
          head: facts.head,
          target: facts.targetSha ?? "",
          targetIsAncestorOfHead: facts.targetIsAncestorOfHead,
          headIsAncestorOfTarget: facts.headIsAncestorOfTarget,
          removed: facts.removed,
          contained: facts.contained,
          branch: facts.branch,
          dirtyPaths,
          mode,
          removedTruncated: facts.removedTruncated,
        }),
  );

  /** Remote names reaching the TARGET commit itself (the realign case). */
  const targetRemotes = $derived.by(() => {
    const sha = facts?.targetSha;
    if (sha === null || sha === undefined) return [];
    return facts?.contained.get(sha)?.remotes ?? [];
  });

  /** First remote to name in the divergence sentence (any pushed one). */
  const noticeRemote = $derived(plan.pushedRemotes[0] ?? targetRemotes[0] ?? "origin");

  const targetContained = $derived(targetRemotes.length > 0);

  const gateOk = $derived(
    !checking &&
      (!plan.requiresAck || ackChecked) &&
      (!plan.requiresPhrase || phrase === (plan.confirmPhrase ?? "")),
  );

  /** Rows shown under "N commits will leave this branch". */
  const REMOVED_ROW_CAP = 5;
  const forwardCountLabel = $derived(
    facts?.forwardTruncated ? "200+" : String(facts?.forward.length ?? 0),
  );

  const worktreeLine = $derived.by(() => {
    if (mode === "soft") {
      return plan.removedCount > 0
        ? "Keeps your working tree and index; the removed commits' changes reappear as staged changes."
        : "Keeps your working tree and index.";
    }
    if (mode === "mixed") {
      return plan.removedCount > 0
        ? "Keeps your working tree; the removed commits' changes reappear as unstaged changes."
        : "Keeps your working tree.";
    }
    return dirtyPaths > 0
      ? `Discards uncommitted changes in ${dirtyPaths} files`
      : "Discards uncommitted changes";
  });

  /** Remote names holding this removed commit (drives the "pushed" badge). */
  function pushedRemotesFor(sha: string): string[] {
    return facts?.contained.get(sha)?.remotes ?? [];
  }

  async function confirm(): Promise<void> {
    if (running || !target.trim() || !gateOk) return;
    running = true;
    try {
      if (resetIsDestructive(mode)) {
        const cp = await guardCheckpoint(repoId, `pre-${mode}-reset`);
        await resetRepo(repoId, ...resetArgs());
        toast(
          `${label(mode)} reset to ${target} — undo available (checkpoint ${cp.id})`,
          { kind: "success" },
        );
      } else {
        await resetRepo(repoId, ...resetArgs());
        toast(`${label(mode)} reset to ${target}`, { kind: "success" });
      }
      running = false;
      onDone();
    } catch (err) {
      running = false;
      toast(`Reset failed: ${describeError(err)}`, {
        kind: "error",
      });
    }
  }

  function resetArgs(): [ResetKind, string] {
    const params = buildResetParams(mode, target.trim());
    return [params.kind, params.to];
  }

  function label(kind: ResetKind): string {
    return RESET_MODES.find((m) => m.kind === kind)?.label ?? kind;
  }
</script>

{#if open}
  <Dialog.Root {open}>
    <!-- svelte-ignore a11y_click_events_have_key_events -->
    <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
    <Dialog.Overlay class="scrim bg-black/40" role="presentation" />
    <Dialog.Content
      class="dialog max-h-[calc(100vh-4rem)] w-[min(30rem,calc(100vw-2rem))] max-w-none overflow-y-auto text-sm text-popover-foreground sm:max-w-none"
      role="dialog"
      aria-modal="true"
      aria-labelledby="reset-title"
      showCloseButton={false}
      escapeKeydownBehavior="ignore"
      interactOutsideBehavior="ignore"
      onkeydown={(e) => {
        if (e.key === "Escape" && !running) {
          e.preventDefault();
          onClose();
        }
      }}
    >
      <Dialog.Title id="reset-title" class="m-0 mb-3 font-medium">Reset current branch</Dialog.Title>

      <!-- Pushed-awareness info: computed per target, shown above the mode
           radio so the user reads WHAT a reset does before choosing HOW. -->
      <div class="plan mb-[0.875rem] rounded-sm border border-border bg-background px-[0.6rem] py-2">
        {#if factsError}
          <p class="m-0 text-xs text-destructive [overflow-wrap:anywhere]" role="alert">
            Couldn't inspect the reset target: {factsError}
          </p>
        {:else if checking}
          <p class="m-0 text-xs text-muted-foreground">Checking…</p>
        {:else if facts}
          <p class="m-0 text-foreground">
            {#if facts.branch}
              Move <span class="font-semibold">{facts.branch}</span> from
              <code class="font-mono">{facts.head ? shortSha(facts.head) : "—"}</code> to
              <code class="font-mono">{facts.targetSha ? shortSha(facts.targetSha) : "—"}</code>
            {:else}
              Detached HEAD — reset moves HEAD only; no branch changes.
            {/if}
          </p>

          {#if plan.kind === "noop"}
            <p class="mb-0 mt-ui-2 text-muted-foreground">Already at this commit.</p>
          {:else if plan.kind === "forward"}
            <p class="mb-0 mt-ui-2 text-muted-foreground">
              Moves the branch forward {forwardCountLabel} commit{forwardCountLabel === "1" ? "" : "s"} — no commits are removed.
            </p>
          {:else if plan.removedCount > 0}
            <p class="mb-ui-1 mt-ui-2 text-muted-foreground">
              {plan.removedCount} commit{plan.removedCount === 1 ? "" : "s"} will leave this branch:
            </p>
            <ul class="m-0 list-none p-0" role="list" aria-label="Commits the reset removes">
              {#each facts.removed.slice(0, REMOVED_ROW_CAP) as c (c.sha)}
                {@const pushedHere = pushedRemotesFor(c.sha)}
                <li class="flex items-baseline gap-1 py-px [overflow-wrap:anywhere]">
                  <code class="font-mono text-muted-foreground">{shortSha(c.sha)}</code>
                  <span class="min-w-0 truncate text-muted-foreground">{c.summary}</span>
                  {#if pushedHere.length > 0}
                    <span
                      class="badge shrink-0 rounded-full bg-amber-500/10 px-2 py-0.5 text-ui-micro font-medium text-amber-600 dark:text-amber-400"
                      title={`Already on ${pushedHere.join(", ")}`}
                    >pushed</span>
                  {/if}
                </li>
              {/each}
              {#if plan.removedCount > REMOVED_ROW_CAP}
                <li class="py-px text-muted-foreground">+{plan.removedCount - REMOVED_ROW_CAP} more</li>
              {/if}
            </ul>
          {:else}
            <p class="mb-0 mt-ui-2 text-muted-foreground">No commits will leave this branch.</p>
          {/if}

          <p class="mb-0 mt-ui-2 text-muted-foreground">{worktreeLine}{plan.destructive ? " — a checkpoint is created first (undo available)." : "."}</p>
        {/if}
      </div>

      {#if !checking && (plan.touchesPushed || targetContained || plan.unknown)}
        <div
          class="pushed mb-[0.875rem] rounded-sm border border-amber-500/30 bg-amber-500/10 px-[0.6rem] py-2 text-amber-700 dark:text-amber-400"
          role="status"
        >
          {#if plan.touchesPushed}
            <p class="m-0 [overflow-wrap:anywhere]">
              {plan.pushedCount} of {plan.removedCount} commits are already on
              {#each plan.pushedRemotes as remote, i (remote)}{#if i > 0},{/if}
                <code class="font-mono font-semibold">{remote}</code>{/each}. A reset never
              changes the remote:
              {#if facts?.branch}
                <code class="font-mono font-semibold">{facts.branch}</code> and
                <code class="font-mono font-semibold">{noticeRemote}/{facts.branch}</code> will diverge, a later
                push needs a force-push, and a plain pull will merge these commits back in.
              {:else}
                a later push needs a force-push, and a plain pull will merge these commits back in.
              {/if}
            </p>
          {/if}
          {#if targetContained}
            <p class="mb-0 mt-ui-2 [overflow-wrap:anywhere]">
              Resetting to a commit that is on <code class="font-mono font-semibold">{targetRemotes[0]}</code>
              realigns your branch with it.
            </p>
          {/if}
          {#if plan.unknown}
            <p class="mb-0 mt-ui-2 [overflow-wrap:anywhere]">
              Couldn't verify whether these commits are on a remote — assume they are.
            </p>
          {/if}
        </div>
      {/if}

      <form
        onsubmit={(event) => {
          event.preventDefault();
          void confirm();
        }}
      >
        <fieldset class="modes mb-[0.875rem] mt-0 flex flex-col gap-2 border-0 p-0">
          <legend class="sr-only">Reset mode</legend>
          {#each RESET_MODES as m (m.kind)}
            <label class="mode flex cursor-pointer items-start gap-2">
              <input class="mt-ui-15 accent-primary" type="radio" name="reset-mode" value={m.kind} bind:group={mode} />
              <span class="mode-text flex flex-col gap-ui-1">
                <span class="mode-label font-semibold">{m.label}</span>
                <span class="mode-desc text-xs text-muted-foreground">{m.description}</span>
              </span>
            </label>
          {/each}
        </fieldset>

        <label class="target mb-3 flex flex-col gap-1">
          <span class="field-label text-xs text-muted-foreground">Reset to (ref, branch, tag or sha)</span>
          <Input
            type="text"
            spellcheck="false"
            autocomplete="off"
            list="reset-target-suggestions"
            class="rounded-sm font-mono focus-visible:-outline-offset-1 focus-visible:outline-2 focus-visible:outline-ring"
            bind:value={target}
            bind:ref={targetField}
          />
          <datalist id="reset-target-suggestions">
            {#each suggestions as name (name)}
              <option value={name}></option>
            {/each}
          </datalist>
        </label>

        <div class="preview mb-[0.875rem] min-h-[3.25rem] rounded-sm border border-border bg-background px-[0.6rem] py-2" aria-live="polite">
          {#if previewError}
            <p class="preview-error m-0 text-xs text-destructive [overflow-wrap:anywhere]" role="alert">Preview failed: {previewError}</p>
          {:else if previewing || !previewInfo}
            <p class="preview-loading m-0 text-xs text-muted-foreground">Previewing…</p>
          {:else}
            <p class="preview-summary mb-ui-35 mt-0 text-ui-base text-foreground">{lines[0]}</p>
            {#if lines.length > 1}
              <ul class="preview-files m-0 max-h-36 list-none overflow-y-auto p-0 font-mono text-ui-micro text-muted-foreground" role="list" aria-label="Files affected by a hard reset">
                {#each lines.slice(1) as line, i (i)}
                  <li class="py-px [overflow-wrap:anywhere]">{line}</li>
                {/each}
              </ul>
            {:else}
              <p class="preview-empty m-0 text-xs text-muted-foreground">No file changes.</p>
            {/if}
            {#if mode === "keep" || mode === "merge"}
              <p class="preview-note mb-0 mt-ui-4 text-ui-micro text-muted-foreground">
                Preview shows the file impact; a {label(mode).toLowerCase()} reset
                preserves uncommitted changes where it safely can.
              </p>
            {:else if mode !== "hard"}
              <p class="preview-note mb-0 mt-ui-4 text-ui-micro text-muted-foreground">
                Preview shows the hard-reset impact; {label(mode).toLowerCase()} reset keeps your changes.
              </p>
            {/if}
          {/if}
        </div>

        {#if !checking && plan.requiresAck}
          <label class="check mb-3 flex cursor-pointer items-center gap-2 text-muted-foreground">
            <Checkbox bind:checked={ackChecked} />
            <span>I understand the remote branch keeps these commits</span>
          </label>
        {/if}

        {#if !checking && plan.requiresPhrase}
          <label class="phrase mb-3 flex flex-col gap-1">
            <span class="phrase-label text-xs text-muted-foreground">
              Type <code class="font-mono font-semibold text-destructive">{plan.confirmPhrase}</code> to confirm
            </span>
            <Input
              type="text"
              spellcheck="false"
              autocomplete="off"
              aria-label={`Type ${plan.confirmPhrase} to confirm`}
              placeholder={plan.confirmPhrase ?? ""}
              class="rounded-sm font-mono focus-visible:-outline-offset-1 focus-visible:outline-2 focus-visible:outline-ring"
              bind:value={phrase}
            />
          </label>
        {/if}

        <div class="actions flex items-center justify-end gap-2">
          <Button
            variant={plan.destructive ? "destructive" : "default"}
            type="submit"
            disabled={running || !target.trim() || !gateOk}
          >
            {running ? "Resetting…" : `${label(mode)} reset`}
          </Button>
          <Button
            variant="outline"
            class="text-muted-foreground"
            type="button"
            disabled={running}
            bind:ref={cancelButton}
            onclick={onClose}
          >
            Cancel
          </Button>
        </div>
      </form>
    </Dialog.Content>
  </Dialog.Root>
{/if}
