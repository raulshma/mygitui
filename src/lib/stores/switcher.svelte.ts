/**
 * Quick-switcher store (cmd/ctrl+Shift+K since §11; Ctrl+K belongs to the
 * command palette — see $lib/palette/keybinds DEFAULT_BINDINGS).
 *
 * Lives in a `.svelte.ts` module because the open/closed flag is a `$state`
 * rune. Also hosts the switcher's pure pieces so they are unit-testable
 * without a DOM: item building (open tabs first, then favorites, then
 * recents — open roots excluded), the tiny fuzzy scorer (subsequence +
 * consecutive/word-start bonuses) and activation (openTab for recents and
 * favorites, setActive for tabs, switchTabHost for checkouts).
 */

import {
  hostUri,
  parseHostUri,
  parseSshUri,
  sshUri,
  switchTabHost,
  type HostSwitchTarget,
  openTab,
  recentRepos,
  setActive,
  tabStore,
  type Tab,
} from "$lib/stores/tabs.svelte";
import type { WorktreeInfo } from "$lib/ipc/types";
import { checkoutMembers, checkoutPathOf, deviceLabel } from "./checkoutMembers";
import { hostCheckouts } from "$lib/stores/hostCheckouts.svelte";
import { repositoryIdentityCache } from "$lib/stores/repositoryIdentityCache.svelte";
import { groupingKeyOf } from "$lib/overview/repositoryGrouping";
import type { RecentRepo } from "$lib/entry/recentRepos";
import { favoriteRepos } from "$lib/stores/favoriteRepos.svelte";

/** A repository or a specific checkout in the quick switcher. */
export interface SwitcherItem {
  /** Stable row id, also used to preserve keyboard selection during discovery. */
  id: string;
  kind: "tab" | "favorite" | "recent" | "worktree" | "checkout";
  machine?: string;
  branch?: string;
  destination?: HostSwitchTarget;
  /** Repository or worktree name. */
  label: string;
  /** Full path (dim line) — also the favorite-set key. */
  sub: string;
  /** Source tab id for switches, repository path for library entries. */
  target: string;
}

/** Match positions index the search text, which starts with the label. */
export interface RankedItem extends SwitcherItem {
  score: number;
  positions: number[];
}

let open = $state(false);

export function isSwitcherOpen(): boolean {
  return open;
}

export function openSwitcher(): void {
  open = true;
}

export function closeSwitcher(): void {
  open = false;
}

export function toggleSwitcher(): void {
  open = !open;
}

/**
 * Open tabs and library entries with machine labels and current branches.
 */
export function switcherSnapshot(): { open: boolean; items: SwitcherItem[] } {
  // ADR 0009: root → repository grouping key from open tabs + the Host
  // checkout cache, so a favorite/recent on another Host dedupes into
  // the Repository tab that is already open.
  const rootKeys = new Map<string, string>();
  for (const tab of tabStore.tabs) {
    if (tab.repositoryKey) rootKeys.set(tab.root, tab.repositoryKey);
  }
  for (const [hostId, entry] of Object.entries(hostCheckouts.entries)) {
    for (const checkout of entry.checkouts) {
      const key = groupingKeyOf(checkout.identity);
      if (!key) continue;
      rootKeys.set(hostUri(hostId, checkout.path), key);
      if (hostId === hostCheckouts.localHostId) rootKeys.set(checkout.path, key);
    }
  }
  // ADR 0009 Phase 2: Client-derived identities (Device `ssh://`
  // roots, local paths) dedupe the same way.
  for (const [root, identity] of Object.entries(repositoryIdentityCache.entries)) {
    const key = groupingKeyOf(identity);
    if (key) rootKeys.set(root, key);
  }
  const items = buildSwitcherItems(
    recentRepos.list(),
    tabStore.tabs,
    favoriteRepos.favorites,
    rootKeys,
  );
  const tabs = new Map(tabStore.tabs.map((tab) => [tab.id, tab]));
  for (const item of items) {
    const host = parseHostUri(item.sub);
    const device = parseSshUri(item.sub);
    item.machine = host ? hostCheckouts.labelFor(host.hostId)
      : device ? deviceLabel(device.deviceId) : "This machine";
    if (item.kind === "tab") item.branch = tabs.get(item.target)?.status?.branch ?? undefined;
  }
  return { open, items };
}

/** Normalizes a path for open-vs-recent deduping (separators + case). */
export function normalizeRepoPath(path: string): string {
  return path
    .replace(/[\\/]+/g, "/")
    .toLowerCase()
    .replace(/\/+$/, "");
}

/** Final path segment (`C:\x\repo` and `repo/` both → `repo`). */
export function repoBasename(path: string): string {
  const parts = path.replace(/[\\/]+$/, "").split(/[\\/]/).filter(Boolean);
  return parts.length > 0 ? parts[parts.length - 1]! : path;
}

/**
 * Builds the switcher list: open tabs first (switching is instant), then
 * favorite repositories, then recents — favorites and recents skip roots
 * that already have an open tab (path-normalized compare), and a favorite
 * that is also a recent appears only once, in the favorites block.
 */
export function buildSwitcherItems(
  recents: readonly RecentRepo[],
  tabs: readonly Tab[],
  favorites: readonly string[] = [],
  rootKeys?: ReadonlyMap<string, string>,
): SwitcherItem[] {
  const items: SwitcherItem[] = tabs.map((tab) => ({
    id: `tab:${tab.id}`,
    kind: "tab",
    label: tab.name,
    sub: tab.root,
    target: tab.id,
  }));
  const openRoots = new Set(tabs.map((tab) => normalizeRepoPath(tab.root)));
  // ADR 0009: a favorite/recent whose Repository already has an open
  // tab (on any Host) is that tab's duplicate — skip it.
  const openKeys = new Set(
    tabs.map((tab) => tab.repositoryKey).filter((k): k is string => Boolean(k)),
  );
  const seenKeys = new Set<string>();
  const keyFor = (root: string): string | null =>
    rootKeys?.get(root) ?? tabs.find((t) => t.root === root)?.repositoryKey ?? null;
  for (const favorite of favorites) {
    if (openRoots.has(normalizeRepoPath(favorite))) continue;
    const key = keyFor(favorite);
    if (key && (openKeys.has(key) || seenKeys.has(key))) continue;
    if (key) seenKeys.add(key);
    openRoots.add(normalizeRepoPath(favorite));
    items.push({
      id: `favorite:${favorite}`,
      kind: "favorite",
      label: repoBasename(favorite),
      sub: favorite,
      target: favorite,
    });
  }
  for (const recent of recents) {
    if (openRoots.has(normalizeRepoPath(recent.path))) continue;
    const key = keyFor(recent.path);
    if (key && (openKeys.has(key) || seenKeys.has(key))) continue;
    if (key) seenKeys.add(key);
    items.push({
      id: `recent:${recent.path}`,
      kind: "recent",
      label: repoBasename(recent.path),
      sub: recent.path,
      target: recent.path,
    });
  }
  return items;
}

/** Worktrees have machine-local paths, even for remote tabs. */
export function checkoutItems(tab: Tab, trees: readonly WorktreeInfo[]): SwitcherItem[] {
  const members = checkoutMembers(tab);
  const current = members.find((member) => member.current)!;
  const items: SwitcherItem[] = [];
  const seen = new Set<string>();
  const pathKey = (path: string) => path.replace(/[\\/]+$/, "");
  function add(kind: "worktree" | "checkout", destination: HostSwitchTarget,
    label: string, machine: string, branch?: string) {
    const { hostId, deviceId, path } = destination;
    const root = hostId ? hostUri(hostId, path) : deviceId ? sshUri(deviceId, path) : path;
    const key = pathKey(root);
    if (seen.has(key)) return;
    seen.add(key);
    items.push({
      id: `checkout:${root}`, kind, label, machine, branch,
      sub: root, target: tab.id, destination,
    });
  }
  for (const tree of trees) {
    if (tree.prunable != null || pathKey(tree.path) === pathKey(checkoutPathOf(tab))) continue;
    add("worktree", { hostId: current.hostId, deviceId: current.deviceId, path: tree.path },
      tree.name, current.label, tree.branch ?? (tree.detached ? `detached @ ${tree.head?.slice(0, 7) ?? "HEAD"}` : undefined));
  }
  for (const member of members) {
    if (member.current) continue;
    const { hostId, deviceId, path } = member;
    add("checkout", { hostId, deviceId, path }, repoBasename(path),
      member.label + (member.online ? "" : " (offline)"));
  }
  return items;
}

/**
 * Flips `item`'s repository in the favorite set (the row's star toggle).
 * Open tabs favorite their root; favorites/recents favorite their path.
 * Returns the new favorite state (true = now favorited).
 */
export function toggleItemFavorite(item: SwitcherItem): boolean {
  return favoriteRepos.toggle(item.sub);
}

/** True when `haystack[i]` starts a "word" (separator boundary or camelCase). */
function isWordStart(haystack: string, i: number): boolean {
  if (i === 0) return true;
  const prev = haystack[i - 1]!;
  if (/[\s/\\._\-]/.test(prev)) return true;
  const cur = haystack[i]!;
  return prev === prev.toLowerCase() && cur !== cur.toLowerCase();
}

/**
 * Tiny fuzzy scorer: case-insensitive greedy subsequence match with bonuses
 * for consecutive characters and word starts, and a small gap penalty so
 * tight matches outrank scattered ones. Returns `null` when `needle` is not
 * a subsequence of `haystack`. `positions` are indexes into `haystack`.
 */
export function fuzzyMatch(
  needle: string,
  haystack: string,
): { score: number; positions: number[] } | null {
  if (needle.length === 0) return { score: 0, positions: [] };
  const n = needle.toLowerCase();
  const h = haystack.toLowerCase();
  let score = 0;
  let hi = 0;
  let prev = -2;
  const positions: number[] = [];
  for (let ni = 0; ni < n.length; ni++) {
    const found = h.indexOf(n[ni]!, hi);
    if (found === -1) return null;
    positions.push(found);
    score += 1; // base: one point per matched character
    if (found === prev + 1) score += 3; // consecutive run
    if (isWordStart(haystack, found)) score += 2; // word-start hit
    score -= Math.min(found - hi, 8) * 0.25; // gap penalty (capped)
    hi = found + 1;
    prev = found;
  }
  return { score, positions };
}

/**
 * Ranks names, branches, machines and paths against the query by score
 * descending. The sort is stable, so ties keep build order (tabs first,
 * then recents by recency); an empty query keeps every item (score 0).
 */
export function rankSwitcherItems(
  items: readonly SwitcherItem[],
  query: string,
): RankedItem[] {
  const ranked: RankedItem[] = [];
  for (const item of items) {
    const text = [item.label, item.branch, item.machine, item.sub].filter(Boolean).join(" ");
    const match = fuzzyMatch(query.trim(), text);
    if (match === null) continue;
    ranked.push({ ...item, score: match.score, positions: match.positions });
  }
  ranked.sort((a, b) => b.score - a.score);
  return ranked;
}

/**
 * Close the picker and activate the chosen tab, checkout or library entry.
 * The caller reports failures.
 */
export async function activateSwitcherItem(item: SwitcherItem): Promise<void> {
  closeSwitcher();
  if (item.destination) {
    const switched = await switchTabHost(item.target, item.destination);
    setActive(switched.id);
    return;
  }
  if (item.kind === "tab") {
    setActive(item.target);
    return;
  }
  await openTab(item.target);
}
