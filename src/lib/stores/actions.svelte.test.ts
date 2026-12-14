/**
 * Unit tests for the actions store (`$lib/stores/actions.svelte`). The IPC
 * client is fully mocked (`vi.mock`) — no Tauri runtime is touched — and a
 * map-backed storage keeps persistence hermetic.
 */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  actionCancel,
  actionRun,
  onActionOutput,
  onActionOutputBatch,
} from "$lib/ipc/client";
import type { ActionOutputEvent } from "$lib/ipc/types";
import { resetRepoEvents } from "$lib/events/repoEvents";
import { getToasts } from "$lib/toast";
import {
  ActionsStore,
  actionsStore,
  ACTIONS_STORAGE_KEY,
  type ActionDef,
  type StorageLike,
} from "$lib/stores/actions.svelte";
import { MAX_RUNS, RUN_LINE_CAP } from "$lib/components/actions/actionsModel";

vi.mock("$lib/ipc/client", () => ({
  actionRun: vi.fn(),
  actionCancel: vi.fn(),
  onActionOutput: vi.fn(),
  onActionOutputBatch: vi.fn(),
  // $lib/events/repoEvents (imported by actions.svelte) pulls the other
  // event seams in transitively; they are never called in this suite.
  onRepoChanged: vi.fn(),
  onCloneProgress: vi.fn(),
  onOpProgress: vi.fn(),
  onOpLog: vi.fn(),
  onAuthRequest: vi.fn(),
  onPtyOutput: vi.fn(),
  onPtyExit: vi.fn(),
}));

const mockActionRun = vi.mocked(actionRun);
const mockActionCancel = vi.mocked(actionCancel);
const mockOnActionOutput = vi.mocked(onActionOutput);
const mockOnActionOutputBatch = vi.mocked(onActionOutputBatch);

/** Map-backed storage (never touches localStorage). */
function fakeStorage(): StorageLike & { dump: () => string } {
  const map = new Map<string, string>();
  return {
    getItem: (key) => map.get(key) ?? null,
    setItem: (key, value) => void map.set(key, value),
    dump: () => map.get(ACTIONS_STORAGE_KEY) ?? "",
  };
}

function outputEvent(
  patch: Partial<ActionOutputEvent> & { run_id: string },
): ActionOutputEvent {
  return {
    repo_id: "repo-1",
    name: "Test action",
    line: "",
    done: false,
    exit_code: null,
    outcome: null,
    ...patch,
  };
}

const DEF: ActionDef = {
  id: "def-1",
  name: "Test action",
  command: "echo hi",
  scope: "global",
};

const outputHandlers: Array<(event: ActionOutputEvent) => void> = [];
const batchOutputHandlers: Array<(events: ActionOutputEvent[]) => void> = [];
const unlistenSpy = vi.fn();

beforeEach(() => {
  outputHandlers.length = 0;
  batchOutputHandlers.length = 0;
  unlistenSpy.mockReset();
  mockActionRun.mockReset();
  mockActionCancel.mockReset();
  mockOnActionOutput.mockReset();
  mockOnActionOutputBatch.mockReset();
  mockActionRun.mockResolvedValue("run-x");
  mockActionCancel.mockResolvedValue(true);
  mockOnActionOutput.mockImplementation(
    ((cb: (event: ActionOutputEvent) => void) => {
      outputHandlers.push(cb);
      return Promise.resolve(unlistenSpy);
    }) as typeof onActionOutput,
  );
  mockOnActionOutputBatch.mockImplementation(
    ((cb: (events: ActionOutputEvent[]) => void) => {
      batchOutputHandlers.push(cb);
      return Promise.resolve(unlistenSpy);
    }) as typeof onActionOutputBatch,
  );
});

afterEach(() => {
  actionsStore.stop();
  resetRepoEvents(); // drops the module-owned backend subscription
});

/** Flushes pending microtasks (subscription chain). */
async function flush(): Promise<void> {
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();
}

/** Waits out the store's output coalescing window (`OUTPUT_FLUSH_MS` flush):
 * line events received through the event subscription apply in batches, so
 * event-path assertions follow one flush. */
async function outputFlush(): Promise<void> {
  await new Promise((resolve) => setTimeout(resolve, 120));
}

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

describe("ActionsStore config", () => {
  it("starts empty without storage and persists added defs", () => {
    const storage = fakeStorage();
    const store = new ActionsStore(storage);
    expect(store.defs).toEqual([]);

    const def = store.addDef({
      name: "  List files  ",
      command: " ls -la ",
      scope: "global",
    });
    expect(def).not.toBeNull();
    expect(def?.name).toBe("List files");
    expect(def?.command).toBe("ls -la");
    expect(store.defs).toHaveLength(1);

    // The storage got a valid snapshot.
    const reloaded = new ActionsStore(storage);
    expect(reloaded.defs.map((d) => d.name)).toEqual(["List files"]);
  });

  it("rejects empty name or command without persisting", () => {
    const storage = fakeStorage();
    const store = new ActionsStore(storage);
    expect(store.addDef({ name: "  ", command: "ls", scope: "global" })).toBeNull();
    expect(store.addDef({ name: "x", command: "", scope: "global" })).toBeNull();
    expect(store.defs).toEqual([]);
    expect(storage.dump()).toBe("");
  });

  it("addDefs adds a batch with one persist and skips invalid inputs", () => {
    const storage = fakeStorage();
    const store = new ActionsStore(storage);
    const created = store.addDefs([
      {
        name: " Dev ",
        command: " make dev ",
        scope: "repo",
        repoRoot: "/tmp/repo-1",
        kind: "watch",
        watch: true,
      },
      { name: "", command: "make test", scope: "global" },
      { name: "Lint", command: "make lint", scope: "global", kind: "lint" },
    ]);
    expect(created.map((d) => d.name)).toEqual(["Dev", "Lint"]);
    expect(store.defs).toHaveLength(2);
    expect(store.defsFor("/tmp/repo-1").map((d) => d.name)).toEqual(["Dev", "Lint"]);
    // kind/watch ride along (AI-detection metadata) and survive reload.
    expect(created[0]).toMatchObject({ kind: "watch", watch: true });
    expect(created[1]).toMatchObject({ kind: "lint" });
    expect(created[1]?.watch).toBeUndefined();
    // One persisted snapshot carries the whole batch.
    const reloaded = new ActionsStore(storage);
    expect(reloaded.defs.map((d) => d.name)).toEqual(["Dev", "Lint"]);
    expect(reloaded.defs[0]).toMatchObject({ kind: "watch", watch: true });
    // Empty / all-invalid batches create nothing and persist nothing new.
    expect(store.addDefs([])).toEqual([]);
    expect(store.addDefs([{ name: " ", command: "x", scope: "global" }])).toEqual([]);
    expect(store.defs).toHaveLength(2);
  });

  it("updates and removes defs by id", () => {
    const store = new ActionsStore(fakeStorage());
    const def = store.addDef({ name: "A", command: "a", scope: "global" })!;
    store.updateDef(def.id, {
      command: "b",
      scope: "repo",
      repoRoot: "/tmp/repo-1",
    });
    expect(store.defs[0]).toMatchObject({
      command: "b",
      scope: "repo",
      repoRoot: "/tmp/repo-1",
    });

    store.removeDef(def.id);
    expect(store.defs).toEqual([]);
  });

  it("defsFor merges global defs with the repo's own scoped defs", () => {
    const store = new ActionsStore(fakeStorage());
    store.addDef({ name: "g", command: "g", scope: "global" });
    store.addDef({
      name: "own",
      command: "o",
      scope: "repo",
      repoRoot: "/tmp/repo-1",
    });
    store.addDef({
      name: "other",
      command: "x",
      scope: "repo",
      repoRoot: "/tmp/repo-2",
    });

    expect(store.defsFor("/tmp/repo-1").map((d) => d.name)).toEqual(["g", "own"]);
    expect(store.defsFor("/tmp/repo-2").map((d) => d.name)).toEqual(["g", "other"]);
  });

  it("drops malformed persisted entries", () => {
    const storage = fakeStorage();
    storage.setItem(ACTIONS_STORAGE_KEY, JSON.stringify({ defs: [
      { id: "ok", name: "n", command: "c", scope: "global" },
      { id: 7, name: "bad" },
      { id: "no-scope", name: "n", command: "c", scope: "weird" },
      "junk",
    ] }));
    storage.setItem("other-key", "not json at all");
    const store = new ActionsStore(storage);
    expect(store.defs.map((d) => d.id)).toEqual(["ok"]);
  });

  it("drops legacy repoId-bound repo defs but keeps global ones on load", () => {
    // Pre-root-binding envelopes bound repo-scoped defs to the backend's
    // per-launch repo_id; no later relaunch can hand that id out again, so
    // those defs could never render — dropped instead of carried as dead
    // entries. Global defs were never bound and stay usable.
    const storage = fakeStorage();
    storage.setItem(ACTIONS_STORAGE_KEY, JSON.stringify({ defs: [
      { id: "keep", name: "g", command: "c", scope: "global" },
      {
        id: "dead",
        name: "old",
        command: "c",
        scope: "repo",
        repoId: "18f2a1b3c4d-1234-0",
      },
    ] }));
    const store = new ActionsStore(storage);
    expect(store.defs.map((d) => d.id)).toEqual(["keep"]);
  });
});

// ---------------------------------------------------------------------------
// Runs
// ---------------------------------------------------------------------------

describe("ActionsStore runs", () => {
  it("startActionsEvents subscribes once and routes events", async () => {
    const store = new ActionsStore(fakeStorage());
    store.startActionsEvents();
    store.startActionsEvents(); // idempotent
    await flush();

    expect(mockOnActionOutput).toHaveBeenCalledTimes(1);
    outputHandlers[0]!(outputEvent({ run_id: "r1", line: "hello" }));
    await outputFlush();

    expect(store.runsFor("repo-1")).toHaveLength(1);
    expect(store.runs[0]).toMatchObject({ run_id: "r1", lines: ["hello"], done: false, status: "running" });
    store.stop();
  });

  it("appends lines, caps them, accumulates the dropped count and finishes", () => {
    // Small cap keeps this O(n²) worst case instant.
    const store = new ActionsStore(fakeStorage(), 50);
    for (let i = 0; i < 53; i += 1) {
      store.applyOutput(outputEvent({ run_id: "r1", line: `l${i}` }));
    }
    store.applyOutput(outputEvent({ run_id: "r1", done: true, exit_code: 0 }));

    const run = store.runs[0];
    expect(run.lines).toHaveLength(50);
    // Most recent lines kept.
    expect(run.lines[0]).toBe("l3");
    expect(run.dropped).toBe(3);
    expect(run.done).toBe(true);
    expect(run.exit_code).toBe(0);
    expect(run.status).toBe("success");
    expect(store.busy("repo-1")).toBe(false);
  });

  it("classifies failure and running states", () => {
    const store = new ActionsStore(fakeStorage());
    store.applyOutput(outputEvent({ run_id: "r1", line: "boom" }));
    store.applyOutput(outputEvent({ run_id: "r1", done: true, exit_code: 2 }));
    expect(store.runs[0].status).toBe("failed");

    store.applyOutput(outputEvent({ run_id: "r2", done: true, exit_code: null }));
    // Killed without a code = failed.
    expect(store.runs[0].status).toBe("failed");

    // The typed outcome wins over the exit code: a cancelled run (exit -1,
    // same as a failure before the field existed) is its own state.
    store.applyOutput(
      outputEvent({ run_id: "r3", done: true, exit_code: -1, outcome: "cancelled" }),
    );
    expect(store.runs[0].status).toBe("cancelled");
  });

  it("creates runs for events of unknown runs and scopes them to their repo", () => {
    const store = new ActionsStore(fakeStorage());
    store.applyOutput(outputEvent({ run_id: "r1", repo_id: "repo-9", name: "other" }));
    expect(store.runsFor("repo-1")).toEqual([]);
    expect(store.runsFor("repo-9").map((r) => r.run_id)).toEqual(["r1"]);
    expect(store.busy("repo-9", "other")).toBe(true);
    expect(store.busy("repo-9", "nope")).toBe(false);
  });

  it("keeps at most MAX_RUNS runs (oldest dropped)", () => {
    const store = new ActionsStore(fakeStorage());
    for (let i = 0; i < MAX_RUNS + 5; i += 1) {
      store.applyOutput(outputEvent({ run_id: `r${i}` }));
    }
    expect(store.runs).toHaveLength(MAX_RUNS);
    // Newest first; the five oldest were evicted.
    expect(store.runs[0].run_id).toBe(`r${MAX_RUNS + 4}`);
    expect(store.runs.at(-1)?.run_id).toBe("r5");
  });

  it("run() launches via the client and pre-registers a running placeholder", async () => {
    const store = new ActionsStore(fakeStorage());
    const runId = await store.run("repo-1", DEF);
    expect(runId).toBe("run-x");
    expect(mockActionRun).toHaveBeenCalledWith("repo-1", "Test action", "echo hi");
    expect(store.runs[0]).toMatchObject({
      run_id: "run-x",
      repo_id: "repo-1",
      status: "running",
      command: "echo hi",
    });

    // Events for the same run merge into the placeholder (no duplicate).
    store.applyOutput(outputEvent({ run_id: "run-x", line: "hi", done: true, exit_code: 0 }));
    expect(store.runs.filter((r) => r.run_id === "run-x")).toHaveLength(1);
    expect(store.runs[0].status).toBe("success");
    // Merging an event keeps the command learned at launch.
    expect(store.runs[0].command).toBe("echo hi");
  });

  it("run() patches the command onto a run its events created first", async () => {
    const store = new ActionsStore(fakeStorage());
    store.applyOutput(outputEvent({ run_id: "run-x", line: "early" }));
    expect(store.runs[0].command).toBeUndefined();

    await store.run("repo-1", DEF);
    expect(store.runs).toHaveLength(1);
    expect(store.runs[0].command).toBe("echo hi");
  });

  it("runFor looks runs up by id and returns null when unknown", async () => {
    const store = new ActionsStore(fakeStorage());
    expect(store.runFor("nope")).toBeNull();
    store.applyOutput(outputEvent({ run_id: "r1" }));
    expect(store.runFor("r1")?.run_id).toBe("r1");
  });

  it("hydrateRun seeds a snapshot once and live events stay authoritative", () => {
    const store = new ActionsStore(fakeStorage());
    const snapshot = {
      run_id: "pop-1",
      repo_id: "repo-1",
      name: "Lint",
      command: "npm run lint",
      lines: ["one", "two"],
      dropped: 0,
      done: false,
      exit_code: null,
      order: 41,
      status: "running" as const,
    };
    store.hydrateRun(snapshot);
    expect(store.runFor("pop-1")).toMatchObject({ lines: ["one", "two"], command: "npm run lint" });

    // Re-hydrating the same id never duplicates or overwrites the live copy.
    store.hydrateRun({ ...snapshot, lines: ["stale"] });
    expect(store.runsFor("repo-1")).toHaveLength(1);
    expect(store.runFor("pop-1")?.lines).toEqual(["one", "two"]);

    // New events sort ahead of the hydrated run (order counter carried over).
    store.applyOutput(outputEvent({ run_id: "r2" }));
    expect(store.runs.map((r) => r.run_id)).toEqual(["r2", "pop-1"]);
  });

  it("run() toasts instead of throwing on launch failure", async () => {
    mockActionRun.mockRejectedValueOnce(new Error("3 actions running") as never);
    const store = new ActionsStore(fakeStorage());
    await expect(store.run("repo-1", DEF)).resolves.toBeNull();
    expect(
      getToasts().some((t) => t.kind === "error" && t.message.includes("3 actions running")),
    ).toBe(true);
    expect(store.runs).toEqual([]);
  });

  it("run() rejects empty commands up front", async () => {
    const store = new ActionsStore(fakeStorage());
    await expect(store.run("repo-1", { ...DEF, command: "   " })).resolves.toBeNull();
    expect(mockActionRun).not.toHaveBeenCalled();
  });

  it("cancel() delegates and toasts no-ops", async () => {
    const store = new ActionsStore(fakeStorage());
    await expect(store.cancel("r1")).resolves.toBe(true);
    expect(mockActionCancel).toHaveBeenCalledWith("r1");

    mockActionCancel.mockResolvedValueOnce(false);
    await expect(store.cancel("r1")).resolves.toBe(false);
    expect(getToasts().some((t) => t.message.includes("already finished"))).toBe(true);
  });

  it("stop deregisters the store and clears runs; the store can restart", async () => {
    const store = new ActionsStore(fakeStorage());
    store.startActionsEvents();
    await flush();
    store.applyOutput(outputEvent({ run_id: "r1" }));

    store.stop();
    expect(store.runs).toEqual([]);
    // The module owns the backend subscription (stop() must not tear it
    // down); the deregistered store simply stops receiving events.
    expect(unlistenSpy).not.toHaveBeenCalled();

    outputHandlers[0]!(outputEvent({ run_id: "r2" }));
    expect(store.runs).toEqual([]);

    store.startActionsEvents();
    await flush();
    outputHandlers[0]!(outputEvent({ run_id: "r3" }));
    await outputFlush();
    expect(store.runs.map((run) => run.run_id)).toContain("r3");
    store.stop();
  });

  it("the shared singleton participates in the same event stream", async () => {
    actionsStore.startActionsEvents();
    await flush();
    outputHandlers[0]!(outputEvent({ run_id: "s1" }));
    await outputFlush();
    expect(actionsStore.runs.map((r) => r.run_id)).toContain("s1");
  });

  it("subscribes to action-output-batch and flushes queued batches before single done event", async () => {
    const store = new ActionsStore(fakeStorage());
    store.startActionsEvents();
    await flush();

    expect(mockOnActionOutput).toHaveBeenCalledTimes(1);
    expect(mockOnActionOutputBatch).toHaveBeenCalledTimes(1);

    batchOutputHandlers[0]!([
      outputEvent({ run_id: "b1", line: "first" }),
      outputEvent({ run_id: "b1", line: "second" }),
    ]);
    // Terminal done event on action-output flushes buffered batch lines + done synchronously.
    outputHandlers[0]!(outputEvent({ run_id: "b1", done: true, exit_code: 0 }));

    const run = store.runFor("b1");
    expect(run).not.toBeNull();
    expect(run!.lines).toEqual(["first", "second"]);
    expect(run!.done).toBe(true);
    expect(run!.status).toBe("success");
    store.stop();
  });

  it("caps oversized batches and pre-slices existing lines accurately while reusing lines on empty done", () => {
    const store = new ActionsStore(fakeStorage(), 5);
    // Single batch larger than lineCap.
    store.applyOutputBatch(
      Array.from({ length: 8 }, (_, i) => outputEvent({ run_id: "cap1", line: `a${i}` })),
    );
    expect(store.runFor("cap1")?.lines).toEqual(["a3", "a4", "a5", "a6", "a7"]);
    expect(store.runFor("cap1")?.dropped).toBe(3);

    // Incremental batch crossing lineCap pre-slices surviving tail cleanly.
    store.applyOutputBatch([
      outputEvent({ run_id: "cap1", line: "a8" }),
      outputEvent({ run_id: "cap1", line: "a9" }),
    ]);
    const beforeDoneLines = store.runFor("cap1")!.lines;
    expect(beforeDoneLines).toEqual(["a5", "a6", "a7", "a8", "a9"]);
    expect(store.runFor("cap1")?.dropped).toBe(5);

    // Done event with no line reuses the immutable lines array reference.
    store.applyOutput(outputEvent({ run_id: "cap1", done: true, exit_code: 0 }));
    expect(store.runFor("cap1")?.lines).toBe(beforeDoneLines);
    expect(store.runFor("cap1")?.done).toBe(true);
  });
});
