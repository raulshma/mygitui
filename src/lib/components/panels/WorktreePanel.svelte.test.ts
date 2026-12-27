import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { WorktreeInfo } from "$lib/ipc/types";

const mocks = vi.hoisted(() => ({
  branches: vi.fn(),
  pickWorktreeDestination: vi.fn(),
  worktreeAdd: vi.fn(),
  worktreePrune: vi.fn(),
  worktreeRemove: vi.fn(),
  worktrees: vi.fn(),
  // $lib/events/repoEvents (imported by the refs cache the panel's branch
  // feed rides) pulls these in transitively; only onRepoChanged is actually
  // subscribed (by the cache's invalidation wiring) and it is never fed.
  onRepoChanged: vi.fn(),
  onCloneProgress: vi.fn(),
  onOpProgress: vi.fn(),
  onOpLog: vi.fn(),
  onAuthRequest: vi.fn(),
  onActionOutput: vi.fn(),
  onPtyOutput: vi.fn(),
  onPtyExit: vi.fn(),
  onHostkeyRequest: vi.fn(),
  onDeviceAuthRequest: vi.fn(),
  onDeviceStatus: vi.fn(),
}));

vi.mock("$lib/stores/hostClone", () => ({
  pickWorktreeDestination: mocks.pickWorktreeDestination,
}));

vi.mock("$lib/ipc/client", () => ({
  branches: mocks.branches,
  worktreeAdd: mocks.worktreeAdd,
  worktreePrune: mocks.worktreePrune,
  worktreeRemove: mocks.worktreeRemove,
  worktrees: mocks.worktrees,
  onRepoChanged: mocks.onRepoChanged,
  onCloneProgress: mocks.onCloneProgress,
  onOpProgress: mocks.onOpProgress,
  onOpLog: mocks.onOpLog,
  onAuthRequest: mocks.onAuthRequest,
  onActionOutput: mocks.onActionOutput,
  onPtyOutput: mocks.onPtyOutput,
  onPtyExit: mocks.onPtyExit,
  onHostkeyRequest: mocks.onHostkeyRequest,
  onDeviceAuthRequest: mocks.onDeviceAuthRequest,
  onDeviceStatus: mocks.onDeviceStatus,
}));

vi.mock("$lib/stores/tabs.svelte", () => ({
  tabStore: { tabs: [{ id: "r1", hostId: "mini", deviceId: null, checkoutPath: "/tmp/repo" }] },
  setActive: vi.fn(),
  switchTabHost: vi.fn(async () => ({ id: "r2" })),
}));

vi.mock("$lib/toast", () => ({
  toast: vi.fn(),
  dismissToast: vi.fn(),
  pauseToast: vi.fn(),
  resumeToast: vi.fn(),
  getToasts: vi.fn(() => []),
}));

import { switchTabHost } from "$lib/stores/tabs.svelte";
import { toast } from "$lib/toast";
import { refsCache } from "$lib/stores/refs.svelte";
import WorktreePanel from "./WorktreePanel.svelte";

function linkedWorktree(patch: Partial<WorktreeInfo> = {}): WorktreeInfo {
  return {
    path: "/tmp/repo-wt-feature",
    name: "wt-feature",
    branch: "feature",
    head: "abcdef1234567890",
    detached: false,
    locked: false,
    prunable: null,
    is_main: false,
    ...patch,
  };
}

// The refs cache is a module SINGLETON shared by every test here: clear it
// so one test's landed branch list is never re-served from its TTL slot to
// the next test's panel (stop() drops the invalidation listener too; the
// next read re-registers lazily).
afterEach(() => {
  cleanup();
  refsCache.stop();
});

describe("WorktreePanel main-worktree dedupe", () => {
  it("drops the backend main entry when its path has a trailing slash", async () => {
    mocks.worktrees.mockResolvedValueOnce([
      {
        ...linkedWorktree(),
        path: "/tmp/repo/",
        name: "repo",
        branch: "main",
        is_main: true,
      },
    ]);
    mocks.branches.mockResolvedValueOnce([]);

    render(WorktreePanel, { repoId: "r1", root: "/tmp/repo" });
    await screen.findByText("this repository");
    expect(screen.queryByRole("button", { name: "Remove worktree repo" })).toBeNull();
    expect(screen.getAllByText(/^\/tmp\/repo\/?$/)).toHaveLength(1);
  });
});

it("switches a linked worktree on its owning host", async () => {
  mocks.worktrees.mockResolvedValueOnce([linkedWorktree()]);
  mocks.branches.mockResolvedValueOnce([]);
  render(WorktreePanel, { repoId: "r1", root: "host://mini/tmp/repo" });
  await fireEvent.click(await screen.findByRole("button", { name: "Switch to worktree wt-feature" }));
  expect(switchTabHost).toHaveBeenCalledWith("r1", {
    hostId: "mini", deviceId: null, path: "/tmp/repo-wt-feature",
  });
});

describe("WorktreePanel remove flow", () => {
  it(
    "invokes worktree_remove after the confirm dialog and toasts on success",
    async () => {
      mocks.worktrees.mockResolvedValueOnce([linkedWorktree()]).mockResolvedValueOnce([]);
      mocks.branches.mockResolvedValue([]);
      mocks.worktreeRemove.mockResolvedValue(undefined);

      render(WorktreePanel, { repoId: "r1", root: "/tmp/repo" });

      // List loaded: the linked worktree row is present.
      await screen.findByText("wt-feature");

      // Row remove → in-row confirm → ConfirmDialog confirm.
      await fireEvent.click(
        screen.getByRole("button", { name: "Remove worktree wt-feature" }),
      );
      await fireEvent.click(
        screen.getByRole("button", { name: "Confirm remove" }),
      );
      await fireEvent.click(
        screen.getByRole("button", { name: "Remove worktree" }),
      );

      await waitFor(() =>
        expect(mocks.worktreeRemove).toHaveBeenCalledWith(
          "r1",
          "wt-feature",
          false,
        ),
      );
      await waitFor(() =>
        expect(toast).toHaveBeenCalledWith("Removed worktree wt-feature", {
          kind: "success",
        }),
      );
      // The panel reloaded and the removed worktree is gone from the list.
      await waitFor(() =>
        expect(screen.queryByText("wt-feature")).toBeNull(),
      );
    },
    // UI round-trip through Svelte + jsdom flakes at the default 5s timeout
    // under full-suite parallel load (observed ~6s). 15s still fails fast on
    // real hangs while tolerating CI contention.
    15_000,
  );

  it("shows per-row removal progress while the backend op runs", async () => {
    mocks.worktrees.mockResolvedValue([linkedWorktree()]);
    mocks.branches.mockResolvedValue([]);
    let settleRemove: (() => void) | undefined;
    mocks.worktreeRemove.mockReturnValue(
      new Promise<void>((resolve) => {
        settleRemove = resolve;
      }),
    );

    render(WorktreePanel, { repoId: "r1", root: "/tmp/repo" });
    await screen.findByText("wt-feature");

    await fireEvent.click(
      screen.getByRole("button", { name: "Remove worktree wt-feature" }),
    );
    await fireEvent.click(
      screen.getByRole("button", { name: "Confirm remove" }),
    );
    await fireEvent.click(
      screen.getByRole("button", { name: "Remove worktree" }),
    );

    // While the IPC is in flight the row swaps its actions for progress.
    const progress = await screen.findByRole("status");
    expect(progress.textContent).toContain("Removing");

    settleRemove?.();
    await waitFor(() => expect(screen.queryByRole("status")).toBeNull());
  });
});

describe("WorktreePanel add flow", () => {
  it("browse fills the path via pickWorktreeDestination and submit adds at that path", async () => {
    mocks.worktrees.mockResolvedValue([]);
    mocks.branches.mockResolvedValue([{ name: "feature", is_head: false }]);
    mocks.pickWorktreeDestination.mockResolvedValue("/picked/feature-wt");
    mocks.worktreeAdd.mockResolvedValue(undefined);

    render(WorktreePanel, { repoId: "r1", root: "/tmp/repo" });
    await screen.findByText("No linked worktrees.");

    // Open the add form and browse: the destination helper is called
    // with the repo id and the branch-seeded leaf suggestion.
    await fireEvent.click(screen.getByRole("button", { name: "Add worktree" }));
    await fireEvent.click(
      screen.getByRole("button", { name: "Browse for worktree folder" }),
    );

    await waitFor(() =>
      expect(mocks.pickWorktreeDestination).toHaveBeenCalledWith({
        repoId: "r1",
        leafName: "feature",
      }),
    );
    const pathInput = screen.getByLabelText(
      "Worktree folder path",
    ) as HTMLInputElement;
    await waitFor(() => expect(pathInput.value).toBe("/picked/feature-wt"));

    // Submit in existing-branch mode at the browsed path.
    await fireEvent.click(screen.getByRole("button", { name: "Create worktree" }));
    await waitFor(() =>
      expect(mocks.worktreeAdd).toHaveBeenCalledWith(
        "r1",
        "/picked/feature-wt",
        "feature",
      ),
    );
  });

  it("browse cancel leaves the path untouched", async () => {
    mocks.worktrees.mockResolvedValue([]);
    mocks.branches.mockResolvedValue([]);
    mocks.pickWorktreeDestination.mockResolvedValue(null);

    render(WorktreePanel, { repoId: "r1", root: "/tmp/repo" });
    await screen.findByText("No linked worktrees.");

    await fireEvent.click(screen.getByRole("button", { name: "Add worktree" }));
    await fireEvent.click(
      screen.getByRole("button", { name: "Browse for worktree folder" }),
    );

    await waitFor(() =>
      expect(mocks.pickWorktreeDestination).toHaveBeenCalledWith({
        repoId: "r1",
        leafName: "repo-worktree",
      }),
    );
    const pathInput = screen.getByLabelText(
      "Worktree folder path",
    ) as HTMLInputElement;
    expect(pathInput.value).toBe("");
  });
});
