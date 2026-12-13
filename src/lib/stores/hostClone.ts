/**
 * Clone-on-target logic (ADR 0009 Phase 3): everything the "Add to
 * another machine" flow needs short of the dialog itself — source URL
 * resolution from the caches, destination suggestion, ignored-env
 * relay candidate detection and capped reads.
 *
 * The clone itself is daemon-executed (`host.cloneCheckout`, see
 * `$lib/ipc/hosts`); this module only prepares inputs. Relay contents
 * are read here (after the user confirms in the dialog) and travel to
 * the target daemon as base64; they are never displayed or logged.
 */
import { pickFolder, pickSaveFile, readFile, repoStatus } from "$lib/ipc/client";
import { hostRemovePath, protocolRequest, type CloneRelayFile } from "$lib/ipc/hosts";

export { hostRemovePath };
import type { StatusEntry } from "$lib/ipc/types";
import { groupingKeyOf } from "$lib/overview/repositoryGrouping";
import { hostCheckouts } from "$lib/stores/hostCheckouts.svelte";
import { repositoryIdentityCache } from "$lib/stores/repositoryIdentityCache.svelte";
import { exportDestination } from "$lib/stores/exportDestination.svelte";
import { parseSshUri, tabStore } from "$lib/stores/tabs.svelte";

/** Relay caps (mirrored daemon-side in `host.cloneCheckout`). */
export const RELAY_MAX_FILES = 200;
export const RELAY_MAX_BYTES = 1024 * 1024;

/** The source-tab facts the clone flow needs (structural Tab subset). */
export interface CloneSourceTab {
  id: string;
  root: string;
  hostId?: string | null;
  checkoutId?: string | null;
  sessionId?: string | null;
  checkoutPath?: string | null;
  repositoryKey?: string | null;
}

/**
 * True for env-style basenames worth relaying: `.env*`, `.envrc`,
 * `.dev.vars*`. (`.envrc` rides the `.env` prefix rule.)
 */
export function isRelayBasename(name: string): boolean {
  return name.startsWith(".env") || name.startsWith(".dev.vars");
}

/**
 * Relay candidates among a status snapshot taken with ignored entries
 * included: ignored-only files whose basename matches the env
 * patterns. Directory entries (trailing slash) are skipped — there is
 * nothing to read. Sorted + deduped for display and stable capping.
 */
export function relayCandidatesFromStatus(entries: readonly StatusEntry[]): string[] {
  const out = new Set<string>();
  for (const entry of entries) {
    if (entry.worktree !== "ignored") continue;
    const path = entry.path;
    if (!path || path.endsWith("/")) continue;
    const basename = path.split("/").pop() ?? path;
    if (!isRelayBasename(basename)) continue;
    if (path.split("/").includes(".git")) continue;
    out.add(path);
  }
  return [...out].sort();
}

/** Detects relay candidates on the source Checkout (any machine). */
export async function detectRelayCandidates(repoId: string): Promise<string[]> {
  const status = await repoStatus(repoId, undefined, { includeIgnored: true });
  return relayCandidatesFromStatus(status.entries);
}

/** Base64 (STANDARD) of bytes — chunked btoa (mirrors client.ts). */
function bytesToBase64(bytes: Uint8Array): string {
  const fast = bytes as Uint8Array & { toBase64?: () => string };
  if (typeof fast.toBase64 === "function") return fast.toBase64();
  let binary = "";
  const CHUNK = 0x8000;
  for (let i = 0; i < bytes.length; i += CHUNK) {
    binary += String.fromCharCode(...bytes.subarray(i, i + CHUNK));
  }
  return btoa(binary);
}

/** Decoded byte length of a base64 string (padding-aware estimate is exact for well-formed input). */
function base64ByteLength(contentB64: string): number {
  const padding = contentB64.endsWith("==") ? 2 : contentB64.endsWith("=") ? 1 : 0;
  return Math.max(0, Math.floor((contentB64.length * 3) / 4) - padding);
}

/**
 * Reads relay files from the source tab's Checkout under the caps
 * (200 files / 1 MiB total). Per-file failures (missing, unreadable,
 * over-budget) skip just that file — the relay is non-fatal.
 * Host-attached tabs read through the daemon's `repo_read_file`;
 * local/Device tabs through the Tauri read (device-aware backend).
 */
export async function readRelayFiles(
  tab: CloneSourceTab,
  paths: readonly string[],
): Promise<{ files: CloneRelayFile[]; skipped: string[] }> {
  const files: CloneRelayFile[] = [];
  const skipped: string[] = [];
  let totalBytes = 0;
  for (const path of paths) {
    if (files.length >= RELAY_MAX_FILES) {
      skipped.push(path);
      continue;
    }
    try {
      let contentB64: string | null = null;
      if (tab.hostId) {
        const result = (await protocolRequest(
          tab.hostId,
          "repo_read_file",
          { repo_id: tab.id, path },
          tab.sessionId ?? undefined,
        )) as { contentB64?: unknown } | null;
        contentB64 = typeof result?.contentB64 === "string" ? result.contentB64 : null;
      } else {
        const bytes = await readFile(tab.id, path);
        // Missing files read back empty (the documented sentinel).
        contentB64 = bytes.length > 0 ? bytesToBase64(bytes) : null;
      }
      if (!contentB64) {
        skipped.push(path);
        continue;
      }
      const size = base64ByteLength(contentB64);
      if (totalBytes + size > RELAY_MAX_BYTES) {
        skipped.push(path);
        continue;
      }
      totalBytes += size;
      files.push({ path, contentB64 });
    } catch {
      skipped.push(path);
    }
  }
  return { files, skipped };
}

/**
 * The clone source URL for a tab, from the caches: the tab's own Host
 * checkout identity first, then the Client identity cache by root,
 * then any cached checkout carrying the same Repository key. `null`
 * when no surface has seen a usable remote yet.
 */
export function sourceRemoteUrlForTab(tab: CloneSourceTab): string | null {
  if (tab.hostId && tab.checkoutId) {
    const checkout = hostCheckouts.entries[tab.hostId]?.checkouts.find(
      (c) => c.checkout_id === tab.checkoutId,
    );
    if (checkout?.identity?.remote_url) return checkout.identity.remote_url;
  }
  const byRoot = repositoryIdentityCache.identityFor(tab.root);
  if (byRoot?.remote_url) return byRoot.remote_url;
  if (tab.repositoryKey) {
    for (const entry of Object.values(hostCheckouts.entries)) {
      for (const checkout of entry.checkouts) {
        if (
          groupingKeyOf(checkout.identity) === tab.repositoryKey &&
          checkout.identity?.remote_url
        ) {
          return checkout.identity.remote_url;
        }
      }
    }
    for (const identity of Object.values(repositoryIdentityCache.entries)) {
      if (groupingKeyOf(identity) === tab.repositoryKey && identity.remote_url) {
        return identity.remote_url;
      }
    }
  }
  return null;
}

/** Parent directory of a path, either separator style. */
function parentDirOf(path: string): string {
  const trimmed = path.replace(/[\\/]+$/, "");
  const idx = Math.max(trimmed.lastIndexOf("/"), trimmed.lastIndexOf("\\"));
  return idx > 0 ? trimmed.slice(0, idx) : trimmed;
}

function joinPath(dir: string, name: string): string {
  const sep = dir.includes("\\") && !dir.includes("/") ? "\\" : "/";
  return `${dir.replace(/[\\/]+$/, "")}${sep}${name}`;
}

/** Final segment of a Host path (either separator style); `""` at a root. */
export function basenameOfHostPath(path: string): string {
  const trimmed = path.replace(/[\\/]+$/, "");
  const idx = Math.max(trimmed.lastIndexOf("/"), trimmed.lastIndexOf("\\"));
  return idx >= 0 ? trimmed.slice(idx + 1) : trimmed;
}

/**
 * Parent of a Host path, or `null` at a filesystem root (`/`, `C:\`).
 * `/repos/x` → `/repos`, `/x` → `/`, `C:\repos\x` → `C:\repos`,
 * `C:\repos` → `C:\`.
 */
export function parentHostPath(path: string): string | null {
  const trimmed = path.replace(/[\\/]+$/, "");
  if (!trimmed) return null;
  const idx = Math.max(trimmed.lastIndexOf("/"), trimmed.lastIndexOf("\\"));
  if (idx < 0) return null;
  if (idx === 0) return trimmed.slice(0, 1);
  const parent = trimmed.slice(0, idx);
  return /^[a-zA-Z]:$/.test(parent) ? `${parent}\\` : parent;
}

/** Joins a directory and a leaf name with the directory's separator style. */
export function joinHostPath(dir: string, name: string): string {
  return joinPath(dir, name);
}

/**
 * Segments of a picker relative suffix (`new/nested/repo` → three
 * segments), or `null` when invalid: empty, absolute (leading
 * separator or drive prefix), or containing `.`/`..`/`.git` segments.
 * Either separator style splits; the destination join re-separates in
 * the picked directory's style.
 */
export function relativeSuffixSegments(suffix: string): string[] | null {
  const trimmed = suffix.trim().replace(/[\\/]+$/, "");
  if (!trimmed) return null;
  if (
    trimmed.startsWith("/") ||
    trimmed.startsWith("\\") ||
    /^[a-zA-Z]:/.test(trimmed)
  ) {
    return null;
  }
  const segments = trimmed.split(/[\\/]+/);
  if (segments.some((s) => s === "" || s === "." || s === ".." || s === ".git")) {
    return null;
  }
  return segments;
}

/** True when `suffix` is a usable picker relative suffix. */
export function isValidRelativeSuffix(suffix: string): boolean {
  return relativeSuffixSegments(suffix) !== null;
}

/**
 * The destination a picker choice produces: the picked directory with
 * the relative suffix appended (multi-segment suffixes create their
 * intermediate folders at clone time — the daemon creates parents),
 * unless the suffix is exactly the picked directory's own leaf (the
 * user navigated into the would-be clone folder). An invalid suffix
 * yields the directory unchanged (the picker disables picking then;
 * this helper stays total).
 */
export function destinationFromPickedDir(dir: string, suffix: string): string {
  const segments = relativeSuffixSegments(suffix);
  if (segments === null) return dir;
  if (segments.length === 1 && basenameOfHostPath(dir) === segments[0]) return dir;
  const sep = dir.includes("\\") && !dir.includes("/") ? "\\" : "/";
  return joinPath(dir, segments.join(sep));
}

/**
 * Suggested clone destination on the target Host: beside the target's
 * first known Checkout, else beside the source Checkout — always
 * `<parent>/<repoName>` for the user to adjust in the dialog.
 */
export function suggestCloneDestination(
  targetHostId: string,
  sourcePath: string,
  repoName: string,
): string {
  const sibling = hostCheckouts.entries[targetHostId]?.checkouts[0]?.path;
  const anchor = sibling ?? sourcePath;
  return joinPath(parentDirOf(anchor), repoName);
}

/**
 * Suggested clone destination on a target Device: beside a known
 * Device Checkout (identity-cache roots or an open tab for that
 * device), else beside the source Checkout — the Device twin of
 * {@link suggestCloneDestination}.
 */
export function suggestDeviceCloneDestination(
  deviceId: string,
  sourcePath: string,
  repoName: string,
): string {
  let anchor: string | null = null;
  for (const root of Object.keys(repositoryIdentityCache.entries)) {
    const parsed = parseSshUri(root);
    if (parsed?.deviceId === deviceId) {
      anchor = parsed.path;
      break;
    }
  }
  if (anchor === null) {
    const tab = tabStore.tabs.find((entry) => entry.deviceId === deviceId);
    if (tab) {
      anchor =
        tab.checkoutPath ?? parseSshUri(tab.root)?.path ?? null;
    }
  }
  return joinPath(parentDirOf(anchor ?? sourcePath), repoName);
}

/**
 * Picks an export destination file for archive/bundle surfaces on the
 * repo identified by `repoId` (ADR 0009 Phase 3 follow-up; spec 04
 * §1.1): a paired-Host tab picks on the Host via the in-app picker
 * (the daemon writes the file there — a Client-local path would land
 * in the wrong place), while local tabs use the native save dialog
 * and legacy Device tabs keep it too (their archive/bundle lanes
 * stream bytes back and write the Client-local destination).
 * Resolves `null` when the user cancels.
 */
export async function pickExportDestination(args: {
  repoId: string;
  title: string;
  defaultFilename: string;
  filters: { name: string; extensions: string[] }[];
}): Promise<string | null> {
  const tab = tabStore.tabs.find((entry) => entry.id === args.repoId);
  if (tab?.hostId) {
    const sourcePath = tab.checkoutPath ?? tab.root;
    return exportDestination.pick({
      hostId: tab.hostId,
      label: hostCheckouts.labelFor(tab.hostId),
      suggestedPath: joinPath(parentDirOf(sourcePath), args.defaultFilename),
      title: args.title,
      suffixMode: "file-name",
    });
  }
  return pickSaveFile(args.title, args.defaultFilename, args.filters);
}

/**
 * Picks a worktree-add destination folder for the repo identified by
 * `repoId` (ADR 0009 Phase 3 follow-up; spec 04 §1.1): a paired-Host
 * tab picks on the Host via the in-app picker in multi-segment folder
 * mode (the new worktree directory is created there — intermediate
 * folders included, like clone), suggested beside the tab's Checkout
 * as `<parent>/<leafName>`. Local tabs keep the native folder picker;
 * legacy Device tabs keep it too for now (their lane has no Host
 * picker — a typed absolute path still works over SSH). Resolves
 * `null` when the user cancels.
 */
export async function pickWorktreeDestination(args: {
  repoId: string;
  leafName: string;
}): Promise<string | null> {
  const tab = tabStore.tabs.find((entry) => entry.id === args.repoId);
  if (tab?.hostId) {
    const sourcePath = tab.checkoutPath ?? tab.root;
    const leaf =
      args.leafName.trim() || `${basenameOfHostPath(sourcePath)}-worktree`;
    return exportDestination.pick({
      hostId: tab.hostId,
      label: hostCheckouts.labelFor(tab.hostId),
      suggestedPath: joinPath(parentDirOf(sourcePath), leaf),
      title: "Worktree folder",
      suffixMode: "folder-path",
    });
  }
  return pickFolder();
}

/**
 * Picks an existing destination folder for copy-to-machine transfers
 * from the repo identified by `repoId` (ADR 0009 Phase 3 follow-up;
 * spec 04 §1.1): the daemon export lane copies files to `dest_dir`
 * on the Host, so a paired-Host tab picks an existing folder on the
 * Host via the in-app picker (opened beside the tab's Checkout).
 * Local tabs use the native folder picker, as do legacy Device tabs
 * (their lane streams bytes back and writes the Client-local folder).
 * Resolves `null` when the user cancels.
 */
export async function pickExistingFolderDestination(args: {
  repoId: string;
  title: string;
}): Promise<string | null> {
  const tab = tabStore.tabs.find((entry) => entry.id === args.repoId);
  if (tab?.hostId) {
    const sourcePath = tab.checkoutPath ?? tab.root;
    return exportDestination.pick({
      hostId: tab.hostId,
      label: hostCheckouts.labelFor(tab.hostId),
      suggestedPath: parentDirOf(sourcePath),
      title: args.title,
      suffixMode: "existing-folder",
    });
  }
  return pickFolder(args.title);
}
