import { describe, expect, it, vi } from "vitest";
import type { BranchInfo, RepoStatus, StatusEntry, SubmoduleInfo } from "$lib/ipc/types";
import {
  buildPlanItems,
  canStartRun,
  classifyRelation,
  defaultFacets,
  defaultRunSettings,
  destructiveSummaryLines,
  planLimitations,
  probeCheckouts,
  runAlignmentPlan,
  type AlignmentCheckoutRef,
  type AlignmentDeps,
  type AlignmentGroupInput,
  type AlignmentPlan,
  type CheckoutProbe,
  type LaneHandle,
  type PlanItem,
} from "./checkoutAlignment";

function entry(path: string, index: StatusEntry["index"], worktree: StatusEntry["worktree"]): StatusEntry {
  return { path, old_path: null, index, worktree };
}

interface FakeState {
  branch: string | null;
  head: string | null;
  detached: boolean;
  entries: StatusEntry[];
  branches: BranchInfo[];
  mergeBaseFn: (a: string, b: string) => string | null;
  calls: Array<[string, Record<string, unknown>]>;
  stashPopConflicts: boolean;
  mergeOutcome: "fast_forward" | "merged";
  relayed: boolean;
  logRangeResult: string[];
  rebasePaused: boolean;
  subs: SubmoduleInfo[];
  /** Stash stack (index 0 = newest), modelled so prepends shift indices. */
  stashEntries: Array<{ index: number; sha: string; message: string }>;
  poppedStashSha: string | null;
}

function makeState(patch: Partial<FakeState> = {}): FakeState {
  return {
    branch: "main",
    head: "tgt100",
    detached: false,
    entries: [],
    branches: [{ name: "main", sha: "tgt100", upstream: null, ahead: 0, behind: 0, gone: false, is_head: true }],
    mergeBaseFn: () => null,
    calls: [],
    stashPopConflicts: false,
    mergeOutcome: "fast_forward",
    relayed: false,
    logRangeResult: [],
    rebasePaused: false,
    subs: [],
    stashEntries: [{ index: 0, sha: "stashsha1", message: "wip" }],
    poppedStashSha: null,
    ...patch,
  };
}

function makeHandle(ref: AlignmentCheckoutRef, state: FakeState): LaneHandle {
  const status = (): RepoStatus => ({
    branch: state.branch,
    head: state.head,
    detached: state.detached,
    ahead: 0,
    behind: 0,
    merging: false,
    rebasing: false,
    sequencer: false,
    bisecting: false,
    entries: state.entries,
  });
  const invoke = async <T,>(op: string, args: Record<string, unknown>): Promise<T> => {
    state.calls.push([op, args]);
    switch (op) {
      case "repo_status":
        return status() as T;
      case "remotes":
        return [{ name: "origin", url: "https://example.com/r.git", push_url: null }] as T;
      case "fetch":
      case "push":
        return { received_bytes: 0, objects: 0, updated_refs: [] } as T;
      case "repo_merge_base":
        return state.mergeBaseFn(args.a as string, args.b as string) as T;
      case "repo_refs":
        return state.branches.map((b) => [`refs/heads/${b.name}`, b.sha]) as T;
      case "branches":
        return state.branches.map((b) => ({ ...b, is_head: b.name === state.branch })) as T;
      case "branch_create": {
        const name = args.name as string;
        const from = (args.from as string | undefined) ?? state.head ?? "x";
        if (!state.branches.some((b) => b.name === name)) {
          state.branches.push({
            name,
            sha: from,
            upstream: null,
            ahead: 0,
            behind: 0,
            gone: false,
            is_head: false,
          });
        }
        if (args.checkout) {
          state.branch = name;
          state.head = from;
          state.detached = false;
        }
        return undefined as T;
      }
      case "branch_switch": {
        const name = args.name as string;
        const found = state.branches.find((b) => b.name === name);
        state.branch = name;
        if (found) state.head = found.sha;
        state.detached = false;
        return undefined as T;
      }
      case "branch_delete":
        state.branches = state.branches.filter((b) => b.name !== (args.name as string));
        return undefined as T;
      case "reset":
        state.head = args.to as string;
        if (args.kind === "hard") state.entries = [];
        return undefined as T;
      case "merge_branch": {
        if (state.mergeOutcome === "fast_forward") {
          state.head = args.ref_name as string;
          return { outcome: "fast_forward", conflicts: [], new_head: state.head } as T;
        }
        state.head = "mergedsha";
        return { outcome: "merged", conflicts: [], new_head: state.head } as T;
      }
      case "rebase_start":
        if (state.rebasePaused) return { paused_for_conflict: true } as T;
        state.head = "rebasedsha";
        return { paused_for_conflict: false } as T;
      case "cherry_pick":
        return { outcome: "merged", conflicts: [], new_head: "picks" } as T;
      case "commit_checkout":
        state.head = args.sha as string;
        state.detached = true;
        state.branch = null;
        return undefined as T;
      case "repo_bundle":
        return undefined as T;
      case "repo_bundle_verify":
        return true as T;
      case "repo_fetch_bundle":
        state.relayed = true;
        return undefined as T;
      case "stash_push":
        state.entries = [];
        state.stashEntries = [
          { index: 0, sha: "alignstash", message: args.message as string },
          ...state.stashEntries.map((e, i) => ({ ...e, index: i + 1 })),
        ];
        return undefined as T;
      case "stash_list":
        return state.stashEntries.map((e) => ({
          ...e,
          author: { name: "T", email: "t@e", when: 0 },
          timestamp: 0,
        })) as T;
      case "stash_apply": {
        if (args.pop && state.stashPopConflicts) throw new Error("conflict applying stash");
        if (args.pop) {
          const idx = args.index as number;
          state.poppedStashSha = state.stashEntries[idx]?.sha ?? null;
          state.stashEntries = state.stashEntries
            .filter((_, i) => i !== idx)
            .map((e, i) => ({ ...e, index: i }));
        }
        state.entries = [];
        return undefined as T;
      }
      case "stash_store":
        state.stashEntries = [
          { index: 0, sha: "transferredstash", message: args.message as string },
          ...state.stashEntries.map((e, i) => ({ ...e, index: i + 1 })),
        ];
        return undefined as T;
      case "stash_drop":
        return undefined as T;
      case "stage_all":
        return undefined as T;
      case "commit":
        state.head = "wipcommit";
        state.entries = [];
        return state.head as T;
      case "tag_list":
        return [{ name: "v1", sha: "tag1", target: "tgt100", annotated: false, tagger: null, message: null }] as T;
      case "tag_delete":
        return undefined as T;
      case "submodules":
        return state.subs.map((s) => ({ ...s })) as T;
      case "submodule_update":
        return undefined as T;
      case "submodule_checkout": {
        const sub = state.subs.find((s) => s.path === (args.path as string));
        if (sub) sub.head_sha = args.sha as string;
        return undefined as T;
      }
      case "repo_update_ref": {
        const name = (args.refname as string).replace("refs/heads/", "");
        const branch = state.branches.find((b) => b.name === name);
        if (branch) branch.sha = args.new_oid as string;
        return undefined as T;
      }
      case "remote_add":
      case "remote_set_url":
        return undefined as T;
      case "maintenance_run":
        return "ok" as T;
      case "worktrees":
        return [{ path: ref.path }] as T;
      default:
        throw new Error(`unexpected op ${op}`);
    }
  };
  return {
    ref,
    repoId: `repo-${ref.root}`,
    lane: ref.root.startsWith("host://") ? "host" : ref.root.startsWith("ssh://") ? "device" : "local",
    hostId: null,
    deviceId: null,
    sessionId: null,
    checkoutPath: ref.path,
    invoke,
    logRange: async () => state.logRangeResult,
    close: async () => {},
  };
}

function refOf(root: string, label: string, repoId: string | null = null): AlignmentCheckoutRef {
  return { root, label, path: root, repoId };
}

function probeOf(ref: AlignmentCheckoutRef, patch: Partial<CheckoutProbe> = {}): CheckoutProbe {
  return {
    ref,
    lane: "local",
    reachable: true,
    warnings: [],
    hasRemote: true,
    inProgress: [],
    linkedWorktrees: 1,
    snapshot: {
      branch: "main",
      detached: false,
      head: "tgt100",
      ahead: 0,
      behind: 0,
      counts: { staged: 0, unstaged: 0, untracked: 0, conflicts: 0 },
    },
    probedAt: 1000,
    ...patch,
  };
}

function makeDeps(
  states: Map<string, FakeState>,
  overrides: Partial<AlignmentDeps> = {},
): AlignmentDeps {
  let now = 1000;
  return {
    open: vi.fn(async (ref: AlignmentCheckoutRef) =>
      makeHandle(ref, states.get(ref.root) ?? makeState()),
    ),
    bundle: vi.fn(async (h: LaneHandle, opts: { clientPath: string }) => {
      const st = states.get(h.ref.root);
      st?.calls.push(["repo_bundle", { out_path: opts.clientPath }]);
      return {
        path: opts.clientPath,
        verified: true,
      };
    }),
    relayBundleToTarget: vi.fn(async (target: LaneHandle) => {
      const st = states.get(target.ref.root);
      if (st) st.relayed = true;
    }),
    archiveDirty: vi.fn(async (_h: LaneHandle, p: string) => p),
    relayEnv: vi.fn(async () => ({ relayed: [] as string[], skipped: [] as string[] })),
    cloneMissing: vi.fn(async (_s: LaneHandle, _t: AlignmentCheckoutRef, args: { destination: string }) => ({
      path: args.destination,
    })),
    now: () => (now += 10),
    sleep: async () => {},
    ...overrides,
  };
}

function groupWith(source: AlignmentCheckoutRef, target: AlignmentCheckoutRef): AlignmentGroupInput {
  return {
    groupId: "github.com/acme/widgets",
    repositoryName: "widgets",
    repositoryKey: "github.com/acme/widgets",
    representativeRoot: target.root,
    checkouts: [source, target],
  };
}

function alignPlan(
  states: Map<string, FakeState>,
  opts: {
    sourceHead?: string;
    targetHead?: string;
    strategy?: PlanItem["strategy"];
    dirtyMode?: PlanItem["dirtyMode"];
    transport?: "push-source" | "bundle-relay" | "skip";
    sourceRoot?: string;
    targetRoot?: string;
  } = {},
): { items: PlanItem[] } {
  const source = refOf(opts.sourceRoot ?? "/src", "minipc");
  const target = refOf(opts.targetRoot ?? "/tgt", "this machine");
  const probes = new Map<string, CheckoutProbe>([
    [
      source.root,
      probeOf(source, {
        snapshot: {
          branch: "main",
          detached: false,
          head: opts.sourceHead ?? "src200",
          ahead: 0,
          behind: 0,
          counts: { staged: 0, unstaged: 0, untracked: 0, conflicts: 0 },
        },
      }),
    ],
    [
      target.root,
      probeOf(target, {
        snapshot: {
          branch: "main",
          detached: false,
          head: opts.targetHead ?? "tgt100",
          ahead: 0,
          behind: 0,
          counts: { staged: 0, unstaged: 0, untracked: 0, conflicts: 0 },
        },
      }),
    ],
  ]);
  const items = buildPlanItems([groupWith(source, target)], { "github.com/acme/widgets": source.root }, probes, "align-source", {
    facets: defaultFacets(),
    dirtyMode: opts.dirtyMode ?? "stash-reapply",
    bundleByDefault: true,
  });
  for (const item of items) {
    if (opts.strategy) item.strategy = opts.strategy;
  }
  void states;
  return { items };
}

function settings(transport: "push-source" | "bundle-relay" | "skip" = "bundle-relay") {
  return {
    ...defaultRunSettings(),
    secureBundleDir: "/secure",
    transport,
    concurrency: 1,
    sequential: true,
  };
}

describe("classifyRelation", () => {
  it("classifies aligned / ff / branch-switch / ahead / diverged / unreachable", () => {
    const base = { targetBranch: "main", sourceBranch: "main", detached: false };
    expect(classifyRelation({ ...base, targetHead: "a", sourceHead: "a", mergeBase: "a" })).toBe("aligned");
    expect(classifyRelation({ ...base, targetHead: "a", sourceHead: "b", mergeBase: "a" })).toBe("ff");
    expect(
      classifyRelation({ ...base, targetHead: "a", sourceHead: "b", targetBranch: "dev", mergeBase: "a" }),
    ).toBe("branch-switch");
    expect(classifyRelation({ ...base, targetHead: "b", sourceHead: "a", mergeBase: "a" })).toBe("target-ahead");
    expect(classifyRelation({ ...base, targetHead: "a", sourceHead: "b", mergeBase: "base" })).toBe("diverged");
    expect(classifyRelation({ ...base, targetHead: "a", sourceHead: "b", mergeBase: null })).toBe("unreachable");
  });
});

describe("plan gating + destructive summary", () => {
  it("requires secure dir and both confirmations", () => {
    const { items } = alignPlan(new Map());
    const plan: AlignmentPlan = {
      runId: "align-x",
      mode: "align-source",
      createdAt: 1,
      settings: defaultRunSettings(),
      items,
      confirmations: {},
    };
    expect(canStartRun(plan).ok).toBe(false);
    plan.settings.secureBundleDir = "/secure";
    expect(canStartRun(plan).reason).toContain("Review confirmation");
    plan.confirmations.reviewAt = 1;
    expect(canStartRun(plan).reason).toContain("Final confirmation");
    plan.confirmations.startAt = 2;
    expect(canStartRun(plan).ok).toBe(true);
  });

  it("names destructive reset items (and unbundled ones)", () => {
    const { items } = alignPlan(new Map(), { strategy: "reset-hard" });
    items[0]!.bundle = false;
    const lines = destructiveSummaryLines({
      runId: "align-x",
      mode: "align-source",
      createdAt: 1,
      settings: defaultRunSettings(),
      items,
      confirmations: {},
    });
    expect(lines.some((l) => l.includes("RESET --hard") && l.includes("NO Safety bundle"))).toBe(true);
  });

  it("detects plan limitations and gates the start on acknowledging them", () => {
    const { items } = alignPlan(new Map(), {
      strategy: "ff",
      targetRoot: "ssh://dev1/tgt",
    });
    items[0]!.facets = {
      ...items[0]!.facets,
      submoduleSourceHeads: true,
      otherBranches: true,
      envRelay: true,
    };
    const plan: AlignmentPlan = {
      runId: "align-x",
      mode: "align-source",
      createdAt: 1,
      settings: { ...defaultRunSettings(), secureBundleDir: "/secure", transport: "bundle-relay" },
      items,
      confirmations: { reviewAt: 1, startAt: 2 },
    };
    plan.limitations = planLimitations(plan);
    const ids = plan.limitations.map((n) => n.id);
    expect(ids).toContain("device-lane");
    expect(ids).toContain("device-transfer-bundle");
    expect(ids).toContain("submodule-source-heads");
    expect(ids).toContain("other-branches-ff");
    expect(ids).toContain("env-relay-contents");

    expect(canStartRun(plan).ok).toBe(false);
    expect(canStartRun(plan).reason).toContain("limitations");
    plan.limitationsAcked = true;
    expect(canStartRun(plan).ok).toBe(true);
  });
});

describe("runAlignmentPlan", () => {
  it("fast-forwards a clean target to the source HEAD after bundling", async () => {
    const srcState = makeState({ head: "src200" });
    const tgtState = makeState({
      head: "tgt100",
      mergeBaseFn: (a, b) => (a === "tgt100" && b === "src200" ? "tgt100" : a === b ? a : null),
    });
    const states = new Map([
      ["/src", srcState],
      ["/tgt", tgtState],
    ]);
    const { items } = alignPlan(states, { strategy: "ff" });
    const deps = makeDeps(states);
    const audit = await runAlignmentPlan(
      { runId: "align-test", mode: "align-source", createdAt: 1, settings: settings(), items, confirmations: { reviewAt: 1, startAt: 2 } },
      deps,
      { onItemUpdate: () => {} },
    ).promise;
    expect(items[0]!.status).toBe("done");
    expect(tgtState.head).toBe("src200");
    expect(deps.bundle).toHaveBeenCalledTimes(1);
    const ops = tgtState.calls.map((c) => c[0]);
    expect(ops.indexOf("repo_bundle")).toBeLessThan(ops.indexOf("merge_branch"));
    expect(audit.items[0]!.bundlePath).toContain("/secure/align-test/");
    // QA-ALIGN-10: MergeOptions.favor is a non-nullable enum ("none");
    // sending null fails serde on every real lane.
    const mergeCall = tgtState.calls.find((c) => c[0] === "merge_branch");
    expect((mergeCall?.[1].opts as { favor?: unknown })?.favor).toBe("none");
  });

  it("reset-hard creates a preservation branch and resets to source", async () => {
    const srcState = makeState({ head: "src200" });
    const tgtState = makeState({
      head: "tgt100",
      mergeBaseFn: (a, b) => (a === "tgt100" && b === "src200" ? "base0" : a === b ? a : "base0"),
    });
    const states = new Map([
      ["/src", srcState],
      ["/tgt", tgtState],
    ]);
    const { items } = alignPlan(states, { strategy: "reset-hard" });
    const deps = makeDeps(states);
    await runAlignmentPlan(
      { runId: "align-test", mode: "align-source", createdAt: 1, settings: settings(), items, confirmations: { reviewAt: 1, startAt: 2 } },
      deps,
      { onItemUpdate: () => {} },
    ).promise;
    expect(items[0]!.status).toBe("done");
    expect(tgtState.head).toBe("src200");
    expect(items[0]!.preservationBranch).toContain("mygitui-preserve/align-test");
    expect(tgtState.branches.some((b) => b.sha === "tgt100")).toBe(true);
  });

  it("stashes dirty work, aligns, and reapplies cleanly (stash dropped)", async () => {
    const srcState = makeState({ head: "src200" });
    const tgtState = makeState({
      head: "tgt100",
      entries: [entry("a.txt", "unmodified", "modified")],
      mergeBaseFn: (a, b) => (a === "tgt100" && b === "src200" ? "tgt100" : a === b ? a : null),
    });
    const states = new Map([
      ["/src", srcState],
      ["/tgt", tgtState],
    ]);
    const { items } = alignPlan(states, { strategy: "ff", dirtyMode: "stash-reapply" });
    const deps = makeDeps(states);
    await runAlignmentPlan(
      { runId: "align-test", mode: "align-source", createdAt: 1, settings: settings(), items, confirmations: { reviewAt: 1, startAt: 2 } },
      deps,
      { onItemUpdate: () => {} },
    ).promise;
    expect(items[0]!.status).toBe("done");
    expect(items[0]!.stashKept).toBe(false);
    expect(tgtState.calls.some((c) => c[0] === "stash_push")).toBe(true);
    expect(tgtState.calls.some((c) => c[0] === "stash_apply")).toBe(true);
  });

  it("keeps the stash and reports needs-attention when reapply conflicts", async () => {
    const srcState = makeState({ head: "src200" });
    const tgtState = makeState({
      head: "tgt100",
      entries: [entry("a.txt", "unmodified", "modified")],
      stashPopConflicts: true,
      mergeBaseFn: (a, b) => (a === "tgt100" && b === "src200" ? "tgt100" : a === b ? a : null),
    });
    const states = new Map([
      ["/src", srcState],
      ["/tgt", tgtState],
    ]);
    const { items } = alignPlan(states, { strategy: "ff", dirtyMode: "stash-reapply" });
    const deps = makeDeps(states);
    await runAlignmentPlan(
      { runId: "align-test", mode: "align-source", createdAt: 1, settings: settings(), items, confirmations: { reviewAt: 1, startAt: 2 } },
      deps,
      { onItemUpdate: () => {} },
    ).promise;
    expect(items[0]!.status).toBe("needs-attention");
    expect(items[0]!.stashKept).toBe(true);
    expect(items[0]!.stashRef).toBe("stash@{0}");
  });

  it("restores the stashed dirty worktree when execution fails (in-item restore)", async () => {
    const srcState = makeState({ head: "src200" });
    const tgtState = makeState({
      head: "tgt100",
      entries: [entry("a.txt", "unmodified", "modified")],
      // ff merge reports a non-ff outcome -> engine throws -> item fails.
      mergeOutcome: "merged",
      mergeBaseFn: (a, b) => (a === "tgt100" && b === "src200" ? "tgt100" : a === b ? a : null),
    });
    const states = new Map([
      ["/src", srcState],
      ["/tgt", tgtState],
    ]);
    const { items } = alignPlan(states, { strategy: "ff", dirtyMode: "stash-reapply" });
    const deps = makeDeps(states);
    const audit = await runAlignmentPlan(
      { runId: "align-test", mode: "align-source", createdAt: 1, settings: settings(), items, confirmations: { reviewAt: 1, startAt: 2 } },
      deps,
      { onItemUpdate: () => {} },
    ).promise;
    expect(items[0]!.status).toBe("failed");
    // The persisted audit (what the report renders) carries final outcomes.
    const auditSteps = audit.items[0]!.steps;
    expect(auditSteps.some((s) => s.phase === "rollback" && s.outcome === "ok")).toBe(true);
    expect(auditSteps.some((s) => s.outcome === "failed")).toBe(true);
    // The alignment stash was popped back by the in-item restore.
    expect(items[0]!.stashKept).toBe(false);
    expect(items[0]!.message).toContain("pre-run state restored");
    expect(
      items[0]!.steps.some((s) => s.phase === "rollback" && s.outcome === "ok"),
    ).toBe(true);
    // stash_push (dirty) then stash_apply pop (restore) both happened.
    const ops = tgtState.calls.map((c) => c[0]);
    expect(ops).toContain("stash_push");
    expect(ops).toContain("stash_apply");
  });

  it("reapplies the alignment stash by sha after a facet transfer prepends entries", async () => {
    // QA-ALIGN-17: transferSourceStashes stores entries at stash@{0}
    // AFTER the dirty stash was taken, shifting its index. Reapply must
    // resolve by sha or it pops (and drops) the transferred stash.
    const srcState = makeState({ head: "src200" });
    const tgtState = makeState({
      head: "tgt100",
      entries: [entry("a.txt", "unmodified", "modified")],
      mergeBaseFn: (a, b) => (a === "tgt100" && b === "src200" ? "tgt100" : a === b ? a : null),
    });
    const states = new Map([
      ["/src", srcState],
      ["/tgt", tgtState],
    ]);
    const { items } = alignPlan(states, { strategy: "ff", dirtyMode: "stash-reapply" });
    items[0]!.facets = { ...items[0]!.facets, transferSourceStashes: true };
    const deps = makeDeps(states);
    await runAlignmentPlan(
      { runId: "align-test", mode: "align-source", createdAt: 1, settings: settings(), items, confirmations: { reviewAt: 1, startAt: 2 } },
      deps,
      { onItemUpdate: () => {} },
    ).promise;
    expect(items[0]!.status).toBe("done");
    expect(tgtState.poppedStashSha).toBe("alignstash");
    // The transferred source stash survives, unapplied, on the target.
    expect(tgtState.stashEntries.some((e) => e.sha === "transferredstash")).toBe(true);
    expect(tgtState.stashEntries.some((e) => e.sha === "alignstash")).toBe(false);
  });

  it("bundle-relays an unreachable source HEAD; skip transport blocks instead", async () => {
    const mk = (transport: "bundle-relay" | "skip") => {
      const srcState = makeState({ head: "src200" });
      const tgtState = makeState({
        head: "tgt100",
        mergeBaseFn: (a, b) => {
          if (a === b) return a;
          if (!tgtState.relayed) return null;
          return a === "tgt100" && b === "src200" ? "tgt100" : null;
        },
      });
      const states = new Map([
        ["/src", srcState],
        ["/tgt", tgtState],
      ]);
      const { items } = alignPlan(states, { strategy: "ff" });
      const deps = makeDeps(states);
      return runAlignmentPlan(
        { runId: "align-test", mode: "align-source", createdAt: 1, settings: settings(transport), items, confirmations: { reviewAt: 1, startAt: 2 } },
        deps,
        { onItemUpdate: () => {} },
      ).promise.then(() => ({ items, deps, tgtState }));
    };
    const relayed = await mk("bundle-relay");
    expect(relayed.items[0]!.status).toBe("done");
    expect(relayed.deps.relayBundleToTarget).toHaveBeenCalled();
    // QA-ALIGN-6: `git bundle create` refuses bare commit ids, so the
    // transfer bundle must name the source branch ref (the fake source
    // is on "main"), and the relay fetch must use the same ref.
    const bundleCalls = vi.mocked(relayed.deps.bundle).mock.calls;
    const transfer = bundleCalls.find((c) => !c[1].all);
    expect(transfer?.[1].refs).toEqual(["refs/heads/main"]);
    expect(vi.mocked(relayed.deps.relayBundleToTarget).mock.calls[0]?.[2]).toEqual([
      "refs/heads/main",
    ]);

    const skipped = await mk("skip");
    expect(skipped.items[0]!.status).toBe("blocked");
    expect(skipped.items[0]!.message).toContain("not reachable");
  });

  it("a failing Safety bundle prevents any mutation of that target", async () => {
    const srcState = makeState({ head: "src200" });
    const tgtState = makeState({
      head: "tgt100",
      mergeBaseFn: (a, b) => (a === "tgt100" && b === "src200" ? "tgt100" : a === b ? a : null),
    });
    const states = new Map([
      ["/src", srcState],
      ["/tgt", tgtState],
    ]);
    const { items } = alignPlan(states, { strategy: "ff" });
    const deps = makeDeps(states, {
      bundle: vi.fn(async () => {
        throw new Error("disk full");
      }),
    });
    await runAlignmentPlan(
      { runId: "align-test", mode: "align-source", createdAt: 1, settings: settings(), items, confirmations: { reviewAt: 1, startAt: 2 } },
      deps,
      { onItemUpdate: () => {} },
    ).promise;
    expect(items[0]!.status).toBe("failed");
    expect(tgtState.calls.some((c) => c[0] === "merge_branch")).toBe(false);
    expect(tgtState.head).toBe("tgt100");
  });

  it("health-check mode probes without mutating", async () => {
    const tgtState = makeState({ head: "tgt100" });
    const states = new Map([["/tgt", tgtState]]);
    const target = refOf("/tgt", "this machine");
    const probes = new Map([[target.root, probeOf(target)]]);
    const items = buildPlanItems(
      [{ groupId: "g", repositoryName: "widgets", repositoryKey: null, representativeRoot: "/tgt", checkouts: [target] }],
      {},
      probes,
      "health-check",
      { facets: defaultFacets(), dirtyMode: "abort", bundleByDefault: false },
    );
    const deps = makeDeps(states);
    await runAlignmentPlan(
      { runId: "align-test", mode: "health-check", createdAt: 1, settings: settings(), items, confirmations: { reviewAt: 1 } },
      deps,
      { onItemUpdate: () => {} },
    ).promise;
    expect(items[0]!.status).toBe("done");
    expect(deps.bundle).not.toHaveBeenCalled();
    expect(tgtState.calls.map((c) => c[0])).toEqual(["repo_status"]);
  });

  it("checks out source submodule HEADs when that facet is on (and verifies them)", async () => {
    const sub = (head: string): SubmoduleInfo => ({
      path: "sub",
      name: "sub",
      url: "https://example.com/sub.git",
      head_sha: head,
      recorded_sha: "rec0",
      initialized: true,
      status: "",
    });
    const srcState = makeState({ head: "src200", subs: [sub("srcSub1")] });
    const tgtState = makeState({
      head: "tgt100",
      subs: [sub("rec0")],
      mergeBaseFn: (a, b) => (a === "tgt100" && b === "src200" ? "tgt100" : a === b ? a : null),
    });
    const states = new Map([
      ["/src", srcState],
      ["/tgt", tgtState],
    ]);
    const { items } = alignPlan(states, { strategy: "ff" });
    items[0]!.facets = { ...items[0]!.facets, submoduleSourceHeads: true };
    const deps = makeDeps(states);
    await runAlignmentPlan(
      { runId: "align-test", mode: "align-source", createdAt: 1, settings: settings(), items, confirmations: { reviewAt: 1, startAt: 2 } },
      deps,
      { onItemUpdate: () => {} },
    ).promise;
    expect(items[0]!.status).toBe("done");
    expect(tgtState.subs[0]!.head_sha).toBe("srcSub1");
    expect(
      tgtState.calls.some((c) => c[0] === "submodule_checkout" && c[1].sha === "srcSub1"),
    ).toBe(true);
  });

  it("fast-forwards existing non-current branches via update-ref (otherBranches facet)", async () => {
    const branch = (name: string, sha: string): BranchInfo => ({
      name,
      sha,
      upstream: null,
      ahead: 0,
      behind: 0,
      gone: false,
      is_head: name === "main",
    });
    const srcState = makeState({
      head: "src200",
      branches: [branch("main", "src200"), branch("dev", "devsrc")],
    });
    const tgtState = makeState({
      head: "tgt100",
      branches: [branch("main", "tgt100"), branch("dev", "devtgt")],
      mergeBaseFn: (a, b) => {
        if (a === b) return a;
        if (a === "tgt100" && b === "src200") return "tgt100";
        if (a === "devtgt" && b === "devsrc") return "devtgt";
        return null;
      },
    });
    const states = new Map([
      ["/src", srcState],
      ["/tgt", tgtState],
    ]);
    const { items } = alignPlan(states, { strategy: "ff" });
    items[0]!.facets = { ...items[0]!.facets, otherBranches: true };
    const deps = makeDeps(states);
    await runAlignmentPlan(
      { runId: "align-test", mode: "align-source", createdAt: 1, settings: settings(), items, confirmations: { reviewAt: 1, startAt: 2 } },
      deps,
      { onItemUpdate: () => {} },
    ).promise;
    expect(items[0]!.status).toBe("done");
    expect(
      tgtState.calls.some(
        (c) => c[0] === "repo_update_ref" && c[1].refname === "refs/heads/dev" && c[1].old_oid === "devtgt",
      ),
    ).toBe(true);
    expect(tgtState.branches.find((b) => b.name === "dev")?.sha).toBe("devsrc");
  });

  it("probeCheckouts blocks offline refs without opening them", async () => {
    const deps = makeDeps(new Map());
    const offline = refOf("host://h1/x", "minipc");
    offline.online = false;
    const probes = await probeCheckouts([offline], deps);
    expect(probes.get(offline.root)?.reachable).toBe(false);
    expect(probes.get(offline.root)?.blockedReason).toContain("offline");
    expect(deps.open).not.toHaveBeenCalled();
  });

  it("probeCheckouts bounds a hung lane by timeout instead of stalling (QA-ALIGN-7)", async () => {
    const deps = makeDeps(new Map());
    const origOpen = deps.open;
    const hung = refOf("/hung", "this machine");
    const fine = refOf("/src", "minipc");
    deps.open = async (ref) =>
      ref.root === "/hung" ? new Promise<never>(() => {}) : origOpen(ref);
    const probes = await probeCheckouts([hung, fine], deps, { timeoutMs: 25 });
    expect(probes.get("/hung")?.reachable).toBe(false);
    expect(probes.get("/hung")?.blockedReason).toContain("timed out");
    expect(probes.get("/src")?.reachable).toBe(true);
  });
});
