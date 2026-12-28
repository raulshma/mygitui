import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/svelte";
import type { StatusEntry } from "$lib/ipc/types";
import type { DiffTab } from "./diffTabs";
import EditorPane from "./EditorPane.svelte";

class ResizeObserverStub implements ResizeObserver {
  observe(): void {}
  unobserve(): void {}
  disconnect(): void {}
}

beforeAll(() => {
  vi.stubGlobal("ResizeObserver", ResizeObserverStub);
});

afterAll(() => {
  vi.unstubAllGlobals();
});

afterEach(() => {
  cleanup();
});

vi.mock("$lib/components/diff/DiffViewer.svelte", () => ({
  default: () => "",
}));

function makeEntry(path: string): StatusEntry {
  return {
    path,
    old_path: null,
    index: "unmodified",
    worktree: "modified",
  };
}

describe("EditorPane multi-diff close actions", () => {
  const entryA = makeEntry("src/a.ts");
  const entryB = makeEntry("src/b.ts");
  const tabs: DiffTab[] = [
    { entry: entryA, scope: "unstaged" },
    { entry: entryB, scope: "unstaged" },
  ];

  it("shows the 'Close all diffs' icon button directly without hiding it under a More menu", async () => {
    const onClose = vi.fn();
    render(EditorPane, {
      props: {
        repoId: "repo-1",
        entry: entryA,
        diffTabs: tabs,
        onClose,
        onCloseDiffTab: vi.fn(),
        onActivateDiffTab: vi.fn(),
      },
    });

    // Directly accessible icon button, never hidden in a "More diff actions" menu.
    expect(screen.queryByRole("button", { name: "More diff actions" })).toBeNull();
    const closeAllBtn = screen.getByRole("button", { name: "Close all diffs" });
    await fireEvent.click(closeAllBtn);
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("header 'Close diff' button closes only the active diff tab, not all diffs", async () => {
    const onClose = vi.fn();
    const onCloseDiffTab = vi.fn();
    render(EditorPane, {
      props: {
        repoId: "repo-1",
        entry: entryB,
        diffTabs: tabs,
        onClose,
        onCloseDiffTab,
        onActivateDiffTab: vi.fn(),
        onPopoutDiff: vi.fn(),
      },
    });

    const closeBtn = screen.getByRole("button", { name: "Close diff" });
    await fireEvent.click(closeBtn);
    expect(onCloseDiffTab).toHaveBeenCalledWith("src/b.ts");
    expect(onClose).not.toHaveBeenCalled();
  });

  it("header middle-click closes only the active diff tab when multi-diff tabs are open", async () => {
    const onClose = vi.fn();
    const onCloseDiffTab = vi.fn();
    const { container } = render(EditorPane, {
      props: {
        repoId: "repo-1",
        entry: entryA,
        diffTabs: tabs,
        onClose,
        onCloseDiffTab,
        onActivateDiffTab: vi.fn(),
      },
    });

    const header = container.querySelector("header.ehead")!;
    await fireEvent(
      header,
      new MouseEvent("auxclick", { button: 1, bubbles: true, cancelable: true }),
    );
    expect(onCloseDiffTab).toHaveBeenCalledWith("src/a.ts");
    expect(onClose).not.toHaveBeenCalled();
  });

  it("falls back to onClose when onCloseDiffTab is not provided", async () => {
    const onClose = vi.fn();
    render(EditorPane, {
      props: {
        repoId: "repo-1",
        entry: entryA,
        diffTabs: [{ entry: entryA, scope: "unstaged" }],
        onClose,
      },
    });

    await fireEvent.click(screen.getByRole("button", { name: "Close diff" }));
    expect(onClose).toHaveBeenCalledTimes(1);
  });
});

// A diff whose file was committed while open stays on screen, pinned to
// `parent → commit`: the header says so and offers no working-copy actions.
describe("EditorPane committed (pinned) view", () => {
  const entryA = makeEntry("src/a.ts");
  const entryB = makeEntry("src/b.ts");
  const commit = "1234567890abcdef1234567890abcdef12345678";
  const pinned = { base: "abcdef0000000000000000000000000000000001", commit };
  const tabs: DiffTab[] = [
    { entry: entryA, scope: "staged", pinned },
    { entry: entryB, scope: "unstaged" },
  ];
  const nav = { entryCount: 3, onPrevFile: vi.fn(), onNextFile: vi.fn() };

  it("labels the diff committed and drops the staged/unstaged chip and the file nav", () => {
    render(EditorPane, {
      props: {
        repoId: "repo-1",
        entry: entryA,
        diffTabs: tabs,
        diffPinned: pinned,
        onClose: vi.fn(),
        onCloseDiffTab: vi.fn(),
        onActivateDiffTab: vi.fn(),
        ...nav,
      },
    });

    expect(screen.getByText(/committed · 1234567/)).toBeTruthy();
    expect(screen.queryByText("staged")).toBeNull();
    expect(screen.queryByText("unstaged")).toBeNull();
    expect(screen.queryByRole("button", { name: "Previous changed file" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Next changed file" })).toBeNull();
  });

  it("keeps the live chip and the file nav on a working-copy diff", () => {
    render(EditorPane, {
      props: {
        repoId: "repo-1",
        entry: entryB,
        diffTabs: tabs,
        diffPinned: null,
        onClose: vi.fn(),
        onCloseDiffTab: vi.fn(),
        onActivateDiffTab: vi.fn(),
        ...nav,
      },
    });

    expect(screen.getByText("unstaged")).toBeTruthy();
    expect(screen.queryByText(/committed ·/)).toBeNull();
    expect(screen.getByRole("button", { name: "Next changed file" })).toBeTruthy();
  });
});
