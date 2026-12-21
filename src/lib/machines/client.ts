/**
 * Machine-files lane client (ADR 0011): routes one operation to the
 * right backend by {@link MachineRef} —
 *  - Local/Device: Tauri commands in the Client process
 *    (`$lib/ipc/client` machine_* wrappers, Rust `machine_files.rs`).
 *    Desktop-only (a browser Client has no local filesystem/SFTP).
 *  - Paired Host: sessionless daemon ops (`host.machine*`,
 *    capability `host.machineFiles.v1`) over `protocolRequest`, which
 *    works from desktop and browser Clients alike.
 *
 * Copy routing (`machineCopyEntries`) composes the existing
 * transfer engines: direct lanes where both ends share a process
 * (local↔local, local↔Device, Device↔Device), the Host file relay
 * for Host legs, and Client-temp staging for cross-machine pairs
 * with no direct lane (Device↔Host, Host↔Host). Returned
 * `created_paths` are normalized to absolute paths on the
 * destination Machine.
 */

import { tempDir } from "@tauri-apps/api/path";
import { bytesFromBase64 as decodeB64, bytesToBase64 as encodeB64 } from "$lib/base64";
import { isTauri } from "$lib/entry/dragdrop";
import {
  hostRelayExport,
  hostRelayImport,
  machineArchiveCreate,
  machineArchiveExtract,
  machineArchiveList as machineArchiveListLocal,
  machineAclApply as machineAclApplyLocal,
  machineAclList as machineAclListLocal,
  machineAclRemove as machineAclRemoveLocal,
  machineChmod as machineChmodLocal,
  machineCopyDeviceToDevice,
  machineCopyLocal,
  machineCreateEntry as machineCreateLocal,
  machineDeleteEntry as machineDeleteLocal,
  machineDownloadFromDevice,
  machineHashFile as machineHashLocal,
  machineHomeDir as machineHomeLocal,
  machineListDir as machineListLocal,
  machineReadFile as machineReadLocal,
  machineReadRange as machineReadRangeLocal,
  machineRenameEntry as machineRenameLocal,
  machineSetReadonly as machineSetReadonlyLocal,
  machineStat as machineStatLocal,
  machineUploadToDevice,
  machineWriteFile as machineWriteLocal,
  stagingCleanupDir,
} from "$lib/ipc/client";
import { hostRemovePath, protocolRequest } from "$lib/ipc/hosts";
import type {
  ConflictPolicy,
  FileTransferDirection,
  FileTransferResult,
  MachineAclEntry,
  MachineDirListing,
  MachineEntryInfo,
  MachineTarget,
} from "$lib/ipc/types";
import {
  copyNameFor,
  machineBasename,
  machineDirname,
  machineJoin,
  machineKey,
  sameMachine,
  type MachineEntry,
  type MachineRef,
} from "./types";

/** Read cap shared with the backend lanes (editor gate is 20 MiB). */
export const MACHINE_READ_CAP = 32 * 1024 * 1024;
const HOST_CHUNK = 1024 * 1024;

function desktopLaneError(): Error {
  return new Error(
    "This Machine lane needs the desktop app — a browser Client has no local filesystem to stage through. Open mygitui on this machine and retry.",
  );
}

function assertDesktop(ref: MachineRef): void {
  if (ref.kind !== "host" && !isTauri()) throw desktopLaneError();
}

function targetOf(ref: MachineRef): MachineTarget {
  switch (ref.kind) {
    case "local":
      return { kind: "local" };
    case "device":
      return { kind: "device", deviceId: ref.deviceId };
    case "host":
      throw new Error("host machines use daemon ops, not Client commands");
  }
}

// Entries cross the wire as generated `MachineEntryInfo` (snake_case
// end to end) — no FE-side field mapping anywhere in this layer.

// -- base64 helpers (chunk-safe) ----------------------------------------------

// -- Host capability gate --------------------------------------------------------

const capableHosts = new Set<string>();

async function ensureHostMachineFiles(hostId: string): Promise<void> {
  if (capableHosts.has(hostId)) return;
  const info = (await protocolRequest(hostId, "host.info", {})) as {
    capabilities?: string[];
  } | null;
  const caps = Array.isArray(info?.capabilities) ? info.capabilities : [];
  if (!caps.includes("host.machineFiles.v1")) {
    throw new Error(
      "Update mygitui on that Host to use Machine files (host.machineFiles.v1 is missing).",
    );
  }
  capableHosts.add(hostId);
}

async function hostOp(
  hostId: string,
  op: string,
  params: Record<string, unknown>,
): Promise<unknown> {
  await ensureHostMachineFiles(hostId);
  return protocolRequest(hostId, op, params);
}

/**
 * Routes one lane op: paired-Host daemon op vs Client-process
 * command, with the desktop assert in one place.
 */
async function route<T>(
  ref: MachineRef,
  local: (target: MachineTarget) => Promise<T>,
  host: (hostId: string) => Promise<T>,
): Promise<T> {
  assertDesktop(ref);
  if (ref.kind === "host") return host(ref.hostId);
  return local(targetOf(ref));
}

// -- Lane operations -----------------------------------------------------------

/** Home directory path on a Machine (`""` listings resolve here). */
export async function machineHome(ref: MachineRef): Promise<string> {
  return route(
    ref,
    (t) => machineHomeLocal(t),
    async (hostId) =>
      ((await hostOp(hostId, "host.machineHomeDir", {})) as { path: string } | null)?.path ?? "",
  );
}

/** One directory level on a Machine. */
export async function machineList(
  ref: MachineRef,
  path: string,
): Promise<{ path: string; entries: MachineEntry[]; truncated: boolean }> {
  return route(
    ref,
    (t) => machineListLocal(t, path),
    async (hostId) => (await hostOp(hostId, "host.machineListDir", { path })) as MachineDirListing,
  );
}

/** Stat one entry on a Machine. */
export async function machineStat(ref: MachineRef, path: string): Promise<MachineEntry> {
  return route(
    ref,
    (t) => machineStatLocal(t, path),
    async (hostId) => (await hostOp(hostId, "host.machineStat", { path })) as MachineEntryInfo,
  );
}

/** SHA-256 hex of one file on a Machine (streamed backend-side). */
export async function machineHash(ref: MachineRef, path: string): Promise<string> {
  return route(
    ref,
    (t) => machineHashLocal(t, path),
    async (hostId) => {
      const result = (await hostOp(hostId, "host.machineHash", { path })) as {
        sha256: string;
      } | null;
      if (!result?.sha256) throw new Error(`hash failed for ${path}`);
      return result.sha256;
    },
  );
}

/** Reads one file's bytes (Host lane chunk-loops the relay read op). */
export async function machineRead(ref: MachineRef, path: string): Promise<Uint8Array> {
  assertDesktop(ref);
  if (ref.kind === "host") {
    await ensureHostMachineFiles(ref.hostId);
    const parts: Uint8Array[] = [];
    let total = 0;
    let offset = 0;
    for (;;) {
      const result = (await protocolRequest(ref.hostId, "host.readFileChunk", {
        path,
        offset,
        length: HOST_CHUNK,
      })) as { contentB64: string; size: number } | null;
      const bytes = decodeB64(result?.contentB64 ?? "");
      if (bytes.length === 0) break;
      total += bytes.length;
      if (total > MACHINE_READ_CAP) {
        throw new Error(`${path} exceeds the ${MACHINE_READ_CAP / 1024 / 1024} MiB read cap`);
      }
      parts.push(bytes);
      offset += bytes.length;
      if (result && offset >= result.size) break;
    }
    const out = new Uint8Array(total);
    let at = 0;
    for (const p of parts) {
      out.set(p, at);
      at += p.length;
    }
    return out;
  }
  return new Uint8Array(await machineReadLocal(targetOf(ref), path));
}

/**
 * At most `length` bytes of one Machine file from `offset`
 * (`machine_read_range`, ADR 0020): the hex fallback's page, and the only
 * read for content over the read cap. `length` is clamped by the lane
 * (1 MiB on a Host); an offset at or past the end yields empty bytes.
 */
export async function machineReadRange(
  ref: MachineRef,
  path: string,
  offset: number,
  length: number,
): Promise<Uint8Array> {
  assertDesktop(ref);
  if (ref.kind === "host") {
    const result = (await hostOp(ref.hostId, "host.readFileChunk", {
      path,
      offset,
      length: Math.min(Math.max(0, length), HOST_CHUNK),
    })) as { contentB64: string; size: number } | null;
    return decodeB64(result?.contentB64 ?? "");
  }
  return new Uint8Array(
    await machineReadRangeLocal(targetOf(ref), path, offset, length),
  );
}

/**
 * Editor-style write with mtime guard. Host lane writes a temp
 * sibling through relay chunks, then `host.machineCommitWrite`
 * lands it atomically after the guard check.
 */
export async function machineWrite(
  ref: MachineRef,
  path: string,
  bytes: Uint8Array,
  expectedMtimeMs: number | null,
  mode: number | null,
): Promise<MachineEntry> {
  assertDesktop(ref);
  if (ref.kind === "host") {
    await ensureHostMachineFiles(ref.hostId);
    const dir = machineDirname(path) || "/";
    const name = machineBasename(path) || "file";
    const rand = `${Date.now().toString(36)}${Math.floor(Math.random() * 1e6).toString(36)}`;
    const temp = machineJoin(dir, `.${name}.mygitui-tmp-${rand}`);
    try {
      for (let offset = 0; ; offset += HOST_CHUNK) {
        const slice = bytes.subarray(offset, offset + HOST_CHUNK);
        await protocolRequest(ref.hostId, "host.writeFileChunk", {
          path: temp,
          offset,
          contentB64: encodeB64(slice),
          createParents: true,
          truncate: offset === 0,
          mode: null,
        });
        if (offset + HOST_CHUNK >= bytes.length) break;
        if (bytes.length === 0) break;
      }
      const result = await hostOp(ref.hostId, "host.machineCommitWrite", {
        tempPath: temp,
        destPath: path,
        expectedMtimeMs,
        mode,
      });
      return result as MachineEntryInfo;
    } catch (err) {
      await hostRemovePath(ref.hostId, temp, false).catch(() => undefined);
      throw err;
    }
  }
  return machineWriteLocal(targetOf(ref), path, encodeB64(bytes), expectedMtimeMs, mode);
}

/** Creates an empty file or folder (parents created). */
export async function machineCreate(
  ref: MachineRef,
  path: string,
  kind: "file" | "dir",
): Promise<void> {
  await route(
    ref,
    (t) => machineCreateLocal(t, path, kind),
    async (hostId) => {
      await hostOp(hostId, "host.machineCreateEntry", { path, kind });
    },
  );
}

/** Renames/moves one entry on a Machine. */
export async function machineRename(
  ref: MachineRef,
  path: string,
  newPath: string,
  overwrite: boolean,
): Promise<void> {
  await route(
    ref,
    (t) => machineRenameLocal(t, path, newPath, overwrite),
    async (hostId) => {
      await hostOp(hostId, "host.machineRename", { path, newPath, overwrite });
    },
  );
}

/** Deletes a file/symlink, or a folder tree when `recursive`. */
export async function machineDelete(
  ref: MachineRef,
  path: string,
  recursive: boolean,
): Promise<void> {
  await route(
    ref,
    (t) => machineDeleteLocal(t, path, recursive),
    async (hostId) => {
      await hostOp(hostId, "host.machineDelete", { path, recursive });
    },
  );
}

/** POSIX mode edit (recursive optional). Returns changed entries. */
export async function machineChmod(
  ref: MachineRef,
  path: string,
  mode: number,
  recursive: boolean,
): Promise<number> {
  return route(
    ref,
    (t) => machineChmodLocal(t, path, mode, recursive),
    async (hostId) =>
      ((await hostOp(hostId, "host.machineChmod", { path, mode, recursive })) as {
        changed?: number;
      } | null)?.changed ?? 0,
  );
}

/** Read-only toggle (recursive optional). Returns changed entries. */
export async function machineSetReadonly(
  ref: MachineRef,
  path: string,
  readonly: boolean,
  recursive: boolean,
): Promise<number> {
  return route(
    ref,
    (t) => machineSetReadonlyLocal(t, path, readonly, recursive),
    async (hostId) =>
      ((await hostOp(hostId, "host.machineSetReadonly", { path, readonly, recursive })) as {
        changed?: number;
      } | null)?.changed ?? 0,
  );
}

/** Windows ACL entries on a Machine (error on POSIX Machines). */
export async function machineAclList(ref: MachineRef, path: string): Promise<MachineAclEntry[]> {
  return route(
    ref,
    (t) => machineAclListLocal(t, path),
    async (hostId) =>
      ((await hostOp(hostId, "host.machineAclList", { path })) as {
        entries?: MachineAclEntry[];
      } | null)?.entries ?? [],
  );
}

/** Grants/denies a principal (Windows icacls, recursive optional). */
export async function machineAclApply(
  ref: MachineRef,
  path: string,
  principal: string,
  rights: string,
  deny: boolean,
  recursive: boolean,
): Promise<number> {
  return route(
    ref,
    (t) => machineAclApplyLocal(t, path, principal, rights, deny, recursive),
    async (hostId) =>
      ((await hostOp(hostId, "host.machineAclApply", {
        path,
        principal,
        rights,
        deny,
        recursive,
      })) as { changed?: number } | null)?.changed ?? 0,
  );
}

/** Removes a principal's allow/deny entries (Windows icacls). */
export async function machineAclRemove(
  ref: MachineRef,
  path: string,
  principal: string,
  deny: boolean,
  recursive: boolean,
): Promise<number> {
  return route(
    ref,
    (t) => machineAclRemoveLocal(t, path, principal, deny, recursive),
    async (hostId) =>
      ((await hostOp(hostId, "host.machineAclRemove", {
        path,
        principal,
        deny,
        recursive,
      })) as { changed?: number } | null)?.changed ?? 0,
  );
}

// -- Recursive walk + verification ----------------------------------------------

/** Depth cap for tree walks (real folder trees stay far below this). */
export const MACHINE_WALK_MAX_DEPTH = 64;
/** Entry cap for tree walks — verification of a bigger tree is refused honestly. */
export const MACHINE_WALK_MAX_ENTRIES = 100_000;

/**
 * Every file under `path` on a Machine (symlinks to files resolve as
 * leaves; symlinked dirs are walked through). Used for hash
 * verification and recursive size/counts.
 *
 * Bounded and loop-safe: an index-pointer queue (no `shift()`), paths
 * deduped at enqueue time, and depth/entry caps — a symlinked-dir
 * loop (`link -> parent`) expands through ever-new lexical paths, so
 * without caps it would spin (and balloon memory) forever instead of
 * failing fast with a descriptive error.
 */
export async function walkMachineFiles(ref: MachineRef, path: string): Promise<string[]> {
  const out: string[] = [];
  const seen = new Set<string>([path]);
  const queue: Array<{ path: string; depth: number }> = [{ path, depth: 0 }];
  let head = 0;
  while (head < queue.length) {
    const next = queue[head++]!;
    if (next.depth > MACHINE_WALK_MAX_DEPTH) {
      throw new Error(`folder tree deeper than ${MACHINE_WALK_MAX_DEPTH} levels at ${next.path}`);
    }
    const info = await machineStat(ref, next.path);
    let listing: Awaited<ReturnType<typeof machineList>> | null = null;
    if (info.kind === "dir") {
      listing = await machineList(ref, next.path);
    } else if (info.kind === "symlink") {
      // A symlink to a directory walks as a tree (materialized on
      // copy); a symlink to a file is a leaf. Listing decides.
      try {
        listing = await machineList(ref, next.path);
      } catch {
        listing = null;
      }
    }
    if (listing !== null) {
      for (const e of listing.entries) {
        if (seen.has(e.path)) continue;
        seen.add(e.path);
        if (seen.size > MACHINE_WALK_MAX_ENTRIES) {
          throw new Error(
            `folder tree exceeds ${MACHINE_WALK_MAX_ENTRIES} entries at ${next.path} — walk a subfolder instead`,
          );
        }
        queue.push({ path: e.path, depth: next.depth + 1 });
      }
    } else {
      out.push(next.path);
    }
  }
  return out;
}

function relUnder(root: string, path: string): string {
  const cleanRoot = root.replace(/[\\/]+$/, "");
  if (path === cleanRoot) return "";
  const prefix = cleanRoot + (cleanRoot.includes("\\") && !cleanRoot.includes("/") ? "\\" : "/");
  return path.startsWith(prefix) ? path.slice(prefix.length) : machineBasename(path);
}

/**
 * Verifies a copied tree pair: walks both trees, hashes every pair by
 * relative path, returns the relative paths that mismatch (missing,
 * extra, or digest-different). Empty = verified.
 */
export async function verifyCopiedTree(
  source: MachineRef,
  sourcePath: string,
  dest: MachineRef,
  destPath: string,
): Promise<string[]> {
  const [srcFiles, dstFiles] = await Promise.all([
    walkMachineFiles(source, sourcePath),
    walkMachineFiles(dest, destPath),
  ]);
  const srcByRel = new Map(srcFiles.map((p) => [relUnder(sourcePath, p), p]));
  const dstByRel = new Map(dstFiles.map((p) => [relUnder(destPath, p), p]));
  const mismatches: string[] = [];
  const pairs: Array<[string, string, string]> = [];
  for (const [rel, srcPath] of srcByRel) {
    const dstPath = dstByRel.get(rel);
    if (!dstPath) {
      mismatches.push(rel || machineBasename(sourcePath));
      continue;
    }
    pairs.push([rel, srcPath, dstPath]);
  }
  // Bounded fan-out: hashing a large tree must not open unbounded
  // parallel protocol requests (memory/storm), in source order.
  const HASH_CONCURRENCY = 8;
  for (let i = 0; i < pairs.length; i += HASH_CONCURRENCY) {
    const batch = pairs.slice(i, i + HASH_CONCURRENCY);
    const settled = await Promise.all(
      batch.map(async ([, srcPath, dstPath]) => {
        const [a, b] = await Promise.all([
          machineHash(source, srcPath),
          machineHash(dest, dstPath),
        ]);
        return a === b ? null : srcPath;
      }),
    );
    for (let j = 0; j < settled.length; j++) {
      if (settled[j] !== null) mismatches.push(batch[j]![0] || machineBasename(sourcePath));
    }
  }
  for (const rel of dstByRel.keys()) {
    if (!srcByRel.has(rel)) mismatches.push(rel || machineBasename(destPath));
  }
  return mismatches;
}

// -- Copy routing -----------------------------------------------------------------

export interface MachineCopyRequest {
  source: MachineRef;
  sourcePaths: string[];
  dest: MachineRef;
  destDir: string;
  transferId: string;
  conflictPolicy: ConflictPolicy;
  /** Synthetic repo key for progress events (destination machine key). */
  repoId: string;
  direction: FileTransferDirection;
  /** Skip `.git` trees on relay legs (repo-bound copies pass true). */
  skipGit?: boolean;
  /** Called before each leg (1-based) so callers can shape progress. */
  onLeg?: (leg: number, legs: number) => void;
  /**
   * Progress sink for lanes with no backend registry (browser
   * host→host streaming): the caller applies these as synthetic
   * transfer-progress events.
   */
  onProgress?: (p: {
    currentFile: string;
    bytesTransferred: number;
    totalBytes: number;
    filesCompleted: number;
    totalFiles: number;
    pct: number | null;
  }) => void;
  /** Browser-lane cooperative cancel poll (checked between chunks). */
  shouldCancel?: () => boolean;
  /** Browser-lane pause wait (checked between chunks). */
  waitWhilePaused?: () => Promise<void>;
  /**
   * Browser-lane bandwidth pacing (M7): awaited after each landed
   * chunk with its byte count; the caller parks to the configured
   * budget (see TransferPacer). Absent = unlimited.
   */
  waitForBandwidth?: (chunkBytes: number) => Promise<void>;
}

async function stagingDir(transferId: string): Promise<string> {
  if (!isTauri()) throw desktopLaneError();
  const base = (await tempDir()).replace(/[\\/]+$/, "");
  return `${base}/mygitui-paste-${transferId}`;
}

function normalizeCreated(
  result: FileTransferResult,
  dest: MachineRef,
  destDir: string,
): FileTransferResult {
  if (dest.kind === "local") return result;
  const created = result.created_paths.map((p) => {
    if (dest.kind === "device") {
      return p.startsWith("/") ? p : `/${p.replace(/^\/+/, "")}`;
    }
    // Host relay import reports paths relative to the dest dir.
    const rel = p.replace(/^\/+/, "");
    return machineJoin(destDir, rel);
  });
  return { ...result, created_paths: created };
}

interface HostScanEntry {
  path: string;
  isDir: boolean;
  size: number;
  mode: number | null;
  modifiedMs: number;
}

/**
 * Browser host→host copy (Q16): streams chunks through this Client
 * (readFileChunk on the source Host, writeFileChunk to a temp
 * sibling on the destination Host, atomic rename via
 * `host.machineRename`) with partial-resume, pause/cancel polls, and
 * progress reported through {@link MachineCopyRequest.onProgress}.
 * Desktop Clients use the Rust relay engines instead.
 */
async function copyHostToHostBrowser(req: MachineCopyRequest): Promise<FileTransferResult> {
  const src = req.source as { kind: "host"; hostId: string };
  const dst = req.dest as { kind: "host"; hostId: string };
  await ensureHostMachineFiles(src.hostId);
  await ensureHostMachineFiles(dst.hostId);

  const scans: Array<{ top: string; entries: HostScanEntry[] }> = [];
  let totalBytes = 0;
  let totalFiles = 0;
  for (const top of req.sourcePaths) {
    const result = (await protocolRequest(src.hostId, "host.scanPaths", {
      paths: [top],
      skipGit: req.skipGit ?? false,
    })) as { entries?: HostScanEntry[] } | null;
    const entries = result?.entries ?? [];
    for (const e of entries) {
      if (!e.isDir) {
        totalFiles += 1;
        totalBytes += e.size;
      }
    }
    scans.push({ top, entries });
  }

  const destListing = (await hostOp(dst.hostId, "host.machineListDir", {
    path: req.destDir,
  })) as MachineDirListing;
  const reserved = new Set(destListing.entries.map((e) => e.name));

  const created: string[] = [];
  let bytesDone = 0;
  let filesDone = 0;
  let cancelled = false;
  const emit = (currentFile: string) =>
    req.onProgress?.({
      currentFile,
      bytesTransferred: bytesDone,
      totalBytes,
      filesCompleted: filesDone,
      totalFiles,
      pct: totalBytes > 0 ? (bytesDone / totalBytes) * 100 : totalFiles > 0 ? (filesDone / totalFiles) * 100 : 0,
    });

  outer: for (const scan of scans) {
    if (req.shouldCancel?.()) {
      cancelled = true;
      break;
    }
    const topName = machineBasename(scan.top);
    const topEntry = scan.entries.find((e) => e.path === scan.top);
    let finalName = topName;
    if (reserved.has(topName)) {
      if (req.conflictPolicy === "skip") continue;
      if (req.conflictPolicy === "fail") {
        throw new Error(`\`${topName}\` already exists at destination`);
      }
      if (req.conflictPolicy === "rename") {
        finalName = copyNameFor(topName, topEntry?.isDir ? "dir" : "file", (n) => reserved.has(n));
      }
    }
    reserved.add(finalName);

    for (const entry of scan.entries) {
      if (req.shouldCancel?.()) {
        cancelled = true;
        break outer;
      }
      const rel = relUnder(scan.top, entry.path);
      const destFinal = rel
        ? machineJoin(machineJoin(req.destDir, finalName), rel)
        : machineJoin(req.destDir, finalName);
      if (entry.isDir) {
        try {
          await hostOp(dst.hostId, "host.machineCreateEntry", { path: destFinal, kind: "dir" });
        } catch (err) {
          // Overwrite merges into an existing folder: already-exists is success.
          if (!String(err).includes("already exists")) throw err;
        }
        continue;
      }
      const tmp = machineJoin(
        machineDirname(destFinal),
        `.${machineBasename(destFinal)}.mygitui-partial-${entry.size}-${entry.modifiedMs}`,
      );
      let resume = 0;
      try {
        const st = (await hostOp(dst.hostId, "host.machineStat", { path: tmp })) as MachineEntryInfo;
        if (st.size !== null && st.size <= entry.size) resume = st.size;
        else await hostRemovePath(dst.hostId, tmp, false).catch(() => undefined);
      } catch {
        resume = 0;
      }
      let offset = resume;
      bytesDone += resume;
      emit(entry.path);
      for (;;) {
        await req.waitWhilePaused?.();
        if (req.shouldCancel?.()) {
          await hostRemovePath(dst.hostId, tmp, false).catch(() => undefined);
          cancelled = true;
          break outer;
        }
        const chunk = (await protocolRequest(src.hostId, "host.readFileChunk", {
          path: entry.path,
          offset,
          length: HOST_CHUNK,
        })) as { contentB64: string; size: number } | null;
        const b64 = chunk?.contentB64 ?? "";
        if (!b64) break;
        const bytes = decodeB64(b64);
        if (bytes.length === 0) break;
        await protocolRequest(dst.hostId, "host.writeFileChunk", {
          path: tmp,
          offset,
          contentB64: b64,
          createParents: true,
          truncate: offset === 0 && resume === 0,
          mode: entry.mode,
        });
        offset += bytes.length;
        bytesDone += bytes.length;
        emit(entry.path);
        await req.waitForBandwidth?.(bytes.length);
      }
      // Verify-before-land (browser lane has no engine to do it).
      const srcHash = await machineHash(src, entry.path);
      const tmpHash = await machineHash(dst, tmp);
      if (srcHash !== tmpHash) {
        await hostRemovePath(dst.hostId, tmp, false).catch(() => undefined);
        throw new Error(
          `verification failed for ${entry.path}: SHA-256 mismatch (source ${srcHash} != destination ${tmpHash})`,
        );
      }
      await hostOp(dst.hostId, "host.machineRename", {
        path: tmp,
        newPath: destFinal,
        overwrite: req.conflictPolicy === "overwrite",
      });
      filesDone += 1;
      emit(entry.path);
    }
    created.push(machineJoin(req.destDir, finalName));
  }

  return {
    transfer_id: req.transferId,
    created_paths: created,
    files_transferred: filesDone,
    bytes_transferred: bytesDone,
    cancelled,
  };
}

/**
 * Copies `sourcePaths` from one Machine to a folder on another (or
 * the same) Machine through the existing transfer engines, staging
 * through Client temp where no direct lane exists. See header.
 */
export async function machineCopyEntries(req: MachineCopyRequest): Promise<FileTransferResult> {
  const { source, dest, destDir, transferId, conflictPolicy, repoId, direction } = req;
  const skipGit = req.skipGit ?? false;
  const leg = (n: number, legs: number) => req.onLeg?.(n, legs);

  // Direct same-machine lanes.
  if (sameMachine(source, dest) && source.kind === "local") {
    leg(1, 1);
    const res = await machineCopyLocal(
      req.sourcePaths,
      destDir,
      transferId,
      conflictPolicy,
      repoId,
      direction,
    );
    return normalizeCreated(res, dest, destDir);
  }
  if (sameMachine(source, dest) && source.kind === "device") {
    leg(1, 1);
    const res = await machineCopyDeviceToDevice(
      source.deviceId,
      req.sourcePaths,
      source.deviceId,
      destDir,
      transferId,
      conflictPolicy,
      repoId,
    );
    return normalizeCreated(res, dest, destDir);
  }
  // Direct cross lanes with a Client-process engine.
  if (source.kind === "local" && dest.kind === "device") {
    leg(1, 1);
    const res = await machineUploadToDevice(
      dest.deviceId,
      req.sourcePaths,
      destDir,
      transferId,
      conflictPolicy,
      repoId,
      direction,
    );
    return normalizeCreated(res, dest, destDir);
  }
  if (source.kind === "device" && dest.kind === "local") {
    leg(1, 1);
    const res = await machineDownloadFromDevice(
      source.deviceId,
      req.sourcePaths,
      destDir,
      transferId,
      conflictPolicy,
      repoId,
      direction,
    );
    return normalizeCreated(res, dest, destDir);
  }
  if (source.kind === "device" && dest.kind === "device") {
    leg(1, 1);
    const res = await machineCopyDeviceToDevice(
      source.deviceId,
      req.sourcePaths,
      dest.deviceId,
      destDir,
      transferId,
      conflictPolicy,
      repoId,
    );
    return normalizeCreated(res, dest, destDir);
  }
  if (source.kind === "local" && dest.kind === "host") {
    leg(1, 1);
    const res = await hostRelayImport(
      dest.hostId,
      req.sourcePaths,
      destDir,
      "",
      transferId,
      conflictPolicy,
      {
        eventRepoId: repoId,
        eventDestDir: destDir,
        eventDirection: direction,
      },
    );
    return normalizeCreated(res, dest, destDir);
  }
  if (source.kind === "host" && dest.kind === "local") {
    leg(1, 1);
    const res = await hostRelayExport(
      source.hostId,
      req.sourcePaths,
      destDir,
      transferId,
      conflictPolicy,
      skipGit,
      {
        eventRepoId: repoId,
        eventDestDir: destDir,
        eventDirection: direction,
      },
    );
    return normalizeCreated(res, dest, destDir);
  }

  // Browser same-Host copy: no Client filesystem to stage through,
  // so stream Host→Host chunks through this process (Q16).
  if (source.kind === "host" && dest.kind === "host" && sameMachine(source, dest) && !isTauri()) {
    leg(1, 1);
    return copyHostToHostBrowser(req);
  }

  // Staged lanes: source → Client temp → destination.
  const staging = await stagingDir(transferId);
  try {
    let staged: string[];
    if (source.kind === "host") {
      leg(1, 2);
      const res = await hostRelayExport(
        source.hostId,
        req.sourcePaths,
        staging,
        transferId,
        conflictPolicy,
        skipGit,
        {
          eventRepoId: repoId,
          eventDestDir: destDir,
          eventDirection: direction,
          pctScale: 0.5,
          emitTerminal: false,
        },
      );
      staged = res.created_paths;
    } else if (source.kind === "device") {
      leg(1, 2);
      const res = await machineDownloadFromDevice(
        source.deviceId,
        req.sourcePaths,
        staging,
        transferId,
        conflictPolicy,
        repoId,
        direction,
      );
      staged = res.created_paths;
    } else {
      // Local source (same-Host is handled above via the host branch;
      // unreachable in practice, kept for exhaustiveness).
      staged = req.sourcePaths;
    }

    leg(2, 2);
    let res: FileTransferResult;
    if (dest.kind === "host") {
      res = await hostRelayImport(
        dest.hostId,
        staged,
        destDir,
        "",
        transferId,
        conflictPolicy,
        {
          eventRepoId: repoId,
          eventDestDir: destDir,
          eventDirection: direction,
          pctOffset: 0.5,
          pctScale: 0.5,
        },
      );
    } else if (dest.kind === "device") {
      res = await machineUploadToDevice(
        dest.deviceId,
        staged,
        destDir,
        transferId,
        conflictPolicy,
        repoId,
        direction,
      );
    } else {
      res = await machineCopyLocal(
        staged,
        destDir,
        transferId,
        conflictPolicy,
        repoId,
        direction,
      );
    }
    return normalizeCreated(res, dest, destDir);
  } finally {
    await stagingCleanupDir(staging).catch(() => undefined);
  }
}

// -- Archive orchestration -----------------------------------------------------
//
// Archive create/extract runs on the Client process's local engine
// (`machine_archive_*` commands). Remote Machines stage through
// Client temp with the copy lanes above; extract then copies the
// extracted top-level entries to the destination with per-top
// conflict policies, so the dialog's Rename/Overwrite/Skip choices
// apply uniformly on every Machine.

export interface MachineArchiveListEntry {
  name: string;
  size: number;
  isDir: boolean;
}

export type MachineArchiveFormat = "zip" | "tar" | "tar.gz";

/** Stages one archive file from a remote Machine into Client temp. */
async function stageArchiveFile(
  ref: MachineRef,
  archivePath: string,
  transferId: string,
  repoId: string,
  direction: FileTransferDirection,
): Promise<{ staging: string; localPath: string }> {
  const staging = await stagingDir(transferId);
  if (ref.kind === "device") {
    const res = await machineDownloadFromDevice(
      ref.deviceId,
      [archivePath],
      staging,
      transferId,
      "overwrite",
      repoId,
      direction,
    );
    return { staging, localPath: res.created_paths[0] ?? machineJoin(staging, machineBasename(archivePath)) };
  }
  if (ref.kind !== "host") {
    throw new Error("local archives are not staged");
  }
  const res = await hostRelayExport(ref.hostId, [archivePath], staging, transferId, "overwrite", false, {
    eventRepoId: repoId,
    eventDirection: direction,
  });
  return {
    staging,
    localPath: res.created_paths[0] ?? machineJoin(staging, machineBasename(archivePath)),
  };
}

/** Lists an archive's members on any Machine. */
export async function machineArchiveList(
  ref: MachineRef,
  path: string,
  transferId: string,
): Promise<MachineArchiveListEntry[]> {
  assertDesktop(ref);
  const repoId = `machine:${machineKey(ref)}`;
  if (ref.kind === "local") {
    const entries = await machineArchiveListLocal(path);
    return entries.map((e) => ({ name: e.name, size: e.size, isDir: e.is_dir }));
  }
  const { staging, localPath } = await stageArchiveFile(ref, path, transferId, repoId, "from_repo");
  try {
    const entries = await machineArchiveListLocal(localPath);
    return entries.map((e) => ({ name: e.name, size: e.size, isDir: e.is_dir }));
  } finally {
    await stagingCleanupDir(staging).catch(() => undefined);
  }
}

export interface MachineCompressRequest {
  ref: MachineRef;
  paths: string[];
  destDir: string;
  archiveName: string;
  format: MachineArchiveFormat;
  transferId: string;
  /** Synthetic repo key for progress (destination machine key). */
  repoId: string;
  direction: FileTransferDirection;
  /** Policy for the archive-name conflict at the destination. */
  policy: ConflictPolicy;
  onLeg?: (leg: number) => void;
}

/**
 * Compresses `paths` into `archiveName` inside `destDir` on `ref`.
 * Returns the absolute destination archive path on that Machine.
 */
export async function machineCompress(req: MachineCompressRequest): Promise<string> {
  assertDesktop(req.ref);
  let leg = 0;
  const nextLeg = () => req.onLeg?.(++leg);
  if (req.ref.kind === "local") {
    nextLeg();
    const destArchive = machineJoin(req.destDir, req.archiveName);
    await machineArchiveCreate(req.paths, destArchive, req.format, req.transferId, req.repoId);
    return destArchive;
  }
  const staging = await stagingDir(req.transferId);
  try {
    nextLeg();
    let staged: string[];
    if (req.ref.kind === "device") {
      const res = await machineDownloadFromDevice(
        req.ref.deviceId,
        req.paths,
        staging,
        req.transferId,
        "overwrite",
        req.repoId,
        "from_repo",
      );
      staged = res.created_paths;
    } else {
      const res = await hostRelayExport(
        req.ref.hostId,
        req.paths,
        staging,
        req.transferId,
        "overwrite",
        false,
        { eventRepoId: req.repoId, eventDirection: "from_repo", emitTerminal: false },
      );
      staged = res.created_paths;
    }
    nextLeg();
    const localArchive = machineJoin(staging, req.archiveName);
    await machineArchiveCreate(staged, localArchive, req.format, req.transferId, req.repoId);
    nextLeg();
    const res = await machineCopyEntries({
      source: { kind: "local" },
      sourcePaths: [localArchive],
      dest: req.ref,
      destDir: req.destDir,
      transferId: req.transferId,
      conflictPolicy: req.policy,
      repoId: req.repoId,
      direction: req.direction,
    });
    return res.created_paths[0] ?? machineJoin(req.destDir, req.archiveName);
  } finally {
    await stagingCleanupDir(staging).catch(() => undefined);
  }
}

export interface MachineExtractRequest {
  ref: MachineRef;
  archivePath: string;
  destDir: string;
  transferId: string;
  repoId: string;
  direction: FileTransferDirection;
  /** Per top-level extracted entry conflict policy (default overwrite). */
  topPolicies?: Map<string, ConflictPolicy>;
  onLeg?: (leg: number) => void;
}

export interface MachineExtractResult {
  created: string[];
  skipped: string[];
}

/**
 * Extracts `archivePath` into `destDir` on `ref`, honoring per-top
 * conflict policies (keys are top-level entry names).
 */
export async function machineExtract(req: MachineExtractRequest): Promise<MachineExtractResult> {
  assertDesktop(req.ref);
  let leg = 0;
  const nextLeg = () => req.onLeg?.(++leg);
  const staging = await stagingDir(req.transferId);
  try {
    let localArchive = req.archivePath;
    if (req.ref.kind !== "local") {
      nextLeg();
      const staged = await stageArchiveFile(
        req.ref,
        req.archivePath,
        req.transferId,
        req.repoId,
        "from_repo",
      );
      localArchive = staged.localPath;
    }
    nextLeg();
    const outDir = machineJoin(staging, "out");
    const extracted = await machineArchiveExtract(
      localArchive,
      outDir,
      req.transferId,
      req.repoId,
    );
    const tops = extracted.created_paths;
    if (tops.length === 0) return { created: [], skipped: [] };

    const groups = new Map<ConflictPolicy, string[]>();
    const skipped: string[] = [];
    for (const top of tops) {
      const name = machineBasename(top);
      const policy = req.topPolicies?.get(name) ?? "overwrite";
      if (policy === "skip") {
        skipped.push(name);
      } else {
        const list = groups.get(policy) ?? [];
        list.push(top);
        groups.set(policy, list);
      }
    }
    const created: string[] = [];
    for (const [policy, paths] of groups) {
      nextLeg();
      const res = await machineCopyEntries({
        source: { kind: "local" },
        sourcePaths: paths,
        dest: req.ref,
        destDir: req.destDir,
        transferId: req.transferId,
        conflictPolicy: policy,
        repoId: req.repoId,
        direction: req.direction,
      });
      created.push(...res.created_paths);
    }
    return { created, skipped };
  } finally {
    await stagingCleanupDir(staging).catch(() => undefined);
  }
}
