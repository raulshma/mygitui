import { afterEach, describe, expect, it, vi } from "vitest";
import type { FileTransferProgress } from "$lib/ipc/types";

const clipboardReadFilesMock = vi.fn<() => Promise<string[]>>(async () => []);
const clipboardWriteFilesMock = vi.fn<(paths: string[]) => Promise<boolean>>(
  async () => true,
);
const cancelFileTransferMock = vi.fn<(transferId: string) => Promise<boolean>>(
  async () => true,
);
let progressHandler: ((event: FileTransferProgress) => void) | null = null;

vi.mock("$lib/ipc/client", () => ({
  clipboardReadFiles: () => clipboardReadFilesMock(),
  clipboardWriteFiles: (paths: string[]) => clipboardWriteFilesMock(paths),
  cancelFileTransfer: (id: string) => cancelFileTransferMock(id),
}));

vi.mock("$lib/events/repoEvents", () => ({
  onFileTransferProgress: (cb: (event: FileTransferProgress) => void) => {
    progressHandler = cb;
    return () => {
      if (progressHandler === cb) progressHandler = null;
    };
  },
}));

import {
  basenameOf,
  FileTransferStore,
  formatTransferBytes,
  formatTransferPercent,
} from "./fileTransfer.svelte";

afterEach(() => {
  clipboardReadFilesMock.mockReset();
  clipboardReadFilesMock.mockResolvedValue([]);
  clipboardWriteFilesMock.mockReset();
  clipboardWriteFilesMock.mockResolvedValue(true);
  cancelFileTransferMock.mockReset();
  cancelFileTransferMock.mockResolvedValue(true);
  progressHandler = null;
});

describe("FileTransferStore", () => {
  it("formats basenames, byte sizes, and percentages cleanly", () => {
    expect(basenameOf("/home/user/project/file.bin")).toBe("file.bin");
    expect(basenameOf("C:\\Users\\me\\folder\\")).toBe("folder");
    expect(formatTransferBytes(512)).toBe("512 B");
    expect(formatTransferBytes(2048)).toBe("2.0 KB");
    expect(formatTransferBytes(5 * 1024 * 1024)).toBe("5.0 MB");
    expect(formatTransferBytes(2 * 1024 * 1024 * 1024)).toBe("2.00 GB");
    expect(formatTransferPercent(null)).toBe("");
    expect(formatTransferPercent(42.6)).toBe("43%");
    expect(formatTransferPercent(120)).toBe("100%");
  });

  it("writes local copies to OS clipboard and prefers newer OS clipboard entries on paste", async () => {
    const store = new FileTransferStore();
    await store.copyFromRepo("repo-1", "/repo", false, [
      { path: "app/index.ts", name: "index.ts", kind: "file" },
    ]);
    expect(clipboardWriteFilesMock).toHaveBeenCalledWith(["/repo/app/index.ts"]);

    // OS clipboard still matches what we wrote -> resolve to in-app repo clipboard.
    clipboardReadFilesMock.mockResolvedValueOnce(["/repo/app/index.ts"]);
    const sameSource = await store.resolvePasteSource();
    expect(sameSource?.kind).toBe("repo");

    // User subsequently copied a file in Finder/Explorer -> OS clipboard wins.
    clipboardReadFilesMock.mockResolvedValueOnce(["/Users/me/Downloads/big.zip"]);
    const osSource = await store.resolvePasteSource();
    expect(osSource).toEqual({
      kind: "os",
      paths: ["/Users/me/Downloads/big.zip"],
    });
  });

  it("does not write remote paths to OS clipboard and still resolves remote in-app paste", async () => {
    const store = new FileTransferStore();
    clipboardReadFilesMock.mockResolvedValue(["/existing/os/file.txt"]);
    const wrote = await store.copyFromRepo(
      "remote-1",
      "ssh://dev-1/srv/app",
      true,
      [{ path: "data", name: "data", kind: "dir" }],
    );
    expect(wrote).toBe(false);
    expect(clipboardWriteFilesMock).not.toHaveBeenCalled();

    // Unchanged OS clipboard -> resolves to remote in-app entry.
    const source = await store.resolvePasteSource();
    expect(source?.kind).toBe("repo");
    if (source?.kind === "repo") {
      expect(source.clipboard.isRemote).toBe(true);
      expect(source.clipboard.entries[0]?.path).toBe("data");
    }
  });

  it("tracks streaming progress events, cancellation, and cleanup on completion", async () => {
    const store = new FileTransferStore();
    store.start();
    expect(progressHandler).not.toBeNull();

    store.beginTransfer("tx-1", "repo-1", "to_repo", "archive.tar.gz");
    expect(store.transfersFor("repo-1")).toHaveLength(1);
    expect(store.transfersFor("repo-1")[0]?.phase).toBe("scanning");

    progressHandler!({
      transfer_id: "tx-1",
      repo_id: "repo-1",
      direction: "to_repo",
      phase: "transferring",
      current_file: "archive.tar.gz",
      bytes_transferred: 50_000_000,
      total_bytes: 100_000_000,
      files_completed: 0,
      total_files: 1,
      pct: 50,
      done: false,
      error: null,
    });
    expect(store.transfersFor("repo-1")[0]?.pct).toBe(50);

    await store.cancel("repo-1", "tx-1");
    expect(cancelFileTransferMock).toHaveBeenCalledWith("tx-1");
    expect(store.transfersFor("repo-1")[0]?.cancelling).toBe(true);

    progressHandler!({
      transfer_id: "tx-1",
      repo_id: "repo-1",
      direction: "to_repo",
      phase: "done",
      current_file: "archive.tar.gz",
      bytes_transferred: 100_000_000,
      total_bytes: 100_000_000,
      files_completed: 1,
      total_files: 1,
      pct: 100,
      done: true,
      error: null,
    });
    expect(store.transfersFor("repo-1")).toHaveLength(0);
    store.reset();
  });
});
