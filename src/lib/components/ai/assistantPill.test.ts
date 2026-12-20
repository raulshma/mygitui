/**
 * Status-pill selection + text (ADR 0012): priority order
 * (approval > unread error > running current > running background >
 * unread done), the 30s terminal-pill expiry into a dot, and the
 * configurable segment composition.
 */
import { describe, expect, it } from "vitest";
import {
  approvalCountdown,
  pillMainSegments,
  pillSuffixSegments,
  selectAssistantPill,
  tailPreview,
  type AssistantPillInput,
} from "./assistantPill";
import type { AiJob, AiJobRecord } from "$lib/ai/jobs.svelte";
import { ASSISTANT_PILL_PRESETS } from "$lib/ai/types";

const NOW = 1_000_000;

function job(patch: Partial<AiJob> = {}): AiJob {
  return {
    id: "j1",
    repoId: "r1",
    root: "/repo",
    repoName: "repo",
    feature: "chat",
    phase: "generating",
    message: null,
    startedAt: NOW - 5_000,
    streamedText: null,
    backend: null,
    model: null,
    machine: null,
    usage: null,
    error: null,
    agentic: null,
    ...patch,
  };
}

function record(patch: Partial<AiJobRecord> = {}): AiJobRecord {
  return {
    id: "rec1",
    repoId: "r1",
    root: "/repo",
    repoName: "repo",
    feature: "chat",
    status: "done",
    startedAt: NOW - 60_000,
    elapsedMs: 12_000,
    backend: "opencode",
    model: "m",
    machine: null,
    usage: null,
    error: null,
    text: "out",
    promptPreview: null,
    agentic: null,
    ...patch,
  };
}

function agenticWith(askedAts: number[], steps: { name: string | null; status: "ok" | "failed" | null }[] = []) {
  return {
    controller: {
      pending: askedAts.map((askedAt, i) => ({ askedAt, requestID: `q${i}` })),
      steps: steps.map((s, i) => ({ id: `s${i}`, name: s.name, status: s.status })),
      reasoningParts: [{ key: "rp", sessionID: null, text: "weighing options carefully", done: false }],
      liveUsage: { inputTokens: 10, outputTokens: 5, totalTokens: 15 },
      compaction: null,
      retry: null,
      sessionStatus: "busy",
      budgetView: () => ({ toolCalls: steps.length, maxToolCalls: 40, elapsedMs: 0, maxWallClockMs: 300_000, budgetStopped: false, budgetReason: null }),
    },
  } as unknown as AiJob["agentic"];
}

function input(patch: Partial<AssistantPillInput> = {}): AssistantPillInput {
  return {
    jobs: [],
    history: [],
    currentRoot: "/repo",
    seenJobIds: {},
    pillDeadlines: {},
    now: NOW,
    ...patch,
  };
}

describe("selectAssistantPill priority", () => {
  it("prefers a pending approval over a running turn, with expiry from the oldest ask", () => {
    const result = selectAssistantPill(
      input({
        jobs: [
          job({ id: "run", startedAt: NOW - 1_000 }),
          job({ id: "ask", root: "/other", repoId: "r2", agentic: agenticWith([NOW - 30_000, NOW - 10_000]) }),
        ],
      }),
    );
    expect(result.pill?.kind).toBe("approval");
    expect(result.pill?.root).toBe("/other");
    expect(result.pill?.approvalCount).toBe(2);
    expect(result.pill?.approvalExpiresAt).toBe(NOW - 30_000 + 120_000);
    expect(result.pill?.feature).toBe("chat");
  });

  it("surfaces diagnose approvals too (earliest expiry wins), but not diagnose progress", () => {
    const result = selectAssistantPill(
      input({
        jobs: [
          job({ id: "chat-ask", startedAt: NOW - 50_000, agentic: agenticWith([NOW - 10_000]) }),
          job({
            id: "diag-ask",
            feature: "diagnose-workflow",
            root: "/other",
            repoId: "r2",
            startedAt: NOW - 60_000,
            agentic: agenticWith([NOW - 30_000]),
          }),
        ],
      }),
    );
    expect(result.pill?.kind).toBe("approval");
    expect(result.pill?.feature).toBe("diagnose-workflow");
    expect(result.pill?.job?.id).toBe("diag-ask");

    // A diagnose run with nothing pending is status-bar-only, as are
    // its terminal records.
    expect(
      selectAssistantPill(input({ jobs: [job({ feature: "diagnose-action" })] })).pill,
    ).toBeNull();
    expect(
      selectAssistantPill(
        input({ history: [record({ feature: "diagnose-workflow", status: "error" })] }),
      ).pill,
    ).toBeNull();
  });

  it("prefers an unread error over running turns", () => {
    const result = selectAssistantPill(
      input({
        jobs: [job()],
        history: [record({ id: "err1", status: "error", root: "/other", repoId: "r2" })],
      }),
    );
    expect(result.pill?.kind).toBe("error");
    expect(result.pill?.record?.id).toBe("err1");
  });

  it("prefers the current repo's run over a background run, then the most recent", () => {
    const result = selectAssistantPill(
      input({
        jobs: [
          job({ id: "bg", root: "/other", repoId: "r2", startedAt: NOW - 1_000 }),
          job({ id: "cur", startedAt: NOW - 9_000 }),
        ],
      }),
    );
    expect(result.pill?.kind).toBe("running");
    expect(result.pill?.job?.id).toBe("cur");

    const bgOnly = selectAssistantPill(
      input({ jobs: [job({ id: "bg", root: "/other", repoId: "r2", startedAt: NOW - 1_000 })] }),
    );
    expect(bgOnly.pill?.job?.id).toBe("bg");
  });

  it("shows unread done, and collapses expired terminals to a dot", () => {
    const done = record({ id: "done1" });
    const live = selectAssistantPill(input({ history: [done] }));
    expect(live.pill?.kind).toBe("done");
    expect(live.unseenDotRoot).toBe("/repo");

    const expired = selectAssistantPill(
      input({ history: [done], pillDeadlines: { "/repo": NOW - 1 } }),
    );
    expect(expired.pill).toBeNull();
    expect(expired.unseenDotRoot).toBe("/repo");
  });

  it("an expired error does not mask a live background run", () => {
    const result = selectAssistantPill(
      input({
        jobs: [job({ id: "bg", root: "/other", repoId: "r2" })],
        history: [record({ id: "err1", status: "error" })],
        pillDeadlines: { "/repo": NOW - 1 },
      }),
    );
    expect(result.pill?.job?.id).toBe("bg");
  });

  it("seen terminals and non-chat jobs never pill", () => {
    const seen = selectAssistantPill(
      input({ history: [record({ id: "done1" })], seenJobIds: { "/repo": "done1" } }),
    );
    expect(seen.pill).toBeNull();
    expect(seen.unseenDotRoot).toBeNull();

    const feature = selectAssistantPill(
      input({ jobs: [job({ feature: "commit-message" })], history: [record({ feature: "commit-message" })] }),
    );
    expect(feature.pill).toBeNull();
  });
});

describe("pill segments", () => {
  const verbose = ASSISTANT_PILL_PRESETS.verbose;
  const standard = ASSISTANT_PILL_PRESETS.standard;
  const minimal = ASSISTANT_PILL_PRESETS.minimal;

  it("standard shows the latest tool + phase, no previews or tokens", () => {
    const j = job({
      streamedText: "streamed answer",
      agentic: agenticWith([], [
        { name: "grep", status: "ok" },
        { name: "read", status: null },
      ]),
    });
    expect(pillMainSegments(j, standard, NOW)).toEqual(["read", "Thinking"]);
    expect(pillSuffixSegments(j, standard, NOW)).toEqual(["5s", "2/40"]);
  });

  it("verbose adds stream tail, reasoning tail, and tokens in priority order", () => {
    const j = job({
      streamedText: "prefix ".repeat(30) + "the answer tail",
      agentic: agenticWith([], [{ name: "grep", status: null }]),
    });
    const segments = pillMainSegments(j, verbose, NOW);
    expect(segments[0]).toBe("grep");
    expect(segments[1]?.endsWith("the answer tail")).toBe(true);
    expect(segments[2]).toBe("weighing options carefully");
    expect(segments[3]).toBe("Thinking");
    expect(segments[4]).toBe("15 tokens");
  });

  it("minimal is phase + elapsed only", () => {
    const j = job({ streamedText: "x", agentic: agenticWith([], [{ name: "grep", status: null }]) });
    expect(pillMainSegments(j, minimal, NOW)).toEqual(["Thinking"]);
    expect(pillSuffixSegments(j, minimal, NOW)).toEqual(["5s"]);
  });

  it("single-shot jobs segment on phase + stream preview only", () => {
    const j = job({ streamedText: "hello world", message: "collecting context", phase: "gathering" });
    expect(pillMainSegments(j, verbose, NOW)).toEqual(["hello world", "collecting context"]);
    expect(pillSuffixSegments(j, verbose, NOW)).toEqual(["5s"]);
  });

  it("tailPreview keeps the freshest tail, flattened", () => {
    expect(tailPreview("a\n\n  b\tc")).toBe("a b c");
    const long = tailPreview("x".repeat(200));
    expect(long.startsWith("…")).toBe(true);
    expect(long.length).toBe(81);
  });

  it("approvalCountdown renders M:SS clamped at zero", () => {
    expect(approvalCountdown(NOW + 107_000, NOW)).toBe("1:47");
    expect(approvalCountdown(NOW - 5_000, NOW)).toBe("0:00");
  });
});
