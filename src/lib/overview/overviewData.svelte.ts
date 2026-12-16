/**
 * Overview data manager (Svelte 5 runes) — builds the Overview rows from the
 * library (recents ∪ open tabs ∪ favorites, minus persisted removals) and
 * keeps them fresh per the three data tiers:
 *
 * - Open tabs: LIVE — the row reads the tab's already-maintained
 *   `tab.status` (watchers + repo-changed events via `startTabEvents`) and
 *   the forge store's snapshot/PR lanes. No duplicate fetching.
 * - Warmed repos: a non-open repo whose row the user expanded gets a REAL
 *   session (`repo_open`, watcher + gh lane) for the Overview's lifetime,
 *   managed by {@link OverviewWarmer}. Its status refreshes through
 *   `repo_status` on `repo-changed` events, exactly like a tab; leaving the
 *   Overview closes warmed sessions again (`repo_close`) except roots that
 *   are genuine tabs. Warming is ONLY ever user-driven (row expand):
 *   refresh/scan never opens sessions in the background.
 * - Everything else: scanned ONLY while the Overview is visible (become-
 *   visible, window focus, manual Refresh) through the read-only
 *   `repo_summary` command, concurrency-capped, rows updating in place.
 *   No persistent watchers for non-open repos.
 *
 * Membership is explicit: a repository gets a row only when the user added
 * it to the library (opened it, favorited it, or "Add folder…"). Host /
 * Device discovery NEVER creates rows — discovered Checkouts join only as
 * grouped siblings (host badges) of a library Repository whose identity
 * they share. "Remove from library" also records a persisted exclusion
 * tombstone (`libraryExclusions`) so no rediscovery path (Host cache,
 * identity cache, still-open tab, session restore) resurrects the row.
 */

import {
  closeRepo,
  onRepoChanged,
  openRepo,
  remoteRepoOpen,
  repoStatus,
  repoSummary,
} from "$lib/ipc/client";
import type {
  PrInfo,
  RepoChangedEvent,
  RepoId,
  RepoStatus,
  RepoSummary,
} from "$lib/ipc/types";
import { tick } from "svelte";
import { onRepoChange } from "$lib/events/repoEvents";
import { runRepoEvictors } from "$lib/state/repoEvictors";
import { forgeStore } from "$lib/stores/forge.svelte";
import {
  githubSnapshotParts,
  hasGithubSnapshotParts,
  isGithubAnyFeatureEnabled,
  isGithubFeatureEnabled,
} from "$lib/state/githubGate";
import { favoriteRepos } from "$lib/stores/favoriteRepos.svelte";
import {
  libraryExclusions as defaultLibraryExclusions,
  type LibraryExclusionsStore,
} from "$lib/stores/libraryExclusions.svelte";
import {
  parseHostUri,
  parseSshUri,
  recentRepos,
  refreshStatus,
  sshUri,
  tabStore,
  type Tab,
} from "$lib/stores/tabs.svelte";
import { hostsList } from "$lib/ipc/hosts";
import {
  hostCheckouts,
  type HostCheckoutsStore,
} from "$lib/stores/hostCheckouts.svelte";
import type {
  DeviceRemote,
  DeviceRepoCandidate,
  PairedHost,
  RepositoryIdentity,
} from "$lib/ipc/types";
import {
  buildRepositoryGroups,
  groupingKeyOf,
  identityFromRemotes,
  type RepositoryGroup,
  type RepositoryMember,
} from "./repositoryGrouping";
import {
  remoteDeviceChipLabel,
  remoteDevices,
} from "$lib/stores/remoteDevices.svelte";
import {
  repositoryIdentityCache,
  type RepositoryIdentityCacheStore,
} from "$lib/stores/repositoryIdentityCache.svelte";

import {
  applyLiveStatus,
  applySummary,
  buildLibrary,
  emptyRow,
  type LibraryEntry,
  markMissing,
  matchesFilter,
  type OverviewRowData,
  repoKey,
  rowFailingChecks,
  sortRows,
  totalsOf,
  type OverviewTotals,
} from "./overviewModel";

/** Max in-flight `repo_summary` scans (spec: 4). */
export const SCAN_CONCURRENCY = 4;

// ---------------------------------------------------------------------------
// Warming manager (own class, injected IPC for tests)
// ---------------------------------------------------------------------------

/** Opening/closing seams (tests inject fakes). */
export interface WarmerIpc {
  open(path: string): Promise<{ repo_id: RepoId; root: string }>;
  close(repoId: RepoId): Promise<void>;
}

const realWarmerIpc: WarmerIpc = {
  open: async (path: string) => {
    const remote = parseSshUri(path);
    if (remote) {
      const info = await remoteRepoOpen(remote.deviceId, remote.path);
      forgeStore.registerRepoDevice(info.repo_id, remote.deviceId);
      return { repo_id: info.repo_id, root: path };
    }
    return openRepo(path);
  },
  close: closeRepo,
};

/**
 * Warms non-open repos for the Overview session: `repo_open` gives the row
 * a real backend session (watcher + gh lane), and {@link closeExcept} tears
 * those sessions down again when the Overview closes — keeping repos that
 * are genuine tabs.
 */
export class OverviewWarmer {
  readonly #ipc: WarmerIpc;
  /**
   * Canonical root key (`repoKey`: separators unified, trailing slashes
   * stripped, lowercased) → warmed repo id. The warmer is fed library
   * roots (first-seen spelling wins) while `deactivate` keeps sessions by
   * tab roots (daemon `info.root` spelling) — keying every map by
   * `repoKey` makes those spellings meet, so a warmed session that became
   * a genuine tab survives the Overview exit instead of being closed
   * from under it ("repo not open" in the fresh tab).
   */
  readonly #warmed = new Map<string, RepoId>();
  /** In-flight warm opens (a double-expand must not open twice), by key. */
  readonly #pending = new Map<string, Promise<RepoId | null>>();
  /** Bumped by closeExcept/clear: an open landing after the bump is torn
   *  back down instead of leaking a session past the Overview's exit. */
  #epoch = 0;

  constructor(ipc: WarmerIpc = realWarmerIpc) {
    this.#ipc = ipc;
  }

  /** The warmed repo id for `root`, or null (not warmed). */
  idFor(root: string): RepoId | null {
    return this.#warmed.get(repoKey(root)) ?? null;
  }

  isWarmed(root: string): boolean {
    return this.#warmed.has(repoKey(root));
  }

  /**
   * Warms `root` (idempotent, coalesced per root): resolves the warmed repo
   * id, or null when the open failed (the row stays summary-tier).
   */
  warm(root: string): Promise<RepoId | null> {
    const key = repoKey(root);
    const existing = this.#warmed.get(key);
    if (existing) return Promise.resolve(existing);
    const pending = this.#pending.get(key);
    if (pending) return pending;
    const epoch = this.#epoch;
    const run = this.#ipc
      .open(root)
      .then((info) => {
        if (epoch !== this.#epoch) {
          // closeExcept ran while the open was in flight: close the session
          // again instead of leaking a watcher past the Overview's exit.
          forgeStore.registerRepoDevice(info.repo_id, null);
          runRepoEvictors(info.repo_id);
          void this.#ipc.close(info.repo_id).catch((err: unknown) => {
            console.warn(`[overview] closing late warm ${info.repo_id} failed:`, err);
          });
          return null;
        }
        this.#warmed.set(key, info.repo_id);
        return info.repo_id;
      })
      .catch((err: unknown) => {
        console.warn(`[overview] warming ${root} failed:`, err);
        return null;
      })
      .finally(() => {
        this.#pending.delete(key);
      });
    this.#pending.set(key, run);
    return run;
  }

  /**
   * Closes every warmed session whose root is NOT in `keepRoots` (the open
   * tabs). Close failures are swallowed (the session is forgotten either
   * way — the backend close is best-effort, like `tabStore.closeTab`).
   */
  async closeExcept(
    keepRoots: string[],
    opts?: { keepIds?: readonly RepoId[] },
  ): Promise<void> {
    this.#epoch += 1;
    const keep = new Set(keepRoots.map((root) => repoKey(root)));
    // Belt-and-braces: a warmed session the daemon handed to a fresh tab
    // (`repo_open` dedupes by root) IS that tab's session — never close
    // it on Overview exit, whatever root spelling each side carries.
    // `deactivate` passes the open tabs' ids; id equality is exact.
    const keepIds = new Set(opts?.keepIds ?? []);
    const isKept = (key: string, repoId: RepoId): boolean =>
      keep.has(key) || keepIds.has(repoId);
    const entries = [...this.#warmed.entries()];
    this.#warmed.clear();
    for (const [key, repoId] of entries) {
      if (isKept(key, repoId)) this.#warmed.set(key, repoId);
    }
    await Promise.all(
      entries
        .filter(([key, repoId]) => !isKept(key, repoId))
        .map(([, repoId]) => {
          forgeStore.registerRepoDevice(repoId, null);
          runRepoEvictors(repoId);
          return this.#ipc.close(repoId).catch((err: unknown) => {
            console.warn(`[overview] closing warmed ${repoId} failed:`, err);
          });
        }),
    );
  }

  /**
   * Cools one warmed root (library removal): forgets the session and
   * closes it best-effort. Returns whether the root was warmed.
   */
  async closeRoot(root: string): Promise<boolean> {
    const key = repoKey(root);
    const repoId = this.#warmed.get(key);
    if (repoId === undefined) return false;
    this.#warmed.delete(key);
    forgeStore.registerRepoDevice(repoId, null);
    runRepoEvictors(repoId);
    await this.#ipc.close(repoId).catch((err: unknown) => {
      console.warn(`[overview] cooling removed ${repoId} failed:`, err);
    });
    return true;
  }

  /** Forgets the map without closing (test reset). */
  clear(): void {
    for (const repoId of this.#warmed.values()) {
      forgeStore.registerRepoDevice(repoId, null);
    }
    this.#epoch += 1;
    this.#warmed.clear();
  }
}

// ---------------------------------------------------------------------------
// Concurrency-capped summary scan (exported pure-ish for tests)
// ---------------------------------------------------------------------------

export interface ScanCallbacks {
  /** Fetch one root's summary (rejects for missing/invalid repos). */
  fetch(root: string): Promise<RepoSummary>;
  /** Called with each landed result, in completion order. */
  onResult(root: string, summary: RepoSummary): void;
  /** Called per failed root (missing folder, non-repo, ...). */
  onError(root: string, err: unknown): void;
}

/**
 * Scans `roots` with at most {@link SCAN_CONCURRENCY} fetches in flight,
 * calling back per result as it lands (rows update in place, not in batch).
 * Resolves when every root settled — never throws.
 */
export async function scanRepoSummaries(
  roots: string[],
  callbacks: ScanCallbacks,
  concurrency: number = SCAN_CONCURRENCY,
): Promise<void> {
  let next = 0;
  const take = (): string | null => (next < roots.length ? roots[next++]! : null);
  const worker = async (): Promise<void> => {
    for (;;) {
      const root = take();
      if (root === null) return;
      try {
        const summary = await callbacks.fetch(root);
        callbacks.onResult(root, summary);
      } catch (err) {
        callbacks.onError(root, err);
      }
    }
  };
  await Promise.all(
    Array.from({ length: Math.min(concurrency, Math.max(roots.length, 1)) }, worker),
  );
}

// ---------------------------------------------------------------------------
// Forge helpers (PR + check summaries per row)
// ---------------------------------------------------------------------------

/** The open PRs the forge store currently holds for `repoId` (or null). */
export function prsForRepo(repoId: string | null): PrInfo[] | null {
  if (repoId === null) return null;
  const prs = forgeStore.prsStaleFor(repoId);
  if (prs !== null) {
    return prs.filter((pr) => pr.state === "OPEN");
  }
  const snapshot = forgeStore.snapshotStaleFor(repoId);
  if (snapshot?.pr && snapshot.pr.state === "OPEN") {
    return [snapshot.pr];
  }
  return null;
}

/**
 * The repo's HEAD check status as a failing-count: the snapshot's head
 * checks (PR-head checks when the PR head diverged). Null = no snapshot.
 */
export function failingChecksFor(repoId: string | null): number | null {
  if (repoId === null) return null;
  const snapshot = forgeStore.snapshotStaleFor(repoId);
  if (snapshot === null) return null;
  const checks = snapshot.pr_head_checks ?? snapshot.head_checks;
  return checks.filter((check) => check.state === "fail").length;
}

/** True when at least one row has data the "Failing checks" filter can use. */
export function anyChecksKnown(rows: OverviewRowData[]): boolean {
  return rows.some((row) => row.failingChecks !== null);
}

/**
 * Default Device badge facts (ADR 0009 Phase 2): the remote-devices
 * store's chip label + live connection status for `deviceId`, or
 * `null` when the device isn't registered/loaded.
 */
function defaultDeviceInfo(
  deviceId: string,
): { label: string; online: boolean } | null {
  const device = remoteDevices.byId(deviceId);
  if (!device) return null;
  return {
    label: remoteDeviceChipLabel(device.profile) ?? deviceId,
    online: device.status === "connected",
  };
}

// ---------------------------------------------------------------------------
// OverviewData store
// ---------------------------------------------------------------------------

/** Whether the Overview is currently visible (activate/deactivate contract). */
export interface OverviewDataOptions {
  /** Scan seam (tests inject a fake instead of `vi.mock`ing the client). */
  summarize?: (root: string) => Promise<RepoSummary>;
  /** Status seam for warmed repos. */
  status?: (repoId: RepoId, paths?: string[]) => Promise<RepoStatus>;
  /** Repo-changed subscription seam (tests fire their own events). */
  onChange?: typeof onRepoChanged;
  /** Warming manager (tests inject one preloaded with a fake IPC). */
  warmer?: OverviewWarmer;
  /** Wall-clock seam (stamp determinism). */
  now?: () => number;
  /** Paired-Host list seam (tests inject fakes; null disables enumeration). */
  hostsList?: (() => Promise<PairedHost[]>) | null;
  /** Host checkout cache seam (ADR 0009 grouping source). */
  cache?: HostCheckoutsStore;
  /** Client-derived identity cache seam (ADR 0009 Phase 2). */
  identityCache?: RepositoryIdentityCacheStore;
  /**
   * Device label/online seam for grouped badges (Phase 2); default
   * reads the remote-devices store. `null` = unknown (badge falls
   * back to the raw device id, online treated as unknown).
   */
  deviceInfo?: ((deviceId: string) => { label: string; online: boolean } | null) | null;
  /** Device remotes seam (Phase 2 identity fetch; tests inject fakes). */
  deviceRemotes?: ((deviceId: string, path: string) => Promise<DeviceRemote[]>) | null;
  /**
   * Connected-Device repository scan seam (ADR 0009 follow-up; tests
   * inject fakes). Enumeration only ever scans already-connected
   * Devices — it never connects one.
   */
  deviceScan?:
    | ((deviceId: string, root: string | null) => Promise<DeviceRepoCandidate[]>)
    | null;
  /**
   * Registered Device ids seam (enumeration candidates; default reads
   * the remote-devices store). `null` disables Device enumeration.
   */
  deviceIds?: (() => string[]) | null;
  /**
   * Library-removal tombstones seam (tests inject an isolated store;
   * `null` disables exclusions — every library source shows).
   */
  exclusions?: LibraryExclusionsStore | null;
}

export class OverviewData {
  /** Rows in library order (unfiltered, unsorted — the view derives). */
  rows = $state<OverviewRowData[]>([]);
  /** Paired Hosts incl. the Local Host stub (ADR 0009 enumeration). */
  hosts: PairedHost[] = $state([]);
  /** True while a summary scan is in flight. */
  scanning = $state(false);
  /** Wall-clock of the last full refresh pass ("Refreshed Xs ago"). */
  lastRefreshAt = $state<number | null>(null);

  readonly #summarize: (root: string) => Promise<RepoSummary>;
  readonly #status: (repoId: RepoId, paths?: string[]) => Promise<RepoStatus>;
  /** Injectable test seam; null uses the shared `onRepoChange` fan-out. */
  readonly #onChange: typeof onRepoChanged | null;
  readonly #warmer: OverviewWarmer;
  readonly #now: () => number;
  readonly #hostsList: (() => Promise<PairedHost[]>) | null;
  readonly #cache: HostCheckoutsStore;
  readonly #identityCache: RepositoryIdentityCacheStore;
  readonly #deviceInfo:
    | ((deviceId: string) => { label: string; online: boolean } | null)
    | null;
  readonly #deviceRemotes:
    | ((deviceId: string, path: string) => Promise<DeviceRemote[]>)
    | null;
  readonly #deviceScan:
    | ((deviceId: string, root: string | null) => Promise<DeviceRepoCandidate[]>)
    | null;
  readonly #deviceIds: (() => string[]) | null;
  readonly #exclusions: LibraryExclusionsStore | null;
  /** Wall-clock of the last completed Host enumeration (0 = never). */
  #lastEnumeratedAt = 0;
  /** In-flight Host enumeration, coalesced. */
  #enumerating: Promise<void> | null = null;
  /** Wall-clock of the last completed Device enumeration (0 = never). */
  #lastDeviceEnumeratedAt = 0;
  /** In-flight Device enumeration, coalesced. */
  #deviceEnumerating: Promise<void> | null = null;
  /** Unlisten for the warmed repos' repo-changed events (while active). */
  #unlisten: (() => void) | null = null;
  /** True between activate() and deactivate(); checked after awaits so an
   *  activate racing a deactivate can't land its subscription late. */
  #active = false;
  /** Bumped whenever a scan pass is superseded (deactivate): callbacks of a
   *  stale generation drop their results instead of writing hidden rows. */
  #scanGen = 0;
  /** Per-root coalesced status refreshes for warmed rows. */
  #warmRefresh = new Map<
    string,
    { again: boolean; paths: Set<string> | null; promise: Promise<void> }
  >();

  constructor(options: OverviewDataOptions = {}) {
    this.#summarize = options.summarize ?? repoSummary;
    this.#status = options.status ?? repoStatus;
    this.#onChange = options.onChange ?? null;
    this.#warmer = options.warmer ?? new OverviewWarmer();
    this.#hostsList =
      options.hostsList === undefined
        ? async () => (await hostsList()).hosts
        : options.hostsList;
    this.#cache = options.cache ?? hostCheckouts;
    this.#identityCache = options.identityCache ?? repositoryIdentityCache;
    this.#deviceInfo =
      options.deviceInfo === undefined ? defaultDeviceInfo : options.deviceInfo;
    this.#deviceRemotes =
      options.deviceRemotes === undefined ? null : options.deviceRemotes;
    this.#deviceScan = options.deviceScan === undefined ? null : options.deviceScan;
    this.#deviceIds =
      options.deviceIds === undefined
        ? () => remoteDevices.devices.map((d) => d.profile.id)
        : options.deviceIds;
    this.#exclusions =
      options.exclusions === undefined ? defaultLibraryExclusions : options.exclusions;
    this.#now = options.now ?? (() => Date.now());
  }

  /** The warming manager (the view closes warmed sessions on exit). */
  get warmer(): OverviewWarmer {
    return this.#warmer;
  }

  rowFor(root: string): OverviewRowData | null {
    return this.rows.find((row) => row.root === root) ?? null;
  }

  /** Host id of the Local Host stub (first `local` endpoint), if known. */
  get localHostId(): string | null {
    const local = this.hosts.find((h) => h.endpoints?.some((e) => e.transport === "local"));
    return local?.host_id ?? this.hosts[0]?.host_id ?? null;
  }

  /**
   * ADR 0009 background Host enumeration: refreshes the paired-Host
   * list and every Host's Checkout cache (coalesced; skipped when the
   * last enumeration is fresher than a minute unless forced), then
   * re-syncs rows so discovered Checkouts can group as host badges on
   * library rows. Host enumeration reads the daemon's persisted
   * Checkout registry (no disk scan), so it stays automatic; Device
   * enumeration walks a machine over SSH and is NOT automatic — see
   * {@link discoverConnectedDevices}. Failures keep the previous
   * cache — enumeration never blocks the Overview.
   */
  async enumerateHosts(force = false): Promise<void> {
    if (this.#enumerating) return this.#enumerating;
    if (!force && this.#lastEnumeratedAt > 0 && this.#now() - this.#lastEnumeratedAt < 60_000) {
      return;
    }
    if (this.#hostsList === null) return;
    const listHosts = this.#hostsList;
    this.#enumerating = (async () => {
      try {
        const hosts = await listHosts();
        this.hosts = hosts;
        await this.#cache.refreshAll(hosts);
        this.#lastEnumeratedAt = this.#now();
        this.sync();
      } catch {
        // Offline shell / no daemon: rows keep the persisted cache.
      } finally {
        this.#enumerating = null;
      }
    })();
    return this.#enumerating;
  }

  /**
   * Explicit "discover repositories on connected devices" (palette
   * command): the ONLY trigger for the SSH device scan — enumeration
   * never walks a Device unprompted. Forces a fresh pass (bypasses
   * the throttle) and re-syncs so discovered Checkouts group as host
   * badges on matching library rows. Never connects a Device.
   */
  async discoverConnectedDevices(): Promise<void> {
    this.#lastDeviceEnumeratedAt = 0;
    await this.#enumerateConnectedDevices();
    this.sync();
  }

  /**
   * ADR 0009 follow-up: enumerate repositories on already-connected
   * Devices (never connects one on enumeration's behalf — the scan
   * and remotes reads ride the live session), learning their
   * identities so undiscovered Device checkouts appear grouped.
   * Coalesced + throttled; driven only by {@link discoverConnectedDevices}.
   */
  async #enumerateConnectedDevices(): Promise<void> {
    if (this.#deviceIds === null) return;
    if (this.#deviceEnumerating) return this.#deviceEnumerating;
    if (
      this.#lastDeviceEnumeratedAt > 0 &&
      this.#now() - this.#lastDeviceEnumeratedAt < 60_000
    ) {
      return;
    }
    const deviceIds = this.#deviceIds;
    this.#deviceEnumerating = (async () => {
      try {
        for (const deviceId of deviceIds()) {
          if (this.#deviceInfo?.(deviceId)?.online !== true) continue;
          let candidates: DeviceRepoCandidate[];
          try {
            candidates = await this.#scanDevice(deviceId);
          } catch {
            continue;
          }
          for (const candidate of candidates) {
            const root = sshUri(deviceId, candidate.path);
            if (this.#identityCache.identityFor(root)) continue;
            await this.#fetchDeviceIdentity(root);
          }
        }
        this.#lastDeviceEnumeratedAt = this.#now();
      } catch {
        // Enumeration input only; rows keep prior state.
      } finally {
        this.#deviceEnumerating = null;
      }
    })();
    return this.#deviceEnumerating;
  }

  /** Device repo scan seam (dynamic import mirrors #fetchDeviceIdentity). */
  async #scanDevice(deviceId: string): Promise<DeviceRepoCandidate[]> {
    if (this.#deviceScan) return this.#deviceScan(deviceId, null);
    const { deviceScanRepos } = await import("$lib/ipc/client");
    if (typeof deviceScanRepos !== "function") return [];
    return deviceScanRepos(deviceId, null);
  }

  /** Adapts one library entry (+ its cache/tab facts) to a group member. */
  #entryMember(
    entry: LibraryEntry,
    cached: RepositoryMember | undefined,
    tab: Tab | undefined,
  ): RepositoryMember {
    // Identity precedence: daemon-computed (Host cache) wins; then the
    // Client-derived cache (Phase 2 Device/local sightings); then the
    // open tab's stamped key. Device facts come from the `ssh://` root
    // when no tab is open.
    const parsedDevice = parseSshUri(entry.root);
    const deviceId = tab?.deviceId ?? parsedDevice?.deviceId ?? null;
    const deviceFacts = deviceId ? this.#deviceInfo?.(deviceId) ?? null : null;
    const identity: RepositoryIdentity | null =
      cached?.identity ??
      this.#identityCache.identityFor(entry.root) ??
      (tab?.repositoryKey
        ? {
            canonical_key: tab.repositoryKey,
            display_name: tab.repositoryDisplayName ?? entry.name,
          }
        : null);
    const hostLabel = tab?.hostId
      ? (this.hosts.find((h) => h.host_id === tab.hostId)?.display_name ?? tab.hostId)
      : undefined;
    return {
      root: entry.root,
      source:
        cached?.source ??
        (deviceId ? "device" : tab?.hostId ? "host" : "local"),
      hostId: cached?.hostId ?? tab?.hostId ?? null,
      deviceId,
      checkoutId: cached?.checkoutId ?? tab?.checkoutId ?? null,
      path:
        cached?.path ??
        tab?.checkoutPath ??
        parsedDevice?.path ??
        entry.root,
      label: cached?.label ?? hostLabel ?? deviceFacts?.label ?? "this machine",
      identity,
      lastOpened: entry.lastOpened,
      // Live Device facts win over the cached member's online flag: the
      // cache stamps `online` when the identity was learned, so a Device
      // connected afterwards stayed "offline" in the wizard probe until
      // a manual Overview refresh (QA-ALIGN-14).
      online: deviceFacts?.online ?? cached?.online,
      pinned: entry.pinned,
      favorite: entry.favorite,
      open: entry.open,
    };
  }

  /**
   * Learns one Device Checkout's identity after a warm (ADR 0009
   * Phase 2): reads its remotes over the Device session, records the
   * derived identity, and re-syncs so the row groups/merges. Best
   * effort — failures leave the row ungrouped. Fire-and-forget from
   * {@link warmRow}; tests inject the remotes seam.
   */
  async #fetchDeviceIdentity(root: string): Promise<void> {
    const parsed = parseSshUri(root);
    if (!parsed) return;
    try {
      let remotes: DeviceRemote[] | null;
      if (this.#deviceRemotes) {
        remotes = await this.#deviceRemotes(parsed.deviceId, parsed.path);
      } else {
        const { deviceRepoRemotes } = await import("$lib/ipc/client");
        if (typeof deviceRepoRemotes !== "function") return;
        remotes = await deviceRepoRemotes(parsed.deviceId, parsed.path);
      }
      const identity = identityFromRemotes(remotes ?? []);
      if (identity && this.#identityCache.record(root, identity)) {
        this.sync();
      }
    } catch {
      // Identity is grouping input only; the row works ungrouped.
    }
  }

  /**
   * Rebuilds the rows from the library, preserving per-root scan/warm state.
   * Called on every activate + whenever tabs/recents/favorites change while
   * the Overview is open.
   */
  sync(): void {
    const tabsByRoot = new Map(tabStore.tabs.map((tab) => [tab.root, tab]));
    // Persisted removals win over EVERY library source (incl. a still-open
    // tab): excluded roots get no row and do not group back in.
    const excludedKeys = new Set(
      (this.#exclusions?.list() ?? []).map((root) => repoKey(root)),
    );
    const isExcluded = (root: string): boolean => excludedKeys.has(repoKey(root));
    const library = buildLibrary(
      recentRepos.list(),
      [...tabsByRoot.keys()],
      favoriteRepos.favorites,
    ).filter((entry) => !isExcluded(entry.root));
    // Discovered Checkouts (Host cache) NEVER become rows on their own —
    // below they join only as grouped siblings of a library Repository
    // whose identity they share (host badges), never as synthetic entries.
    const cacheMembers = this.#cache.members(this.hosts, this.localHostId);
    let display: { entry: LibraryEntry; group: RepositoryGroup | null }[] = library.map(
      (entry) => ({ entry, group: null }),
    );
    if (this.#cache.groupingEnabled) {
      const memberByRoot = new Map(cacheMembers.map((m) => [m.root, m] as const));
      const lastUsedByKey = new Map<string, string>();
      for (const tab of tabStore.tabs) {
        if (tab.repositoryKey) lastUsedByKey.set(tab.repositoryKey, tab.root);
      }
      const libraryMembers = library.map((entry) =>
        this.#entryMember(entry, memberByRoot.get(entry.root), tabsByRoot.get(entry.root)),
      );
      const libraryKeys = new Set(
        libraryMembers
          .map((m) => groupingKeyOf(m.identity))
          .filter((key): key is string => key !== null),
      );
      const libraryRootKeys = new Set(library.map((e) => repoKey(e.root)));
      const siblings: RepositoryMember[] = [];
      if (libraryKeys.size > 0) {
        for (const member of cacheMembers) {
          if (libraryRootKeys.has(repoKey(member.root)) || isExcluded(member.root)) continue;
          const key = groupingKeyOf(member.identity);
          if (key !== null && libraryKeys.has(key)) siblings.push(member);
        }
        // Device/local roots known only to the identity cache join the
        // same way: as siblings of a matching library Repository.
        for (const [root, identity] of Object.entries(this.#identityCache.entries)) {
          if (libraryRootKeys.has(repoKey(root)) || isExcluded(root)) continue;
          const key = groupingKeyOf(identity);
          if (key === null || !libraryKeys.has(key)) continue;
          const parsed = parseSshUri(root);
          const facts = parsed ? this.#deviceInfo?.(parsed.deviceId) ?? null : null;
          siblings.push({
            root,
            source: parsed ? "device" : "local",
            hostId: null,
            deviceId: parsed?.deviceId ?? null,
            checkoutId: null,
            path: parsed?.path ?? root,
            label: facts?.label ?? "this machine",
            identity,
            lastOpened: 0,
            online: facts?.online,
            pinned: false,
            favorite: false,
            open: false,
          });
        }
      }
      const groups = buildRepositoryGroups(
        [...libraryMembers, ...siblings],
        { localHostId: this.localHostId, lastUsedRootByKey: lastUsedByKey },
      );
      const entryByRoot = new Map(library.map((e) => [e.root, e] as const));
      display = groups.map((group) => {
        // The representative may be a discovered sibling (a local-Host
        // Checkout of a Device-only library Repository); the row still
        // belongs to the first library member of the group.
        const entry =
          entryByRoot.get(group.representative.root) ??
          library.find((e) => group.members.some((m) => m.root === e.root))!;
        return { entry, group };
      });
    }
    const previous = new Map(this.rows.map((row) => [row.root, row]));
    this.rows = display.map(({ entry, group }) => {
      const old = previous.get(entry.root);
      const row = old ? { ...old } : emptyRow(entry);
      // Provenance flags follow the live library (pins/favorites change).
      row.pinned = entry.pinned;
      row.favorite = entry.favorite;
      row.open = entry.open;
      row.lastOpened = entry.lastOpened;

      const tab = tabsByRoot.get(entry.root);
      row.isRemoteDevice = Boolean(tab?.deviceId || entry.root.startsWith("ssh://"));
      row.isRemoteHost = entry.root.startsWith("host://") || Boolean(tab?.hostId);
      // ADR 0009 grouping facts: merged provenance + Host badges.
      if (group) {
        row.pinned = group.members.some((m) => m.pinned) || entry.pinned;
        row.favorite = group.members.some((m) => m.favorite) || entry.favorite;
        row.lastOpened = Math.max(
          entry.lastOpened,
          ...group.members.map((m) => m.lastOpened ?? 0),
        );
        const hasIdentity = group.members.some((m) => m.identity);
        row.repositoryKey = hasIdentity ? group.key : null;
        if (hasIdentity) row.name = group.displayName;
        row.hostBadges =
          group.members.length > 1
            ? group.members.map((m) => ({
                root: m.root,
                label: m.label,
                online: m.online !== false,
                current: m.root === entry.root,
              }))
            : [];
      } else {
        row.repositoryKey = null;
        row.hostBadges = [];
      }

      if (old) {
        row.hasRemote = old.hasRemote;
        row.remoteUrl = old.remoteUrl;
      }

      if (tab) {
        const tabAny = tab as unknown as {
          hasRemote?: boolean;
          remoteUrl?: string | null;
          remote_url?: string | null;
          has_remote?: boolean;
        };
        const statusAny = tab.status as unknown as {
          hasRemote?: boolean;
          remoteUrl?: string | null;
          remote_url?: string | null;
          has_remote?: boolean;
        } | null;

        const remoteUrl =
          tabAny.remoteUrl ??
          tabAny.remote_url ??
          statusAny?.remoteUrl ??
          statusAny?.remote_url;
        if (remoteUrl !== undefined) {
          row.remoteUrl = remoteUrl;
        }
        const hasRemote =
          tabAny.hasRemote ??
          tabAny.has_remote ??
          statusAny?.hasRemote ??
          statusAny?.has_remote ??
          (remoteUrl !== undefined ? remoteUrl !== null : undefined);
        if (hasRemote !== undefined) {
          row.hasRemote = hasRemote;
        }
      }

      // repoId follows the live tiers: a closed tab must not leave its dead
      // id behind (diff streams / PR reads against it would fail), so the
      // assignment is unconditional — tab id while open, warmed session
      // otherwise, null for pure summary-tier rows.
      row.repoId = row.open
        ? (tab?.id ?? null)
        : (this.#warmer.idFor(entry.root) ?? null);

      // Reuse the previous row object when the sync changed nothing:
      // `sync()` runs on every activate/tabs/recents change, and fresh
      // `{...old}` copies made every row a new prop identity — each
      // row component re-rendered (and the keyed list reconciled) even
      // for a no-op sync triggered by an unrelated tab event.
      if (
        old &&
        row.pinned === old.pinned &&
        row.favorite === old.favorite &&
        row.open === old.open &&
        row.lastOpened === old.lastOpened &&
        row.isRemoteDevice === old.isRemoteDevice &&
        row.isRemoteHost === old.isRemoteHost &&
        row.repositoryKey === old.repositoryKey &&
        row.name === old.name &&
        JSON.stringify(row.hostBadges) === JSON.stringify(old.hostBadges) &&
        row.hasRemote === old.hasRemote &&
        row.remoteUrl === old.remoteUrl &&
        row.repoId === old.repoId
      ) {
        return old;
      }
      return row;
    });
  }

  /**
   * The Overview became visible: subscribe to warmed-repo events, sync the
   * library, apply live tab data immediately, and scan everything that has
   * no live source yet.
   */
  async activate(): Promise<void> {
    this.#active = true;
    this.sync();
    // ADR 0009: background Host enumeration (coalesced, 60s freshness).
    void this.enumerateHosts();
    if (this.#unlisten !== null) return;
    const handleChange = (change: RepoChangedEvent): void => {
      const row = this.rows.find(
        (candidate) =>
          candidate.repoId === change.repo_id && !candidate.open,
      );
      if (!row) return;
      const paths =
        change.full || change.head_moved || change.paths.length === 0
          ? undefined
          : change.paths;
      void this.refreshWarmedRow(row.root, paths);
    };
    if (this.#onChange) {
      const unlisten = await this.#onChange(handleChange);
      if (!this.#active) {
        // deactivate() ran while the subscription was being created: undo it
        // instead of leaking a listener (and a scan) past the exit.
        unlisten();
        return;
      }
      this.#unlisten = unlisten;
    } else {
      // Production path shares the single repo-changed fan-out subscription.
      this.#unlisten = onRepoChange({ handle: handleChange });
    }
    await this.refresh();
  }

  /**
   * The Overview is no longer visible: unsubscribe, drop any in-flight scan
   * (stale results are discarded), and close warmed sessions (repos that
   * are genuine tabs keep theirs).
   */
  async deactivate(): Promise<void> {
    this.#active = false;
    this.#scanGen += 1;
    this.scanning = false;
    this.#unlisten?.();
    this.#unlisten = null;
    // Snapshot the genuine tabs NOW, then yield one tick and union with
    // the live list. Opening the first tab from the zero-tabs landing
    // flips `showOverview` off in the same Svelte flush that splices the
    // tab, so this unmount cleanup can run before the splice is visible
    // here — closing the very session the daemon just handed to that tab
    // ("repo not open" in the fresh tab). Root-spelling matching is
    // canonical (`repoKey`), and tab ids ride along as an exact guard.
    const keepRoots = tabStore.tabs.map((tab) => tab.root);
    const keepIds = tabStore.tabs.map((tab) => tab.id);
    await tick();
    for (const tab of tabStore.tabs) {
      keepRoots.push(tab.root);
      keepIds.push(tab.id);
    }
    await this.#warmer.closeExcept(keepRoots, { keepIds });
  }

  /** Applies the open tabs' live status to their rows (no IPC). */
  #applyTabData(): void {
    const tabsByRoot = new Map(tabStore.tabs.map((tab) => [tab.root, tab]));
    for (const row of this.rows) {
      if (!row.open) continue;
      const tab = tabsByRoot.get(row.root);
      if (!tab) continue;
      row.repoId = tab.id;
      row.isRemoteDevice = Boolean(tab.deviceId || tab.root.startsWith("ssh://"));

      const tabAny = tab as unknown as {
        hasRemote?: boolean;
        remoteUrl?: string | null;
        remote_url?: string | null;
        has_remote?: boolean;
      };
      const statusAny = tab.status as unknown as {
        hasRemote?: boolean;
        remoteUrl?: string | null;
        remote_url?: string | null;
        has_remote?: boolean;
      } | null;

      const remoteUrl =
        tabAny.remoteUrl ??
        tabAny.remote_url ??
        statusAny?.remoteUrl ??
        statusAny?.remote_url;
      if (remoteUrl !== undefined) {
        row.remoteUrl = remoteUrl;
      }
      const hasRemote =
        tabAny.hasRemote ??
        tabAny.has_remote ??
        statusAny?.hasRemote ??
        statusAny?.has_remote ??
        (remoteUrl !== undefined ? remoteUrl !== null : undefined);
      if (hasRemote !== undefined) {
        row.hasRemote = hasRemote;
      }

      if (tab.status !== null) {
        const next = applyLiveStatus(row, tab.status, this.#now());
        // Keep a scan's last-commit (tab status has none) and PR data.
        next.lastCommit = row.lastCommit;
        next.prs = row.prs;
        next.failingChecks = row.failingChecks;
        Object.assign(row, next);
      }
      row.prs = prsForRepo(tab.id);
      row.failingChecks = failingChecksFor(tab.id);
    }
  }

  /** One warmed repo's status refresh (repo-changed event / warm landing). */
  async refreshWarmedRow(root: string, paths?: string[]): Promise<void> {
    const pending =
      paths !== undefined && paths.length > 0 ? new Set(paths) : null;
    const running = this.#warmRefresh.get(root);
    if (running) {
      if (!running.again) {
        running.again = true;
        running.paths = pending;
      } else if (pending === null) {
        running.paths = null;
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
    this.#warmRefresh.set(root, state);
    state.promise = (async () => {
      do {
        state.again = false;
        const batch = state.paths;
        state.paths = null;
        const row = this.rowFor(root);
        const repoId = row?.repoId ?? this.#warmer.idFor(root);
        if (!row || repoId === null) return;
        try {
          const status =
            batch === null
              ? await this.#status(repoId)
              : await this.#status(repoId, [...batch]);
          const next = applyLiveStatus(row, status, this.#now());
          next.lastCommit = row.lastCommit;
          Object.assign(row, next);
          row.prs = prsForRepo(repoId);
          row.failingChecks = failingChecksFor(repoId);
        } catch (err) {
          console.warn(`[overview] status refresh failed for ${root}:`, err);
        }
      } while (state.again);
    })().finally(() => {
      if (this.#warmRefresh.get(root) === state) {
        this.#warmRefresh.delete(root);
      }
    });
    return state.promise;
  }

  /**
   * Refreshes one repo row regardless of tier (open tab, warmed, or summary),
   * e.g. right after a batch action completes on that repository.
   */
  async refreshRow(root: string): Promise<void> {
    const row = this.rowFor(root);
    if (!row) return;
    if (row.open && row.repoId) {
      await refreshStatus(row.repoId);
      this.#applyTabData();
      return;
    }
    if (this.#warmer.isWarmed(root)) {
      await this.refreshWarmedRow(root);
      return;
    }
    if (row.isRemoteDevice || row.root.startsWith("ssh://")) {
      return;
    }
    // Paired-Host rows have no local summary scan (Phase 1): an open
    // tab supplies live data; unopened ones stay skeleton until opened.
    if (parseHostUri(root)) return;
    row.refreshing = true;
    try {
      const summary = await this.#summarize(root);
      Object.assign(row, applySummary(row, summary, this.#now()));
      row.prs = prsForRepo(row.repoId);
      row.failingChecks = failingChecksFor(row.repoId);
    } catch {
      Object.assign(row, markMissing(row, this.#now()));
    }
  }

  /**
   * Warms `root` (expanding a non-open row) and applies its first live
   * status. Resolves the warmed repo id, or null when the open failed.
   */
  async warmRow(root: string): Promise<RepoId | null> {
    // Paired-Host Checkouts open as real tabs (openHostTab), never warmed.
    if (parseHostUri(root)) return null;
    if (this.rowFor(root) === null) this.sync();
    const repoId = await this.#warmer.warm(root);
    if (repoId === null) return null;
    // Phase 2: a warmed Device Checkout teaches the Client its
    // identity (background; re-syncs grouping when it lands).
    if (parseSshUri(root)) void this.#fetchDeviceIdentity(root);
    const row = this.rowFor(root);
    if (row) {
      row.repoId = repoId;
      row.refreshing = true;
      await this.refreshWarmedRow(root);
      await this.refreshForgeRow(root, repoId);
    }
    return repoId;
  }

  /** PRs + head checks for a warmed/open repo (silent, cached lanes). */
  async refreshForgeRow(root: string, repoId: RepoId): Promise<void> {
    try {
      // GitHub off = rows keep their em-dash columns and no gh spawns.
      if (!isGithubAnyFeatureEnabled()) return;
      // Snapshot + PR list only when the machine's gh is authed; the strip
      // shows the banner once when it is not (the rows stay em-dash).
      const gh = await forgeStore.ensureStatus(repoId);
      if (gh === null || !gh.available || !gh.authed) return;
      const jobs: Promise<unknown>[] = [];
      if (hasGithubSnapshotParts(githubSnapshotParts())) {
        jobs.push(forgeStore.refreshSnapshot(repoId, { silent: true }).catch(() => null));
      }
      if (isGithubFeatureEnabled("pullRequests")) {
        jobs.push(forgeStore.ensurePrs(repoId).catch(() => []));
      }
      await Promise.all(jobs);
      const row = this.rowFor(root);
      if (row) {
        if (!row.remoteUrl) {
          const ctx = await forgeStore.ensureContext(repoId).catch(() => null);
          if (ctx?.remote_url) {
            row.remoteUrl = ctx.remote_url;
            row.hasRemote = true;
          }
        }
        row.prs = prsForRepo(repoId);
        row.failingChecks = failingChecksFor(repoId);
      }
    } catch (err) {
      console.warn(`[overview] forge refresh failed for ${root}:`, err);
    }
  }

  /**
   * Full refresh pass: sync + live tab data + one capped summary scan over
   * every non-open, non-warmed root. Rows update in place as results land.
   */
  async refresh(): Promise<void> {
    // One pass at a time: focus + visibilitychange can both fire for the
    // same event — a second pass must not double-scan the library.
    if (this.scanning) return;
    this.sync();
    this.#applyTabData();
    const gen = ++this.#scanGen;

    for (const row of this.rows) {
      if (row.open && row.repoId) {
        void this.refreshForgeRow(row.root, row.repoId);
      }
    }

    const pending: string[] = [];
    for (const row of this.rows) {
      if (row.open) continue;
      if (this.#warmer.isWarmed(row.root)) {
        row.refreshing = true;
        void this.refreshWarmedRow(row.root).then(() => {
          const id = this.#warmer.idFor(row.root);
          if (id !== null) void this.refreshForgeRow(row.root, id);
        });
        continue;
      }
      if (row.isRemoteDevice || row.root.startsWith("ssh://")) {
        // Device rows have no summary tier and are NOT warmed implicitly:
        // expanding the row warms it (user-driven), which also teaches
        // its identity. Until then the row stays a settled skeleton.
        row.refreshing = false;
        continue;
      }
      if (parseHostUri(row.root)) {
        // No local summary tier for paired-Host Checkouts (ADR 0009
        // Phase 1); mark settled so the row doesn't spin forever.
        row.loaded = true;
        continue;
      }
      pending.push(row.root);
    }
    if (pending.length === 0) {
      this.lastRefreshAt = this.#now();
      return;
    }
    this.scanning = true;
    for (const root of pending) {
      const row = this.rowFor(root);
      if (row) row.refreshing = true;
    }
    let identityRecorded = false;
    try {
      await scanRepoSummaries(pending, {
        fetch: this.#summarize,
        onResult: (root, summary) => {
          if (gen !== this.#scanGen) return;
          const row = this.rowFor(root);
          if (!row) return;
          Object.assign(row, applySummary(row, summary, this.#now()));
          row.prs = prsForRepo(row.repoId);
          row.failingChecks = failingChecksFor(row.repoId);
          // Phase 2: an observed remote URL teaches the identity
          // cache; the post-scan sync below regroups with it.
          if (summary.remote_url) {
            identityRecorded =
              this.#identityCache.recordRemoteUrl(root, summary.remote_url) ||
              identityRecorded;
          }
          // No implicit warming for GitHub-backed rows either: PR/check
          // lanes spawn `gh` subprocesses and watchers per session, so a
          // session opens only on row expand (or tab open). Until then
          // the PR cells stay em-dash — the deliberate perf tradeoff.
        },
        onError: (root) => {
          if (gen !== this.#scanGen) return;
          const row = this.rowFor(root);
          if (!row) return;
          Object.assign(row, markMissing(row, this.#now()));
        },
      });
      // Regroup with identities learned during the scan (Phase 2).
      if (identityRecorded && gen === this.#scanGen) this.sync();
    } finally {
      this.scanning = false;
      if (gen === this.#scanGen) this.lastRefreshAt = this.#now();
    }
  }

  /** "Add folder…": validates via the scan tier, then registers in recents. */
  async addFolder(path: string): Promise<boolean> {
    try {
      await this.#summarize(path);
    } catch {
      return false;
    }
    recentRepos.add(path);
    // Explicit re-add: ends any removal tombstone for this root.
    this.#exclusions?.forget(path);
    this.sync();
    return true;
  }

  /**
   * "Remove from library": drops the row's roots (the representative plus
   * every grouped sibling Checkout) from recents AND favorites, records
   * a persisted exclusion tombstone per root so no rediscovery path
   * resurrects them, forgets their cached identities, and cools any
   * warmed sessions. An open tab stays open and usable — it just loses
   * its Overview row until the repository is explicitly re-added
   * (opened as a new tab, favorited, or "Add folder…").
   */
  removeFromLibrary(root: string): void {
    const row = this.rowFor(root);
    const roots = [root, ...(row?.hostBadges.map((b) => b.root) ?? [])];
    for (const target of roots) {
      recentRepos.remove(target);
      favoriteRepos.remove(target);
      this.#exclusions?.add(target);
      this.#identityCache.forget(target);
      void this.#warmer.closeRoot(target);
    }
    this.#warmRefresh.delete(root);
    this.sync();
  }

  // -- view derivations ------------------------------------------------------

  /** Filtered + sorted rows for the list. */
  visibleRows(filter: Parameters<typeof matchesFilter>[1], sort: Parameters<typeof sortRows>[1], sortDir: Parameters<typeof sortRows>[2]): OverviewRowData[] {
    return sortRows(
      this.rows.filter((row) => matchesFilter(row, filter)),
      sort,
      sortDir,
    );
  }

  /** Summary-strip totals over ALL rows (unfiltered). */
  totals(): OverviewTotals {
    return totalsOf(this.rows);
  }

  /** Drops all rows + scan state (tests; warmed sessions untouched). */
  reset(): void {
    this.rows = [];
    this.scanning = false;
    this.lastRefreshAt = null;
  }
}

/** The application-wide Overview data manager. */
export const overviewData = new OverviewData();
