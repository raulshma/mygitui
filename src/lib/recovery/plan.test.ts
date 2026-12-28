import { describe, expect, it } from "vitest";
import type { RecoveryPlan, RecoveryStep } from "$lib/ipc/types";
import { commandKind, actionLabel, failureTitle } from "./labels";
import {
  actionAvailable,
  availableActions,
  commandWithOverrides,
  retryUnsignedTarget,
  retryWithoutHooksTarget,
} from "./plan";

const step = (
  action: RecoveryStep["action"],
  destructive = false,
): RecoveryStep => ({ action, destructive });

const plan = (actions: RecoveryStep[]): RecoveryPlan => ({
  kind: "dirty_worktree",
  evidence: [],
  actions,
});

describe("availableActions", () => {
  const all = plan([
    step("retry"),
    step({ retry_with: { overrides: { force: true } } }),
    step({ retry_after_stash: { include_untracked: true } }),
    step({ fetch_and_retry: { remote: "origin" } }),
    step("retry_unsigned"),
    step("retry_without_hooks"),
    step({ pull_with: { remote: "origin", branch: "main", strategy: "rebase" } }),
    step({ remove_lock: { path: "index.lock" } }),
    step("open_conflicts"),
    step({ open_worktree: { path: "/tmp/wt" } }),
    step({ open_section: { section: "remotes" } }),
    step({ open_section: { section: "output" } }),
  ]);

  it("drops replay steps without captured args and repo steps without a repo", () => {
    const available = availableActions(all, {
      hasArgs: false,
      hasRepo: false,
      hasLogs: false,
    });
    expect(available.map((s) => s.action)).toEqual([
      { open_worktree: { path: "/tmp/wt" } },
    ]);
  });

  it("keeps repo steps with a repo and hides output when no op logs exist", () => {
    const available = availableActions(all, {
      hasArgs: false,
      hasRepo: true,
      hasLogs: false,
    });
    const actions = available.map((s) => s.action);
    expect(actions).toContainEqual({
      pull_with: { remote: "origin", branch: "main", strategy: "rebase" },
    });
    expect(actions).toContainEqual("open_conflicts");
    expect(actions).toContainEqual({ open_section: { section: "remotes" } });
    expect(actions).not.toContainEqual({ open_section: { section: "output" } });
  });

  it("keeps everything when the full context is available", () => {
    const available = availableActions(all, {
      hasArgs: true,
      hasRepo: true,
      hasLogs: true,
    });
    expect(available).toHaveLength(all.actions.length);
  });

  it("checks replay vs repo requirements per action", () => {
    expect(actionAvailable("retry", { hasArgs: true, hasRepo: false, hasLogs: false })).toBe(true);
    expect(actionAvailable("retry", { hasArgs: false, hasRepo: true, hasLogs: false })).toBe(false);
    expect(
      actionAvailable(
        { remove_lock: { path: "index.lock" } },
        { hasArgs: true, hasRepo: false, hasLogs: false },
      ),
    ).toBe(false);
  });
});

describe("commandWithOverrides", () => {
  it("maps allow_empty into commit options", () => {
    const args = { repo_id: "r", options: { message: "hi", allow_empty: false } };
    const next = commandWithOverrides("commit", args, { allow_empty: true });
    expect(next).toEqual({
      repo_id: "r",
      options: { message: "hi", allow_empty: true },
    });
    // Original args are not mutated.
    expect(args.options.allow_empty).toBe(false);
  });

  it("maps ff_only into merge_branch opts and pull options", () => {
    expect(
      commandWithOverrides(
        "merge_branch",
        { repo_id: "r", ref_name: "feature", opts: { ff_only: true } },
        { ff_only: false },
      ),
    ).toEqual({
      repo_id: "r",
      ref_name: "feature",
      opts: { ff_only: false },
    });
    expect(
      commandWithOverrides(
        "pull",
        { repo_id: "r", options: { remote: "origin", branch: "main", ff_only: true } },
        { ff_only: false },
      ),
    ).toEqual({
      repo_id: "r",
      options: { remote: "origin", branch: "main", ff_only: false },
    });
  });

  it("maps force to the top-level flag for branch_switch/worktree_remove", () => {
    expect(
      commandWithOverrides(
        "branch_switch",
        { repo_id: "r", name: "main", force: false },
        { force: true },
      ),
    ).toEqual({ repo_id: "r", name: "main", force: true });
    expect(
      commandWithOverrides(
        "worktree_remove",
        { repo_id: "r", name: "linked", force: false },
        { force: true },
      ),
    ).toEqual({ repo_id: "r", name: "linked", force: true });
  });
});

describe("retry target transforms", () => {
  it("sets no_sign on commit and unsigns signed tags via tag_create", () => {
    expect(
      retryUnsignedTarget("commit", { repo_id: "r", options: { message: "m" } }),
    ).toEqual({
      command: "commit",
      args: { repo_id: "r", options: { message: "m", no_sign: true } },
    });
    expect(
      retryUnsignedTarget("tag_create_signed", { repo_id: "r", name: "v1", message: "m" }),
    ).toEqual({
      command: "tag_create",
      args: { repo_id: "r", name: "v1", message: "m" },
    });
  });

  it("sets no_verify on commit and push options", () => {
    expect(
      retryWithoutHooksTarget("commit", { repo_id: "r", options: { message: "m" } }),
    ).toEqual({
      command: "commit",
      args: { repo_id: "r", options: { message: "m", no_verify: true } },
    });
    expect(
      retryWithoutHooksTarget("push", {
        repo_id: "r",
        options: { remote: "origin", branch: "main" },
      }),
    ).toEqual({
      command: "push",
      args: {
        repo_id: "r",
        options: { remote: "origin", branch: "main", no_verify: true },
      },
    });
  });
});

describe("labels", () => {
  it("maps commands to their backend op kinds", () => {
    expect(commandKind("branch_switch")).toBe("branch");
    expect(commandKind("commit")).toBe("commit");
    expect(commandKind("pull")).toBe("pull");
    expect(commandKind("worktree_remove")).toBe("worktree");
    expect(commandKind("mystery")).toBe("mystery");
  });

  it("names failure kinds and actions", () => {
    expect(failureTitle("push_rejected")).toBe("Remote has new commits");
    expect(actionLabel("retry")).toBe("Retry");
    expect(
      actionLabel({ pull_with: { remote: "origin", branch: "main", strategy: "rebase" } }),
    ).toBe("Pull with rebase");
    expect(
      actionLabel({ retry_with: { overrides: { force: true } } }),
    ).toBe("Retry with force");
    expect(actionLabel({ open_section: { section: "output" } })).toBe(
      "Show failed op output",
    );
  });
});
