import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/svelte";
import { tick } from "svelte";
import type { DirListing } from "$lib/ipc/types";
import { emitUiEvent } from "$lib/palette/events";
import { fileTreePrefs } from "./fileTreePrefs.svelte";
import FilesPanel from "./FilesPanel.svelte";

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

const listings: Record<string, DirListing> = {
  "": {
    path: "",
    truncated: false,
    entries: [
      { name: "app", path: "app", kind: "dir", size: null },
      ...Array.from({ length: 25 }, (_, i) => ({
        name: `mod-${String(i).padStart(2, "0")}`,
        path: `mod-${String(i).padStart(2, "0")}`,
        kind: "dir" as const,
        size: null,
      })),
      { name: "zeta", path: "zeta", kind: "dir", size: null },
    ],
  },
  app: {
    path: "app",
    truncated: false,
    entries: [
      { name: "nested", path: "app/nested", kind: "dir", size: null },
      { name: "index.ts", path: "app/index.ts", kind: "file", size: 42 },
    ],
  },
  "app/nested": {
    path: "app/nested",
    truncated: false,
    entries: [
      { name: "deep.ts", path: "app/nested/deep.ts", kind: "file", size: 12 },
    ],
  },
  zeta: {
    path: "zeta",
    truncated: false,
    entries: [
      { name: "target.ts", path: "zeta/target.ts", kind: "file", size: 99 },
    ],
  },
};

const listDirMock = vi.fn(async (_repoId: string, path: string) => {
  const listing = listings[path];
  if (listing) return listing;
  return { path, truncated: false, entries: [] };
});

vi.mock("$lib/ipc/client", () => ({
  listDir: (repoId: string, path: string, _showIgnored?: boolean) =>
    listDirMock(repoId, path),
  createEntry: vi.fn(),
  deleteEntry: vi.fn(),
  renameEntry: vi.fn(),
}));

vi.mock("$lib/events/repoEvents", () => ({
  onRepoChange: () => () => {},
}));

async function flush(): Promise<void> {
  await Promise.resolve();
  await Promise.resolve();
  await tick();
  await Promise.resolve();
  await tick();
}

afterEach(() => {
  cleanup();
  listDirMock.mockClear();
  fileTreePrefs.forget("/repo");
});

describe("FilesPanel filter, reveal scroll, and expand/collapse controls", () => {
  it("opens the filter input without throwing props_invalid_value", async () => {
    render(FilesPanel, {
      props: {
        repoId: "repo-1",
        root: "/repo",
      },
    });
    await flush();

    const showFilterBtn = screen.getByRole("button", { name: "Show filter" });
    await fireEvent.click(showFilterBtn);
    await tick();

    const input = screen.getByRole("textbox", { name: "Filter files" });
    expect(input).toBeTruthy();
  });

  it("auto-expands and scrolls the VirtualList scroller to focus a revealed diff file", async () => {
    const { container } = render(FilesPanel, {
      props: {
        repoId: "repo-1",
        root: "/repo",
      },
    });
    await flush();

    const scroller = container.querySelector<HTMLDivElement>(".vl-scroller")!;
    // Simulate a 200px tall viewport so target row near index 27 is off-screen.
    Object.defineProperty(scroller, "clientHeight", { value: 200, configurable: true });
    scroller.scrollTop = 0;

    emitUiEvent("files-reveal-path", { repoId: "repo-1", path: "zeta/target.ts" });
    await flush();

    expect(listDirMock).toHaveBeenCalledWith("repo-1", "zeta");
    expect(scroller.scrollTop).toBeGreaterThan(0);
  });

  it("expands all and collapses all from header controls, and toggles per-directory tree buttons", async () => {
    render(FilesPanel, {
      props: {
        repoId: "repo-1",
        root: "/repo",
      },
    });
    await flush();

    const collapseAllBtn = screen.getByRole("button", { name: "Collapse all" }) as HTMLButtonElement;
    const expandAllBtn = screen.getByRole("button", { name: "Expand all" }) as HTMLButtonElement;
    expect(collapseAllBtn.disabled).toBe(true);

    // Collapsed directory exposes an Expand tree button.
    const expandAppBtn = screen.getByRole("button", { name: "Expand app tree" });
    await fireEvent.click(expandAppBtn);
    await flush();

    // Expanded directory now exposes a Collapse tree button and nested children.
    expect(screen.getByRole("button", { name: "Collapse app tree" })).toBeTruthy();
    expect(screen.getByText("deep.ts")).toBeTruthy();
    expect(collapseAllBtn.disabled).toBe(false);

    // Collapse all collapses every expanded folder.
    await fireEvent.click(collapseAllBtn);
    await tick();
    expect(screen.queryByText("deep.ts")).toBeNull();
    expect(collapseAllBtn.disabled).toBe(true);

    // Expand all expands every directory in the tree.
    await fireEvent.click(expandAllBtn);
    await flush();
    expect(screen.getByText("deep.ts")).toBeTruthy();
    expect(collapseAllBtn.disabled).toBe(false);
  });
});
