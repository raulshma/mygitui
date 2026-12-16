import { fireEvent, render, screen, waitFor, within } from "@testing-library/svelte";
import { describe, expect, it, vi } from "vitest";
import AlignmentWizard from "./AlignmentWizard.svelte";
import type {
  AlignmentDeps,
  AlignmentGroupInput,
  LaneHandle,
} from "./checkoutAlignment";

function makeFakeDeps(): { deps: AlignmentDeps; merged: string[] } {
  const merged: string[] = [];
  const heads = new Map<string, string>([
    ["/src", "src200"],
    ["/tgt", "tgt100"],
  ]);
  const handleFor = (root: string): LaneHandle => ({
    ref: { root, label: root, path: root, repoId: null },
    repoId: `repo-${root}`,
    lane: "local",
    hostId: null,
    deviceId: null,
    sessionId: null,
    checkoutPath: root,
    invoke: (async (op: string, args: Record<string, unknown>) => {
      switch (op) {
        case "repo_status":
          return {
            branch: "main",
            head: heads.get(root),
            detached: false,
            ahead: 0,
            behind: 0,
            merging: false,
            rebasing: false,
            sequencer: false,
            bisecting: false,
            entries: [],
          };
        case "remotes":
          return [{ name: "origin", url: "https://example.com/r.git", push_url: null }];
        case "worktrees":
          return [{ path: root }];
        case "fetch":
          return { received_bytes: 0, objects: 0, updated_refs: [] };
        case "repo_merge_base":
          return args.a === args.b ? args.a : args.a === "tgt100" ? "tgt100" : null;
        case "branches":
          return [{ name: "main", sha: heads.get(root), upstream: null, ahead: 0, behind: 0, gone: false, is_head: true }];
        case "merge_branch":
          heads.set(root, args.ref_name as string);
          merged.push(root);
          return { outcome: "fast_forward", conflicts: [], new_head: heads.get(root) };
        case "submodules":
          return [];
        default:
          throw new Error(`unexpected op ${op}`);
      }
    }) as LaneHandle["invoke"],
    logRange: async () => [],
    close: async () => {},
  });
  const deps: AlignmentDeps = {
    open: async (ref) => handleFor(ref.root),
    bundle: vi.fn(async (_h: LaneHandle, opts: { clientPath: string }) => ({
      path: opts.clientPath,
      verified: true,
    })),
    relayBundleToTarget: vi.fn(async () => {}),
    archiveDirty: vi.fn(async (_h: LaneHandle, p: string) => p),
    relayEnv: vi.fn(async () => ({ relayed: [], skipped: [] })),
    cloneMissing: vi.fn(async () => ({ path: "/nowhere" })),
    now: () => Date.now(),
    sleep: async () => {},
  };
  return { deps, merged };
}

const GROUPS: AlignmentGroupInput[] = [
  {
    groupId: "github.com/acme/widgets",
    repositoryName: "widgets",
    repositoryKey: "github.com/acme/widgets",
    representativeRoot: "/tgt",
    checkouts: [
      { root: "/src", label: "minipc", path: "/src", repoId: null },
      { root: "/tgt", label: "this machine", path: "/tgt", repoId: null },
    ],
  },
];

describe("AlignmentWizard", () => {
  it("probes, requires secure location + both confirmations, then runs to a report", async () => {
    const { deps, merged } = makeFakeDeps();
    render(AlignmentWizard, {
      props: {
        open: true,
        mode: "align-source" as const,
        groups: GROUPS,
        initialSourceByGroup: { "github.com/acme/widgets": "/src" },
        deps,
      },
    });

    // Probe completes → configure plan appears.
    expect(await screen.findByText(/State facets/)).toBeTruthy();

    // Strategy defaults to skip for "pending fetch" relation; set ff.
    const strategySelect = document.querySelectorAll("select");
    const selects = [...strategySelect];
    // The per-item strategy select is the one containing "Fast-forward only".
    const ffSelect = selects.find((s) => s.textContent?.includes("Fast-forward only"));
    expect(ffSelect).toBeTruthy();
    await fireEvent.change(ffSelect!, { target: { value: "ff" } });

    // Secure bundle location is required before starting.
    const secureInput = screen.getByPlaceholderText("Choose a folder…");
    await fireEvent.input(secureInput, { target: { value: "/secure" } });

    await fireEvent.click(screen.getByText(/Review run…/));
    expect(await screen.findByText(/confirm twice/i)).toBeTruthy();

    const startBtn = screen.getByText(/Start Align to Source Checkout run/);
    expect((startBtn as HTMLButtonElement).disabled).toBe(true);

    const ack = screen.getByRole("checkbox");
    await fireEvent.click(ack);
    await waitFor(() => expect((startBtn as HTMLButtonElement).disabled).toBe(false));

    await fireEvent.click(startBtn);
    expect(await screen.findByText(/Finished\. The audit record/)).toBeTruthy();
    expect(merged).toEqual(["/tgt"]);
    expect(deps.bundle).toHaveBeenCalled();
    // Report steps render final outcomes from the audit record, not the
    // stale initial "info" (QA-ALIGN-15).
    expect(document.body.textContent).toContain("— ok");
  });

  it("clone-missing: adding a destination that already is a Checkout is rejected (no duplicate plan root)", async () => {
    const { deps } = makeFakeDeps();
    const hostRoot = "host://h1/work/widgets";
    const view = render(AlignmentWizard, {
      props: {
        open: true,
        mode: "clone-missing" as const,
        groups: [
          {
            groupId: "github.com/acme/widgets",
            repositoryName: "widgets",
            repositoryKey: "github.com/acme/widgets",
            representativeRoot: hostRoot,
            checkouts: [
              { root: hostRoot, label: "H1", path: "/work/widgets", repoId: null },
            ],
          },
        ],
        initialSourceByGroup: { "github.com/acme/widgets": hostRoot },
        cloneHosts: [{ kind: "host" as const, id: "h1", label: "H1" }],
        deps,
      },
    });
    const scope = within(document.body);
    await waitFor(
      () => expect(document.body.textContent?.toLowerCase()).toContain("0 runnable"),
      { timeout: 5000 },
    );

    const destInput = scope.getByPlaceholderText("Destination path on that machine");
    // Destination identical to the existing Checkout root -> rejected,
    // plan unchanged (previously: duplicate keyed-each crash).
    await fireEvent.input(destInput, { target: { value: "/work/widgets" } });
    await fireEvent.click(scope.getByText(/\+ Clone target/));
    expect(document.body.textContent?.toLowerCase()).toContain("0 runnable");

    // A fresh destination is accepted.
    await fireEvent.input(destInput, { target: { value: "/work/widgets-2" } });
    await fireEvent.click(scope.getByText(/\+ Clone target/));
    await waitFor(
      () => expect(document.body.textContent?.toLowerCase()).toContain("1 runnable"),
      { timeout: 5000 },
    );
  });
});
