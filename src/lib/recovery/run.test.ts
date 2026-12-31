import { beforeEach, describe, expect, it, vi } from "vitest";
import type { RecoveryAction } from "$lib/ipc/types";
import type { RecoveryContext } from "./plan";
import type { RecoveryNavHooks } from "./run";

const mocks = vi.hoisted(() => ({
  repoCommand: vi.fn(),
  stashPush: vi.fn(),
  stashApply: vi.fn(),
  stashList: vi.fn(),
  removeGitLock: vi.fn(),
  pullRepo: vi.fn(),
  pushRepo: vi.fn(),
  fetchRepo: vi.fn(),
  conflicts: vi.fn(),
  conflictResolve: vi.fn(),
  branchDelete: vi.fn(),
  branchCreate: vi.fn(),
  branchSwitch: vi.fn(),
  setGitIdentity: vi.fn(),
  lfsRun: vi.fn(),
  lfsTrack: vi.fn(),
  submoduleUpdate: vi.fn(),
  mergeAbort: vi.fn(),
  rebaseAbort: vi.fn(),
  sequencerAbort: vi.fn(),
  bisectReset: vi.fn(),
  remotes: vi.fn(),
  sshTrustHostKey: vi.fn(),
}));

vi.mock("$lib/ipc/client", () => mocks);

import { executeRecoveryAction } from "./run";

function hooks() {
  return {
    openConflicts: vi.fn<(repoId: string) => void>(),
    openPanel: vi.fn<(repoId: string, panel: "remotes" | "terminal") => void>(),
    openOutput: vi.fn<(repoId: string) => void>(),
    openWorktree: vi.fn<(path: string) => Promise<void>>(() =>
      Promise.resolve(),
    ),
  } satisfies RecoveryNavHooks;
}

const ctx = (overrides: Partial<RecoveryContext> = {}): RecoveryContext => ({
  command: "commit",
  args: { repo_id: "repo-1", options: { message: "hi" } },
  repoId: "repo-1",
  ...overrides,
});

beforeEach(() => {
  for (const fn of Object.values(mocks)) fn.mockReset();
  mocks.repoCommand.mockResolvedValue(undefined);
  mocks.conflicts.mockResolvedValue([]);
  mocks.stashList.mockImplementation(async () => [
    { index: 0, message: "another client" },
    { index: 1, message: mocks.stashPush.mock.calls[0]![1] },
  ]);
});

describe("replay steps", () => {
  it("retries the original command with its captured args", async () => {
    const out = await executeRecoveryAction("retry", ctx(), hooks());
    expect(mocks.repoCommand).toHaveBeenCalledWith("commit", {
      repo_id: "repo-1",
      options: { message: "hi" },
    });
    expect(out.message).toBe("Retry succeeded");
  });

  it("applies RetryWith overrides to the right argument shape", async () => {
    const out = await executeRecoveryAction(
      { retry_with: { overrides: { ff_only: false } } },
      ctx({
        command: "merge_branch",
        args: { repo_id: "repo-1", ref_name: "feature", opts: { ff_only: true } },
      }),
      hooks(),
    );
    expect(mocks.repoCommand).toHaveBeenCalledWith("merge_branch", {
      repo_id: "repo-1",
      ref_name: "feature",
      opts: { ff_only: false },
    });
    expect(out.message).toBe("Retry succeeded");
  });

  it("fetches and retries", async () => {
    await executeRecoveryAction(
      { fetch_and_retry: { remote: "origin" } },
      ctx({ command: "push", args: { repo_id: "repo-1", options: {} } }),
      hooks(),
    );
    expect(mocks.fetchRepo).toHaveBeenCalledWith("repo-1", {
      remote: "origin",
      prune: true,
      refs: [],
      depth: null,
    });
    expect(mocks.repoCommand).toHaveBeenCalledWith("push", {
      repo_id: "repo-1",
      options: {},
    });
  });

  it("stashes, retries, and restores the stash in order", async () => {
    const calls: string[] = [];
    mocks.stashPush.mockImplementation(() => {
      calls.push("push");
      return Promise.resolve();
    });
    mocks.repoCommand.mockImplementation(() => {
      calls.push("retry");
      return Promise.resolve();
    });
    mocks.stashApply.mockImplementation(() => {
      calls.push("pop");
      return Promise.resolve();
    });

    const out = await executeRecoveryAction(
      { retry_after_stash: { include_untracked: true } },
      ctx(),
      hooks(),
    );
    expect(calls).toEqual(["push", "retry", "pop"]);
    expect(mocks.stashPush).toHaveBeenCalledWith(
      "repo-1",
      expect.any(String),
      false,
      true,
    );
    expect(mocks.stashApply).toHaveBeenCalledWith("repo-1", 1, true, true);
    expect(out.message).toBe("Stashed changes and retried");
  });

  it("never pops an unrelated stash if the recovery entry disappeared", async () => {
    mocks.stashList.mockResolvedValue([{ index: 0, message: "other changes" }]);
    await expect(executeRecoveryAction(
      { retry_after_stash: { include_untracked: true } }, ctx(), hooks(),
    )).rejects.toThrow("Recovery stash not found");
    expect(mocks.stashApply).not.toHaveBeenCalled();
  });

  it("restores the stash when the retry fails, then rethrows", async () => {
    mocks.repoCommand.mockRejectedValue(new Error("still failing"));
    await expect(
      executeRecoveryAction(
        { retry_after_stash: { include_untracked: false } },
        ctx(),
        hooks(),
      ),
    ).rejects.toThrow("still failing");
    expect(mocks.stashApply).toHaveBeenCalledWith("repo-1", 1, true, true);
  });

  it("maps retry_unsigned and retry_without_hooks onto the right options", async () => {
    await executeRecoveryAction("retry_unsigned", ctx(), hooks());
    expect(mocks.repoCommand).toHaveBeenCalledWith("commit", {
      repo_id: "repo-1",
      options: { message: "hi", no_sign: true },
    });

    mocks.repoCommand.mockClear();
    await executeRecoveryAction(
      "retry_without_hooks",
      ctx({ command: "push", args: { repo_id: "repo-1", options: { remote: "origin" } } }),
      hooks(),
    );
    expect(mocks.repoCommand).toHaveBeenCalledWith("push", {
      repo_id: "repo-1",
      options: { remote: "origin", no_verify: true },
    });
  });

  it("retries unsigned tags through the non-signing lane", async () => {
    await executeRecoveryAction(
      "retry_unsigned",
      ctx({
        command: "tag_create_signed",
        args: { repo_id: "repo-1", name: "v1", message: "release" },
      }),
      hooks(),
    );
    expect(mocks.repoCommand).toHaveBeenCalledWith("tag_create", {
      repo_id: "repo-1",
      name: "v1",
      message: "release",
    });
  });
});

describe("direct recovery actions", () => {
  it("pulls with the requested strategy", async () => {
    await executeRecoveryAction(
      { pull_with: { remote: "origin", branch: "main", strategy: "rebase" } },
      ctx(),
      hooks(),
    );
    expect(mocks.pullRepo).toHaveBeenCalledWith("repo-1", {
      remote: "origin",
      branch: "main",
      ff_only: false,
      rebase: true,
    });
  });

  it("pushes with lease / set-upstream flags", async () => {
    await executeRecoveryAction(
      { push_with_lease: { remote: "origin", branch: "main", expected: "abc" } },
      ctx(),
      hooks(),
    );
    expect(mocks.pushRepo).toHaveBeenCalledWith("repo-1", {
      remote: "origin",
      branch: "main",
      force: false,
      force_with_lease: true,
      lease_expected: "abc",
      set_upstream: false,
      refs: [],
      tags: false,
      delete: false,
      atomic: false,
    });

    await executeRecoveryAction(
      { push_set_upstream: { remote: "origin", branch: "feature" } },
      ctx(),
      hooks(),
    );
    expect(mocks.pushRepo).toHaveBeenLastCalledWith("repo-1", {
      remote: "origin",
      branch: "feature",
      force: false,
      force_with_lease: false,
      set_upstream: true,
      refs: [],
      tags: false,
      delete: false,
      atomic: false,
    });
  });

  it("fetches and unshallows with the right options", async () => {
    await executeRecoveryAction({ fetch: { remote: "origin" } }, ctx(), hooks());
    expect(mocks.fetchRepo).toHaveBeenCalledWith("repo-1", {
      remote: "origin",
      prune: true,
      refs: [],
      depth: null,
    });

    await executeRecoveryAction(
      { unshallow: { remote: "origin" } },
      ctx(),
      hooks(),
    );
    expect(mocks.fetchRepo).toHaveBeenLastCalledWith("repo-1", {
      remote: "origin",
      prune: false,
      refs: [],
      depth: null,
      unshallow: true,
    });
  });

  it("trusts an unknown SSH host key from the remote URL, then replays", async () => {
    mocks.remotes.mockResolvedValue([
      {
        name: "origin",
        url: "ssh://git@192.168.1.170:2222/owner/repo.git",
        push_url: null,
      },
    ]);
    mocks.sshTrustHostKey.mockResolvedValue(undefined);
    const out = await executeRecoveryAction(
      { trust_ssh_host_and_retry: { remote: "origin" } },
      ctx({
        command: "fetch",
        args: {
          repo_id: "repo-1",
          options: { remote: "origin", prune: true, refs: [], depth: null },
        },
      }),
      hooks(),
    );
    expect(mocks.sshTrustHostKey).toHaveBeenCalledWith(
      "repo-1",
      "192.168.1.170",
      2222,
      "git",
    );
    // Trust lands before the replayed fetch, never after.
    expect(mocks.sshTrustHostKey.mock.invocationCallOrder[0]).toBeLessThan(
      mocks.repoCommand.mock.invocationCallOrder[0]!,
    );
    expect(mocks.repoCommand).toHaveBeenCalledWith("fetch", {
      repo_id: "repo-1",
      options: { remote: "origin", prune: true, refs: [], depth: null },
    });
    expect(out.message).toContain("192.168.1.170");
  });

  it("parses scp-like SSH URLs with the default port", async () => {
    mocks.remotes.mockResolvedValue([
      { name: "origin", url: "git@github.com:owner/repo.git", push_url: null },
    ]);
    mocks.sshTrustHostKey.mockResolvedValue(undefined);
    await executeRecoveryAction(
      { trust_ssh_host_and_retry: { remote: "origin" } },
      ctx({ command: "fetch", args: { repo_id: "repo-1", options: {} } }),
      hooks(),
    );
    expect(mocks.sshTrustHostKey).toHaveBeenCalledWith(
      "repo-1",
      "github.com",
      22,
      "git",
    );
  });

  it("refuses to trust when the remote is not SSH", async () => {
    mocks.remotes.mockResolvedValue([
      { name: "origin", url: "https://host/owner/repo.git", push_url: null },
    ]);
    await expect(
      executeRecoveryAction(
        { trust_ssh_host_and_retry: { remote: "origin" } },
        ctx({ command: "fetch", args: { repo_id: "repo-1", options: {} } }),
        hooks(),
      ),
    ).rejects.toThrow(/not an SSH remote/);
    expect(mocks.sshTrustHostKey).not.toHaveBeenCalled();
    expect(mocks.repoCommand).not.toHaveBeenCalled();
  });

  it("removes stale locks and aborts in-progress operations", async () => {
    await executeRecoveryAction(
      { remove_lock: { path: "index.lock" } },
      ctx(),
      hooks(),
    );
    expect(mocks.removeGitLock).toHaveBeenCalledWith("repo-1", "index.lock");

    await executeRecoveryAction(
      { abort_operation: { op: "merge" } },
      ctx(),
      hooks(),
    );
    expect(mocks.mergeAbort).toHaveBeenCalledWith("repo-1");
    await executeRecoveryAction(
      { abort_operation: { op: "rebase" } },
      ctx(),
      hooks(),
    );
    expect(mocks.rebaseAbort).toHaveBeenCalledWith("repo-1");
    await executeRecoveryAction(
      { abort_operation: { op: "cherry_pick" } },
      ctx(),
      hooks(),
    );
    expect(mocks.sequencerAbort).toHaveBeenCalledWith("repo-1");
    await executeRecoveryAction(
      { abort_operation: { op: "bisect" } },
      ctx(),
      hooks(),
    );
    expect(mocks.bisectReset).toHaveBeenCalledWith("repo-1");
  });

  it("resolves every conflicted file with the chosen side", async () => {
    mocks.conflicts.mockResolvedValue([
      { path: "a.txt" },
      { path: "b.txt" },
    ]);
    const out = await executeRecoveryAction(
      { resolve_with: { resolution: "ours" } },
      ctx(),
      hooks(),
    );
    expect(mocks.conflictResolve).toHaveBeenCalledWith("repo-1", "a.txt", "ours");
    expect(mocks.conflictResolve).toHaveBeenCalledWith("repo-1", "b.txt", "ours");
    expect(out.message).toBe("Resolved 2 conflicted files using ours");
  });

  it("deletes, creates and checks out branches", async () => {
    await executeRecoveryAction(
      { force_delete_branch: { name: "feature" } },
      ctx(),
      hooks(),
    );
    expect(mocks.branchDelete).toHaveBeenCalledWith("repo-1", "feature", true);

    await executeRecoveryAction(
      { create_branch: { name: "work" } },
      ctx(),
      hooks(),
    );
    expect(mocks.branchCreate).toHaveBeenCalledWith("repo-1", "work", true);

    await executeRecoveryAction(
      { checkout_branch: { name: "main" } },
      ctx(),
      hooks(),
    );
    expect(mocks.branchSwitch).toHaveBeenCalledWith("repo-1", "main", false);
  });

  it("writes the identity and retries the original op", async () => {
    const out = await executeRecoveryAction(
      { set_identity: { name: "Ada", email: "ada@example.com" } },
      ctx(),
      hooks(),
    );
    expect(mocks.setGitIdentity).toHaveBeenCalledWith(
      "repo-1",
      "Ada",
      "ada@example.com",
    );
    expect(mocks.repoCommand).toHaveBeenCalledWith("commit", {
      repo_id: "repo-1",
      options: { message: "hi" },
    });
    expect(out.message).toBe("Git identity set and operation retried");
  });

  it("installs LFS and tracks the given paths", async () => {
    await executeRecoveryAction(
      { install_lfs: { paths: ["big.bin"] } },
      ctx(),
      hooks(),
    );
    expect(mocks.lfsRun).toHaveBeenCalledWith("repo-1", "install");
    expect(mocks.lfsTrack).toHaveBeenCalledWith("repo-1", ["big.bin"]);
  });

  it("updates submodules with init + recursive", async () => {
    await executeRecoveryAction(
      { submodule_update: { path: null } },
      ctx(),
      hooks(),
    );
    expect(mocks.submoduleUpdate).toHaveBeenCalledWith("repo-1", "", true, true);
  });
});

describe("navigation actions", () => {
  it("routes open_conflicts / open_section / open_worktree to the hooks", async () => {
    const h = hooks();
    await executeRecoveryAction("open_conflicts", ctx(), h);
    expect(h.openConflicts).toHaveBeenCalledWith("repo-1");

    await executeRecoveryAction(
      { open_section: { section: "remotes" } },
      ctx(),
      h,
    );
    expect(h.openPanel).toHaveBeenCalledWith("repo-1", "remotes");

    await executeRecoveryAction(
      { open_section: { section: "terminal" } },
      ctx(),
      h,
    );
    expect(h.openPanel).toHaveBeenCalledWith("repo-1", "terminal");

    await executeRecoveryAction(
      { open_section: { section: "output" } },
      ctx(),
      h,
    );
    expect(h.openOutput).toHaveBeenCalledWith("repo-1");

    await executeRecoveryAction(
      { open_worktree: { path: "/w/linked" } },
      ctx({ repoId: null, args: undefined }),
      h,
    );
    expect(h.openWorktree).toHaveBeenCalledWith("/w/linked");
  });

  it("rejects actions that need a repo when the context has none", async () => {
    const action: RecoveryAction = { remove_lock: { path: "index.lock" } };
    await expect(
      executeRecoveryAction(action, ctx({ repoId: null }), hooks()),
    ).rejects.toThrow("needs an open repository");
  });
});
