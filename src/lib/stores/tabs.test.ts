/**
 * Unit tests for the tab store (`$lib/stores/tabs.svelte`). The IPC client
 * is fully mocked (`vi.mock`) — no Tauri runtime is touched.
 */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  closeRepo,
  deviceRepoRemotes,
  onRepoChanged,
  openRepo,
  remoteRepoOpen,
  repoStatus,
  repoSummary,
} from "$lib/ipc/client";
import type { OpProgress, RepoChangedEvent, StatusEntry } from "$lib/ipc/types";
import { resetRepoEvents } from "$lib/events/repoEvents";
import { overviewStore } from "$lib/overview/overviewStore.svelte";
import { registerRepoEvictor } from "$lib/state/repoEvictors";
import { RecentRepoStore, type StorageLike } from "$lib/entry/recentRepos";
import { terminals } from "$lib/terminal/terminalStore.svelte";
import { opStore } from "$lib/stores/ops.svelte";
import { layouts } from "$lib/layout/layout.svelte";
import { workspaceSession } from "$lib/stores/workspaceSession.svelte";
import { conflictsStore } from "$lib/components/panels/conflictsStore.svelte";
import { statsStore } from "$lib/stats/statsStore.svelte";
import { projectsStore } from "$lib/stores/projects.svelte";
import {
  closeTab,
  openTab,
  parseStoredSession,
  resetTabStore,
  setActive,
  startTabEvents,
  tabStore,
  TabStore,
} from "$lib/stores/tabs.svelte";
import { hostOpenSession, protocolRequest } from "$lib/ipc/hosts";
import { repositoryIdentityCache } from "$lib/stores/repositoryIdentityCache.svelte";
import { libraryExclusions } from "$lib/stores/libraryExclusions.svelte";

vi.mock("$lib/ipc/client", () => ({
  openRepo: vi.fn(),
  closeRepo: vi.fn(),
  repoStatus: vi.fn(),
  repoSummary: vi.fn(),
  setRemoteRoutingResolver: vi.fn(),
  remoteRepoOpen: vi.fn(),
  deviceRepoRemotes: vi.fn(),
  onRepoChanged: vi.fn(),
  // $lib/events/repoEvents (imported by tabs.svelte) pulls the other event
  // seams in transitively; they are never called in this suite.
  onCloneProgress: vi.fn(),
  onOpProgress: vi.fn(),
  onOpLog: vi.fn(),
  onAuthRequest: vi.fn(),
  onActionOutput: vi.fn(),
  onPtyOutput: vi.fn(),
  onPtyExit: vi.fn(),
  // The per-repo cache stores imported by tabs.svelte (conflicts / stats /
  // projects) bind these client functions; the cache-hygiene tests only
  // exercise `clear`, so they are never called in this suite either.
  conflicts: vi.fn(),
  commitActivity: vi.fn(),
  contributorStats: vi.fn(),
  projectDetect: vi.fn(),
}));

vi.mock("$lib/ipc/hosts", () => ({
  hostOpenSession: vi.fn(),
  protocolRequest: vi.fn(),
}));

const mockOpenRepo = vi.mocked(openRepo);
const mockCloseRepo = vi.mocked(closeRepo);
const mockRepoStatus = vi.mocked(repoStatus);
const mockRemoteRepoOpen = vi.mocked(remoteRepoOpen);
const mockDeviceRepoRemotes = vi.mocked(deviceRepoRemotes);
const mockRepoSummary = vi.mocked(repoSummary);
const mockOnRepoChanged = vi.mocked(onRepoChanged);

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

function repoInfo(repoId: string, root: string, name: string) {
  return {
    repo_id: repoId,
    root,
    name,
    bare: false,
    git_dir: `${root}/.git`,
    device_id: null,
  };
}

function status(branch: string, ahead: number, behind: number) {
  return {
    branch,
    head: "abc123def456",
    detached: false,
    ahead,
    behind,
    merging: false,
    rebasing: false,
    sequencer: false,    bisecting: false,
    entries: [],
  };
}

const ALPHA = repoInfo("repo-1", "C:/repos/alpha", "alpha");
const BETA = repoInfo("repo-2", "C:/repos/beta", "beta");
const STATUS_1 = status("main", 2, 1);
const STATUS_2 = status("feature", 0, 3);

/** Storage that never touches localStorage — keeps tests hermetic. */
const noStorage: StorageLike | null = null;

/** An isolated store over throwaway recents; assertions target it. */
function freshStore(): TabStore {
  return new TabStore(new RecentRepoStore(noStorage));
}

/**
 * Overrides jsdom's `visibilityState` for the hidden-window gate tests
 * (an own configurable property shadows the prototype getter; the cleanup
 * delete restores it).
 */
function setHidden(hidden: boolean): void {
  Object.defineProperty(document, "visibilityState", {
    value: hidden ? "hidden" : "visible",
    configurable: true,
  });
}

/**
 * One macrotask turn: lets the background `refreshStatus` settle fully
 * (status swap AND the coalescing bookkeeping's `.finally`), so a watcher
 * dispatch afterwards starts its own fetch cycle instead of racing the
 * open-tab refresh's exit window.
 */
function flushAsync(): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, 0));
}

beforeEach(() => {
  mockOpenRepo.mockReset();
  mockCloseRepo.mockReset();
  mockRepoStatus.mockReset();
  mockRemoteRepoOpen.mockReset();
  mockOnRepoChanged.mockReset();
  mockCloseRepo.mockResolvedValue(undefined);
  mockRepoStatus.mockResolvedValue(status("main", 0, 0));
  mockOnRepoChanged.mockResolvedValue(() => {});
});

afterEach(() => {
  resetTabStore(); // deregisters the store's listener
  resetRepoEvents(); // drops the module-owned backend subscription
});

// ---------------------------------------------------------------------------
// openTab
// ---------------------------------------------------------------------------

describe("openTab", () => {
  it("opens a repository: adds a tab, activates it, fetches status, records recent", async () => {
    const recents = new RecentRepoStore(noStorage);
    const store = new TabStore(recents);
    mockOpenRepo.mockResolvedValue(ALPHA);
    mockRepoStatus.mockResolvedValue(STATUS_1);

    const tab = await store.openTab("C:/repos/alpha");

    expect(mockOpenRepo).toHaveBeenCalledWith("C:/repos/alpha");
    expect(tab).toMatchObject({
      id: "repo-1",
      name: "alpha",
      root: "C:/repos/alpha",
      generation: 0,
    });
    expect(store.tabs).toHaveLength(1);
    expect(store.activeId).toBe("repo-1");
    // The status snapshot loads in the background: openTab resolves with
    // `status: null` and the fetched status swaps in reactively.
    expect(store.tabs[0]?.status).toBeNull();
    await vi.waitFor(() => {
      expect(store.tabs[0]?.status).toEqual(STATUS_1);
    });
    expect(recents.list().map((entry) => entry.path)).toEqual(["C:/repos/alpha"]);
  });

  it("explicit open clears a library exclusion; persist:false (restore) does not", async () => {
    const recents = new RecentRepoStore(noStorage);
    const store = new TabStore(recents);
    mockOpenRepo.mockResolvedValue(ALPHA);
    mockRepoStatus.mockResolvedValue(STATUS_1);
    try {
      libraryExclusions.clear();
      libraryExclusions.add("C:/repos/alpha");

      // Session-restore semantics: persist:false must NOT clear the
      // tombstone, so a removed repository stays removed across relaunch.
      await store.openTab("C:/repos/alpha", { activate: false, persist: false });
      expect(libraryExclusions.has("C:/repos/alpha")).toBe(true);

      // An explicit open (persisted) is the re-add that clears it.
      await store.openTab("C:/repos/alpha");
      expect(libraryExclusions.has("C:/repos/alpha")).toBe(false);
    } finally {
      libraryExclusions.clear();
    }
  });

  it("dedupes by exact path: focuses the existing tab without re-opening", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    await store.openTab("C:/repos/alpha");
    store.setActive("repo-1");

    const focused = await store.openTab("C:/repos/alpha");

    expect(mockOpenRepo).toHaveBeenCalledTimes(1);
    expect(focused.id).toBe("repo-1");
    expect(store.tabs).toHaveLength(1);
    expect(store.activeId).toBe("repo-1");
  });

  it("dedupes by canonical root: a second path resolving to the same root focuses it", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValueOnce(ALPHA);
    await store.openTab("C:/repos/alpha");

    // e.g. a trailing-slash or symlinked variant the backend canonicalizes.
    mockOpenRepo.mockResolvedValueOnce(repoInfo("repo-9", "C:/repos/alpha", "alpha"));
    const focused = await store.openTab("C:/repos/alpha/");

    expect(mockOpenRepo).toHaveBeenCalledTimes(2);
    expect(focused.id).toBe("repo-1");
    expect(store.tabs).toHaveLength(1);
    expect(store.activeId).toBe("repo-1");
  });

  it("opens a second tab and activates it", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValueOnce(ALPHA);
    mockOpenRepo.mockResolvedValueOnce(BETA);

    await store.openTab("C:/repos/alpha");
    await store.openTab("C:/repos/beta");

    expect(store.tabs.map((tab) => tab.id)).toEqual(["repo-1", "repo-2"]);
    expect(store.activeId).toBe("repo-2");
  });

  it("propagates open failures without mutating state", async () => {
    const store = freshStore();
    mockOpenRepo.mockRejectedValue(new Error("not a git repository"));

    await expect(store.openTab("C:/nope")).rejects.toThrow("not a git repository");
    expect(store.tabs).toHaveLength(0);
    expect(store.activeId).toBeNull();
  });
});

// ---------------------------------------------------------------------------
// closeTab / setActive
// ---------------------------------------------------------------------------

describe("closeTab", () => {
  it("notifies the backend and removes the tab", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    await store.openTab("C:/repos/alpha");

    await store.closeTab("repo-1");

    expect(mockCloseRepo).toHaveBeenCalledWith("repo-1");
    expect(store.tabs).toHaveLength(0);
    expect(store.activeId).toBeNull();
  });

  it("switches to the left neighbor when the active tab closes", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValueOnce(ALPHA);
    mockOpenRepo.mockResolvedValueOnce(BETA);
    await store.openTab("C:/repos/alpha");
    await store.openTab("C:/repos/beta");
    expect(store.activeId).toBe("repo-2");

    await store.closeTab("repo-2");

    expect(store.activeId).toBe("repo-1");
    expect(store.tabs.map((tab) => tab.id)).toEqual(["repo-1"]);
  });

  it("activates the neighbor through setActive: refreshes it and leaves the overview", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValueOnce(ALPHA);
    mockOpenRepo.mockResolvedValueOnce(BETA);
    await store.openTab("C:/repos/alpha");
    await store.openTab("C:/repos/beta"); // active
    await vi.waitFor(() =>
      expect(store.tabs.every((tab) => tab.status !== null)).toBe(true),
    );
    await flushAsync(); // settle the open-time background fetches
    mockRepoStatus.mockClear();
    mockRepoStatus.mockResolvedValue(STATUS_1);

    store.showRecentRepos();
    expect(store.recentsOpen).toBe(true);
    expect(overviewStore.enabled).toBe(true);

    await store.closeTab("repo-2");

    expect(store.activeId).toBe("repo-1");
    // setActive's #leaveOverview ran (a bare activeId assignment would not).
    expect(store.recentsOpen).toBe(false);
    expect(overviewStore.enabled).toBe(false);
    // ...and the neighbor's status was refreshed on activation.
    await vi.waitFor(() => {
      expect(mockRepoStatus).toHaveBeenCalledWith("repo-1", undefined, {
        includeIgnored: false,
      });
      expect(store.tabs[0]?.status).toEqual(STATUS_1);
    });
  });

  it("falls back to the right neighbor when closing the first tab", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValueOnce(ALPHA);
    mockOpenRepo.mockResolvedValueOnce(BETA);
    await store.openTab("C:/repos/alpha");
    await store.openTab("C:/repos/beta");

    await store.closeTab("repo-1"); // active is repo-2, stays active
    expect(store.activeId).toBe("repo-2");

    mockOpenRepo.mockResolvedValueOnce(ALPHA);
    await store.openTab("C:/repos/alpha");
    await store.closeTab("repo-2"); // repo-1 is left neighbor of repo-2 now
    expect(store.activeId).toBe("repo-1");
  });

  it("keeps the active tab when a background tab closes", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValueOnce(ALPHA);
    mockOpenRepo.mockResolvedValueOnce(BETA);
    await store.openTab("C:/repos/alpha");
    await store.openTab("C:/repos/beta");

    await store.closeTab("repo-1");

    expect(store.activeId).toBe("repo-2");
  });

  it("preserves a newer selection while an active tab is closing", async () => {
    const store = freshStore();
    const gamma = repoInfo("repo-3", "C:/repos/gamma", "gamma");
    mockOpenRepo.mockResolvedValueOnce(ALPHA).mockResolvedValueOnce(BETA).mockResolvedValueOnce(gamma);
    await store.openTab(ALPHA.root);
    await store.openTab(BETA.root);
    await store.openTab(gamma.root);
    let finishClose!: () => void;
    mockCloseRepo.mockImplementation(() => new Promise((resolve) => (finishClose = resolve)));

    const closing = store.closeTab(gamma.repo_id);
    store.setActive(ALPHA.repo_id);
    finishClose();
    await closing;

    expect(store.activeId).toBe(ALPHA.repo_id);
  });

  it("selects a neighbor when a closing background tab becomes active", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValueOnce(ALPHA).mockResolvedValueOnce(BETA);
    await store.openTab(ALPHA.root);
    await store.openTab(BETA.root);
    let finishClose!: () => void;
    mockCloseRepo.mockImplementation(() => new Promise((resolve) => (finishClose = resolve)));

    const closing = store.closeTab(ALPHA.repo_id);
    store.setActive(ALPHA.repo_id);
    finishClose();
    await closing;

    expect(store.activeId).toBe(BETA.repo_id);
    expect(store.active).not.toBeNull();
  });

  it("still removes the tab when the backend close fails", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    await store.openTab("C:/repos/alpha");
    mockCloseRepo.mockRejectedValue(new Error("already gone"));

    await expect(store.closeTab("repo-1")).resolves.toBeUndefined();

    expect(store.tabs).toHaveLength(0);
    expect(store.activeId).toBeNull();
  });

  it("is a no-op for unknown ids", async () => {
    const store = freshStore();
    await expect(store.closeTab("missing")).resolves.toBeUndefined();
    expect(mockCloseRepo).not.toHaveBeenCalled();
  });
});

// ---------------------------------------------------------------------------
// closeTab cache hygiene (per-repo panel caches must not outlive their repo)
// ---------------------------------------------------------------------------

describe("closeTab cache hygiene", () => {
  it("clears the conflicts, stats and projects caches for the closed repo", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    await store.openTab("C:/repos/alpha");
    const clearConflicts = vi.spyOn(conflictsStore, "clear");
    const clearStats = vi.spyOn(statsStore, "clear");
    const clearProjects = vi.spyOn(projectsStore, "clear");

    await store.closeTab("repo-1");

    expect(clearConflicts).toHaveBeenCalledWith("repo-1");
    expect(clearStats).toHaveBeenCalledWith("repo-1");
    expect(clearProjects).toHaveBeenCalledWith("repo-1");
    clearConflicts.mockRestore();
    clearStats.mockRestore();
    clearProjects.mockRestore();
  });

  it("clears the op-store completed-op history for the closed repo (other repos keep theirs)", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    await store.openTab("C:/repos/alpha");
    // Seed completed ops directly (the same direct-store idiom the busy
    // test uses): one for the repo being closed, one for another repo.
    opStore.history = {
      "repo-1": [
        {
          op_id: "op-1",
          kind: "push",
          message: "pushing to origin",
          outcome: "failed",
          error: "non-fast-forward",
          started_at: 1,
          finished_at: 2,
        },
      ],
      "repo-9": [
        {
          op_id: "op-9",
          kind: "fetch",
          message: "contacting remote",
          outcome: "succeeded",
          error: null,
          started_at: 1,
          finished_at: 2,
        },
      ],
    };
    const clearHistory = vi.spyOn(opStore, "clearHistory");

    try {
      await store.closeTab("repo-1");

      expect(clearHistory).toHaveBeenCalledWith("repo-1");
      expect(opStore.historyFor("repo-1")).toEqual([]);
      expect(opStore.historyFor("repo-9")).toHaveLength(1);
    } finally {
      clearHistory.mockRestore();
      opStore.history = {};
    }
  });

  it("clears the op store's in-flight ops for the closed repo (via the eviction registry) and ignores its late done event", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    await store.openTab("C:/repos/alpha");
    opStore.ops = {
      "repo-1": [
        {
          op_id: "op-1",
          kind: "fetch",
          message: "contacting remote",
          pct: null,
          done: false,
          error: null,
        },
      ],
      "repo-9": [
        {
          op_id: "op-9",
          kind: "push",
          message: "pushing",
          pct: null,
          done: false,
          error: null,
        },
      ],
    };

    try {
      await store.closeTab("repo-1");

      // clearRepo (registered evictor) drops the ops map entry too — the
      // explicit clearLogs/clearHistory/clearUndo never touched it.
      expect(opStore.opsFor("repo-1")).toEqual([]);
      expect(opStore.busy("repo-1")).toBe(false);
      expect(opStore.opsFor("repo-9")).toHaveLength(1);

      // The pre-close op's late done event must not resurrect history.
      const lateDone: OpProgress = {
        repo_id: "repo-1",
        op_id: "op-1",
        kind: "fetch",
        message: "contacting remote",
        pct: null,
        done: true,
        error: null,
        outcome: "completed",
      };
      opStore.applyProgress(lateDone);
      expect(opStore.historyFor("repo-1")).toEqual([]);
      expect(opStore.opsFor("repo-1")).toEqual([]);
    } finally {
      opStore.ops = {};
      opStore.history = {};
    }
  });

  it("touches no cache for an unknown id (early return)", async () => {
    const store = freshStore();
    const clearConflicts = vi.spyOn(conflictsStore, "clear");
    const clearStats = vi.spyOn(statsStore, "clear");
    const clearProjects = vi.spyOn(projectsStore, "clear");
    const clearHistory = vi.spyOn(opStore, "clearHistory");
    const forgetSession = vi.spyOn(workspaceSession, "forget");

    await store.closeTab("missing");

    expect(clearConflicts).not.toHaveBeenCalled();
    expect(clearStats).not.toHaveBeenCalled();
    expect(clearProjects).not.toHaveBeenCalled();
    expect(clearHistory).not.toHaveBeenCalled();
    expect(forgetSession).not.toHaveBeenCalled();
    clearConflicts.mockRestore();
    clearStats.mockRestore();
    clearProjects.mockRestore();
    clearHistory.mockRestore();
    forgetSession.mockRestore();
  });

  it("forgets the closed repo's workspace session, keyed by root", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    await store.openTab("C:/repos/alpha");
    const forgetSession = vi.spyOn(workspaceSession, "forget");

    try {
      await store.closeTab("repo-1");

      // Root-keyed (the session's stable cross-launch identity), not repo id.
      expect(forgetSession).toHaveBeenCalledWith("C:/repos/alpha");
    } finally {
      forgetSession.mockRestore();
    }
  });

  it("runs the eviction registry callbacks for the closing repo id", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    await store.openTab("C:/repos/alpha");
    const seen: string[] = [];
    const unregister = registerRepoEvictor((repoId) => seen.push(repoId));

    try {
      await store.closeTab("repo-1");

      // Registered stores (conflicts/stats/projects caches) evict through
      // the registry now — closeTab runs every callback with the repo id.
      expect(seen).toEqual(["repo-1"]);
    } finally {
      unregister();
    }
  });

  it("does not run eviction callbacks for an unknown id (early return)", async () => {
    const seen: string[] = [];
    const unregister = registerRepoEvictor((repoId) => seen.push(repoId));

    const store = freshStore();
    await store.closeTab("missing");

    expect(seen).toEqual([]);
    unregister();
  });
});

describe("setActive", () => {
  it("activates a known tab and ignores unknown ids", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValueOnce(ALPHA);
    mockOpenRepo.mockResolvedValueOnce(BETA);
    await store.openTab("C:/repos/alpha");
    await store.openTab("C:/repos/beta");

    store.setActive("repo-1");
    expect(store.activeId).toBe("repo-1");

    store.setActive("unknown");
    expect(store.activeId).toBe("repo-1");
  });

  it("refreshes the newly active tab's status (background tabs go stale)", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValueOnce(ALPHA);
    mockOpenRepo.mockResolvedValueOnce(BETA);
    await store.openTab("C:/repos/alpha");
    await store.openTab("C:/repos/beta");
    // Let the background fetches from openTab settle first.
    await vi.waitFor(() =>
      expect(store.tabs.every((tab) => tab.status !== null)).toBe(true),
    );
    await flushAsync();
    mockRepoStatus.mockClear();

    mockRepoStatus.mockResolvedValueOnce(STATUS_2);
    store.setActive("repo-1");

    await vi.waitFor(() => {
      expect(store.tabs[0]?.status).toEqual(STATUS_2);
    });
    // Task 2.1 contract (unchanged FE side): activation issues exactly one
    // no-paths `repo_status` for the newly active tab — the backend may
    // serve it from its clean-generation cache, but the call still happens.
    expect(mockRepoStatus).toHaveBeenCalledTimes(1);
    expect(mockRepoStatus.mock.calls[0]?.[0]).toBe("repo-1");
    expect(mockRepoStatus.mock.calls[0]?.[1]).toBeUndefined();
  });

  it("skips the activation refresh while an op is busy for the repo", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValueOnce(ALPHA);
    mockOpenRepo.mockResolvedValueOnce(BETA);
    await store.openTab("C:/repos/alpha");
    await store.openTab("C:/repos/beta"); // beta active; switch target is alpha
    await vi.waitFor(() =>
      expect(store.tabs.every((tab) => tab.status !== null)).toBe(true),
    );
    await flushAsync(); // settle the open-time fetches before counting

    mockRepoStatus.mockClear();
    opStore.ops = {
      "repo-1": [
        {
          op_id: "op-1",
          kind: "fetch",
          message: "Fetching",
          pct: null,
          done: false,
          error: null,
        },
      ],
    };
    try {
      store.setActive("repo-1");
      await Promise.resolve(); // a (skipped) refresh would call synchronously
      expect(store.activeId).toBe("repo-1");
      expect(mockRepoStatus).not.toHaveBeenCalled();
    } finally {
      opStore.ops = {};
    }
  });

  it("same-id activation is a no-op (no refresh, no session persist) when no overlay is showing", async () => {
    const storage = memSessionStorage();
    const store = new TabStore(new RecentRepoStore(noStorage), storage);
    mockOpenRepo.mockResolvedValue(ALPHA);
    mockRepoStatus.mockResolvedValue(STATUS_1);
    await store.openTab(ALPHA.root);
    await vi.waitFor(() => expect(store.tabs[0]?.status).toEqual(STATUS_1));
    await flushAsync();

    mockRepoStatus.mockClear();
    // Sentinel: any session persist would overwrite this value.
    storage.data.set("mygitui.session", "sentinel");

    store.setActive("repo-1");
    await flushAsync();

    expect(store.activeId).toBe("repo-1");
    expect(mockRepoStatus).not.toHaveBeenCalled();
    expect(storage.data.get("mygitui.session")).toBe("sentinel");
  });

  it("same-id activation still leaves the overview (and refreshes) while it is showing", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    mockRepoStatus.mockResolvedValue(STATUS_1);
    await store.openTab(ALPHA.root);
    await vi.waitFor(() => expect(store.tabs[0]?.status).toEqual(STATUS_1));
    await flushAsync();
    mockRepoStatus.mockClear();
    mockRepoStatus.mockResolvedValue(STATUS_2);

    try {
      store.showRecentRepos();
      expect(store.recentsOpen).toBe(true);
      expect(overviewStore.enabled).toBe(true);

      store.setActive("repo-1"); // already active — but the overview shows

      expect(store.recentsOpen).toBe(false);
      expect(overviewStore.enabled).toBe(false);
      await vi.waitFor(() => {
        expect(store.tabs[0]?.status).toEqual(STATUS_2);
      });
    } finally {
      overviewStore.disable();
    }
  });
});

// ---------------------------------------------------------------------------
// reorderTab (drag-to-reorder in the strip)
// ---------------------------------------------------------------------------

describe("reorderTab", () => {
  const GAMMA = repoInfo("repo-3", "C:/repos/gamma", "gamma");

  /** Store with three tabs opened in strip order: alpha, beta, gamma. */
  async function seededStore(): Promise<TabStore> {
    const store = freshStore();
    mockOpenRepo
      .mockResolvedValueOnce(ALPHA)
      .mockResolvedValueOnce(BETA)
      .mockResolvedValueOnce(GAMMA);
    await store.openTab(ALPHA.root);
    await store.openTab(BETA.root);
    await store.openTab(GAMMA.root);
    return store;
  }

  it("moves a tab to an earlier slot (slots are pre-move positions)", async () => {
    const store = await seededStore();

    store.reorderTab("repo-3", 0);

    expect(store.tabs.map((tab) => tab.id)).toEqual(["repo-3", "repo-1", "repo-2"]);
  });

  it("moves a tab later (slot arithmetic accounts for the removal)", async () => {
    const store = await seededStore();

    // Slot 2 in the pre-move strip lands alpha between beta and gamma.
    store.reorderTab("repo-1", 2);

    expect(store.tabs.map((tab) => tab.id)).toEqual(["repo-2", "repo-1", "repo-3"]);
  });

  it("preserves the active tab", async () => {
    const store = await seededStore();
    store.setActive("repo-2");

    store.reorderTab("repo-2", 0);

    expect(store.activeId).toBe("repo-2");
    expect(store.tabs.map((tab) => tab.id)).toEqual(["repo-2", "repo-1", "repo-3"]);
  });

  it("clamps out-of-range slots", async () => {
    const store = await seededStore();

    store.reorderTab("repo-1", 99);
    expect(store.tabs.map((tab) => tab.id)).toEqual(["repo-2", "repo-3", "repo-1"]);

    store.reorderTab("repo-1", -5);
    expect(store.tabs.map((tab) => tab.id)).toEqual(["repo-1", "repo-2", "repo-3"]);
  });

  it("is a no-op for unknown ids and self-drops", async () => {
    const store = await seededStore();

    store.reorderTab("missing", 0);
    // Slot 0 is repo-1's own position; slot 1 ("after itself") resolves to
    // the same final index — both must change nothing.
    store.reorderTab("repo-1", 0);
    store.reorderTab("repo-1", 1);

    expect(store.tabs.map((tab) => tab.id)).toEqual(["repo-1", "repo-2", "repo-3"]);
  });

  it("persists the new strip order (remote tabs persist as URIs)", async () => {
    const storage = memSessionStorage();
    const store = new TabStore(new RecentRepoStore(noStorage), storage);
    const URI = "ssh://dev-1/srv/app";
    mockOpenRepo.mockResolvedValueOnce(ALPHA);
    mockRemoteRepoOpen.mockResolvedValueOnce({
      repo_id: "remote-repo-1",
      root: URI,
      name: "app",
      bare: false,
      git_dir: "/srv/app/.git",
      device_id: "dev-1",
    });
    await store.openTab(ALPHA.root);
    // activate: false keeps alpha focused, so the assertion also pins that
    // reordering never disturbs the persisted active root.
    await store.openRemoteTab("dev-1", "/srv/app", { activate: false });

    store.reorderTab("remote-repo-1", 0);

    expect(store.tabs.map((tab) => tab.id)).toEqual(["remote-repo-1", "repo-1"]);
    expect(JSON.parse(storage.data.get("mygitui.session")!)).toEqual({
      roots: [URI, ALPHA.root],
      activeRoot: ALPHA.root,
    });
  });
});

// ---------------------------------------------------------------------------
// refreshStatus (rune reactivity: fresh object reference)
// ---------------------------------------------------------------------------

describe("refreshStatus", () => {
  it("replaces the status object reference so rune effects re-run", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    mockRepoStatus.mockResolvedValue(STATUS_1);
    await store.openTab("C:/repos/alpha");
    // The background fetch from openTab must have landed before the swap.
    await vi.waitFor(() => {
      expect(store.tabs[0]?.status).toEqual(STATUS_1);
    });

    const before = store.tabs[0]?.status;
    expect(before).toEqual(STATUS_1);

    mockRepoStatus.mockResolvedValue(STATUS_2);
    await store.refreshStatus("repo-1");

    const after = store.tabs[0]?.status;
    expect(after).not.toBe(before); // new reference → $state mutation fires
    expect(after).toEqual(STATUS_2);
  });

  it("keeps the previous status object when a refresh finds nothing new", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    const withEntries = {
      ...status("main", 2, 1),
      entries: [
        { path: "a.ts", old_path: null, index: "unmodified", worktree: "modified" },
        { path: "b.ts", old_path: null, index: "added", worktree: "unmodified" },
      ] as StatusEntry[],
    };
    mockRepoStatus.mockResolvedValue(withEntries);
    await store.openTab("C:/repos/alpha");
    await vi.waitFor(() => {
      expect(store.tabs[0]?.status).toBe(withEntries);
    });

    // A watcher rescan that returns equal content as a FRESH object (the
    // backend always does) must not swap the reference: readers keyed on
    // status identity (tree, counts cache, badges) would all re-render
    // and twitch the workspace over data that did not change. Entry
    // order may also differ between rescans — still the same snapshot.
    mockRepoStatus.mockResolvedValue({
      ...status("main", 2, 1),
      entries: [...withEntries.entries].reverse(),
    });
    await store.refreshStatus("repo-1");
    expect(store.tabs[0]?.status).toBe(withEntries);

    // …but a real change (one entry's kind flips) swaps as before.
    mockRepoStatus.mockResolvedValue({
      ...status("main", 2, 1),
      entries: [
        { path: "a.ts", old_path: null, index: "unmodified", worktree: "modified" },
        { path: "b.ts", old_path: null, index: "added", worktree: "modified" },
      ],
    });
    await store.refreshStatus("repo-1");
    expect(store.tabs[0]?.status).not.toBe(withEntries);
    expect(store.tabs[0]?.status?.entries[1]?.worktree).toBe("modified");
  });

  it("swallows status failures and leaves the previous status intact", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    mockRepoStatus.mockResolvedValue(STATUS_1);
    await store.openTab("C:/repos/alpha");
    await vi.waitFor(() => {
      expect(store.tabs[0]?.status).toEqual(STATUS_1);
    });

    mockRepoStatus.mockRejectedValue(new Error("repo busy"));
    await expect(store.refreshStatus("repo-1")).resolves.toBeUndefined();

    expect(store.tabs[0]?.status).toEqual(STATUS_1);
  });

  it("coalesces a burst into one fetch plus one trailing fetch", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    mockRepoStatus.mockResolvedValue(STATUS_1);
    await store.openTab("C:/repos/alpha");
    await vi.waitFor(() => {
      expect(store.tabs[0]?.status).toEqual(STATUS_1);
    });

    let release!: (value: typeof STATUS_1) => void;
    const first = new Promise<typeof STATUS_1>((resolve) => {
      release = resolve;
    });
    mockRepoStatus.mockReset();
    mockRepoStatus.mockReturnValueOnce(first).mockResolvedValue(STATUS_2);

    const a = store.refreshStatus("repo-1");
    const b = store.refreshStatus("repo-1");
    const c = store.refreshStatus("repo-1");
    expect(mockRepoStatus).toHaveBeenCalledTimes(1);

    release(STATUS_1);
    await Promise.all([a, b, c]);
    // One running fetch + the trailing fetch queued by the burst.
    expect(mockRepoStatus).toHaveBeenCalledTimes(2);
    expect(store.tabs[0]?.status).toEqual(STATUS_2);
  });

  it("unions coalesced path batches; a merged-in full request upgrades the trailing fetch", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    mockRepoStatus.mockResolvedValue(STATUS_1);
    await store.openTab("C:/repos/alpha");
    await vi.waitFor(() => {
      expect(store.tabs[0]?.status).toEqual(STATUS_1);
    });

    let release!: (value: typeof STATUS_1) => void;
    const first = new Promise<typeof STATUS_1>((resolve) => {
      release = resolve;
    });
    mockRepoStatus.mockReset();
    mockRepoStatus.mockReturnValueOnce(first).mockResolvedValue(STATUS_2);

    const a = store.refreshStatus("repo-1", ["a.ts"]);
    const b = store.refreshStatus("repo-1", ["a.ts", "b.ts"]);
    // A full request subsumes the pending batch…
    const c = store.refreshStatus("repo-1");
    // …so this later path batch rides along as a full rescan too.
    const d = store.refreshStatus("repo-1", ["c.ts"]);

    // First (running) fetch carries the initial incremental batch.
    expect(mockRepoStatus).toHaveBeenCalledTimes(1);
    expect(mockRepoStatus).toHaveBeenLastCalledWith("repo-1", ["a.ts"], {
      includeIgnored: false,
    });

    release(STATUS_1);
    await Promise.all([a, b, c, d]);
    // Trailing fetch: full rescan (the coalesced full request upgraded it).
    expect(mockRepoStatus).toHaveBeenCalledTimes(2);
    expect(mockRepoStatus).toHaveBeenLastCalledWith("repo-1", undefined, {
      includeIgnored: false,
    });
    expect(store.tabs[0]?.status).toEqual(STATUS_2);
  });

  it("is a no-op for unknown ids", async () => {
    const store = freshStore();
    await store.refreshStatus("missing");
    expect(mockRepoStatus).not.toHaveBeenCalled();
  });
});

// ---------------------------------------------------------------------------
// startTabEvents (singleton + repo-changed subscription)
// ---------------------------------------------------------------------------

describe("startTabEvents", () => {
  it("subscribes once (idempotent) and refreshes the matching tab on repo-changed", async () => {
    mockOpenRepo.mockResolvedValue(ALPHA);
    mockRepoStatus.mockResolvedValue(STATUS_1);
    await openTab("C:/repos/alpha"); // singleton store
    expect(tabStore.tabs).toHaveLength(1);

    const handlers: Array<(event: RepoChangedEvent) => void> = [];
    mockOnRepoChanged.mockImplementation((cb) => {
      handlers.push(cb);
      return Promise.resolve(() => {});
    });

    startTabEvents();
    startTabEvents();
    expect(mockOnRepoChanged).toHaveBeenCalledTimes(1);

    mockRepoStatus.mockResolvedValue(STATUS_2);
    handlers[0]?.({
      repo_id: "repo-1",
      paths: ["src/a.ts"],
      head_moved: true,
      full: false,
    });

    await vi.waitFor(() => {
      expect(mockRepoStatus).toHaveBeenCalledWith("repo-1", undefined, {
        includeIgnored: false,
      });
      expect(tabStore.tabs[0]?.status).toEqual(STATUS_2);
    });
  });

  it("bumps Tab.generation on every repo-changed event for a known tab (not for unknown repos)", async () => {
    mockOpenRepo.mockResolvedValue(ALPHA);
    mockRepoStatus.mockResolvedValue(STATUS_1);
    await openTab("C:/repos/alpha"); // singleton store
    expect(tabStore.tabs[0]?.generation).toBe(0);

    const handlers: Array<(event: RepoChangedEvent) => void> = [];
    mockOnRepoChanged.mockImplementation((cb) => {
      handlers.push(cb);
      return Promise.resolve(() => {});
    });
    startTabEvents();

    handlers[0]?.({
      repo_id: "repo-1",
      paths: ["src/a.ts"],
      head_moved: false,
      full: false,
    });
    expect(tabStore.tabs[0]?.generation).toBe(1);

    // Unknown repo: no bump.
    handlers[0]?.({ repo_id: "who-is-this", paths: [], head_moved: false, full: true });
    expect(tabStore.tabs[0]?.generation).toBe(1);

    handlers[0]?.({ repo_id: "repo-1", paths: [], head_moved: true, full: false });
    expect(tabStore.tabs[0]?.generation).toBe(2);
    await flushAsync();
  });

  it("ignores events for unknown repositories", async () => {
    const handlers: Array<(event: RepoChangedEvent) => void> = [];
    mockOnRepoChanged.mockImplementation((cb) => {
      handlers.push(cb);
      return Promise.resolve(() => {});
    });
    startTabEvents();

    handlers[0]?.({ repo_id: "who-is-this", paths: [], head_moved: false, full: true });
    await Promise.resolve(); // flush microtasks

    expect(mockRepoStatus).not.toHaveBeenCalled();
  });

  it("passes a path-scoped batch's paths to repo_status (incremental rescan)", async () => {
    mockOpenRepo.mockResolvedValue(ALPHA);
    mockRepoStatus.mockResolvedValue(STATUS_1);
    await openTab("C:/repos/alpha");
    await vi.waitFor(() => expect(mockRepoStatus).toHaveBeenCalled());
    await flushAsync();
    mockRepoStatus.mockClear();

    const handlers: Array<(event: RepoChangedEvent) => void> = [];
    mockOnRepoChanged.mockImplementation((cb) => {
      handlers.push(cb);
      return Promise.resolve(() => {});
    });
    startTabEvents();

    mockRepoStatus.mockResolvedValue(STATUS_2);
    handlers[0]?.({
      repo_id: "repo-1",
      paths: ["src/a.ts"],
      head_moved: false,
      full: false,
    });

    await vi.waitFor(() => {
      expect(mockRepoStatus).toHaveBeenCalledWith("repo-1", ["src/a.ts"], {
        includeIgnored: false,
      });
      expect(tabStore.tabs[0]?.status).toEqual(STATUS_2);
    });
  });

  it("refreshes without paths for head moves and full resyncs", async () => {
    mockOpenRepo.mockResolvedValue(ALPHA);
    mockRepoStatus.mockResolvedValue(STATUS_1);
    await openTab("C:/repos/alpha");
    await vi.waitFor(() => expect(mockRepoStatus).toHaveBeenCalled());
    await flushAsync();
    mockRepoStatus.mockClear();

    const handlers: Array<(event: RepoChangedEvent) => void> = [];
    mockOnRepoChanged.mockImplementation((cb) => {
      handlers.push(cb);
      return Promise.resolve(() => {});
    });
    startTabEvents();

    handlers[0]?.({ repo_id: "repo-1", paths: ["src/a.ts"], head_moved: true, full: false });
    handlers[0]?.({ repo_id: "repo-1", paths: [], head_moved: false, full: true });

    await vi.waitFor(() => {
      // Both batches are head_moved/full — full rescans, no paths argument.
      expect(mockRepoStatus).toHaveBeenCalledWith("repo-1", undefined, {
        includeIgnored: false,
      });
      expect(mockRepoStatus).toHaveBeenCalledTimes(2);
    });
  });

  it("defers watcher refreshes while hidden and drains one coalesced refresh per repo on visible", async () => {
    mockOpenRepo.mockResolvedValue(ALPHA);
    await openTab("C:/repos/alpha");
    mockOpenRepo.mockResolvedValue(BETA);
    await openTab("C:/repos/beta");
    await vi.waitFor(() => expect(mockRepoStatus).toHaveBeenCalledTimes(2));
    await flushAsync();
    mockRepoStatus.mockClear();

    const handlers: Array<(event: RepoChangedEvent) => void> = [];
    mockOnRepoChanged.mockImplementation((cb) => {
      handlers.push(cb);
      return Promise.resolve(() => {});
    });
    startTabEvents();

    setHidden(true);
    try {
      // Two path batches for repo-1 (must union) + a head move for repo-2
      // (upgrades the pending refresh to a full rescan).
      handlers[0]?.({ repo_id: "repo-1", paths: ["src/a.ts"], head_moved: false, full: false });
      handlers[0]?.({ repo_id: "repo-1", paths: ["src/b.ts"], head_moved: false, full: false });
      handlers[0]?.({ repo_id: "repo-2", paths: ["other.txt"], head_moved: true, full: false });
      await Promise.resolve(); // flush microtasks
      expect(mockRepoStatus).not.toHaveBeenCalled(); // hidden — no fetch
    } finally {
      setHidden(false);
    }

    document.dispatchEvent(new Event("visibilitychange"));
    await vi.waitFor(() => {
      expect(mockRepoStatus).toHaveBeenCalledWith("repo-1", ["src/a.ts", "src/b.ts"], {
        includeIgnored: false,
      });
      expect(mockRepoStatus).toHaveBeenCalledWith("repo-2", undefined, {
        includeIgnored: false,
      });
      expect(mockRepoStatus).toHaveBeenCalledTimes(2); // one drain per repo
    });

    // The pending map is drained: another visibility flip is a no-op.
    mockRepoStatus.mockClear();
    document.dispatchEvent(new Event("visibilitychange"));
    await Promise.resolve();
    expect(mockRepoStatus).not.toHaveBeenCalled();
  });
});

// ---------------------------------------------------------------------------
// Standalone function API over the singleton
// ---------------------------------------------------------------------------

describe("singleton function API", () => {
  it("getTabs/getActiveId/openTab/closeTab/setActive delegate to the shared store", async () => {
    mockOpenRepo.mockResolvedValue(ALPHA);
    await openTab("C:/repos/alpha");

    expect(tabStore.tabs).toHaveLength(1);
    expect(tabStore.activeId).toBe("repo-1");

    setActive("repo-1");
    expect(tabStore.activeId).toBe("repo-1");

    await closeTab("repo-1");
    expect(tabStore.tabs).toHaveLength(0);
    expect(tabStore.activeId).toBeNull();
  });
});

// ---------------------------------------------------------------------------
// Session persistence (relaunch restores the last open tabs)
// ---------------------------------------------------------------------------

/** In-memory session storage double. */
function memSessionStorage(): { getItem: (k: string) => string | null; setItem: (k: string, v: string) => void; data: Map<string, string> } {
  const data = new Map<string, string>();
  return {
    data,
    getItem: (k) => data.get(k) ?? null,
    setItem: (k, v) => void data.set(k, v),
  };
}

describe("session persistence", () => {
  it("persists open roots + the focused root on open/activate/close", async () => {
    const storage = memSessionStorage();
    const store = new TabStore(new RecentRepoStore(noStorage), storage);
    mockOpenRepo.mockImplementation(async (path: string) =>
      path === ALPHA.root ? ALPHA : BETA,
    );

    await store.openTab(ALPHA.root);
    expect(JSON.parse(storage.data.get("mygitui.session")!)).toEqual({
      roots: [ALPHA.root],
      activeRoot: ALPHA.root,
    });

    await store.openTab(BETA.root);
    expect(JSON.parse(storage.data.get("mygitui.session")!)).toEqual({
      roots: [ALPHA.root, BETA.root],
      activeRoot: BETA.root,
    });

    store.setActive("repo-1");
    expect(JSON.parse(storage.data.get("mygitui.session")!).activeRoot).toBe(ALPHA.root);

    await store.closeTab("repo-1");
    expect(JSON.parse(storage.data.get("mygitui.session")!)).toEqual({
      roots: [BETA.root],
      activeRoot: BETA.root,
    });
  });

  it("restoreSession reopens the stored tabs and focuses the stored root", async () => {
    const storage = memSessionStorage();
    storage.data.set(
      "mygitui.session",
      JSON.stringify({ roots: [ALPHA.root, BETA.root], activeRoot: BETA.root }),
    );
    const store = new TabStore(new RecentRepoStore(noStorage), storage);
    mockOpenRepo.mockImplementation(async (path: string) =>
      path === ALPHA.root ? ALPHA : BETA,
    );

    await store.restoreSession();

    expect(store.tabs.map((t) => t.root)).toEqual([ALPHA.root, BETA.root]);
    expect(store.activeId).toBe("repo-2");
  });

  it("restoreSession keeps strip order when opens resolve out of order", async () => {
    const storage = memSessionStorage();
    storage.data.set(
      "mygitui.session",
      JSON.stringify({ roots: [ALPHA.root, BETA.root], activeRoot: ALPHA.root }),
    );
    const store = new TabStore(new RecentRepoStore(noStorage), storage);
    // BETA opens immediately; ALPHA hangs until released — resolve order
    // must not reshuffle the strip (insert at the stored index instead).
    let releaseAlpha!: (info: typeof ALPHA) => void;
    mockOpenRepo.mockImplementation((path: string) =>
      path === ALPHA.root
        ? new Promise((resolve) => (releaseAlpha = resolve))
        : Promise.resolve(BETA),
    );

    const restored = store.restoreSession();
    await vi.waitFor(() => expect(store.tabs.map((t) => t.root)).toEqual([BETA.root]));
    releaseAlpha(ALPHA);
    await restored;

    expect(store.tabs.map((t) => t.root)).toEqual([ALPHA.root, BETA.root]);
    expect(store.activeId).toBe("repo-1");
  });

  it.each([
    [0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0],
  ])("restores three tabs in stored order after completion order %s, %s, %s", async (...order) => {
    const repos = [ALPHA, BETA, repoInfo("repo-3", "C:/repos/gamma", "gamma")];
    const storage = memSessionStorage();
    const roots = repos.map((repo) => repo.root);
    storage.data.set("mygitui.session", JSON.stringify({ roots, activeRoot: ALPHA.root }));
    const store = new TabStore(new RecentRepoStore(noStorage), storage);
    const releases = new Map<string, (info: typeof ALPHA) => void>();
    mockOpenRepo.mockImplementation((path) => new Promise((resolve) => releases.set(path, resolve)));

    const restored = store.restoreSession();
    for (const index of order) {
      const repo = repos[index]!;
      releases.get(repo.root)!(repo);
      await vi.waitFor(() => expect(store.tabs.some((tab) => tab.id === repo.repo_id)).toBe(true));
    }
    await restored;

    expect(store.tabs.map((tab) => tab.root)).toEqual(roots);
    expect(JSON.parse(storage.data.get("mygitui.session")!).roots).toEqual(roots);
  });

  it("does not replace an explicit selection when the stored active tab opens late", async () => {
    const storage = memSessionStorage();
    storage.data.set("mygitui.session", JSON.stringify({ roots: [ALPHA.root, BETA.root], activeRoot: ALPHA.root }));
    const store = new TabStore(new RecentRepoStore(noStorage), storage);
    let releaseAlpha!: (info: typeof ALPHA) => void;
    mockOpenRepo.mockImplementation((path) => path === ALPHA.root
      ? new Promise((resolve) => (releaseAlpha = resolve))
      : Promise.resolve(BETA));

    const restored = store.restoreSession();
    await vi.waitFor(() => expect(store.tabs).toHaveLength(1));
    store.setActive(BETA.repo_id);
    releaseAlpha(ALPHA);
    await restored;

    expect(store.activeId).toBe(BETA.repo_id);
  });

  it("restoreSession opens tabs in parallel, not one after another", async () => {
    const storage = memSessionStorage();
    storage.data.set(
      "mygitui.session",
      JSON.stringify({ roots: [ALPHA.root, BETA.root], activeRoot: BETA.root }),
    );
    const store = new TabStore(new RecentRepoStore(noStorage), storage);
    // Both opens hang until both have been *issued*: a serial restore would
    // never reach the second open before the first resolves.
    const issued: string[] = [];
    let release!: () => void;
    const gate = new Promise<void>((resolve) => (release = resolve));
    mockOpenRepo.mockImplementation((path: string) => {
      issued.push(path);
      return gate.then(() => (path === ALPHA.root ? ALPHA : BETA));
    });

    const restored = store.restoreSession();
    await vi.waitFor(() => expect(issued).toHaveLength(2));
    release();
    await restored;

    expect(store.tabs).toHaveLength(2);
    expect(store.activeId).toBe("repo-2");
  });

  it("starts held in the launch state until the stored session settles", async () => {
    const storage = memSessionStorage();
    storage.data.set(
      "mygitui.session",
      JSON.stringify({ roots: [ALPHA.root], activeRoot: ALPHA.root }),
    );
    const store = new TabStore(new RecentRepoStore(noStorage), storage);
    // Decided at construction so the first paint already shows the launch
    // view instead of the recents home.
    expect(store.restoring).toBe(true);
    expect(store.restoreRoot).toBe(ALPHA.root);

    let release!: (info: typeof ALPHA) => void;
    mockOpenRepo.mockImplementation(
      () => new Promise((resolve) => (release = resolve)),
    );
    const restored = store.restoreSession();
    expect(store.restoring).toBe(true);
    release(ALPHA);
    await restored;

    expect(store.restoring).toBe(false);
    expect(store.restoreRoot).toBeNull();
    expect(store.activeId).toBe("repo-1");
  });

  it("starts ready (no launch state) without a stored session", () => {
    const store = new TabStore(new RecentRepoStore(noStorage), memSessionStorage());
    expect(store.restoring).toBe(false);
    expect(store.restoreRoot).toBeNull();
  });

  it("restoreSession skips folders that no longer open and never throws", async () => {
    const storage = memSessionStorage();
    storage.data.set(
      "mygitui.session",
      JSON.stringify({ roots: [ALPHA.root, BETA.root], activeRoot: ALPHA.root }),
    );
    const store = new TabStore(new RecentRepoStore(noStorage), storage);
    mockOpenRepo.mockImplementation(async (path: string) => {
      if (path === ALPHA.root) throw new Error("not a git repository");
      return BETA;
    });

    await expect(store.restoreSession()).resolves.toBeUndefined();
    expect(store.tabs.map((t) => t.root)).toEqual([BETA.root]);
    // The stored active root (alpha) is gone — fall back to the first
    // restored tab instead of landing on the home view.
    expect(store.activeId).toBe("repo-2");
  });
});

describe("recents overlay", () => {
  it("keeps tabs open while showing recents; activating a tab returns", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    await store.openTab(ALPHA.root);

    store.showRecentRepos();
    expect(store.recentsOpen).toBe(true);
    expect(store.tabs).toHaveLength(1);

    store.setActive("repo-1");
    expect(store.recentsOpen).toBe(false);

    store.showRecentRepos();
    await store.openTab(ALPHA.root); // dedupes into the open tab
    expect(store.recentsOpen).toBe(false);
  });

  it("hideRecentRepos closes the overlay without touching tabs", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    await store.openTab(ALPHA.root);
    store.showRecentRepos();
    store.hideRecentRepos();
    expect(store.recentsOpen).toBe(false);
    expect(store.tabs).toHaveLength(1);
  });
});

describe("parseStoredSession", () => {
  it("drops malformed payloads", () => {
    expect(parseStoredSession(null)).toEqual({ roots: [], activeRoot: null });
    expect(parseStoredSession("not json")).toEqual({ roots: [], activeRoot: null });
    expect(parseStoredSession('{"roots":"nope"}')).toEqual({ roots: [], activeRoot: null });
    expect(parseStoredSession('{"roots":["ok", 42, ""], "activeRoot": 9}')).toEqual({
      roots: ["ok"],
      activeRoot: null,
    });
  });
});

// ---------------------------------------------------------------------------
// openRemoteTab / retryRemoteTab (state-machine audit regressions)
// ---------------------------------------------------------------------------

describe("openRemoteTab", () => {
  const URI = "ssh://dev-1/srv/app";
  function remoteInfo(id = "remote-repo-1") {
    return {
      repo_id: id,
      root: URI,
      name: "app",
      bare: false,
      git_dir: "/srv/app/.git",
      device_id: "dev-1",
    };
  }

  it("opens a remote repo as a tab keyed by the ssh:// URI", async () => {
    const store = freshStore();
    mockRemoteRepoOpen.mockResolvedValue(remoteInfo());
    mockRepoStatus.mockResolvedValue(status("main", 0, 0));

    const tab = await store.openRemoteTab("dev-1", "/srv/app");

    expect(mockRemoteRepoOpen).toHaveBeenCalledWith("dev-1", "/srv/app");
    expect(tab).toMatchObject({ id: "remote-repo-1", root: URI, deviceId: "dev-1" });
    expect(store.tabs).toHaveLength(1);
    expect(store.activeId).toBe("remote-repo-1");
  });

  it("a backend failure opens an offline tab; the retry upgrades it in place", async () => {
    const store = freshStore();
    mockRemoteRepoOpen.mockRejectedValueOnce(new Error("device offline"));
    const offline = await store.openRemoteTab("dev-1", "/srv/app");

    expect(offline.openError).toBe("device offline");
    expect(offline.id).toBe(URI); // no backend repo: the URI is the tab id
    expect(store.tabs).toHaveLength(1);

    mockRemoteRepoOpen.mockResolvedValueOnce(remoteInfo());
    await store.retryRemoteTab(URI);

    expect(store.tabs).toHaveLength(1); // same strip position, no duplicate
    expect(store.tabs[0]).toMatchObject({ id: "remote-repo-1", openError: null });
    expect(store.activeId).toBe("remote-repo-1");
  });

  it("a failed retry does not clobber a tab a concurrent call opened (old code spliced at -1)", async () => {
    const store = freshStore();
    // Seed: a local tab FIRST, then the offline remote tab. The local tab
    // is the victim the old stale-reference `splice(-1, 1, …)` deleted.
    mockOpenRepo.mockResolvedValue(BETA);
    await store.openTab("C:/repos/beta");
    mockRemoteRepoOpen.mockRejectedValueOnce(new Error("device offline"));
    await store.openRemoteTab("dev-1", "/srv/app");
    expect(store.tabs.map((t) => t.id)).toEqual(["repo-2", URI]);

    // Double-clicked Retry: call A hangs, call B fails fast.
    let resolveA!: (value: ReturnType<typeof remoteInfo>) => void;
    mockRemoteRepoOpen.mockImplementationOnce(
      () => new Promise((resolve) => (resolveA = resolve)),
    );
    mockRemoteRepoOpen.mockRejectedValueOnce(new Error("still offline"));
    const attemptA = store.openRemoteTab("dev-1", "/srv/app");
    const attemptB = store.openRemoteTab("dev-1", "/srv/app");
    resolveA(remoteInfo());
    await Promise.all([attemptA, attemptB]);

    // Exactly one remote tab, open, and the unrelated local tab survived.
    expect(store.tabs.map((t) => t.id)).toEqual(["repo-2", "remote-repo-1"]);
    expect(store.tabs[1]?.openError).toBeNull();
  });

  it("retries on a tab that is already open are no-ops", async () => {
    const store = freshStore();
    mockRemoteRepoOpen.mockResolvedValue(remoteInfo());
    await store.openRemoteTab("dev-1", "/srv/app");

    await store.retryRemoteTab(URI);

    expect(mockRemoteRepoOpen).toHaveBeenCalledTimes(1);
    expect(store.tabs).toHaveLength(1);
  });
});

// ---------------------------------------------------------------------------
// statusError (the no-error-state machine: stuck "Loading changes…" spinner)
// ---------------------------------------------------------------------------

describe("refreshStatus statusError", () => {
  it("a failed first status lands in statusError; a later success clears it", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    mockRepoStatus.mockRejectedValueOnce(new Error("op queue wedged"));

    await store.openTab("C:/repos/alpha");

    await vi.waitFor(() => {
      expect(store.tabs[0]?.statusError).toBe("op queue wedged");
    });
    expect(store.tabs[0]?.status).toBeNull();

    mockRepoStatus.mockResolvedValue(STATUS_1);
    await store.refreshStatus("repo-1");
    expect(store.tabs[0]?.statusError).toBeNull();
    expect(store.tabs[0]?.status).toEqual(STATUS_1);
  });

  it("a failed refresh on a loaded tab keeps the status and sets no error", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    mockRepoStatus.mockResolvedValueOnce(STATUS_1);
    await store.openTab("C:/repos/alpha");
    await vi.waitFor(() => expect(store.tabs[0]?.status).toEqual(STATUS_1));

    mockRepoStatus.mockRejectedValueOnce(new Error("boom"));
    await store.refreshStatus("repo-1");

    expect(store.tabs[0]?.status).toEqual(STATUS_1);
    expect(store.tabs[0]?.statusError).toBeNull();
  });
});

// ---------------------------------------------------------------------------
// closeTab terminal teardown (M5 contract: the FE must pty_kill per closed tab)
// ---------------------------------------------------------------------------

describe("closeTab terminal teardown", () => {
  it("closing a tab disposes the repo's terminal session", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    await store.openTab("C:/repos/alpha");
    const dispose = vi.spyOn(terminals, "dispose").mockImplementation(() => {});

    await store.closeTab("repo-1");

    expect(dispose).toHaveBeenCalledWith("repo-1");
    dispose.mockRestore();
  });

  it("closing a tab with no terminal session still closes cleanly", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    await store.openTab("C:/repos/alpha");

    await store.closeTab("repo-1");

    expect(mockCloseRepo).toHaveBeenCalledWith("repo-1");
    expect(store.tabs).toHaveLength(0);
  });

  it("closing a tab drops any pending hidden-window refresh for that repo", async () => {
    mockOpenRepo.mockResolvedValue(ALPHA);
    mockRepoStatus.mockResolvedValue(STATUS_1);
    await openTab("C:/repos/alpha");
    await vi.waitFor(() => expect(mockRepoStatus).toHaveBeenCalled());
    await flushAsync();
    mockRepoStatus.mockClear();

    const handlers: Array<(event: RepoChangedEvent) => void> = [];
    mockOnRepoChanged.mockImplementation((cb) => {
      handlers.push(cb);
      return Promise.resolve(() => {});
    });
    startTabEvents();

    setHidden(true);
    try {
      handlers[0]?.({
        repo_id: "repo-1",
        paths: ["src/a.ts"],
        head_moved: false,
        full: false,
      });
      await closeTab("repo-1");

      setHidden(false);
      document.dispatchEvent(new Event("visibilitychange"));
      await flushAsync();
      expect(mockRepoStatus).not.toHaveBeenCalled();
    } finally {
      delete (document as { visibilityState?: string }).visibilityState;
    }
  });
});

describe("Tab.status raw reactivity & batched restoreSession", () => {
  it("stores Tab.status as raw reference without deep-proxying entries", async () => {
    const store = freshStore();
    const rawStatus = status("main", 1, 0);
    mockOpenRepo.mockResolvedValue(ALPHA);
    mockRepoStatus.mockResolvedValue(rawStatus);

    await store.openTab("C:/repos/alpha");
    await vi.waitFor(() => expect(store.tabs[0]?.status).not.toBeNull());

    expect(store.tabs[0]?.status).toBe(rawStatus);
    expect(store.tabs[0]?.status?.entries).toBe(rawStatus.entries);
  });

  it("tab records spread every field (strip/issues lane copy tabs with { ...tab })", async () => {
    const store = freshStore();
    const rawStatus = status("main", 1, 0);
    mockOpenRepo.mockResolvedValue(ALPHA);
    mockRepoStatus.mockResolvedValue(rawStatus);

    const tab = await store.openTab("C:/repos/alpha");
    // Before the first status lands: null must survive the copy, not become undefined.
    expect({ ...tab }).toMatchObject({ status: null, statusError: null, openError: null });

    await vi.waitFor(() => expect(store.tabs[0]?.status).not.toBeNull());
    await flushAsync();

    const copy = { ...store.tabs[0]! };
    expect(copy.status).toBe(rawStatus);
    expect(copy.id).toBe(ALPHA.repo_id);
    expect(copy.generation).toBe(0);
    // Readers that only guard `null` (tabBadge, RepoView) must never see undefined.
    expect(copy.status).not.toBeUndefined();
  });

  it("restoreSession persists session storage once in finally and skips per-tab writes", async () => {
    const sessionWrites: string[] = [];
    const recentsWrites: string[] = [];
    const sessionData = new Map<string, string>([
      [
        "mygitui.session",
        JSON.stringify({ roots: [ALPHA.root, BETA.root], activeRoot: BETA.root }),
      ],
    ]);
    const sessionStorage = {
      getItem: (k: string) => sessionData.get(k) ?? null,
      setItem: (k: string, v: string) => {
        sessionWrites.push(k);
        sessionData.set(k, v);
      },
    };
    const recentsStorage: StorageLike = {
      getItem: () => null,
      setItem: (k: string) => {
        recentsWrites.push(k);
      },
    };
    const store = new TabStore(new RecentRepoStore(recentsStorage), sessionStorage);
    mockOpenRepo.mockImplementation(async (path: string) =>
      path === ALPHA.root ? ALPHA : BETA,
    );

    await store.restoreSession();

    expect(store.tabs.map((t) => t.root)).toEqual([ALPHA.root, BETA.root]);
    expect(store.activeId).toBe("repo-2");
    expect(sessionWrites).toHaveLength(1);
    expect(recentsWrites).toHaveLength(0);
  });

  it("unions coalesced incremental path batches without upgrading to full rescan", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    mockRepoStatus.mockResolvedValue(STATUS_1);
    await store.openTab("C:/repos/alpha");
    await vi.waitFor(() => expect(store.tabs[0]?.status).toEqual(STATUS_1));

    let release!: (value: typeof STATUS_1) => void;
    const first = new Promise<typeof STATUS_1>((resolve) => {
      release = resolve;
    });
    mockRepoStatus.mockReset();
    mockRepoStatus.mockReturnValueOnce(first).mockResolvedValue(STATUS_2);

    const a = store.refreshStatus("repo-1", ["a.ts"]);
    const b = store.refreshStatus("repo-1", ["b.ts"]);
    const c = store.refreshStatus("repo-1", ["b.ts", "c.ts"]);

    expect(mockRepoStatus).toHaveBeenCalledTimes(1);
    expect(mockRepoStatus).toHaveBeenLastCalledWith("repo-1", ["a.ts"], {
      includeIgnored: false,
    });

    release(STATUS_1);
    await Promise.all([a, b, c]);

    expect(mockRepoStatus).toHaveBeenCalledTimes(2);
    expect(mockRepoStatus).toHaveBeenLastCalledWith("repo-1", ["b.ts", "c.ts"], {
      includeIgnored: false,
    });
  });
});

// -- Paired-Host tabs (ADR 0009) ---------------------------------------------

const mockHostOpenSession = vi.mocked(hostOpenSession);
const mockProtocolRequest = vi.mocked(protocolRequest);

function hostOpenResult() {
  return {
    sessionId: "sess-1",
    checkoutId: "checkout_1",
    checkout: {
      checkout_id: "checkout_1",
      path: "/home/u/jellyplay",
      display_name: "jellyplay",
      last_opened: "2026-01-01T00:00:00Z",
      identity: {
        canonical_key: "github.com/acme/jellyplay",
        display_name: "acme/jellyplay",
      },
    },
    repoInfo: {
      repo_id: "repo-host-1",
      root: "/home/u/jellyplay",
      name: "jellyplay",
      bare: false,
      git_dir: "/home/u/jellyplay/.git",
      device_id: null,
    },
  };
}

describe("paired-Host tabs (ADR 0009)", () => {
  beforeEach(() => {
    mockHostOpenSession.mockReset();
    mockProtocolRequest.mockReset();
    mockProtocolRequest.mockResolvedValue({ detached: true });
    mockRepoStatus.mockResolvedValue(STATUS_1);
  });

  it("opens a Host tab bound to the Session with its repository identity", async () => {
    const store = freshStore();
    mockHostOpenSession.mockResolvedValue(hostOpenResult());

    const tab = await store.openHostTab("host_1", "/home/u/jellyplay");

    expect(tab.id).toBe("repo-host-1");
    expect(tab.root).toBe("host://host_1/home/u/jellyplay");
    expect(tab.hostId).toBe("host_1");
    expect(tab.checkoutId).toBe("checkout_1");
    expect(tab.sessionId).toBe("sess-1");
    expect(tab.repositoryKey).toBe("github.com/acme/jellyplay");
    expect(tab.repositoryDisplayName).toBe("acme/jellyplay");
    expect(tab.checkoutPath).toBe("/home/u/jellyplay");
    expect(store.tabs).toHaveLength(1);
  });

  it("dedupes into the existing Repository tab instead of opening a second", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    const local = await store.openTab(ALPHA.root, {
      repositoryKey: "github.com/acme/jellyplay",
    });
    mockHostOpenSession.mockResolvedValue(hostOpenResult());

    const tab = await store.openHostTab("host_1", "/home/u/jellyplay");

    expect(store.tabs).toHaveLength(1);
    expect(tab.id).toBe(local.id === "repo-1" ? "repo-host-1" : tab.id);
    expect(tab.hostId).toBe("host_1");
    expect(tab.root).toBe("host://host_1/home/u/jellyplay");
  });

  it("failed Host open yields a retryable offline tab, retry upgrades it", async () => {
    const store = freshStore();
    mockHostOpenSession.mockRejectedValueOnce(new Error("unreachable"));

    const tab = await store.openHostTab("host_1", "/home/u/jellyplay");
    expect(tab.openError).toContain("unreachable");
    expect(tab.hostId).toBe("host_1");
    expect(store.tabs).toHaveLength(1);

    mockHostOpenSession.mockResolvedValue(hostOpenResult());
    await store.retryHostTab(tab.root);

    expect(store.tabs).toHaveLength(1);
    expect(store.tabs[0]!.openError).toBeNull();
    expect(store.tabs[0]!.hostId).toBe("host_1");
    expect(store.tabs[0]!.id).toBe("repo-host-1");
  });

  it("an open landing after its placeholder was closed keeps every other tab (stale reference spliced the strip's last tab away)", async () => {
    const store = freshStore();
    mockHostOpenSession.mockRejectedValueOnce(new Error("unreachable"));
    const offline = await store.openHostTab("host_1", "/home/u/jellyplay");

    // Appended AFTER the placeholder — the strip's last tab, i.e. the one
    // `splice(-1, 1, …)` used to delete.
    mockOpenRepo.mockResolvedValue(ALPHA);
    const local = await store.openTab(ALPHA.root);
    expect(store.tabs).toHaveLength(2);

    // Retry keeps `session.open` in flight; the user closes the
    // placeholder meanwhile.
    let release!: (value: ReturnType<typeof hostOpenResult>) => void;
    const pending = new Promise<ReturnType<typeof hostOpenResult>>((resolve) => {
      release = resolve;
    });
    const base = hostOpenResult();
    mockHostOpenSession.mockReturnValueOnce(
      pending.then((opened) => ({
        ...opened,
        checkout: { ...opened.checkout, identity: null },
      })) as never,
    );
    const retry = store.retryHostTab(offline.root);
    await store.closeTab(offline.id);
    release(base);
    await retry;

    expect(store.tabs).toHaveLength(2);
    expect(store.tabs.map((t) => t.id)).toEqual([local.id, "repo-host-1"]);
  });

  it("serializes switches per tab: two quick picks land on the last-picked target", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    const tab = await store.openTab(ALPHA.root);

    const onHost = (hostId: string, sessionId: string, path: string) => {
      const base = hostOpenResult();
      return {
        ...base,
        sessionId,
        checkout: { ...base.checkout, checkout_id: `checkout_${hostId}`, path },
        repoInfo: { ...base.repoInfo, repo_id: `repo-${hostId}`, root: path },
      };
    };
    // The first pick's attach is slow; the second pick's would be fast.
    let releaseSlow!: (value: ReturnType<typeof hostOpenResult>) => void;
    const slow = new Promise<ReturnType<typeof hostOpenResult>>((resolve) => {
      releaseSlow = resolve;
    });
    mockHostOpenSession
      .mockReturnValueOnce(slow as never)
      .mockResolvedValueOnce(onHost("host_2", "sess-2", "/srv/two"));

    const first = store.switchTabHost(tab.id, { hostId: "host_1", path: "/srv/one" });
    const second = store.switchTabHost(tab.id, { hostId: "host_2", path: "/srv/two" });
    // The later pick waits for the earlier one to settle instead of
    // racing it from the same pre-switch snapshot.
    await vi.waitFor(() => expect(mockHostOpenSession).toHaveBeenCalledTimes(1));
    await flushAsync();
    await flushAsync();
    expect(mockHostOpenSession).toHaveBeenCalledTimes(1);

    releaseSlow(onHost("host_1", "sess-1", "/srv/one"));
    await first;
    await second;

    expect(mockHostOpenSession).toHaveBeenCalledTimes(2);
    expect(tab.hostId).toBe("host_2");
    expect(tab.sessionId).toBe("sess-2");
    expect(tab.root).toBe("host://host_2/srv/two");
    // The Session the tab left on the way (the first pick's result) is
    // the one detached — not the pre-switch (local) state.
    expect(mockProtocolRequest).toHaveBeenCalledWith("host_1", "session.detach", {
      sessionId: "sess-1",
    });
    expect(store.tabs).toHaveLength(1);
  });

  it("a tab closed mid-switch is not retargeted back into existence; its fresh Session is released", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    const tab = await store.openTab(ALPHA.root);

    let release!: (value: ReturnType<typeof hostOpenResult>) => void;
    const pending = new Promise<ReturnType<typeof hostOpenResult>>((resolve) => {
      release = resolve;
    });
    mockHostOpenSession.mockReturnValueOnce(pending as never);
    const switching = store.switchTabHost(tab.id, {
      hostId: "host_1",
      path: "/home/u/jellyplay",
    });
    await store.closeTab(tab.id);
    release(hostOpenResult());

    await expect(switching).rejects.toThrow("tab not open");
    expect(store.tabs).toHaveLength(0);
    expect(tab.hostId).toBeNull();
    expect(mockProtocolRequest).toHaveBeenCalledWith("host_1", "session.detach", {
      sessionId: "sess-1",
    });
  });

  it("failed switch is attach-first: the tab is left exactly as it was", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    const tab = await store.openTab(ALPHA.root);
    mockHostOpenSession.mockRejectedValue(new Error("host down"));

    await expect(
      store.switchTabHost(tab.id, { hostId: "host_1", path: "/home/u/jellyplay" }),
    ).rejects.toThrow("host down");

    expect(tab.id).toBe("repo-1");
    expect(tab.root).toBe(ALPHA.root);
    expect(tab.hostId).toBeNull();
    expect(store.tabs).toHaveLength(1);
  });

  it("a pre-switch status fetch landing after retarget does not stamp the old Checkout's status", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    // Gate the local tab's first status fetch so it lands AFTER the switch.
    let releaseOld: (value: ReturnType<typeof status>) => void = () => {};
    const oldFetch = new Promise<ReturnType<typeof status>>((resolve) => {
      releaseOld = resolve;
    });
    mockRepoStatus.mockReturnValueOnce(oldFetch as never);
    const tab = await store.openTab(ALPHA.root);

    mockHostOpenSession.mockResolvedValue(hostOpenResult());
    mockRepoStatus.mockResolvedValue(status("host-branch", 0, 0) as never);
    const switched = await store.switchTabHost(tab.id, {
      hostId: "host_1",
      path: "/home/u/jellyplay",
    });
    await flushAsync();
    expect(switched.status?.branch).toBe("host-branch");

    // The stale fetch resolves now: same tab object, old repo id — its
    // payload must be discarded, not written over the new Checkout's.
    releaseOld(status("main", 0, 0));
    await flushAsync();
    expect(switched.status?.branch).toBe("host-branch");
    expect(switched.statusError).toBeNull();
  });

  it("keeps the live layout across machine and worktree switches without a repository key", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValueOnce(ALPHA).mockResolvedValueOnce(BETA);
    const local = await store.openTab(ALPHA.root);
    layouts.setSidebarCollapsed(local.root, "left", true);
    layouts.hidePanel(local.root, "history");
    const initial = layouts.active(local.root);

    const worktree = await store.switchTabHost(local.id, { hostId: null, path: BETA.root });
    expect(layouts.active(worktree.root)).toEqual(initial);

    mockHostOpenSession.mockResolvedValue(hostOpenResult());
    const host = await store.switchTabHost(worktree.id, {
      hostId: "host_1",
      path: "/home/u/jellyplay",
    });
    expect(layouts.active(host.root)).toEqual(initial);

    layouts.resetRepo(host.root);
    mockOpenRepo.mockResolvedValueOnce(ALPHA);
    const back = await store.switchTabHost(host.id, { hostId: null, path: ALPHA.root });
    expect(layouts.active(back.root).hasOverlay).toBe(false);
    layouts.resetRepo(BETA.root);
  });

  it("keeps the source layout when the destination worktree is already open", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValueOnce(BETA).mockResolvedValueOnce(ALPHA).mockResolvedValueOnce(BETA);
    const other = await store.openTab(BETA.root);
    const current = await store.openTab(ALPHA.root);
    layouts.applyPreset(current.root, "zen");
    const switched = await store.switchTabHost(current.id, { hostId: null, path: other.root });
    expect(switched.id).toBe(other.id);
    expect(layouts.active(switched.root).presetId).toBe("zen");
    layouts.resetRepo(ALPHA.root);
    layouts.resetRepo(BETA.root);
  });

  it("switches to a Host and back to local, detaching the old Session", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    const tab = await store.openTab(ALPHA.root);
    mockHostOpenSession.mockResolvedValue(hostOpenResult());

    const switched = await store.switchTabHost(tab.id, {
      hostId: "host_1",
      path: "/home/u/jellyplay",
    });
    expect(switched.hostId).toBe("host_1");
    expect(switched.id).toBe("repo-host-1");

    const back = await store.switchTabHost(switched.id, {
      hostId: null,
      path: ALPHA.root,
    });
    expect(back.hostId).toBeNull();
    expect(back.id).toBe("repo-1");
    expect(back.root).toBe(ALPHA.root);
    expect(mockProtocolRequest).toHaveBeenCalledWith("host_1", "session.detach", {
      sessionId: "sess-1",
    });
  });
});

// -- Legacy Device grouping (ADR 0009 Phase 2) -------------------------------

describe("legacy Device grouping (ADR 0009 Phase 2)", () => {
  const DEV_URI = "ssh://dev-1/srv/jellyplay";
  const JELLYPLAY_KEY = "github.com/acme/jellyplay";

  function deviceInfo(id = "remote-repo-1") {
    return {
      repo_id: id,
      root: "/srv/jellyplay",
      name: "jellyplay",
      bare: false,
      git_dir: "/srv/jellyplay/.git",
      device_id: "dev-1",
    };
  }

  beforeEach(() => {
    repositoryIdentityCache.clear();
    mockDeviceRepoRemotes.mockReset();
    mockDeviceRepoRemotes.mockResolvedValue([
      { name: "origin", url: "git@github.com:acme/jellyplay.git" },
    ]);
    mockRepoSummary.mockReset();
  });

  afterEach(() => {
    repositoryIdentityCache.clear();
  });

  it("opens a Device tab carrying the cached identity key (no fetch)", async () => {
    const store = freshStore();
    repositoryIdentityCache.record(DEV_URI, {
      canonical_key: JELLYPLAY_KEY,
      display_name: "acme/jellyplay",
      origin_key: null,
      remote_url: "git@github.com:acme/jellyplay.git",
    });
    mockRemoteRepoOpen.mockResolvedValue(deviceInfo());

    const tab = await store.openRemoteTab("dev-1", "/srv/jellyplay");

    expect(tab.root).toBe(DEV_URI);
    expect(tab.deviceId).toBe("dev-1");
    expect(tab.checkoutPath).toBe("/srv/jellyplay");
    expect(tab.repositoryKey).toBe(JELLYPLAY_KEY);
    expect(tab.repositoryDisplayName).toBe("acme/jellyplay");
    expect(store.tabs).toHaveLength(1);
    // The cache hit means no remotes read was needed.
    expect(mockDeviceRepoRemotes).not.toHaveBeenCalled();
  });

  it("dedupes by cached identity: switches the existing tab to the Device Checkout", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    await store.openTab(ALPHA.root, { repositoryKey: JELLYPLAY_KEY });
    repositoryIdentityCache.record(DEV_URI, {
      canonical_key: JELLYPLAY_KEY,
      display_name: "acme/jellyplay",
      origin_key: null,
      remote_url: "git@github.com:acme/jellyplay.git",
    });
    mockRemoteRepoOpen.mockResolvedValue(deviceInfo());

    const tab = await store.openRemoteTab("dev-1", "/srv/jellyplay");

    expect(store.tabs).toHaveLength(1);
    expect(tab.deviceId).toBe("dev-1");
    expect(tab.root).toBe(DEV_URI);
    expect(tab.id).toBe("remote-repo-1");
  });

  it("dedupes by an explicit repositoryKey option without a cache entry", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    await store.openTab(ALPHA.root, { repositoryKey: JELLYPLAY_KEY });
    mockRemoteRepoOpen.mockResolvedValue(deviceInfo());

    const tab = await store.openRemoteTab("dev-1", "/srv/jellyplay", {
      repositoryKey: JELLYPLAY_KEY,
    });

    expect(store.tabs).toHaveLength(1);
    expect(tab.deviceId).toBe("dev-1");
    expect(tab.root).toBe(DEV_URI);
    await vi.waitFor(() => expect(repositoryIdentityCache.keyFor(DEV_URI)).toBe(JELLYPLAY_KEY));
    await store.switchTabHost(tab.id, { hostId: null, path: ALPHA.root });
    expect(repositoryIdentityCache.keyFor(DEV_URI)).toBe(JELLYPLAY_KEY);
    const reopened = await store.openRemoteTab("dev-1", "/srv/jellyplay");
    expect(reopened.root).toBe(DEV_URI);
    expect(store.tabs).toHaveLength(1);
  });

  it("learns the identity from device remotes and merges into the local tab", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    mockRepoSummary.mockResolvedValue({
      remote_url: "https://github.com/acme/jellyplay.git",
    } as never);
    const local = await store.openTab(ALPHA.root);
    await vi.waitFor(() => {
      expect(local.repositoryKey).toBe(JELLYPLAY_KEY);
    });

    mockRemoteRepoOpen.mockResolvedValue(deviceInfo());
    await store.openRemoteTab("dev-1", "/srv/jellyplay");

    // The Device tab's attach derives the same key from its remotes
    // and merges: one tab survives, now attached to the Device.
    await vi.waitFor(() => {
      expect(store.tabs).toHaveLength(1);
    });
    expect(store.tabs[0]).toMatchObject({
      deviceId: "dev-1",
      root: DEV_URI,
      repositoryKey: JELLYPLAY_KEY,
    });
    expect(repositoryIdentityCache.keyFor(DEV_URI)).toBe(JELLYPLAY_KEY);
  });

  it("switches local -> Device -> local (attach-first)", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    const tab = await store.openTab(ALPHA.root);
    // Let the local tab's identity attach settle first so the switch's
    // own attach doesn't race it (concurrent dynamic imports of the
    // mocked client can resolve inconsistently under Vitest).
    await flushAsync();
    mockRemoteRepoOpen.mockResolvedValue(deviceInfo());

    const switched = await store.switchTabHost(tab.id, {
      hostId: null,
      deviceId: "dev-1",
      path: "/srv/jellyplay",
    });
    expect(switched.deviceId).toBe("dev-1");
    expect(switched.root).toBe(DEV_URI);
    expect(switched.id).toBe("remote-repo-1");
    await vi.waitFor(() => {
      expect(switched.repositoryKey).toBe(JELLYPLAY_KEY);
    });

    const back = await store.switchTabHost(switched.id, {
      hostId: null,
      path: ALPHA.root,
    });
    expect(back.deviceId).toBeNull();
    expect(back.root).toBe(ALPHA.root);
    expect(back.id).toBe("repo-1");
  });

  it("failed Device switch leaves the tab exactly as it was", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    const tab = await store.openTab(ALPHA.root);
    mockRemoteRepoOpen.mockRejectedValue(new Error("device offline"));

    await expect(
      store.switchTabHost(tab.id, {
        hostId: null,
        deviceId: "dev-1",
        path: "/srv/jellyplay",
      }),
    ).rejects.toThrow("device offline");

    expect(tab.id).toBe("repo-1");
    expect(tab.root).toBe(ALPHA.root);
    expect(tab.deviceId).toBeNull();
    expect(store.tabs).toHaveLength(1);
  });

  it("switches a Host tab to a Device Checkout, detaching the old Session", async () => {
    const store = freshStore();
    mockOpenRepo.mockResolvedValue(ALPHA);
    const local = await store.openTab(ALPHA.root);
    await flushAsync(); // settle the local attach (see above)
    mockHostOpenSession.mockResolvedValue(hostOpenResult());
    const hostTab = await store.switchTabHost(local.id, {
      hostId: "host_1",
      path: "/home/u/jellyplay",
    });
    mockRemoteRepoOpen.mockResolvedValue(deviceInfo());

    const switched = await store.switchTabHost(hostTab.id, {
      hostId: null,
      deviceId: "dev-1",
      path: "/srv/jellyplay",
    });

    expect(switched.hostId).toBeNull();
    expect(switched.deviceId).toBe("dev-1");
    expect(switched.root).toBe(DEV_URI);
    expect(mockProtocolRequest).toHaveBeenCalledWith("host_1", "session.detach", {
      sessionId: "sess-1",
    });
  });
});
