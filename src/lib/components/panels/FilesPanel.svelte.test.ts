import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/svelte";
import { tick } from "svelte";
import type { DirListing, FileTransferProgress } from "$lib/ipc/types";
import { emitUiEvent } from "$lib/palette/events";
import { contextMenu } from "$lib/components/menu/contextMenuStore.svelte";
import { fileTransferStore } from "$lib/stores/fileTransfer.svelte";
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

const checkTransferConflictsMock = vi.fn(async () => [] as string[]);
const importEntriesMock = vi.fn(async () => ({
  transfer_id: "tx-import",
  created_paths: ["app/upload.bin"],
  files_transferred: 1,
  bytes_transferred: 1024,
  cancelled: false,
}));
const exportEntriesMock = vi.fn(async () => ({
  transfer_id: "tx-export",
  created_paths: ["/tmp/downloads/app"],
  files_transferred: 2,
  bytes_transferred: 54,
  cancelled: false,
}));
const copyEntriesMock = vi.fn(async () => ({
  transfer_id: "tx-copy",
  created_paths: ["app copy"],
  files_transferred: 2,
  bytes_transferred: 54,
  cancelled: false,
}));
const cancelFileTransferMock = vi.fn(async () => true);
const clipboardReadFilesMock = vi.fn(async () => [] as string[]);
const clipboardWriteFilesMock = vi.fn(async () => true);
const pickFolderMock = vi.fn(async (_title?: string) => "/tmp/downloads" as string | null);
const pickFilesMock = vi.fn(async () => [] as string[]);
let transferProgressCb: ((ev: FileTransferProgress) => void) | null = null;

vi.mock("$lib/ipc/client", () => ({
  listDir: (repoId: string, path: string, _showIgnored?: boolean) =>
    listDirMock(repoId, path),
  createEntry: vi.fn(),
  deleteEntry: vi.fn(),
  renameEntry: vi.fn(),
  checkTransferConflicts: (...args: unknown[]) =>
    checkTransferConflictsMock(...(args as [])),
  importEntries: (...args: unknown[]) => importEntriesMock(...(args as [])),
  exportEntries: (...args: unknown[]) => exportEntriesMock(...(args as [])),
  copyEntries: (...args: unknown[]) => copyEntriesMock(...(args as [])),
  cancelFileTransfer: (...args: unknown[]) =>
    cancelFileTransferMock(...(args as [])),
  clipboardReadFiles: () => clipboardReadFilesMock(),
  clipboardWriteFiles: (...args: unknown[]) =>
    clipboardWriteFilesMock(...(args as [])),
  pickFolder: (...args: unknown[]) => pickFolderMock(...(args as [])),
  pickFiles: (...args: unknown[]) => pickFilesMock(...(args as [])),
}));

vi.mock("$lib/stores/hostClone", () => ({
  // The destination helper's own Host/native routing is covered in
  // hostClone.test.ts; delegate to the native-picker mock so this
  // suite keeps exercising the transfer call with the picked folder.
  pickExistingFolderDestination: (args: { repoId: string; title: string }) =>
    pickFolderMock(args.title),
}));

vi.mock("$lib/events/repoEvents", () => ({
  onRepoChange: () => () => {},
  onFileTransferProgress: (cb: (ev: FileTransferProgress) => void) => {
    transferProgressCb = cb;
    return () => {
      if (transferProgressCb === cb) transferProgressCb = null;
    };
  },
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
  checkTransferConflictsMock.mockReset();
  checkTransferConflictsMock.mockResolvedValue([]);
  importEntriesMock.mockClear();
  exportEntriesMock.mockClear();
  copyEntriesMock.mockClear();
  cancelFileTransferMock.mockClear();
  clipboardReadFilesMock.mockReset();
  clipboardReadFilesMock.mockResolvedValue([]);
  clipboardWriteFilesMock.mockReset();
  clipboardWriteFilesMock.mockResolvedValue(true);
  pickFolderMock.mockReset();
  pickFolderMock.mockResolvedValue("/tmp/downloads");
  pickFilesMock.mockReset();
  pickFilesMock.mockResolvedValue([]);
  contextMenu.hide();
  fileTransferStore.reset();
  fileTreePrefs.forget("/repo");
  fileTreePrefs.forget("ssh://dev-1/srv/repo");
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

  it("copies and pastes files/directories via Ctrl+C / Ctrl+V and OS clipboard on local and remote repos", async () => {
    const { container } = render(FilesPanel, {
      props: {
        repoId: "remote-1",
        root: "ssh://dev-1/srv/repo",
        remote: true,
      },
    });
    await flush();

    const treeEl = container.querySelector<HTMLElement>('[role="tree"]')!;
    const appRow = screen.getByText("app").closest('[role="treeitem"]')!;
    await fireEvent.click(appRow);
    await flush();

    // Copy selected directory with Ctrl+C (in-app clipboard; remote does not write OS paths).
    await fireEvent.keyDown(treeEl, { key: "c", ctrlKey: true });
    await flush();
    expect(clipboardWriteFilesMock).not.toHaveBeenCalled();
    expect(fileTransferStore.clipboard?.entries[0]?.path).toBe("app");

    // Paste from OS clipboard into selected dir ("app") when OS clipboard holds external files.
    clipboardReadFilesMock.mockResolvedValueOnce(["/home/user/large-video.mp4"]);
    await fireEvent.keyDown(treeEl, { key: "v", ctrlKey: true });
    await flush();
    expect(importEntriesMock).toHaveBeenCalledWith(
      "remote-1",
      ["/home/user/large-video.mp4"],
      "app",
      expect.any(String),
      "rename",
    );

    // Context menu -> "Copy to machine…" exports remote directory to user's machine.
    await fireEvent.contextMenu(appRow);
    await tick();
    const exportItem = contextMenu.entries.find(
      (entry) => !("separator" in entry) && entry.id === "copy-to-machine",
    );
    expect(exportItem).toBeTruthy();
    if (exportItem && !("separator" in exportItem)) {
      await exportItem.run();
      await flush();
    }
    expect(pickFolderMock).toHaveBeenCalled();
    // Conflict check routes via the source repo with absolute-dest
    // semantics so it stats the destination on the right machine.
    expect(checkTransferConflictsMock).toHaveBeenCalledWith(
      null,
      "/tmp/downloads",
      ["app"],
      { absoluteDestDir: true, routingRepoId: "remote-1" },
    );
    expect(exportEntriesMock).toHaveBeenCalledWith(
      "remote-1",
      ["app"],
      "/tmp/downloads",
      expect.any(String),
      "rename",
    );
  });

  it("renders inline transfer progress indicator with percentage, byte stats, and cancel button", async () => {
    render(FilesPanel, {
      props: {
        repoId: "repo-1",
        root: "/repo",
      },
    });
    await flush();

    expect(transferProgressCb).not.toBeNull();
    transferProgressCb!({
      transfer_id: "tx-large",
      repo_id: "repo-1",
      direction: "to_repo",
      phase: "transferring",
      current_file: "dataset.tar.gz",
      bytes_transferred: 42 * 1024 * 1024,
      total_bytes: 100 * 1024 * 1024,
      files_completed: 1,
      total_files: 3,
      pct: 42,
      done: false,
      error: null,
    });
    await tick();

    expect(screen.getByText("42%")).toBeTruthy();
    expect(screen.getByText(/Copying to repo · dataset\.tar\.gz/)).toBeTruthy();
    expect(screen.getByText(/42\.0 MB \/ 100\.0 MB/)).toBeTruthy();
    expect(screen.getByText("1 / 3 files")).toBeTruthy();

    const cancelBtn = screen.getByRole("button", { name: "Cancel transfer" });
    await fireEvent.click(cancelBtn);
    await flush();
    expect(cancelFileTransferMock).toHaveBeenCalledWith("tx-large");

    // Completing the transfer dismisses the strip cleanly.
    transferProgressCb!({
      transfer_id: "tx-large",
      repo_id: "repo-1",
      direction: "to_repo",
      phase: "done",
      current_file: "dataset.tar.gz",
      bytes_transferred: 100 * 1024 * 1024,
      total_bytes: 100 * 1024 * 1024,
      files_completed: 3,
      total_files: 3,
      pct: 100,
      done: true,
      error: null,
    });
    await tick();
    expect(screen.queryByText("42%")).toBeNull();
  });
});
