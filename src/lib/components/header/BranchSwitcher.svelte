<script lang="ts">
  import { isLocalOnly } from "$lib/stores/refs.svelte";
  /**
   * Header branch switcher — the repo header's read-only branch chip turned
   * into a searchable branch popover (VS Code style).
   *
   * The trigger keeps the `branch-chip` look (RepoView header rhythm + the
   * e2e-visible class) and adds a chevron; clicking it opens a portaled
   * panel (the `floating` action, anchored to the trigger) with:
   * - a search input that filters both sections and doubles as the
   *   create-branch field: a non-empty query that is not an exact existing
   *   local branch shows a `+ Create branch "…"` row (Enter with nothing
   *   highlighted runs it too);
   * - "Local branches" rows in BranchPanel's visual language (HEAD dot,
   *   mono name, short sha, upstream ↑n ↓n, "gone" badge). Click/Enter
   *   switches through the shared {@link branchOpsController}; the ⋮ menu
   *   and right-click offer Switch / Push / Push and set upstream / Rename
   *   (PromptDialog, old name preselected) / Copy / Delete;
   * - "Remote branches" rows — ALL of them, so nothing a user is looking
   *   for is hidden: rows a local branch already tracks carry a subtle
   *   "tracked by <local>" affordance and activate as a plain switch to
   *   that local branch, the rest check out through the controller's
   *   dirty-gated requestCheckoutRemote; the menu offers Checkout (or
   *   Switch to <local>) / Copy / Delete remote branch (local
   *   ConfirmDialog → `push --delete`, mirroring RemotePanel's flow and
   *   toast texts);
   * - a footer with Fetch (same shared verb + toasts as RepoQuickActions),
   *   Refresh (reload both lists), and "Manage branches" (focus-panel
   *   event → the Branches panel tab).
   *
   * Every branch mutation goes through the shared per-repo
   * {@link branchOpsController}; its dialogs (dirty-worktree choice,
   * merged-delete confirm, unmerged-delete preview) render via the shared
   * BranchActionDialogs HERE — outside the popover — so closing the
   * popover right after an action fires never orphans an open dialog
   * (rename uses this component's own PromptDialog, and the remote delete
   * its own ConfirmDialog). While `controller.busy`, the row list ignores
   * pointer events (dialogs stay operable).
   *
   * Keyboard: the search input is a combobox driving the listbox via
   * `aria-activedescendant` (↑/↓/Home/End/Enter/Esc, like the command
   * palette); rows highlight on hover. Outside clicks and Escape close the
   * popover and return focus to the trigger.
   */
  import type {
    BranchInfo,
    RepoStatus,
    RemoteBranchInfo,
  } from "$lib/ipc/types";
  import { branches, remoteBranches } from "$lib/ipc/client";
  import { branchOpsController, remoteBranchDelete } from "$lib/git/branchOps.svelte";
  import {
    fetchDefaultRemote,
    syncSkipMessage,
    syncSuccessMessage,
  } from "$lib/git/sync";
  import { copyText } from "$lib/clipboard";
  import { syncRecovery } from "$lib/recovery/sync";
  import { toast } from "$lib/toast";
  import { ai } from "$lib/ai/ai.svelte";
  import AiFeatureButton from "$lib/components/ai/AiFeatureButton.svelte";
  import { emitUiEvent, onUiEvent } from "$lib/palette/events";
  import {
    showMenuAt,
    showMenuAtElement,
    type MenuEntry,
  } from "$lib/components/menu/contextMenuStore.svelte";
  import { floating } from "$lib/components/overlay/floating";
  import BranchActionDialogs from "$lib/components/header/BranchActionDialogs.svelte";
  import ConfirmDialog from "$lib/components/safety/ConfirmDialog.svelte";
  import PromptDialog from "$lib/components/safety/PromptDialog.svelte";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import { describeError } from "$lib/errors";

  let {
    repoId,
    status,
    onMutated = undefined,
  }: {
    repoId: string;
    /** Latest status snapshot; `null` while the first fetch is in flight. */
    status: RepoStatus | null;
    /** Called after a mutation (RepoView refreshes the repo status). */
    onMutated?: () => void;
  } = $props();

  const iconBranch = $derived(appIcon("account-tree")!);
  const iconChevronDown = $derived(appIcon("chevron-down")!);
  const iconSearch = $derived(appIcon("search")!);
  const iconClose = $derived(appIcon("close")!);
  const iconAdd = $derived(appIcon("add")!);
  const iconMore = $derived(appIcon("more-vert")!);
  const iconFetch = $derived(appIcon("cloud-download")!);
  const iconRefresh = $derived(appIcon("refresh")!);

  /** One activatable row in the flat keyboard order. */
  type Row =
    | { kind: "create"; name: string }
    | { kind: "local"; branch: BranchInfo }
    | { kind: "remote"; rb: RemoteBranchInfo };

  let open = $state(false);
  let query = $state("");
  let activeIndex = $state(0);
  let localList = $state<BranchInfo[]>([]);
  let remoteList = $state<RemoteBranchInfo[]>([]);
  let loading = $state(false);
  let error = $state<string | null>(null);
  let fetchBusy = $state(false);

  let triggerEl = $state<HTMLButtonElement | null>(null);
  let inputEl = $state<HTMLInputElement | null>(null);
  let popoverEl = $state<HTMLElement | null>(null);

  /** Row-menu-driven rename (PromptDialog keyed on the branch's old name). */
  let renaming = $state<{ old: string } | null>(null);
  // PromptDialog submits close() (which runs the functional bind's setter,
  // nulling `renaming`) BEFORE onSubmit fires, so the old name is captured
  // here at menu time instead of read from `renaming` afterwards.
  let renameOld = $state("");
  /** Remote-deletion confirm state (branch to `push --delete`). */
  let remoteDelete = $state<RemoteBranchInfo | null>(null);

  // One controller per repository, recreated when the repoId prop changes:
  // RepoView is mounted un-keyed in App.svelte, so switching repo tabs
  // changes `repoId` while this instance stays alive — a controller pinned
  // to the first id would send mutations to the previous repository. The
  // $derived recreation (BranchPanel's model) also drops any dialog state
  // left open by the old repo. `setReload` wires list refreshes: after
  // every completed mutation the controller re-runs `reload` here and
  // fires the owner's `onMutated` (RepoView status refresh) itself.
  const controller = $derived(branchOpsController(repoId, onMutated));

  $effect(() => {
    controller.setReload(reload);
  });

  /** Chip label — same semantics as RepoView's former `branchLabel`. */
  const chipLabel = $derived.by(() => {
    if (status?.branch) return status.branch;
    if (status?.detached && status.head) {
      return `detached @ ${status.head.slice(0, 7)}`;
    }
    return status?.detached ? "detached" : "unknown";
  });

  const q = $derived(query.trim().toLowerCase());

  const visibleLocal = $derived(
    q === ""
      ? localList
      : localList.filter((b) => b.name.toLowerCase().includes(q)),
  );

  /**
   * Remote branches — every one of them (nothing hidden): rows a local
   * branch already tracks are marked with a "tracked by" affordance and
   * activate as a switch to that local branch instead of a checkout.
   */
  const visibleRemote = $derived.by(() => {
    if (q === "") return remoteList;
    return remoteList.filter((rb) =>
      `${rb.remote}/${rb.name}`.toLowerCase().includes(q),
    );
  });

  /** A non-empty query that isn't an exact local branch offers creation. */
  const showCreate = $derived(
    query.trim() !== "" && !localList.some((b) => b.name === query.trim()),
  );

  /** Flat activation order: create row, locals, remotes. */
  const rows = $derived.by<Row[]>(() => {
    const out: Row[] = [];
    if (showCreate) out.push({ kind: "create", name: query.trim() });
    for (const branch of visibleLocal) out.push({ kind: "local", branch });
    for (const rb of visibleRemote) out.push({ kind: "remote", rb });
    return out;
  });

  // Keep the highlighted option inside the (possibly filtered) list.
  $effect(() => {
    if (activeIndex >= rows.length) {
      activeIndex = Math.max(0, rows.length - 1);
    }
  });

  // Autofocus the search input on open (the floating action has no
  // data-autofocus support — that convention belongs to DialogShell).
  $effect(() => {
    if (open) inputEl?.focus();
  });

  // The controller reads the list for HEAD context (delete previews name
  // the merge base); feed it after every load.
  $effect(() => {
    controller.setList(localList);
  });

  // Repo-tab switch (un-keyed RepoView, prop-only change): drop the
  // previous repository's lists immediately so the chip's popover never
  // renders — or acts on — another repo's branches, and refetch when the
  // switch happened while the popover was open. The effect also depends on
  // `open` (it must fire for switches-while-open), so the guard keeps
  // plain open/close toggles from wiping freshly loaded lists.
  let listedRepo: string | null = null;
  $effect(() => {
    if (repoId === listedRepo) return;
    listedRepo = repoId;
    localList = [];
    remoteList = [];
    error = null;
    if (open) void reload();
  });

  /** Loads both branch lists in parallel (open + after mutations). */
  async function reload(): Promise<void> {
    const forRepo = repoId;
    loading = true;
    error = null;
    try {
      const [local, remote] = await Promise.all([
        branches(repoId),
        remoteBranches(repoId),
      ]);
      // A repo-tab switch while the requests were in flight: the response
      // belongs to the previous repository — discard it (the reset effect
      // has already cleared the lists and started a fresh load).
      if (repoId !== forRepo) return;
      localList = local;
      remoteList = remote;
    } catch (err) {
      if (repoId !== forRepo) return;
      error = describeError(err);
    } finally {
      if (repoId === forRepo) loading = false;
    }
  }

  function openPopover(): void {
    query = "";
    activeIndex = 0;
    error = null;
    open = true;
    // Refresh on EVERY open: branches move outside this component too
    // (BranchPanel, the terminal, autofetch), and the chip's status prop
    // alone doesn't keep the HEAD dot / upstream / sha columns honest.
    // The controller additionally refreshes after its own mutations.
    void reload();
  }

  /** Closes, clears the transient query, and restores trigger focus. */
  function close(): void {
    query = "";
    activeIndex = 0;
    open = false;
    triggerEl?.focus();
  }

  function toggle(): void {
    if (open) close();
    else openPopover();
  }

  // The panel is portaled to <body>, so outside-click detection lives on
  // document; presses on the trigger or inside the panel are ignored.
  $effect(() => {
    if (!open) return;
    const onPointerDown = (event: PointerEvent): void => {
      const target = event.target as Node | null;
      if (popoverEl?.contains(target) || triggerEl?.contains(target)) return;
      close();
    };
    document.addEventListener("pointerdown", onPointerDown);
    return () => document.removeEventListener("pointerdown", onPointerDown);
  });

  // Palette commands / other surfaces ride the typed event bus; events for
  // other repositories are ignored. mode "create" opens the same way — the
  // search input doubles as the create field and is focused on open.
  $effect(() => {
    return onUiEvent("branch-switcher-open", ({ repoId: target }) => {
      if (target !== undefined && target !== repoId) return;
      openPopover();
    });
  });

  function rowKey(row: Row): string {
    switch (row.kind) {
      case "create":
        return `create:${row.name}`;
      case "local":
        return row.branch.name;
      case "remote":
        return `${row.rb.remote}/${row.rb.name}`;
    }
  }

  /** VS Code create row (query isn't an existing local branch). */
  async function createFromQuery(): Promise<void> {
    const name = query.trim();
    if (name === "" || !showCreate) return;
    const ok = await controller.create(name);
    // On success the controller already reloaded the list (setReload) and
    // notified the repo view; only the popover remains to close.
    if (ok) close();
  }

  /**
   * Row activation: the controller's dialogs (dirty-worktree choice, delete
   * confirm/preview) are rendered by this component via
   * BranchActionDialogs, so closing the popover immediately never orphans
   * an open dialog.
   */
  function switchTo(name: string): void {
    void controller.requestSwitch(name);
    close();
  }

  async function checkoutRemote(rb: RemoteBranchInfo): Promise<void> {
    close();
    // requestCheckoutRemote gates on a dirty worktree (the same stash /
    // force choice as a local switch); the controller toasts + reloads
    // (setReload) + notifies onMutated.
    await controller.requestCheckoutRemote(rb.remote, rb.name);
  }

  /** `push --delete` on the remote branch (shared helper + texts). */
  async function deleteRemoteBranch(): Promise<void> {
    const rb = remoteDelete;
    remoteDelete = null;
    if (!rb) return;
    if (await remoteBranchDelete(repoId, rb.remote, rb.name)) {
      // Not routed through the controller (it is a push --delete), so
      // refresh the lists and the repo status here.
      void reload();
      onMutated?.();
    }
  }

  function renameSubmitted(value: string): void {
    const old = renameOld;
    renaming = null;
    renameOld = "";
    if (old === "" || value === old) return;
    void controller.rename(old, value);
  }

  /** Right-click / ⋮ menu for a local row (BranchPanel's mutation set). */
  function localEntries(branch: BranchInfo): MenuEntry[] {
    const entries: MenuEntry[] = [
      {
        id: "switch",
        label: "Switch",
        disabled: branch.is_head,
        run: () => switchTo(branch.name),
      },
      {
        id: "push",
        label: "Push",
        run: () => void controller.push(branch, false),
      },
      {
        id: "upstream",
        label: "Push and set upstream",
        run: () => void controller.push(branch, true),
      },
      {
        id: "push-lease",
        label: "Push with lease",
        run: () => void controller.push(branch, false, true),
      },
      {
        id: "rename",
        label: "Rename…",
        run: () => {
          renameOld = branch.name;
          renaming = { old: branch.name };
        },
      },
      {
        id: "copy",
        label: "Copy branch name",
        run: () => void copyText(branch.name, "branch name"),
      },
      { separator: true },
      {
        id: "delete",
        label: "Delete…",
        danger: true,
        disabled: branch.is_head,
        run: () => void controller.requestDelete(branch),
      },
    ];
    return entries;
  }

  function localMenu(event: MouseEvent, branch: BranchInfo): void {
    showMenuAt(event, localEntries(branch));
  }

  function localMenuAnchored(anchor: Element, branch: BranchInfo): void {
    showMenuAtElement(anchor, localEntries(branch), { align: "end" });
  }

  /** Right-click / ⋮ menu for a remote row (checkout first, delete last). */
  function remoteEntries(rb: RemoteBranchInfo): MenuEntry[] {
    const tracked = rb.tracked_by;
    const entries: MenuEntry[] = [
      // Tracked remotes switch to their local branch (a fresh checkout
      // would refuse: the branch already exists); untracked ones check out.
      tracked
        ? {
            id: "switch",
            label: `Switch to ${tracked}`,
            run: () => switchTo(tracked),
          }
        : { id: "checkout", label: "Checkout", run: () => void checkoutRemote(rb) },
      {
        id: "copy",
        label: "Copy name",
        run: () =>
          void copyText(`${rb.remote}/${rb.name}`, "branch name"),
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

  function remoteMenu(event: MouseEvent, rb: RemoteBranchInfo): void {
    showMenuAt(event, remoteEntries(rb));
  }

  function remoteMenuAnchored(anchor: Element, rb: RemoteBranchInfo): void {
    showMenuAtElement(anchor, remoteEntries(rb), { align: "end" });
  }

  /** Footer Fetch: same shared verb + toast texts as RepoQuickActions. */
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
      // New remote branches may have appeared.
      void reload();
    } catch (err) {
      toast(
        `Fetch failed: ${describeError(err)}`,
        { kind: "error" },
      );
    } finally {
      fetchBusy = false;
    }
  }

  function manageBranches(): void {
    close();
    emitUiEvent("focus-panel", { panel: "branches", repoId });
  }

  function activate(row: Row): void {
    if (row.kind === "create") void createFromQuery();
    else if (row.kind === "local") switchTo(row.branch.name);
    // A remote branch that a local branch tracks activates as a plain
    // switch to that local (a fresh checkout would refuse: it exists).
    else if (row.rb.tracked_by) switchTo(row.rb.tracked_by);
    else void checkoutRemote(row.rb);
  }

  /** Combobox keyboard: ↑/↓/Home/End move, Enter activates, Esc closes. */
  function onInputKeydown(event: KeyboardEvent): void {
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      if (rows.length === 0) return;
      const delta = event.key === "ArrowDown" ? 1 : -1;
      activeIndex = Math.min(
        rows.length - 1,
        Math.max(0, activeIndex + delta),
      );
    } else if (event.key === "Home") {
      event.preventDefault();
      activeIndex = 0;
    } else if (event.key === "End") {
      event.preventDefault();
      activeIndex = Math.max(0, rows.length - 1);
    } else if (event.key === "Enter") {
      event.preventDefault();
      const row = rows[activeIndex];
      if (row) activate(row);
    } else if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      close();
    }
  }
</script>

<Hint label={`Switch branch — ${chipLabel}`}>
  {#snippet child({ props })}
    <!-- Workstream D §8.6 dedup: the status bar owns the branch-name text
         ("never show the same state twice"); the header switcher stays an
         icon trigger — the current branch rides the tooltip + aria-label. -->
    <Button
      bind:ref={triggerEl}
      class="branch-chip h-auto min-w-0 flex-none gap-1 rounded-full px-2 py-px focus-visible:outline-2 focus-visible:outline-primary focus-visible:outline-offset-1 hover:brightness-[1.08] [&_svg]:flex-none"
      variant="secondary"
      type="button"
      {...props}
      aria-label={`Switch branch — ${chipLabel}`}
      aria-haspopup="dialog"
      aria-expanded={open}
      onclick={toggle}
    >
      <Icon icon={iconBranch} size={12} />
      <Icon icon={iconChevronDown} size={10} />
    </Button>
  {/snippet}
</Hint>

{#if open}
  <div
    bind:this={popoverEl}
    class="popover fixed z-60 flex max-h-[min(32rem,calc(100vh-1.5rem))] w-[22rem] max-w-[calc(100vw-1rem)] flex-col overflow-hidden rounded-lg border border-border bg-popover text-ui-base text-popover-foreground shadow-md"
    role="dialog"
    aria-label="Branch switcher"
    use:floating={{ anchor: triggerEl ?? undefined, gap: 6 }}
  >
    <div
      class="search-row flex flex-none items-center gap-ui-4 border-b border-border px-3 py-[0.55rem] text-muted-foreground"
    >
      <Icon icon={iconSearch} size={14} />
      <Input
        class="search h-auto min-w-0 flex-1 rounded-none border-0 bg-transparent px-0 text-sm shadow-none focus-visible:border-0 focus-visible:ring-0"
        type="text"
        role="combobox"
        aria-expanded="true"
        aria-controls="branch-switcher-list"
        aria-activedescendant={rows.length > 0
          ? `branch-opt-${activeIndex}`
          : undefined}
        aria-autocomplete="list"
        aria-label="Search or create branch"
        placeholder="Search or create branch"
        bind:ref={inputEl}
        bind:value={query}
        onkeydown={onInputKeydown}
      />
      {#if query !== ""}
        <Hint label="Clear search">
          {#snippet child({ props })}
            <Button
              class="clear size-5 flex-none rounded-full"
              variant="ghost"
              size="icon-xs"
              type="button"
              {...props}
              onclick={() => {
                query = "";
                inputEl?.focus();
              }}
            >
              <Icon icon={iconClose} size={12} />
            </Button>
          {/snippet}
        </Hint>
      {:else if ai.isEnabled() && ai.isFeatureEnabled("branch-name")}
        <!-- M13: the long-orphaned branch-name feature gets its home —
             AI reads the branch's recent work and suggests a kebab-case
             name (first use shows the shared opt-in confirm). The answer
             fills the query, which doubles as the create field. -->
        <AiFeatureButton
          {repoId}
          kind="branch-name"
          icon
          gateVisibility={false}
          label="Suggest branch name"
          title="Suggest a branch name with AI"
          confirmText={"Describe the branch to {backend} for a name suggestion?"}
          errorPrefix="AI branch name failed"
          run={(opts) => ai.run("branch-name", { repoId }, undefined, opts)}
          onResult={(outcome) => {
            if (outcome.branchName !== undefined && outcome.branchName !== "") {
              query = outcome.branchName;
              inputEl?.focus();
            }
          }}
        />
      {/if}
    </div>

    <ul
      id="branch-switcher-list"
      class="rows m-0 min-h-0 flex-1 list-none overflow-y-auto px-0 pb-ui-4 pt-1 [&.busy]:pointer-events-none [&.busy_.row]:opacity-55"
      class:busy={controller.busy}
      role="listbox"
      aria-label="Branches"
    >
      {#if error}
        <li class="state error p-3 text-ui-base text-destructive" role="alert">
          {error} — use Refresh to retry.
        </li>
      {:else if loading && localList.length === 0 && remoteList.length === 0}
        <li class="state p-3 text-ui-base text-muted-foreground" role="status">
          Loading branches…
        </li>
      {:else}
        {#each rows as row, i (rowKey(row))}
          {#if row.kind === "local" && rows[i - 1]?.kind !== "local"}
            <li
              class="section select-none px-3 pb-ui-2 pt-2 text-ui-micro font-bold uppercase tracking-[0.08em] text-primary-ink"
              role="presentation"
            >
              Local branches
            </li>
          {:else if row.kind === "remote" && rows[i - 1]?.kind !== "remote"}
            <li
              class="section select-none px-3 pb-ui-2 pt-2 text-ui-micro font-bold uppercase tracking-[0.08em] text-primary-ink"
              role="presentation"
            >
              Remote branches
            </li>
          {/if}
          {#if row.kind === "create"}
            {@const isActive = i === activeIndex}
            <li
              id={`branch-opt-${i}`}
              class="row create-row mx-1 flex min-w-0 cursor-pointer flex-wrap items-center gap-ui-375 rounded-sm px-ui-4 py-1 {isActive
                ? 'bg-accent text-accent-foreground'
                : 'text-primary-ink hover:bg-accent hover:text-accent-foreground'}"
              class:active={isActive}
              role="option"
              aria-selected={isActive}
              onclick={() => activate(row)}
              onkeydown={(event) => {
                if (event.key === "Enter") {
                  event.preventDefault();
                  activate(row);
                }
              }}
              onmouseenter={() => (activeIndex = i)}
            >
              <span class="marker w-3.5 flex-none text-center text-current"></span>
              <span class="create-icon inline-flex flex-none items-center">
                <Icon icon={iconAdd} size={14} />
              </span>
              <span
                class="bname min-w-0 flex-1 overflow-hidden text-ellipsis whitespace-nowrap font-mono text-xs font-medium text-current"
                >Create branch "{row.name}"</span
              >
            </li>
          {:else if row.kind === "local"}
            {@const isActive = i === activeIndex}
            {@const isHead = row.branch.is_head}
            {@const onAccentOrSecondary = isActive || isHead}
            <li
              id={`branch-opt-${i}`}
              class="row mx-1 flex min-w-0 cursor-pointer flex-col gap-0.5 rounded-sm px-ui-4 py-1 {isActive
                ? 'bg-accent text-accent-foreground'
                : isHead
                  ? 'bg-secondary text-secondary-foreground'
                  : 'text-popover-foreground hover:bg-accent hover:text-accent-foreground'}"
              class:head={isHead}
              class:active={isActive}
              role="option"
              aria-selected={isActive}
              onclick={() => activate(row)}
              onkeydown={(event) => {
                if (event.key === "Enter") {
                  event.preventDefault();
                  activate(row);
                }
              }}
              onmouseenter={() => (activeIndex = i)}
              oncontextmenu={(event) => localMenu(event, row.branch)}
            >
              <div class="row-main flex min-w-0 items-center gap-ui-375">
              <Hint label={isHead ? "Current branch" : ""}>
                {#snippet child({ props })}
                  <span
                    class="marker w-3.5 flex-none text-center {onAccentOrSecondary ? 'text-current' : 'text-primary-ink'}"
                    {...props}
                  >
                    {isHead ? "●" : ""}
                  </span>
                {/snippet}
              </Hint>
              <Hint label={row.branch.name}>
                {#snippet child({ props })}
                  <span
                    class="bname min-w-0 flex-1 overflow-hidden text-ellipsis whitespace-nowrap font-mono text-xs font-semibold text-current"
                    {...props}
                  >
                    {row.branch.name}
                  </span>
                {/snippet}
              </Hint>
              <span
                class="sha flex-none font-mono text-ui-micro {onAccentOrSecondary
                  ? 'text-current opacity-80'
                  : 'text-muted-foreground'}"
              >
                {row.branch.sha.slice(0, 7)}
              </span>
              <span class="row-actions ml-auto flex flex-none items-center">
                <Hint label="Switch, push, rename, or delete this branch">
                  {#snippet child({ props })}
                    <Button
                      class="relative size-6 text-current opacity-80 hover:bg-current/10 hover:text-current hover:opacity-100 after:absolute after:-inset-1 after:content-['']"
                      variant="ghost"
                      size="icon-xs"
                      type="button"
                      {...props}
                      aria-label={`More actions for ${row.branch.name}`}
                      aria-haspopup="menu"
                      onclick={(event) => {
                        event.stopPropagation();
                        localMenuAnchored(event.currentTarget as Element, row.branch);
                      }}
                    >
                      <Icon icon={iconMore} size={16} />
                    </Button>
                  {/snippet}
                </Hint>
              </span>
              </div>
              {#if row.branch.upstream}
                <div class="row-sub flex min-w-0 items-center gap-ui-375 pl-5">
                  <Hint label={row.branch.upstream}>
                    {#snippet child({ props })}
                      <span
                        class="upstream min-w-0 flex-1 overflow-hidden text-ellipsis whitespace-nowrap font-mono text-ui-micro {onAccentOrSecondary
                          ? 'text-current opacity-80'
                          : 'text-muted-foreground'}"
                        {...props}
                      >
                        {row.branch.upstream}
                      </span>
                    {/snippet}
                  </Hint>
                  {#if row.branch.ahead > 0 || row.branch.behind > 0}
                    <span class="ab flex-none font-mono text-ui-micro tabular-nums {onAccentOrSecondary ? 'text-current' : 'text-primary-ink'}">↑{row.branch.ahead} ↓{row.branch.behind}</span>
                  {/if}
                  {#if row.branch.gone}
                    <span class="gone flex-none rounded-full border border-destructive bg-popover px-ui-35 text-ui-micro text-destructive">gone</span>
                  {/if}
                </div>
              {/if}
            </li>
          {:else}
            {@const isActive = i === activeIndex}
            <li
              id={`branch-opt-${i}`}
              class="row mx-1 flex min-w-0 cursor-pointer flex-col gap-0.5 rounded-sm px-ui-4 py-1 {isActive
                ? 'bg-accent text-accent-foreground'
                : 'text-popover-foreground hover:bg-accent hover:text-accent-foreground'}"
              class:active={isActive}
              role="option"
              aria-selected={isActive}
              onclick={() => activate(row)}
              onkeydown={(event) => {
                if (event.key === "Enter") {
                  event.preventDefault();
                  activate(row);
                }
              }}
              onmouseenter={() => (activeIndex = i)}
              oncontextmenu={(event) => remoteMenu(event, row.rb)}
            >
              <div class="row-main flex min-w-0 items-center gap-ui-375">
              <span class="marker w-3.5 flex-none text-center text-current" aria-hidden="true"></span>
              <Hint label={`${row.rb.remote}/${row.rb.name}`}>
                {#snippet child({ props })}
                  <span
                    class="bname min-w-0 flex-1 overflow-hidden text-ellipsis whitespace-nowrap font-mono text-xs font-semibold text-current"
                    {...props}
                  >
                    {row.rb.remote}/{row.rb.name}
                  </span>
                {/snippet}
              </Hint>
              <span
                class="sha flex-none font-mono text-ui-micro {isActive
                  ? 'text-current opacity-80'
                  : 'text-muted-foreground'}"
              >
                {row.rb.sha.slice(0, 7)}
              </span>
              <span class="row-actions ml-auto flex flex-none items-center">
                <Hint label="Checkout or switch, copy, or delete this remote branch">
                  {#snippet child({ props })}
                    <Button
                      class="relative size-6 text-current opacity-80 hover:bg-current/10 hover:text-current hover:opacity-100 after:absolute after:-inset-1 after:content-['']"
                      variant="ghost"
                      size="icon-xs"
                      type="button"
                      {...props}
                      aria-label={`More actions for ${row.rb.remote}/${row.rb.name}`}
                      aria-haspopup="menu"
                      onclick={(event) => {
                        event.stopPropagation();
                        remoteMenuAnchored(event.currentTarget as Element, row.rb);
                      }}
                    >
                      <Icon icon={iconMore} size={16} />
                    </Button>
                  {/snippet}
                </Hint>
              </span>
              </div>
              {#if row.rb.tracked_by}
                <div class="row-sub flex min-w-0 items-center pl-5">
                  <span
                    class="tracked min-w-0 flex-1 overflow-hidden text-ellipsis whitespace-nowrap text-ui-micro {isActive
                      ? 'text-current opacity-80'
                      : 'text-muted-foreground'}"
                  >
                    tracked by {row.rb.tracked_by}
                  </span>
                </div>
              {/if}
            </li>
          {/if}
        {/each}
        {#if rows.length === 0}
          <li
            class="state p-3 text-ui-base text-muted-foreground"
            role="option"
            aria-selected="false"
            aria-disabled="true"
          >
            No branches.
          </li>
        {/if}
      {/if}
    </ul>

    <footer class="foot flex flex-none items-center gap-1 border-t border-border px-2 py-ui-35">
      <Button
        class="foot-btn h-auto gap-ui-3 rounded-full px-[0.55rem] py-1 text-ui-meta focus-visible:outline-2 focus-visible:outline-primary focus-visible:-outline-offset-2 focus-visible:ring-0"
        variant="ghost"
        size="sm"
        type="button"
        disabled={fetchBusy || isLocalOnly(repoId)}
        onclick={() => void onFetch()}
      >
        <Icon icon={iconFetch} size={14} />
        Fetch
      </Button>
      <Button
        class="foot-btn h-auto gap-ui-3 rounded-full px-[0.55rem] py-1 text-ui-meta focus-visible:outline-2 focus-visible:outline-primary focus-visible:-outline-offset-2 focus-visible:ring-0"
        variant="ghost"
        size="sm"
        type="button"
        disabled={loading}
        onclick={() => void reload()}
      >
        <Icon icon={iconRefresh} size={14} />
        {loading ? "Refreshing…" : "Refresh"}
      </Button>
      <span class="foot-spacer flex-1"></span>
      <Button
        class="foot-btn manage h-auto gap-ui-3 rounded-full px-[0.55rem] py-1 text-ui-meta text-primary-ink hover:text-primary-ink focus-visible:outline-2 focus-visible:outline-primary focus-visible:-outline-offset-2 focus-visible:ring-0"
        variant="ghost"
        size="sm"
        type="button"
        onclick={manageBranches}
      >
        Manage branches
      </Button>
    </footer>
  </div>
{/if}

<!-- The controller's dialogs live OUTSIDE the popover so they survive
     closing it (every activation closes the popover immediately);
     BranchActionDialogs is the shared rendering of the controller's
     dirty-switch choice, merged-delete confirm, and force-delete preview. -->
<BranchActionDialogs {controller} />

<!-- Rename (row menu): old name preselected. -->
<PromptDialog
  bind:open={
    () => renaming !== null,
    (v) => {
      if (!v) renaming = null;
    }
  }
  title={renaming !== null ? `Rename branch ${renameOld}` : ""}
  message="Pick a new name for the branch."
  initial={renameOld}
  confirmLabel="Rename"
  onSubmit={renameSubmitted}
/>

<!-- Remote branch delete (row menu). -->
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
  onConfirm={() => void deleteRemoteBranch()}
/>

