import { cleanup, fireEvent, render, screen } from "@testing-library/svelte";
import { afterEach, expect, it, vi } from "vitest";
import type { WorktreeInfo } from "$lib/ipc/types";
import { localWorktrees, worktrees } from "$lib/ipc/client";
import { hostsList } from "$lib/ipc/hosts";
import { switchTabHost } from "$lib/stores/tabs.svelte";
import { hostCheckouts } from "$lib/stores/hostCheckouts.svelte";
import ContextMenu from "../menu/ContextMenu.svelte";
import { contextMenu } from "../menu/contextMenuStore.svelte";
import HostSwitcher from "./HostSwitcher.svelte";

vi.mock("$lib/ipc/client", async (original) => ({
  ...await original<typeof import("$lib/ipc/client")>(),
  localWorktrees: vi.fn(), worktrees: vi.fn(),
}));
vi.mock("$lib/ipc/hosts", () => ({ hostsList: vi.fn(async () => ({ hosts: [] })) }));
vi.mock("$lib/stores/tabs.svelte", async (original) => ({
  ...await original<typeof import("$lib/stores/tabs.svelte")>(),
  tabStore: { tabs: [{ id: "active", repositoryKey: "repo", root: "host://mini/repo",
    checkoutPath: "/repo", hostId: "mini" }] },
  switchTabHost: vi.fn(),
}));
vi.mock("$lib/stores/repositoryIdentityCache.svelte", () => ({
  repositoryIdentityCache: {
    entries: { "/repo": {}, "/trees/gone": {} },
    keyFor: () => "repo",
  },
}));
vi.mock("$lib/stores/hostClone", () => ({ sourceRemoteUrlForTab: () => null }));

const main: WorktreeInfo = {
  path: "/repo", name: "repo", branch: "main", head: "abc12345678",
  detached: false, locked: false, prunable: null, is_main: true,
};

async function open() {
  render(ContextMenu);
  render(HostSwitcher, { repoId: "active" });
  await fireEvent.click(screen.getByRole("button", { name: /switch host/ }));
}

afterEach(() => {
  cleanup();
  contextMenu.hide();
  vi.clearAllMocks();
});

it("labels worktrees by branch and switches with the full path on the right machine", async () => {
  const path = "/home/me/.t3/worktrees/vidgens/main-791a18c4";
  vi.mocked(worktrees).mockResolvedValue([{ ...main, branch: "remote-feature" }]);
  vi.mocked(localWorktrees).mockResolvedValue([
    main, { ...main, is_main: false, path, branch: "feat/captions" },
    { ...main, is_main: false, path: "/trees/gone", prunable: "missing" },
    { ...main, is_main: false, path: "/trees/test", branch: null, detached: true },
  ]);
  await open();
  const linked = await screen.findByRole("menuitem", { name: /This machine.*feat\/captions.*Linked worktree/ });
  expect(linked.title).toBe(path);
  expect(linked.textContent).toContain("…/vidgens/main-791a18c4");
  expect(screen.getByRole("menuitem", { name: /mini.*remote-feature.*Current/ }).getAttribute("aria-current")).toBe("true");
  expect(screen.getByRole("menuitem", { name: /This machine.*main.*Main worktree/ })).toBeTruthy();
  expect(screen.getByText("Detached @ abc1234")).toBeTruthy();
  expect(screen.queryByText("gone")).toBeNull();
  await fireEvent.click(linked);
  expect(switchTabHost).toHaveBeenCalledWith("active", { hostId: null, deviceId: null, path });
});

it("keeps folder fallbacks and ignores late results after a different menu opens", async () => {
  let finish!: (rows: WorktreeInfo[]) => void;
  vi.mocked(worktrees).mockRejectedValue(new Error("offline"));
  vi.mocked(localWorktrees).mockReturnValue(new Promise(resolve => { finish = resolve; }));
  await open();
  await screen.findByRole("menuitem", { name: /mini.*repo.*Checkout.*Current/ });
  contextMenu.show(0, 0, [{ id: "new", label: "Another menu", run: vi.fn() }]);
  finish([main]);
  await screen.findByText("Another menu");
  expect(contextMenu.entries).toHaveLength(1);
});

it("treats a null Host list as empty instead of surfacing a page error", async () => {
  vi.mocked(hostsList).mockResolvedValueOnce(null as never);
  const refresh = vi.spyOn(hostCheckouts, "refreshAllIfStale").mockResolvedValue(false);
  render(HostSwitcher, { repoId: "active" });
  await vi.waitFor(() => expect(refresh).toHaveBeenLastCalledWith([]));
  refresh.mockRestore();
});
