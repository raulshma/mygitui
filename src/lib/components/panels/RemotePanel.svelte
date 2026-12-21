<script lang="ts">
  /**
   * Remote panel (M2) — remotes list + fetch/pull/push + remote management.
   *
   * Each remote card shows name, fetch URL and (when set) push URL, and
   * carries the network actions as one labeled row per verb: Fetch (prune
   * switch), Pull (branch picker, ff-only default on, rebase switch) and
   * Push (force-with-lease + set-upstream switches); boolean options are M3 switches
   * right-aligned in a stable column. In-flight ops render inline progress
   * (message + pct bar) from the OpStore; completed ops toast their
   * NetStats (updated refs + objects). Add / remove / set-url forms manage
   * the remote config, and the footer selects the per-repo auto-fetch
   * interval (localStorage-backed `autofetch` store).
   *
   * Remotes/branches reads go through the shared refs cache
   * (`$lib/stores/refs.svelte`) — the four other ref-listing surfaces use
   * the same cache, so a repo open scans once, not five times. External
   * ref moves (terminal, outside editors) reload this panel through the
   * debounced repo-change effect below.
   */
  import {
    branchCheckoutRemote,
    fetchRepo,
    pullRepo,
    pushRepo,
    remoteAdd,
    remoteBranches,
    remoteRemove,
    remoteSetUrl,
    repoDiff,
    statFile,
  } from "$lib/ipc/client";
  import type {
    FileDiff,
    NetStats,
    RemoteBranchInfo,
    RemoteInfo,
  } from "$lib/ipc/types";
  import { isSignificant, onRepoChange } from "$lib/events/repoEvents";
  import {
    branchesFor,
    invalidateRefs,
    remotesFor,
  } from "$lib/stores/refs.svelte";
  import { opsFor } from "$lib/stores/ops.svelte";
  import { autofetch } from "$lib/stores/autofetch.svelte";
  import { tabStore } from "$lib/stores/tabs.svelte";
  import { pageRows } from "$lib/git/branchListModel";
  import { offerPushLeaseRecovery, syncFailureMessage, type SyncVerb } from "$lib/git/sync";
  import { toast } from "$lib/toast";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { Switch } from "$lib/components/ui/switch/index.js";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import { Progress } from "$lib/components/ui/progress";
  import EmptyState from "../layout/EmptyState.svelte";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Badge } from "$lib/components/ui/badge/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import * as Select from "$lib/components/ui/select/index.js";
  import ConfirmDialog from "$lib/components/safety/ConfirmDialog.svelte";
  import DiffViewer from "$lib/components/diff/DiffViewer.svelte";
  import { repoDiffSources } from "$lib/preview/sources";
  import { remoteBranchDelete } from "$lib/git/branchOps.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";

  let {
    repoId,
    onMutated = undefined,
  }: {
    repoId: string;
    /** Called after a mutation that changes repo state (pull/push). */
    onMutated?: () => void;
  } = $props();

  const iconRefresh = $derived(appIcon("refresh")!);
  const iconSetUrl = $derived(appIcon("link")!);
  const iconSetPushUrl = $derived(appIcon("upload")!);
  const iconRemove = $derived(appIcon("delete")!);
  const iconCheck = $derived(appIcon("check")!);
  const iconClose = $derived(appIcon("close")!);
  const iconBranches = $derived(appIcon("account-tree")!);
  const iconFetch = $derived(appIcon("cloud-download")!);
  const iconPull = $derived(appIcon("arrow-downward")!);
  const iconPush = $derived(appIcon("arrow-upward")!);
  const iconCheckout = $derived(appIcon("fork-right")!);
  const iconCompare = $derived(appIcon("compare-arrows")!);
  const iconAdd = $derived(appIcon("add")!);
  const iconCloud = $derived(appIcon("cloud")!);

  let list = $state<RemoteInfo[]>([]);
  let loading = $state(false);
  let error = $state<string | null>(null);

  /** Local branch names + the current branch (pull/push pickers). */
  let branchNames = $state<string[]>([]);
  let currentBranch = $state<string>("");
  /** Selected branch per remote (defaults to the current branch). */
  let branchPick = $state<Record<string, string>>({});

  // Option checkboxes (shared defaults per remote card)
  let prune = $state(true);
  // `ff-only` and `rebase` are two answers to the same diverged-pull
  // question (refuse vs replay): mutually exclusive like the force-push
  // pair below — enabling one clears the other, so both can never be ON
  // with ff silently winning (Round 2 batch 3 note).
  let ffOnly = $state(true);
  let rebase = $state(false);
  /**
   * Force-with-lease on push (the default way to force): overwrites the
   * remote branch only when it still matches the last-fetched tracking
   * ref. Mutually exclusive with the plain-force escape below — enabling
   * one clears the other.
   */
  let forceWithLease = $state(false);
  /** Plain-force escape hatch: overwrite unconditionally (no lease). */
  let forcePlain = $state(false);
  /**
   * Pending plain-force push awaiting confirmation (task 0.12): plain
   * force is the unsafe escape hatch, so it always asks first;
   * force-with-lease and safe pushes run directly.
   */
  let plainForcePush = $state<{ remote: RemoteInfo } | null>(null);
  let setUpstream = $state(false);
  /** Push all refs as one atomic transaction (--atomic; routes via CLI). */
  let atomic = $state(false);

  // Advanced fetch options: depth (shallow fetch) + unshallow (full-history
  // fetch back into a shallow clone; CLI lane backend-side).
  let fetchDepthText = $state("");
  /** `.git/shallow` exists (probed on repo switch) — the repo is shallow. */
  let isShallow = $state(false);

  // Forms
  let addName = $state("");
  let addUrl = $state("");
  /** Name field ref — the empty state's action focuses it (first-run path). */
  let addNameEl: HTMLInputElement | null = $state(null);
  let editing = $state<{ name: string; field: "url" | "push_url"; value: string } | null>(
    null,
  );

  /** Auto-fetch interval choices (minutes; 0 = off). */
  const INTERVALS = [0, 1, 5, 15, 30, 60];

  /**
   * Label for an interval ("off", "5 min") — rendered directly in the
   * trigger because `Select.Value` shows the raw value ("0") until the
   * items register their labels (they exist only while the menu is open).
   */
  function intervalLabel(minutes: number): string {
    return minutes === 0 ? "off" : `${minutes} min`;
  }

  const netOps = $derived(
    opsFor(repoId).filter((op) => op.kind === "fetch" || op.kind === "pull" || op.kind === "push"),
  );
  const netBusy = $derived(netOps.length > 0);

  $effect(() => {
    // Reload when the repo switches.
    void repoId;
    editing = null;
    compareToken++;
    compareKey = null;
    compareFiles = null;
    compareLoading = false;
    expandedRemote = null;
    remoteBranchList = [];
    showAllRemoteBranches = {};
    fetchDepthText = "";
    // Cheap shallow probe: `.git/shallow` exists only in shallow clones.
    // The unshallow button below only means something there.
    const id = repoId;
    isShallow = false;
    statFile(id, ".git/shallow")
      .then(() => {
        if (id === repoId) isShallow = true;
      })
      .catch(() => {
        if (id === repoId) isShallow = false;
      });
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

  async function reload(): Promise<void> {
    // Stale-response guard: the panel is keep-alive across repo switches —
    // a slow remotes/branches response from repo A must never land after
    // the switch to repo B and overwrite its pickers.
    const id = repoId;
    loading = true;
    error = null;
    try {
      // Both reads ride the shared refs cache (module header).
      const [remoteList, branchList] = await Promise.all([remotesFor(id), branchesFor(id)]);
      if (id !== repoId) return;
      list = remoteList;
      branchNames = branchList.map((b) => b.name);
      const head = branchList.find((b) => b.is_head)?.name ?? "";
      currentBranch = head;
      branchPick = {};
      for (const remote of remoteList) branchPick[remote.name] = head;
    } catch (err) {
      if (id !== repoId) return;
      error = err instanceof Error ? err.message : String(err);
    } finally {
      if (id === repoId) loading = false;
    }
  }

  /**
   * Post-mutation reload: refs or remote config moved, so drop the shared
   * refs cache FIRST — a plain reload could still be served the
   * pre-mutation lists from the cache's TTL window.
   */
  function reloadAfterMutation(): void {
    invalidateRefs(repoId);
    void reload();
  }

  function branchFor(remote: RemoteInfo): string {
    return branchPick[remote.name] ?? currentBranch;
  }

  function netStatsToast(action: string, remote: string, stats: NetStats): void {
    const refs = stats.updated_refs.length;
    toast(
      refs > 0
        ? `${remote} ${action}: ${refs} ref${refs === 1 ? "" : "s"} updated, ${stats.objects} objects`
        : `${remote} ${action}: up to date (${stats.objects} objects)`,
      { kind: "success" },
    );
  }

  /** Runs a network op: NetStats toast on success, error toast on failure. */
  async function runNet(
    action: string,
    remote: RemoteInfo,
    run: () => Promise<NetStats>,
    refreshRepo: boolean,
  ): Promise<void> {
    try {
      const stats = await run();
      netStatsToast(action, remote.name, stats);
      if (refreshRepo) {
        reloadAfterMutation();
        onMutated?.();
      }
    } catch (err) {
      // Diverged push against the primary remote (task 1.17): offer the
      // lease recovery inline instead of a prose-only failure. The
      // recovery pushes via the primary remote, so only offer it when
      // this attempt targeted that same remote.
      if (
        action === "push" &&
        remote.name === primaryRemote?.name &&
        offerPushLeaseRecovery(
          repoId,
          branchFor(remote),
          forceWithLease && !forcePlain,
          err,
        )
      ) {
        return;
      }
      // Canonical sync-failure phrasing (QA2-#8): byte-identical to the
      // OpStore toast ("Pull failed: …") so the coalescer merges the
      // dual-lane pair into one toast instead of doubling it.
      toast(syncFailureMessage(action as SyncVerb, err), { kind: "error" });
    }
  }

  function onFetch(remote: RemoteInfo, unshallow = false): void {
    // Depth: empty/0 = unlimited (the arg stays null). Unshallow fetches
    // the FULL history back (`--unshallow`), so depth is meaningless there.
    const depth = unshallow
      ? null
      : fetchDepthText.trim() === "" || Number(fetchDepthText) <= 0
        ? null
        : Math.floor(Number(fetchDepthText));
    void runNet("fetch", remote, () =>
      fetchRepo(repoId, {
        remote: remote.name,
        prune,
        refs: [],
        depth,
        ...(unshallow ? { unshallow: true } : {}),
      }), false);
  }

  function onPull(remote: RemoteInfo): void {
    void runNet("pull", remote, () =>
      pullRepo(repoId, {
        remote: remote.name,
        branch: branchFor(remote),
        ff_only: ffOnly,
        rebase,
      }), true);
  }

  function onPush(remote: RemoteInfo): void {
    // Plain force is destructive without a lease: confirm first (task
    // 0.12). Lease and safe pushes run directly.
    if (forcePlain) {
      plainForcePush = { remote };
      return;
    }
    pushRemote(remote);
  }

  /** Confirmed plain-force push (see the ConfirmDialog below). */
  function onPlainForcePushConfirmed(): void {
    const pending = plainForcePush;
    plainForcePush = null;
    if (pending) pushRemote(pending.remote);
  }

  function pushRemote(remote: RemoteInfo): void {
    // Exactly one force flavor reaches the backend (the switches are
    // mutually exclusive, and plain force wins defensively here): a leased
    // push sends force:false + force_with_lease:true because a `+` refspec
    // or a simultaneous plain-force flag silently cancels the lease on the
    // backend lanes (netops.rs push_impl_ext / cli.rs build_push_args /
    // remote/engine.rs push — see sync.ts pushOptions).
    void runNet("push", remote, () =>
      pushRepo(repoId, {
        remote: remote.name,
        branch: branchFor(remote),
        force: forcePlain,
        force_with_lease: forceWithLease && !forcePlain,
        set_upstream: setUpstream,
        refs: [],
        tags: false,
        delete: false,
        atomic,
      }), true);
  }

  // -- Repo-level sync bar (UI review P2 #11) ---------------------------------
  //
  // The common safe actions ride on the primary remote ("origin" when
  // present) and the current branch with default options, so the panel leads
  // with Fetch / Pull / Push instead of a wall of switches. The per-remote
  // cards below keep the full control set; their option switches live under
  // an Advanced disclosure.

  /** This repo's live status (ahead/behind counts on the bar buttons). */
  const repoStatus = $derived(
    tabStore.tabs.find((tab) => tab.id === repoId)?.status ?? null,
  );
  const ahead = $derived(repoStatus?.ahead ?? 0);
  const behind = $derived(repoStatus?.behind ?? 0);

  /**
   * Persistence key for the auto-fetch store: the canonical repo root
   * (stable across restarts — the store keys settings by root, like the
   * bookmarks/branch-colors stores; ids are minted per session).
   */
  const repoRoot = $derived(
    tabStore.tabs.find((tab) => tab.id === repoId)?.root ?? repoId,
  );

  const autofetchLabel = $derived(intervalLabel(autofetch.getInterval(repoRoot)));

  /** The remote the bar acts on (origin preferred, else the first). */
  const primaryRemote = $derived<RemoteInfo | null>(
    list.find((r) => r.name === "origin") ?? list[0] ?? null,
  );

  function onBarFetch(): void {
    if (primaryRemote) onFetch(primaryRemote);
  }

  /** Safe pull: current branch, fast-forward only, no rebase. */
  function onBarPull(): void {
    const remote = primaryRemote;
    if (!remote || !currentBranch) return;
    void runNet(
      "pull",
      remote,
      () =>
        pullRepo(repoId, {
          remote: remote.name,
          branch: currentBranch,
          ff_only: true,
          rebase: false,
        }),
      true,
    );
  }

  /** Safe push: current branch, no force, no upstream change. */
  function onBarPush(): void {
    const remote = primaryRemote;
    if (!remote || !currentBranch) return;
    void runNet(
      "push",
      remote,
      () =>
        pushRepo(repoId, {
          remote: remote.name,
          branch: currentBranch,
          force: false,
          force_with_lease: false,
          set_upstream: false,
          refs: [],
          tags: false,
          delete: false,
          atomic: false,
        }),
      true,
    );
  }

  /** In-flight config mutation (add / set-url / remove remote, delete remote
   *  branch): the submit + card controls disable so a rapid double-submit
   *  cannot fire the same IPC twice. */
  let configBusy = $state(false);

  async function onAdd(): Promise<void> {
    const name = addName.trim();
    const url = addUrl.trim();
    if (!name || !url || configBusy) return;
    configBusy = true;
    try {
      await remoteAdd(repoId, name, url);
      toast(`Added remote ${name}`, { kind: "success" });
      addName = "";
      addUrl = "";
      reloadAfterMutation();
    } catch (err) {
      toast(`Add remote failed: ${err instanceof Error ? err.message : String(err)}`, {
        kind: "error",
      });
    } finally {
      configBusy = false;
    }
  }

  /** Remove confirmation (ConfirmDialog state, M9 F9). */
  let removeCandidate = $state<RemoteInfo | null>(null);

  // -- M10: remote branch management ------------------------------------------

  let expandedRemote = $state<string | null>(null);
  let remoteBranchList = $state<RemoteBranchInfo[]>([]);
  /** Per-remote "Show all N" expander (unbounded group lists are capped). */
  let showAllRemoteBranches = $state<Record<string, boolean>>({});

  async function onToggleRemoteBranches(remote: RemoteInfo): Promise<void> {
    if (expandedRemote === remote.name) {
      expandedRemote = null;
      return;
    }
    expandedRemote = remote.name;
    // Stale-response guard: a slow list for the old repo must not fill the
    // expanded card after the switch — and remote A's late response must not
    // overwrite the list after remote B's card was expanded (there is one
    // shared `remoteBranchList`, so a result only lands while its own remote
    // is still the expanded one).
    const id = repoId;
    const expanded = remote.name;
    try {
      const branchList = await remoteBranches(id);
      if (id !== repoId || expandedRemote !== expanded) return;
      remoteBranchList = branchList;
    } catch (err) {
      if (id !== repoId || expandedRemote !== expanded) return;
      toast(
        `Remote branches failed: ${err instanceof Error ? err.message : String(err)}`,
        { kind: "error" },
      );
    }
  }

  async function onCheckoutRemote(rb: RemoteBranchInfo): Promise<void> {
    try {
      const local = await branchCheckoutRemote(repoId, rb.remote, rb.name);
      toast(`Created and switched to ${local} (tracking ${rb.remote}/${rb.name})`, {
        kind: "success",
      });
      onMutated?.();
    } catch (err) {
      toast(
        `Checkout failed: ${err instanceof Error ? err.message : String(err)}`,
        { kind: "error" },
      );
    }
  }

  /**
   * Remote-branch delete: opens a confirmation first (deleting on the
   * remote is not undoable via the app's trash — the local branch trash
   * does not cover it), then runs the shared `push --delete` helper.
   */
  let deleteCandidate = $state<RemoteBranchInfo | null>(null);

  function onDeleteRemoteBranch(rb: RemoteBranchInfo): void {
    deleteCandidate = rb;
  }

  async function onDeleteRemoteBranchConfirmed(): Promise<void> {
    const rb = deleteCandidate;
    deleteCandidate = null;
    if (!rb || configBusy) return;
    const id = repoId;
    configBusy = true;
    try {
      if (await remoteBranchDelete(id, rb.remote, rb.name)) {
        // The delete succeeded (and toasted inside the helper) — the list
        // refresh below must not reject out of the confirm handler: a
        // transient failure would pop the app-wide runtime-error banner on
        // top of a success. Fall back to the panel reload, which reports
        // through `error`.
        try {
          const branchList = await remoteBranches(id);
          if (id !== repoId) return;
          remoteBranchList = branchList;
        } catch {
          reloadAfterMutation();
        }
      }
    } finally {
      configBusy = false;
    }
  }

  // -- M12: compare remote branch with HEAD ------------------------------------
  // There is no cross-panel compare event (CompareBar lives inside
  // HistoryView), so the compare renders inline in this panel: repoDiff
  // HEAD → <remote>/<branch>, result in a collapsible DiffViewer.

  /** Key (`<remote>/<name>`) of the row whose compare result is open. */
  let compareKey = $state<string | null>(null);
  let compareFiles = $state.raw<FileDiff[] | null>(null);
  let compareLoading = $state(false);
  /** ADR 0020 preview sources for the open compare (HEAD → remote branch). */
  const compareSources = $derived(
    compareKey
      ? repoDiffSources(repoId, {
          old: { commit: "HEAD" },
          new: { commit: compareKey },
        })
      : undefined,
  );

  /** Guards the compare against stale responses (another row opened, or the
   *  repo switched, mid-flight — the same token pattern as FilesPanel's list
   *  and CommitDetail's diff). */
  let compareToken = 0;

  async function onCompareHead(rb: RemoteBranchInfo): Promise<void> {
    const key = `${rb.remote}/${rb.name}`;
    const token = ++compareToken;
    compareKey = key;
    compareFiles = null;
    compareLoading = true;
    try {
      const files = await repoDiff(repoId, { commit: "HEAD" }, { commit: key });
      if (token !== compareToken) return;
      compareFiles = files;
    } catch (err) {
      if (token !== compareToken) return;
      toast(
        `Compare failed: ${err instanceof Error ? err.message : String(err)}`,
        { kind: "error" },
      );
      compareKey = null;
    } finally {
      if (token === compareToken) compareLoading = false;
    }
  }

  function onRemove(remote: RemoteInfo): void {
    removeCandidate = remote;
  }

  async function onRemoveConfirmed(): Promise<void> {
    const remote = removeCandidate;
    if (!remote || configBusy) return;
    removeCandidate = null;
    configBusy = true;
    try {
      await remoteRemove(repoId, remote.name);
      toast(`Removed remote ${remote.name}`, { kind: "success" });
      reloadAfterMutation();
    } catch (err) {
      toast(`Remove remote failed: ${err instanceof Error ? err.message : String(err)}`, {
        kind: "error",
      });
    } finally {
      configBusy = false;
    }
  }

  async function onSetUrl(): Promise<void> {
    if (!editing || configBusy) return;
    const { name, field, value } = editing;
    const url = value.trim();
    editing = null;
    if (!url) return;
    configBusy = true;
    try {
      await remoteSetUrl(repoId, name, url, field === "push_url");
      toast(`Updated remote URL for ${name}`, { kind: "success" });
      reloadAfterMutation();
    } catch (err) {
      toast(`Set URL failed: ${err instanceof Error ? err.message : String(err)}`, {
        kind: "error",
      });
    } finally {
      configBusy = false;
    }
  }
</script>

<aside class="remote-panel flex flex-col min-h-0 text-ui-base" aria-label="Remotes">
  <div class="toolbar flex shrink-0 items-center gap-3 px-2 py-1.5">
    <Button
      class="border-border text-muted-foreground hover:border-primary hover:bg-accent hover:text-accent-foreground"
      variant="ghost"
      size="icon-sm"
      type="button"
      aria-label="Refresh remotes"
      title={loading ? "Refreshing remotes…" : "Refresh remotes"}
      disabled={loading}
      onclick={() => void reload()}
    >
      <Icon icon={iconRefresh} size={16} />
    </Button>
    <Hint label="Fetch the default remote in the background while this repo is open">
      {#snippet child({ props })}
        <label
          class="autofetch ml-auto flex items-center gap-1.5 text-xs text-muted-foreground"
          {...props}
        >
          <span>auto-fetch</span>
          <Select.Root
            type="single"
            value={String(autofetch.getInterval(repoRoot))}
            onValueChange={(value) => autofetch.setInterval(repoRoot, Number(value))}
          >
            <Select.Trigger
              class="max-w-[12rem] h-6 rounded border-border bg-background dark:bg-background px-1.5 py-0 text-ui-meta text-foreground gap-1"
              aria-label="Auto-fetch interval in minutes"
            >
              {autofetchLabel}
            </Select.Trigger>
            <Select.Content>
              {#each INTERVALS as minutes (minutes)}
                <Select.Item value={String(minutes)} label={intervalLabel(minutes)} class="text-xs" />
              {/each}
            </Select.Content>
          </Select.Root>
        </label>
      {/snippet}
    </Hint>
  </div>

  {#if primaryRemote}
    <div
      class="sync-bar flex shrink-0 flex-wrap items-center gap-1.5 border-b border-border px-2 py-1.5"
      role="group"
      aria-label={`Repository sync with ${primaryRemote.name}`}
    >
      <Hint label={`Primary remote: ${primaryRemote.url}`}>
        {#snippet child({ props })}
          <span
            class="sync-remote mr-auto max-w-[10rem] shrink-0 overflow-hidden text-ellipsis whitespace-nowrap text-xs font-semibold text-muted-foreground"
            {...props}
          >
            {primaryRemote.name}
          </span>
        {/snippet}
      </Hint>
      <Button
        variant="ghost"
        class="sync-act min-h-7 gap-1.5 rounded-full border border-border bg-transparent px-2.5 text-xs text-foreground hover:bg-accent hover:text-accent-foreground dark:hover:bg-accent"
        type="button"
        disabled={netBusy || !currentBranch}
        title={currentBranch
          ? `Pull ${currentBranch} from ${primaryRemote.name} (fast-forward only)`
          : "Pull is unavailable without a current branch"}
        onclick={onBarPull}
      >
        {#if behind > 0}<Badge variant="secondary" class="sync-count behind rounded-full bg-muted px-1.5 h-auto py-0 text-ui-micro font-semibold leading-tight tabular-nums text-muted-foreground">↓ {behind}</Badge>{/if}
        Pull
      </Button>
      <Button
        variant="default"
        class="sync-act filled min-h-7 gap-1.5 rounded-full px-2.5 text-xs hover:bg-(--primary-hover)"
        type="button"
        disabled={netBusy || !currentBranch}
        title={currentBranch
          ? `Push ${currentBranch} to ${primaryRemote.name}`
          : "Push is unavailable without a current branch"}
        onclick={onBarPush}
      >
        {#if ahead > 0}<Badge variant="secondary" class="sync-count ahead rounded-full bg-primary-foreground/20 px-1.5 h-auto py-0 text-ui-micro font-semibold leading-tight tabular-nums text-primary-foreground">↑ {ahead}</Badge>{/if}
        Push
      </Button>
      <Button
        variant="ghost"
        class="sync-act min-h-7 gap-1.5 rounded-full border border-border bg-transparent px-2.5 text-xs text-foreground hover:bg-accent hover:text-accent-foreground dark:hover:bg-accent"
        type="button"
        disabled={netBusy}
        title={`Fetch from ${primaryRemote.name} (prune)`}
        onclick={onBarFetch}
      >
        Fetch
      </Button>
    </div>
  {/if}

  {#if netOps.length > 0}
    <div class="progress flex shrink-0 flex-col gap-1 border-b border-border bg-muted/50 px-2 py-1" role="status" aria-live="polite">
      {#each netOps as op (op.op_id)}
        <div class="pbar-wrap flex items-center gap-2">
          <span class="pmsg max-w-[45%] shrink-0 overflow-hidden text-ellipsis whitespace-nowrap text-xs text-muted-foreground">{op.message}</span>
          {#if op.pct !== null}
            <Progress
              class="pbar h-1.5 flex-1"
              value={Math.round(Math.max(0, Math.min(100, op.pct)))}
              aria-valuenow={Math.round(op.pct)}
              aria-valuemin={0}
              aria-valuemax={100}
            />
          {:else}
            <span class="pbar indeterminate h-1.5 flex-1 overflow-hidden rounded-full bg-muted" role="progressbar" aria-label="In progress">
              <span class="pfill block h-full w-[35%] animate-[slide-wide_1.1s_ease-in-out_infinite] bg-primary"></span>
            </span>
          {/if}
        </div>
      {/each}
    </div>
  {/if}

  {#if error}
    <p class="state error m-0 px-3 py-4 text-ui-base text-destructive" role="alert">{error}</p>
  {:else if !loading && list.length === 0}
    <!-- First-run guidance: point at the add form (the branches panel's
         empty state does the same for its "create above" form). -->
    <EmptyState icon={iconCloud} title="No remotes configured." hint="Add a remote below to fetch, pull and push with it.">
      <Button
        class="h-7 rounded-full px-3 text-xs"
        variant="outline"
        type="button"
        onclick={() => addNameEl?.focus()}
      >
        Add a remote
      </Button>
    </EmptyState>
  {:else}
    <ul class="remotes m-0 flex min-h-0 flex-1 list-none flex-col gap-2 overflow-y-auto px-2 py-1.5" role="list" aria-label="Configured remotes">
      {#each list as remote (remote.name)}
        <li class="card rounded-lg border border-border bg-card px-2 py-1.5">
          {#if editing?.name === remote.name}
            <form
              class="edit-url flex flex-wrap items-center gap-1.5"
              aria-label={`Set ${editing.field} for ${remote.name}`}
              onsubmit={(e) => {
                e.preventDefault();
                void onSetUrl();
              }}
            >
              <label class="eu-label flex min-w-40 flex-1 items-center gap-1.5 text-ui-meta text-muted-foreground">
                {editing.field === "url" ? "fetch URL" : "push URL"}:
                <Input
                  class="eu-input h-auto min-w-32 flex-1 rounded bg-background dark:bg-background px-1.5 py-0.5 font-mono text-ui-meta md:text-ui-meta text-foreground"
                  type="text"
                  aria-label={`${editing.field} for ${remote.name}`}
                  bind:value={editing.value}
                  onkeydown={(e) => {
                    if (e.key === "Escape") editing = null;
                  }}
                />
              </label>
              <Hint label="Save URL">
                {#snippet child({ props })}
                  <Button
                    variant="default"
                    size="icon-sm"
                    {...props}
                    type="submit"
                    aria-label="Save remote URL"
                    disabled={configBusy}
                  >
                    <Icon icon={iconCheck} size={16} />
                  </Button>
                {/snippet}
              </Hint>
              <Hint label="Cancel">
                {#snippet child({ props })}
                  <Button
                    class="border-border text-muted-foreground hover:border-primary hover:bg-accent hover:text-accent-foreground"
                    variant="ghost"
                    size="icon-sm"
                    {...props}
                    type="button"
                    aria-label="Cancel URL edit"
                    onclick={() => (editing = null)}
                  >
                    <Icon icon={iconClose} size={16} />
                  </Button>
                {/snippet}
              </Hint>
            </form>
          {:else}
            <div class="card-head flex min-w-0 flex-wrap items-center gap-2">
              <Hint label={remote.name}>
                {#snippet child({ props })}
                  <span class="rname shrink-0 overflow-hidden text-ellipsis whitespace-nowrap font-semibold text-primary-ink" {...props}>{remote.name}</span>
                {/snippet}
              </Hint>
              <Hint label={remote.url}>
                {#snippet child({ props })}
                  <span class="url min-w-32 flex-1 overflow-hidden text-ellipsis whitespace-nowrap font-mono text-ui-micro text-muted-foreground" {...props}>{remote.url}</span>
                {/snippet}
              </Hint>
              {#if remote.push_url}
                <Hint label={remote.push_url}>
                  {#snippet child({ props })}
                    <span class="url push max-w-[40%] shrink-0 overflow-hidden text-ellipsis whitespace-nowrap font-mono text-ui-micro text-muted-foreground" {...props}>push: {remote.push_url}</span>
                  {/snippet}
                </Hint>
              {/if}
              <span class="head-actions ml-auto flex shrink-0 gap-1">
                <Hint label="Set the fetch URL">
                  {#snippet child({ props })}
                    <Button
                      class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                      variant="ghost"
                      size="icon-xs"
                      {...props}
                      type="button"
                      aria-label={`Edit fetch URL for ${remote.name}`}
                      disabled={configBusy}
                      onclick={() =>
                        (editing = { name: remote.name, field: "url", value: remote.url })}
                    >
                      <Icon icon={iconSetUrl} size={16} />
                    </Button>
                  {/snippet}
                </Hint>
                {#if remote.push_url}
                  <Hint label="Set the push URL">
                    {#snippet child({ props })}
                      <Button
                        class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                        variant="ghost"
                        size="icon-xs"
                        {...props}
                        type="button"
                        aria-label={`Edit push URL for ${remote.name}`}
                        disabled={configBusy}
                        onclick={() =>
                          (editing = {
                            name: remote.name,
                            field: "push_url",
                            value: remote.push_url ?? "",
                          })}
                      >
                        <Icon icon={iconSetPushUrl} size={16} />
                      </Button>
                    {/snippet}
                  </Hint>
                {/if}
                <Hint label="Remove this remote">
                  {#snippet child({ props })}
                    <Button
                      class="relative text-destructive after:absolute after:-inset-1 after:content-[''] hover:bg-destructive/10 hover:text-destructive [&_svg:not([class*='size-'])]:size-4"
                      variant="ghost"
                      size="icon-xs"
                      {...props}
                      type="button"
                      aria-label={`Remove remote ${remote.name}`}
                      disabled={configBusy}
                      onclick={() => void onRemove(remote)}
                    >
                      <Icon icon={iconRemove} size={16} />
                    </Button>
                  {/snippet}
                </Hint>
              </span>
            </div>
            {#if expandedRemote === remote.name}
              <!-- Large-list guard: each remote group renders its first page
                   behind a "Show all N" expander (same paging as the
                   branches panel's remote section). -->
              {@const rbPage = pageRows(
                remoteBranchList.filter((b) => b.remote === remote.name),
                showAllRemoteBranches[remote.name] ?? false,
              )}
              <div class="remote-branches mt-1 flex flex-col border-t border-border pt-1">
                <p class="rb-head m-0 px-2 pb-0.5 text-ui-micro font-bold uppercase tracking-[0.08em] text-muted-foreground">Remote branches</p>
                {#if remoteBranchList.length === 0}
                  <p class="rb-empty m-0 px-3 py-1 text-ui-meta text-muted-foreground">Fetch to discover remote branches.</p>
                {:else}
                  <ul class="rb-list m-0 list-none p-0" role="list">
                    {#each rbPage.visible as rb (rb.remote + "/" + rb.name)}
                      <li class="rb-row flex min-w-0 items-center gap-1.5 py-0.5 pl-1 pr-2 hover:bg-muted/60">
                        <Hint label={`${rb.remote}/${rb.name}`}>
                          {#snippet child({ props })}
                            <span
                              class="rb-name min-w-0 shrink truncate font-mono text-ui-meta text-foreground"
                              {...props}
                            >
                              {rb.name}
                              {#if rb.tracked_by}<span class="rb-tracked pl-1 text-muted-foreground">({rb.tracked_by})</span>{/if}
                            </span>
                          {/snippet}
                        </Hint>
                        {#if rb.tracked_by === null}
                          <Hint label={`Create a local branch tracking ${rb.remote}/${rb.name} and check it out`}>
                            {#snippet child({ props })}
                              <Button
                                class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                                variant="ghost"
                                size="icon-xs"
                                {...props}
                                type="button"
                                aria-label={`Check out ${rb.remote}/${rb.name}`}
                                onclick={() => void onCheckoutRemote(rb)}
                              >
                                <Icon icon={iconCheckout} size={16} />
                              </Button>
                            {/snippet}
                          </Hint>
                        {/if}
                        <!-- M12: diff HEAD against this remote branch inline. -->
                        <Hint label={`Diff HEAD against ${rb.remote}/${rb.name}`}>
                          {#snippet child({ props })}
                            <Button
                              class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground aria-pressed:bg-accent aria-pressed:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                              variant="ghost"
                              size="icon-xs"
                              {...props}
                              type="button"
                              aria-label={`Compare HEAD with ${rb.remote}/${rb.name}`}
                              aria-pressed={compareKey === `${rb.remote}/${rb.name}`}
                              aria-expanded={compareKey === `${rb.remote}/${rb.name}`}
                              onclick={() => void onCompareHead(rb)}
                            >
                              <Icon icon={iconCompare} size={16} />
                            </Button>
                          {/snippet}
                        </Hint>
                        <Hint label={`Delete ${rb.remote}/${rb.name} on the remote (asks for confirmation)`}>
                          {#snippet child({ props })}
                            <Button
                              class="relative text-destructive after:absolute after:-inset-1 after:content-[''] hover:bg-destructive/10 hover:text-destructive [&_svg:not([class*='size-'])]:size-4"
                              variant="ghost"
                              size="icon-xs"
                              {...props}
                              type="button"
                              aria-label={`Delete remote branch ${rb.remote}/${rb.name}`}
                              onclick={() => onDeleteRemoteBranch(rb)}
                            >
                              <Icon icon={iconRemove} size={16} />
                            </Button>
                          {/snippet}
                        </Hint>
                      </li>
                      {#if compareKey === `${rb.remote}/${rb.name}`}
                        <li class="rb-compare rounded-lg border border-border px-1.5 py-1">
                          <div class="rb-compare-head flex items-center justify-between gap-2 font-mono text-ui-meta text-muted-foreground">
                            <span>HEAD ↔ {rb.remote}/{rb.name}
                              {#if compareFiles}({compareFiles.length}
                                file{compareFiles.length === 1 ? "" : "s"}){/if}
                            </span>
                            <Hint label="Close compare">
                              {#snippet child({ props })}
                                <Button
                                  class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                                  variant="ghost"
                                  size="icon-xs"
                                  {...props}
                                  type="button"
                                  aria-label="Close compare"
                                  onclick={() => (compareKey = null)}
                                >
                                  <Icon icon={iconClose} size={16} />
                                </Button>
                              {/snippet}
                            </Hint>
                          </div>
                          {#if compareLoading}
                            <p class="rb-compare-state mb-0 mt-1 text-ui-meta text-muted-foreground">Comparing…</p>
                          {:else if compareFiles !== null && compareFiles.length === 0}
                            <p class="rb-compare-state mb-0 mt-1 text-ui-meta text-muted-foreground">No differences.</p>
                          {:else if compareFiles}
                            <div class="rb-compare-diff mt-1 max-h-72 overflow-auto">
                              <DiffViewer files={compareFiles} sources={compareSources} />
                            </div>
                          {/if}
                        </li>
                      {/if}
                    {/each}
                    {#if rbPage.hidden > 0}
                      <li class="rb-row show-more flex min-w-0 items-center px-1 py-0.5">
                        <Button
                          class="h-auto px-2 py-0.5 text-ui-meta text-muted-foreground hover:text-foreground"
                          variant="ghost"
                          size="sm"
                          type="button"
                          onclick={() =>
                            (showAllRemoteBranches = {
                              ...showAllRemoteBranches,
                              [remote.name]: true,
                            })}
                        >
                          Show all {rbPage.total} {remote.name} branches
                        </Button>
                      </li>
                    {/if}
                  </ul>
                {/if}
              </div>
            {/if}
            <div class="card-actions mt-1.5 flex flex-col">
              <div class="action-row grid grid-cols-[auto_1fr] items-center gap-2.5 py-1">
                <span class="action-label min-w-11 text-ui-micro font-semibold uppercase tracking-[0.04em] text-muted-foreground">Fetch</span>
                <div class="action-main flex min-w-0 flex-wrap items-center gap-1.5">
                  <Button
                    class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground aria-pressed:bg-accent aria-pressed:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                    variant="ghost"
                    size="icon-xs"
                    type="button"
                    aria-label={expandedRemote === remote.name ? `Hide branches for ${remote.name}` : `Show branches for ${remote.name}`}
                    aria-pressed={expandedRemote === remote.name}
                    title={expandedRemote === remote.name ? "Hide remote branches" : "Show remote branches"}
                    disabled={netBusy}
                    onclick={() => onToggleRemoteBranches(remote)}
                  >
                    <Icon icon={iconBranches} size={16} />
                  </Button>
                  <Button
                    class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                    variant="ghost"
                    size="icon-xs"
                    type="button"
                    aria-label={`Fetch from ${remote.name}`}
                    title="Fetch from this remote"
                    disabled={netBusy}
                    onclick={() => onFetch(remote)}
                  >
                    <Icon icon={iconFetch} size={16} />
                  </Button>
                </div>
              </div>

              <div class="action-row grid grid-cols-[auto_1fr] items-center gap-2.5 border-t border-border py-1">
                <span class="action-label min-w-11 text-ui-micro font-semibold uppercase tracking-[0.04em] text-muted-foreground">Pull</span>
                <div class="action-main flex min-w-0 flex-wrap items-center gap-1.5">
                  <Select.Root
                    type="single"
                    value={branchPick[remote.name] ?? branchNames[0] ?? ""}
                    onValueChange={(value) => (branchPick[remote.name] = value)}
                  >
                    <Select.Trigger
                      class="max-w-36 h-6 rounded bg-background dark:bg-background px-2 py-0 text-ui-meta text-foreground gap-1"
                      aria-label={`Branch for pull and push on ${remote.name}`}
                    >
                      <Select.Value />
                    </Select.Trigger>
                    <Select.Content>
                      {#each branchNames as name (name)}
                        <Select.Item
                          value={name}
                          label={`${name}${name === currentBranch ? " (current)" : ""}`}
                          class="text-ui-meta"
                        />
                      {/each}
                    </Select.Content>
                  </Select.Root>
                  <Button
                    class="relative text-muted-foreground after:absolute after:-inset-1 after:content-[''] hover:bg-accent hover:text-accent-foreground [&_svg:not([class*='size-'])]:size-4"
                    variant="ghost"
                    size="icon-xs"
                    type="button"
                    aria-label={`Pull ${branchFor(remote) ?? ""} from ${remote.name}`}
                    title="Pull the selected branch from this remote"
                    disabled={netBusy || !branchFor(remote)}
                    onclick={() => onPull(remote)}
                  >
                    <Icon icon={iconPull} size={16} />
                  </Button>
                </div>
              </div>

              <div class="action-row grid grid-cols-[auto_1fr] items-center gap-2.5 border-t border-border py-1">
                <span class="action-label min-w-11 text-ui-micro font-semibold uppercase tracking-[0.04em] text-muted-foreground">Push</span>
                <div class="action-main flex min-w-0 flex-wrap items-center gap-1.5">
                  <Button
                    class="relative after:absolute after:-inset-1 after:content-[''] [&_svg:not([class*='size-'])]:size-4"
                    variant="default"
                    size="icon-xs"
                    type="button"
                    aria-label={`Push ${branchFor(remote) ?? ""} to ${remote.name}`}
                    title="Push the selected branch to this remote"
                    disabled={netBusy || !branchFor(remote)}
                    onclick={() => onPush(remote)}
                  >
                    <Icon icon={iconPush} size={16} />
                  </Button>
                </div>
              </div>

              <details class="adv mt-1 text-ui-meta">
                <summary class="cursor-pointer select-none py-0.5 text-muted-foreground hover:text-foreground focus-visible:outline-2 focus-visible:outline-ring focus-visible:outline-offset-1">Advanced options</summary>
                <div class="adv-opts flex flex-col gap-1 pb-1.5 pt-1">
                  <Hint label="Fetch: delete remote-tracking branches that vanished upstream">
                    {#snippet child({ props })}
                      <label
                        class="inline-flex cursor-pointer select-none items-center gap-1.5 whitespace-nowrap text-sm"
                        {...props}
                      >
                        <Switch bind:checked={prune} />
                        <span class="text-muted-foreground text-xs">prune on fetch</span>
                      </label>
                    {/snippet}
                  </Hint>
                  <Hint label="Pull: refuse when the merge would not be a fast-forward">
                    {#snippet child({ props })}
                      <label
                        class="inline-flex cursor-pointer select-none items-center gap-1.5 whitespace-nowrap text-sm"
                        {...props}
                      >
                        <Switch
                          checked={ffOnly}
                          onCheckedChange={(checked) => {
                            ffOnly = checked === true;
                            if (ffOnly) rebase = false;
                          }}
                        />
                        <span class="text-muted-foreground text-xs">ff-only on pull</span>
                      </label>
                    {/snippet}
                  </Hint>
                  <Hint label="Pull: rebase local commits on top of the fetched branch">
                    {#snippet child({ props })}
                      <label
                        class="inline-flex cursor-pointer select-none items-center gap-1.5 whitespace-nowrap text-sm"
                        {...props}
                      >
                        <Switch
                          checked={rebase}
                          onCheckedChange={(checked) => {
                            rebase = checked === true;
                            if (rebase) ffOnly = false;
                          }}
                        />
                        <span class="text-muted-foreground text-xs">rebase on pull</span>
                      </label>
                    {/snippet}
                  </Hint>
                  <Hint label="Push: force-with-lease — overwrite the remote branch only if it still matches the last fetch (refused when stale; fetch first)">
                    {#snippet child({ props })}
                      <label
                        class="inline-flex cursor-pointer select-none items-center gap-1.5 whitespace-nowrap text-sm"
                        {...props}
                      >
                        <Switch
                          checked={forceWithLease}
                          onCheckedChange={(checked) => {
                            forceWithLease = checked === true;
                            if (forceWithLease) forcePlain = false;
                          }}
                        />
                        <span class="text-muted-foreground text-xs">force-with-lease on push</span>
                      </label>
                    {/snippet}
                  </Hint>
                  <Hint label="Push: plain force — overwrite the remote branch unconditionally, no lease check (unsafe: can clobber unseen remote commits)">
                    {#snippet child({ props })}
                      <label
                        class="inline-flex cursor-pointer select-none items-center gap-1.5 whitespace-nowrap text-sm"
                        {...props}
                      >
                        <Switch
                          checked={forcePlain}
                          onCheckedChange={(checked) => {
                            forcePlain = checked === true;
                            if (forcePlain) forceWithLease = false;
                          }}
                        />
                        <span class="text-muted-foreground text-xs">plain force on push</span>
                      </label>
                    {/snippet}
                  </Hint>
                  <Hint label="Push: set this branch's upstream to this remote">
                    {#snippet child({ props })}
                      <label
                        class="inline-flex cursor-pointer select-none items-center gap-1.5 whitespace-nowrap text-sm"
                        {...props}
                      >
                        <Switch bind:checked={setUpstream} />
                        <span class="text-muted-foreground text-xs">set-upstream on push</span>
                      </label>
                    {/snippet}
                  </Hint>
                  <Hint label="Push: all refs go as one atomic transaction — the remote accepts everything or rejects every ref (--atomic)">
                    {#snippet child({ props })}
                      <label
                        class="inline-flex cursor-pointer select-none items-center gap-1.5 whitespace-nowrap text-sm"
                        {...props}
                      >
                        <Switch bind:checked={atomic} />
                        <span class="text-muted-foreground text-xs">atomic on push</span>
                      </label>
                    {/snippet}
                  </Hint>
                  <!-- Advanced fetch: depth + unshallow share one row (there
                       was no depth control before). -->
                  <div class="adv-fetch flex flex-wrap items-center gap-1.5">
                    <Hint label="Fetch depth: shallow-fetch the newest N commits (empty = unlimited)">
                      {#snippet child({ props })}
                        <label
                          class="inline-flex items-center gap-1.5 whitespace-nowrap text-sm"
                          {...props}
                        >
                          <span class="text-muted-foreground text-xs">depth</span>
                          <Input
                            class="h-auto w-16 rounded bg-background px-1.5 py-0.5 text-xs tabular-nums"
                            type="number"
                            min="1"
                            placeholder="∞"
                            aria-label="Fetch depth (empty for unlimited)"
                            bind:value={fetchDepthText}
                          />
                        </label>
                      {/snippet}
                    </Hint>
                    {#if isShallow}
                      <Hint label={`Fetch the FULL history back into this shallow clone (--unshallow, ${remote.name})`}>
                        {#snippet child({ props })}
                          <Button
                            {...props}
                            class="h-auto rounded-full px-2.5 py-0.5 text-ui-meta"
                            variant="outline"
                            type="button"
                            disabled={netBusy}
                            onclick={() => onFetch(remote, true)}
                          >
                            Unshallow
                          </Button>
                        {/snippet}
                      </Hint>
                    {/if}
                  </div>
                </div>
              </details>
            </div>
          {/if}
        </li>
      {/each}
    </ul>
  {/if}

  <form
    class="add flex flex-none flex-wrap items-center gap-1.5 border-t border-border px-2 py-1.5"
    aria-label="Add remote"
    onsubmit={(e) => {
      e.preventDefault();
      void onAdd();
    }}
  >
    <Input
      class="name h-auto w-32 shrink-0 rounded bg-background dark:bg-background px-2 py-0.5 text-xs md:text-xs text-foreground"
      type="text"
      placeholder="name"
      aria-label="New remote name"
      bind:ref={addNameEl}
      bind:value={addName}
    />
    <Input
      class="url-input h-auto min-w-40 flex-1 rounded bg-background dark:bg-background px-2 py-0.5 font-mono text-xs md:text-xs text-foreground"
      type="text"
      placeholder="https://host/repo.git"
      aria-label="New remote URL"
      bind:value={addUrl}
    />
    <Button
      variant="default"
      size="icon-sm"
      type="submit"
      aria-label="Add remote"
      title="Add a new remote"
      disabled={!addName.trim() || !addUrl.trim() || configBusy}
    >
      <Icon icon={iconAdd} size={16} />
    </Button>
  </form>
</aside>

<ConfirmDialog
  bind:open={
    () => removeCandidate !== null,
    (v) => {
      if (!v) removeCandidate = null;
    }
  }
  title={removeCandidate ? `Remove remote ${removeCandidate.name}?` : ""}
  message="Tracking branches that follow this remote go with it."
  confirmLabel="Remove remote"
  danger
  onConfirm={() => void onRemoveConfirmed()}
/>

<!-- Remote branch delete (expanded remote rows). -->
<ConfirmDialog
  bind:open={
    () => deleteCandidate !== null,
    (v) => {
      if (!v) deleteCandidate = null;
    }
  }
  title={deleteCandidate
    ? `Delete remote branch ${deleteCandidate.remote}/${deleteCandidate.name}?`
    : ""}
  message="The branch is deleted on the remote; local clones update on their next fetch."
  confirmLabel="Delete remote branch"
  danger
  onConfirm={() => void onDeleteRemoteBranchConfirmed()}
/>

<!-- Plain-force push confirmation (task 0.12): the unsafe escape hatch
     always asks first; force-with-lease needs no confirmation. -->
<ConfirmDialog
  bind:open={
    () => plainForcePush !== null,
    (v) => {
      if (!v) plainForcePush = null;
    }
  }
  title={plainForcePush ? `Plain-force push to ${plainForcePush.remote.name}?` : ""}
  message="This overwrites the remote branch unconditionally — unseen remote commits are lost. Prefer force-with-lease unless you are sure."
  confirmLabel="Force push"
  danger
  onConfirm={onPlainForcePushConfirmed}
/>
