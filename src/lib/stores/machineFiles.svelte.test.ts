import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { MachineEntry, MachineRef } from "$lib/machines/types";
import { machineKey } from "$lib/machines/types";

// -- Fake machine filesystems ---------------------------------------------------

type FsMap = Record<string, Record<string, MachineEntry[]>>;

function entry(
  path: string,
  kind: MachineEntry["kind"],
  extra: Partial<MachineEntry> = {},
): MachineEntry {
  return {
    name: path.split("/").pop() ?? path,
    path,
    kind,
    size: kind === "file" ? 10 : null,
    modified_ms: 1000,
    mode: 0o644,
    owner: "u",
    group: "u",
    link_target: null,
    readonly: false,
    ...extra,
  };
}

const LOCAL: MachineRef = { kind: "local" };
const HOST1: MachineRef = { kind: "host", hostId: "h1" };

let fsMap: FsMap;
let statMap: Record<string, MachineEntry>;
let copyCalls: Array<{ sourcePaths: string[]; destDir: string }> = [];
let renameCalls: Array<{ path: string; newPath: string }> = [];
let deleteCalls: string[] = [];
let verifyImpl: (sourcePath: string, destPath: string) => Promise<string[]>;
let copyImpl: ((req: {
  sourcePaths: string[];
  destDir: string;
}) => Promise<{ created_paths: string[]; cancelled: boolean }>) | null = null;

function seed() {
  fsMap = {
    [machineKey(LOCAL)]: {
      "/": [entry("/home", "dir"), entry("/etc", "dir")],
      "/home": [entry("/home/u", "dir")],
      "/home/u": [
        entry("/home/u/a.txt", "file"),
        entry("/home/u/dir", "dir"),
        entry("/home/u/.hidden", "file"),
      ],
      "/home/u/dir": [entry("/home/u/dir/b.txt", "file", { size: 20 })],
    },
    [machineKey(HOST1)]: {
      "/srv": [entry("/srv/a.txt", "file", { size: 99 }), entry("/srv/existing.txt", "file")],
      "/srv/dir": [],
    },
  };
  statMap = {};
  for (const byMachine of Object.values(fsMap)) {
    for (const entries of Object.values(byMachine)) {
      for (const e of entries) statMap[e.path] = e;
    }
  }
  statMap["/"] = entry("/", "dir");
  statMap["/home"] = entry("/home", "dir");
  statMap["/home/u"] = entry("/home/u", "dir");
  statMap["/srv"] = entry("/srv", "dir");
  statMap["/home/u/dir"] = entry("/home/u/dir", "dir");
  copyCalls = [];
  renameCalls = [];
  deleteCalls = [];
  verifyImpl = async () => [];
  copyImpl = null;
}

const listMock = vi.fn(async (ref: MachineRef, path: string) => {
  const key = machineKey(ref);
  const dir = Object.keys(fsMap[key] ?? {}).find((d) => d === path);
  const entries = dir ? (fsMap[key]![dir] ?? []) : undefined;
  if (!entries) throw new Error(`no such directory ${path} on ${key}`);
  return { path, entries: entries.map((e) => ({ ...e })), truncated: false };
});
const statMock = vi.fn(async (_ref: MachineRef, path: string) => {
  const found = statMap[path];
  if (!found) throw new Error(`no such entry ${path}`);
  return { ...found };
});
const homeMock = vi.fn(async (ref: MachineRef) =>
  ref.kind === "host" ? "/srv" : "/home/u",
);
const copyMock = vi.fn(
  async (req: {
    source: MachineRef;
    sourcePaths: string[];
    dest: MachineRef;
    destDir: string;
    transferId?: string;
  }) => {
    copyCalls.push({ sourcePaths: req.sourcePaths, destDir: req.destDir });
    if (copyImpl) return copyImpl(req);
    return {
      created_paths: req.sourcePaths.map(
        (p) => `${req.destDir}/${p.split("/").pop()}`,
      ),
      cancelled: false,
      transfer_id: req.transferId ?? "tx",
      files_transferred: req.sourcePaths.length,
      bytes_transferred: 0,
    };
  },
);
const renameMock = vi.fn(async (_ref: MachineRef, path: string, newPath: string) => {
  renameCalls.push({ path, newPath });
});
const deleteMock = vi.fn(async (_ref: MachineRef, path: string) => {
  deleteCalls.push(path);
});
const verifyMock = vi.fn(
  async (
    _source: MachineRef,
    sourcePath: string,
    _dest: MachineRef,
    destPath: string,
  ) => verifyImpl(sourcePath, destPath),
);
const compressMock = vi.fn(async () => "/home/u/a.zip");
const extractMock = vi.fn(async () => ({ created: [] as string[], skipped: [] as string[] }));

vi.mock("$lib/machines/client", () => ({
  machineList: (ref: MachineRef, path: string) => listMock(ref, path),
  machineStat: (ref: MachineRef, path: string) => statMock(ref, path),
  machineHome: (ref: MachineRef) => homeMock(ref),
  machineCopyEntries: (req: unknown) => copyMock(req as never),
  machineRename: (ref: MachineRef, path: string, newPath: string, overwrite: boolean) =>
    renameMock(ref, path, newPath),
  machineDelete: (ref: MachineRef, path: string) => deleteMock(ref, path),
  verifyCopiedTree: (
    source: MachineRef,
    sourcePath: string,
    dest: MachineRef,
    destPath: string,
  ) => verifyMock(source, sourcePath, dest, destPath),
  machineCompress: () => compressMock(),
  machineExtract: () => extractMock(),
  machineHash: async () => "0".repeat(64),
  walkMachineFiles: async () => [],
  machineRead: async () => new Uint8Array(),
  machineWrite: async () => entry("/x", "file"),
  machineCreate: async () => undefined,
  machineChmod: async () => 1,
  machineSetReadonly: async () => 1,
  machineArchiveList: async () => [],
}));

vi.mock("$lib/ipc/client", () => ({
  clipboardReadFiles: async () => [],
  clipboardWriteFiles: async () => true,
  deleteEntry: async () => ({}),
  cancelFileTransfer: async () => true,
  setFileTransferPaused: async () => true,
}));

vi.mock("$lib/events/repoEvents", () => ({
  onFileTransferProgress: () => () => undefined,
}));

import { MachineFilesStore } from "./machineFiles.svelte";
import { fileTransferStore } from "./fileTransfer.svelte";
import { machineFilesPrefs } from "./machineFilesPrefs.svelte";

beforeEach(() => {
  seed();
  vi.clearAllMocks();
  machineFilesPrefs.setPane("left", {
    machine: { kind: "local" },
    path: "",
    sortKey: "name",
    sortDesc: false,
    showHidden: true,
  });
  machineFilesPrefs.setPane("right", {
    machine: { kind: "host", hostId: "h1" },
    path: "",
    sortKey: "name",
    sortDesc: false,
    showHidden: true,
  });
  machineFilesPrefs.setCollapsed("none");
});

afterEach(() => {
  vi.clearAllMocks();
});

async function loadedStore(): Promise<MachineFilesStore> {
  const store = new MachineFilesStore();
  store.machines = [
    { ref: LOCAL, label: "This machine", detail: null, online: true, readonly: false },
    { ref: HOST1, label: "Host One", detail: null, online: true, readonly: false },
  ];
  await store.navigate("left", LOCAL, "/home/u");
  await store.navigate("right", HOST1, "/srv");
  return store;
}

describe("MachineFilesStore panes", () => {
  it("loads listings dirs-first and filters hidden by toggle", async () => {
    const store = await loadedStore();
    const pane = store.pane("left");
    // Folders first, then alphabetical (.hidden < a.txt).
    expect(pane.entries.map((e) => e.name)).toEqual(["dir", ".hidden", "a.txt"]);
    store.setShowHidden("left", false);
    expect(store.pane("left").entries.map((e) => e.name)).toEqual(["dir", "a.txt"]);
  });

  it("selection supports toggle, range, and select-all-visible", async () => {
    const store = await loadedStore();
    store.selectPath("left", "/home/u/a.txt", "set");
    expect(store.pane("left").selection).toEqual(["/home/u/a.txt"]);
    store.selectPath("left", "/home/u/dir", "toggle");
    expect(store.pane("left").selection).toContain("/home/u/dir");
    store.selectPath("left", "/home/u/dir", "toggle");
    expect(store.pane("left").selection).toEqual(["/home/u/a.txt"]);
    // Range from the anchor entry to the last visible entry.
    const visible = store.pane("left").entries;
    store.selectPath("left", visible[0]!.path, "set");
    store.selectPath("left", visible[visible.length - 1]!.path, "range");
    expect(store.pane("left").selection.length).toBe(visible.length);
    store.clearSelection("left");
    store.selectAllVisible("left");
    expect(store.pane("left").selection.length).toBe(3);
  });

  it("goParent climbs above home to the filesystem root, then stops", async () => {
    const store = await loadedStore();
    expect(store.pane("left").path).toBe("/home/u");
    await store.goParent("left");
    expect(store.pane("left").path).toBe("/home");
    await store.goParent("left");
    expect(store.pane("left").path).toBe("/");
    // At the root, Up is a no-op (parent of "/" is "/").
    await store.goParent("left");
    expect(store.pane("left").path).toBe("/");
    // And the root listing is navigable from a fresh jump, too.
    await store.navigate("left", LOCAL, "/");
    expect(store.pane("left").entries.map((e) => e.name)).toEqual(["etc", "home"]);
  });

  it("search finds names recursively in the pane folder only", async () => {
    const store = await loadedStore();
    await store.search("left", "b.txt");
    expect(store.pane("left").searchResults?.map((e) => e.path)).toEqual(["/home/u/dir/b.txt"]);
    store.clearSearch("left");
    expect(store.pane("left").searchResults).toBeNull();
  });

  it("planCopy reports existing names and intra-batch duplicates", async () => {
    const store = await loadedStore();
    const plan = await store.planCopy(["/home/u/a.txt", "/home/u/dir/a.txt"], HOST1, "/srv");
    expect(plan.destDir).toBe("/srv");
    expect(plan.conflicts.map((c) => c.path)).toEqual(["/home/u/a.txt", "/home/u/dir/a.txt"]);
    const clean = await store.planCopy(["/home/u/dir/b.txt"], HOST1, "/srv");
    expect(clean.conflicts).toEqual([]);
  });
});

describe("MachineFilesStore transfers", () => {
  it("copy verifies then reports created; source retained on copy", async () => {
    const store = await loadedStore();
    const result = await store.executeCopy({
      source: LOCAL,
      sourcePaths: ["/home/u/a.txt"],
      dest: HOST1,
      destDir: "/srv",
      operation: "copy",
    });
    expect(result.failed).toEqual([]);
    expect(result.created).toEqual(["/srv/a.txt"]);
    expect(deleteCalls).toEqual([]);
    expect(store.jobResults[Object.keys(store.jobResults)[0]!]?.created).toEqual(["/srv/a.txt"]);
  });

  it("cut deletes the source only after verification passes", async () => {
    const store = await loadedStore();
    const result = await store.executeCopy({
      source: LOCAL,
      sourcePaths: ["/home/u/a.txt"],
      dest: HOST1,
      destDir: "/srv",
      operation: "cut",
    });
    expect(result.created).toHaveLength(1);
    expect(deleteCalls).toEqual(["/home/u/a.txt"]);
  });

  it("verification mismatch marks failed without deleting source or destination", async () => {
    const store = await loadedStore();
    verifyImpl = async () => ["a.txt"];
    const result = await store.executeCopy({
      source: LOCAL,
      sourcePaths: ["/home/u/a.txt"],
      dest: HOST1,
      destDir: "/srv",
      operation: "cut",
    });
    expect(result.created).toEqual([]);
    expect(result.failed[0]?.error).toContain("Verification failed");
    expect(result.failed[0]?.error).toContain("retained for inspection");
    expect(deleteCalls).toEqual([]);
  });

  it("skip decision excludes the entry without copying", async () => {
    const store = await loadedStore();
    const result = await store.executeCopy({
      source: LOCAL,
      sourcePaths: ["/home/u/a.txt", "/home/u/dir/b.txt"],
      dest: HOST1,
      destDir: "/srv",
      operation: "copy",
      decisions: new Map([["/home/u/a.txt", "skip" as const]]),
    });
    expect(result.skipped).toEqual(["a.txt"]);
    expect(copyCalls).toHaveLength(1);
    expect(copyCalls[0]?.sourcePaths).toEqual(["/home/u/dir/b.txt"]);
  });

  it("same-machine move uses rename, not copy", async () => {
    const store = await loadedStore();
    const result = await store.moveEntries({
      source: LOCAL,
      sourcePaths: ["/home/u/a.txt"],
      dest: LOCAL,
      destDir: "/home/u/dir",
    });
    expect(result.created).toEqual(["/home/u/dir/a.txt"]);
    expect(renameCalls).toEqual([{ path: "/home/u/a.txt", newPath: "/home/u/dir/a.txt" }]);
    expect(copyCalls).toEqual([]);
  });

  it("same-destination transfers serialize through the queue", async () => {
    const store = await loadedStore();
    store.transferConcurrency = 2;
    let releaseFirst: (() => void) | null = null;
    let callCount = 0;
    copyImpl = async (req) => {
      callCount += 1;
      if (callCount === 1) {
        await new Promise<void>((r) => (releaseFirst = r));
      }
      return {
        created_paths: req.sourcePaths.map((p) => `${req.destDir}/${p.split("/").pop()}`),
        cancelled: false,
      };
    };
    const first = store.executeCopy({
      source: LOCAL,
      sourcePaths: ["/home/u/a.txt"],
      dest: HOST1,
      destDir: "/srv",
      operation: "copy",
    });
    const second = store.executeCopy({
      source: LOCAL,
      sourcePaths: ["/home/u/dir/b.txt"],
      dest: HOST1,
      destDir: "/srv",
      operation: "copy",
    });
    // Let the first job enter its copy lane; the second must wait
    // (same destination key) despite concurrency 2.
    await vi.waitFor(() => expect(callCount).toBe(1));
    await new Promise((r) => setTimeout(r, 30));
    expect(callCount).toBe(1);
    releaseFirst!();
    await Promise.all([first, second]);
    expect(callCount).toBe(2);
  });

  it("browser lane: setRateLimitMachineTransfer writes the row budget the pacer reads (M7)", async () => {
    const store = new MachineFilesStore();
    const repoKey = "machine:local";
    fileTransferStore.beginTransfer("tx-rate", repoKey, "within_repo", "Copying", {});
    try {
      // Unknown transfer refuses (no silent no-op success).
      expect(await store.setRateLimitMachineTransfer(repoKey, "tx-missing", 1000)).toBe(false);
      expect(await store.setRateLimitMachineTransfer(repoKey, "tx-rate", 5_000_000)).toBe(true);
      expect(
        fileTransferStore.transfersFor(repoKey).find((t) => t.transfer_id === "tx-rate")
          ?.rateLimitBps,
      ).toBe(5_000_000);
      // Progress events preserve the row budget (like paused).
      fileTransferStore.applyProgress({
        transfer_id: "tx-rate",
        repo_id: repoKey,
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
      expect(
        fileTransferStore.transfersFor(repoKey).find((t) => t.transfer_id === "tx-rate")
          ?.rateLimitBps,
      ).toBe(5_000_000);
      // Clearing back to unlimited is a normal write, not a refusal.
      expect(await store.setRateLimitMachineTransfer(repoKey, "tx-rate", 0)).toBe(true);
      expect(
        fileTransferStore.transfersFor(repoKey).find((t) => t.transfer_id === "tx-rate")
          ?.rateLimitBps,
      ).toBe(0);
    } finally {
      fileTransferStore.reset();
    }
  });
});
