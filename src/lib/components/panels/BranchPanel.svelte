<script lang="ts">
  import { isLocalOnly } from "$lib/stores/refs.svelte";
  /**
   * Branch panel (M2, extended in M3 and M9) — ALL branches, local and
   * remote, plus create/switch/rename/delete/reset/merge, a tags section,
   * merged-branch cleanup, and right-click context menus.
   *
   * Two sections share one filter + toolbar. "Local" lists every local
   * branch with the current branch pinned on top ({@link localSectionRows}),
   * upstream with ↑ahead/↓behind, a "gone" badge when the upstream
   * disappeared, and a HEAD marker. "Remote" groups the remote-tracking
   * branches into collapsible per-remote sections; each row shows the
   * short name, sha, the local branch tracking it ("→ name", or "not
   * checked out") with the tracker's ahead/behind + gone marker, and a
   * checkout affordance (creates the tracking local branch). Sections
   * render the first {@link BRANCH_PAGE_SIZE} rows behind a "Show all N"
   * expander ({@link pageRows}).
   *
   * Switching with a dirty worktree offers a real choice: "Stash changes"
   * (stash_push → switch) or "Discard changes & switch" (forced checkout) — for a
   * local switch AND a remote checkout ({@link branchOpsController}).
   * Deleting previews the operation first (`ops_preview`): merged branches
   * get a ConfirmDialog; unmerged ones open the PreviewDialog — type the
   * branch name, optionally keep the undo checkpoint (guard_checkpoint
   * "pre-branch-delete"), then force-delete. Remote branches additionally
   * offer "Fetch this remote" (fetch with prune) and "Delete remote
   * branch" (`push --delete`, mirroring the header switcher + RemotePanel).
   * Those flows (and push/rename) live in the shared
   * {@link branchOpsController}; this panel renders their dialogs via
   * BranchActionDialogs and keeps only what is panel-specific: the create
   * form, the merged-cleanup wizard, "Reset to…" (ResetDialog, gitk
   * semantics), "Merge…" (MergeDialog), the toolbar Fetch, and the row
   * context menus. Every mutation reloads BOTH lists and notifies the
   * owner (`onMutated` → RepoView refreshStatus).
   *
   * Branch/remote reads go through the shared refs cache
   * (`$lib/stores/refs.svelte`) — the four other ref-listing surfaces use
   * the same cache, so a repo open scans once, not five times. External
   * ref moves (terminal, outside editors) reload this panel through the
   * debounced repo-change effect below.
   */
  import {
    branchCreate,
    branchDelete,
    branchIsMerged,
    fetchRepo,
    remoteBranches,
  } from "$lib/ipc/client";
  import type { BranchInfo, RemoteBranchInfo, RemoteInfo } from "$lib/ipc/types";
  import { isSignificant, onRepoChange } from "$lib/events/repoEvents";
  import {
    branchesFor,
    invalidateRefs,
    remotesFor,
  } from "$lib/stores/refs.svelte";
  import {
    fetchDefaultRemote,
    fetchOptions,
    netStatsSummary,
    syncSkipMessage,
    syncSuccessMessage,
  } from "$lib/git/sync";
  import {
    groupRemoteBranches,
    indexLocalBranches,
    localSectionRows,
    pageRows,
    remoteSectionRows,
    trackingLocalBranch,
  } from "$lib/git/branchListModel";
  import { describeGitError } from "$lib/errors";
  import { copyText } from "$lib/clipboard";
  import { syncRecovery } from "$lib/recovery/sync";
  import { toast } from "$lib/toast";
  import { emitUiEvent, onUiEvent } from "$lib/palette/events";
  import {
    showMenuAt,
    showMenuAtElement,
    type MenuEntry,
  } from "$lib/components/menu/contextMenuStore.svelte";
  import { contextMenu } from "$lib/components/menu/contextMenuStore.svelte";
  import ResetDialog from "$lib/components/safety/ResetDialog.svelte";
  import MergeDialog from "$lib/components/merge/MergeDialog.svelte";
  import TagsSection from "$lib/components/panels/TagsSection.svelte";
  import BranchActionDialogs from "$lib/components/header/BranchActionDialogs.svelte";
  import ConfirmDialog from "$lib/components/safety/ConfirmDialog.svelte";
  import { branchOpsController, remoteBranchDelete } from "$lib/git/branchOps.svelte";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import EmptyState from "../layout/EmptyState.svelte";
  import DialogShell from "$lib/components/safety/DialogShell.svelte";
  import { Badge } from "$lib/components/ui/badge";

  let {
    repoId,
    onMutated = undefined,
  }: {
    repoId: string;
    /** Called after a successful mutation (RepoView refreshes). */
    onMutated?: () => void;
  } = $props();

  const iconRefresh = $derived(appIcon("refresh")!);
  const iconFetch = $derived(appIcon("cloud-download")!);
  const iconCleanup = $derived(appIcon("cleaning-services")!);
  const iconSwitch = $derived(appIcon("swap-horiz")!);
  const iconCheck = $derived(appIcon("check")!);
  const iconClose = $derived(appIcon("close")!);
  const iconAdd = $derived(appIcon("add")!);
  const iconMore = $derived(appIcon("more-vert")!);

  let list = $state.raw<BranchInfo[]>([]);
  let remoteList = $state.raw<RemoteBranchInfo[]>([]);
  /** Whether the repo has any remote configured (remote-section empty hint). */
  let hasRemotes = $state(true);
  let loading = $state(false);
  let error = $state<string | null>(null);
  /** Contains-filter (branches-focus-switch focuses it). */
  let filter = $state("");
  let filterEl = $state<HTMLInputElement | undefined>(undefined);
  let createNameEl = $state<HTMLInputElement | undefined>(undefined);
  /** True while a fetch (all remotes or one) runs; both fetch buttons disable. */
  let fetchBusy = $state(false);
  /** True while the create-branch IPC runs; the submit button disables. */
  let creating = $state(false);
  /** Clock time of the last completed reload (hover affordance on Refresh). */
  let lastRefreshed = $state<Date | null>(null);

  // Show-more expanders (large-list guard) + remote-group collapse state.
  let showAllLocal = $state(false);
  let showAllRemote = $state<Record<string, boolean>>({});
  let collapsedGroups = $state<Record<string, boolean>>({});

  // Create form
  let newName = $state("");
  let newFrom = $state("");
  let newCheckout = $state(true);

  // Inline row editors
  let renaming = $state<{ old: string; value: string } | null>(null);

  // M3 flows
  let resetTo = $state<string | null>(null);

  // M9 flows
  let merging = $state<string | null>(null);
  /** Clean-merged wizard: candidate list + checked set. */
  let cleanupOpen = $state(false);
  let cleanupCandidates = $state<{ name: string; checked: boolean }[]>([]);
  let cleanupBusy = $state(false);

  /** Remote-deletion confirm state (branch to `push --delete`). */
  let remoteDelete = $state<RemoteBranchInfo | null>(null);

  /**
   * Branch mutation flows (switch/delete dialogs, push, rename, remote
   * checkout), shared with the header switcher. The controller pins its
   * repoId at construction, so it is recreated when the repo switches —
   * discarding any open switch or delete dialog with it (the reset effect
   * below re-wires reload).
   */
  const ops = $derived(branchOpsController(repoId, onMutated));

  const headBranch = $derived(list.find((b) => b.is_head) ?? null);
  /** Pre-indexed local branches for O(1) remote-tracking lookups. */
  const localIndex = $derived(indexLocalBranches(list));
  /** Hoisted target suggestions for TagsSection (stable across unrelated renders). */
  const branchNames = $derived(list.map((b) => b.name));
  /** Local rows: filtered, current branch pinned on top. */
  const localRows = $derived(localSectionRows(list, filter));
  /** Remote rows: filtered on `remote/name`, backend order kept. */
  const remoteRows = $derived(remoteSectionRows(remoteList, filter));
  const remoteGroups = $derived(groupRemoteBranches(remoteRows));
  const localPage = $derived(pageRows(localRows, showAllLocal));

  $effect(() => {
    // Reload when the repo switches. Reading `ops` re-runs this when the
    // controller was recreated above, pointing the new instance at reload.
    void repoId;
    ops.setReload(reloadAfterMutation);
    renaming = null;
    resetTo = null;
    merging = null;
    filter = "";
    remoteList = [];
    showAllLocal = false;
    showAllRemote = {};
    collapsedGroups = {};
    remoteDelete = null;
    void reload();
  });

  // External ref moves (the terminal panel, an outside editor, the header
  // switcher) never reached this panel before — it reloaded only on repo
  // switch and after its OWN mutations. Reload on significant repo
  // changes, debounced 500 ms like FilesPanel's tree refresh so a watcher
  // burst coalesces into one reload. The panel is keep-alive mounted
  // (TabGroup), so this also reloads while hidden — accepted: the reads
  // are cheap and shared (the refs cache was already dropped by its own
  // repoEvents subscription; every panel's debounced reload then shares
  // ONE rescan). StatusPanel's cleanup pattern: the pending debounce dies
  // with the panel, or it would fire reload() IPC against a repo that may
  // since have been switched away.
  $effect(() => {
    let reloadTimer: ReturnType<typeof setTimeout> | null = null;
    const unregister = onRepoChange({
      filter: (change) => change.repo_id === repoId && isSignificant(change),
      handle: () => {
        if (reloadTimer) clearTimeout(reloadTimer);
        reloadTimer = setTimeout(() => {
          reloadTimer = null;
          void reload();
        }, 500);
      },
    });
    return () => {
      unregister();
      if (reloadTimer) {
        clearTimeout(reloadTimer);
        reloadTimer = null;
      }
    };
  });

  // Palette commands ride the typed event bus.
  $effect(() => {
    const unlisteners = [
      onUiEvent("branches-focus-create", () => {
        createNameEl?.focus();
      }),
      onUiEvent("branches-focus-switch", () => {
        filterEl?.focus();
      }),
      onUiEvent("branches-cleanup", () => void onCleanupStart()),
    ];
    return () => {
      for (const unlisten of unlisteners) unlisten();
    };
  });

  async function reload(): Promise<void> {
    // Stale-response guard: the panel is keep-alive across repo switches,
    // and a slow response from repo A must never land after the switch to
    // repo B. Capture the repo this reload serves and re-check after every
    // await; a stale response writes nothing (the `ops` controller is
    // derived from repoId, so a stale list would drive the new repo's
    // switch/delete decisions too).
    const id = repoId;
    loading = true;
    error = null;
    try {
      // branches/remotes ride the shared refs cache (module header); the
      // remote-tracking walk is panel-specific and stays direct. All three
      // land in ONE await so the lists and the empty-remote hint paint
      // together (a two-step await rendered "fetch to discover" for a frame
      // before flipping to the no-remotes hint).
      const [local, remote, configured] = await Promise.all([
        branchesFor(id),
        remoteBranches(id),
        // A pure config read that only refines the empty-remote hint — a
        // failure here must not blank the whole panel, so it stays
        // best-effort and degrades to "remotes configured".
        remotesFor(id).catch(() => [] as RemoteInfo[]),
      ]);
      if (id !== repoId) return;
      list = local;
      remoteList = remote;
      hasRemotes = configured.length > 0;
      ops.setList(local);
      lastRefreshed = new Date();
    } catch (err) {
      if (id !== repoId) return;
      error = err instanceof Error ? err.message : String(err);
    } finally {
      if (id === repoId) loading = false;
    }
  }

  /**
   * Post-mutation reload: refs moved, so the shared refs cache must be
   * dropped FIRST — a plain reload could still be served the pre-mutation
   * lists from the cache's TTL window (the backend watcher event that
   * invalidates it may still be batched/in flight).
   */
  function reloadAfterMutation(): void {
    invalidateRefs(repoId);
    void reload();
  }

  function afterMutation(): void {
    reloadAfterMutation();
    onMutated?.();
  }

  async function run(label: string, run: () => Promise<void>): Promise<void> {
    try {
      await run();
      afterMutation();
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      toast(`${label} failed: ${describeGitError(message)}`, {
        kind: "error",
      });
    }
  }

  async function onCreate(): Promise<void> {
    const name = newName.trim();
    if (!name || creating) return;
    creating = true;
    try {
      await run(`Create branch ${name}`, () =>
        branchCreate(repoId, name, newCheckout, newFrom || undefined),
      );
      newName = "";
      newFrom = "";
      newCheckout = true;
    } finally {
      creating = false;
    }
  }

  async function onRename(): Promise<void> {
    if (!renaming) return;
    const value = renaming.value.trim();
    const old = renaming.old;
    renaming = null;
    // No-ops (no IPC, no toast) when the name is empty or unchanged.
    await ops.rename(old, value);
  }

  // -- Toolbar fetch ----------------------------------------------------------

  /** Fetches the repo's primary remote (prune on), then refreshes both lists. */
  async function onFetch(): Promise<void> {
    if (fetchBusy) return;
    fetchBusy = true;
    try {
      const outcome = await fetchDefaultRemote(repoId);
      if (outcome.kind === "skipped") {
        toast(syncSkipMessage(outcome.reason, "fetch"), syncRecovery(repoId, outcome.reason));
        return;
      }
      toast(syncSuccessMessage("fetch", outcome), { kind: "success" });
      // New remote branches may have appeared (and upstream ahead/behind
      // moved) — fetch results bypass the refs cache's TTL.
      reloadAfterMutation();
    } catch (err) {
      toast(
        `Fetch failed: ${err instanceof Error ? err.message : String(err)}`,
        { kind: "error" },
      );
    } finally {
      fetchBusy = false;
    }
  }

  /** Fetches one remote (prune on), e.g. from a remote group's header. */
  async function onFetchRemote(remote: string): Promise<void> {
    if (fetchBusy) return;
    fetchBusy = true;
    try {
      const stats = await fetchRepo(repoId, fetchOptions(remote, true));
      toast(`Fetched ${remote} (${netStatsSummary(stats)})`, {
        kind: "success",
      });
      reloadAfterMutation();
    } catch (err) {
      toast(
        `Fetch failed: ${err instanceof Error ? err.message : String(err)}`,
        { kind: "error" },
      );
    } finally {
      fetchBusy = false;
    }
  }

  // -- Remote-group toggles (collapsible groups) ------------------------------

  function groupExpanded(remote: string): boolean {
    return !collapsedGroups[remote];
  }

  function toggleGroup(remote: string): void {
    collapsedGroups = { ...collapsedGroups, [remote]: !collapsedGroups[remote] };
  }

  function expandGroup(remote: string): void {
    showAllRemote = { ...showAllRemote, [remote]: true };
  }

  // -- M9: merged-branch cleanup wizard --------------------------------------

  async function onCleanupStart(): Promise<void> {
    // One IPC per candidate branch — bounded concurrency keeps scans fast on
    // big repos without saturating the backend; the toolbar button disables
    // for the whole scan, not just the delete run.
    if (cleanupBusy) return;
    cleanupBusy = true;
    try {
      const id = repoId;
      const into = headBranch?.name ?? "HEAD";
      const toCheck = list.filter((b) => !b.is_head);
      const merged = new Array<boolean>(toCheck.length).fill(false);
      const CONCURRENCY = 6;
      let cursor = 0;
      const worker = async (): Promise<void> => {
        while (cursor < toCheck.length) {
          if (id !== repoId) return;
          const idx = cursor++;
          const branch = toCheck[idx]!;
          try {
            if (await branchIsMerged(id, branch.name, into)) {
              merged[idx] = true;
            }
          } catch {
            // Unresolvable branch (unborn etc.) — skip it.
          }
        }
      };
      const workerCount = Math.min(CONCURRENCY, toCheck.length);
      await Promise.all(Array.from({ length: workerCount }, () => worker()));
      if (id !== repoId) return;
      const candidates: { name: string; checked: boolean }[] = [];
      for (let i = 0; i < toCheck.length; i++) {
        if (merged[i]) {
          candidates.push({ name: toCheck[i]!.name, checked: true });
        }
      }
      if (candidates.length === 0) {
        toast(`No branches are fully merged into ${into}`, { kind: "info" });
        return;
      }
      cleanupCandidates = candidates;
      cleanupOpen = true;
    } finally {
      cleanupBusy = false;
    }
  }

  async function onCleanupRun(): Promise<void> {
    const names = cleanupCandidates
      .filter((candidate) => candidate.checked)
      .map((candidate) => candidate.name);
    cleanupOpen = false;
    if (names.length === 0) return;
    cleanupBusy = true;
    let deleted = 0;
    const failed: { name: string; reason: string }[] = [];
    for (const name of names) {
      try {
        await branchDelete(repoId, name, false);
        deleted++;
      } catch (err) {
        // Keep the per-branch reason (mapped to actionable text) — bare
        // names left the user guessing why a "merged" branch refused.
        failed.push({
          name,
          reason: describeGitError(
            err instanceof Error ? err.message : String(err),
            name,
          ),
        });
      }
    }
    cleanupBusy = false;
    if (failed.length === 0) {
      toast(`Deleted ${deleted} merged branch${deleted === 1 ? "" : "es"}`, {
        kind: "success",
      });
    } else {
      const detail = failed
        .map(({ name, reason }) => `${name} — ${reason}`)
        .join("; ");
      toast(
        `Deleted ${deleted}; failed ${failed.length}: ${detail}`,
        { kind: "error" },
      );
    }
    afterMutation();
  }

  // -- M9 F1: row context menus ------------------------------------------------

  /**
   * "Show in History": opens the history sidebar for this repo, then
   * selects + scrolls to the branch's tip commit. The commit may sit
   * outside the loaded graph window (or the restored filter's scope) — the
   * history panel then toasts an info instead of failing silently.
   */
  function showInHistory(sha: string): void {
    emitUiEvent("focus-panel", { panel: "history", repoId });
    emitUiEvent("history-select-commit", { sha, repoId, toastOnMiss: true });
  }

  function branchEntries(branch: BranchInfo): MenuEntry[] {
    const entries: MenuEntry[] = [];
    if (!branch.is_head) {
      entries.push(
        {
          id: "switch",
          label: "Switch",
          run: () => void ops.requestSwitch(branch.name),
        },
        { id: "merge", label: "Merge into current…", run: () => (merging = branch.name) },
      );
    }
    entries.push(
      { id: "push", label: "Push", run: () => void ops.push(branch, false) },
      { id: "upstream", label: "Push and set upstream", run: () => void ops.push(branch, true) },
      {
        id: "push-lease",
        label: "Push with lease",
        run: () => void ops.push(branch, false, true),
      },
      {
        id: "show-in-history",
        label: "Show in History",
        run: () => showInHistory(branch.sha),
      },
      {
        id: "rename",
        label: "Rename…",
        run: () => (renaming = { old: branch.name, value: branch.name }),
      },
      {
        id: "reset",
        label: "Reset current branch to here…",
        run: () => (resetTo = branch.name),
      },
      { id: "copy", label: "Copy branch name", run: () => void copyText(branch.name) },
    );
    if (!branch.is_head) {
      entries.push({
        id: "delete",
        label: "Delete…",
        danger: true,
        run: () => void ops.requestDelete(branch),
      });
    }
    return entries;
  }

  /** Right-click menu (anchored at the pointer). */
  function branchMenu(event: MouseEvent, branch: BranchInfo): void {
    showMenuAt(event, branchEntries(branch));
  }

  /** Kebab menu (anchored end-aligned to the button, never clipped
   * rightward off-screen). */
  function branchMenuAnchored(anchor: Element, branch: BranchInfo): void {
    showMenuAtElement(anchor, branchEntries(branch), { align: "end" });
  }

  /** Right-click / ⋮ menu for a remote row (checkout first, delete last). */
  function remoteBranchEntries(rb: RemoteBranchInfo): MenuEntry[] {
    const tracker = trackingLocalBranch(localIndex, rb);
    const entries: MenuEntry[] = [
      // Tracked remotes switch to their local branch (a fresh checkout
      // would refuse: the branch already exists); untracked ones check out.
      tracker
        ? {
            id: "switch",
            label: `Switch to ${tracker.name}`,
            disabled: tracker.is_head,
            run: () => void ops.requestSwitch(tracker.name),
          }
        : {
            id: "checkout",
            label: "Checkout",
            run: () => void ops.requestCheckoutRemote(rb.remote, rb.name),
          },
      {
        id: "fetch",
        label: `Fetch ${rb.remote}`,
        run: () => void onFetchRemote(rb.remote),
      },
      {
        id: "copy",
        label: "Copy name",
        run: () => void copyText(`${rb.remote}/${rb.name}`),
      },
      { separator: true },
      {
        id: "delete",
        label: "Delete remote branch…",
        danger: true,
        run: () => (remoteDelete = rb),
      },
    ];
    return entries;
  }

  function remoteBranchMenu(event: MouseEvent, rb: RemoteBranchInfo): void {
    showMenuAt(event, remoteBranchEntries(rb));
  }

  function remoteBranchMenuAnchored(anchor: Element, rb: RemoteBranchInfo): void {
    showMenuAtElement(anchor, remoteBranchEntries(rb), { align: "end" });
  }

  /** ConfirmDialog result: `push --delete`, then refresh both lists. */
  async function onDeleteRemote(): Promise<void> {
    const rb = remoteDelete;
    remoteDelete = null;
    if (!rb) return;
    if (await remoteBranchDelete(repoId, rb.remote, rb.name)) {
      afterMutation();
    }
  }

  function shortSha(sha: string): string {
    return sha.slice(0, 7);
  }
</script>

<aside class="branch-panel flex min-h-0 flex-col text-ui-base" aria-label="Branches">
  <div class="toolbar flex flex-none items-center gap-2 px-2 py-1.5">
    <input
      class="filter min-w-20 flex-1 rounded border border-input bg-background px-2 py-0.5 text-ui-meta text-foreground focus-visible:outline-2 focus-visible:outline-ring focus-visible:-outline-offset-1"
      type="search"
      bind:this={filterEl}
      bind:value={filter}
      placeholder="Filter branches"
      aria-label="Filter branches"
    />
    <Button
      class="border-border text-muted-foreground hover:border-primary hover:bg-accent hover:text-accent-foreground"
      variant="ghost"
      size="icon-sm"
      type="button"
      aria-label="Fetch remote branches"
      title={fetchBusy ? "Fetching…" : "Fetch from the remote (prunes deleted refs)"}
      disabled={fetchBusy || isLocalOnly(repoId)}
      onclick={() => void onFetch()}
    >
      <Icon icon={iconFetch} size={16} />
    </Button>
    <Button
      class="border-border text-muted-foreground hover:border-primary hover:bg-accent hover:text-accent-foreground"
      variant="ghost"
      size="icon-sm"
      type="button"
      aria-label="Refresh branches"
      title={lastRefreshed
        ? `Refresh branches (last updated ${lastRefreshed.toLocaleTimeString()})`
        : "Refresh branches"}
      disabled={loading}
      onclick={() => void reload()}
    >
      <Icon icon={iconRefresh} size={16} />
    </Button>
    <Button
      class="border-border text-muted-foreground hover:border-primary hover:bg-accent hover:text-accent-foreground"
      variant="ghost"
      size="icon-sm"
      type="button"
      aria-label="Clean merged branches"
      title="Delete every branch already merged into the current one"
      disabled={cleanupBusy}
      onclick={() => void onCleanupStart()}
    >
      <Icon icon={iconCleanup} size={16} />
    </Button>
    {#if ops.busy}<span class="busy text-ui-meta text-muted-foreground" role="status">Branch op running…</span>{/if}
  </div>

  <form
    class="create flex flex-none flex-wrap items-center gap-1.5 px-2 pb-1.5"
    aria-label="Create branch"
    onsubmit={(e) => {
      e.preventDefault();
      void onCreate();
    }}
  >
    <!-- Name on its own full-width row so the input never truncates; the
         "from" select and checkout toggle wrap onto a second row. -->
    <div class="name-row flex min-w-24 flex-1 basis-full items-center gap-1">
      <input
        class="name min-w-24 flex-1 rounded border border-input bg-background px-2 py-0.5 text-xs text-foreground focus-visible:outline-2 focus-visible:outline-ring focus-visible:-outline-offset-1"
        type="text"
        placeholder="New branch name"
        aria-label="New branch name"
        bind:this={createNameEl}
        bind:value={newName}
      />
      <Button
        class="relative after:absolute after:-inset-1 after:content-[''] [&_svg:not([class*='size-'])]:size-4"
        variant="default"
        size="icon-xs"
        type="submit"
        aria-label="Create branch"
        title="Create the branch"
        disabled={!newName.trim() || creating}
      >
        <Icon icon={iconAdd} size={16} />
      </Button>
    </div>
    <label class="from flex items-center gap-1 text-muted-foreground">
      <span class="fl text-ui-micro">from</span>
      <select
        class="min-w-0 max-w-48 flex-1 rounded border border-input bg-background px-2 py-0.5 text-ui-meta text-foreground focus-visible:outline-2 focus-visible:outline-ring focus-visible:-outline-offset-1"
        bind:value={newFrom}
        aria-label="Create branch from"
      >
        <option value="">HEAD</option>
        {#each list as b (b.name)}
          <option value={b.name}>{b.name}</option>
        {/each}
      </select>
    </label>
    <Hint label="Check out the new branch after creating it">
      {#snippet child({ props })}
        <label
          class="toggle flex cursor-pointer items-center gap-1 text-ui-meta text-muted-foreground"
          {...props}
        >
          <input type="checkbox" class="m-0 accent-primary" bind:checked={newCheckout} />
          <span>checkout</span>
        </label>
      {/snippet}
    </Hint>
  </form>

  {#if error}
    <p class="state py-4 px-3 text-ui-base text-destructive" role="alert">{error}</p>
  {:else if loading && list.length === 0 && remoteList.length === 0}
    <p class="state py-4 px-3 text-ui-base text-muted-foreground" role="status">Loading branches…</p>
  {:else if !loading && list.length === 0 && remoteList.length === 0}
    <EmptyState
      title="No branches."
      hint="Create a branch above, or fetch to discover remote branches."
    />
  {:else}
    <div class="sections m-0 min-h-0 flex-1 overflow-y-auto pb-3">
      <!-- Local section: current branch pinned on top. -->
      <section class="local flex flex-none flex-col" aria-label="Local branches">
        <div class="head flex flex-none items-center gap-1.5 px-2 pb-1 pt-2">
          <span class="shead select-none text-ui-micro font-bold uppercase tracking-[0.08em] text-primary-ink"
            >Local ({list.length})</span
          >
        </div>
        {#if list.length === 0}
          <p class="state m-0 px-3 pb-2 text-ui-meta text-muted-foreground"
            >No local branches yet — create one above.</p
          >
        {:else}
          <ul class="list m-0 list-none p-0" role="list" aria-label="Local branches">
            {#each localPage.visible as branch (branch.name)}
              <li
                class="row flex min-w-0 flex-col gap-0.5 py-0.5 pl-1 pr-2 {branch.is_head ? "bg-secondary text-secondary-foreground" : "text-foreground hover:bg-muted/60"}"
                class:head={branch.is_head}
                oncontextmenu={(e) => branchMenu(e, branch)}
              >
                {#if renaming?.old === branch.name}
                  <form
                    class="rename flex min-w-0 flex-1 items-center gap-1.5"
                    aria-label={`Rename ${branch.name}`}
                    onsubmit={(e) => {
                      e.preventDefault();
                      void onRename();
                    }}
                  >
                    <input
                      class="name min-w-24 flex-1 rounded border border-input bg-background px-2 py-0.5 text-xs text-foreground focus-visible:outline-2 focus-visible:outline-ring focus-visible:-outline-offset-1"
                      type="text"
                      aria-label={`New name for ${branch.name}`}
                      bind:value={renaming.value}
                      onkeydown={(e) => {
                        if (e.key === "Escape") renaming = null;
                      }}
                    />
                    <Hint label="Save the new branch name">
                      {#snippet child({ props })}
                        <Button
                          variant="default"
                          size="icon-sm"
                          type="submit"
                          {...props}
                          aria-label="Save new branch name"
                        >
                          <Icon icon={iconCheck} size={16} />
                        </Button>
                      {/snippet}
                    </Hint>
                    <Hint label="Cancel rename">
                      {#snippet child({ props })}
                        <Button
                          class="border-border text-muted-foreground hover:border-primary hover:bg-accent hover:text-accent-foreground"
                          variant="ghost"
                          size="icon-sm"
                          type="button"
                          {...props}
                          aria-label="Cancel rename"
                          onclick={() => (renaming = null)}
                        >
                          <Icon icon={iconClose} size={16} />
                        </Button>
                      {/snippet}
                    </Hint>
                  </form>
                {:else}
                  <div class="row-main flex min-w-0 items-center gap-1.5">
                  {#if branch.is_head}
                    <Hint label="Current branch">
                      {#snippet child({ props })}
                        <span class="marker w-3.5 shrink-0 text-center text-current" {...props} aria-label="Current branch">●</span>
                      {/snippet}
                    </Hint>
                  {:else}
                    <span class="marker w-3.5 shrink-0" aria-hidden="true"></span>
                  {/if}
                  <Hint label={branch.name}>
                    {#snippet child({ props })}
                      <span class="bname min-w-0 flex-1 truncate font-mono text-xs font-semibold text-current" {...props}>{branch.name}</span>
                    {/snippet}
                  </Hint>
                  <span class="sha shrink-0 font-mono text-ui-micro {branch.is_head ? 'text-current opacity-80' : 'text-muted-foreground'}">{shortSha(branch.sha)}</span>
                  <span class="actions ml-auto flex shrink-0 items-center gap-1">
                    {#if !branch.is_head}
                      <Hint label={`Switch to ${branch.name}`}>
                        {#snippet child({ props })}
                          <Button
                            class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                            variant="ghost"
                            size="icon-xs"
                            type="button"
                            {...props}
                            aria-label={`Switch to ${branch.name}`}
                            onclick={() => void ops.requestSwitch(branch.name)}
                          >
                            <Icon icon={iconSwitch} size={16} />
                          </Button>
                        {/snippet}
                      </Hint>
                    {:else}
                      <Badge variant="secondary" class="head-chip h-auto shrink-0 rounded-full bg-secondary-foreground px-1.5 py-0 text-ui-micro font-semibold tracking-[0.04em] text-secondary">HEAD</Badge>
                    {/if}
                    <Hint label="Push, merge, rename, reset, or delete this branch">
                      {#snippet child({ props })}
                        <Button
                          class="relative after:absolute after:-inset-1 after:content-[''] [&_svg:not([class*='size-'])]:size-4 {branch.is_head
                            ? 'text-current opacity-80 hover:bg-current/10 hover:text-current hover:opacity-100'
                            : 'text-muted-foreground hover:bg-accent hover:text-accent-foreground'}"
                          variant="ghost"
                          size="icon-xs"
                          type="button"
                          {...props}
                          aria-label={`More actions for ${branch.name}`}
                          aria-haspopup="menu"
                          onclick={(event) => branchMenuAnchored(event.currentTarget as Element, branch)}
                        >
                          <Icon icon={iconMore} size={16} />
                        </Button>
                      {/snippet}
                    </Hint>
                  </span>
                  </div>
                  {#if branch.upstream}
                    <div class="row-sub flex min-w-0 items-center gap-1.5 pl-5">
                      <Hint label={branch.upstream}>
                        {#snippet child({ props })}
                          <span class="upstream min-w-0 flex-1 truncate font-mono text-ui-micro {branch.is_head ? 'text-current opacity-80' : 'text-muted-foreground'}" {...props}>{branch.upstream}</span>
                        {/snippet}
                      </Hint>
                      {#if branch.ahead > 0 || branch.behind > 0}
                        <span class="ab shrink-0 tabular-nums text-ui-micro {branch.is_head ? 'text-current' : 'text-primary-ink'}">↑{branch.ahead} ↓{branch.behind}</span>
                      {/if}
                      {#if branch.gone}<Badge variant="outline" class="gone h-auto shrink-0 rounded-full border-destructive bg-card px-1.5 py-0 text-ui-micro text-destructive">gone</Badge>{/if}
                    </div>
                  {/if}
                {/if}
              </li>
            {/each}
            {#if localPage.hidden > 0}
              <li class="show-more px-1 py-0.5">
                <Button
                  class="h-auto px-2 py-0.5 text-ui-meta text-muted-foreground hover:text-foreground"
                  variant="ghost"
                  size="sm"
                  type="button"
                  onclick={() => (showAllLocal = true)}
                >
                  Show all {localPage.total} local branches
                </Button>
              </li>
            {/if}
          </ul>
        {/if}
      </section>

      <!-- Remote section: one collapsible group per remote. -->
      <section class="remote flex flex-none flex-col" aria-label="Remote branches">
        <div class="head flex flex-none items-center gap-1.5 px-2 pb-1 pt-2">
          <span class="shead select-none text-ui-micro font-bold uppercase tracking-[0.08em] text-primary-ink"
            >Remote ({remoteList.length})</span
          >
        </div>
        {#if remoteList.length === 0}
          <p class="state m-0 px-3 pb-2 text-ui-meta text-muted-foreground">
            {hasRemotes
              ? "No remote branches — fetch to discover them."
              : "No remotes configured — add one in the Remotes panel."}
          </p>
        {:else}
          {#each remoteGroups as group (group.remote)}
            <div class="group flex flex-col">
              <div class="group-head flex flex-none items-center gap-1 px-1">
                <Button
                  class="h-auto gap-ui-3 px-1 py-0.5 text-xs font-semibold dark:hover:bg-muted/50"
                  variant="ghost"
                  type="button"
                  aria-expanded={groupExpanded(group.remote)}
                  onclick={() => toggleGroup(group.remote)}
                >
                  <span class="chev text-muted-foreground" aria-hidden="true">{groupExpanded(group.remote) ? "▾" : "▸"}</span>
                  {group.remote}
                  <span class="gcount text-ui-micro font-normal text-muted-foreground">({group.branches.length})</span>
                </Button>
                <span class="spacer min-w-0 flex-1"></span>
                {#if groupExpanded(group.remote)}
                  <Hint label={`Fetch ${group.remote} (prunes deleted refs)`}>
                    {#snippet child({ props })}
                      <Button
                        class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                        variant="ghost"
                        size="icon-xs"
                        type="button"
                        {...props}
                        aria-label={`Fetch ${group.remote}`}
                        disabled={fetchBusy}
                        onclick={() => void onFetchRemote(group.remote)}
                      >
                        <Icon icon={iconFetch} size={16} />
                      </Button>
                    {/snippet}
                  </Hint>
                {/if}
              </div>
              {#if groupExpanded(group.remote)}
                {@const groupPage = pageRows(group.branches, showAllRemote[group.remote] ?? false)}
                <ul class="list m-0 list-none p-0" role="list" aria-label={`${group.remote} remote branches`}>
                  {#each groupPage.visible as rb (rb.remote + "/" + rb.name)}
                    {@const tracker = trackingLocalBranch(localIndex, rb)}
                    <li
                      class="row flex min-w-0 flex-col gap-0.5 py-0.5 pl-1 pr-2 hover:bg-muted/60"
                      oncontextmenu={(e) => remoteBranchMenu(e, rb)}
                    >
                      <div class="row-main flex min-w-0 items-center gap-1.5">
                      <span class="marker w-3.5 shrink-0 text-center" aria-hidden="true"></span>
                      <Hint label={`${rb.remote}/${rb.name}`}>
                        {#snippet child({ props })}
                          <span class="bname min-w-0 flex-1 truncate font-mono text-xs font-semibold text-foreground" {...props}>{rb.name}</span>
                        {/snippet}
                      </Hint>
                      <span class="sha shrink-0 font-mono text-ui-micro text-muted-foreground">{shortSha(rb.sha)}</span>
                      <span class="actions ml-auto flex shrink-0 items-center gap-1">
                        {#if tracker?.is_head}
                          <Badge variant="secondary" class="head-chip h-auto shrink-0 rounded-full bg-foreground px-1.5 py-0 text-ui-micro font-semibold tracking-[0.04em] text-background">HEAD</Badge>
                        {:else if tracker}
                          <Hint label={`Switch to ${tracker.name} (this remote branch is checked out as a local branch)`}>
                            {#snippet child({ props })}
                              <Button
                                class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                                variant="ghost"
                                size="icon-xs"
                                type="button"
                                {...props}
                                aria-label={`Switch to ${tracker.name}`}
                                onclick={() => void ops.requestSwitch(tracker.name)}
                              >
                                <Icon icon={iconSwitch} size={16} />
                              </Button>
                            {/snippet}
                          </Hint>
                        {:else}
                          <Hint label={`Create and switch to a local branch tracking ${rb.remote}/${rb.name}`}>
                            {#snippet child({ props })}
                              <Button
                                class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                                variant="ghost"
                                size="icon-xs"
                                type="button"
                                {...props}
                                aria-label={`Checkout ${rb.remote}/${rb.name}`}
                                onclick={() => void ops.requestCheckoutRemote(rb.remote, rb.name)}
                              >
                                <Icon icon={iconSwitch} size={16} />
                              </Button>
                            {/snippet}
                          </Hint>
                        {/if}
                        <Hint label="Checkout, fetch this remote, copy, or delete this remote branch">
                          {#snippet child({ props })}
                            <Button
                              class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                              variant="ghost"
                              size="icon-xs"
                              type="button"
                              {...props}
                              aria-label={`More actions for ${rb.remote}/${rb.name}`}
                              aria-haspopup="menu"
                              onclick={(event) => remoteBranchMenuAnchored(event.currentTarget as Element, rb)}
                            >
                              <Icon icon={iconMore} size={16} />
                            </Button>
                          {/snippet}
                        </Hint>
                      </span>
                      </div>
                      {#if tracker}
                        <div class="row-sub flex min-w-0 items-center gap-1.5 pl-5">
                          <Hint label={tracker.is_head ? `${rb.remote}/${rb.name} is checked out` : `Tracked by ${tracker.name}`}>
                            {#snippet child({ props })}
                              <span class="tracked min-w-0 flex-1 truncate font-mono text-ui-micro text-muted-foreground" {...props}>→ {tracker.name}</span>
                            {/snippet}
                          </Hint>
                          {#if tracker.ahead > 0 || tracker.behind > 0}
                            <span class="ab shrink-0 font-mono text-ui-micro text-primary-ink">↑{tracker.ahead} ↓{tracker.behind}</span>
                          {/if}
                          {#if tracker.gone}<Badge variant="outline" class="gone h-auto shrink-0 rounded-full border-destructive px-1.5 py-0 text-ui-micro text-destructive">gone</Badge>{/if}
                        </div>
                      {:else}
                        <div class="row-sub flex min-w-0 items-center gap-1.5 pl-5">
                          <span class="untracked min-w-0 flex-1 truncate text-ui-micro text-muted-foreground">not checked out</span>
                        </div>
                      {/if}
                    </li>
                  {/each}
                  {#if groupPage.hidden > 0}
                    <li class="show-more px-1 py-0.5">
                      <Button
                        class="h-auto px-2 py-0.5 text-ui-meta text-muted-foreground hover:text-foreground"
                        variant="ghost"
                        size="sm"
                        type="button"
                        onclick={() => expandGroup(group.remote)}
                      >
                        Show all {groupPage.total} {group.remote} branches
                      </Button>
                    </li>
                  {/if}
                </ul>
              {/if}
            </div>
          {/each}
        {/if}
      </section>
    </div>
  {/if}

  <TagsSection {repoId} targets={branchNames} onMutated={afterMutation} />

  {#if merging}
    <MergeDialog
      open={true}
      {repoId}
      branch={merging}
      onClose={() => (merging = null)}
      onDone={() => {
        merging = null;
        afterMutation();
      }}
    />
  {/if}

  {#if cleanupOpen}
    <DialogShell
      bind:open={cleanupOpen}
      labelledBy="cleanup-title"
      width="24rem"
    >
      {#snippet children()}
        <h2 id="cleanup-title" class="sdlg-title title">Delete merged branches</h2>
        <p class="sdlg-message text">
          Fully merged into <strong>{headBranch?.name ?? "HEAD"}</strong> — no
          commits will be lost. Uncheck anything you want to keep.
        </p>
        <ul class="cleanup-list m-0 mb-3 max-h-56 list-none overflow-y-auto p-0">
          {#each cleanupCandidates as candidate (candidate.name)}
            <li>
              <label class="flex cursor-pointer items-center gap-1.5 py-0.5 font-mono text-xs">
                <input type="checkbox" class="m-0 accent-primary" bind:checked={candidate.checked} />
                <span>{candidate.name}</span>
              </label>
            </li>
          {/each}
        </ul>
      {/snippet}
      {#snippet actions()}
        <div class="actions flex flex-wrap justify-end gap-2">
          <button class="secondary sdlg-secondary" type="button" onclick={() => (cleanupOpen = false)}>
            Cancel
          </button>
          <button
            class="primary sdlg-primary"
            type="button"
            disabled={cleanupCandidates.every((c) => !c.checked)}
            onclick={() => void onCleanupRun()}
          >
            Delete checked
          </button>
        </div>
      {/snippet}
    </DialogShell>
  {/if}

  <!-- Remote branch delete (`push --delete`, same texts as the switcher). -->
  <ConfirmDialog
    bind:open={
      () => remoteDelete !== null,
      (v) => {
        if (!v) remoteDelete = null;
      }
    }
    title={remoteDelete
      ? `Delete remote branch ${remoteDelete.remote}/${remoteDelete.name}?`
      : ""}
    message="The branch is deleted on the remote; local clones update on their next fetch."
    confirmLabel="Delete remote branch"
    danger
    onConfirm={() => void onDeleteRemote()}
  />

  <!-- Shared switch/delete dialogs (state lives on the ops controller). -->
  <BranchActionDialogs controller={ops} />

  <ResetDialog
    {repoId}
    open={resetTo !== null}
    defaultTarget={resetTo ?? undefined}
    onClose={() => (resetTo = null)}
    onDone={() => {
      resetTo = null;
      afterMutation();
    }}
  />
</aside>
