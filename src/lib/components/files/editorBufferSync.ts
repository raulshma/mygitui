/**
 * Host-side shared editor buffers (spec Q21/Q25, ADR 0015 era):
 * the daemon's SessionManager persists unsaved buffer content per
 * Session (`editor.acquireLock` / `editor.writeBuffer`), so an
 * unsaved edit survives Client-process death and is visible to the
 * next Client that opens the same file in the same Session.
 *
 * FileEditor's process-memory registry (editorBufferRegistry) only
 * covers same-process surface switches; this module wires the
 * remote (paired-Host) editor lane to the Host buffers:
 *
 * - open: acquire the lock; seed the doc from the Host buffer only
 *   when its base version still matches the on-disk bytes (a stale
 *   buffer whose base moved on must never shadow newer disk content).
 * - edit: debounced `editor.writeBuffer` (holder-checked daemon-side;
 *   conflicts/downgrades degrade silently to local-only editing).
 * - save: after the normal disk save succeeds, force-write the saved
 *   text so the Host buffer matches disk for the next opener.
 *
 * All failures degrade to the pre-existing local-only behavior —
 * buffer sync is a durability/handoff enhancement, never a
 * precondition for editing.
 */
import { protocolRequest } from "$lib/ipc/hosts";

export interface BufferSyncTarget {
  hostId: string;
  sessionId: string;
}

/** Wire shape of the daemon's BufferRecord (snake_case, sessions.rs). */
export interface HostBufferRecord {
  buffer_id: string;
  path: string;
  content_b64: string;
  base_sha256: string;
}

export async function sha256Hex(bytes: Uint8Array): Promise<string> {
  try {
    // Copy into a plain ArrayBuffer: views over the wrong realm's
    // ArrayBufferLike are rejected by some subtle implementations.
    const copy = bytes.buffer.slice(
      bytes.byteOffset,
      bytes.byteOffset + bytes.byteLength,
    ) as ArrayBuffer;
    const digest = await crypto.subtle.digest("SHA-256", copy);
    return [...new Uint8Array(digest)]
      .map((b) => b.toString(16).padStart(2, "0"))
      .join("");
  } catch {
    return "";
  }
}

export function b64EncodeBytes(bytes: Uint8Array): string {
  let bin = "";
  const CHUNK = 0x8000;
  for (let i = 0; i < bytes.length; i += CHUNK) {
    bin += String.fromCharCode(...bytes.subarray(i, i + CHUNK));
  }
  return btoa(bin);
}

export function b64DecodeText(b64: string): string {
  const bin = atob(b64);
  const bytes = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
  return new TextDecoder().decode(bytes);
}

/**
 * Decide the seed doc on open: the Host buffer's text wins only when
 * the buffer's base version is exactly the current disk bytes and
 * the buffered text actually differs from disk (a clean buffer
 * carries the disk content verbatim). Anything else → read disk.
 */
export async function pickSeedDoc(
  diskBytes: Uint8Array,
  diskText: string,
  buf: HostBufferRecord | null,
): Promise<string | null> {
  if (!buf || !buf.content_b64 || !buf.base_sha256) return null;
  const diskSha = await sha256Hex(diskBytes);
  if (!diskSha || diskSha !== buf.base_sha256) return null;
  let text: string;
  try {
    text = b64DecodeText(buf.content_b64);
  } catch {
    return null;
  }
  return text !== diskText ? text : null;
}

/**
 * Acquire (or re-acquire) the Host buffer lock for `path`. Returns
 * the buffer record, or null when sync is unavailable (locked by
 * another Client, grant refused, transport down) — callers treat
 * null as local-only editing.
 */
export async function acquireEditorBuffer(
  target: BufferSyncTarget,
  path: string,
): Promise<HostBufferRecord | null> {
  try {
    const res = await protocolRequest(
      target.hostId,
      "editor.acquireLock",
      { sessionId: target.sessionId, path },
      target.sessionId,
    );
    const buf = res as HostBufferRecord | null;
    return buf && typeof buf.buffer_id === "string" ? buf : null;
  } catch {
    return null;
  }
}

/**
 * Debounced-edit write-back. `force` rebases past the daemon's
 * base-version guard (used right after our own disk save succeeded).
 * Returns false on any refusal (conflict, lock lost, downgrade) so
 * the caller can stop syncing until the next save/open.
 */
export async function writeEditorBuffer(
  target: BufferSyncTarget,
  bufferId: string,
  path: string,
  text: string,
  force: boolean,
): Promise<boolean> {
  try {
    await protocolRequest(
      target.hostId,
      "editor.writeBuffer",
      {
        sessionId: target.sessionId,
        bufferId,
        path,
        contentB64: b64EncodeBytes(new TextEncoder().encode(text)),
        force,
      },
      target.sessionId,
    );
    return true;
  } catch {
    return false;
  }
}
