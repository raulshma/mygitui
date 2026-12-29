/**
 * Tab store (Svelte 5 runes) — one tab per open repository.
 *
 * Lives in a `.svelte.ts` module because `$state` only compiles there.
 * Components bind to the exported {@link tabStore} singleton (reading
 * `tabStore.tabs` / `tabStore.activeId` inside a template is reactive) or to
 * the standalone delegate functions below; tests build isolated instances
 * via `new TabStore(recents)`.
 *
 * Backend access goes exclusively through `$lib/ipc/client` (mocked in
 * tests via `vi.mock`).
 */

import {
  closeRepo,
  openRepo,
  remoteRepoOpen,
  repoStatus,
} from "$lib/ipc/client";
// `repoSummary`/`setRemoteRoutingResolver` are resolved dynamically at
// their (few) call sites: many suites mock `$lib/ipc/client` with a
// factory that predates them, and a missing static named import would
// fail those suites at module load rather than degrading gracefully.
import type {
  RepoId,
  RepoStatus,
  RepositoryIdentity,
  StatusEntry,
} from "$lib/ipc/types";
import {
  groupingKeyOf,
  identityFromRemotes,
} from "$lib/overview/repositoryGrouping";
import { repositoryIdentityCache } from "$lib/stores/repositoryIdentityCache.svelte";
import { onRepoChange } from "$lib/events/repoEvents";
import { RecentRepoStore } from "$lib/entry/recentRepos";
import { terminals } from "$lib/terminal/terminalStore.svelte";
import { opStore } from "$lib/stores/ops.svelte";
import { layouts } from "$lib/layout/layout.svelte";
import { workspaceSession } from "$lib/stores/workspaceSession.svelte";
import { overviewStore } from "$lib/overview/overviewStore.svelte";
import { machineFilesPrefs } from "$lib/stores/machineFilesPrefs.svelte";
import { evictFileIndex } from "$lib/components/files/quickOpenModel";
import { favoriteRepos, FAVORITES_LAUNCH_CAP } from "$lib/stores/favoriteRepos.svelte";
import { libraryExclusions } from "$lib/stores/libraryExclusions.svelte";
import { appSettings } from "$lib/state/appSettings.svelte";
import { statusIgnoredPrefs } from "$lib/components/panels/statusTreePrefs.svelte";
import { runRepoEvictors } from "$lib/state/repoEvictors";
import { describeError } from "$lib/errors";

/** One open repository tab. */
export interface Tab {
  /** `RepoInfo.repo_id` from the backend. */
  id: RepoId;
  /** Human-friendly repository name (`RepoInfo.name`). */
  name: string;
  /** Canonical repository root (`RepoInfo.root`) — dedupe key. */
  root: string;
  /** Latest known status; `null` until the first `repo_status` lands. */
  status: RepoStatus | null;
  /**
   * Why the last `repo_status` failed while `status` is still `null`
   * (backend wedged, watcher dead, …). The shell renders an offline-style
   * error state with a Retry instead of an endless spinner; `null` once a
   * status lands (a failing refresh on a loaded tab keeps the previous
   * status and leaves this alone).
   */
  statusError: string | null;
  /** Watcher/stream generation, bumped when the repo changes under us. */
  generation: number;
  /**
   * Owning device for remote tabs (`RepoInfo.device_id`), `null` for local
   * repositories.
   */
  deviceId: string | null;
  /**
   * Remote tabs only: why the last `remote_repo_open` failed. A tab with an
   * `openError` has no backend repo yet (`id` is its `ssh://` URI) and the
   * shell renders an offline view with a Retry affordance; `null` once open.
   */
  openError: string | null;
  /**
   * Paired Host this tab is attached to (ADR 0009), `null` for local and
   * legacy-Device tabs. Remote-host tabs execute through this Host's
   * Session (see the routing resolver in `$lib/ipc/client`).
   */
  hostId?: string | null;
  /** Daemon Checkout id on that Host (`null` unless `hostId` is set). */
  checkoutId?: string | null;
  /** Host Session id this Client is attached to as Driver. */
  sessionId?: string | null;
  /**
   * Canonical repository grouping key (ADR 0009), when known: one Tab
   * per Repository — opening the same repository on another Host
   * switches this tab instead of creating a second one.
   */
  repositoryKey?: string | null;
  /** Repository identity display name (`owner/repo`), when known. */
  repositoryDisplayName?: string | null;
  /**
   * Backend path of the active Checkout. Equals `root` for local tabs;
   * for `host://`/`ssh://` tabs `root` is the URI and this is the path
   * on that machine.
   */
  checkoutPath?: string | null;
  /**
   * Transient request for the workspace view to open (focus) this
   * repo-relative file — set by Follow-device file mirroring, consumed
   * and cleared by RepoView. Never persisted.
   */
  pendingFileOpen?: string | null;
}

/** Target Checkout for {@link TabStore.switchTabHost} (ADR 0009). */
export interface HostSwitchTarget {
  /** Paired Host id, or `null` for the Local Host / this machine. */
  hostId: string | null;
  /**
   * Legacy Device id (Phase 2): set — with `hostId: null` — to switch
   * onto a Device Checkout instead of a local one.
   */
  deviceId?: string | null;
  /** Absolute Checkout path on that machine. */
  path: string;
  /** Grouping key when the caller already knows the Repository. */
  repositoryKey?: string | null;
}

/** Active-Checkout binding a tab can be retargeted to (ADR 0009). */
interface TabCheckoutFields {
  id: RepoId;
  root: string;
  name: string;
  deviceId: string | null;
  hostId: string | null;
  checkoutId: string | null;
  sessionId: string | null;
  checkoutPath: string | null;
  repositoryKey: string | null;
  repositoryDisplayName: string | null;
}

/**
 * Concrete reactive tab record created by {@link TabStore}.
 *
 * `status` uses `$state.raw` so a multi-thousand-entry `RepoStatus` payload
 * is never wrapped in deep `$state` proxies (writers always swap in a fresh
 * reference from `repo_status`). Keeping {@link Tab} as an interface lets
 * tests pass plain-object tab fixtures unchanged.
 *
 * Svelte 5 compiles public class rune fields into non-enumerable prototype
 * accessors, which `{ ...tab }` silently omits (`TabStrip`'s `stripTabs` and
 * `issueSubscriptions` spread tabs). Backing the reactive fields with private
 * runes exposed via own enumerable `Object.defineProperties` accessors keeps
 * both guarantees:
 *   1. `TabEntry` is a class instance, so `tabs: Tab[] = $state([])` never
 *      deep-proxies `tab.status`.
 *   2. `{ ...tab }` copies every field and subscribes to their signals
 *      inside `$derived`.
 *
 * EVERY field is reactive-backed, identity fields included: a Host
 * switch retargets the SAME tab object in place, and readers of plain
 * `id`/`root`/`name` fields are never invalidated by the swap (the
 * `active` derived returns the same object reference, and lazy prop
 * getters subscribe per-field) — RepoView kept the old host's
 * repoId/root/name while `status` (reactive) updated, so panels ran
 * the new status against the old repo id until a full reload.
 */
class TabEntry implements Tab {
  declare id: RepoId;
  declare name: string;
  declare root: string;
  declare deviceId: string | null;
  declare hostId: string | null;
  declare checkoutId: string | null;
  declare sessionId: string | null;
  declare repositoryKey: string | null;
  declare repositoryDisplayName: string | null;
  declare checkoutPath: string | null;
  declare status: RepoStatus | null;
  declare statusError: string | null;
  declare generation: number;
  declare openError: string | null;

  #id: RepoId = $state("");
  #name: string = $state("");
  #root: string = $state("");
  #deviceId: string | null = $state(null);
  #hostId: string | null = $state(null);
  #checkoutId: string | null = $state(null);
  #sessionId: string | null = $state(null);
  #repositoryKey: string | null = $state(null);
  #repositoryDisplayName: string | null = $state(null);
  #checkoutPath: string | null = $state(null);
  #status: RepoStatus | null = $state.raw(null);
  #statusError: string | null = $state(null);
  #generation: number = $state(0);
  #openError: string | null = $state(null);

  constructor(init: Tab) {
    this.#id = init.id;
    this.#name = init.name;
    this.#root = init.root;
    this.#deviceId = init.deviceId;
    this.#status = init.status;
    this.#statusError = init.statusError;
    this.#generation = init.generation;
    this.#openError = init.openError;
    this.#hostId = init.hostId ?? null;
    this.#checkoutId = init.checkoutId ?? null;
    this.#sessionId = init.sessionId ?? null;
    this.#repositoryKey = init.repositoryKey ?? null;
    this.#repositoryDisplayName = init.repositoryDisplayName ?? null;
    this.#checkoutPath = init.checkoutPath ?? null;

    // One accessor pair per field over its private rune (see the class
    // doc: enumerable for `{ ...tab }`, reactive for every reader).
    const fields = {
      id: () => this.#id,
      name: () => this.#name,
      root: () => this.#root,
      deviceId: () => this.#deviceId,
      hostId: () => this.#hostId,
      checkoutId: () => this.#checkoutId,
      sessionId: () => this.#sessionId,
      repositoryKey: () => this.#repositoryKey,
      repositoryDisplayName: () => this.#repositoryDisplayName,
      checkoutPath: () => this.#checkoutPath,
      status: () => this.#status,
      statusError: () => this.#statusError,
      generation: () => this.#generation,
      openError: () => this.#openError,
    } as const;
    const setters = {
      id: (v: RepoId) => { this.#id = v; },
      name: (v: string) => { this.#name = v; },
      root: (v: string) => { this.#root = v; },
      deviceId: (v: string | null) => { this.#deviceId = v; },
      hostId: (v: string | null) => { this.#hostId = v; },
      checkoutId: (v: string | null) => { this.#checkoutId = v; },
      sessionId: (v: string | null) => { this.#sessionId = v; },
      repositoryKey: (v: string | null) => { this.#repositoryKey = v; },
      repositoryDisplayName: (v: string | null) => { this.#repositoryDisplayName = v; },
      checkoutPath: (v: string | null) => { this.#checkoutPath = v; },
      status: (v: RepoStatus | null) => { this.#status = v; },
      statusError: (v: string | null) => { this.#statusError = v; },
      generation: (v: number) => { this.#generation = v; },
      openError: (v: string | null) => { this.#openError = v; },
    } as const;
    Object.defineProperties(
      this,
      Object.fromEntries(
        (Object.keys(fields) as Array<keyof typeof fields>).map((key) => [
          key,
          {
            enumerable: true,
            configurable: true,
            get: fields[key],
            set: setters[key],
          },
        ]),
      ),
    );
  }
}

/** True when two status entries describe the same path change. */
function statusEntryEqual(a: StatusEntry, b: StatusEntry): boolean {
  return (
    a.path === b.path &&
    a.old_path === b.old_path &&
    a.index === b.index &&
    a.worktree === b.worktree
  );
}

/**
 * True when two `repo_status` snapshots carry identical content.
 *
 * Watcher batches fire constantly (every save, stage, index write), and
 * most of them leave the status snapshot unchanged — a touched file that
 * was already dirty, a focus refresh that found nothing new. Swapping in
 * the fresh object anyway would invalidate every reader (status tree,
 * header chips, tab badges, counts cache keyed on object identity) and
 * the whole workspace would twitch on data nobody changed. Comparing
 * here lets {@link TabStore.refreshStatus} keep the previous object —
 * and its identity — when nothing actually moved, the same no-churn
 * contract the forge snapshot poll uses (`snapshotHashesEqual`). Entry
 * order is ignored: the backend may rescan incrementally and answer in
 * a different (still deterministic) order for the same set of changes.
 */
export function repoStatusEqual(a: RepoStatus | null, b: RepoStatus | null): boolean {
  if (a === b) return true;
  if (a === null || b === null) return false;
  if (
    a.branch !== b.branch ||
    a.head !== b.head ||
    a.detached !== b.detached ||
    a.ahead !== b.ahead ||
    a.behind !== b.behind ||
    a.merging !== b.merging ||
    a.rebasing !== b.rebasing ||
    a.sequencer !== b.sequencer ||
    a.bisecting !== b.bisecting ||
    a.entries.length !== b.entries.length
  ) {
    return false;
  }
  // Fast path: same order (the common case — a full rescan answers in a
  // stable order), then the order-insensitive fallback via a path index.
  let sameOrder = true;
  for (let i = 0; i < a.entries.length; i++) {
    if (!statusEntryEqual(a.entries[i]!, b.entries[i]!)) {
      sameOrder = false;
      break;
    }
  }
  if (sameOrder) return true;
  const byPath = new Map<string, StatusEntry>();
  for (const entry of a.entries) byPath.set(entry.path, entry);
  if (byPath.size !== a.entries.length) return false; // duplicate paths: don't guess
  for (const entry of b.entries) {
    const prev = byPath.get(entry.path);
    if (prev === undefined || !statusEntryEqual(prev, entry)) return false;
  }
  return true;
}

// -- ssh:// remote paths -----------------------------------------------------
//
// A repository on a device opens as a normal tab; everywhere a local tab is
// keyed by its canonical path, a remote tab is keyed by the URI below (the
// recents list and the persisted session therefore hold URIs too, and
// restoreSession re-opens them through the same openTab entry point).

/** URI scheme that prefixes remote tab roots / recents entries. */
export const SSH_SCHEME = "ssh://";

/** Builds the canonical `ssh://<device-id>/<absolute-path>` URI. */
export function sshUri(deviceId: string, path: string): string {
  return `${SSH_SCHEME}${deviceId}/${path.replace(/^\/+/, "")}`;
}

/** Parses an `ssh://` tab root; `null` for anything else. */
export function parseSshUri(
  uri: string,
): { deviceId: string; path: string } | null {
  if (!uri.startsWith(SSH_SCHEME)) return null;
  const rest = uri.slice(SSH_SCHEME.length);
  const slash = rest.indexOf("/");
  if (slash <= 0) return null;
  const deviceId = rest.slice(0, slash);
  const path = rest.slice(slash);
  return deviceId !== "" && path !== "" ? { deviceId, path } : null;
}

/** URI scheme that prefixes paired-Host tab roots / recents entries. */
export const HOST_SCHEME = "host://";

/** Builds the canonical `host://<host-id>/<absolute-path>` URI. */
export function hostUri(hostId: string, path: string): string {
  return `${HOST_SCHEME}${hostId}/${path.replace(/^\/+/, "")}`;
}

/** Parses a `host://` tab root; `null` for anything else. */
export function parseHostUri(
  uri: string,
): { hostId: string; path: string } | null {
  if (!uri.startsWith(HOST_SCHEME)) return null;
  const rest = uri.slice(HOST_SCHEME.length);
  const slash = rest.indexOf("/");
  if (slash <= 0) return null;
  const hostId = rest.slice(0, slash);
  const tail = rest.slice(slash + 1);
  if (hostId === "" || tail === "") return null;
  // POSIX host paths re-gain their leading slash; Windows (`C:/…`) don't.
  const path = /^[a-zA-Z]:\//.test(tail) ? tail : `/${tail}`;
  return { hostId, path };
}

/** Last `/`-segment of a device path (remote tab display names). */
function remoteRepoName(path: string): string {
  const segments = path.split("/").filter(Boolean);
  return segments.length > 0 ? segments[segments.length - 1]! : path;
}

/** Shared recent-repositories instance for the whole app (App.svelte's home
 * view reads it; TabStore touches it on open). Lives here because the tab
 * flow owns "a repository was opened".
 */
export const recentRepos = new RecentRepoStore();

// -- last-session persistence ----------------------------------------------

/** localStorage key for the open-tabs session (roots + focused root). */
export const SESSION_STORAGE_KEY = "mygitui.session";

/** What gets persisted: the open tab roots and the focused one. */
interface StoredSession {
  roots: string[];
  activeRoot: string | null;
}

/** Minimal storage surface (subset of DOM `Storage`; injectable in tests). */
interface SessionStorage {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
}

/** Optional behavior for {@link TabStore.openTab}. */
export interface OpenTabOptions {
  /**
   * Focus the tab after opening (default `true`). Session restore passes
   * `false` so parallel opens don't fight over the focused tab.
   */
  activate?: boolean;
  /**
   * Strip position for a newly created tab (default: append at the end).
   * Ignored when the open dedupes into an existing tab. Session restore
   * passes the stored index so resolve order can't reshuffle the strip.
   */
  index?: number;
  /**
   * Persist recents + session after opening (default `true`). Session restore
   * passes `false` and persists once when the batch settles.
   */
  persist?: boolean;
  /**
   * Canonical repository grouping key when the caller already knows it
   * (Overview member, Hosts panel): dedupes into the existing Tab for
   * that Repository — switching its Host — instead of opening a new Tab
   * (ADR 0009 one-tab-per-Repository).
   */
  repositoryKey?: string | null;
}

/** Returns `localStorage` when available, else `null` (never throws). */
function defaultSessionStorage(): SessionStorage | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

/** Parses persisted session JSON; drops anything malformed. */
export function parseStoredSession(raw: string | null): StoredSession {
  if (!raw) return { roots: [], activeRoot: null };
  try {
    const parsed: unknown = JSON.parse(raw);
    if (typeof parsed !== "object" || parsed === null) {
      return { roots: [], activeRoot: null };
    }
    const obj = parsed as Record<string, unknown>;
    const roots = Array.isArray(obj.roots)
      ? obj.roots.filter((r): r is string => typeof r === "string" && r.length > 0)
      : [];
    const activeRoot =
      typeof obj.activeRoot === "string" && obj.activeRoot.length > 0
        ? obj.activeRoot
        : null;
    return { roots, activeRoot };
  } catch {
    return { roots: [], activeRoot: null };
  }
}

export class TabStore {
  /** Open tabs, in strip order. */
  tabs: Tab[] = $state([]);
  /** `Tab.id` of the focused tab, or `null` when nothing is open. */
  activeId: string | null = $state(null);
  /**
   * True from construction until {@link restoreSession} settles. The shell
   * uses it to hold the launch view instead of flashing the recents list
   * while the stored repository is still opening.
   */
  restoring: boolean = $state(false);
  /** First root the launch restore focuses (for the launch hint). */
  restoreRoot: string | null = $state(null);
  /**
   * True while the recent-repositories home is shown even though tabs are
   * open (the top-bar home button). Cleared by any tab activation.
   */
  recentsOpen: boolean = $state(false);

  readonly #recents: RecentRepoStore;
  readonly #sessionStorage: SessionStorage | null;

  /**
   * Per-repo status refresh cycle (coalesces event bursts). `paths` is the
   * incremental batch queued for the NEXT fetch (`null` = full rescan): a
   * coalesced path batch unions into it, a coalesced full request resets it.
   */
  readonly #statusRefresh = new Map<
    RepoId,
    { again: boolean; paths: Set<string> | null; promise: Promise<void> }
  >();

  /**
   * In-flight Host switch per tab ({@link TabStore.switchTabHost}): a
   * second pick on the same tab chains onto it instead of racing it.
   * Keyed by the tab object — its repo id changes mid-switch.
   */
  readonly #switching = new WeakMap<Tab, Promise<Tab>>();

  constructor(
    recents: RecentRepoStore = recentRepos,
    sessionStorage: SessionStorage | null = defaultSessionStorage(),
  ) {
    this.#recents = recents;
    this.#sessionStorage = sessionStorage;
    // Decide before the first render (onMount runs after paint): a stored
    // session means the shell starts in the launch view, not on home.
    const stored = parseStoredSession(
      this.#sessionStorage?.getItem(SESSION_STORAGE_KEY) ?? null,
    );
    this.restoring = stored.roots.length > 0;
    this.restoreRoot = stored.activeRoot ?? stored.roots[0] ?? null;
  }

  /**
   * Popout windows render one panel and never run {@link restoreSession};
   * this clears the constructor's launch-hold so their `restoring` (and
   * any `launching` derivation off it) cannot wedge at `true` forever.
   */
  skipRestore(): void {
    this.restoring = false;
    this.restoreRoot = null;
  }

  /** The currently active tab, or `null`. */
  get active(): Tab | null {
    return this.tabs.find((tab) => tab.id === this.activeId) ?? null;
  }

  /** Canonical root for a tab id (`undefined` when not open). */
  rootFor(id: string): string | undefined {
    return this.tabs.find((tab) => tab.id === id)?.root;
  }

  /**
   * Re-points `tab` at another Checkout of the same Repository (ADR
   * 0009 Host switching / duplicate merge): swaps the backend identity
   * (repo id, root, Host/Session binding), evicts the old repo id's
   * per-repo caches + terminals, resets status, and bumps generation
   * so every reader re-derives. The caller has already attached to the
   * target (attach-first) — this never touches the target backend.
   */
  #retargetTab(tab: Tab, next: TabCheckoutFields): void {
    const entry = tab as TabEntry;
    const oldId = entry.id;
    const oldRoot = entry.root;
    layouts.carryLayout(oldRoot, next.root);
    const wasActive = this.activeId === oldId;
    if (oldId !== next.id) {
      // Evictors first, while the tab still answers to `oldId` and
      // `activeId` still points at it: `active` must never resolve to
      // null mid-retarget. (It did: `activeId` was flipped to the new
      // id before `entry.id` caught up, a flush landing in between
      // made App's `active` null, and a lazy prop getter (`active.id`
      // in RepoView's teardown chain) threw, wedging the whole flush —
      // the workspace kept the old host's DOM until a full reload.)
      runRepoEvictors(oldId);
      terminals.dispose(oldId);
      opStore.clearLogs(oldId);
      opStore.clearHistory(oldId);
      opStore.clearUndo(oldId);
      evictFileIndex(oldId);
      workspaceSession.forget(oldRoot);
      hiddenPending.delete(oldId);
      this.#statusRefresh.delete(oldId);
    }
    // Plain-field identity swap + the `activeId` flip in ONE
    // uninterrupted segment (no calls between): at every observable
    // instant `activeId` matches `entry.id`.
    entry.id = next.id;
    entry.root = next.root;
    entry.name = next.name;
    entry.deviceId = next.deviceId;
    entry.hostId = next.hostId;
    entry.checkoutId = next.checkoutId;
    entry.sessionId = next.sessionId;
    entry.checkoutPath = next.checkoutPath;
    entry.repositoryKey = next.repositoryKey;
    entry.repositoryDisplayName = next.repositoryDisplayName;
    if (wasActive && oldId !== next.id) this.activeId = next.id;
    // Reactive resets last, once the identity is consistent.
    entry.status = null;
    entry.statusError = null;
    entry.openError = null;
    entry.generation++;
  }

  /** Snapshot of a tab's active-Checkout fields for retargeting. */
  #fieldsOf(tab: Tab): TabCheckoutFields {
    return {
      id: tab.id,
      root: tab.root,
      name: tab.name,
      deviceId: tab.deviceId ?? null,
      hostId: tab.hostId ?? null,
      checkoutId: tab.checkoutId ?? null,
      sessionId: tab.sessionId ?? null,
      checkoutPath: tab.checkoutPath ?? null,
      repositoryKey: tab.repositoryKey ?? null,
      repositoryDisplayName: tab.repositoryDisplayName ?? null,
    };
  }

  /**
   * Removes a tab record without closing its backend repo (the repo
   * ownership moved to another tab during a merge/switch). With
   * `disposeRepo`, the tab's own repo caches + terminals are torn down.
   */
  #removeTabRecord(tab: Tab, disposeRepo: boolean): void {
    if (disposeRepo) {
      hiddenPending.delete(tab.id);
      runRepoEvictors(tab.id);
      terminals.dispose(tab.id);
      opStore.clearLogs(tab.id);
      opStore.clearHistory(tab.id);
      opStore.clearUndo(tab.id);
      evictFileIndex(tab.id);
      workspaceSession.forget(tab.root);
    }
    const index = this.tabs.indexOf(tab);
    if (index >= 0) this.tabs.splice(index, 1);
    if (this.activeId === tab.id) this.activeId = null;
  }

  /**
   * Best-effort repository-identity attach for local/device tabs
   * (ADR 0009): derives the grouping key from the Checkout's remotes
   * (a local summary's `remote_url`; a Device Checkout's remotes read
   * over its SSH session, Phase 2) and, when another open tab already
   * carries that key, merges — switching the older tab to this tab's
   * Checkout and dropping this record (its repo id transfers). The
   * derived identity is recorded in the Client identity cache so
   * later opens/grouping never re-fetch it. Host tabs need nothing
   * (identity arrives with `session.open`). Never throws.
   */
  async #attachRepositoryIdentity(tab: Tab): Promise<void> {
    if (tab.hostId) return;
    // The lookup awaits a round-trip: a tab that was retargeted to
    // another Checkout meanwhile (ADR 0009 switch) must not receive the
    // OLD Checkout's identity under its NEW root — that poisoned the
    // identity cache and grouped unrelated Checkouts together.
    const id = tab.id;
    const root = tab.root;
    const unchanged = (): boolean =>
      tab.id === id && tab.root === root && this.tabs.includes(tab);
    try {
      // Cache first: an identity recorded by an earlier sighting of
      // this root applies instantly, no fetch.
      const cached = repositoryIdentityCache.identityFor(root);
      if (cached) {
        if (tab.repositoryKey) return;
        this.#applyTabIdentity(tab, cached);
        return;
      }
      // Switching machines carries the group key, but this new device
      // path still needs its own cache record to remain a switch target.
      if (tab.repositoryKey && !tab.deviceId) return;
      const identity = tab.deviceId
        ? await this.#deviceTabIdentity(tab)
        : await this.#localTabIdentity(tab);
      if (!identity || !unchanged()) return;
      if (tab.repositoryKey && tab.repositoryKey !== groupingKeyOf(identity)) return;
      repositoryIdentityCache.record(tab.root, identity);
      if (!tab.repositoryKey) this.#applyTabIdentity(tab, identity);
    } catch (err) {
      // Grouping identity is best-effort; the tab works ungrouped.
    }
  }

  /** A local tab's identity from its read-only summary's remote URL. */
  async #localTabIdentity(
    tab: Tab,
  ): Promise<RepositoryIdentity | null> {
    const { repoSummary } = await import("$lib/ipc/client");
    if (typeof repoSummary !== "function") return null;
    const summary = await repoSummary(tab.checkoutPath ?? tab.root);
    if (!summary?.remote_url) return null;
    return identityFromRemotes([{ name: "origin", url: summary.remote_url }]);
  }

  /**
   * A Device tab's identity from the remotes read on the device
   * (`device_repo_remotes`, Phase 2). Resolved dynamically like
   * `repoSummary` above: mocked-client suites predate the export.
   */
  async #deviceTabIdentity(
    tab: Tab,
  ): Promise<RepositoryIdentity | null> {
    const parsed = parseSshUri(tab.root);
    if (!parsed) return null;
    const { deviceRepoRemotes } = await import("$lib/ipc/client");
    if (typeof deviceRepoRemotes !== "function") return null;
    const remotes = await deviceRepoRemotes(parsed.deviceId, parsed.path);
    return identityFromRemotes(remotes ?? []);
  }

  /**
   * Stamps `identity`'s grouping key onto `tab`, merging into an
   * older duplicate tab when one already carries the key (the older
   * tab is retargeted to `tab`'s Checkout; `tab`'s record drops and
   * its repo id transfers).
   */
  #applyTabIdentity(
    tab: Tab,
    identity: RepositoryIdentity,
  ): void {
    const key = groupingKeyOf(identity);
    if (!key) return;
    tab.repositoryKey = key;
    tab.repositoryDisplayName = identity.display_name;
    const dup = this.tabs.find(
      (t) => t !== tab && t.repositoryKey === key && t.openError === null,
    );
    if (dup) {
      this.#retargetTab(dup, this.#fieldsOf(tab));
      this.#removeTabRecord(tab, false);
      this.#persistSession();
      void this.refreshStatus(dup.id);
    }
  }

  /**
   * Best-effort `session.detach` for a Host Session a tab has left
   * (presence cleanup — the Session lives Host-side either way). Dynamic
   * import like the open path (the hosts surface is desktop-only and
   * must not load in mocked-tab suites). Never throws.
   */
  async #detachHostSession(hostId: string, sessionId: string): Promise<void> {
    try {
      const { protocolRequest } = await import("$lib/ipc/hosts");
      await protocolRequest(hostId, "session.detach", { sessionId });
    } catch {
      // Presence cleanup is best-effort; the Session lives Host-side.
    }
  }

  /**
   * Ensures a tab's Repository grouping identity is attached (ADR 0009):
   * the Host switcher calls this on mount/repo-change so a tab whose
   * fire-and-forget attach raced (or failed transiently) still lists its
   * sibling Hosts instead of silently showing only itself. No-op when
   * the identity is known or the tab is gone; never throws.
   */
  async ensureRepositoryIdentity(id: RepoId): Promise<void> {
    const tab = this.tabs.find((entry) => entry.id === id);
    if (!tab || tab.repositoryKey || tab.hostId) return;
    await this.#attachRepositoryIdentity(tab);
  }

  /**
   * Records an explicit open in the recents list AND clears any Overview
   * library exclusion for the root: opening a repository is the explicit
   * re-add that ends a removal. Session restore (`persist: false`) never
   * reaches this, so exclusions survive relaunches. Every explicit-open
   * path routes through here alongside the session write.
   */
  #addRecent(path: string): void {
    this.#recents.add(path);
    libraryExclusions.forget(path);
  }

  /** Writes the current open-tab roots + focused root to storage. */
  #persistSession(): void {
    if (!this.#sessionStorage) return;
    try {
      const session: StoredSession = {
        roots: this.tabs.map((tab) => tab.root),
        activeRoot: this.active?.root ?? null,
      };
      this.#sessionStorage.setItem(SESSION_STORAGE_KEY, JSON.stringify(session));
    } catch {
      // Storage may be full or unavailable; the session stays in memory.
    }
  }

  /**
   * Reopens the last session's tabs (launch restore): opens every stored
   * root in parallel (folders that vanished are skipped silently) and
   * focuses the stored active root the moment its own open resolves, so
   * the previously-focused repository is the first full view. Tabs insert
   * at their stored strip position, so resolve order never reshuffles the
   * strip. Tabs opened before this call (CLI arg / deep link) are kept and
   * deduped by root.
   *
   * With the "Open favorite repos on launch" setting on, up to five
   * favorites not already open join the restored strip afterwards (best
   * effort — vanished folders skip silently). Failures never throw.
   */
  async restoreSession(): Promise<void> {
    const session = parseStoredSession(
      this.#sessionStorage?.getItem(SESSION_STORAGE_KEY) ?? null,
    );
    if (session.roots.length === 0) {
      await this.#openFavoritesOnLaunch(false);
      this.restoring = false;
      if (this.tabs.length > 0) this.#persistSession();
      return;
    }
    this.restoring = true;
    const positions = new Map<RepoId, number>();
    try {
      await Promise.all(
        session.roots.map((root, index) =>
          this.openTab(root, { activate: false, index, persist: false })
            .then((tab) => {
              positions.set(tab.id, Math.min(index, positions.get(tab.id) ?? index));
              if (root === session.activeRoot && this.activeId === null) {
                this.activeId = tab.id;
              }
            })
            .catch(() => {
              // Folder deleted/moved since the last run — skip it.
            }),
        ),
      );
    } finally {
      if (positions.size > 0) {
        this.tabs.sort(
          (a, b) =>
            (positions.get(a.id) ?? session.roots.length) -
            (positions.get(b.id) ?? session.roots.length),
        );
      }
      // The stored active root may not have come back (deleted/moved): fall
      // back to the first restored tab instead of landing on the home view.
      if (this.active === null && this.tabs.length > 0) {
        this.activeId = this.tabs[0]!.id;
      }
      await this.#openFavoritesOnLaunch(false);
      this.restoring = false;
      this.restoreRoot = null;
      this.#persistSession();
    }
  }

  /**
   * The favorites half of {@link restoreSession}: opens the first
   * {@link FAVORITES_LAUNCH_CAP} favorite roots that have no tab yet
   * (deduped against the just-restored session, path-normalized), never
   * changing focus. No-op unless the setting is on; open failures (folder
   * vanished) are swallowed like session roots are.
   */
  async #openFavoritesOnLaunch(persist = true): Promise<void> {
    if (!appSettings.openFavoritesOnLaunch) return;
    const openRoots = new Set(this.tabs.map((tab) => tab.root.toLowerCase()));
    const pending = favoriteRepos
      .launchList(FAVORITES_LAUNCH_CAP)
      .filter((root) => !openRoots.has(root.toLowerCase()));
    for (const root of pending) {
      await this.openTab(root, { activate: false, persist }).catch(() => {
        // Folder deleted/moved — skip silently, like session roots.
      });
    }
  }

  /**
   * Opens `path` as a repository tab: adds it, activates it and records it
   * in the recents store. Opening a root that already has a tab just
   * focuses that tab (matched by exact path first, then by the canonical
   * root the backend returns). Rejects (IpcError) when the backend refuses
   * the open.
   *
   * `ssh://<device-id>/<path>` URIs (remote tabs, also what the recents
   * list persists) route through {@link openRemoteTab}.
   *
   * The first `repo_status` snapshot is fetched in the background: the tab
   * renders immediately with `status: null` and the snapshot swaps in via
   * reactivity (awaiting it here serialized session restore behind a full
   * working-copy scan per tab).
   */
  async openTab(path: string, options: OpenTabOptions = {}): Promise<Tab> {
    const remote = parseSshUri(path);
    if (remote) return this.openRemoteTab(remote.deviceId, remote.path, options);
    const host = parseHostUri(path);
    if (host) return this.openHostTab(host.hostId, host.path, options);
    const activate = options.activate ?? true;
    const persist = options.persist ?? true;
    // One tab per Repository (ADR 0009): a caller that already knows the
    // grouping key switches the existing tab to this (local) Checkout.
    if (options.repositoryKey) {
      const existing = this.tabs.find(
        (t) => t.repositoryKey === options.repositoryKey && t.openError === null,
      );
      if (existing) {
        const switched = await this.switchTabHost(existing.id, { hostId: null, path });
        if (activate) {
          this.activeId = switched.id;
          this.#leaveOverview();
        }
        return switched;
      }
    }
    const byPath = this.tabs.find((tab) => tab.root === path);
    if (byPath) {
      if (activate) {
        this.activeId = byPath.id;
        this.#leaveOverview();
      }
      if (persist) {
        this.#addRecent(path);
        this.#persistSession();
      }
      return byPath;
    }

    const info = await openRepo(path);

    const byRoot = this.tabs.find((tab) => tab.root === info.root);
    if (byRoot) {
      if (activate) {
        this.activeId = byRoot.id;
        this.#leaveOverview();
      }
      if (persist) {
        this.#addRecent(path);
        this.#persistSession();
      }
      return byRoot;
    }

    const tab: Tab = new TabEntry({
      id: info.repo_id,
      name: info.name,
      root: info.root,
      status: null,
      statusError: null,
      generation: 0,
      deviceId: null,
      openError: null,
      checkoutPath: info.root,
      repositoryKey: options.repositoryKey ?? null,
    });
    const at = Math.min(options.index ?? this.tabs.length, this.tabs.length);
    this.tabs.splice(at, 0, tab);
    if (activate) {
      this.activeId = tab.id;
      this.#leaveOverview();
    }
    if (persist) {
      this.#addRecent(path);
      this.#persistSession();
    }

    // Populate the status stub in the background; failures are non-fatal
    // (logged inside, and `refreshStatus` never throws).
    void this.refreshStatus(tab.id);
    void this.#attachRepositoryIdentity(tab);
    return tab;
  }

  /**
   * Opens a repository that lives on a device as a normal tab: calls
   * `remote_repo_open` and mirrors {@link openTab} (dedupe, activate,
   * recents). The tab is keyed by the `ssh://` URI (`root`), so the
   * recents list and the persisted session round-trip it unchanged.
   *
   * Unlike {@link openTab} this NEVER throws for backend failures: an
   * unknown/offline device (or a vanished path) opens the tab in an
   * offline state (`openError` set, `id` = the URI) with the entry kept in
   * the strip — {@link retryRemoteTab} re-runs the open from the Retry
   * affordance the shell renders for it.
   */
  async openRemoteTab(
    deviceId: string,
    path: string,
    options: OpenTabOptions = {},
  ): Promise<Tab> {
    const activate = options.activate ?? true;
    const persist = options.persist ?? true;
    const uri = sshUri(deviceId, path);
    const byUri = this.tabs.find((tab) => tab.root === uri);
    if (byUri && byUri.openError === null) {
      if (activate) {
        this.activeId = byUri.id;
        this.#leaveOverview();
      }
      if (persist) {
        this.#addRecent(uri);
        this.#persistSession();
      }
      return byUri;
    }

    // One tab per Repository (ADR 0009 Phase 2): when the caller — or
    // the Client identity cache — already knows this Checkout's
    // grouping key and a tab carries it, switch that tab here instead
    // of opening a second one. A failed switch falls through to the
    // never-throws open below (which lands the offline tab).
    const knownIdentity = repositoryIdentityCache.identityFor(uri);
    const knownKey = options.repositoryKey ?? groupingKeyOf(knownIdentity);
    if (knownKey) {
      const existing = this.tabs.find(
        (t) => t.repositoryKey === knownKey && t.openError === null,
      );
      if (existing) {
        try {
          const switched = await this.switchTabHost(existing.id, {
            hostId: null,
            deviceId,
            path,
            repositoryKey: knownKey,
          });
          if (activate) {
            this.activeId = switched.id;
            this.#leaveOverview();
          }
          return switched;
        } catch {
          // Fall through: the plain open below preserves the
          // never-throws/offline-tab contract.
        }
      }
    }

    try {
      const info = await remoteRepoOpen(deviceId, path);
      const tab: Tab = new TabEntry({
        id: info.repo_id,
        name: knownIdentity?.display_name ?? info.name,
        root: uri,
        status: null,
        statusError: null,
        generation: 0,
        deviceId,
        openError: null,
        checkoutPath: path,
        repositoryKey: knownKey,
        repositoryDisplayName: knownIdentity?.display_name ?? null,
      });
      // Re-find after the await: a concurrent open of the same URI (e.g. a
      // double-clicked Retry) may have replaced or opened the tab while
      // this call was in flight. The stale pre-await reference would make
      // `indexOf` return -1 and `splice(-1, 1, …)` delete an unrelated
      // tab — re-finding by root (like {@link openTab}) keeps the strip
      // consistent. A tab that is already open wins; just activate it.
      const existing = this.tabs.find((t) => t.root === uri);
      if (existing && existing.openError === null) {
        if (activate) {
          this.activeId = existing.id;
          this.#leaveOverview();
        }
        if (persist) {
          this.#addRecent(uri);
          this.#persistSession();
        }
        return existing;
      }
      if (existing) {
        // Upgrade the offline tab in place: strip position is preserved.
        this.tabs.splice(this.tabs.indexOf(existing), 1, tab);
      } else {
        const at = Math.min(options.index ?? this.tabs.length, this.tabs.length);
        this.tabs.splice(at, 0, tab);
      }
      if (activate) {
        this.activeId = tab.id;
        this.#leaveOverview();
      }
      if (persist) {
        this.#addRecent(uri);
        this.#persistSession();
      }
      void this.refreshStatus(tab.id);
      void this.#attachRepositoryIdentity(tab);
      return tab;
    } catch (err) {
      const message = describeError(err);
      const tab: Tab = new TabEntry({
        id: uri,
        name: remoteRepoName(path),
        root: uri,
        status: null,
        statusError: null,
        generation: 0,
        deviceId,
        openError: message,
        checkoutPath: path,
        repositoryKey: knownKey,
        repositoryDisplayName: knownIdentity?.display_name ?? null,
      });
      // Same re-find as the success path: a concurrent call may have
      // replaced the offline tab while this one was in flight — and if
      // that call succeeded, its open tab must not be clobbered by this
      // call's failure.
      const existing = this.tabs.find((t) => t.root === uri);
      if (existing && existing.openError === null) {
        if (activate) {
          this.activeId = existing.id;
          this.#leaveOverview();
        }
        if (persist) {
          this.#addRecent(uri);
          this.#persistSession();
        }
        return existing;
      }
      if (existing) {
        this.tabs.splice(this.tabs.indexOf(existing), 1, tab);
      } else {
        const at = Math.min(options.index ?? this.tabs.length, this.tabs.length);
        this.tabs.splice(at, 0, tab);
      }
      if (activate) {
        this.activeId = tab.id;
        this.#leaveOverview();
      }
      if (persist) {
        this.#addRecent(uri);
        this.#persistSession();
      }
      return tab;
    }
  }

  /**
   * Re-runs the remote open for an offline tab (`Retry` affordance).
   * No-op for unknown or already-open roots.
   */
  async retryRemoteTab(uri: string): Promise<void> {
    const parsed = parseSshUri(uri);
    if (!parsed) return;
    const tab = this.tabs.find((entry) => entry.root === uri);
    if (!tab || tab.openError === null) return;
    await this.openRemoteTab(parsed.deviceId, parsed.path);
  }

  /**
   * Opens a Checkout on a paired Host as a normal tab (ADR 0009):
   * `session.open` on that Host (dynamic import — the hosts surface is
   * desktop-only and must not load in mocked-tab suites), then a tab
   * bound to the returned Session. Commands for this tab route to the
   * Host via the resolver registered below. One tab per Repository: if
   * the Checkout's identity matches an existing tab's repository key,
   * that tab is retargeted to this Host instead of a new tab opening.
   *
   * Like {@link openRemoteTab}, failures never throw: an unreachable
   * Host opens an offline tab (`openError`, `id` = the `host://` URI)
   * that {@link retryHostTab} re-runs.
   */
  async openHostTab(
    hostId: string,
    path: string,
    options: OpenTabOptions = {},
  ): Promise<Tab> {
    const activate = options.activate ?? true;
    const persist = options.persist ?? true;
    const uri = hostUri(hostId, path);
    const byUri = this.tabs.find((tab) => tab.root === uri);
    if (byUri && byUri.openError === null) {
      if (activate) {
        this.activeId = byUri.id;
        this.#leaveOverview();
      }
      if (persist) {
        this.#addRecent(uri);
        this.#persistSession();
      }
      return byUri;
    }

    const activateTab = (tab: Tab): void => {
      if (activate) {
        this.activeId = tab.id;
        this.#leaveOverview();
      }
      if (persist) {
        this.#addRecent(uri);
        this.#persistSession();
      }
    };

    try {
      const { hostOpenSession } = await import("$lib/ipc/hosts");
      const opened = await hostOpenSession(hostId, path);
      const checkout = opened.checkout;
      const identity = checkout.identity ?? null;
      const repositoryKey =
        groupingKeyOf(identity) ?? options.repositoryKey ?? null;
      const fields: TabCheckoutFields = {
        id: opened.repoInfo.repo_id,
        root: uri,
        name: identity?.display_name ?? opened.repoInfo.name,
        deviceId: null,
        hostId,
        checkoutId: checkout.checkout_id,
        sessionId: opened.sessionId,
        checkoutPath: checkout.path,
        repositoryKey,
        repositoryDisplayName: identity?.display_name ?? null,
      };
      const dup = repositoryKey
        ? this.tabs.find(
            (t) => t.repositoryKey === repositoryKey && t.openError === null,
          )
        : undefined;
      // Re-find after the awaits (like {@link openRemoteTab}): the tab
      // captured before `session.open` may have been closed or replaced
      // while it was in flight — and the old code spliced by that stale
      // reference, so once it was gone `indexOf` answered -1 and the
      // splice deleted the strip's LAST tab instead. A tab that finished
      // opening meanwhile wins; the Session this call opened is redundant
      // and is released (unless the Host handed back the very same one).
      const existing = this.tabs.find((t) => t.root === uri);
      if (existing && existing.openError === null) {
        activateTab(existing);
        if (existing.sessionId !== opened.sessionId) {
          void this.#detachHostSession(hostId, opened.sessionId);
        }
        return existing;
      }
      if (dup) {
        const previous = { hostId: dup.hostId, sessionId: dup.sessionId };
        this.#retargetTab(dup, fields);
        // This URI's offline placeholder (Retry stub) is superseded by
        // the merge — drop it, or Retry would reopen onto `dup` forever.
        if (existing) this.#removeTabRecord(existing, false);
        activateTab(dup);
        if (
          previous.hostId &&
          previous.sessionId &&
          previous.sessionId !== fields.sessionId
        ) {
          void this.#detachHostSession(previous.hostId, previous.sessionId);
        }
        void this.refreshStatus(dup.id);
        return dup;
      }
      const tab: Tab = new TabEntry({
        ...fields,
        status: null,
        statusError: null,
        generation: 0,
        openError: null,
      });
      if (existing) {
        this.tabs.splice(this.tabs.indexOf(existing), 1, tab);
      } else {
        const at = Math.min(options.index ?? this.tabs.length, this.tabs.length);
        this.tabs.splice(at, 0, tab);
      }
      activateTab(tab);
      void this.refreshStatus(tab.id);
      return tab;
    } catch (err) {
      const tab: Tab = new TabEntry({
        id: uri,
        name: remoteRepoName(path),
        root: uri,
        status: null,
        statusError: null,
        generation: 0,
        deviceId: null,
        openError: describeError(err),
        hostId,
        checkoutPath: path,
        repositoryKey: options.repositoryKey ?? null,
      });
      const existing = this.tabs.find((t) => t.root === uri);
      if (existing && existing.openError === null) {
        activateTab(existing);
        return existing;
      }
      if (existing) {
        this.tabs.splice(this.tabs.indexOf(existing), 1, tab);
      } else {
        const at = Math.min(options.index ?? this.tabs.length, this.tabs.length);
        this.tabs.splice(at, 0, tab);
      }
      activateTab(tab);
      return tab;
    }
  }

  /** Re-runs the Host open for an offline `host://` tab. */
  async retryHostTab(uri: string): Promise<void> {
    const parsed = parseHostUri(uri);
    if (!parsed) return;
    const tab = this.tabs.find((entry) => entry.root === uri);
    if (!tab || tab.openError === null) return;
    await this.openHostTab(parsed.hostId, parsed.path);
  }

  /**
   * Switches a tab to another machine's Checkout of the same
   * Repository (ADR 0009 "Run on"): attach-first — the target
   * `session.open` (or local `repo_open`) must succeed before the tab
   * is retargeted, so a failure leaves the tab exactly as it was. The
   * previous Host Session is detached best-effort afterwards (it lives
   * on Host-side either way). `target.hostId === null` means the Local
   * Host / this machine's own engine.
   *
   * Switches are serialized per tab. Two picks in quick succession used
   * to race: both awaited their attach against the fields the tab had
   * BEFORE the first pick landed, so the slower one detached a Session
   * the tab had already left and retargeted from a stale snapshot — the
   * tab ended up wherever the last-RESOLVING (not last-picked) attach
   * pointed. Chained, the later pick starts from the settled state.
   */
  async switchTabHost(id: RepoId, target: HostSwitchTarget): Promise<Tab> {
    const tab = this.tabs.find((entry) => entry.id === id);
    if (!tab) throw new Error("tab not open");
    const queued = (this.#switching.get(tab) ?? Promise.resolve())
      // A failed earlier switch must not fail this one: it starts from
      // whatever the tab is now.
      .catch(() => undefined)
      .then(() => this.#switchTabHost(tab, target));
    this.#switching.set(tab, queued);
    try {
      return await queued;
    } finally {
      if (this.#switching.get(tab) === queued) this.#switching.delete(tab);
    }
  }

  /** {@link switchTabHost} body, run with no other switch on `tab` in flight. */
  async #switchTabHost(tab: Tab, target: HostSwitchTarget): Promise<Tab> {
    // No await between an attach settling and the tab moving (below):
    // a tab closed mid-attach fails fast instead of being retargeted
    // back into existence, and its freshly opened Session is released.
    const open = (): boolean => this.tabs.includes(tab);
    if (!open()) throw new Error("tab not open");
    const currentPath =
      tab.checkoutPath ??
      (tab.deviceId ? (parseSshUri(tab.root)?.path ?? tab.root) : tab.root);
    const currentDeviceId =
      tab.deviceId ?? parseSshUri(tab.root)?.deviceId ?? null;
    const targetDeviceId = target.deviceId ?? null;
    if (
      tab.hostId === (target.hostId ?? null) &&
      currentDeviceId === targetDeviceId &&
      currentPath === target.path
    ) {
      return tab;
    }

    // The Session the tab is LEAVING, captured right before it moves —
    // after the attach settled, so a switch queued behind another
    // detaches that switch's result, not the one from before it.
    let leaving: { hostId: string | null; sessionId: string | null } = {
      hostId: tab.hostId ?? null,
      sessionId: tab.sessionId ?? null,
    };
    const detachOld = (): Promise<void> =>
      leaving.hostId && leaving.sessionId
        ? this.#detachHostSession(leaving.hostId, leaving.sessionId)
        : Promise.resolve();

    // Merge into an already-open tab for the target Checkout: this tab's
    // record drops (its layout carries over) and the other tab
    // activates. Synchronous — see `open` above. The caller awaits the
    // old Session's detach afterwards: the switch resolves once it is
    // released.
    const activateExisting = (other: Tab, refresh: boolean): Tab => {
      layouts.carryLayout(tab.root, other.root);
      this.#removeTabRecord(tab, true);
      this.activeId = other.id;
      this.#leaveOverview();
      this.#addRecent(other.root);
      this.#persistSession();
      if (refresh) void this.refreshStatus(other.id);
      return other;
    };

    if (target.hostId === null && !targetDeviceId) {
      const info = await openRepo(target.path);
      if (!open()) throw new Error("tab not open");
      const other = this.tabs.find((t) => t !== tab && t.root === info.root);
      if (other) {
        const merged = activateExisting(other, true);
        await detachOld();
        return merged;
      }
      leaving = { hostId: tab.hostId ?? null, sessionId: tab.sessionId ?? null };
      this.#retargetTab(tab, {
        id: info.repo_id,
        root: info.root,
        name: tab.repositoryDisplayName ?? info.name,
        deviceId: null,
        hostId: null,
        checkoutId: null,
        sessionId: null,
        checkoutPath: info.root,
        repositoryKey: tab.repositoryKey ?? null,
        repositoryDisplayName: tab.repositoryDisplayName ?? null,
      });
      this.#addRecent(info.root);
      await detachOld();
    } else if (!targetDeviceId) {
      const { hostOpenSession } = await import("$lib/ipc/hosts");
      const opened = await hostOpenSession(target.hostId!, target.path);
      if (!open()) {
        // Nobody owns this Session anymore — release it instead of
        // leaving a presence entry on the Host.
        await this.#detachHostSession(target.hostId!, opened.sessionId);
        throw new Error("tab not open");
      }
      const identity = opened.checkout.identity ?? null;
      const uri = hostUri(target.hostId!, opened.checkout.path);
      const other = this.tabs.find(
        (t) => t !== tab && t.root === uri && t.openError === null,
      );
      if (other) {
        const merged = activateExisting(other, false);
        // `other` keeps its own Session: the one this attach opened is
        // redundant (unless the Host handed back the very same one).
        if (opened.sessionId !== other.sessionId) {
          await this.#detachHostSession(target.hostId!, opened.sessionId);
        }
        await detachOld();
        return merged;
      }
      leaving = { hostId: tab.hostId ?? null, sessionId: tab.sessionId ?? null };
      this.#retargetTab(tab, {
        id: opened.repoInfo.repo_id,
        root: uri,
        name: identity?.display_name ?? opened.repoInfo.name,
        deviceId: null,
        hostId: target.hostId,
        checkoutId: opened.checkout.checkout_id,
        sessionId: opened.sessionId,
        checkoutPath: opened.checkout.path,
        repositoryKey: groupingKeyOf(identity) ?? tab.repositoryKey ?? null,
        repositoryDisplayName: identity?.display_name ?? tab.repositoryDisplayName ?? null,
      });
      this.#addRecent(uri);
      await detachOld();
    } else {
      // Legacy Device target (ADR 0009 Phase 2): attach-first via
      // `remote_repo_open` — it must succeed before the tab moves, so
      // a failed switch (offline device) leaves the tab untouched.
      const info = await remoteRepoOpen(targetDeviceId, target.path);
      if (!open()) {
        closeRepo(info.repo_id).catch(() => {
          // Best-effort; the poller tolerates an abandoned repo.
        });
        throw new Error("tab not open");
      }
      const uri = sshUri(targetDeviceId, target.path);
      const identity = repositoryIdentityCache.identityFor(uri);
      const other = this.tabs.find(
        (t) => t !== tab && t.root === uri && t.openError === null,
      );
      if (other) {
        const merged = activateExisting(other, true);
        // The tab this open just created is a duplicate of `other`'s
        // repo: close it (unless the backend handed back `other`'s own
        // repo id) so the Device poller doesn't linger.
        if (info.repo_id !== other.id) {
          try {
            await closeRepo(info.repo_id);
          } catch {
            // Best-effort; the poller tolerates an abandoned repo.
          }
        }
        await detachOld();
        return merged;
      }
      leaving = { hostId: tab.hostId ?? null, sessionId: tab.sessionId ?? null };
      this.#retargetTab(tab, {
        id: info.repo_id,
        root: uri,
        name: identity?.display_name ?? info.name,
        deviceId: targetDeviceId,
        hostId: null,
        checkoutId: null,
        sessionId: null,
        checkoutPath: target.path,
        repositoryKey:
          groupingKeyOf(identity) ??
          target.repositoryKey ??
          tab.repositoryKey ??
          null,
        repositoryDisplayName:
          identity?.display_name ?? tab.repositoryDisplayName ?? null,
      });
      this.#addRecent(uri);
      // Learn/record this Device Checkout's identity when uncached
      // (best-effort; merges into a duplicate tab if one appears).
      void this.#attachRepositoryIdentity(tab);
      await detachOld();
    }
    // The detach above awaited: a tab closed meanwhile must not be handed
    // back (callers activate what this resolves with).
    if (!open()) throw new Error("tab not open");
    this.#persistSession();
    void this.refreshStatus(tab.id);
    return tab;
  }

  /**
   * Closes a tab: notifies the backend, removes the tab, and — when the
   * closed tab was active — activates its neighbor (left preferred, then
   * right, else nothing). Backend close failures still remove the tab.
   *
   * Terminal teardown happens HERE (the single close choke point), not
   * only in RepoView's unmount: switching tabs reuses the RepoView
   * instance, so closing a background tab (or the active tab, whose
   * neighbor activation keeps the component mounted) never unmounted
   * anything — the shell kept running until app exit, violating the M5
   * contract ("the FE must `pty_kill` each terminal panel's session when
   * its tab closes"). `dispose` is a no-op for repos without a session.
   *
   * The same choke point drops the per-repo panel caches: the eviction
   * registry (`$lib/state/repoEvictors`) fans out to every store that
   * registered a per-repo eviction (conflicts banner, stats heatmap,
   * detected projects, …), followed here by the op-store hook log and
   * completed-op history, QuickOpen's file index, and the root-keyed
   * persisted workspace session (only the closing tab knows the
   * repoId → root mapping, so it stays a direct call). Cached state must
   * not outlive its repo and leak into the next open of the same path.
   */
  async closeTab(id: RepoId): Promise<void> {
    if (this.tabs.every((tab) => tab.id !== id)) return;
    // Root lookup before any splice, for the root-keyed evictions below.
    const closing = this.tabs.find((tab) => tab.id === id)!;
    // Paired-Host tab: leave the Host Session cleanly (best-effort —
    // the Session itself lives on Host-side regardless, ADR 0009).
    if (closing.hostId && closing.sessionId) {
      try {
        const { protocolRequest } = await import("$lib/ipc/hosts");
        await protocolRequest(closing.hostId, "session.detach", {
          sessionId: closing.sessionId,
        });
      } catch {
        // Detach is presence cleanup only; never block the close.
      }
    }
    hiddenPending.delete(id);
    runRepoEvictors(id);
    // Ordering-sensitive (the M5 pty_kill contract) — kept special-cased,
    // ahead of the registry fan-out's store teardowns.
    terminals.dispose(id);
    opStore.clearLogs(id);
    opStore.clearHistory(id);
    opStore.clearUndo(id);
    evictFileIndex(id);
    workspaceSession.forget(closing.root);
    try {
      await closeRepo(id);
    } catch (err) {
      console.warn(`[tabs] repo_close failed for ${id}:`, err);
    }
    const index = this.tabs.findIndex((tab) => tab.id === id);
    if (index === -1) return;
    this.tabs.splice(index, 1);
    if (this.activeId === id) {
      const neighbor = this.tabs[Math.max(0, index - 1)];
      // Through setActive (after the splice): the neighbor gets the same
      // status refresh + Overview exit as a user click, instead of a bare
      // activeId assignment leaving stale status / a showing Overview.
      if (neighbor) this.setActive(neighbor.id);
      else this.activeId = null;
    }
    this.#persistSession();
  }

  /**
   * Activates a tab (no-op for unknown ids). Leaves the recents home.
   *
   * Also refreshes the newly active tab's status: a background tab keeps
   * the snapshot from when it was last visible, so dirty counts would be
   * stale until some unrelated event refreshed it. Coalesced per repo (a
   * burst of activations shares one fetch), and skipped while an op is
   * busy for the repo — the op completion refreshes status itself (the
   * same rule App.svelte's focus refresh applies).
   *
   * Re-activating the already-active tab is a no-op — no persist write, no
   * refresh — EXCEPT while the Overview/recents home is showing over the
   * tabs: clicking the active tab must still leave the Overview.
   */
  setActive(id: RepoId): void {
    if (!this.tabs.some((tab) => tab.id === id)) return;
    if (
      this.activeId === id &&
      !this.recentsOpen &&
      !overviewStore.enabled
    ) {
      return;
    }
    this.activeId = id;
    this.#leaveOverview();
    this.#persistSession();
    if (!opStore.busy(id)) void this.refreshStatus(id);
  }

  /**
   * Reorders a tab within the strip (drag-and-drop): moves `id` so it lands
   * at `toIndex` — the insertion slot expressed against the strip as it was
   * BEFORE the move (drop "before" tab at index i → i, "after" → i + 1),
   * clamped to the valid range. Moving into its own slot is a no-op, so
   * dropping a tab onto itself (or outside the strip) changes nothing.
   *
   * `activeId` is untouched — reordering never changes focus — and the new
   * order goes through the same `#persistSession` path as open/close, so it
   * survives restart. Remote tabs persist their `ssh://` URI as `root`
   * (like every other tab in `StoredSession.roots`), so they reorder and
   * round-trip identically.
   */
  reorderTab(id: RepoId, toIndex: number): void {
    const from = this.tabs.findIndex((tab) => tab.id === id);
    if (from === -1) return;
    const slot = Math.min(Math.max(toIndex, 0), this.tabs.length);
    const target = slot > from ? slot - 1 : slot;
    if (target === from) return;
    const moved = this.tabs[from]!;
    this.tabs.splice(from, 1);
    this.tabs.splice(target, 0, moved);
    this.#persistSession();
  }

  /**
   * Shows the Overview above the open tabs (nothing is closed) — the old
   * recents home; the persisted overview store carries the same flag.
   */
  showRecentRepos(): void {
    this.recentsOpen = true;
    machineFilesPrefs.setEnabled(false);
    overviewStore.enable();
  }

  /** Returns from the Overview to the active tab. */
  hideRecentRepos(): void {
    this.#leaveOverview();
  }

  /**
   * Asks the tab's workspace view to open (focus) a repo-relative
   * file — Follow-device file mirroring queues the request here;
   * RepoView consumes and clears it.
   */
  requestOpenFile(id: RepoId, path: string): void {
    const tab = this.tabs.find((t) => t.id === id);
    if (tab) tab.pendingFileOpen = path;
  }

  /** Clears a consumed pending-file request (RepoView, after opening). */
  clearPendingFileOpen(id: RepoId): void {
    const tab = this.tabs.find((t) => t.id === id);
    if (tab) tab.pendingFileOpen = null;
  }

  /**
   * Leaves the Overview overlay: both runtime flags clear (the persisted
   * overview `enabled` mirrors `recentsOpen`, so any tab activation /
   * open exits the Overview too). No-op when nothing is showing.
   */
  #leaveOverview(): void {
    const machineOn = machineFilesPrefs.enabled;
    if (!this.recentsOpen && !overviewStore.enabled && !machineOn) return;
    this.recentsOpen = false;
    if (machineOn) machineFilesPrefs.setEnabled(false);
    overviewStore.disable();
  }

  /**
   * Refetches `repo_status` for a tab and swaps in the new status object
   * (fresh reference → rune reactivity). Never throws.
   *
   * `paths` (a watcher batch's changed paths) makes the backend rescan just
   * those paths and merge them into its cached status; omitted = full
   * rescan — what every non-watcher caller (open, activation, post-mutation)
   * and every head-move/full batch gets.
   *
   * Coalesced per repo: a burst of watcher events / post-mutation refreshes
   * shares one fetch, plus at most one trailing fetch when another request
   * arrived while it was running. Merged path batches union their paths;
   * any merged-in full request upgrades the trailing fetch to a full rescan.
   * Callers all resolve once the status they asked for is in (never while a
   * pre-request fetch is still stale).
   */
  async refreshStatus(id: RepoId, paths?: string[]): Promise<void> {
    const pending =
      paths !== undefined && paths.length > 0 ? new Set(paths) : null;
    const running = this.#statusRefresh.get(id);
    if (running) {
      if (!running.again) {
        running.again = true;
        running.paths = pending;
      } else if (pending === null) {
        running.paths = null; // a full rescan subsumes any pending batch
      } else if (running.paths !== null) {
        for (const p of pending) running.paths.add(p);
      }
      return running.promise;
    }
    const state: {
      again: boolean;
      paths: Set<string> | null;
      promise: Promise<void>;
    } = { again: false, paths: pending, promise: Promise.resolve() };
    this.#statusRefresh.set(id, state);
    state.promise = (async () => {
      do {
        state.again = false;
        const tab = this.tabs.find((t) => t.id === id);
        if (!tab) return;
        // Take the queued batch (null = full) before fetching; a request
        // coalescing during the fetch overwrites it for the next round.
        const batch = state.paths;
        state.paths = null;
        try {
          // Show-ignored rides every refresh (task 1.7): the persisted
          // toggle decides whether ignored entries are in the payload.
          const includeIgnored = statusIgnoredPrefs.show;
          const next =
            batch === null
              ? await repoStatus(id, undefined, { includeIgnored })
              : await repoStatus(id, [...batch], { includeIgnored });
          // The tab may have been retargeted to another Host's Checkout
          // while this fetch was in flight (host switch deletes only the
          // coalescing entry, not the in-flight promise): the tab object
          // is the same, so writing `next` now would stamp the OLD
          // Checkout's status onto the new one — the "switch shows the
          // wrong host's state until reload" bug. Discard and let the
          // post-switch refresh (keyed by the new id) land instead.
          if (tab.id !== id) return;
          // Keep the previous object (and its identity) when the rescan
          // found nothing new: an equal swap would invalidate every
          // status reader and twitch the workspace for no visible
          // change. `statusCounts` keys its cache on this identity, so
          // an unchanged refresh also skips the counts refetch.
          if (!repoStatusEqual(tab.status, next)) {
            tab.status = next;
          }
          tab.statusError = null;
        } catch (err) {
          if (tab.id !== id) return; // retargeted mid-flight; see above
          console.warn(`[tabs] repo_status failed for ${id}:`, err);
          // A failed refresh on a loaded tab keeps the previous status
          // (tests pin that); but a repo that has NEVER loaded must not
          // spin forever — surface the error so the shell can offer a
          // Retry instead of an indistinguishable "Loading changes…".
          if (tab.status === null) {
            tab.statusError =
              describeError(err);
          }
        }
      } while (state.again);
    })().finally(() => {
      if (this.#statusRefresh.get(id) === state) {
        this.#statusRefresh.delete(id);
      }
    });
    return state.promise;
  }
}

/** The application-wide tab store. */
export const tabStore = new TabStore();

// Remote routing (ADR 0009): commands whose `repo_id` belongs to a tab
// attached to a paired Host execute on that Host's Session. Registered
// once against the singleton; isolated test stores never activate it
// (routing also requires the real Tauri transport in client.ts).
// Dynamic import for the same partial-mock reason as above.
void import("$lib/ipc/client")
  .then(({ setRemoteRoutingResolver }) => {
    if (typeof setRemoteRoutingResolver !== "function") return;
    setRemoteRoutingResolver((_command, args) => {
      // Transfer commands carry `dest_repo_id`/`source_repo_id` instead of
      // `repo_id` (repo_copy_entries): resolve those too, destination
      // first — a same-Host paste executes on the destination's daemon.
      const targetId =
        typeof args?.repo_id === "string"
          ? args.repo_id
          : typeof args?.dest_repo_id === "string"
            ? args.dest_repo_id
            : typeof args?.source_repo_id === "string"
              ? args.source_repo_id
              : null;
      if (targetId === null) return null;
      const tab = tabStore.tabs.find((entry) => entry.id === targetId);
      if (!tab?.hostId || !tab.sessionId) return null;
      return { hostId: tab.hostId, sessionId: tab.sessionId, repoId: tab.id };
    });
  })
  .catch(() => undefined);

// Standalone function API over the singleton (what components import). --

export function getTabs(): Tab[] {
  return tabStore.tabs;
}

export function getActiveId(): string | null {
  return tabStore.activeId;
}

/** Resolves a tab id to its canonical root path (`undefined` when not open). */
export function repoRootFor(repoId: string): string | undefined {
  return tabStore.rootFor(repoId);
}

export function openTab(path: string, options: OpenTabOptions = {}): Promise<Tab> {
  return tabStore.openTab(path, options);
}

/** Opens a repository on a device (see {@link TabStore.openRemoteTab}). */
export function openRemoteTab(
  deviceId: string,
  path: string,
  options: OpenTabOptions = {},
): Promise<Tab> {
  return tabStore.openRemoteTab(deviceId, path, options);
}

/** Re-runs a failed remote open (see {@link TabStore.retryRemoteTab}). */
export function retryRemoteTab(uri: string): Promise<void> {
  return tabStore.retryRemoteTab(uri);
}

/** Opens a paired-Host Checkout tab (see {@link TabStore.openHostTab}). */
export function openHostTab(
  hostId: string,
  path: string,
  options: OpenTabOptions = {},
): Promise<Tab> {
  return tabStore.openHostTab(hostId, path, options);
}

/** Re-runs a failed Host open (see {@link TabStore.retryHostTab}). */
export function retryHostTab(uri: string): Promise<void> {
  return tabStore.retryHostTab(uri);
}

/** Switches a tab to another Host's Checkout (see {@link TabStore.switchTabHost}). */
export function switchTabHost(id: RepoId, target: HostSwitchTarget): Promise<Tab> {
  return tabStore.switchTabHost(id, target);
}

export function closeTab(id: RepoId): Promise<void> {
  return tabStore.closeTab(id);
}

export function setActive(id: RepoId): void {
  tabStore.setActive(id);
}

/** Reorders a tab in the strip (see {@link TabStore.reorderTab}). */
export function reorderTab(id: RepoId, toIndex: number): void {
  tabStore.reorderTab(id, toIndex);
}

/** Shows the recents home without closing the open tabs. */
export function showRecentRepos(): void {
  tabStore.showRecentRepos();
}

/** Returns from the recents home to the active tab. */
export function hideRecentRepos(): void {
  tabStore.hideRecentRepos();
}

/** Queues a file-open request on a tab (Follow-device file mirroring). */
export function requestOpenFile(id: RepoId, path: string): void {
  tabStore.requestOpenFile(id, path);
}

/** Clears a consumed pending-file request on a tab. */
export function clearPendingFileOpen(id: RepoId): void {
  tabStore.clearPendingFileOpen(id);
}

/** Reopens the last session's tabs (see {@link TabStore.restoreSession}). */
export function restoreSession(): Promise<void> {
  return tabStore.restoreSession();
}

export function refreshStatus(id: RepoId, paths?: string[]): Promise<void> {
  return tabStore.refreshStatus(id, paths);
}

// -- repo-changed watcher wiring ------------------------------------------

let unregisterEvents: (() => void) | null = null;
let unregisterVisibility: (() => void) | null = null;

/**
 * Status refreshes skipped while the window was hidden, keyed by repo.
 * Value: the unioned path set, or `null` for a full rescan (any
 * head_moved/full batch seen while hidden upgrades the pending refresh).
 */
const hiddenPending = new Map<RepoId, Set<string> | null>();

/** Queues a watcher batch for the "returned to visibility" refresh. */
function recordHiddenPending(id: RepoId, paths: string[] | null): void {
  const queued = hiddenPending.get(id);
  if (queued === undefined) {
    hiddenPending.set(
      id,
      paths !== null && paths.length > 0 ? new Set(paths) : null,
    );
  } else if (queued === null || paths === null || paths.length === 0) {
    hiddenPending.set(id, null); // a full rescan subsumes path batches
  } else {
    for (const p of paths) queued.add(p);
  }
}

/**
 * Subscribes the tab store to backend `repo-changed` events through the
 * shared event module (`$lib/events/repoEvents`). Policy, declared here:
 * ANY watcher event for a known tab triggers a status refresh — `head_moved`
 * and `full` alike, and index/workdir churn too — because the tab status
 * covers the working copy as well as refs, so no event kind is skippable.
 * Path-scoped batches (plain workdir churn) pass the changed paths to
 * `repo_status` for an incremental rescan; head moves / full resyncs
 * refresh without paths (full).
 *
 * Hidden-window gate (same pattern as ForgePanel's polling): while
 * `document.visibilityState` is "hidden" no fetch fires — the batch is
 * recorded instead, and returning to visibility drains ONE coalesced
 * refresh per pending repo. Idempotent: safe to call from every entry
 * point.
 */
export function startTabEvents(): void {
  if (unregisterEvents !== null) return;
  unregisterEvents = onRepoChange({
    filter: () => true,
    handle: (change) => {
      const tab = tabStore.tabs.find((t) => t.id === change.repo_id);
      if (!tab) return;
      // The repo changed under us: bump the watcher generation on arrival
      // (hidden-window batches count too — they still landed).
      tab.generation += 1;
      // Incremental only for path-scoped batches; head moves and full
      // resyncs rebuild the whole status (refs + working copy).
      const paths = change.kind === "paths" ? change.paths : undefined;
      if (
        typeof document !== "undefined" &&
        document.visibilityState === "hidden"
      ) {
        recordHiddenPending(tab.id, paths ?? null);
        return;
      }
      void tabStore.refreshStatus(tab.id, paths);
    },
  });
  if (typeof document !== "undefined" && unregisterVisibility === null) {
    const onVisibilityChange = (): void => {
      if (document.visibilityState !== "visible") return;
      if (hiddenPending.size === 0) return;
      const pending = [...hiddenPending.entries()];
      hiddenPending.clear();
      for (const [id, paths] of pending) {
        void tabStore.refreshStatus(id, paths ? [...paths] : undefined);
      }
    };
    document.addEventListener("visibilitychange", onVisibilityChange);
    unregisterVisibility = () =>
      document.removeEventListener("visibilitychange", onVisibilityChange);
  }
}

/** Stops the watcher subscription and clears the singleton (test helper). */
export function resetTabStore(): void {
  unregisterEvents?.();
  unregisterEvents = null;
  unregisterVisibility?.();
  unregisterVisibility = null;
  hiddenPending.clear();
  tabStore.tabs = [];
  tabStore.activeId = null;
  tabStore.restoring = false;
  tabStore.restoreRoot = null;
  tabStore.recentsOpen = false;
  overviewStore.disable();
}
