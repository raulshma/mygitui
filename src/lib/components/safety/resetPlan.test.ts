/**
 * Unit tests for the reset-plan model (`resetPlan.ts`) — kind resolution,
 * pushed-commit counting, unknown/cautious gating, and the fact gathering
 * over an injectable ipc. No Svelte, no real IPC.
 */

import { describe, expect, it } from "vitest";
import type { CommitInfo, LogPage, RemoteContains } from "$lib/ipc/types";
import {
  computeResetPlan,
  CONTAINS_CALL_CAP,
  cautiousResetPlan,
  gatherResetFacts,
  REMOVED_RANGE_LIMIT,
  type ResetPlanInput,
  type ResetPlanIpc,
} from "./resetPlan";

function commit(sha: string, summary = `msg ${sha.slice(0, 4)}`): CommitInfo {
  return {
    sha,
    parents: [],
    author: { name: "a", email: "a@t", time: 0, offset_minutes: 0 },
    committer: { name: "a", email: "a@t", time: 0, offset_minutes: 0 },
    summary,
    refs: [],
  };
}

function row(
  sha: string,
  remotes: string[],
  unknown = false,
): RemoteContains {
  return { sha, remotes, unknown };
}

const HEAD = "h".repeat(40);
const TARGET = "t".repeat(40);

function input(patch: Partial<ResetPlanInput> = {}) {
  return {
    head: HEAD,
    target: TARGET,
    targetIsAncestorOfHead: true,
    headIsAncestorOfTarget: false,
    removed: [commit("a".repeat(40))],
    contained: new Map(),
    branch: "main",
    dirtyPaths: 0,
    mode: "soft" as const,
    removedTruncated: false,
    ...patch,
  };
}

describe("computeResetPlan — kind", () => {
  it("noop when target equals head", () => {
    const plan = computeResetPlan(input({ target: HEAD, removed: [] }));
    expect(plan.kind).toBe("noop");
    expect(plan.removedCount).toBe(0);
  });

  it("forward when head is ancestor of target (wins over the other flag)", () => {
    const plan = computeResetPlan(
      input({ headIsAncestorOfTarget: true, targetIsAncestorOfHead: true }),
    );
    expect(plan.kind).toBe("forward");
  });

  it("undo when target is ancestor of head", () => {
    expect(computeResetPlan(input()).kind).toBe("undo");
  });

  it("diverged when neither is an ancestor", () => {
    const plan = computeResetPlan(
      input({ targetIsAncestorOfHead: false, headIsAncestorOfTarget: false }),
    );
    expect(plan.kind).toBe("diverged");
  });

  it("diverged when ancestry is unknown", () => {
    const plan = computeResetPlan(
      input({ targetIsAncestorOfHead: null, headIsAncestorOfTarget: null }),
    );
    expect(plan.kind).toBe("diverged");
    expect(plan.unknown).toBe(true);
  });

  it("diverged with a null head (unborn/unknown)", () => {
    // A null head never establishes ancestry — the gather leaves both flags
    // null in that case.
    const plan = computeResetPlan(
      input({ head: null, targetIsAncestorOfHead: null, headIsAncestorOfTarget: null }),
    );
    expect(plan.kind).toBe("diverged");
    expect(plan.unknown).toBe(true);
  });
});

describe("computeResetPlan — pushed accounting", () => {
  const A = "a".repeat(40);
  const B = "b".repeat(40);
  const C = "c".repeat(40);

  it("counts removed commits a remote holds and unions their remotes sorted", () => {
    const plan = computeResetPlan(
      input({
        removed: [commit(A), commit(B), commit(C)],
        contained: new Map([
          [A, row(A, ["origin", "zeta"])],
          [B, row(B, [])],
          [C, row(C, ["fork"])],
        ]),
      }),
    );
    expect(plan.removedCount).toBe(3);
    expect(plan.pushedCount).toBe(2);
    expect(plan.pushedRemotes).toEqual(["fork", "origin", "zeta"]);
    expect(plan.touchesPushed).toBe(true);
  });

  it("treats a missing containment row as unknown (never checked)", () => {
    const plan = computeResetPlan(
      input({
        removed: [commit(A), commit(B)],
        contained: new Map([[A, row(A, [])]]),
      }),
    );
    expect(plan.unknown).toBe(true);
    expect(plan.pushedCount).toBe(0);
    // Cautious: unprovable safety still demands the ack.
    expect(plan.requiresAck).toBe(true);
    expect(plan.requiresPhrase).toBe(false);
  });

  it("treats a row marked unknown as unknown and unpushed-but-suspect", () => {
    const plan = computeResetPlan(
      input({ removed: [commit(A)], contained: new Map([[A, row(A, [], true)]]) }),
    );
    expect(plan.unknown).toBe(true);
    expect(plan.pushedCount).toBe(0);
    expect(plan.requiresAck).toBe(true);
  });
});

describe("computeResetPlan — gating", () => {
  it("pushed work demands the ack on any mode, phrase only when destructive", () => {
    const A = "a".repeat(40);
    const base = input({
      removed: [commit(A)],
      contained: new Map([[A, row(A, ["origin"])]]),
    });
    const soft = computeResetPlan(base);
    expect(soft.requiresAck).toBe(true);
    expect(soft.requiresPhrase).toBe(false);
    expect(soft.destructive).toBe(false);

    const hard = computeResetPlan({ ...base, mode: "hard" });
    expect(hard.requiresAck).toBe(true);
    expect(hard.requiresPhrase).toBe(true);
    expect(hard.destructive).toBe(true);

    expect(computeResetPlan({ ...base, mode: "keep" }).requiresPhrase).toBe(true);
    expect(computeResetPlan({ ...base, mode: "merge" }).requiresPhrase).toBe(true);
  });

  it("local-only work needs no gate even on hard", () => {
    const A = "a".repeat(40);
    const plan = computeResetPlan(
      input({
        mode: "hard",
        removed: [commit(A)],
        contained: new Map([[A, row(A, [])]]),
      }),
    );
    expect(plan.unknown).toBe(false);
    expect(plan.requiresAck).toBe(false);
    expect(plan.requiresPhrase).toBe(false);
  });

  it("confirm phrase is the branch name, or reset when detached", () => {
    expect(computeResetPlan(input()).confirmPhrase).toBe("main");
    expect(computeResetPlan(input({ branch: null })).confirmPhrase).toBe(
      "reset",
    );
  });

  it("noop/forward with verified facts needs no gate", () => {
    const noop = computeResetPlan(
      input({ target: HEAD, removed: [], mode: "hard" }),
    );
    expect(noop.requiresAck).toBe(false);

    const forward = computeResetPlan(
      input({ headIsAncestorOfTarget: true, targetIsAncestorOfHead: false, removed: [], mode: "hard" }),
    );
    expect(forward.requiresAck).toBe(false);
    expect(forward.unknown).toBe(false);
  });

  it("counts dirty paths through the input without gating on them", () => {
    const plan = computeResetPlan(input({ dirtyPaths: 4 }));
    expect(plan.kind).toBe("undo");
  });
});

describe("cautiousResetPlan", () => {
  it("is the fully-unknown fallback: ack, no phrase, detached phrase base", () => {
    const plan = cautiousResetPlan("hard");
    expect(plan.kind).toBe("diverged");
    expect(plan.unknown).toBe(true);
    expect(plan.requiresAck).toBe(true);
    expect(plan.requiresPhrase).toBe(false);
    expect(plan.confirmPhrase).toBe("reset");
    expect(plan.destructive).toBe(true);
  });
});

// ---------------------------------------------------------------------------
// gatherResetFacts over a fake ipc
// ---------------------------------------------------------------------------

function page(commits: CommitInfo[]): LogPage {
  return { commits, rows: [], next_cursor: null, generation: 0 };
}

interface IpcCalls {
  headFilters: unknown[];
  targetFilters: unknown[];
  removedFilters: unknown[];
  forwardFilters: unknown[];
  mergeBaseArgs: Array<[string, string]>;
  containsShas: string[][];
}

/** Fake ipc: walks scripted per `refs` root + exclusion direction. */
function fakeIpc(
  opts: {
    head?: string | null;
    target?: string | null;
    removed?: CommitInfo[];
    forward?: CommitInfo[];
    mergeBase?: string | null;
    contains?: RemoteContains[];
    failBranches?: boolean;
  } = {},
): ResetPlanIpc & { calls: IpcCalls } {
  const calls: IpcCalls = {
    headFilters: [],
    targetFilters: [],
    removedFilters: [],
    forwardFilters: [],
    mergeBaseArgs: [],
    containsShas: [],
  };
  return {
    calls,
    async logCommits(_repoId, filter) {
      const root = filter.refs[0] ?? "";
      if (root === "HEAD") {
        calls.headFilters.push(filter);
        return page(opts.head === null || opts.head === undefined ? [] : [commit(opts.head)]);
      }
      const excluded = filter.exclude_refs?.[0];
      if (excluded !== undefined && excluded === opts.head) {
        // Forward walk: roots [target], hide [head].
        calls.forwardFilters.push(filter);
        return page(opts.forward ?? []);
      }
      if (excluded !== undefined) {
        // Removed walk: roots [head], hide [target].
        calls.removedFilters.push(filter);
        return page(opts.removed ?? []);
      }
      calls.targetFilters.push(filter);
      return page(opts.target === null || opts.target === undefined ? [] : [commit(opts.target)]);
    },
    async mergeBase(_repoId, a, b) {
      calls.mergeBaseArgs.push([a, b]);
      if (opts.mergeBase === undefined) return b; // default: target under head
      return opts.mergeBase;
    },
    async remoteContains(_repoId, shas) {
      calls.containsShas.push(shas);
      return opts.contains ?? shas.map((sha) => row(sha, []));
    },
    async branches() {
      if (opts.failBranches) return Promise.reject(new Error("boom"));
      return [{ name: "main", sha: opts.head ?? HEAD, upstream: "origin/main", ahead: 0, behind: 0, gone: false, is_head: true }];
    },
  };
}

describe("gatherResetFacts", () => {
  it("undo: gathers head, branch, ancestry, removed range and containment", async () => {
    const A = "a".repeat(40);
    const ipc = fakeIpc({
      head: HEAD,
      target: TARGET,
      removed: [commit(A)],
      mergeBase: TARGET,
      contains: [row(TARGET, []), row(A, ["origin"])],
    });
    const facts = await gatherResetFacts("repo", TARGET, ipc);
    expect(facts.head).toBe(HEAD);
    expect(facts.branch).toBe("main");
    expect(facts.targetSha).toBe(TARGET);
    expect(facts.targetIsAncestorOfHead).toBe(true);
    expect(facts.headIsAncestorOfTarget).toBe(false);
    expect(facts.removed.map((c) => c.sha)).toEqual([A]);
    expect(facts.contained.get(A)?.remotes).toEqual(["origin"]);

    // Removed walk: roots [head], hide [target], capped fetch.
    expect(ipc.calls.removedFilters).toHaveLength(1);
    const removedFilter = ipc.calls.removedFilters[0] as {
      refs: string[];
      exclude_refs: string[];
      limit?: number;
    };
    expect(removedFilter.refs).toEqual([HEAD]);
    expect(removedFilter.exclude_refs).toEqual([TARGET]);
    expect(removedFilter.limit).toBe(REMOVED_RANGE_LIMIT);
    // Containment covers target + removed, deduped, in ONE call.
    expect(ipc.calls.containsShas).toEqual([[TARGET, A]]);
  });

  it("forward: skips the removed walk, counts the gained commits", async () => {
    const F = "f".repeat(40);
    const ipc = fakeIpc({
      head: HEAD,
      target: TARGET,
      mergeBase: HEAD,
      forward: [commit(F)],
    });
    const facts = await gatherResetFacts("repo", TARGET, ipc);
    expect(facts.headIsAncestorOfTarget).toBe(true);
    expect(facts.removed).toEqual([]);
    expect(facts.removedTruncated).toBe(false);
    expect(facts.forward.map((c) => c.sha)).toEqual([F]);
    expect(ipc.calls.removedFilters).toHaveLength(0);
    expect(ipc.calls.forwardFilters).toHaveLength(1);
    const forwardFilter = ipc.calls.forwardFilters[0] as {
      refs: string[];
      exclude_refs: string[];
    };
    expect(forwardFilter.refs).toEqual([TARGET]);
    expect(forwardFilter.exclude_refs).toEqual([HEAD]);
  });

  it("flags removedTruncated when the cap-sized page comes back", async () => {
    const removed = Array.from({ length: REMOVED_RANGE_LIMIT }, (_, i) =>
      commit((i % 10).toString().repeat(40)),
    );
    const ipc = fakeIpc({ head: HEAD, target: TARGET, removed });
    const facts = await gatherResetFacts("repo", TARGET, ipc);
    expect(facts.removedTruncated).toBe(true);
  });

  it("detached HEAD: no is_head branch and null ancestry when unrelated", async () => {
    const ipc = fakeIpc({
      head: HEAD,
      target: TARGET,
      mergeBase: null,
      // No is_head branch among the list (detached).
    });
    // Patch the branches answer to detached.
    const patched: ResetPlanIpc = {
      ...ipc,
      branches: async () => [
        { name: "main", sha: HEAD, upstream: null, ahead: 0, behind: 0, gone: false, is_head: false },
      ],
    };
    const facts = await gatherResetFacts("repo", TARGET, patched);
    expect(facts.branch).toBeNull();
    expect(facts.targetIsAncestorOfHead).toBeNull();
    expect(facts.headIsAncestorOfTarget).toBeNull();
  });

  it("queries containment for the target plus removed up to the 64-sha call cap", async () => {
    const removed = Array.from({ length: CONTAINS_CALL_CAP + 20 }, (_, i) =>
      commit(i.toString(16).padStart(40, "x")),
    );
    const ipc = fakeIpc({ head: HEAD, target: TARGET, removed });
    const facts = await gatherResetFacts("repo", TARGET, ipc);
    expect(ipc.calls.containsShas).toHaveLength(1);
    const queried = ipc.calls.containsShas[0] as string[];
    expect(queried).toHaveLength(CONTAINS_CALL_CAP);
    expect(queried[0]).toBe(TARGET);
    // Only queried shas land in the map; the rest read as unknown downstream.
    expect(facts.contained.size).toBe(CONTAINS_CALL_CAP);
    for (const c of removed.slice(0, CONTAINS_CALL_CAP - 1)) {
      expect(facts.contained.has(c.sha)).toBe(true);
    }
    expect(facts.contained.has(removed[CONTAINS_CALL_CAP - 1].sha)).toBe(false);
  });

  it("failed containment call leaves an empty (all-unknown) map", async () => {
    const ipc = fakeIpc({ head: HEAD, target: TARGET });
    const patched: ResetPlanIpc = {
      ...ipc,
      remoteContains: () => Promise.reject(new Error("boom")),
    };
    const facts = await gatherResetFacts("repo", TARGET, patched);
    expect(facts.contained.size).toBe(0);
  });

  it("throws when a load-bearing fetch fails (branches)", async () => {
    const ipc = fakeIpc({ head: HEAD, target: TARGET, failBranches: true });
    await expect(gatherResetFacts("repo", TARGET, ipc)).rejects.toThrow("boom");
  });

  it("unresolvable target: no ancestry, no removed walk, no containment", async () => {
    const ipc = fakeIpc({ head: HEAD, target: null });
    const facts = await gatherResetFacts("repo", "nope", ipc);
    expect(facts.targetSha).toBeNull();
    expect(facts.targetInfo).toBeNull();
    expect(ipc.calls.mergeBaseArgs).toHaveLength(0);
    expect(ipc.calls.removedFilters).toHaveLength(0);
    expect(ipc.calls.containsShas).toHaveLength(0);
  });
});
