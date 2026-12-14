import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { RepoChangedEvent, RepoId, RepoStatus, RepoSummary } from "$lib/ipc/types";
import { registerRepoEvictor } from "$lib/state/repoEvictors";
import { favoriteRepos } from "$lib/stores/favoriteRepos.svelte";
import { RecentRepoStore, STORAGE_KEY as RECENTS_KEY } from "$lib/entry/recentRepos";
import { recentRepos, resetTabStore, tabStore } from "$lib/stores/tabs.svelte";
import {
  OverviewData,
  OverviewWarmer,
  prsForRepo,
  SCAN_CONCURRENCY,
  scanRepoSummaries,
  type OverviewDataOptions,
  type WarmerIpc,
} from "./overviewData.svelte";
import { forgeStore } from "$lib/stores/forge.svelte";
import { HostCheckoutsStore } from "$lib/stores/hostCheckouts.svelte";
import { LibraryExclusionsStore } from "$lib/stores/libraryExclusions.svelte";
import { RepositoryIdentityCacheStore } from "$lib/stores/repositoryIdentityCache.svelte";
import type { DeviceRemote, DeviceRepoCandidate } from "$lib/ipc/types";

function status(patch: Partial<RepoStatus> = {}): RepoStatus {
  return {
    branch: "main",
    head: null,
    detached: false,
    ahead: 0,
    behind: 0,
    merging: false,
    rebasing: false,
    sequencer: false,
    bisecting: false,
    entries: [],
    ...patch,
  };
}

function summary(root: string, patch: Partial<RepoSummary> = {}): RepoSummary {
  return {
    root,
    name: root.split("/").pop() ?? root,
    branch: "main",
    detached: false,
    ahead: 0,
    behind: 0,
    conflicts: 0,
    staged: 0,
    unstaged: 0,
    untracked: 0,
    entries: [],
    last_commit: null,
    remote_url: null,
    has_remote: false,
    ...patch,
  };
}

beforeEach(() => {
  resetTabStore();
  favoriteRepos.clear();
  for (const entry of recentRepos.list()) recentRepos.remove(entry.path);
});

afterEach(() => {
  resetTabStore();
  favoriteRepos.clear();
  for (const entry of recentRepos.list()) recentRepos.remove(entry.path);
});

describe("scanRepoSummaries", () => {
  it("scans all roots with at most SCAN_CONCURRENCY in flight", async () => {
    let inFlight = 0;
    let peak = 0;
    const roots = Array.from({ length: 12 }, (_, i) => `/repos/r${i}`);
    const results: string[] = [];
    await scanRepoSummaries(roots, {
      fetch: async (root) => {
        inFlight += 1;
        peak = Math.max(peak, inFlight);
        await new Promise((resolve) => setTimeout(resolve, 1));
        inFlight -= 1;
        return summary(root);
      },
      onResult: (root) => results.push(root),
      onError: () => {},
    });
    expect(peak).toBe(SCAN_CONCURRENCY);
    expect(results.sort()).toEqual([...roots].sort());
  });

  it("reports failures per root and still scans the rest", async () => {
    const errors: string[] = [];
    const done: string[] = [];
    await scanRepoSummaries(["/ok", "/bad", "/ok2"], {
      fetch: async (root) => {
        if (root === "/bad") throw new Error("not a repo");
        return summary(root);
      },
      onResult: (root) => done.push(root),
      onError: (root) => errors.push(root),
    });
    expect(done.sort()).toEqual(["/ok", "/ok2"]);
    expect(errors).toEqual(["/bad"]);
  });

  it("handles an empty root list", async () => {
    await scanRepoSummaries([], {
      fetch: async () => summary("/x"),
      onResult: () => {},
      onError: () => {},
    });
  });
});

describe("OverviewWarmer", () => {
  function fakeIpc(): WarmerIpc & { opened: string[]; closed: string[] } {
    const opened: string[] = [];
    const closed: string[] = [];
    return {
      opened,
      closed,
      open: async (path: string) => {
        opened.push(path);
        return { repo_id: `id-${path}`, root: path };
      },
      close: async (repoId: RepoId) => {
        closed.push(repoId);
      },
    };
  }

  it("warms once per root; concurrent warms coalesce into one open", async () => {
    const ipc = fakeIpc();
    const warmer = new OverviewWarmer(ipc);
    const [a, b] = await Promise.all([
      warmer.warm("/repos/alpha"),
      warmer.warm("/repos/alpha"),
    ]);
    expect(a).toBe("id-/repos/alpha");
    expect(b).toBe("id-/repos/alpha");
    expect(ipc.opened).toEqual(["/repos/alpha"]);
    expect(warmer.isWarmed("/repos/alpha")).toBe(true);
    expect(warmer.idFor("/repos/alpha")).toBe("id-/repos/alpha");
    expect(warmer.idFor("/repos/other")).toBeNull();
  });

  it("a failed open resolves null (row stays summary-tier)", async () => {
    const warmer = new OverviewWarmer({
      open: async () => {
        throw new Error("nope");
      },
      close: async () => {},
    });
    await expect(warmer.warm("/repos/gone")).resolves.toBeNull();
    expect(warmer.isWarmed("/repos/gone")).toBe(false);
  });

  it("closeExcept keeps genuine tabs (path-variant tolerant) and closes the rest", async () => {
    const ipc = fakeIpc();
    const warmer = new OverviewWarmer(ipc);
    await warmer.warm("/repos/alpha");
    await warmer.warm("/repos/beta");
    await warmer.closeExcept(["/repos/alpha"]);
    expect(ipc.closed).toEqual(["id-/repos/beta"]);
    expect(warmer.isWarmed("/repos/alpha")).toBe(true);
    expect(warmer.isWarmed("/repos/beta")).toBe(false);

    await warmer.warm("/repos/Gamma");
    await warmer.closeExcept(["/repos/gamma"]);
    expect(ipc.closed).toEqual(["id-/repos/beta", "id-/repos/alpha"]);
    expect(warmer.isWarmed("/repos/Gamma")).toBe(true);
    expect(warmer.isWarmed("/repos/alpha")).toBe(false);
  });

  it("closeExcept keeps genuine tabs across separator/trailing-slash variants", async () => {
    const ipc = fakeIpc();
    const warmer = new OverviewWarmer(ipc);
    await warmer.warm("C:\\repos\\alpha");
    await warmer.warm("/repos/beta/");
    await warmer.warm("ssh://vps-server/srv/repo/");
    await warmer.closeExcept(["C:/repos/alpha/", "/repos/beta", "ssh://vps-server/srv/repo"]);
    expect(ipc.closed).toEqual([]);
    expect(warmer.isWarmed("C:\\repos\\alpha")).toBe(true);
    expect(warmer.isWarmed("/repos/beta/")).toBe(true);
    expect(warmer.isWarmed("ssh://vps-server/srv/repo/")).toBe(true);
  });

  it("warm and lookups key by canonical root (separator variants coalesce)", async () => {
    const ipc = fakeIpc();
    const warmer = new OverviewWarmer(ipc);
    const [a, b] = await Promise.all([
      warmer.warm("/repos/alpha/"),
      warmer.warm("\\repos\\alpha"),
    ]);
    expect(a).toBe(b);
    expect(ipc.opened).toEqual(["/repos/alpha/"]);
    expect(warmer.idFor("C:\\repos\\alpha")).toBeNull();
    expect(warmer.idFor("/repos/alpha")).toBe(a);
    expect(warmer.isWarmed("ssh://vps-server/srv/repo")).toBe(false);
    await warmer.warm("ssh://vps-server/srv/repo/");
    expect(warmer.idFor("ssh://vps-server/srv/repo")).not.toBeNull();
  });

  it("closeExcept never closes a warmed id that is now an open tab (any root spelling)", async () => {
    const ipc = fakeIpc();
    const warmer = new OverviewWarmer(ipc);
    await warmer.warm("/repos/alpha/");
    const tabId = warmer.idFor("/repos/alpha/")!;
    await warmer.closeExcept([], { keepIds: [tabId] });
    expect(ipc.closed).toEqual([]);
    expect(warmer.isWarmed("/repos/alpha/")).toBe(true);
  });

  it("an open landing after closeExcept is closed, not leaked", async () => {
    const ipc = fakeIpc();
    let release!: (info: { repo_id: RepoId; root: string }) => void;
    const gated = new Promise<{ repo_id: RepoId; root: string }>((resolve) => {
      release = resolve;
    });
    const warmer = new OverviewWarmer({ ...ipc, open: () => gated });
    const warm = warmer.warm("/repos/late");

    // The Overview exits while the open is still in flight.
    await warmer.closeExcept([]);
    release({ repo_id: "late-id", root: "/repos/late" });
    await expect(warm).resolves.toBeNull();
    expect(warmer.isWarmed("/repos/late")).toBe(false);
    expect(ipc.closed).toEqual(["late-id"]);
  });
});

describe("OverviewData", () => {
  /** Builds an isolated OverviewData over in-memory seams. */
  function makeData(overrides: {
    summaries?: Array<[string, RepoSummary | Error]>;
    statuses?: Map<string, RepoStatus>;
    warmer?: OverviewWarmer;
    now?: () => number;
    identityCache?: RepositoryIdentityCacheStore;
    exclusions?: LibraryExclusionsStore;
    cache?: HostCheckoutsStore;
    deviceInfo?: ((deviceId: string) => { label: string; online: boolean } | null) | null;
    deviceRemotes?: ((deviceId: string, path: string) => Promise<DeviceRemote[]>) | null;
    deviceScan?:
      | ((deviceId: string, root: string | null) => Promise<DeviceRepoCandidate[]>)
      | null;
    deviceIds?: (() => string[]) | null;
  } = {}): OverviewData {
    const summaries = new Map(overrides.summaries ?? []);
    const statuses = overrides.statuses ?? new Map();
    const options: OverviewDataOptions = {
      summarize: async (root) => {
        const hit = summaries.get(root);
        if (hit instanceof Error) throw hit;
        return hit ?? summary(root);
      },
      status: async (repoId) => statuses.get(repoId) ?? status(),
      // No-op subscription: warmed-row events are driven directly in tests.
      onChange: async () => () => {},
      warmer:
        overrides.warmer ??
        new OverviewWarmer({
          open: async (path) => ({ repo_id: `warm-${path}`, root: path }),
          close: async () => {},
        }),
      now: overrides.now ?? (() => 1_000),
      // Isolated grouping seams by default (no daemon, no singleton
      // caches leaking between tests).
      hostsList: null,
      cache: overrides.cache ?? new HostCheckoutsStore(null),
      exclusions: overrides.exclusions ?? new LibraryExclusionsStore(null),
      identityCache: overrides.identityCache ?? new RepositoryIdentityCacheStore(null),
      deviceInfo: overrides.deviceInfo === undefined ? null : overrides.deviceInfo,
      deviceRemotes: overrides.deviceRemotes ?? null,
      deviceScan: overrides.deviceScan ?? null,
      deviceIds: overrides.deviceIds === undefined ? null : overrides.deviceIds,
    };
    return new OverviewData(options);
  }

  /** Pushes a fake open tab into the shared tab store (no IPC). */
  function pushTab(id: string, root: string): void {
    tabStore.tabs.push({
      id,
      name: root.split("/").pop() ?? root,
      root,
      status: null,
      statusError: null,
      generation: 0,
      deviceId: null,
      openError: null,
    });
  }

  it("activate seeds rows from the library and scans non-open repos", async () => {
    const data = makeData({
      summaries: [
        [
          "/repos/alpha",
          summary("/repos/alpha", {
            ahead: 2,
            last_commit: { sha: "a".repeat(40), summary: "init", timestamp: 5 },
          }),
        ],
        ["/repos/gone", new Error("not a repo")],
      ],
    });
    recentRepos.add("/repos/alpha");
    recentRepos.add("/repos/gone");

    await data.activate();
    expect(data.rows.map((row) => row.name).sort()).toEqual(["alpha", "gone"]);
    const alpha = data.rowFor("/repos/alpha")!;
    expect(alpha.loaded).toBe(true);
    expect(alpha.missing).toBe(false);
    expect(alpha.ahead).toBe(2);
    expect(alpha.lastCommit?.summary).toBe("init");
    expect(alpha.refreshedAt).toBe(1_000);
    expect(data.rowFor("/repos/gone")!.missing).toBe(true);
    expect(data.scanning).toBe(false);
    expect(data.lastRefreshAt).toBe(1_000);
  });

  it("open-tab rows go live from tab.status; no summary fetch is made", async () => {
    const fetches: string[] = [];
    const data = new OverviewData({
      summarize: async (root) => {
        fetches.push(root);
        return summary(root);
      },
      status: async () => status(),
      onChange: async () => () => {},
      warmer: new OverviewWarmer({
        open: async (path) => ({ repo_id: `warm-${path}`, root: path }),
        close: async () => {},
      }),
      now: () => 2_000,
    });
    pushTab("t1", "/repos/live");
    tabStore.tabs[0]!.status = status({ ahead: 3 });
    await data.activate();

    const liveRow = data.rowFor("/repos/live")!;
    expect(liveRow.open).toBe(true);
    expect(liveRow.repoId).toBe("t1");
    expect(liveRow.ahead).toBe(3);
    expect(liveRow.loaded).toBe(true);
    expect(fetches).toEqual([]);
    expect(liveRow.refreshedAt).toBe(2_000);
  });

  it("refreshWarmedRow applies warmed status through repo_status", async () => {
    const statuses = new Map<string, RepoStatus>([
      ["warm-/repos/cold", status({ ahead: 5, branch: "warmed" })],
    ]);
    const data = makeData({ statuses });
    recentRepos.add("/repos/cold");
    await data.activate();

    const row = data.rowFor("/repos/cold")!;
    row.repoId = "warm-/repos/cold";
    await data.refreshWarmedRow("/repos/cold");
    expect(row.branch).toBe("warmed");
    expect(row.ahead).toBe(5);
  });

  it("warmRow opens a session and applies live status; deactivate closes it", async () => {
    const closed: string[] = [];
    const statuses = new Map<string, RepoStatus>([
      ["warm-/repos/cold", status({ ahead: 5, branch: "warmed" })],
    ]);
    const data = makeData({
      statuses,
      warmer: new OverviewWarmer({
        open: async (path) => ({ repo_id: `warm-${path}`, root: path }),
        close: async (repoId) => {
          closed.push(repoId);
        },
      }),
    });
    recentRepos.add("/repos/cold");
    await data.activate();

    const repoId = await data.warmRow("/repos/cold");
    expect(repoId).toBe("warm-/repos/cold");
    const row = data.rowFor("/repos/cold")!;
    expect(row.repoId).toBe("warm-/repos/cold");
    expect(row.branch).toBe("warmed");
    expect(row.ahead).toBe(5);

    // A genuine tab's warmed session survives the exit (nothing warmed here
    // is a tab, so it closes).
    await data.deactivate();
    expect(closed).toEqual(["warm-/repos/cold"]);
  });

  it("deactivate keeps sessions whose root became a real tab", async () => {
    const closed: string[] = [];
    const data = makeData({
      warmer: new OverviewWarmer({
        open: async (path) => ({ repo_id: `warm-${path}`, root: path }),
        close: async (repoId) => {
          closed.push(repoId);
        },
      }),
    });
    recentRepos.add("/repos/promoted");
    await data.activate();
    await data.warmRow("/repos/promoted");

    // The repo becomes a genuine tab before the Overview closes.
    pushTab("t2", "/repos/promoted");
    await data.deactivate();
    expect(closed).toEqual([]);
  });

  it("addFolder validates via the scan tier; failures are not added", async () => {
    const data = makeData({ summaries: [["/repos/valid", summary("/repos/valid")]] });
    await expect(data.addFolder("/repos/valid")).resolves.toBe(true);
    expect(recentRepos.list().map((entry) => entry.path)).toContain("/repos/valid");

    const failing = makeData({
      summaries: [["/repos/bogus", new Error("not a repo")]],
    });
    await expect(failing.addFolder("/repos/bogus")).resolves.toBe(false);
    expect(recentRepos.list().map((entry) => entry.path)).not.toContain("/repos/bogus");
  });

  it("removeFromLibrary drops recents + favorites and the row (tabs stay)", async () => {
    favoriteRepos.add("/repos/fav");
    const data = makeData();
    recentRepos.add("/repos/fav");
    pushTab("t3", "/repos/fav");
    await data.activate();
    expect(data.rowFor("/repos/fav")).not.toBeNull();

    data.removeFromLibrary("/repos/fav");
    expect(data.rowFor("/repos/fav")).toBeNull();
    expect(favoriteRepos.has("/repos/fav")).toBe(false);
    expect(recentRepos.list()).toHaveLength(0);
    // The tab stays until closed.
    expect(tabStore.tabs.map((tab) => tab.root)).toEqual(["/repos/fav"]);
  });

  it("visibleRows applies filter + sort; totals cover all rows", async () => {
    const data = makeData({
      summaries: [
        ["/repos/quiet", summary("/repos/quiet")],
        ["/repos/loud", summary("/repos/loud", { ahead: 1 })],
      ],
    });
    recentRepos.add("/repos/quiet");
    recentRepos.add("/repos/loud");
    await data.activate();

    expect(data.visibleRows(null, "name", "asc").map((r) => r.name)).toEqual([
      "loud",
      "quiet",
    ]);
    expect(data.visibleRows("needs-push", "name", "asc").map((r) => r.name)).toEqual([
      "loud",
    ]);
    expect(data.totals()).toMatchObject({ repos: 2, ahead: 1, dirty: 0 });
  });

  it("sync refreshes provenance flags (pin/favorite/open) in place", async () => {
    const data = makeData();
    recentRepos.add("/repos/x");
    await data.activate();

    recentRepos.togglePin("/repos/x");
    favoriteRepos.add("/repos/x");
    pushTab("t4", "/repos/x");
    data.sync();

    const row = data.rowFor("/repos/x")!;
    expect(row.pinned).toBe(true);
    expect(row.favorite).toBe(true);
    expect(row.open).toBe(true);
    expect(row.repoId).toBe("t4");
  });

  it("sync clears a closed tab's repoId (no dead ids on summary-tier rows)", async () => {
    const data = makeData();
    recentRepos.add("/repos/x");
    pushTab("t5", "/repos/x");
    await data.activate();
    expect(data.rowFor("/repos/x")!.repoId).toBe("t5");

    tabStore.tabs.splice(0, tabStore.tabs.length);
    data.sync();
    expect(data.rowFor("/repos/x")!.repoId).toBeNull();
    expect(data.rowFor("/repos/x")!.open).toBe(false);
  });

  it("a refresh during an in-flight scan coalesces (no duplicate fetches)", async () => {
    let resolveScan!: () => void;
    const gate = new Promise<void>((resolve) => (resolveScan = resolve));
    let fetches = 0;
    const data = new OverviewData({
      summarize: async (root) => {
        fetches += 1;
        await gate;
        return summary(root);
      },
      status: async () => status(),
      onChange: async () => () => {},
      now: () => 1_000,
    });
    recentRepos.add("/repos/x");

    const pass = data.refresh();
    // focus + visibilitychange both fire while the scan runs: the second
    // call must return immediately instead of scanning again.
    await data.refresh();
    expect(fetches).toBe(1);

    resolveScan();
    await pass;
    expect(fetches).toBe(1);
    expect(data.scanning).toBe(false);
  });

  it("a scan superseded by deactivate leaves rows untouched", async () => {
    let resolveScan!: () => void;
    const gate = new Promise<void>((resolve) => (resolveScan = resolve));
    const data = new OverviewData({
      summarize: async (root) => {
        await gate;
        return summary(root, { ahead: 9 });
      },
      status: async () => status(),
      onChange: async () => () => {},
      now: () => 1_000,
    });
    recentRepos.add("/repos/x");

    const pass = data.refresh();
    await expect.poll(() => data.scanning).toBe(true);

    await data.deactivate();
    resolveScan();
    await pass;

    // The stale result is dropped: the row keeps its skeleton state and no
    // refresh stamp is written while hidden.
    const row = data.rowFor("/repos/x")!;
    expect(row.ahead).toBe(0);
    expect(row.loaded).toBe(false);
    expect(row.missing).toBe(false);
    expect(data.scanning).toBe(false);
    expect(data.lastRefreshAt).toBeNull();
  });

  it("sync populates lastOpened, isRemoteDevice, and carries over remote info", async () => {
    const data = makeData();
    recentRepos.add("/repos/local");
    const recents = recentRepos.list();
    const entry = recents.find((r) => r.path === "/repos/local");
    expect(entry).toBeDefined();

    // Add ssh remote tab
    pushTab("ssh-1", "ssh://remote-device/srv/git/project");
    tabStore.tabs[0]!.deviceId = "remote-device";
    (tabStore.tabs[0]! as any).hasRemote = true;
    (tabStore.tabs[0]! as any).remoteUrl = "https://github.com/org/repo.git";

    data.sync();

    const localRow = data.rowFor("/repos/local")!;
    expect(localRow.lastOpened).toBe(entry!.lastOpened);
    expect(localRow.isRemoteDevice).toBe(false);
    expect(localRow.hasRemote).toBe(false);

    const sshRow = data.rowFor("ssh://remote-device/srv/git/project")!;
    expect(sshRow.isRemoteDevice).toBe(true);
    expect(sshRow.hasRemote).toBe(true);
    expect(sshRow.remoteUrl).toBe("https://github.com/org/repo.git");
  });

  it("applyTabData carries over remote info from tab into the row", async () => {
    const data = makeData();
    pushTab("tab-remote", "/repos/open-repo");
    (tabStore.tabs[0]! as any).hasRemote = true;
    (tabStore.tabs[0]! as any).remoteUrl = "https://gitlab.com/team/repo.git";
    tabStore.tabs[0]!.status = status({ ahead: 1, behind: 2 });

    await data.activate();

    const row = data.rowFor("/repos/open-repo")!;
    expect(row.open).toBe(true);
    expect(row.hasRemote).toBe(true);
    expect(row.remoteUrl).toBe("https://gitlab.com/team/repo.git");
    expect(row.ahead).toBe(1);
    expect(row.behind).toBe(2);
  });

  it("prsForRepo resolves open PRs and falls back to snapshot", () => {
    expect(prsForRepo(null)).toBeNull();

    // Mocking forgeStore methods
    const origPrsStale = forgeStore.prsStaleFor;
    const origSnapshotStale = forgeStore.snapshotStaleFor;

    try {
      (forgeStore as any).prsStaleFor = () => null;
      (forgeStore as any).snapshotStaleFor = () => null;
      expect(prsForRepo("r1")).toBeNull();

      // Snapshot with open PR fallback
      (forgeStore as any).snapshotStaleFor = () => ({
        branch: "feature",
        remote: "origin",
        pr: { number: 42, title: "Test PR", state: "OPEN", head_ref_name: "feature", head_ref_oid: "abc", is_draft: false, url: "https://github.com/org/repo/pull/42", review_decision: null, author: "dev" },
        pr_checks: [],
        head_checks: [],
      });
      expect(prsForRepo("r1")).toEqual([
        expect.objectContaining({ number: 42, state: "OPEN" }),
      ]);

      // PRs list filters only OPEN
      (forgeStore as any).prsStaleFor = () => [
        { number: 1, title: "Open PR", state: "OPEN", head_ref_name: "feat1", head_ref_oid: "1", is_draft: false, url: "", review_decision: null, author: "dev" },
        { number: 2, title: "Closed PR", state: "CLOSED", head_ref_name: "feat2", head_ref_oid: "2", is_draft: false, url: "", review_decision: null, author: "dev" },
        { number: 3, title: "Merged PR", state: "MERGED", head_ref_name: "feat3", head_ref_oid: "3", is_draft: false, url: "", review_decision: null, author: "dev" },
      ];
      expect(prsForRepo("r1")).toEqual([
        expect.objectContaining({ number: 1, state: "OPEN" }),
      ]);
    } finally {
      (forgeStore as any).prsStaleFor = origPrsStale;
      (forgeStore as any).snapshotStaleFor = origSnapshotStale;
    }
  });

  it("does not call repoSummary on — or warm — ssh:// roots during activate; expanding warms", async () => {
    const fetched: string[] = [];
    const warmed: string[] = [];
    const data = new OverviewData({
      summarize: async (root) => {
        fetched.push(root);
        return summary(root);
      },
      status: async () => status({ branch: "device-branch" }),
      onChange: async () => () => {},
      warmer: new OverviewWarmer({
        open: async (path) => {
          warmed.push(path);
          return { repo_id: `warm-${path}`, root: path };
        },
        close: async () => {},
      }),
      now: () => 1_000,
      exclusions: new LibraryExclusionsStore(null),
    });

    recentRepos.add("ssh://vps-server/srv/repo");
    await data.activate();

    // No repoSummary on ssh:// roots (would fail in git2 discover), and
    // NO implicit warm: a session opens only when the user expands the row.
    expect(fetched).not.toContain("ssh://vps-server/srv/repo");
    expect(warmed).toEqual([]);
    const row = data.rowFor("ssh://vps-server/srv/repo")!;
    expect(row.missing).toBe(false);
    expect(row.refreshing).toBe(false);
    expect(row.loaded).toBe(false);

    await data.warmRow("ssh://vps-server/srv/repo");
    expect(warmed).toEqual(["ssh://vps-server/srv/repo"]);
    expect(data.rowFor("ssh://vps-server/srv/repo")!.loaded).toBe(true);
    expect(data.rowFor("ssh://vps-server/srv/repo")!.branch).toBe("device-branch");
  });

  it("closeExcept invokes repo evictors for evicted warmed repos and never for keepRoots", async () => {
    const evicted: string[] = [];
    const unregister = registerRepoEvictor((id) => evicted.push(id));
    try {
      const warmer = new OverviewWarmer({
        open: async (path) => ({ repo_id: `id-${path}`, root: path }),
        close: async () => {},
      });
      await warmer.warm("/repos/keep");
      await warmer.warm("/repos/drop");

      await warmer.closeExcept(["/repos/keep"]);
      expect(evicted).toEqual(["id-/repos/drop"]);
    } finally {
      unregister();
    }
  });

  it("scanning many GitHub-backed repos opens NO sessions (no background warming)", async () => {
    const roots = Array.from({ length: 10 }, (_, i) => `/repos/gh-${i}`);
    const opened: string[] = [];

    const data = new OverviewData({
      summarize: async (root) =>
        summary(root, {
          has_remote: true,
          remote_url: `https://github.com/org/${root.split("/").pop()}.git`,
        }),
      status: async () => status(),
      onChange: async () => () => {},
      warmer: new OverviewWarmer({
        open: async (path) => {
          opened.push(path);
          return { repo_id: `warm-${path}`, root: path };
        },
        close: async () => {},
      }),
      now: () => 1_000,
      exclusions: new LibraryExclusionsStore(null),
    });

    for (const root of roots) recentRepos.add(root);
    await data.activate();
    // Summary scan landed for every row, but no repo_open / watcher / gh
    // session was spawned behind the user's back.
    expect(data.rows.every((row) => row.loaded)).toBe(true);
    expect(opened).toEqual([]);
    expect(data.rows.every((row) => row.repoId === null)).toBe(true);
  });

  it("warmRow skips redundant sync when the row already exists", async () => {
    const data = makeData();
    recentRepos.add("/repos/existing");
    await data.activate();

    const rowsRefBefore = data.rows;
    const rowRefBefore = data.rowFor("/repos/existing");
    await data.warmRow("/repos/existing");

    expect(data.rows).toBe(rowsRefBefore);
    expect(data.rowFor("/repos/existing")).toBe(rowRefBefore);
  });

  it("coalesces warmed repo-changed bursts per root and forwards change.paths", async () => {
    let emitChange!: (event: RepoChangedEvent) => void;
    const calls: Array<{ repoId: string; paths?: string[] }> = [];
    let releaseFirst!: () => void;
    let firstGated = true;

    const data = new OverviewData({
      summarize: async (root) => summary(root),
      status: async (repoId, paths) => {
        calls.push({ repoId, paths });
        if (firstGated) {
          firstGated = false;
          await new Promise<void>((resolve) => (releaseFirst = resolve));
        }
        return status({ branch: "updated" });
      },
      onChange: async (cb) => {
        emitChange = cb;
        return () => {};
      },
      warmer: new OverviewWarmer({
        open: async (path) => ({ repo_id: `warm-${path}`, root: path }),
        close: async () => {},
      }),
      now: () => 1_000,
    });

    recentRepos.add("/repos/watched");
    await data.activate();
    // Seed warmed row without triggering the gated status mock first
    firstGated = false;
    await data.warmRow("/repos/watched");
    calls.length = 0;

    // Now gate the first watcher-triggered status call and fire a burst
    firstGated = true;
    emitChange({ repo_id: "warm-/repos/watched", paths: ["a.ts"], head_moved: false, full: false });
    emitChange({ repo_id: "warm-/repos/watched", paths: ["b.ts"], head_moved: false, full: false });
    emitChange({ repo_id: "warm-/repos/watched", paths: ["c.ts"], head_moved: false, full: false });

    expect(calls).toEqual([{ repoId: "warm-/repos/watched", paths: ["a.ts"] }]);
    releaseFirst();
    await expect.poll(() => calls.length).toBe(2);
    expect(calls[1]!.repoId).toBe("warm-/repos/watched");
    expect(calls[1]!.paths?.slice().sort()).toEqual(["b.ts", "c.ts"]);

    // Full or head_moved event triggers an incremental-free full status call
    emitChange({ repo_id: "warm-/repos/watched", paths: ["d.ts"], head_moved: true, full: false });
    await expect.poll(() => calls.length).toBe(3);
    expect(calls[2]).toEqual({ repoId: "warm-/repos/watched", paths: undefined });
  });

  // -- Device grouping (ADR 0009 Phase 2) ------------------------------------

  const JELLYPLAY = {
    canonical_key: "github.com/acme/jellyplay",
    display_name: "acme/jellyplay",
    origin_key: null,
    remote_url: "git@github.com:acme/jellyplay.git",
  };
  const LOCAL_ROOT = "/home/u/jellyplay";
  const DEVICE_ROOT = "ssh://dev-1/home/u/jellyplay";

  it("sync merges a Device Checkout into the Repository row when its identity is known", () => {
    const identityCache = new RepositoryIdentityCacheStore(null);
    identityCache.record(DEVICE_ROOT, JELLYPLAY);
    identityCache.record(LOCAL_ROOT, JELLYPLAY);
    const data = makeData({
      identityCache,
      deviceInfo: (deviceId) =>
        deviceId === "dev-1" ? { label: "oldbox", online: true } : null,
    });
    recentRepos.add(LOCAL_ROOT);
    recentRepos.add(DEVICE_ROOT);

    data.sync();

    expect(data.rows).toHaveLength(1);
    const row = data.rows[0]!;
    expect(row.repositoryKey).toBe(JELLYPLAY.canonical_key);
    expect(row.name).toBe("acme/jellyplay");
    // Local member is the representative (Local precedence).
    expect(row.root).toBe(LOCAL_ROOT);
    expect(row.hostBadges.map((b) => b.label).sort()).toEqual([
      "oldbox",
      "this machine",
    ]);
    const deviceBadge = row.hostBadges.find((b) => b.root === DEVICE_ROOT)!;
    expect(deviceBadge.online).toBe(true);
    expect(deviceBadge.current).toBe(false);
  });

  it("an identity-less Device Checkout stays its own row (never merges)", () => {
    const data = makeData({});
    recentRepos.add(LOCAL_ROOT);
    recentRepos.add(DEVICE_ROOT);

    data.sync();

    expect(data.rows).toHaveLength(2);
    expect(data.rows.every((r) => r.repositoryKey === null)).toBe(true);
  });

  it("warming a Device row learns its identity and regroups (Phase 2)", async () => {
    const identityCache = new RepositoryIdentityCacheStore(null);
    identityCache.record(LOCAL_ROOT, JELLYPLAY);
    const remotesCalls: Array<[string, string]> = [];
    const data = makeData({
      identityCache,
      deviceRemotes: async (deviceId, path) => {
        remotesCalls.push([deviceId, path]);
        return [{ name: "origin", url: "https://github.com/acme/jellyplay.git" }];
      },
    });
    recentRepos.add(LOCAL_ROOT);
    recentRepos.add(DEVICE_ROOT);
    data.sync();
    expect(data.rows).toHaveLength(2);

    await data.warmRow(DEVICE_ROOT);

    await vi.waitFor(() => {
      expect(data.rows).toHaveLength(1);
    });
    expect(remotesCalls).toEqual([["dev-1", "/home/u/jellyplay"]]);
    expect(identityCache.keyFor(DEVICE_ROOT)).toBe(JELLYPLAY.canonical_key);
    expect(data.rows[0]!.repositoryKey).toBe(JELLYPLAY.canonical_key);
    expect(data.rows[0]!.hostBadges).toHaveLength(2);
  });

  it("explicit device discovery groups checkouts as badges; enumerateHosts never scans", async () => {
    const identityCache = new RepositoryIdentityCacheStore(null);
    identityCache.record(LOCAL_ROOT, JELLYPLAY);
    const scanCalls: string[] = [];
    const data = makeData({
      identityCache,
      deviceInfo: (deviceId) =>
        deviceId === "dev-1" ? { label: "oldbox", online: true } : null,
      deviceIds: () => ["dev-1"],
      deviceScan: async (deviceId) => {
        scanCalls.push(deviceId);
        return [{ path: "/home/u/jellyplay", name: "jellyplay" }];
      },
      deviceRemotes: async () => [
        { name: "origin", url: "https://github.com/acme/jellyplay.git" },
      ],
    });
    // The Device root is NOT in recents — automatic enumeration must NOT
    // scan for it, and it must not become a row of its own.
    recentRepos.add(LOCAL_ROOT);
    data.sync();
    expect(data.rows).toHaveLength(1);
    expect(data.rows[0]!.hostBadges).toHaveLength(0);

    await data.enumerateHosts(true);
    expect(scanCalls).toEqual([]);

    // Only the explicit discovery pass scans; the checkout then groups
    // as a host badge on the library row (still one row, no device row).
    await data.discoverConnectedDevices();

    expect(data.rows).toHaveLength(1);
    expect(data.rows[0]!.hostBadges).toHaveLength(2);
    expect(data.rowFor(DEVICE_ROOT)).toBeNull();
    expect(scanCalls).toEqual(["dev-1"]);
    expect(identityCache.keyFor(DEVICE_ROOT)).toBe(JELLYPLAY.canonical_key);
    const deviceBadge = data.rows[0]!.hostBadges.find((b) => b.root === DEVICE_ROOT);
    expect(deviceBadge?.label).toBe("oldbox");
  });

  it("enumeration never scans disconnected Devices", async () => {
    const scan = vi.fn(
      async (): Promise<DeviceRepoCandidate[]> => [
        { path: "/home/u/jellyplay", name: "jellyplay" },
      ],
    );
    const data = makeData({
      deviceInfo: () => ({ label: "oldbox", online: false }),
      deviceIds: () => ["dev-1"],
      deviceScan: scan,
    });
    recentRepos.add(LOCAL_ROOT);
    data.sync();

    // Even the explicit discovery pass never connects/scans an offline Device.
    await data.discoverConnectedDevices();
    await new Promise((resolve) => setTimeout(resolve, 0));

    expect(scan).not.toHaveBeenCalled();
    expect(data.rows).toHaveLength(1);
    expect(data.rowFor(DEVICE_ROOT)).toBeNull();
  });

  it("discovery skips remotes reads for already-known Device roots; identity alone creates no row", async () => {
    const identityCache = new RepositoryIdentityCacheStore(null);
    identityCache.record(DEVICE_ROOT, JELLYPLAY);
    identityCache.record(LOCAL_ROOT, JELLYPLAY);
    const remotes = vi.fn(
      async (): Promise<DeviceRemote[]> => [
        { name: "origin", url: "https://github.com/acme/jellyplay.git" },
      ],
    );
    const data = makeData({
      identityCache,
      deviceInfo: () => ({ label: "oldbox", online: true }),
      deviceIds: () => ["dev-1"],
      deviceScan: async () => [{ path: "/home/u/jellyplay", name: "jellyplay" }],
      deviceRemotes: remotes,
    });
    recentRepos.add(LOCAL_ROOT);

    await data.discoverConnectedDevices();
    expect(remotes).not.toHaveBeenCalled();

    // The known Device root groups as a badge on the library row; it
    // never becomes a row of its own without library membership.
    data.sync();
    expect(data.rowFor(DEVICE_ROOT)).toBeNull();
    const row = data.rowFor(LOCAL_ROOT)!;
    expect(row).not.toBeNull();
    expect(row.repositoryKey).toBe(JELLYPLAY.canonical_key);
    expect(row.hostBadges.map((b) => b.root)).toContain(DEVICE_ROOT);
  });

  it("Host-cache checkouts never added to the library get no row (badge only on a library twin)", () => {
    const cache = new HostCheckoutsStore(null);
    cache.entries = {
      "host-1": {
        fetchedAt: 1_000,
        online: true,
        error: null,
        checkouts: [
          {
            checkout_id: "co-remote-only",
            path: "/srv/remote-only",
            display_name: "remote-only",
            last_opened: "",
            identity: {
              canonical_key: "github.com/x/remote-only",
              display_name: "x/remote-only",
              origin_key: null,
              remote_url: "https://github.com/x/remote-only.git",
            },
          },
          {
            checkout_id: "co-twin",
            path: "/srv/jellyplay",
            display_name: "jellyplay",
            last_opened: "",
            identity: JELLYPLAY,
          },
        ],
        sessions: [],
      },
    };
    const identityCache = new RepositoryIdentityCacheStore(null);
    identityCache.record(LOCAL_ROOT, JELLYPLAY);
    const data = makeData({ cache, identityCache });
    data.hosts = [
      {
        host_id: "host-0",
        display_name: "this machine",
        endpoints: [{ transport: "local" }],
      },
      {
        host_id: "host-1",
        display_name: "server",
        endpoints: [{ transport: "tcp", address: "192.0.2.1" }],
      },
    ] as never;
    recentRepos.add(LOCAL_ROOT);

    data.sync();

    // Only the library repository has a row; the never-added Host
    // checkout has none. Its twin groups as a badge instead.
    expect(data.rows).toHaveLength(1);
    expect(data.rows[0]!.root).toBe(LOCAL_ROOT);
    const badgeRoots = data.rows[0]!.hostBadges.map((b) => b.root);
    expect(badgeRoots).toContain("host://host-1/srv/jellyplay");
    expect(badgeRoots).not.toContain("host://host-1/srv/remote-only");
  });

  it("removeFromLibrary tombstone survives sync (open tab + Host cache) until explicit re-add", async () => {
    const exclusions = new LibraryExclusionsStore(null);
    const closed: string[] = [];
    const data = makeData({
      exclusions,
      warmer: new OverviewWarmer({
        open: async (path) => ({ repo_id: `warm-${path}`, root: path }),
        close: async (repoId) => {
          closed.push(repoId);
        },
      }),
    });
    recentRepos.add("/repos/sticky");
    pushTab("t-sticky", "/repos/sticky");
    await data.activate();
    await data.warmRow("/repos/sticky");
    expect(data.rowFor("/repos/sticky")).not.toBeNull();

    data.removeFromLibrary("/repos/sticky");

    // Row gone, warmed session cooled, tab itself untouched.
    expect(data.rowFor("/repos/sticky")).toBeNull();
    expect(closed).toEqual(["warm-/repos/sticky"]);
    expect(tabStore.tabs.map((t) => t.root)).toEqual(["/repos/sticky"]);
    expect(exclusions.has("/repos/sticky")).toBe(true);

    // Rediscovery paths must not resurrect it: a re-sync (what next
    // launch's activate does, tab still open) keeps it gone.
    data.sync();
    expect(data.rowFor("/repos/sticky")).toBeNull();

    // Explicit re-add (Add folder…) clears the tombstone; row returns.
    await expect(data.addFolder("/repos/sticky")).resolves.toBe(true);
    expect(exclusions.has("/repos/sticky")).toBe(false);
    expect(data.rowFor("/repos/sticky")).not.toBeNull();
  });

  it("removing a grouped row tombstones every sibling Checkout root", () => {
    const identityCache = new RepositoryIdentityCacheStore(null);
    identityCache.record(LOCAL_ROOT, JELLYPLAY);
    identityCache.record(DEVICE_ROOT, JELLYPLAY);
    const exclusions = new LibraryExclusionsStore(null);
    const data = makeData({
      identityCache,
      exclusions,
      deviceInfo: (deviceId) =>
        deviceId === "dev-1" ? { label: "oldbox", online: true } : null,
    });
    recentRepos.add(LOCAL_ROOT);
    recentRepos.add(DEVICE_ROOT);
    data.sync();
    expect(data.rows).toHaveLength(1);

    data.removeFromLibrary(data.rows[0]!.root);
    data.sync();

    expect(data.rows).toHaveLength(0);
    expect(exclusions.has(LOCAL_ROOT)).toBe(true);
    expect(exclusions.has(DEVICE_ROOT)).toBe(true);
  });

  it("refreshForgeRow probes gh via forgeStore.ensureStatus", async () => {
    const ensureStatusSpy = vi
      .spyOn(forgeStore, "ensureStatus")
      .mockResolvedValue({ available: false, version: "", authed: false });
    const ensurePrsSpy = vi.spyOn(forgeStore, "ensurePrs");
    try {
      const data = new OverviewData();
      await data.refreshForgeRow("/repos/a", "repo-a");
      expect(ensureStatusSpy).toHaveBeenCalledTimes(1);
      expect(ensureStatusSpy).toHaveBeenCalledWith("repo-a");
      expect(ensurePrsSpy).not.toHaveBeenCalled();
    } finally {
      ensureStatusSpy.mockRestore();
      ensurePrsSpy.mockRestore();
    }
  });
});
