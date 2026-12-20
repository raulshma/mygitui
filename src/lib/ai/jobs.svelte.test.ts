/**
 * Unit tests for the AI job store (M13): the ticket lifecycle (phase /
 * serving / delta / usage / prompt preview / terminal transitions), cancel
 * semantics, the capped persisted history ring, and aggregate usage.
 */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { AgenticRunController } from "./agenticRun.svelte";
import {
  AiJobStore,
  JOB_AGENTIC_STEP_CAP,
  JOB_HISTORY_CAP,
  JOB_HISTORY_KEY,
  JOB_PROMPT_PREVIEW_CAP,
  JOB_STREAM_CAP,
  JOB_STREAM_FLUSH_MS,
  JOB_TEXT_CAP,
  parseJobHistory,
} from "./jobs.svelte";
import type { AiJobRecord } from "./jobs.svelte";

/**
 * The streamed-delta flush runs on rAF (with a timer backstop). Tests
 * capture the frame callbacks and fire them by hand — deterministic, no
 * real-timer waits.
 */
let rafQueue: Array<() => void> = [];

/** Runs every captured frame callback (one flush tick). */
function flushDeltas(): void {
  const queued = rafQueue;
  rafQueue = [];
  for (const run of queued) run();
}

beforeEach(() => {
  rafQueue = [];
  vi.stubGlobal(
    "requestAnimationFrame",
    (cb: () => void) => (rafQueue.push(cb), rafQueue.length),
  );
  vi.stubGlobal("cancelAnimationFrame", vi.fn());
});

afterEach(() => {
  vi.unstubAllGlobals();
});

function memStorage(initial: Record<string, string> = {}) {
  const data = { ...initial };
  return {
    getItem: (key: string) => data[key] ?? null,
    setItem: (key: string, value: string) => {
      data[key] = value;
    },
    removeItem: (key: string) => {
      delete data[key];
    },
    dump: () => ({ ...data }),
  };
}

type Storage = ReturnType<typeof memStorage>;

/** Deterministic ids + clock for reproducible history order. */
let counter = 0;
function makeStore(storage: Storage | null = memStorage()) {
  let now = 1_000_000;
  counter = 0;
  const store = new AiJobStore({
    storage,
    id: () => `job-${++counter}`,
    now: () => (now += 100),
  });
  return { store, storage };
}

function record(overrides: Partial<AiJobRecord> | Record<string, unknown> = {}): AiJobRecord {
  counter += 1;
  return {
    id: `rec-${counter}`,
    repoId: "r1",
    root: null,
    repoName: "repo",
    feature: "commit-message",
    status: "done",
    startedAt: 1_000,
    elapsedMs: 500,
    backend: "opencode",
    model: "m",
    machine: null,
    usage: { inputTokens: 10, outputTokens: 20, totalTokens: 30 },
    error: null,
    text: "out",
    promptPreview: "prompt",
    agentic: null,
    ...(overrides as Partial<AiJobRecord>),
  };
}

describe("AiJobStore lifecycle", () => {
  it("begin adds a queued job and the ticket advances phases", () => {
    const { store } = makeStore();
    const ticket = store.begin({ repoId: "r1", repoName: "repo", feature: "commit-message" });
    expect(store.active[ticket.id]).toMatchObject({
      id: ticket.id,
      repoId: "r1",
      repoName: "repo",
      feature: "commit-message",
      phase: "queued",
      message: null,
    });

    ticket.phase("gathering", "reading staged diff");
    expect(store.active[ticket.id]).toMatchObject({ phase: "gathering", message: "reading staged diff" });

    ticket.serving("opencode", "m-1");
    ticket.delta("he");
    ticket.delta("llo");
    // Streamed chunks buffer until the frame flush (see flushDeltas).
    expect(store.active[ticket.id]?.streamedText).toBeNull();
    flushDeltas();
    ticket.usage({ totalTokens: 12 });
    expect(store.active[ticket.id]).toMatchObject({
      backend: "opencode",
      model: "m-1",
      streamedText: "hello",
      usage: { totalTokens: 12 },
    });

    ticket.done({
      backend: "opencode",
      model: "m-1",
      elapsedMs: 300,
      usage: { totalTokens: 12 },
      text: "hello",
    });
    expect(store.active[ticket.id]).toBeUndefined();
    expect(store.history[0]).toMatchObject({
      feature: "commit-message",
      status: "done",
      text: "hello",
      elapsedMs: 300,
    });
  });

  it("promptPreview is capped and lands in the history record", () => {
    const { store } = makeStore();
    const ticket = store.begin({ repoId: "r1", feature: "review-staged" });
    ticket.promptPreview("x".repeat(5_000));
    ticket.done({ backend: "opencode", model: null, elapsedMs: 1, usage: null, text: null });
    const record = store.history[0]!;
    expect(record.promptPreview?.length).toBe(2_000);
  });

  it("delta caps the live stream buffer (runaway model safety valve)", () => {
    const { store } = makeStore();
    const ticket = store.begin({ repoId: "r1", feature: "chat" });
    ticket.delta("a".repeat(600_000));
    expect(store.active[ticket.id]?.streamedText).toBeNull(); // over cap → dropped
    ticket.phase("generating");
    // A fresh small delta after an oversized one still lands (the store keeps
    // the last-good buffer rather than wedging).
    ticket.delta("ok");
    flushDeltas();
    expect(store.active[ticket.id]?.streamedText).toBe("ok");
  });

  it("delta keeps earlier valid chunks in a frame when a later chunk crosses JOB_STREAM_CAP", () => {
    const { store } = makeStore();
    const ticket = store.begin({ repoId: "r1", feature: "chat" });
    const base = "x".repeat(JOB_STREAM_CAP - 10);
    ticket.delta(base);
    flushDeltas();
    expect(store.active[ticket.id]?.streamedText?.length).toBe(JOB_STREAM_CAP - 10);

    // Within one frame: the first chunk fits (+6), the second crosses the cap (+10).
    // The earlier valid chunk must land instead of dropping the entire frame.
    ticket.delta("abcdef");
    ticket.delta("0123456789");
    flushDeltas();
    expect(store.active[ticket.id]?.streamedText?.length).toBe(JOB_STREAM_CAP - 4);
    expect(store.active[ticket.id]?.streamedText?.endsWith("abcdef")).toBe(true);

    // Once near/at cap, an overflowing chunk schedules no new frame flush.
    const framesBefore = rafQueue.length;
    ticket.delta("overflow");
    expect(rafQueue.length).toBe(framesBefore);
  });

  it("late delta after done() does not buffer or schedule timers/rAF", () => {
    const setTimeoutSpy = vi.spyOn(globalThis, "setTimeout");
    try {
      const { store } = makeStore();
      const ticket = store.begin({ repoId: "r1", feature: "chat" });
      ticket.done({ backend: "opencode", model: null, elapsedMs: 1, usage: null, text: "done" });

      const framesBefore = rafQueue.length;
      const timersBefore = setTimeoutSpy.mock.calls.length;
      ticket.delta("late chunk");

      expect(rafQueue.length).toBe(framesBefore);
      expect(setTimeoutSpy.mock.calls.length).toBe(timersBefore);
      expect(store.active[ticket.id]).toBeUndefined();
    } finally {
      setTimeoutSpy.mockRestore();
    }
  });

  it("delta flushes on the timer backstop when no frame fires", () => {
    vi.useFakeTimers();
    try {
      const { store } = makeStore();
      const ticket = store.begin({ repoId: "r1", feature: "chat" });
      ticket.delta("back");
      ticket.delta("stop");
      // No frame runs; the rAF callback stays queued past the backstop.
      expect(store.active[ticket.id]?.streamedText).toBeNull();
      vi.advanceTimersByTime(JOB_STREAM_FLUSH_MS);
      expect(store.active[ticket.id]?.streamedText).toBe("backstop");
      // The pending frame was cancelled with the flush.
      const before = rafQueue.length;
      flushDeltas();
      expect(store.active[ticket.id]?.streamedText).toBe("backstop");
      expect(rafQueue.length).toBeLessThanOrEqual(before);
    } finally {
      vi.useRealTimers();
    }
  });

  it("without requestAnimationFrame deltas apply synchronously (tests / SSR)", () => {
    vi.stubGlobal("requestAnimationFrame", undefined);
    const { store } = makeStore();
    const ticket = store.begin({ repoId: "r1", feature: "chat" });
    ticket.delta("im");
    ticket.delta("mediate");
    expect(store.active[ticket.id]?.streamedText).toBe("immediate");
  });

  it("a pending buffer cannot land after the job finished", () => {
    const { store } = makeStore();
    const ticket = store.begin({ repoId: "r1", feature: "chat" });
    ticket.delta("kept");
    ticket.done({ backend: "opencode", model: null, elapsedMs: 1, usage: null, text: "final" });
    expect(store.active[ticket.id]).toBeUndefined();
    expect(store.history[0]?.text).toBe("final");
    // A stale frame callback firing after finish must stay a no-op.
    flushDeltas();
    expect(store.history[0]?.text).toBe("final");
  });

  it("cancelled keeps the partial stream and moves to history", () => {    const { store } = makeStore();
    const ticket = store.begin({ repoId: "r1", feature: "chat" });
    ticket.serving("openrouter", "or-1");
    ticket.delta("partial ");
    ticket.delta("answer");
    ticket.cancelled();
    expect(store.active[ticket.id]).toBeUndefined();
    expect(store.history[0]).toMatchObject({
      status: "cancelled",
      text: "partial answer",
      backend: "openrouter",
    });
  });

  it("failed records the safe error message", () => {
    const { store } = makeStore();
    const ticket = store.begin({ repoId: "r1", feature: "explain-hunk" });
    ticket.failed("backend did not finish in time");
    expect(store.history[0]).toMatchObject({ status: "error", error: "backend did not finish in time" });
  });

  it("late terminal calls after finish are ignored", () => {
    const { store } = makeStore();
    const ticket = store.begin({ repoId: "r1", feature: "commit-message" });
    ticket.done({ backend: "opencode", model: null, elapsedMs: 1, usage: null, text: "a" });
    ticket.failed("late");
    expect(store.history).toHaveLength(1);
  });
});

describe("AiJobStore cancel", () => {
  it("cancel aborts the ticket signal and flags the request", () => {
    const { store } = makeStore();
    const ticket = store.begin({ repoId: "r1", feature: "chat" });
    expect(ticket.signal.aborted).toBe(false);
    expect(store.cancelRequested(ticket.id)).toBe(false);
    store.cancel(ticket.id);
    expect(ticket.signal.aborted).toBe(true);
    expect(store.cancelRequested(ticket.id)).toBe(true);
  });

  it("cancelAll aborts every active job", () => {
    const { store } = makeStore();
    const a = store.begin({ repoId: "r1", feature: "chat" });
    const b = store.begin({ repoId: "r2", feature: "review-staged" });
    store.cancelAll();
    expect(a.signal.aborted).toBe(true);
    expect(b.signal.aborted).toBe(true);
  });

  it("finishing clears the cancel flag", () => {
    const { store } = makeStore();
    const ticket = store.begin({ repoId: "r1", feature: "chat" });
    store.cancel(ticket.id);
    ticket.cancelled();
    expect(store.cancelRequested(ticket.id)).toBe(false);
  });
});

describe("AiJobStore queries", () => {
  it("activeForRepo / activeJob filter by repo and feature", () => {
    const { store } = makeStore();
    store.begin({ repoId: "r1", feature: "chat" });
    store.begin({ repoId: "r1", feature: "review-staged" });
    store.begin({ repoId: "r2", feature: "chat" });

    expect(store.activeForRepo("r1")).toHaveLength(2);
    expect(store.activeJob("r1", "chat")?.feature).toBe("chat");
    expect(store.activeJob("r1", "review-staged")?.feature).toBe("review-staged");
    expect(store.activeJob("r2")?.repoId).toBe("r2");
    expect(store.activeJob("nope")).toBeNull();
  });

  it("clearHistory empties memory and storage", () => {
    const storage = memStorage();
    const store = makeStore(storage).store;
    const ticket = store.begin({ repoId: "r1", feature: "chat" });
    ticket.done({ backend: "opencode", model: null, elapsedMs: 1, usage: null, text: "a" });
    expect(store.history).toHaveLength(1);
    store.clearHistory();
    expect(store.history).toHaveLength(0);
    expect(JSON.parse(storage.dump()[JOB_HISTORY_KEY]!).data).toEqual([]);
  });
});

describe("AiJobStore history persistence", () => {
  it("persists history in the versioned envelope and reloads it", () => {
    const storage = memStorage();
    const first = makeStore(storage).store;
    const ticket = first.begin({ repoId: "r1", repoName: "repo", feature: "commit-message" });
    ticket.promptPreview("the prompt");
    ticket.done({ backend: "opencode", model: "m", elapsedMs: 10, usage: { totalTokens: 3 }, text: "out" });

    const raw = storage.dump()[JOB_HISTORY_KEY]!;
    expect(JSON.parse(raw).v).toBe(1);
    const second = new AiJobStore({ storage });
    expect(second.history).toHaveLength(1);
    expect(second.history[0]).toMatchObject({
      feature: "commit-message",
      status: "done",
      text: "out",
      promptPreview: "the prompt",
    });
  });

  it("caps the history ring at JOB_HISTORY_CAP entries (newest first)", () => {
    const storage = memStorage();
    const flood = Array.from({ length: JOB_HISTORY_CAP + 30 }, (_, i) =>
      record({ id: `rec-${i}`, startedAt: i }),
    );
    storage.setItem(JOB_HISTORY_KEY, JSON.stringify({ v: 1, data: flood.reverse() }));
    const store = new AiJobStore({ storage });
    expect(store.history).toHaveLength(JOB_HISTORY_CAP);
    // Newest (highest startedAt) first.
    expect(store.history[0]!.id).toBe(`rec-${JOB_HISTORY_CAP + 29}`);
  });

  it("parseJobHistory drops malformed records but keeps valid ones", () => {
    const parsed = parseJobHistory([
      record(),
      { id: "bad" },
      null,
      record({ id: "bad-status", status: "wat" }),
      record({ id: "bad-time", startedAt: "nope" }),
    ]);
    expect(parsed).not.toBeNull();
    // Only the fully-valid record survives; the rest drop silently.
    expect(parsed).toHaveLength(1);
    expect(parsed![0]!.id).toMatch(/^rec-/);
    expect(parseJobHistory("junk")).toBeNull();
    expect(parseJobHistory(null)).toBeNull();
  });

  it("a missing storage never throws (persistence disabled)", () => {
    const { store } = makeStore(null);
    const ticket = store.begin({ repoId: "r1", feature: "chat" });
    ticket.done({ backend: "opencode", model: null, elapsedMs: 1, usage: null, text: "a" });
    expect(store.history).toHaveLength(1);
  });
});

describe("AiJobStore usageSince", () => {
  it("aggregates runs and tokens after the cutoff, per feature", () => {
    const storage = memStorage();
    storage.setItem(
      JOB_HISTORY_KEY,
      JSON.stringify({
        v: 1,
        data: [
          record({ id: "old", startedAt: 500, feature: "commit-message" }),
          record({
            id: "new-1",
            startedAt: 2_000,
            feature: "chat",
            usage: { inputTokens: 10, outputTokens: 5, totalTokens: 15, costUsd: 0.01 },
          }),
          record({
            id: "new-2",
            startedAt: 3_000,
            feature: "chat",
            usage: { totalTokens: 25 },
            status: "error",
          }),
          record({ id: "new-3", startedAt: 3_500, feature: "review-staged", usage: null }),
        ],
      }),
    );
    const store = new AiJobStore({ storage });
    const summary = store.usageSince(1_000);
    expect(summary.runs).toBe(3);
    expect(summary.totalTokens).toBe(40);
    expect(summary.inputTokens).toBe(10);
    expect(summary.outputTokens).toBe(5);
    expect(summary.costUsd).toBeCloseTo(0.01);
    expect(summary.byFeature.chat).toEqual({ runs: 2, totalTokens: 40 });
    expect(summary.byFeature["review-staged"]).toEqual({ runs: 1, totalTokens: 0 });
    // Everything before the cutoff is excluded.
    expect(store.usageSince(10_000).runs).toBe(0);
  });
});

describe("text caps on every terminal path", () => {
  it("caps the response text at JOB_TEXT_CAP for done, cancelled AND failed", () => {
    const { store } = makeStore(null);

    const done = store.begin({ repoId: "r1", feature: "review-staged" });
    done.done({
      backend: "opencode",
      model: "m",
      elapsedMs: 1,
      usage: null,
      text: "x".repeat(JOB_TEXT_CAP + 5_000),
    });

    const failed = store.begin({ repoId: "r1", feature: "review-staged" });
    failed.delta("y".repeat(JOB_STREAM_CAP));
    failed.failed("boom");

    const cancelled = store.begin({ repoId: "r1", feature: "review-staged" });
    cancelled.delta("z".repeat(JOB_STREAM_CAP));
    cancelled.cancelled();

    // 200 history records × an uncapped 500k stream would blow the
    // localStorage quota — every record carries at most JOB_TEXT_CAP.
    for (const record of store.history) {
      expect(record.text?.length).toBe(JOB_TEXT_CAP);
    }
  });

  it("parseJobHistory caps oversized stored text (payloads from pre-cap builds)", () => {
    const huge = "x".repeat(JOB_TEXT_CAP + 10_000);
    const parsed = parseJobHistory([
      {
        id: "job-1",
        repoId: "r1",
        feature: "review-staged",
        status: "error",
        startedAt: 1,
        elapsedMs: 2,
        text: huge,
        promptPreview: "p".repeat(JOB_PROMPT_PREVIEW_CAP + 500),
      },
    ]);
    expect(parsed?.[0]?.text?.length).toBe(JOB_TEXT_CAP);
    expect(parsed?.[0]?.promptPreview?.length).toBe(JOB_PROMPT_PREVIEW_CAP);
  });
});

// ---------------------------------------------------------------------------
// Agentic runs (chunk 2): controller-bound live runtime + history snapshots
// ---------------------------------------------------------------------------

describe("AiJobStore agentic runs", () => {
  /** Controller with recording reply/interrupt doubles (default timers). */
  function makeController(budget?: { maxWallClockMs?: number; maxToolCalls?: number }) {
    const replies: Array<{ requestID: string; decision: string; message: string | null }> = [];
    const controller = new AgenticRunController({
      sessionID: "sess-1",
      ...(budget ? { budget } : {}),
      reply: async (requestID, decision, message) => {
        replies.push({ requestID, decision, message: message ?? null });
      },
      interrupt: async () => undefined,
    });
    return { controller, replies };
  }

  it("bindAgentic attaches the controller and the job reads its live state", () => {
    const { store } = makeStore();
    const ticket = store.begin({ repoId: "r1", repoName: "repo", feature: "chat" });
    const job = store.active[ticket.id];
    expect(job?.agentic).toBeNull();

    const { controller } = makeController();
    store.bindAgentic(ticket.id, controller);
    expect(job?.agentic?.controller).toBe(controller);

    // Controller events reflect through the binding (same objects).
    controller.handlePermissionAsk({ id: "ask-1", action: "shell", resources: ["npm test"] });
    expect(job?.agentic?.controller.pending).toHaveLength(1);
    controller.handleToolCalled({ id: "t1", input: { command: "ls" }, executed: true });
    expect(job?.agentic?.controller.steps).toHaveLength(1);

    // Rebinding and unknown/finished jobs are ignored.
    store.bindAgentic(ticket.id, makeController().controller);
    expect(job?.agentic?.controller).toBe(controller);
    store.bindAgentic("nope", makeController().controller);
  });

  it("finish snapshots steps, approvals and the budget outcome into history", async () => {
    const { store } = makeStore();
    const ticket = store.begin({ repoId: "r1", repoName: "repo", feature: "chat" });
    const { controller } = makeController({ maxToolCalls: 10 });
    store.bindAgentic(ticket.id, controller);
    controller.handleToolCalled({ id: "t1", input: { command: "git status" }, executed: true });
    controller.handleToolFinished("t1", true);
    controller.handlePermissionAsk({ id: "a1", action: "shell", resources: ["npm test"] });
    await controller.respond("a1", "once");
    ticket.done({ backend: "opencode", model: "m", elapsedMs: 10, usage: null, text: "out" });

    const record = store.history[0];
    expect(record?.agentic).not.toBeNull();
    expect(record?.agentic?.steps).toEqual([
      expect.objectContaining({ id: "t1", tool: "shell", args: "git status", status: "ok" }),
    ]);
    expect(record?.agentic?.approvals).toMatchObject({ asked: 1, approved: 1, rejected: 0 });
    expect(record?.agentic?.budgetStopped).toBe(false);
    expect(record?.agentic?.budgetReason).toBeNull();
    // The live job is gone; the snapshot is a frozen copy.
    expect(store.active[ticket.id]).toBeUndefined();
  });

  it("budget-stopped runs record the firing cap in history", () => {
    const { store } = makeStore();
    const ticket = store.begin({ repoId: "r1", feature: "chat" });
    const { controller } = makeController({ maxToolCalls: 1 });
    store.bindAgentic(ticket.id, controller);
    controller.handleToolCalled({ id: "t1", input: {}, executed: true });
    ticket.done({ backend: "opencode", model: "m", elapsedMs: 5, usage: null, text: null });
    expect(store.history[0]?.agentic).toMatchObject({
      budgetStopped: true,
      budgetReason: "tool-calls",
    });
  });

  it("cancel settles the job as cancelled with the partial text kept", () => {
    const { store } = makeStore();
    const ticket = store.begin({ repoId: "r1", feature: "chat" });
    const { controller } = makeController();
    store.bindAgentic(ticket.id, controller);
    ticket.delta("partial answer");
    store.cancel(ticket.id);
    expect(store.cancelRequested(ticket.id)).toBe(true);
    ticket.cancelled();
    const record = store.history[0];
    expect(record?.status).toBe("cancelled");
    expect(record?.text).toBe("partial answer");
    expect(record?.agentic).not.toBeNull();
    expect(store.active[ticket.id]).toBeUndefined();
  });

  it("caps the history transcript at JOB_AGENTIC_STEP_CAP newest steps", () => {
    const { store } = makeStore();
    const ticket = store.begin({ repoId: "r1", feature: "chat" });
    const { controller } = makeController();
    store.bindAgentic(ticket.id, controller);
    for (let i = 0; i < JOB_AGENTIC_STEP_CAP + 10; i++) {
      controller.handleToolCalled({ id: `t${i}`, input: { command: `cmd ${i}` }, executed: true });
    }
    ticket.done({ backend: "opencode", model: "m", elapsedMs: 5, usage: null, text: null });
    const record = store.history[0];
    expect(record?.agentic?.steps).toHaveLength(JOB_AGENTIC_STEP_CAP);
    expect(record?.agentic?.steps[0]?.args).toBe(`cmd 10`);
  });

  it("persists and reloads the agentic snapshot through the envelope", () => {
    const storage = memStorage();
    const { store } = makeStore(storage);
    const ticket = store.begin({ repoId: "r1", feature: "chat" });
    const { controller } = makeController({ maxToolCalls: 1 });
    store.bindAgentic(ticket.id, controller);
    controller.handleToolCalled({ id: "t1", input: { command: "ls" }, executed: true });
    ticket.done({ backend: "opencode", model: "m", elapsedMs: 5, usage: null, text: null });

    const reloaded = new AiJobStore({ storage, id: () => "x", now: () => 2_000 });
    expect(reloaded.history).toHaveLength(1);
    expect(reloaded.history[0]?.agentic?.steps).toEqual([
      { id: "t1", tool: "shell", args: "ls", status: "called", at: expect.any(Number) },
    ]);
    expect(reloaded.history[0]?.agentic?.approvals).toMatchObject({
      asked: 0,
      approved: 0,
      rejected: 0,
      autoRejected: 0,
      expired: 0,
    });
    expect(reloaded.history[0]?.agentic?.budgetReason).toBe("tool-calls");
  });

  it("parseJobHistory drops malformed agentic snapshots but keeps the record", () => {
    const parsed = parseJobHistory([
      {
        id: "r1",
        repoId: "repo",
        feature: "chat",
        status: "done",
        startedAt: 1,
        elapsedMs: 2,
        agentic: { steps: "nope" },
      },
      {
        id: "r2",
        repoId: "repo",
        feature: "chat",
        status: "done",
        startedAt: 1,
        elapsedMs: 2,
        agentic: {
          steps: [
            { id: "t1", tool: "shell", args: "ls", status: "ok", at: 5 },
            { not: "a step" },
            { id: "t2", tool: 42, args: null, status: "exploded", at: "x" },
          ],
          approvals: { asked: 3, approved: -1, cancelled: 2 },
          budgetStopped: "yes",
          budgetReason: "warp-speed",
        },
      },
    ]);
    expect(parsed).toHaveLength(2);
    expect(parsed?.[0]?.agentic).toBeNull();
    const agentic = parsed?.[1]?.agentic;
    // Steps without a usable id are DROPPED (two id-less steps would
    // collide the {#each (step.id)} key and crash the keyed each).
    expect(agentic?.steps).toEqual([
      { id: "t1", tool: "shell", args: "ls", status: "ok", at: 5 },
      { id: "t2", tool: "tool", args: "", status: "called", at: 0 },
    ]);
    expect(agentic?.approvals).toEqual({
      asked: 3,
      autoRejected: 0,
      approved: 0,
      rejected: 0,
      cancelled: 2,
      expired: 0,
    });
    expect(agentic?.budgetStopped).toBe(false);
    expect(agentic?.budgetReason).toBeNull();
  });

  it("parseJobHistory drops every id-less step (duplicate-key render safety)", () => {
    const parsed = parseJobHistory([
      {
        id: "r1",
        repoId: "repo",
        feature: "chat",
        status: "cancelled",
        startedAt: 1,
        elapsedMs: 2,
        agentic: {
          steps: [
            { tool: "shell", args: "a", status: "ok", at: 1 },
            { tool: "shell", args: "b", status: "ok", at: 2 },
          ],
          approvals: {},
          budgetStopped: false,
          budgetReason: null,
        },
      },
    ]);
    expect(parsed).toHaveLength(1);
    expect(parsed?.[0]?.agentic?.steps).toEqual([]);
  });
});
