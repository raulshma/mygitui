import { beforeEach, describe, expect, it, vi } from "vitest";
import type { IpcError } from "$lib/ipc/client";
import type { RecoveryPlan } from "$lib/ipc/types";

const mocks = vi.hoisted(() => ({
  toast: vi.fn(),
  executeRecoveryAction: vi.fn(),
  opLogsFor: vi.fn(() => null),
  setActive: vi.fn(),
  openTab: vi.fn(),
  emitUiEvent: vi.fn(),
  setIpcFailureListener: vi.fn(),
}));

vi.mock("$lib/toast", () => ({ toast: mocks.toast }));
vi.mock("$lib/recovery/run", () => ({
  executeRecoveryAction: mocks.executeRecoveryAction,
}));
vi.mock("$lib/stores/ops.svelte", () => ({
  kindLabel: (kind: string) => kind.charAt(0).toUpperCase() + kind.slice(1),
  opLogsFor: mocks.opLogsFor,
}));
vi.mock("$lib/stores/tabs.svelte", () => ({
  tabStore: { setActive: mocks.setActive },
  openTab: mocks.openTab,
}));
vi.mock("$lib/palette/events", () => ({ emitUiEvent: mocks.emitUiEvent }));
vi.mock("$lib/ipc/client", () => ({
  setIpcFailureListener: mocks.setIpcFailureListener,
}));

import {
  RecoveryStore,
  buildRecoveryPrompt,
  installRecoveryListener,
  recoveryToastMessage,
  uninstallRecoveryListener,
} from "./recoveryStore.svelte";

function diagnosed(
  plan: RecoveryPlan | undefined,
  opts: {
    command?: string;
    message?: string;
    args?: Record<string, unknown> | undefined;
  } = {},
): IpcError {
  return {
    command: opts.command ?? "pull",
    message: opts.message ?? "pull was not a fast-forward",
    recovery: plan,
    args: "args" in opts ? opts.args : { repo_id: "r1", options: {} },
  } as unknown as IpcError;
}

const PUSH_PLAN: RecoveryPlan = {
  kind: "push_rejected",
  evidence: ["non-fast-forward"],
  actions: [
    {
      action: { pull_with: { remote: "origin", branch: "main", strategy: "rebase" } },
      destructive: false,
    },
    {
      action: { pull_with: { remote: "origin", branch: "main", strategy: "merge" } },
      destructive: false,
    },
    {
      action: { push_with_lease: { remote: "origin", branch: "main", expected: null } },
      destructive: true,
    },
    { action: { fetch: { remote: "origin" } }, destructive: false },
  ],
};

beforeEach(() => {
  for (const fn of Object.values(mocks)) fn.mockReset();
  mocks.opLogsFor.mockReturnValue(null);
  mocks.executeRecoveryAction.mockResolvedValue({ message: "Pulled main from origin" });
});

describe("recoveryToastMessage", () => {
  it("matches the op store's failure phrasing via the command's op kind", () => {
    expect(
      recoveryToastMessage(
        diagnosed(undefined, { command: "branch_switch", message: "boom" }),
      ),
    ).toBe("Branch failed: boom");
    expect(recoveryToastMessage(diagnosed(undefined, { command: "push" }))).toBe(
      "Push failed: pull was not a fast-forward",
    );
  });
});

describe("buildRecoveryPrompt", () => {
  it("returns null without a plan or without applicable steps", () => {
    expect(buildRecoveryPrompt(diagnosed(undefined))).toBeNull();
    const outputOnly: RecoveryPlan = {
      kind: "unknown",
      evidence: [],
      actions: [{ action: { open_section: { section: "output" } }, destructive: false }],
    };
    expect(buildRecoveryPrompt(diagnosed(outputOnly))).toBeNull();
  });

  it("filters out steps that cannot run in the captured context", () => {
    const prompt = buildRecoveryPrompt(
      diagnosed(
        {
          kind: "dirty_worktree",
          evidence: ["a.txt"],
          actions: [
            { action: "retry", destructive: false },
            { action: { checkout_branch: { name: "main" } }, destructive: false },
          ],
        },
        { args: { unrelated: true } },
      ),
    );
    expect(prompt?.plan.actions).toEqual([
      { action: "retry", destructive: false },
    ]);
    expect(prompt?.title).toBe("Working tree has local changes");
  });
});

describe("RecoveryStore.present", () => {
  it("toasts the first two steps plus More… for longer plans", () => {
    const store = new RecoveryStore();
    const offered = store.present(diagnosed(PUSH_PLAN, { command: "push" }));
    expect(offered).toBe(true);

    expect(mocks.toast).toHaveBeenCalledTimes(1);
    const [message, opts] = mocks.toast.mock.calls[0] as [
      string,
      { kind: string; actions: { label: string; run: () => void }[] },
    ];
    expect(message).toBe("Push failed: pull was not a fast-forward");
    expect(opts.kind).toBe("error");
    expect(opts.actions.map((a) => a.label)).toEqual([
      "Pull with rebase",
      "Pull with merge",
      "More…",
    ]);

    opts.actions[2]!.run();
    expect(store.prompt?.plan.actions).toHaveLength(4);
  });

  it("collects identity details before executing a retry", () => {
    const store = new RecoveryStore();
    store.present(diagnosed({
      kind: "identity_missing",
      evidence: [],
      actions: [{ action: { set_identity: { name: null, email: null } }, destructive: false }],
    }));
    mocks.toast.mock.calls[0]![1].actions[0].run();
    expect(store.prompt?.plan.kind).toBe("identity_missing");
    expect(mocks.executeRecoveryAction).not.toHaveBeenCalled();
  });

  it("runs a safe toast action immediately and toasts the outcome", async () => {
    const store = new RecoveryStore();
    store.present(diagnosed(PUSH_PLAN, { command: "push" }));
    const [, opts] = mocks.toast.mock.calls[0] as [
      string,
      { actions: { run: () => void }[] },
    ];
    opts.actions[0]!.run();
    await vi.waitFor(() =>
      expect(mocks.executeRecoveryAction).toHaveBeenCalledWith(
        { pull_with: { remote: "origin", branch: "main", strategy: "rebase" } },
        expect.objectContaining({ command: "push", repoId: "r1" }),
        expect.anything(),
      ),
    );
    await vi.waitFor(() =>
      expect(mocks.toast).toHaveBeenLastCalledWith("Pulled main from origin", {
        kind: "success",
      }),
    );
    expect(store.prompt).toBeNull();
  });

  it("opens the confirmation dialog when a destructive toast action is clicked", async () => {
    const store = new RecoveryStore();
    const plan: RecoveryPlan = {
      kind: "branch_not_merged",
      evidence: ["feature"],
      actions: [
        { action: { checkout_branch: { name: "feature" } }, destructive: false },
        { action: { force_delete_branch: { name: "feature" } }, destructive: true },
      ],
    };
    store.present(diagnosed(plan, { command: "branch_delete" }));
    const [, opts] = mocks.toast.mock.calls[0] as [
      string,
      { actions: { run: () => void }[] },
    ];
    opts.actions[1]!.run();
    expect(store.prompt).not.toBeNull();
    expect(store.confirmIndex).toBe(1);
    expect(mocks.executeRecoveryAction).not.toHaveBeenCalled();
  });

  it("keeps the dialog open and reports failures from a step", async () => {
    mocks.executeRecoveryAction.mockRejectedValue(new Error("index busy"));
    const store = new RecoveryStore();
    const prompt = {
      command: "commit",
      args: { repo_id: "r1" },
      repoId: "r1",
      plan: {
        kind: "index_locked" as const,
        evidence: ["index.lock"],
        actions: [
          { action: { remove_lock: { path: "index.lock" } }, destructive: true } as const,
        ],
      },
      title: "Git is locked by another process",
      errorMessage: "the index is locked",
    };
    store.open(prompt);
    await store.execute(prompt.plan.actions[0]!, prompt);
    expect(store.prompt).not.toBeNull();
    expect(store.prompt?.title).toBe("Git is locked by another process");
    expect(store.actionError).toBe("index busy");
    expect(mocks.toast).toHaveBeenLastCalledWith("Recovery failed: index busy", {
      kind: "error",
    });
  });
});

describe("listener installation", () => {
  it("registers once and unregisters cleanly", () => {
    installRecoveryListener();
    installRecoveryListener();
    expect(mocks.setIpcFailureListener).toHaveBeenCalledTimes(1);
    const listener = mocks.setIpcFailureListener.mock.calls[0]![0] as (
      err: IpcError,
    ) => void;
    expect(typeof listener).toBe("function");
    uninstallRecoveryListener();
    expect(mocks.setIpcFailureListener).toHaveBeenLastCalledWith(null);
  });
});
