/**
 * Unit tests for `HistoryStore` (`$lib/stores/history.svelte`). The IPC
 * client is fully mocked (`vi.mock`) — no Tauri runtime is touched. The mock
 * `streamLog` records every call and hands back per-call `deliver`/`finish`
 * handles so tests can push pages (including stale ones) on demand.
 */

import {
  afterEach,
  beforeAll,
  beforeEach,
  describe,
  expect,
  it,
  vi,
} from "vitest";
import { onRepoChanged, streamLog } from "$lib/ipc/client";
import type { RepoChangedEvent } from "$lib/ipc/types";
import { resetRepoEvents } from "$lib/events/repoEvents";
import type { CommitInfo, GraphRow, LogFilter, LogPage } from "$lib/ipc/types";
import { EMPTY_FILTER } from "./history-logic";
import { HISTORY_PREFS_PREFIX } from "./historyPrefs";
import { HistoryStore } from "$lib/stores/history.svelte";
import {
  createMemoryOfflineStorage,
  OfflineCache,
} from "$lib/offline/cache";

vi.mock("$lib/ipc/client", () => ({
  streamLog: vi.fn(),
  onRepoChanged: vi.fn(),
  // $lib/events/repoEvents (imported by history.svelte) pulls the other
  // event seams in transitively; they are never called in this suite.
  onCloneProgress: vi.fn(),
  onOpProgress: vi.fn(),
  onOpLog: vi.fn(),
  onAuthRequest: vi.fn(),
  onActionOutput: vi.fn(),
  onPtyOutput: vi.fn(),
  onPtyExit: vi.fn(),
}));

const mockStreamLog = vi.mocked(streamLog);
const mockOnRepoChanged = vi.mocked(onRepoChanged);

// ---------------------------------------------------------------------------
// Fixtures + stream harness
// ---------------------------------------------------------------------------

function sha(i: number): string {
  return (i + 1).toString(16).padStart(40, "0");
}

function commit(i: number): CommitInfo {
  return {
    sha: sha(i),
    parents: i > 0 ? [sha(i - 1)] : [],
    author: { name: `A ${i}`, email: `a${i}@x.com`, time: 1_700_000 + i, offset_minutes: 0 },
    committer: { name: `A ${i}`, email: `a${i}@x.com`, time: 1_700_000 + i, offset_minutes: 0 },
    summary: `commit ${i}`,
    refs: [],
  };
}

function makePage(
  from: number,
  count: number,
  generation = 0,
  overlap = 0,
): LogPage {
  const local = Array.from({ length: count }, (_, k) => commit(from + k));
  const commits = overlap > 0 ? [commit(from - 1), ...local] : local;
  const rows: GraphRow[] = commits.map((c) => ({ sha: c.sha, lane: 0, edges: [], lane_count: 1 }));
  return { commits, rows, next_cursor: null, generation };
}

interface StreamCall {
  repoId: string;
  filter: LogFilter;
  consumerId: string | undefined;
  deliver: (page: LogPage) => void;
  finish: () => void;
}

const calls: StreamCall[] = [];
const watcherHandlers: Array<(event: RepoChangedEvent) => void> = [];
let unlistenSpy: ReturnType<typeof vi.fn>;

beforeEach(() => {
  calls.length = 0;
  watcherHandlers.length = 0;
  unlistenSpy = vi.fn();
  mockStreamLog.mockReset();
  mockOnRepoChanged.mockReset();
  mockStreamLog.mockImplementation(((repoId: string, filter: LogFilter, onPage: (p: LogPage) => void, consumerId: string | undefined) => {
    let finish!: () => void;
    const done = new Promise<void>((resolve) => {
      finish = resolve;
    });
    calls.push({ repoId, filter, consumerId, deliver: onPage, finish });
    return done;
  }) as typeof streamLog);
  mockOnRepoChanged.mockImplementation(((cb: (event: RepoChangedEvent) => void) => {
    watcherHandlers.push(cb);
    return Promise.resolve(unlistenSpy);
  }) as typeof onRepoChanged);
});

afterEach(() => {
  vi.useRealTimers();
  resetRepoEvents(); // drops the module-owned backend subscription
  localStorage.clear(); // drop seeded per-root history prefs
});

/** Flushes pending microtasks (stream completion callbacks). */
async function flush(): Promise<void> {
  await Promise.resolve();
  await Promise.resolve();
}

// ---------------------------------------------------------------------------
// start / page append / dedupe
// ---------------------------------------------------------------------------

describe("start + page append", () => {
  it("starts a stream with the default filter and appends pages", async () => {
    const store = new HistoryStore();
    store.start("repo-1");

    expect(calls).toHaveLength(1);
    expect(calls[0]!.repoId).toBe("repo-1");
    expect(calls[0]!.filter).toEqual({
      text: null,
      regex: false,
      author: null,
      path: null,
      after_unix: null,
      before_unix: null,
      refs: [],
      follow: false,
      pickaxe: null,
    });
    expect(store.loading).toBe(true);

    calls[0]!.deliver(makePage(0, 3, 0));
    expect(store.releasedPageCount).toBe(1);
    expect(store.flat.commits).toHaveLength(3);
    expect(store.flat.rows).toHaveLength(3);
    expect(store.count).toBe(3);

    calls[0]!.finish();
    await flush();
    expect(store.loading).toBe(false);
  });

  it("passes its consumerId as the stream slot (default \"default\")", () => {
    const store = new HistoryStore();
    store.start("repo-1");
    expect(calls[0]!.consumerId).toBe("default");

    // A distinct slot per view: concurrent same-repo views (workspace
    // history, popout, file history) must never supersede each other's
    // backend walk — the backend cancels per consumer.
    const popout = new HistoryStore({ consumerId: "popout-history" });
    popout.start("repo-1");
    expect(calls[1]!.consumerId).toBe("popout-history");
    popout.destroy();
  });

  it("dedupes boundary-overlap shas across pages", () => {
    const store = new HistoryStore();
    store.start("repo-1");

    calls[0]!.deliver(makePage(0, 3, 0));
    calls[0]!.deliver(makePage(3, 2, 0, 1)); // first sha repeats sha(2)

    expect(store.flat.commits).toHaveLength(5);
    expect(store.flat.commits.filter((c) => c.sha === sha(2))).toHaveLength(1);
    expect(store.flat.rows).toHaveLength(5);
    expect(store.indexOfSha(sha(4))).toBe(4);
  });

  it("is idempotent: starting the same repo twice does not re-stream", () => {
    const store = new HistoryStore();
    store.start("repo-1");
    store.start("repo-1");
    expect(calls).toHaveLength(1);
  });

  it("switching repos resets state and restarts (generation counter too)", () => {
    const store = new HistoryStore();
    store.start("repo-1");
    calls[0]!.deliver(makePage(0, 2, 3)); // generation 3 accepted
    expect(store.generation).toBe(3);

    store.start("repo-2");
    expect(calls).toHaveLength(2);
    expect(store.releasedPageCount).toBe(0);
    expect(store.flat.commits).toHaveLength(0);
    expect(store.generation).toBe(0);

    // Cross-repo: a "lower" generation is fresh for the new repo, not stale.
    calls[1]!.deliver(makePage(0, 1, 2));
    expect(store.flat.commits).toHaveLength(1);
  });
});

// ---------------------------------------------------------------------------
// Release window / loadMore
// ---------------------------------------------------------------------------

describe("release window + loadMore", () => {
  it("releases pages in 1000-commit chunks and loadMore() releases the rest", () => {
    const store = new HistoryStore();
    store.start("repo-1");

    calls[0]!.deliver(makePage(0, 500, 0));
    calls[0]!.deliver(makePage(500, 500, 0));
    calls[0]!.deliver(makePage(1000, 500, 0));

    expect(store.releasedPageCount).toBe(2);
    expect(store.flat.commits).toHaveLength(1_000);
    expect(store.hasMore).toBe(true);
    expect(store.pendingCount).toBe(1);

    store.loadMore();
    expect(store.releasedPageCount).toBe(3);
    expect(store.flat.commits).toHaveLength(1_500);
    expect(store.hasMore).toBe(false);

    store.loadMore(); // no-op when nothing is buffered
    expect(store.releasedPageCount).toBe(3);
  });

  it("revealSha releases buffered pages until the sha is present", () => {
    const store = new HistoryStore();
    store.start("repo-1");
    calls[0]!.deliver(makePage(0, 500, 0));
    calls[0]!.deliver(makePage(500, 500, 0));
    calls[0]!.deliver(makePage(1000, 500, 0));

    expect(store.revealSha(sha(1_200))).toBe(true);
    expect(store.flat.commits).toHaveLength(1_500);
    expect(store.indexOfSha(sha(1_200))).toBe(1_200);

    expect(store.revealSha(sha(99_999))).toBe(false); // not buffered, terminates
  });
});

// ---------------------------------------------------------------------------
// Filter edits (debounced restart)
// ---------------------------------------------------------------------------

describe("filter debounce", () => {
  it("restarts the stream 200ms after a filter edit with the serialized filter", async () => {
    vi.useFakeTimers();
    const store = new HistoryStore();
    store.start("repo-1");
    calls[0]!.deliver(makePage(0, 2, 0));
    expect(store.flat.commits).toHaveLength(2);

    store.setFilter({ text: "fix" });
    store.setFilter({ author: "alice", after: "2026-01-02" });
    expect(calls).toHaveLength(1); // debounced — nothing yet
    expect(store.flat.commits).toHaveLength(2); // old results stay visible

    await vi.advanceTimersByTimeAsync(200);

    expect(calls).toHaveLength(2);
    expect(calls[1]!.filter).toEqual({
      text: "fix",
      regex: false,
      author: "alice",
      path: null,
      after_unix: 1_767_312_000,
      before_unix: null,
      refs: [],
      follow: false,
      pickaxe: null,
    });
    // The previous list stays rendered (stale retention) until the fresh
    // walk's first page swaps in — a restart must not blank the view.
    expect(store.releasedPageCount).toBe(1);
    expect(store.flat.commits).toHaveLength(2);
    expect(store.loading).toBe(true);

    calls[1]!.deliver(makePage(10, 1, 0));
    // The stale page retired, fresh page swapped in atomically.
    expect(store.releasedPageCount).toBe(1);
    expect(store.flat.commits.map((c) => c.summary)).toEqual(["commit 10"]);
  });

  it("bumps restartEpoch on every stream restart (row indices reset)", async () => {
    vi.useFakeTimers();
    const store = new HistoryStore();
    store.start("repo-1");
    const initial = store.restartEpoch;

    store.setFilter({ text: "fix" });
    await vi.advanceTimersByTimeAsync(200);
    expect(store.restartEpoch).toBe(initial + 1);

    store.restart();
    expect(store.restartEpoch).toBe(initial + 2);
  });

  it("clearFilter empties every field and restarts", async () => {
    vi.useFakeTimers();
    const store = new HistoryStore();
    store.start("repo-1");
    store.setFilter({ text: "x", path: "src/" });
    await vi.advanceTimersByTimeAsync(200);
    expect(calls).toHaveLength(2);

    store.clearFilter();
    await vi.advanceTimersByTimeAsync(200);
    expect(calls).toHaveLength(3);
    expect(calls[2]!.filter.text).toBeNull();
    expect(calls[2]!.filter.path).toBeNull();
  });

  it("exposes filterActive for the clear button", () => {
    const store = new HistoryStore();
    expect(store.filterActive).toBe(false);
    store.setFilter({ text: "a" });
    expect(store.filterActive).toBe(true);
  });

  it("restarts with the branch scope in refs and counts it as active", async () => {
    vi.useFakeTimers();
    const store = new HistoryStore();
    store.start("repo-1");

    store.setFilter({ scopeRef: "feature/login" });
    expect(store.filterActive).toBe(true); // scope alone drives the clear button
    expect(calls).toHaveLength(1); // debounced — nothing yet

    await vi.advanceTimersByTimeAsync(200);
    expect(calls).toHaveLength(2);
    expect(calls[1]!.filter.refs).toEqual(["feature/login"]);

    // Back to "All branches" — refs resets to the default walk.
    store.setFilter({ scopeRef: "" });
    await vi.advanceTimersByTimeAsync(200);
    expect(calls).toHaveLength(3);
    expect(calls[2]!.filter.refs).toEqual([]);
  });
});

// ---------------------------------------------------------------------------
// Staleness (frontend token + backend generation)
// ---------------------------------------------------------------------------

describe("staleness", () => {
  it("ignores pages delivered by a superseded stream (stale token)", async () => {
    vi.useFakeTimers();
    const store = new HistoryStore();
    store.start("repo-1");
    calls[0]!.deliver(makePage(0, 2, 0));

    store.setFilter({ text: "z" });
    await vi.advanceTimersByTimeAsync(200);
    expect(calls).toHaveLength(2);
    // Stale retention: the pre-restart list stays rendered while the new
    // walk streams.
    expect(store.flat.commits).toHaveLength(2);

    calls[0]!.deliver(makePage(50, 1, 0)); // old stream, stale token
    expect(store.flat.commits).toHaveLength(2); // still the retained list

    calls[0]!.finish(); // old stream completing must not clear loading
    await flush();
    expect(store.loading).toBe(true);

    calls[1]!.deliver(makePage(60, 1, 1));
    expect(store.flat.commits.map((c) => c.summary)).toEqual(["commit 60"]);
  });

  it("ignores pages with a stale backend generation", () => {
    const store = new HistoryStore();
    store.start("repo-1");

    calls[0]!.deliver(makePage(0, 2, 5));
    expect(store.flat.commits).toHaveLength(2);
    expect(store.generation).toBe(5);

    calls[0]!.deliver(makePage(10, 1, 4)); // older backend stream
    expect(store.flat.commits).toHaveLength(2);

    calls[0]!.deliver(makePage(20, 1, 5)); // same generation, fine
    expect(store.flat.commits).toHaveLength(3);

    calls[0]!.deliver(makePage(30, 1, 6)); // bumped generation, fine
    expect(store.flat.commits).toHaveLength(4);
    expect(store.generation).toBe(6);
  });

  it("re-baselines the gate when a fresh walk's counter restarts lower (Host daemon restart, engine fallback)", () => {
    const store = new HistoryStore();
    store.start("repo-1");
    calls[0]!.deliver(makePage(0, 2, 40));
    expect(store.generation).toBe(40);

    store.restart(); // e.g. Retry once the Host is back
    expect(calls).toHaveLength(2);
    // The same repo now answers from a backend whose counter started
    // over — these pages are the NEWEST data, not stale ones.
    calls[1]!.deliver(makePage(0, 3, 1));
    expect(store.flat.commits.map((c) => c.summary)).toEqual([
      "commit 0",
      "commit 1",
      "commit 2",
    ]);
    expect(store.generation).toBe(1);

    // Within the new walk the gate holds again.
    calls[1]!.deliver({ ...makePage(3, 1, 0), next_cursor: "c" });
    expect(store.flat.commits).toHaveLength(3);
    calls[1]!.deliver({ ...makePage(3, 1, 1), next_cursor: "c" });
    expect(store.flat.commits).toHaveLength(4);
  });
});

// ---------------------------------------------------------------------------
// Server-side walk abort (truncated / cancelled before exhaustion)
// ---------------------------------------------------------------------------

describe("server-side walk abort", () => {
  it("re-requests (grace + debounce) when the stream resolves mid-walk: last accepted page still holds a cursor", async () => {
    vi.useFakeTimers();
    const store = new HistoryStore();
    store.start("repo-1");
    // Mid-walk page — the backend promised more (cursor set) — then a
    // newer request superseded the walk (or the handle closed) and the
    // channel just closed: resolve, no error, no final page.
    calls[0]!.deliver({ ...makePage(0, 2, 0), next_cursor: "cursor-1" });
    expect(store.flat.commits).toHaveLength(2);

    calls[0]!.finish();
    await flush();
    // Aborted ≠ exhausted: must not look complete…
    expect(store.loading).toBe(true);
    // …and must re-request through the grace check + shared debounce, not
    // immediately (the exhaustion page may still be in flight).
    expect(calls).toHaveLength(1);

    await vi.advanceTimersByTimeAsync(250); // grace fires: nothing landed
    expect(calls).toHaveLength(1); // debounce armed, not elapsed
    await vi.advanceTimersByTimeAsync(200);
    expect(calls).toHaveLength(2);

    // The retried walk exhausts (final page carries a null cursor) → settles.
    calls[1]!.deliver(makePage(0, 2, 0));
    calls[1]!.finish();
    await flush();
    expect(store.loading).toBe(false);
    await vi.advanceTimersByTimeAsync(1_000);
    expect(calls).toHaveLength(2); // exhausted → no restart loop
  });

  it("treats a resolve with zero accepted pages as an abort (an exhausted walk always sends its final page)", async () => {
    vi.useFakeTimers();
    const store = new HistoryStore();
    store.start("repo-1");

    // Superseded/cancelled before the first page ever shipped.
    calls[0]!.finish();
    await flush();
    expect(store.loading).toBe(true);
    expect(calls).toHaveLength(1);

    await vi.advanceTimersByTimeAsync(250);
    expect(calls).toHaveLength(1);
    await vi.advanceTimersByTimeAsync(200);
    expect(calls).toHaveLength(2);
  });

  it("settles when the exhaustion page lands AFTER the resolve (large-payload fetch lag)", async () => {
    vi.useFakeTimers();
    const store = new HistoryStore();
    store.start("repo-1");

    // Tauri sends channel payloads over 8 KB through an async fetch
    // round-trip: the command promise resolves while the last page is
    // still in flight. Pre-fix this read as a truncation and restarted
    // forever (the eternal "Streaming…" loop on multi-page walks).
    calls[0]!.deliver({ ...makePage(0, 2, 0), next_cursor: "cursor-1" });
    calls[0]!.finish();
    await flush();
    expect(store.loading).toBe(true);

    calls[0]!.deliver(makePage(2, 2, 0)); // final page, late
    await flush();
    expect(store.loading).toBe(false);
    expect(store.flat.commits).toHaveLength(4);

    await vi.advanceTimersByTimeAsync(1_000);
    expect(calls).toHaveLength(1); // no abort restart
  });

  it("re-arms the grace check while pages keep landing after the resolve", async () => {
    vi.useFakeTimers();
    const store = new HistoryStore();
    store.start("repo-1");

    calls[0]!.deliver({ ...makePage(0, 2, 0), next_cursor: "cursor-1" });
    calls[0]!.finish();
    await flush();

    // Slow delivery under load: a page lands inside the grace window and
    // pushes the truncation check out instead of letting it fire mid-walk.
    await vi.advanceTimersByTimeAsync(200);
    calls[0]!.deliver({ ...makePage(2, 2, 0), next_cursor: "cursor-2" });
    await vi.advanceTimersByTimeAsync(200); // past the ORIGINAL grace deadline
    expect(calls).toHaveLength(1);
    expect(store.loading).toBe(true);

    calls[0]!.deliver(makePage(4, 2, 0)); // exhaustion page
    await flush();
    expect(store.loading).toBe(false);
    await vi.advanceTimersByTimeAsync(1_000);
    expect(calls).toHaveLength(1);
  });

  it("restarts every truncation at the base debounce (no backoff: per-consumer slots ended the supersession ping-pong)", async () => {
    vi.useFakeTimers();
    const store = new HistoryStore();
    store.start("repo-1");

    // First abort → grace (250 ms) + base debounce (200 ms).
    calls[0]!.deliver({ ...makePage(0, 2, 0), next_cursor: "cursor-1" });
    calls[0]!.finish();
    await flush();
    await vi.advanceTimersByTimeAsync(450);
    expect(calls).toHaveLength(2);

    // A second consecutive abort restarts after the SAME base debounce —
    // the exponential backoff existed only because two same-repo log views
    // superseded each other's single backend slot; streams now carry
    // distinct consumer ids, so an abort is a genuine truncation and there
    // is nothing to back off from.
    calls[1]!.deliver({ ...makePage(0, 2, 0), next_cursor: "cursor-2" });
    calls[1]!.finish();
    await flush();
    await vi.advanceTimersByTimeAsync(450);
    expect(calls).toHaveLength(3);

    // The retried walk exhausts → the view settles.
    calls[2]!.deliver(makePage(0, 2, 0));
    calls[2]!.finish();
    await flush();
    expect(store.loading).toBe(false);

    // A head-move restarts the stream (fresh walk, not the abort path)…
    watcherHandlers[0]!({ repo_id: "repo-1", paths: [], head_moved: true, full: false });
    expect(calls).toHaveLength(4);
    // …and the NEXT abort again restarts after the base debounce.
    calls[3]!.deliver({ ...makePage(0, 2, 0), next_cursor: "cursor-3" });
    calls[3]!.finish();
    await flush();
    await vi.advanceTimersByTimeAsync(450);
    expect(calls).toHaveLength(5);
  });

  it("does not restart an exhausted walk (final page carries a null cursor)", async () => {
    vi.useFakeTimers();
    const store = new HistoryStore();
    store.start("repo-1");

    calls[0]!.deliver(makePage(0, 2, 0)); // next_cursor: null → done
    calls[0]!.finish();
    await flush();
    expect(store.loading).toBe(false);

    await vi.advanceTimersByTimeAsync(1_000);
    expect(calls).toHaveLength(1); // complete → no re-request
  });
});

// ---------------------------------------------------------------------------
// repo-changed restart
// ---------------------------------------------------------------------------

describe("repo-changed watcher", () => {
  it("restarts the stream for the bound repo and ignores other repos", async () => {
    const store = new HistoryStore();
    store.start("repo-1");
    await flush();
    expect(mockOnRepoChanged).toHaveBeenCalledTimes(1);
    expect(watcherHandlers).toHaveLength(1);

    calls[0]!.deliver(makePage(0, 2, 1));
    expect(store.flat.commits).toHaveLength(2);

    watcherHandlers[0]!({ repo_id: "repo-1", paths: [], head_moved: true, full: false });
    expect(calls).toHaveLength(2);
    // Stale retention: the old list stays visible until the fresh walk's
    // first page swaps in.
    expect(store.releasedPageCount).toBe(1);
    expect(store.flat.commits).toHaveLength(2);

    watcherHandlers[0]!({ repo_id: "other", paths: [], head_moved: true, full: false });
    expect(calls).toHaveLength(2); // not our repo → no restart
  });

  it("ignores index-only events (stage/unstage) but restarts on full resync", async () => {
    const store = new HistoryStore();
    store.start("repo-1");
    await flush();
    expect(watcherHandlers).toHaveLength(1);

    calls[0]!.deliver(makePage(0, 2, 1));
    expect(store.flat.commits).toHaveLength(2);

    watcherHandlers[0]!({ repo_id: "repo-1", paths: [".git/index"], head_moved: false, full: false });
    expect(calls).toHaveLength(1); // index churn → no restart
    expect(store.releasedPageCount).toBe(1); // list untouched, no flash

    watcherHandlers[0]!({ repo_id: "repo-1", paths: [], head_moved: false, full: true });
    expect(calls).toHaveLength(2); // watcher resync → restart
    expect(store.releasedPageCount).toBe(1); // retained until the new walk's first page
    expect(store.flat.commits).toHaveLength(2);

    calls[1]!.deliver(makePage(100, 2, 1));
    expect(store.releasedPageCount).toBe(1); // stale page retired, fresh swapped
    expect(store.flat.commits.map((c) => c.summary)).toEqual(["commit 100", "commit 101"]);
  });

  it("ignores worktree churn (the remote poller's paths-only event)", async () => {
    // Remote poll ticks fire on every workdir save (`isSignificant` must
    // stay false for them) — stamping churn `full: true` restarted the
    // stream every poll and the header spinner never settled.
    const store = new HistoryStore();
    store.start("repo-1");
    await flush();

    calls[0]!.deliver(makePage(0, 2, 1));
    expect(store.flat.commits).toHaveLength(2);

    watcherHandlers[0]!({
      repo_id: "repo-1",
      paths: ["src/a.ts", "docs/b.md"],
      head_moved: false,
      full: false,
    });
    expect(calls).toHaveLength(1); // churn → no restart
    expect(store.releasedPageCount).toBe(1);
  });
});

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

describe("errors", () => {
  it("records stream failures and clears loading", async () => {
    mockStreamLog.mockReset();
    mockStreamLog.mockRejectedValue(new Error("boom") as never);
    const store = new HistoryStore();
    store.start("repo-1");
    await flush();
    expect(store.error).toBe("boom");
    expect(store.loading).toBe(false);
  });
});

// ---------------------------------------------------------------------------
// destroy (cancel-on-close)
// ---------------------------------------------------------------------------

describe("destroy", () => {
  it("cancels everything: deregisters the watcher, invalidates pages/timers", async () => {
    vi.useFakeTimers();
    const store = new HistoryStore();
    store.start("repo-1");
    await flush();
    calls[0]!.deliver(makePage(0, 2, 0));
    expect(store.flat.commits).toHaveLength(2);

    store.setFilter({ text: "soon-destroyed" });
    store.destroy();

    expect(store.releasedPageCount).toBe(0);
    expect(store.repoId).toBeNull();

    // The store's listener is gone: watcher events no longer restart it
    // (the backend subscription itself is module-owned and stays).
    watcherHandlers[0]!({ repo_id: "repo-1", paths: [], head_moved: true, full: false });
    expect(calls).toHaveLength(1);
    expect(unlistenSpy).not.toHaveBeenCalled();

    calls[0]!.deliver(makePage(90, 1, 0)); // stale stream → ignored
    calls[0]!.finish();
    await flush();
    expect(store.flat.commits).toHaveLength(0);
    expect(store.loading).toBe(false);

    await vi.advanceTimersByTimeAsync(500); // debounced restart was cancelled
    expect(calls).toHaveLength(1);
  });

  it("can be started again after destroy", async () => {
    const store = new HistoryStore();
    store.start("repo-1");
    store.destroy();
    store.start("repo-1");
    await flush();
    // The backend subscription is module-owned (one `listen` per event
    // name); restarting only re-registers the store's listener.
    expect(mockOnRepoChanged).toHaveBeenCalledTimes(1);

    // ...and the re-registered store still restarts on significant events.
    calls[1]!.deliver(makePage(0, 2, 1));
    watcherHandlers[0]!({ repo_id: "repo-1", paths: [], head_moved: true, full: false });
    expect(calls).toHaveLength(3);
    // Stale retention: the retained list stays until the fresh walk's
    // first page swaps in.
    expect(store.releasedPageCount).toBe(1);
    expect(store.flat.commits).toHaveLength(2);
    calls[2]!.deliver(makePage(50, 1, 1));
    expect(store.flat.commits.map((c) => c.summary)).toEqual(["commit 50"]);
  });
});

// ---------------------------------------------------------------------------
// start() restore ordering (persisted per-root filter → first stream request)
// ---------------------------------------------------------------------------

describe("start() restore ordering", () => {
  /** Seeds persisted prefs for a root, exactly as historyPrefs writes them. */
  function seedPrefs(root: string, filter: Partial<typeof EMPTY_FILTER>): void {
    localStorage.setItem(
      HISTORY_PREFS_PREFIX + root,
      JSON.stringify({ filter: { ...EMPTY_FILTER, ...filter }, selectedSha: null, detailOpen: false }),
    );
  }

  it("applies the persisted filter BEFORE the first stream request", () => {
    seedPrefs("/repo", { text: "fix", author: "Ann", path: "src/" });

    const store = new HistoryStore();
    store.start("repo-1", { root: "/repo" });

    expect(calls).toHaveLength(1);
    // The first repo_log_stream already carries the restored filter —
    // code order inside start(), not view effect order.
    expect(calls[0]!.filter.text).toBe("fix");
    expect(calls[0]!.filter.author).toBe("Ann");
    expect(calls[0]!.filter.path).toBe("src/");
    // The filter bar state matches what was streamed (the view saves it back).
    expect(store.filter.text).toBe("fix");
    expect(store.filterActive).toBe(true);
  });

  it("starts with the empty filter for a root without persisted prefs", () => {
    const store = new HistoryStore();
    store.start("repo-1", { root: "/fresh" });
    expect(calls).toHaveLength(1);
    expect(calls[0]!.filter).toEqual({
      text: null,
      regex: false,
      author: null,
      path: null,
      after_unix: null,
      before_unix: null,
      refs: [],
      follow: false,
      pickaxe: null,
    });
  });

  it("re-targets and reloads when root changes even if repoId is reused", () => {
    seedPrefs("/wt-a", { scopeRef: "main", text: "alpha" });
    seedPrefs("/wt-b", { scopeRef: "feature/b", text: "beta" });

    const store = new HistoryStore();
    store.start("repo-1", { root: "/wt-a" });
    calls[0]!.deliver(makePage(0, 2, 1));
    expect(store.count).toBe(2);
    expect(calls[0]!.filter.refs).toEqual(["main"]);
    expect(calls[0]!.filter.text).toBe("alpha");

    store.start("repo-1", { root: "/wt-b" });
    expect(calls).toHaveLength(2);
    expect(store.count).toBe(0);
    expect(calls[1]!.filter.refs).toEqual(["feature/b"]);
    expect(calls[1]!.filter.text).toBe("beta");
    store.destroy();
  });

  it("re-applies the OTHER root's persisted filter on repo switch", () => {
    seedPrefs("/a", { text: "aa" });
    seedPrefs("/b", { author: "Bee" });

    const store = new HistoryStore();
    store.start("repo-1", { root: "/a" });
    store.start("repo-2", { root: "/b" });

    expect(calls).toHaveLength(2);
    expect(calls[1]!.filter.text).toBeNull();
    expect(calls[1]!.filter.author).toBe("Bee");
  });

  it("keeps a caller-set filter when started without a root (file-history mode)", () => {
    const store = new HistoryStore({ follow: true });
    store.setFilter({ path: "src/x.ts" });
    store.start("repo-1");
    expect(calls).toHaveLength(1);
    expect(calls[0]!.filter.path).toBe("src/x.ts");
    expect(calls[0]!.filter.follow).toBe(true);
  });
});

// ---------------------------------------------------------------------------
// Restored-selection resolution (store wrapper over the pure logic)
// ---------------------------------------------------------------------------

describe("resolveRestoredSelection", () => {
  it("releases buffered pages to resolve a sha beyond the loaded window", () => {
    const store = new HistoryStore();
    store.start("repo-1");
    calls[0]!.deliver(makePage(0, 500, 0));
    calls[0]!.deliver(makePage(500, 500, 0));
    calls[0]!.deliver(makePage(1000, 500, 0)); // buffered (release cap 1000)

    expect(store.resolveRestoredSelection(sha(1_200))).toEqual({
      kind: "resolved",
      index: 1_200,
    });
    expect(store.flat.commits).toHaveLength(1_500); // reveal released the rest
  });

  it("stays pending while the stream may still deliver the commit", () => {
    const store = new HistoryStore();
    store.start("repo-1");
    // Mid-walk page (cursor set): the walk may still deliver the commit.
    calls[0]!.deliver({ ...makePage(0, 2, 0), next_cursor: "cursor-1" });

    // Stream still in flight (loading) and nothing buffered to reveal.
    expect(store.resolveRestoredSelection(sha(99_999))).toEqual({ kind: "pending" });
  });

  it("drops a commit the exhausted stream never delivered", async () => {
    const store = new HistoryStore();
    store.start("repo-1");
    calls[0]!.deliver(makePage(0, 2, 0));
    calls[0]!.finish();
    await flush(); // loading=false, buffer empty → stream exhausted

    expect(store.resolveRestoredSelection(sha(99_999))).toEqual({ kind: "dropped" });
  });
});

// ---------------------------------------------------------------------------
// Restart detach + pendingCount coalescing
// ---------------------------------------------------------------------------

describe("stream restart detach", () => {
  it("detaches the rendered snapshot in O(1): flat keeps the old arrays", () => {
    vi.useFakeTimers();
    try {
      const store = new HistoryStore();
      store.start("repo-1");
      calls[0]!.deliver(makePage(0, 3, 0));
      const detachedCommits = store.flat.commits;
      const detachedRows = store.flat.rows;

      store.restart();
      // No 50k-element copies on restart: the rendered snapshot keeps the
      // OLD arrays' identity while the fresh walk appends into a brand-new
      // index. The live index swaps only at the first new page, so
      // `count`/`indexOfSha` keep describing the rows on screen during
      // the gap (the selection highlight no longer flashes off).
      expect(store.flat.commits).toBe(detachedCommits);
      expect(store.flat.rows).toBe(detachedRows);
      expect(store.flat.commits).toHaveLength(3); // stale retention renders
      expect(store.count).toBe(3);
      expect(store.stale).toBe(true);
      expect(store.loading).toBe(true);

      // The fresh walk's first page swaps atomically onto the new arrays.
      calls[1]!.deliver(makePage(0, 2, 0));
      expect(store.flat.commits).not.toBe(detachedCommits);
      expect(store.flat.rows).not.toBe(detachedRows);
      expect(store.flat.commits).toHaveLength(2);
      expect(store.releasedPageCount).toBe(1);
      expect(store.stale).toBe(false);
      expect(store.count).toBe(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it("retains flat snapshot across back-to-back restarts before page 1 lands", () => {
    const store = new HistoryStore();
    store.start("repo-1");
    calls[0]!.deliver(makePage(0, 3, 0));
    const detachedCommits = store.flat.commits;
    const detachedRows = store.flat.rows;

    store.restart();
    store.restart();

    expect(calls).toHaveLength(3);
    expect(store.flat.commits).toBe(detachedCommits);
    expect(store.flat.rows).toBe(detachedRows);
    expect(store.flat.commits).toHaveLength(3);
    expect(store.flat.rows).toHaveLength(3);
    expect(store.releasedPageCount).toBe(1);

    // First page of the latest restart swaps cleanly onto fresh arrays.
    calls[2]!.deliver(makePage(10, 2, 0));
    expect(store.flat.commits).not.toBe(detachedCommits);
    expect(store.flat.rows).not.toBe(detachedRows);
    expect(store.flat.commits).toHaveLength(2);
    expect(store.flat.rows).toHaveLength(2);
  });
});

describe("pendingCount coalescing", () => {
  it("lands on 0→N, on drain via loadMore, and on exhaustion — not per page", () => {
    vi.useFakeTimers();
    try {
      const store = new HistoryStore();
      store.start("repo-1");

      // Pages releasing straight through (within the release cap) drain to
      // 0 each time.
      calls[0]!.deliver({ ...makePage(0, 500, 0), next_cursor: "c1" });
      calls[0]!.deliver({ ...makePage(500, 500, 0), next_cursor: "c2" });
      expect(store.pendingCount).toBe(0);

      // Cap reached: the first buffered page lands the 0→1 boundary...
      calls[0]!.deliver({ ...makePage(1000, 500, 0), next_cursor: "c3" });
      expect(store.pendingCount).toBe(1);
      // ...further buffered pages do NOT bump it per page (the stale ≥1
      // value keeps `hasMore` true; the exact count returns on the next
      // boundary event).
      calls[0]!.deliver({ ...makePage(1500, 500, 0), next_cursor: "c4" });
      calls[0]!.deliver({ ...makePage(2000, 500, 0), next_cursor: "c5" });
      expect(store.pendingCount).toBe(1);
      expect(store.hasMore).toBe(true);

      // loadMore releases the next chunk (two of the three pages): the
      // exact buffered count returns.
      store.loadMore();
      expect(store.pendingCount).toBe(1);
      // One more buffered page within the window: still no per-page write.
      calls[0]!.deliver({ ...makePage(2000, 500, 0), next_cursor: "c6" });
      expect(store.pendingCount).toBe(1);
      // The final loadMore drains: exact again, hasMore false.
      store.loadMore();
      expect(store.pendingCount).toBe(0);
      expect(store.hasMore).toBe(false);

      // The exhaustion page stays buffered (the release cap is full) and
      // still lands the exact final count and settles loading in the same
      // tick.
      calls[0]!.deliver(makePage(2500, 500, 0));
      expect(store.pendingCount).toBe(1);
      expect(store.loading).toBe(false);
    } finally {
      vi.useRealTimers();
    }
  });
});

// ---------------------------------------------------------------------------
// Offline cache (M6): a completed walk is cached encrypted; a failed
// stream (Host unreachable) replays it stale-marked instead of erroring.
// ---------------------------------------------------------------------------

describe("HistoryStore offline cache (M6)", () => {
  beforeAll(async () => {
    // jsdom may not expose WebCrypto.subtle; borrow Node's (same guard as
    // offline/cache.test.ts).
    if (!globalThis.crypto?.subtle) {
      const { webcrypto } = await import("node:crypto");
      Object.defineProperty(globalThis, "crypto", {
        value: webcrypto,
        configurable: true,
      });
    }
  });

  function rejectingStream(): void {
    mockStreamLog.mockImplementation(
      (() =>
        Promise.reject(new Error("host unreachable"))) as typeof streamLog,
    );
  }

  it("caches a completed walk and replays it stale-marked when the host is unreachable", async () => {
    const storage = createMemoryOfflineStorage();
    const cache = new OfflineCache({ enabled: true, storage });
    const store = new HistoryStore({ offlineCache: cache });
    store.start("repo-1");

    const first = makePage(0, 2, 0);
    first.next_cursor = "cursor-1";
    calls[0]!.deliver(first);
    calls[0]!.deliver(makePage(2, 2, 0)); // exhaustion page (cursor null)
    calls[0]!.finish();
    expect(store.count).toBe(4);

    // Exhaustion stored the walk (bounded, encrypted at rest).
    await vi.waitFor(async () => {
      expect(await storage.listEntries()).toHaveLength(1);
    });
    store.destroy();

    // Fresh store, unreachable Host: cached walk replays, stale-marked,
    // with no error surfaced.
    rejectingStream();
    const offline = new HistoryStore({ offlineCache: cache });
    offline.start("repo-1");
    await vi.waitFor(() => {
      expect(offline.offlineStaleAt).not.toBeNull();
    });
    expect(offline.error).toBeNull();
    expect(offline.loading).toBe(false);
    expect(offline.count).toBe(4);
    offline.destroy();
  });

  it.each([[10, 500, 1], [11, 1, 0], [2, 2501, 0]])(
    "bounds offline collection for %i pages of %i commits",
    (pages, size, writes) => {
      const cache = new OfflineCache({ enabled: false, storage: createMemoryOfflineStorage() });
      const put = vi.spyOn(cache, "put");
      const store = new HistoryStore({ offlineCache: cache });
      store.start("repo-1");
      for (let i = 0; i < pages; i++) {
        const page = makePage(i * size, size);
        if (i < pages - 1) page.next_cursor = "more";
        calls[0]!.deliver(page);
      }
      expect(put).toHaveBeenCalledTimes(writes);
      while (store.hasMore) store.loadMore();
      expect(store.count).toBe(pages * size);
      store.destroy();
    },
  );

  it("surfaces the stream error when no cached walk exists", async () => {
    const cache = new OfflineCache({
      enabled: true,
      storage: createMemoryOfflineStorage(),
    });
    rejectingStream();
    const store = new HistoryStore({ offlineCache: cache });
    store.start("repo-1");
    await vi.waitFor(() => {
      expect(store.error).toContain("host unreachable");
    });
    expect(store.offlineStaleAt).toBeNull();
    store.destroy();
  });

  it("stays inert while the cache is disabled (pref off): no store, error surfaces", async () => {
    const storage = createMemoryOfflineStorage();
    const cache = new OfflineCache({ enabled: false, storage });
    const store = new HistoryStore({ offlineCache: cache });
    store.start("repo-1");
    calls[0]!.deliver(makePage(0, 2, 0));
    calls[0]!.finish();
    // Give any (disabled) put a chance to run, then prove nothing stored.
    await Promise.resolve();
    await Promise.resolve();
    expect(await storage.listEntries()).toHaveLength(0);
    store.destroy();

    rejectingStream();
    const offline = new HistoryStore({ offlineCache: cache });
    offline.start("repo-1");
    await vi.waitFor(() => {
      expect(offline.error).toContain("host unreachable");
    });
    expect(offline.offlineStaleAt).toBeNull();
    offline.destroy();
  });
});
