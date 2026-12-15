<script lang="ts">
  /**
   * Repository tab strip (M1). Bound to the global tab store — no props
   * except `openFolder` (the "+" button callback) and an optional `trailing`
   * snippet for window-level utilities (status cluster, overflow menu).
   *
   * Workstream A (§5.2): the strip renders INSIDE the title bar (TitleBar's
   * `tabs` snippet) — one 40px top row; this component owns no row chrome
   * (no border/background) anymore, only the strip content.
   *
   * Since the §4.3 shared-primitives pass this is a thin surface over
   * {@link UnifiedTabStrip}: the strip engine owns the tablist semantics,
   * roving-tabindex keyboard navigation, scroll chrome (wheel translation,
   * edge fades, reveal-active) and the "⋯" overflow menu listing tabs
   * hidden by width. Everything repo-specific stays here — the cell markup
   * (remote cloud glyph, dirty dot, ahead/behind chip), middle-click close,
   * the shared context menu, and drag-to-reorder.
   *
   * Accessibility: roving tabindex — the active tab is tab-reachable
   * (tabindex 0), the rest are programmatic (tabindex -1). Arrow/Home/End
   * keys move focus; Enter/Space activate the focused tab. Overflowed
   * (ellipsis-truncated) names announce in full: each tab's accessible name
   * is "name — root" (label-in-name compliant) and the Hint tooltip shows
   * the root on hover.
   *
   * Remote tabs (`deviceId` set) lead with a small cloud glyph — dimmed while
   * the device is offline (`remoteDevices.statusOf`, unknown ids report
   * "disconnected"). The glyph takes the device's custom color
   * (`DeviceProfile.color`) when the user set one, else the theme tint —
   * that color is how same-named repos on different devices tell apart in
   * the row. The device's name + host/IP are NOT printed in the row (they
   * crowded every tab): the tooltip, accessible name and context menu spell
   * out `<device name> (<user>@<host>:<port>) — <status>` over the `ssh://`
   * root on demand, the repo header's info popover carries the same
   * identity, and the status-bar footer names the ACTIVE repo's device
   * persistently.
   *
   * Status badges (`tabBadge.ts`, the status bar's derivation): a dirty
   * repository shows a small dot after its name (tooltip "N changed") and a
   * branch that is ahead of / behind its upstream shows a compact ↑n ↓n chip
   * (tooltip "N ahead / N behind"). Both render ONLY when non-zero — a clean,
   * in-sync tab occupies no badge space at all, so its cell hugs the name and
   * more repositories fit in the row (the price is a badge appearing later
   * widening that one tab). Counts cap at "99+" so a huge number cannot
   * widen the tab unboundedly.
   *
   * Two-row titles (§10 width pressure): the tab title stacks owner over
   * project (or wraps a bare name to two lines) inside the title bar's
   * existing 40px row, so a tab costs its widest title row — not the
   * whole `owner/repo` side to side — and many more repositories stay
   * visible without scrolling.
   *
   * Drag-to-reorder (mouse only, HTML5 dnd — the RebasePlanner idiom, no
   * libraries): the tab label is `draggable`; dragging it over another tab
   * shows an insertion bar on the side of the hovered tab label's midpoint
   * the pointer is on, and dropping there splices the strip order through
   * `reorderTab` (persisted like open/close). The handlers only act on
   * drags this strip started (dataTransfer type marker), so external file
   * drops are untouched; the dragged tab dims and dropping onto itself,
   * the strip background, or outside the window is a no-op.
   *
   * Focus order is sane: each close button follows its tab in DOM order, so
   * Tab runs tab → its close → next reachable control.
   */
  import type { Snippet } from "svelte";
  import {
    closeTab,
    reorderTab,
    setActive,
    showRecentRepos,
    SSH_SCHEME,
    tabStore,
    repoRootFor,
    type Tab,
  } from "$lib/stores/tabs.svelte";
  import { issueActivity } from "$lib/issues/activity.svelte";
  import { normalizeIssueRoot } from "$lib/issues/prefs";
  import { showMenuAt, type MenuEntry } from "$lib/components/menu/contextMenuStore.svelte";
  import {
    normalizeRemoteDeviceColor,
    remoteDeviceTitle,
    remoteDevices,
  } from "$lib/stores/remoteDevices.svelte";
  import { favoriteRepos } from "$lib/stores/favoriteRepos.svelte";
  import { hostCheckouts } from "$lib/stores/hostCheckouts.svelte";
  import { groupingKeyOf } from "$lib/overview/repositoryGrouping";
  import { retainClock } from "$lib/stores/clock.svelte";
  import { isTauri } from "$lib/entry/dragdrop";
  import { revealItemInDir } from "@tauri-apps/plugin-opener";
  import { describeError } from "$lib/errors";
  import { copyText } from "$lib/clipboard";
  import { toast } from "$lib/toast";
  import * as DropdownMenu from "$lib/components/ui/dropdown-menu/index.js";
  import Icon from "$lib/components/icons/Icon.svelte";
  import { appIcon } from "$lib/components/icons/library.svelte";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Hint } from "$lib/components/ui/tooltip/index.js";
  import UnifiedTabStrip from "$lib/components/layout/UnifiedTabStrip.svelte";
  import { widthMode } from "$lib/layout/widthMode.svelte";
  import {
    aheadBehindLabel,
    badgeCount,
    changedLabel,
    tabAriaSuffix,
    tabBadge,
  } from "$lib/components/tabBadge";
  import { forgeChips, type TabAttention } from "$lib/forge/chips.svelte";
  import { formatRelativeTime } from "$lib/git/format";
  import iconClose from "@ktibow/iconset-material-symbols/close";
  import iconAdd from "@ktibow/iconset-material-symbols/add";

  let {
    openFolder,
    trailing = undefined,
  }: {
    openFolder?: () => void;
    /** Window-level controls rendered at the right edge of the strip. */
    trailing?: Snippet;
  } = $props();

  const iconHome = $derived(appIcon("home-rounded")!);
  const iconCloud = $derived(appIcon("cloud")!);
  const iconHost = $derived(appIcon("devices")!);
  const iconChevron = $derived(appIcon("chevron-down")!);

  // -- §10 Stacked (<800): the strip collapses to a repo dropdown ----------
  //
  // The merged title-bar row keeps its height; the tab CELLS give way to a
  // single dropdown trigger naming the active repository (the §10 matrix's
  // "tabs → dropdown"). The home button and the trailing status cluster
  // stay (collapse, don't hide), so every strip affordance below the floor
  // has an owner: switching lives in the dropdown, closing + recents are
  // menu rows, and the window drag region keeps the leftover row space.

  /** True below the responsive floor (drives the dropdown swap). */
  const stacked = $derived(widthMode.current === "stacked");
  /** The repository the trigger names (tabs exist whenever this renders). */
  const activeTab = $derived(
    tabStore.tabs.find((entry) => entry.id === tabStore.activeId) ?? null,
  );

  /**
   * Strip items: only the fields the cells actually render. Spreading
   * the whole tab (`{...entry}`) also subscribes this derived to
   * `generation`/`statusError`/`openError` — `generation` bumps on
   * every watcher batch, so every save re-derived (and reconciled)
   * every tab cell over fields nobody displays. Picking the rendered
   * fields keeps the strip inert until a badge-relevant value moves.
   */
  type RepoStripTab = Pick<
    Tab,
    | "id"
    | "name"
    | "root"
    | "deviceId"
    | "status"
    | "hostId"
    | "checkoutId"
    | "checkoutPath"
    | "repositoryKey"
  > & {
    label: string;
  };
  const stripTabs: RepoStripTab[] = $derived(
    tabStore.tabs.map((entry) => ({
      id: entry.id,
      name: entry.name,
      root: entry.root,
      deviceId: entry.deviceId,
      status: entry.status,
      hostId: entry.hostId ?? null,
      checkoutId: entry.checkoutId ?? null,
      checkoutPath: entry.checkoutPath ?? null,
      repositoryKey: entry.repositoryKey ?? null,
      label: entry.name,
    })),
  );

  /**
   * Paired-Host identity (ADR 0009): the Host name chip reads the
   * enumeration labels; the activity count sums running ops/terminals
   * on *other* Hosts' Sessions of the same Repository (silent while
   * detached — no toasts, the dot accumulates until switch-back).
   */
  function hostLabelFor(hostId: string | null): string | null {
    return hostId ? hostCheckouts.labelFor(hostId) : null;
  }

  /**
   * Short Host label for the width-tight tab chip: enumeration labels
   * can carry the address (`minipc · 192.168.1.201`) — the name alone
   * identifies the machine in the row; the full label stays in the
   * tooltip / accessible name.
   */
  function shortHostLabelFor(hostId: string | null): string | null {
    const label = hostLabelFor(hostId);
    return label ? (label.split(" · ")[0] ?? label) : null;
  }

  /**
   * Splits a tab display name for the two-row title: the owner rides on
   * the first row, small + muted, and the project name on the second row
   * at full size (the scan target) — both rows fit inside the title bar's
   * existing 40px, so the tab only pays the widest row's width instead of
   * owner + repo side by side, and far more repositories fit the strip
   * without scrolling. Names without a `owner/repo` shape render whole
   * and may wrap onto the second row instead (see the cell markup).
   */
  function splitTabName(name: string): { owner: string | null; repo: string } {
    const slash = name.lastIndexOf("/");
    if (slash <= 0 || slash === name.length - 1) return { owner: null, repo: name };
    return { owner: name.slice(0, slash), repo: name.slice(slash + 1) };
  }

  const inactiveHostActivity: Record<string, { count: number; title: string }> = $derived.by(
    () => {
      const map: Record<string, { count: number; title: string }> = {};
      for (const tab of tabStore.tabs) {
        if (!tab.repositoryKey) continue;
        let count = 0;
        const parts: string[] = [];
        for (const [hostId, entry] of Object.entries(hostCheckouts.entries)) {
          if (hostId === (tab.hostId ?? null)) continue;
          for (const checkout of entry.checkouts) {
            if (groupingKeyOf(checkout.identity) !== tab.repositoryKey) continue;
            const session = entry.sessions.find((s) => s.checkout_id === checkout.checkout_id);
            if (!session || session.closed) continue;
            const n = session.running_ops + session.terminals;
            if (n > 0) {
              count += n;
              parts.push(`${n} running on ${hostCheckouts.labelFor(hostId)}`);
            }
          }
        }
        if (count > 0) map[tab.id] = { count, title: parts.join("; ") };
      }
      return map;
    },
  );

  // -- remote-device identity (name + host/IP, custom icon color) -------------
  //
  // Reads go through `remoteDevices.byId` at render time (not into
  // `stripTabs`): a device rename/recolor replaces the registry array, which
  // re-renders the cells like the existing `statusOf` reads do, without
  // re-deriving the strip items on every registry churn.

  /** The owning device's profile for a tab (null for local/unknown). */
  function deviceProfileFor(deviceId: string | null) {
    return deviceId !== null
      ? (remoteDevices.byId(deviceId)?.profile ?? null)
      : null;
  }

  /** The device's custom icon color, validated (`null` = theme tint). */
  function deviceColorFor(deviceId: string | null): string | null {
    return normalizeRemoteDeviceColor(deviceProfileFor(deviceId)?.color);
  }

  /** `<device name> (<user>@<host>:<port>)` for tooltips/aria, or `null`. */
  function deviceTitleFor(deviceId: string | null): string | null {
    return remoteDeviceTitle(deviceProfileFor(deviceId));
  }

  /** Tooltip body of a tab button: device identity + status over the root,
   *  followed by any attention-badge facts (the ●N badge's own `title` is
   *  not enough: the custom Hint tooltip replaces the native one). */
  function tabTooltip(
    tab: Pick<Tab, "root" | "deviceId" | "hostId" | "checkoutPath">,
    extra = "",
  ): string {
    const hostLabel = hostLabelFor(tab.hostId ?? null);
    const body =
      hostLabel !== null
        ? `${hostLabel}\n${tab.checkoutPath ?? tab.root}`
        : tab.deviceId === null
          ? tab.root
          : (() => {
              const title = deviceTitleFor(tab.deviceId);
              return title === null
                ? tab.root
                : `${title} — ${remoteDevices.statusOf(tab.deviceId)}\n${tab.root}`;
            })();
    return extra === "" ? body : `${body}\n${extra}`;
  }

  /** Attention badge facts folded into the tab's tooltip and accessible name. */
  function attentionSuffix(
    attention: RepoAttentionBadge | null | undefined,
  ): string {
    return attention ? `, ${attention.title.replace(/\n/g, ", ")}` : "";
  }

  /** Accessible name of a tab button (label-in-name: device identity in). */
  function tabAriaLabel(
    tab: Pick<Tab, "name" | "root" | "deviceId" | "hostId">,
    suffix: string,
  ): string {
    const hostLabel = hostLabelFor(tab.hostId ?? null);
    if (hostLabel !== null) {
      return `${tab.name} — ${hostLabel} — ${tab.root}${suffix}`;
    }
    const title = tab.deviceId !== null ? deviceTitleFor(tab.deviceId) : null;
    return title !== null
      ? `${tab.name} — ${title} — ${tab.root}${suffix}`
      : `${tab.name} — ${tab.root}${suffix}`;
  }

  // -- GitHub attention badges (E1, §9.2) --------------------------------------

  /**
   * Background repos with GitHub attention (failing/degraded/warning/
   * unpushed chips) show a small badge on their tab; the active repo's forge
   * state stays in the footer. Unread Issues activity is merged into that
   * badge (and may badge the active repo too), without masking forge failures.
   */
  let forgeNow = $state(Date.now());
  const issueUnreadByRoot = $derived(issueActivity.unreadCounts());
  // Activity outboxes hydrate explicitly in an effect rather than on read.
  $effect(() => {
    for (const tab of tabStore.tabs) {
      issueActivity.hydrate(repoRootFor(tab.id) ?? tab.root);
    }
  });
  const forgeAttentionById: Record<string, TabAttention | null> = $derived.by(() => {
    const map: Record<string, TabAttention | null> = {};
    for (const tab of tabStore.tabs) {
      map[tab.id] = tab.id === tabStore.activeId
        ? null
        : forgeChips.attentionFor(tab.id, forgeNow);
    }
    return map;
  });
  type RepoAttentionBadge = { count: number; issues: number; title: string; destructive: boolean };
  const attentionById: Record<string, RepoAttentionBadge | null> = $derived.by(() => {
    const map: Record<string, RepoAttentionBadge | null> = {};
    for (const tab of tabStore.tabs) {
      const forge = forgeAttentionById[tab.id];
      const issues = issueUnreadByRoot[normalizeIssueRoot(repoRootFor(tab.id) ?? tab.root)] ?? 0;
      if (forge?.attention !== true && issues === 0) {
        map[tab.id] = null;
        continue;
      }
      const lines: string[] = [];
      if (forge?.attention === true) {
        const asOf = forge.fetchedAtMs === null
          ? ""
          : ` — as of ${formatRelativeTime(Math.floor(forge.fetchedAtMs / 1000), {
              now: Math.floor(forgeNow / 1000),
            })}`;
        lines.push(`GitHub: ${forge.text}${asOf}`);
      }
      if (issues > 0) lines.push(`Issues: ${issues} unread`);
      map[tab.id] = {
        count: (forge?.attention === true ? forge.count : 0) + issues,
        issues,
        title: lines.join("\n"),
        destructive: forge?.attention === true,
      };
    }
    return map;
  });
  const hasAttentionBadges = $derived(
    Object.values(attentionById).some((entry) => entry !== null),
  );
  /** 30s ticker — staleness labels only need minute resolution. */
  $effect(() => {
    if (!hasAttentionBadges) return;
    return retainClock(30_000, (t) => {
      forgeNow = t;
    });
  });

  /** Tooltip line(s) of one merged attention badge. */
  function attentionTitle(tabId: string): string {
    return attentionById[tabId]?.title ?? "";
  }

  // -- middle-click close ------------------------------------------------------

  function onAuxClick(event: MouseEvent, tabId: string): void {
    if (event.button === 1) {
      // Middle click closes; prevent the browser's autoscroll affordance.
      event.preventDefault();
      void closeTab(tabId);
    }
  }

  // -- drag-to-reorder (HTML5 dnd, RebasePlanner idiom — no libraries) -------

  /** dataTransfer type marker: strip drag handlers ignore every other drag. */
  const TAB_DRAG_TYPE = "application/x-mygitui-tab";

  /** Id of the tab being dragged, `null` when no strip drag is in flight. */
  let dragTabId = $state<string | null>(null);
  /** Id of the tab under the pointer (drives the insertion indicator). */
  let dropTargetId = $state<string | null>(null);
  /** Which side of the hovered tab's midpoint the drop would land on. */
  let dropSide = $state<"before" | "after">("before");

  function onDragStart(event: DragEvent, tabId: string): void {
    dragTabId = tabId;
    // Marker type first (what our handlers sniff), text/plain as the
    // human-readable fallback — the RebasePlanner payload shape.
    event.dataTransfer?.setData(TAB_DRAG_TYPE, tabId);
    event.dataTransfer?.setData("text/plain", tabId);
    if (event.dataTransfer) event.dataTransfer.effectAllowed = "move";
  }

  /** True only for drags this strip started (external file drops excluded). */
  function isTabDrag(event: DragEvent): boolean {
    return (
      dragTabId !== null &&
      (event.dataTransfer?.types.includes(TAB_DRAG_TYPE) ?? false)
    );
  }

  function onTabDragOver(event: DragEvent, tab: RepoStripTab): void {
    if (!isTabDrag(event)) return;
    if (tab.id === dragTabId) {
      // Hovering the dragged tab: no drop target (dropping onto itself is
      // a no-op), so any stale indicator goes away.
      dropTargetId = null;
      return;
    }
    event.preventDefault();
    if (event.dataTransfer) event.dataTransfer.dropEffect = "move";
    // The insertion side is the hovered tab LABEL's midpoint, not the tab
    // cell's: the cell extends past the label to the close button, so a
    // cell-midpoint test put the label's own center on the "before" side —
    // the natural drop (onto the next tab's label) computed as a silent
    // no-op (insert before the tab it is already before).
    const label = (event.currentTarget as HTMLElement | null)
      ?.querySelector<HTMLElement>("button[role='tab']");
    const bounds = label?.getBoundingClientRect();
    dropSide =
      bounds && event.clientX >= bounds.left + bounds.width / 2 ? "after" : "before";
    dropTargetId = tab.id;
  }

  function onTabDrop(event: DragEvent, index: number): void {
    if (!isTabDrag(event)) return;
    event.preventDefault();
    // In-flight state is primary; the dataTransfer payload is the fallback
    // (the RebasePlanner shape) should the state ever be lost mid-drag.
    const raw = event.dataTransfer?.getData(TAB_DRAG_TYPE) ?? "";
    const id = raw !== "" ? raw : dragTabId;
    if (id !== null) {
      reorderTab(id, dropSide === "after" ? index + 1 : index);
    }
    clearDrag();
  }

  /** Fires on the source element whether or not the drop was accepted. */
  function onDragEnd(): void {
    clearDrag();
  }

  function clearDrag(): void {
    dragTabId = null;
    dropTargetId = null;
    dropSide = "before";
  }

  /**
   * Right-click menu (global context-menu store, BranchSwitcher-style):
   * close variants + path utilities. Close loops snapshot the strip first —
   * closeTab splices as each close settles, so live iteration would skip.
   * Remote tabs (`ssh://`) have no local path: Copy still works (the URI),
   * Reveal is disabled.
   */
  function tabMenu(event: MouseEvent, tab: RepoStripTab): void {
    const others = tabStore.tabs.filter((entry) => entry.id !== tab.id);
    const deviceTitle = deviceTitleFor(tab.deviceId);
    const entries: MenuEntry[] = [
      ...(deviceTitle !== null
        ? [
            {
              id: "remote-device",
              label: `Remote: ${deviceTitle}`,
              disabled: true,
              run: () => {},
            } satisfies MenuEntry,
            { separator: true } satisfies MenuEntry,
          ]
        : []),
      { id: "close", label: "Close", run: () => void closeTab(tab.id) },
      {
        id: "close-others",
        label: "Close Others",
        disabled: others.length === 0,
        run: () => {
          for (const entry of others) void closeTab(entry.id);
        },
      },
      {
        id: "close-all",
        label: "Close All",
        run: () => {
          for (const entry of [...tabStore.tabs]) void closeTab(entry.id);
        },
      },
      { separator: true },
      {
        id: "favorite",
        label: favoriteRepos.has(tab.root) ? "Remove Favorite" : "Add to Favorites",
        run: () => {
          const now = favoriteRepos.toggle(tab.root);
          toast(
            now ? `Added ${tab.name} to favorites` : `Removed ${tab.name} from favorites`,
            { kind: "info" },
          );
        },
      },
      {
        id: "copy-path",
        label: "Copy Repo Path",
        run: () => void copyText(tab.root),
      },
      {
        id: "reveal",
        label: "Reveal Repository",
        disabled: tab.root.startsWith(SSH_SCHEME),
        run: () => void revealRepo(tab.root),
      },
    ];
    showMenuAt(event, entries);
  }

  /** Opens the repo root in the platform file manager (opener plugin). */
  async function revealRepo(root: string): Promise<void> {
    if (!isTauri()) return; // browser / e2e: no file manager to reveal in
    try {
      await revealItemInDir(root);
    } catch (err) {
      toast(`Reveal failed: ${describeError(err)}`, { kind: "error" });
    }
  }
</script>

{#snippet remoteMark(deviceId: string, className: string)}
  {@const color = deviceColorFor(deviceId)}
  <span
    class="remote-mark inline-flex flex-none items-center justify-center {className}"
    style={color !== null ? `color: ${color}` : undefined}
    data-remote-color={color ?? undefined}
    aria-hidden="true"
  >
    <Icon icon={iconCloud} size={13} />
  </span>
{/snippet}

{#snippet overflowRemoteItem(tab: RepoStripTab)}
  <span class="flex min-w-0 items-center gap-1.5">
    {#if tab.deviceId !== null}
      {@render remoteMark(
        tab.deviceId,
        remoteDevices.statusOf(tab.deviceId) === "connected"
          ? "text-muted-foreground"
          : "text-muted-foreground opacity-50",
      )}
    {/if}
    <span class="min-w-0 truncate">{tab.name}</span>
  </span>
{/snippet}

{#snippet repoAttentionBadge(tabId: string)}
  {@const attention = attentionById[tabId]}
  {#if attention !== null && attention !== undefined}
    <span
      class="forge-attention ml-0.5 inline-flex flex-none items-center rounded-full px-1 text-[10px] leading-[1.5] font-medium tabular-nums {attention.destructive ? 'bg-destructive/15 text-destructive' : 'bg-primary/15 text-primary'}"
      role="img"
      aria-label={attentionTitle(tabId)}
      title={attentionTitle(tabId)}
    >
      ●{badgeCount(attention.count)}
    </span>
  {/if}
{/snippet}

<div class="tabbar flex min-w-0 flex-1 items-stretch">
  <Hint label="Show the Overview (all repositories)" side="bottom">
    {#snippet child({ props })}
      <Button
        class="tab-home ml-1 size-7 flex-none self-center rounded-lg aria-[pressed=true]:bg-secondary aria-[pressed=true]:text-secondary-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring focus-visible:ring-0"
        variant="ghost"
        size="icon-sm"
        type="button"
        {...props}
        aria-pressed={tabStore.recentsOpen}
        onclick={showRecentRepos}
      >
        <Icon icon={iconHome} size={16} />
      </Button>
    {/snippet}
  </Hint>
  {#if stacked}
    <!-- §10 Stacked: the repo tabs collapse to one dropdown trigger naming
         the active repository; the menu lists every open repository (the
         UnifiedTabStrip overflow's job at wider tiers) plus the strip's
         management rows (recents overlay, close) so nothing is lost. -->
    <DropdownMenu.Root>
      <DropdownMenu.Trigger
        class="repo-menu ml-1 inline-flex h-7 min-w-0 max-w-[16rem] cursor-pointer items-center gap-1 rounded-lg px-2 text-sm font-medium text-muted-foreground outline-none hover:bg-accent hover:text-accent-foreground focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring aria-expanded:bg-secondary aria-expanded:text-secondary-foreground"
        aria-label={activeTab !== null
          ? `Open repositories — ${tabAriaLabel(activeTab, "")}`
          : "Open repositories"}
      >
        {#if activeTab !== null}
          {#if activeTab.deviceId !== null}
            {@render remoteMark(
              activeTab.deviceId,
              `text-current ${remoteDevices.statusOf(activeTab.deviceId) === "connected" ? "opacity-80" : "opacity-45"}`,
            )}
          {/if}
          {@const activeName = splitTabName(activeTab.name)}
          <span class="name flex min-w-0 items-baseline overflow-hidden whitespace-nowrap">{#if activeName.owner}<span class="flex-none text-[10px] leading-none opacity-55">{activeName.owner}/</span>{/if}<span class="min-w-0 truncate">{activeName.repo}</span></span>
          <!-- Dot only when dirty — same no-space-when-clean rule as the
               tab cells. -->
          {@const activeChanged = tabBadge(activeTab.status).changed}
          {#if activeChanged > 0}
            <span
              class="dirty-mark inline-block size-1.5 flex-none rounded-full bg-primary"
              role="img"
              aria-label={changedLabel(activeChanged)}
            ></span>
          {/if}
          {@render repoAttentionBadge(activeTab.id)}
        {:else}
          <span class="name block min-w-0 truncate">Repositories</span>
        {/if}
        <Icon icon={iconChevron} size={14} />
      </DropdownMenu.Trigger>
      <DropdownMenu.Content align="start" class="min-w-44 max-w-[calc(100vw-2rem)]">
        {#each tabStore.tabs as tab (tab.id)}
          {@const isCurrentTab = tab.id === tabStore.activeId}
          <DropdownMenu.Item
            class="repo-menu-item cursor-pointer {isCurrentTab
              ? 'bg-accent text-accent-foreground'
              : ''}"
            onclick={() => setActive(tab.id)}
          >
            <span class="flex min-w-0 items-center gap-1.5">
              {#if tab.deviceId !== null}
                {@render remoteMark(
                  tab.deviceId,
                  `${isCurrentTab ? "text-current" : "text-muted-foreground"} ${remoteDevices.statusOf(tab.deviceId) === "connected" ? "" : "opacity-50"}`,
                )}
              {/if}
              <span class="min-w-0 truncate">{tab.name}</span>
              {#if tabBadge(tab.status).changed > 0}
                <span
                  class="dirty-mark inline-block size-1.5 flex-none rounded-full {isCurrentTab ? 'bg-accent-foreground' : 'bg-primary'}"
                  role="img"
                  aria-label={changedLabel(tabBadge(tab.status).changed)}
                ></span>
              {/if}
              {@render repoAttentionBadge(tab.id)}
            </span>
          </DropdownMenu.Item>
        {/each}
        <DropdownMenu.Separator />
        <DropdownMenu.Item class="cursor-pointer" onclick={showRecentRepos}>
          Overview…
        </DropdownMenu.Item>
        {#if activeTab !== null}
          <DropdownMenu.Item
            class="cursor-pointer text-destructive data-[highlighted]:text-destructive"
            onclick={() => void closeTab(activeTab.id)}
          >
            Close {activeTab.name}
          </DropdownMenu.Item>
        {/if}
      </DropdownMenu.Content>
    </DropdownMenu.Root>
  {:else}
    <UnifiedTabStrip
      tabs={stripTabs}
      overflowItem={overflowRemoteItem}
      activeId={tabStore.activeId}
      label="Open repositories"
      class="flex-1"
      stripClass="tabstrip gap-0.5 px-2 pt-0.5 [scrollbar-width:none] [&::-webkit-scrollbar]:hidden"
      onActivate={(item) => setActive(item.id)}
      onStripContextMenu={(event) => event.preventDefault()}
    >
      {#snippet tab(item, cell)}
      {@const isActive = cell.active}
      {@const titleParts = splitTabName(item.name)}
      {@const dropping = dropTargetId === item.id && dragTabId !== null}
      {@const deviceConnected =
        item.deviceId !== null && remoteDevices.statusOf(item.deviceId) === "connected"}
      {@const badge = tabBadge(item.status)}
      {@const abAny = badge.ahead > 0 || badge.behind > 0}
      {@const attention = attentionById[item.id] ?? null}
      <!-- Dragover/drop live on the tab cell (label + close area both accept
           a drop); dragstart only from the label — the close button stays a
           plain click target. The cell is flex-none (never shrinks): a
           shrinkable cell lets the strip squeeze every name to an ellipsis
           instead of scrolling / overflowing (the UnifiedTabStrip ⋯ menu);
           The two-row title column caps at max-w-32: an owner/repo title
           stacks owner over repo (one line each, truncated at the cap)
           and a bare repo name wraps to at most two lines at the cap,
           so a tab's width is its widest title row, never the whole
           name side to side. -->
      <!-- svelte-ignore a11y_no_static_element_interactions -->
      <div
        class="tab relative flex flex-none max-w-56 items-stretch rounded-t-lg border-b-2 transition-colors {isActive
          ? 'bg-accent text-accent-foreground border-b-primary'
          : 'border-transparent text-muted-foreground hover:bg-muted/60 hover:text-foreground'}"
        class:active={isActive}
        class:opacity-45={dragTabId === item.id}
        ondragover={(event) => onTabDragOver(event, item)}
        ondrop={(event) => onTabDrop(event, cell.index)}
      >
        {#if dropping}
          <!-- Insertion bar (no layout shift): lands on the hovered tab's
               edge the pointer is past. -->
          <span
            class="pointer-events-none absolute inset-y-0.5 w-0.5 rounded-full bg-primary {dropSide === "before" ? "-left-px" : "-right-px"}"
            aria-hidden="true"
          ></span>
        {/if}
        <!-- font-weight stays constant across active/inactive: a
             selected-state weight bump widens the label, resizing the tab
             and shifting every sibling tab. -->
        <Hint label={tabTooltip(item, attention?.title ?? "")} side="bottom">
          {#snippet child({ props })}
            <button
              class="tab-main flex min-w-0 cursor-pointer select-none items-center gap-1 overflow-hidden rounded-t-lg border-0 bg-transparent py-0.5 pl-2.5 pr-1 text-sm font-medium outline-none focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring {isActive
                ? 'text-accent-foreground'
                : 'text-muted-foreground hover:text-foreground'}"
              type="button"
              {...props}
              {...cell.triggerProps}
              aria-label={tabAriaLabel(
                item,
                tabAriaSuffix(badge) + attentionSuffix(attention),
              )}
              draggable="true"
              onclick={() => setActive(item.id)}
              onauxclick={(event) => onAuxClick(event, item.id)}
              oncontextmenu={(event) => tabMenu(event, item)}
              ondragstart={(event) => onDragStart(event, item.id)}
              ondragend={onDragEnd}
              onmousedown={(event) => {
                // Middle only: suppress autoscroll. The primary button keeps
                // its default so the native drag (draggable above) can start.
                if (event.button === 1) event.preventDefault();
              }}
            >
              {#if item.deviceId !== null}
                <!-- Remote repository: the cloud marks tabs living on a
                     device (in the device's custom color when one is set);
                     dimmed while that device is not connected (unknown ids
                     report "disconnected"). The device name + host/IP stay
                     off the row — they live in this tab's tooltip /
                     accessible name / context menu, the header info
                     popover, and the status-bar footer. -->
                {@render remoteMark(
                  item.deviceId,
                  `${isActive ? "text-accent-foreground" : "text-muted-foreground"} ${deviceConnected ? (isActive ? "opacity-85" : "") : "opacity-50"}`,
                )}
              {/if}
              <!-- Two-row title inside the title bar's existing 40px (the
                   button's tight leading + py-0.5 fit both rows): owner
                   small + muted on row one, project name full-size on
                   row two (the scan target) — the full `owner/repo`
                   stays in the tooltip / accessible name. A bare name
                   has no owner row to spend, so it wraps onto row two
                   (line-clamp-2, breaking anywhere if unbroken) instead
                   of stretching the tab to its full length. -->
              <span class="name flex min-w-0 max-w-32 flex-col justify-center gap-px text-left">{#if titleParts.owner}<span class="tab-owner min-w-0 truncate text-[10px] leading-[1.15] opacity-55">{titleParts.owner}</span><span class="tab-repo min-w-0 truncate leading-[1.1]">{titleParts.repo}</span>{:else}<span class="tab-repo min-w-0 line-clamp-2 leading-[1.1] [overflow-wrap:anywhere]">{titleParts.repo}</span>{/if}</span>
              <!-- Paired-Host chip (ADR 0009): which Host this tab is
                   attached to, plus the silent activity count from the
                   same Repository's Sessions on other Hosts. -->
              {#if item.hostId}
                {@const hostActivity = inactiveHostActivity[item.id]}
                <span
                  class="host-chip ml-0.5 inline-flex max-w-20 flex-none items-center gap-0.5 truncate rounded-full border border-border/70 px-1.5 py-px text-[10px] leading-[1.5] font-medium tabular-nums {isActive
                    ? 'text-accent-foreground/80'
                    : 'text-muted-foreground'}"
                  role="img"
                  aria-label={`On ${hostLabelFor(item.hostId)}${hostActivity ? ` — ${hostActivity.title}` : ""}`}
                  title={`On ${hostLabelFor(item.hostId)}${hostActivity ? `\n${hostActivity.title}` : ""}`}
                >
                  <Icon icon={iconHost} size={10} />
                  <span class="truncate">{shortHostLabelFor(item.hostId)}</span>
                  {#if hostActivity}
                    <span class="flex-none text-primary">●{hostActivity.count}</span>
                  {/if}
                </span>
              {/if}
              <!-- Dirty mark: dot only (a count would resize the strip);
                   the number lives in the tooltip / accessible name. Renders
                   ONLY when dirty — a clean tab takes no badge space, so
                   more repositories fit in the row (a dot appearing on
                   save/stage widens this tab; that shift is accepted). -->
              {#if badge.changed > 0}
                <span
                  class="dirty-mark ml-0.5 inline-block size-1.5 flex-none rounded-full {isActive
                    ? 'bg-accent-foreground'
                    : 'bg-primary'}"
                  role="img"
                  aria-label={changedLabel(badge.changed)}
                  title={changedLabel(badge.changed)}
                ></span>
              {/if}
              <!-- Ahead/behind chip: renders ONLY when ahead or behind is
                   non-zero, hugging its content (no reserved minimum width)
                   so an in-sync tab takes no chip space either. An
                   auto-fetch flipping behind 0→n widens this tab; accepted
                   over permanently wasting the width on every tab. -->
              {#if abAny}
                <span
                  class="ab-chip ml-0.5 inline-flex flex-none items-center justify-center gap-0.5 text-ui-micro leading-none tabular-nums {isActive
                    ? 'text-accent-foreground/80'
                    : 'text-muted-foreground'}"
                  role="img"
                  aria-label={aheadBehindLabel(badge.ahead, badge.behind)}
                  title={aheadBehindLabel(badge.ahead, badge.behind)}
                >
                  {#if badge.ahead > 0}<span class="ab-ahead">↑{badgeCount(badge.ahead)}</span>{/if}
                  {#if badge.behind > 0}<span class="ab-behind">↓{badgeCount(badge.behind)}</span>{/if}
                </span>
              {/if}
              {@render repoAttentionBadge(item.id)}
            </button>
          {/snippet}
        </Hint>
        <Hint label={`Close ${item.name}`} side="bottom">
          {#snippet child({ props })}
            <Button
              class="tab-close ml-0.5 h-auto flex-none rounded-tr-lg px-1.5 {isActive
                ? 'text-accent-foreground/75 hover:bg-accent-foreground/15 hover:text-accent-foreground focus-visible:bg-accent-foreground/15 focus-visible:text-accent-foreground'
                : 'text-muted-foreground/70 hover:bg-accent hover:text-accent-foreground focus-visible:bg-accent focus-visible:text-accent-foreground'}"
              variant="ghost"
              size="icon-xs"
              type="button"
              {...props}
              onclick={() => void closeTab(item.id)}
            >
              <Icon icon={iconClose} size={13} />
            </Button>
          {/snippet}
        </Hint>
      </div>
    {/snippet}
  </UnifiedTabStrip>
  {/if}

  {#if trailing}
    <div class="tabbar-trailing m-0.5 flex flex-none items-center gap-1 border-l border-border px-2">{@render trailing()}</div>
  {/if}
</div>

