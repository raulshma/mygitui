/**
 * Focused component tests for `StatusPanel.svelte`:
 * - Repo switch preserves `rowEls` entries for reused row keys (#10)
 * - Virtualized `focusRow` scrolls to the right offset in both plain and
 *   submodule-accordion modes (#29)
 */

import { cleanup, fireEvent, render, waitFor } from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { RepoStatus, StatusEntry, SubmoduleInfo } from "$lib/ipc/types";

const mocks = vi.hoisted(() => ({
  submodules: vi.fn(),
  openRepo: vi.fn(),
  remoteRepoOpen: vi.fn(),
  repoStatus: vi.fn(),
  closeRepo: vi.fn(),
  stage: vi.fn(),
  stageAll: vi.fn(),
  discard: vi.fn(),
  gitignoreAdd: vi.fn(),
  stashPush: vi.fn(),
  submoduleSync: vi.fn(),
  submoduleUpdate: vi.fn(),
  checkpoints: vi.fn(),
}));

vi.mock("$lib/ipc/client", async (importOriginal) => ({
  ...(await importOriginal<typeof import("$lib/ipc/client")>()),
  ...mocks,
}));

vi.mock("$lib/components/panels/CommitBar.svelte", () => ({
  default: () => {},
}));

import StatusPanel from "./StatusPanel.svelte";

function makeEntry(
  path: string,
  opts: Partial<StatusEntry> = {},
): StatusEntry {
  return {
    path,
    old_path: null,
    index: "unmodified",
    worktree: "modified",
    ...opts,
  };
}

function makeStatus(entries: StatusEntry[], branch = "main"): RepoStatus {
  return {
    branch,
    head: "1111222233334444555566667777888899990000",
    detached: false,
    ahead: 0,
    behind: 0,
    merging: false,
    rebasing: false,
    sequencer: false,
    bisecting: false,
    entries,
  };
}

function makeSubmodule(path: string): SubmoduleInfo {
  return {
    path,
    name: path,
    url: `https://example.com/${path}.git`,
    head_sha: "aaaa222233334444555566667777888899990000",
    recorded_sha: "aaaa222233334444555566667777888899990000",
    initialized: true,
    status: "modified content",
  };
}

beforeEach(() => {
  vi.clearAllMocks();
  mocks.submodules.mockResolvedValue([]);
  mocks.closeRepo.mockResolvedValue(undefined);
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("StatusPanel", () => {
  it("retains rowEls entries for overlapping row keys across a repo switch", async () => {
    const onOpenDiff = vi.fn();
    const { container, rerender } = render(StatusPanel, {
      props: {
        repoId: "repo-1",
        root: "/repo-1",
        repoName: "repo-1",
        status: makeStatus([makeEntry("README.md"), makeEntry("a.ts")]),
        selected: [],
        onOpenDiff,
      },
    });
    await tick();

    // Switch repos while keeping an overlapping row key (`changes:README.md`).
    await rerender({
      repoId: "repo-2",
      root: "/repo-2",
      repoName: "repo-2",
      status: makeStatus([makeEntry("README.md"), makeEntry("b.ts")]),
      selected: [],
      onOpenDiff,
    });
    await tick();

    const firstRow = container.querySelector<HTMLElement>(
      '[data-row-key="changes:README.md"]',
    )!;
    const secondRow = container.querySelector<HTMLElement>(
      '[data-row-key="changes:b.ts"]',
    )!;
    expect(firstRow).toBeTruthy();
    expect(secondRow).toBeTruthy();

    // Keyboard navigation from b.ts back up to README.md relies on rowEls.get().
    secondRow.focus();
    await fireEvent.keyDown(secondRow, { key: "ArrowDown" });
    await fireEvent.keyDown(secondRow, { key: "ArrowUp" });
    await tick();

    expect(document.activeElement).toBe(firstRow);
  });

  it("scrolls and focuses an unmounted virtualized row in plain mode", async () => {
    const rafCallbacks: FrameRequestCallback[] = [];
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafCallbacks.push(cb);
      return rafCallbacks.length;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {});

    const entries = Array.from({ length: 200 }, (_, i) =>
      makeEntry(`src/file-${String(i).padStart(3, "0")}.ts`),
    );

    const { container } = render(StatusPanel, {
      props: {
        repoId: "repo-large",
        root: "/repo-large",
        repoName: "repo-large",
        status: makeStatus(entries),
        selected: [],
        onOpenDiff: vi.fn(),
      },
    });
    await tick();

    const tree = container.querySelector<HTMLElement>(".tree")!;
    Object.defineProperty(tree, "clientHeight", {
      configurable: true,
      value: 240,
    });
    tree.scrollTop = 0;
    await fireEvent.scroll(tree);
    while (rafCallbacks.length > 0) rafCallbacks.shift()!(16);
    await tick();

    // Last row is beyond the initial virtualized window.
    const lastKey = "changes:src/file-199.ts";
    expect(container.querySelector(`[data-row-key="${lastKey}"]`)).toBeNull();

    const firstRow = container.querySelector<HTMLElement>(
      '[data-row-key="changes:src/file-000.ts"]',
    )!;
    expect(firstRow).toBeTruthy();
    await fireEvent.keyDown(firstRow, { key: "End" });
    await tick();

    // STATUS_SECTION_HEIGHT (26) + 199 * STATUS_ROW_HEIGHT (24) + 24 - 240 = 4586.
    expect(tree.scrollTop).toBe(26 + 199 * 24 + 24 - 240);

    // The target row is now mounted and focused on the next animation frame.
    const lastRow = container.querySelector<HTMLElement>(
      `[data-row-key="${lastKey}"]`,
    )!;
    expect(lastRow).toBeTruthy();
    while (rafCallbacks.length > 0) rafCallbacks.shift()!(16);
    expect(document.activeElement).toBe(lastRow);
  });

  it("scrolls and focuses an unmounted virtualized submodule row in accordion mode", async () => {
    const rafCallbacks: FrameRequestCallback[] = [];
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafCallbacks.push(cb);
      return rafCallbacks.length;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {});

    const subEntries = Array.from({ length: 200 }, (_, i) =>
      makeEntry(`mod/item-${String(i).padStart(3, "0")}.ts`),
    );
    mocks.submodules.mockResolvedValue([makeSubmodule("libs/sub")]);
    mocks.openRepo.mockResolvedValue({ repo_id: "sub-repo-1" });
    mocks.repoStatus.mockResolvedValue(makeStatus(subEntries, "sub-main"));

    const { container } = render(StatusPanel, {
      props: {
        repoId: "repo-super",
        root: "/repo-super",
        repoName: "repo-super",
        status: makeStatus([makeEntry("main-a.ts"), makeEntry("main-b.ts")]),
        selected: [],
        onOpenDiff: vi.fn(),
      },
    });

    await waitFor(() => {
      expect(container.querySelector(".multi-repo-tree")).toBeTruthy();
      expect(mocks.repoStatus).toHaveBeenCalledWith("sub-repo-1");
    });
    await tick();

    const tree = container.querySelector<HTMLElement>(".multi-repo-tree")!;
    Object.defineProperty(tree, "clientHeight", {
      configurable: true,
      value: 240,
    });
    tree.scrollTop = 0;
    await fireEvent.scroll(tree);
    while (rafCallbacks.length > 0) rafCallbacks.shift()!(16);
    await tick();

    await waitFor(() => {
      expect(
        container.querySelector('[data-row-key="libs/sub:changes:mod/item-000.ts"]'),
      ).toBeTruthy();
    });

    const lastSubKey = "libs/sub:changes:mod/item-199.ts";
    expect(container.querySelector(`[data-row-key="${lastSubKey}"]`)).toBeNull();

    const firstMainRow = container.querySelector<HTMLElement>(
      '[data-row-key="changes:main-a.ts"]',
    )!;
    await fireEvent.keyDown(firstMainRow, { key: "End" });
    await tick();

    // Expected offset:
    // main accordion (28) + main changes header (26) + 2 main rows (48)
    // + sub accordion (28) + sub changes header (26) + 199 * 24
    const expectedRowTop = 28 + 26 + 2 * 24 + 28 + 26 + 199 * 24;
    expect(tree.scrollTop).toBe(expectedRowTop + 24 - 240);

    const lastSubRow = container.querySelector<HTMLElement>(
      `[data-row-key="${lastSubKey}"]`,
    )!;
    expect(lastSubRow).toBeTruthy();
    while (rafCallbacks.length > 0) rafCallbacks.shift()!(16);
    expect(document.activeElement).toBe(lastSubRow);
  });

  it("re-renders virtualized staged rows immediately after scroll, collapse, and expand", async () => {
    const rafCallbacks: FrameRequestCallback[] = [];
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafCallbacks.push(cb);
      return rafCallbacks.length;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {});

    const entries = Array.from({ length: 200 }, (_, i) =>
      makeEntry(`src/staged-${String(i).padStart(3, "0")}.ts`, {
        index: "modified",
        worktree: "unmodified",
      }),
    );

    const { container } = render(StatusPanel, {
      props: {
        repoId: "repo-staged-collapse",
        root: "/repo-staged-collapse",
        repoName: "repo-staged-collapse",
        status: makeStatus(entries),
        selected: [],
        onOpenDiff: vi.fn(),
      },
    });
    await tick();

    const tree = container.querySelector<HTMLElement>(".tree")!;
    Object.defineProperty(tree, "clientHeight", {
      configurable: true,
      value: 240,
    });
    tree.scrollTop = 1000;
    await fireEvent.scroll(tree);
    while (rafCallbacks.length > 0) rafCallbacks.shift()!(16);
    await tick();

    const stagedHeader = Array.from(
      container.querySelectorAll<HTMLButtonElement>("button[aria-expanded]"),
    ).find((btn) => btn.textContent?.includes("Staged Changes"))!;
    expect(stagedHeader).toBeTruthy();

    // Collapse Staged Changes; browser clamps scrollTop back to 0 and fires scroll.
    await fireEvent.click(stagedHeader);
    await tick();
    tree.scrollTop = 0;
    await fireEvent.scroll(tree);
    while (rafCallbacks.length > 0) rafCallbacks.shift()!(16);
    await tick();

    expect(
      container.querySelector('[data-row-key="staged:src/staged-000.ts"]'),
    ).toBeNull();

    // Expand Staged Changes — rows must render immediately without another scroll.
    await fireEvent.click(stagedHeader);
    await tick();

    expect(
      container.querySelector('[data-row-key="staged:src/staged-000.ts"]'),
    ).toBeTruthy();
  });
});
