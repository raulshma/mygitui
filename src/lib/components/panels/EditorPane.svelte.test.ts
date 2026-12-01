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
