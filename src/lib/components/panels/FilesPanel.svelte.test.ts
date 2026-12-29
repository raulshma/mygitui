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
const hostRelayExportMock = vi.fn(async (..._args: unknown[]) => ({
  transfer_id: "tx-relay-export",
  created_paths: ["/tmp/mygitui-paste-ft-staged/a.txt"],
  files_transferred: 1,
  bytes_transferred: 5,
  cancelled: false,
}));
const hostRelayImportMock = vi.fn(async (..._args: unknown[]) => ({
  transfer_id: "tx-relay-import",
  created_paths: ["a.txt"],
  files_transferred: 1,
  bytes_transferred: 5,
  cancelled: false,
}));
const hostRemovePathMock = vi.fn(async () => true);
const openRepoDirectMock = vi.fn(async () => ({ repo_id: "direct-1" }));
const closeRepoDirectMock = vi.fn(async () => undefined);
const remoteRepoOpenDirectMock = vi.fn(async () => ({ repo_id: "direct-1" }));
const stagingCleanupDirMock = vi.fn(async () => undefined);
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
  hostRelayExport: (...args: unknown[]) => hostRelayExportMock(...(args as [])),
  hostRelayImport: (...args: unknown[]) => hostRelayImportMock(...(args as [])),
  openRepoDirect: (...args: unknown[]) => openRepoDirectMock(...(args as [])),
  closeRepoDirect: (...args: unknown[]) => closeRepoDirectMock(...(args as [])),
  remoteRepoOpenDirect: (...args: unknown[]) => remoteRepoOpenDirectMock(...(args as [])),
  stagingCleanupDir: (...args: unknown[]) => stagingCleanupDirMock(...(args as [])),
}));

vi.mock("$lib/stores/hostClone", () => ({
  // The destination helper's own Host/native routing is covered in
  // hostClone.test.ts; delegate to the native-picker mock so this
  // suite keeps exercising the transfer call with the picked folder.
  pickExistingFolderDestination: (args: { repoId: string; title: string }) =>
    pickFolderMock(args.title),
  hostRemovePath: (...args: unknown[]) => hostRemovePathMock(...(args as [])),
}));

vi.mock("@tauri-apps/api/path", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@tauri-apps/api/path")>();
  return { ...actual, tempDir: async () => "/tmp" };
});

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
  hostRelayExportMock.mockClear();
  hostRelayImportMock.mockClear();
  hostRemovePathMock.mockClear();
  openRepoDirectMock.mockClear();
  closeRepoDirectMock.mockClear();
  remoteRepoOpenDirectMock.mockClear();
  stagingCleanupDirMock.mockClear();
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
  it("keeps keyboard focus on the same path when expansion shifts its index", async () => {
    const { container } = render(FilesPanel, { props: { repoId: "repo-1", root: "/repo" } });
    await flush();
    const tree = container.querySelector<HTMLElement>('[role="tree"]')!;
    await fireEvent.keyDown(tree, { key: "Home" });
    await fireEvent.keyDown(tree, { key: "ArrowDown" });
    expect(tree.getAttribute("aria-activedescendant")).toBe("files-row-1");
    await fireEvent.click(screen.getByRole("button", { name: "Expand all" }));
    await flush();
    expect(tree.getAttribute("aria-activedescendant")).toBe("files-row-4");
    await fireEvent.keyDown(tree, { key: "ArrowUp" });
    expect(tree.getAttribute("aria-activedescendant")).toBe("files-row-3");
  });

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
    const { container } = render(FilesPanel, {
      props: {
        repoId: "repo-1",
        root: "/repo",
      },
    });
    await flush();

    // Expand app/ so the placeholder destination (inside it) is visible.
    await fireEvent.click(screen.getByRole("button", { name: "Expand app tree" }));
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
      dest_dir: "app",
      created_paths: ["app/dataset.tar.gz"],
    });
    await tick();

    expect(screen.getAllByText("42%").length).toBeGreaterThanOrEqual(1);
    expect(screen.getByText(/Copying to repo · dataset\.tar\.gz/)).toBeTruthy();
    // The destination placeholder row fills with the same percentage.
    const fill = container.querySelector<HTMLElement>(".pending-fill");
    expect(fill).not.toBeNull();
    expect(fill!.getAttribute("style")).toContain("42%");
    expect(screen.getByText("dataset.tar.gz")).toBeTruthy();
    expect(container.querySelector(".pending-pct")?.textContent).toContain("42%");
    expect(screen.getByText(/42\.0 MB \/ 100\.0 MB/)).toBeTruthy();
    expect(screen.getByText("1 / 3 files")).toBeTruthy();

    const cancelBtn = screen.getByRole("button", { name: "Cancel transfer" });
    await fireEvent.click(cancelBtn);
    await flush();
    expect(cancelFileTransferMock).toHaveBeenCalledWith("tx-large", "repo-1");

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
      dest_dir: "app",
      created_paths: ["app/dataset.tar.gz"],
    });
    await tick();
    expect(screen.queryByText("42%")).toBeNull();
    // Placeholder row is gone once the transfer completes.
    expect(container.querySelector(".pending-fill")).toBeNull();
  });
});

describe("FilesPanel inter-host paste (host.fileRelay.v1)", () => {
  const treeElOf = (container: HTMLElement) =>
    container.querySelector<HTMLElement>('[role="tree"]')!;

  it("stages a closed-tab Host source through the Client and imports it locally", async () => {
    const { container } = render(FilesPanel, {
      props: { repoId: "repo-1", root: "/repo" },
    });
    await flush();

    fileTransferStore.clipboard = {
      sourceRepoId: "host-tab-9",
      sourceRoot: "host://host-1/srv/repo",
      isRemote: true,
      entries: [{ path: "a.txt", name: "a.txt", kind: "file" }],
      osSignature: "",
      sourceMachine: {
        kind: "host",
        deviceId: null,
        hostId: "host-1",
        checkoutPath: "/srv/repo",
        operation: "copy",
      },
    };

    await fireEvent.keyDown(treeElOf(container), { key: "v", ctrlKey: true });
    await vi.waitFor(() => expect(hostRelayExportMock).toHaveBeenCalledTimes(1));
    await vi.waitFor(() => expect(importEntriesMock).toHaveBeenCalledTimes(1));
    await flush();

    // No direct copy: machines differ, so no single daemon holds both repos.
    expect(copyEntriesMock).not.toHaveBeenCalled();
    const exportArgs = hostRelayExportMock.mock.calls[0]!;
    expect(exportArgs[0]).toBe("host-1");
    expect(exportArgs[1]).toEqual(["/srv/repo/a.txt"]);
    expect(String(exportArgs[2])).toMatch(/mygitui-paste-ft-/);
    expect(exportArgs[4]).toBe("rename");
    expect(exportArgs[5]).toBe(true);
    expect(exportArgs[6]).toEqual(
      expect.objectContaining({
        eventRepoId: "repo-1",
        eventDestDir: "",
        eventCreatedPaths: ["a.txt"],
        eventDirection: "within_repo",
        pctScale: 0.5,
        emitTerminal: false,
      }),
    );
    // Destination leg imports the staged Client path.
    expect(importEntriesMock).toHaveBeenCalledWith(
      "repo-1",
      ["/tmp/mygitui-paste-ft-staged/a.txt"],
      "",
      expect.any(String),
      "rename",
    );
    expect(stagingCleanupDirMock).toHaveBeenCalled();
  });

  it("cut from a closed Host tab deletes sources via host.removePath after paste", async () => {
    const { container } = render(FilesPanel, {
      props: { repoId: "repo-1", root: "/repo" },
    });
    await flush();

    fileTransferStore.clipboard = {
      sourceRepoId: "host-tab-9",
      sourceRoot: "host://host-1/srv/repo",
      isRemote: true,
      entries: [{ path: "a.txt", name: "a.txt", kind: "file" }],
      osSignature: "",
      sourceMachine: {
        kind: "host",
        deviceId: null,
        hostId: "host-1",
        checkoutPath: "/srv/repo",
        operation: "cut",
      },
    };

    await fireEvent.keyDown(treeElOf(container), { key: "v", ctrlKey: true });
    await vi.waitFor(() => expect(hostRemovePathMock).toHaveBeenCalledTimes(1));
    await flush();

    expect(hostRemovePathMock).toHaveBeenCalledWith("host-1", "/srv/repo/a.txt", false);
    expect(fileTransferStore.clipboard).toBeNull();
  });

  it("pastes a local source into a Host repo via relay import without staging", async () => {
    const { container } = render(FilesPanel, {
      props: { repoId: "host-tab-1", root: "host://host-1/srv/dest" },
    });
    await flush();

    fileTransferStore.clipboard = {
      sourceRepoId: "local-9",
      sourceRoot: "/home/me/proj",
      isRemote: false,
      entries: [{ path: "notes.txt", name: "notes.txt", kind: "file" }],
      osSignature: "",
      sourceMachine: {
        kind: "local",
        deviceId: null,
        hostId: null,
        checkoutPath: "/home/me/proj",
        operation: "copy",
      },
    };

    await fireEvent.keyDown(treeElOf(container), { key: "v", ctrlKey: true });
    await vi.waitFor(() => expect(hostRelayImportMock).toHaveBeenCalledTimes(1));
    await flush();

    expect(copyEntriesMock).not.toHaveBeenCalled();
    expect(exportEntriesMock).not.toHaveBeenCalled();
    expect(hostRelayExportMock).not.toHaveBeenCalled();
    expect(openRepoDirectMock).not.toHaveBeenCalled();
    const importArgs = hostRelayImportMock.mock.calls[0]!;
    expect(importArgs[0]).toBe("host-1");
    // Local sources are already Client paths — imported in place.
    expect(importArgs[1]).toEqual(["/home/me/proj/notes.txt"]);
    expect(importArgs[2]).toBe("/srv/dest");
    expect(importArgs[3]).toBe("");
    expect(importArgs[5]).toBe("rename");
    expect(importArgs[6]).toEqual(
      expect.objectContaining({ eventRepoId: "host-tab-1", eventDirection: "within_repo" }),
    );
  });

  it("streams OS-clipboard files into a Host repo via relay import", async () => {
    const { container } = render(FilesPanel, {
      props: { repoId: "host-tab-1", root: "host://host-1/srv/dest" },
    });
    await flush();

    clipboardReadFilesMock.mockResolvedValueOnce(["/home/me/big.iso"]);
    await fireEvent.keyDown(treeElOf(container), { key: "v", ctrlKey: true });
    await vi.waitFor(() => expect(hostRelayImportMock).toHaveBeenCalledTimes(1));
    await flush();

    expect(importEntriesMock).not.toHaveBeenCalled();
    const importArgs = hostRelayImportMock.mock.calls[0]!;
    expect(importArgs[0]).toBe("host-1");
    expect(importArgs[1]).toEqual(["/home/me/big.iso"]);
    expect(importArgs[2]).toBe("/srv/dest");
  });

  it("copies from a Host tab to this machine via native picker + relay export", async () => {
    render(FilesPanel, {
      props: { repoId: "host-tab-1", root: "host://host-1/srv/dest" },
    });
    await flush();

    const appRow = screen.getByText("app").closest('[role="treeitem"]')!;
    await fireEvent.contextMenu(appRow);
    await tick();
    const exportItem = contextMenu.entries.find(
      (entry) => !("separator" in entry) && entry.id === "copy-to-machine",
    );
    expect(exportItem).toBeTruthy();
    if (exportItem && !("separator" in exportItem)) {
      await exportItem.run();
    }
    await vi.waitFor(() => expect(hostRelayExportMock).toHaveBeenCalledTimes(1));
    await flush();

    expect(pickFolderMock).toHaveBeenCalled();
    expect(exportEntriesMock).not.toHaveBeenCalled();
    expect(hostRelayExportMock).toHaveBeenCalledWith(
      "host-1",
      ["/srv/dest/app"],
      "/tmp/downloads",
      expect.any(String),
      "rename",
      false,
    );
    // Conflict check stats the Client folder (unrouted, absolute mode).
    expect(checkTransferConflictsMock).toHaveBeenCalledWith(
      null,
      "/tmp/downloads",
      ["app"],
      { absoluteDestDir: true, routingRepoId: null },
    );
  });
});
