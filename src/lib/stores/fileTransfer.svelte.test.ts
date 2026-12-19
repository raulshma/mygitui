import { afterEach, describe, expect, it, vi } from "vitest";
import type { FileTransferProgress } from "$lib/ipc/types";

const clipboardReadFilesMock = vi.fn<() => Promise<string[]>>(async () => []);
const clipboardWriteFilesMock = vi.fn<(paths: string[]) => Promise<boolean>>(
  async () => true,
);
const cancelFileTransferMock = vi.fn<
  (transferId: string, repoId?: string) => Promise<boolean>
>(async () => true);
const setPausedMock = vi.fn<
  (transferId: string, paused: boolean, repoId?: string) => Promise<boolean>
>(async () => true);
const setRateLimitMock = vi.fn<
  (transferId: string, bps: number, repoId?: string) => Promise<boolean>
>(async () => true);
let progressHandler: ((event: FileTransferProgress) => void) | null = null;

vi.mock("$lib/ipc/client", () => ({
  clipboardReadFiles: () => clipboardReadFilesMock(),
  clipboardWriteFiles: (paths: string[]) => clipboardWriteFilesMock(paths),
  cancelFileTransfer: (id: string, repoId?: string) => cancelFileTransferMock(id, repoId),
  setFileTransferPaused: (id: string, paused: boolean, repoId?: string) =>
    setPausedMock(id, paused, repoId),
  setFileTransferRateLimit: (id: string, bps: number, repoId?: string) =>
    setRateLimitMock(id, bps, repoId),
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
  setPausedMock.mockReset();
  setPausedMock.mockResolvedValue(true);
  setRateLimitMock.mockReset();
  setRateLimitMock.mockResolvedValue(true);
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
      dest_dir: "",
      created_paths: ["archive.tar.gz"],
    });
    expect(store.transfersFor("repo-1")[0]?.pct).toBe(50);

    await store.cancel("repo-1", "tx-1");
    expect(cancelFileTransferMock).toHaveBeenCalledWith("tx-1", "repo-1");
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
      dest_dir: "",
      created_paths: ["archive.tar.gz"],
    });
    expect(store.transfersFor("repo-1")).toHaveLength(0);
    // The finished transfer is retained in history (global panel).
    expect(store.history).toHaveLength(1);
    expect(store.history[0]?.transfer_id).toBe("tx-1");
    expect(store.allTransfers()).toHaveLength(0);
    store.reset();
  });

  it("shapes a two-leg staged paste onto the destination transfer (0-50 leg A, 50-100 leg B, no double entry)", () => {
    const store = new FileTransferStore();
    store.start();
    // Optimistic destination row, as FilesPanel registers before staging.
    store.beginTransfer("tx-9", "dest-repo", "within_repo", "a.txt", {
      destDir: "sub",
    });
    // Leg A (e.g. Device SFTP export) reports under the HEADLESS SOURCE
    // repo at 0-100% with a terminal done event. Shaping re-addresses
    // it to the destination transfer, scales it into 0-50, and
    // suppresses the terminal event so the row survives into leg B.
    store.setTransferShaping("tx-9", {
      repoId: "dest-repo",
      destDir: "sub",
      createdPaths: ["sub/a.txt"],
      direction: "within_repo",
      pctOffset: 0,
      pctScale: 0.5,
      suppressTerminal: true,
    });
    progressHandler!({
      transfer_id: "tx-9",
      repo_id: "headless-src",
      direction: "from_repo",
      phase: "transferring",
      current_file: "a.txt",
      bytes_transferred: 50,
      total_bytes: 100,
      files_completed: 0,
      total_files: 1,
      pct: 50,
      done: false,
      error: null,
      dest_dir: "/tmp/stage",
      created_paths: ["/tmp/stage/a.txt"],
    });
    // One entry, under the destination repo (not two), at 25%.
    expect(store.allTransfers()).toHaveLength(1);
    expect(store.transfersFor("headless-src")).toHaveLength(0);
    expect(store.transfersFor("dest-repo")[0]?.pct).toBe(25);
    expect(store.transfersFor("dest-repo")[0]?.created_paths).toEqual(["sub/a.txt"]);

    // Leg A's terminal event must not retire the row mid-paste.
    progressHandler!({
      transfer_id: "tx-9",
      repo_id: "headless-src",
      direction: "from_repo",
      phase: "done",
      current_file: "a.txt",
      bytes_transferred: 100,
      total_bytes: 100,
      files_completed: 1,
      total_files: 1,
      pct: 100,
      done: true,
      error: null,
      dest_dir: "/tmp/stage",
      created_paths: ["/tmp/stage/a.txt"],
    });
    expect(store.transfersFor("dest-repo")).toHaveLength(1);
    expect(store.transfersFor("dest-repo")[0]?.pct).toBe(50);

    // Leg B replaces the shaping wholesale: 50-100 into the same row,
    // and its real terminal event finishes the transfer.
    store.setTransferShaping("tx-9", { pctOffset: 50, pctScale: 0.5 });
    progressHandler!({
      transfer_id: "tx-9",
      repo_id: "dest-repo",
      direction: "to_repo",
      phase: "transferring",
      current_file: "a.txt",
      bytes_transferred: 50,
      total_bytes: 100,
      files_completed: 0,
      total_files: 1,
      pct: 50,
      done: false,
      error: null,
      dest_dir: "sub",
      created_paths: ["sub/a.txt"],
    });
    expect(store.transfersFor("dest-repo")[0]?.pct).toBe(75);
    progressHandler!({
      transfer_id: "tx-9",
      repo_id: "dest-repo",
      direction: "to_repo",
      phase: "done",
      current_file: "a.txt",
      bytes_transferred: 100,
      total_bytes: 100,
      files_completed: 1,
      total_files: 1,
      pct: 100,
      done: true,
      error: null,
      dest_dir: "sub",
      created_paths: ["sub/a.txt"],
    });
    expect(store.transfersFor("dest-repo")).toHaveLength(0);
    // Shaping was dropped on the terminal event: a stray late event
    // is no longer rescaled/re-addressed.
    store.applyProgress({
      transfer_id: "tx-9",
      repo_id: "dest-repo",
      direction: "to_repo",
      phase: "transferring",
      current_file: "a.txt",
      bytes_transferred: 1,
      total_bytes: 2,
      files_completed: 0,
      total_files: 1,
      pct: 10,
      done: false,
      error: null,
      dest_dir: "sub",
      created_paths: [],
    });
    expect(store.transfersFor("dest-repo")[0]?.pct).toBe(10);
    store.reset();
  });

  it("marks paused optimistically, preserves it across progress, and rolls back on refusal", async () => {
    const store = new FileTransferStore();
    store.beginTransfer("tx-p", "machine:local", "within_repo", "Copying", {});
    const applied = await store.setPaused("machine:local", "tx-p", true);
    expect(applied).toBe(true);
    expect(setPausedMock).toHaveBeenCalledWith("tx-p", true, "machine:local");
    expect(store.transfersFor("machine:local")[0]?.paused).toBe(true);

    // A progress event while parked keeps the paused flag.
    store.applyProgress({
      transfer_id: "tx-p",
      repo_id: "machine:local",
      direction: "within_repo",
      phase: "transferring",
      current_file: "a.txt",
      bytes_transferred: 1,
      total_bytes: 2,
      files_completed: 0,
      total_files: 1,
      pct: 50,
      done: false,
      error: null,
      dest_dir: "",
      created_paths: [],
    });
    expect(store.transfersFor("machine:local")[0]?.paused).toBe(true);

    // Refusal rolls the optimistic flag back.
    setPausedMock.mockResolvedValueOnce(false);
    const refused = await store.setPaused("machine:local", "tx-p", false);
    expect(refused).toBe(false);
    expect(store.transfersFor("machine:local")[0]?.paused).toBe(true);
    store.reset();
  });

  it("setRateLimit forwards the budget and surfaces refusal/throw (M7)", async () => {
    const store = new FileTransferStore();
    expect(await store.setRateLimit("machine:local", "tx-1", 5_000_000)).toBe(true);
    expect(setRateLimitMock).toHaveBeenCalledWith("tx-1", 5_000_000, "machine:local");
    expect(await store.setRateLimit("machine:local", "tx-1", 0)).toBe(true);
    expect(setRateLimitMock).toHaveBeenLastCalledWith("tx-1", 0, "machine:local");

    setRateLimitMock.mockResolvedValueOnce(false);
    expect(await store.setRateLimit("machine:local", "tx-1", 1000)).toBe(false);

    setRateLimitMock.mockRejectedValueOnce(new Error("boom"));
    expect(await store.setRateLimit("machine:local", "tx-1", 1000)).toBe(false);
  });
});
