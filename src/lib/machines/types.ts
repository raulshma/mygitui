/**
 * Machine addressing + entry shapes for the Machine files screen
 * (ADR 0011). Pure types/helpers shared by the screen, its stores,
 * and the IPC wrappers — type-only imports from the generated IPC
 * barrel, no store imports here.
 */

/**
 * Serializable retry descriptor for a finished machine transfer
 * (ADR 0011 durable history): enough to re-run the job after a
 * restart. Decisions/topPolicies are basename-or-path → policy maps.
 */
export interface MachineJobDescriptor {
  kind: "copy" | "move" | "compress" | "extract";
  source: MachineRef;
  sourcePaths: string[];
  dest: MachineRef;
  destDir: string;
  operation?: "copy" | "cut";
  decisions?: Record<string, string>;
  archiveName?: string;
  format?: string;
  policy?: string;
  topPolicies?: Record<string, string>;
}

/** One Machine addressed by a Machine-files pane (glossary: Machine). */
export type MachineRef =
  | { kind: "local" }
  | { kind: "host"; hostId: string }
  | { kind: "device"; deviceId: string };

export type { MachineEntryKind } from "$lib/ipc/types";
import type { MachineEntryInfo } from "$lib/ipc/types";

/**
 * One listing row on a Machine — the generated wire type
 * (`MachineEntryInfo`, snake_case fields end to end per contracts;
 * never hand-mirrored here).
 */
export type MachineEntry = MachineEntryInfo;

/** Stable string key for a Machine (persistence + maps). */
export function machineKey(ref: MachineRef): string {
  switch (ref.kind) {
    case "local":
      return "local";
    case "host":
      return `host:${ref.hostId}`;
    case "device":
      return `device:${ref.deviceId}`;
  }
}

/** Parses a {@link machineKey} back; `null` when malformed. */
export function parseMachineKey(key: string): MachineRef | null {
  if (key === "local") return { kind: "local" };
  const sep = key.indexOf(":");
  if (sep <= 0 || sep === key.length - 1) return null;
  const id = key.slice(sep + 1);
  const kind = key.slice(0, sep);
  if (kind === "host") return { kind: "host", hostId: id };
  if (kind === "device") return { kind: "device", deviceId: id };
  return null;
}

/** Type guard for untrusted persisted shapes. */
export function isMachineRef(value: unknown): value is MachineRef {
  if (typeof value !== "object" || value === null) return false;
  const v = value as { kind?: unknown; hostId?: unknown; deviceId?: unknown };
  if (v.kind === "local") return true;
  if (v.kind === "host") return typeof v.hostId === "string" && v.hostId !== "";
  if (v.kind === "device") return typeof v.deviceId === "string" && v.deviceId !== "";
  return false;
}

/** Derives the Machine ref for a repository tab (host/device/local). */
export function machineRefForTab(tab: {
  hostId?: string | null;
  deviceId?: string | null;
}): MachineRef {
  if (tab.hostId) return { kind: "host", hostId: tab.hostId };
  if (tab.deviceId) return { kind: "device", deviceId: tab.deviceId };
  return { kind: "local" };
}

/** True when both refs address the same Machine. */
export function sameMachine(a: MachineRef, b: MachineRef): boolean {
  return machineKey(a) === machineKey(b);
}

/**
 * Derives a ref from the transfer clipboard's machine info shape
 * (`CopiedMachineInfo` in the file-transfer store — structural here to
 * keep this module import-free).
 */
export function machineRefFromCopied(info: {
  kind: string;
  deviceId?: string | null;
  hostId?: string | null;
}): MachineRef | null {
  if (info.kind === "local") return { kind: "local" };
  if (info.kind === "host" && info.hostId) return { kind: "host", hostId: info.hostId };
  if (info.kind === "device" && info.deviceId)
    return { kind: "device", deviceId: info.deviceId };
  return null;
}

/** Final component of a POSIX or Windows absolute path. */
export function machineBasename(path: string): string {
  const trimmed = path.replace(/[\\/]+$/, "");
  const idx = Math.max(trimmed.lastIndexOf("/"), trimmed.lastIndexOf("\\"));
  return idx === -1 ? trimmed : trimmed.slice(idx + 1);
}

/** Parent of a POSIX or Windows absolute path (`""` when none). */
export function machineDirname(path: string): string {
  const trimmed = path.replace(/[\\/]+$/, "");
  const idx = Math.max(trimmed.lastIndexOf("/"), trimmed.lastIndexOf("\\"));
  return idx === -1 ? "" : trimmed.slice(0, idx);
}

/**
 * `name copy`/`name copy 2` candidate generation (mirrors the backend
 * conflict-rename rule in `file_transfer.rs`).
 */
export function copyNameFor(
  name: string,
  kind: MachineEntry["kind"],
  exists: (n: string) => boolean,
): string {
  const isDir = kind === "dir";
  let stem = name;
  let ext = "";
  if (!isDir) {
    const idx = name.lastIndexOf(".");
    if (idx > 0) {
      stem = name.slice(0, idx);
      ext = name.slice(idx);
    }
  }
  const first = `${stem} copy${ext}`;
  if (!exists(first)) return first;
  for (let n = 2; n <= 10000; n++) {
    const cand = `${stem} copy ${n}${ext}`;
    if (!exists(cand)) return cand;
  }
  return first;
}

/**
 * Joins a directory and a child name using the directory's separator
 * style (Windows-style when the dir contains a backslash).
 */
export function machineJoin(dir: string, name: string): string {
  if (dir === "") return name;
  const sep = dir.includes("\\") && !dir.includes("/") ? "\\" : "/";
  return dir.endsWith("/") || dir.endsWith("\\") ? `${dir}${name}` : `${dir}${sep}${name}`;
}
