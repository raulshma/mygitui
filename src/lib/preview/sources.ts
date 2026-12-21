/**
 * Preview sources (ADR 0020): the per-surface loaders. One source answers,
 * for one diff side (or the single side of a file surface), the three
 * questions every renderer asks — what is this content (`info`), give me
 * all of it (`read`), give me a slice (`range`) — so no renderer names an
 * IPC command, a diff side, or a transport lane.
 *
 * Three builders cover every surface: {@link repoSideSource} (a repo's
 * worktree / index / head / commit side), {@link prDiffSources} (a PR's
 * base and head, read through `gh api`), and `machinePreviewSource`
 * (`$lib/preview/machineSource`, a Machine file).
 */

import { bytesFromBase64 } from "$lib/base64";
import type {
  BlobInfo,
  DiffSide,
  FileDiff,
  FileKind,
  ForgePrBlob,
  ForgePrBlobSide,
} from "$lib/ipc/types";
import {
  blobInfo,
  forgePrBlob,
  forgePrBlobRange,
  forgePrRefs,
  isTooLargeError,
  readBlob,
  readRange,
  type RangeSlice,
} from "$lib/ipc/client";
import { PREVIEW_MAX_BYTES, RANGE_CHUNK_BYTES, normalizeKind } from "./kind";
import { decodeTextLossy } from "./text";

/** The classifier's verdict for one side's content. */
export interface SideInfo {
  kind: FileKind;
  mime: string;
  /** Total content size in bytes; `null` when the lane reports none. */
  size: number | null;
  /** Stored link text when `kind` is `symlink` (empty otherwise). */
  linkTarget: string;
}

/** Whole content was asked for above what the lane will preview. */
export class OverCapError extends Error {
  readonly size: number | null;

  constructor(size: number | null) {
    super(
      size === null
        ? "The file exceeds this lane's preview limit"
        : `${size} bytes exceed this lane's preview limit`,
    );
    this.name = "OverCapError";
    this.size = size;
  }
}

export interface PreviewSource {
  /** The verdict for the content at `path`; `null` when the side has no file there. */
  info(path: string): Promise<SideInfo | null>;
  /** The whole content. Rejects with {@link OverCapError} above the lane's cap. */
  read(path: string): Promise<Uint8Array<ArrayBuffer>>;
  /** A bounded slice of content of any size; empty at or past the end. */
  range(path: string, offset: number, length: number): Promise<Uint8Array<ArrayBuffer>>;
}

/** The two sides of a diff surface; `old` is the pre-image side. */
export interface DiffSources {
  old: PreviewSource;
  new: PreviewSource;
}

function toSideInfo(info: BlobInfo): SideInfo {
  return {
    kind: normalizeKind(info.kind),
    mime: info.mime,
    size: info.size,
    linkTarget: info.link_target ?? "",
  };
}

/**
 * A whole-file read that survives the Host daemon's single-response
 * budget: a `too_large` answer means the same content comes back in range
 * chunks instead (the first chunk names the size), up to the preview cap.
 * Every other lane answers the whole read in one response.
 */
async function readWhole(
  whole: () => Promise<Uint8Array<ArrayBuffer>>,
  range: (offset: number, length: number) => Promise<RangeSlice>,
  sizeOf: () => Promise<number | null>,
): Promise<Uint8Array<ArrayBuffer>> {
  try {
    return await whole();
  } catch (err) {
    if (!isTooLargeError(err)) throw err;
  }
  const first = await range(0, RANGE_CHUNK_BYTES);
  const size = first.size ?? (await sizeOf());
  const parts: Uint8Array[] = [first.bytes];
  let total = first.bytes.length;
  let offset = total;
  while (size === null || offset < size) {
    if (total > PREVIEW_MAX_BYTES) throw new OverCapError(size);
    const slice = await range(offset, RANGE_CHUNK_BYTES);
    if (slice.bytes.length === 0) break;
    parts.push(slice.bytes);
    total += slice.bytes.length;
    offset += slice.bytes.length;
    // A short read ends the content only when no size is known; with a
    // size to meet, a lane may page smaller than asked and the loop
    // runs until the size (or an empty slice, caught below as torn).
    if (size === null && slice.bytes.length < RANGE_CHUNK_BYTES) break;
  }
  if (total > PREVIEW_MAX_BYTES) throw new OverCapError(size ?? total);
  if (size !== null && offset < size) {
    // The file shrank between two chunks: never hand back a torn file.
    throw new Error(`The file changed while it was read (${offset} of ${size} bytes)`);
  }
  if (parts.length === 1) return first.bytes;
  const out = new Uint8Array(total);
  let at = 0;
  for (const part of parts) {
    out.set(part, at);
    at += part.length;
  }
  return out;
}

/**
 * One side of a repository's content: the worktree (the working file),
 * the index, `HEAD`, or a commit — the same side values diff commands
 * take. Reads are capped server-side; the symlink guard and the path
 * validation live in the backend.
 */
export function repoSideSource(repoId: string, side: DiffSide): PreviewSource {
  return {
    info: async (path) => {
      const info = await blobInfo(repoId, side, path);
      return info ? toSideInfo(info) : null;
    },
    read: (path) =>
      readWhole(
        () => readBlob(repoId, side, path),
        (offset, length) => readRange(repoId, side, path, offset, length),
        async () => (await blobInfo(repoId, side, path)).size,
      ),
    range: async (path, offset, length) =>
      (await readRange(repoId, side, path, offset, length)).bytes,
  };
}

/** Both sides of a repository diff (`old`/`new` are the hosts' side pair). */
export function repoDiffSources(
  repoId: string,
  sides: { old: DiffSide; new: DiffSide },
): DiffSources {
  return {
    old: repoSideSource(repoId, sides.old),
    new: repoSideSource(repoId, sides.new),
  };
}

/**
 * The bytes of a side-relative Markdown image, or `null` when the side
 * is not image/SVG content or exceeds the preview cap: the one guard
 * every Markdown preview loader shares, so a preview never pulls a huge
 * or non-image blob into an `<img>`.
 */
export async function sideImageBytes(
  source: PreviewSource,
  path: string,
): Promise<Uint8Array<ArrayBuffer> | null> {
  const info = await source.info(path).catch(() => null);
  if (
    !info ||
    (info.kind !== "image" && info.kind !== "svg") ||
    (info.size !== null && info.size > PREVIEW_MAX_BYTES)
  ) {
    return null;
  }
  return source.read(path).catch(() => null);
}

/**
 * A PR diff's two sides. The REST file list is a three-dot diff, so the
 * old side is read at the **merge base** (`forgePrRefs`, fetched once per
 * PR). Both sides of a file arrive in one `forge_pr_blob` call, fetched
 * once per file entry and shared by the two sources; a rename's old path
 * resolves back to its entry through `files`. A side the lane capped
 * out of that one answer (the Host daemon's one-frame budget) reads
 * through `forge_pr_blob_range` slices instead.
 */
export function prDiffSources(
  repoId: string,
  number: number,
  files: readonly FileDiff[],
): DiffSources {
  let refs: Promise<{ base: string; head: string }> | null = null;
  const byPath = new Map<string, FileDiff>();
  const pairs = new WeakMap<FileDiff, Promise<ForgePrBlob>>();
  for (const file of files) {
    if (!byPath.has(file.path)) byPath.set(file.path, file);
    if (file.old_path && !byPath.has(file.old_path)) byPath.set(file.old_path, file);
  }

  function fileFor(path: string): FileDiff | null {
    return byPath.get(path) ?? null;
  }

  function refsPromise(): Promise<{ base: string; head: string }> {
    refs ??= forgePrRefs(repoId, number).then((r) => ({
      base: r.merge_base_sha,
      head: r.head_sha,
    }));
    return refs;
  }

  function pairFor(file: FileDiff): Promise<ForgePrBlob> {
    let pending = pairs.get(file);
    if (!pending) {
      pending = refsPromise().then((r) =>
        forgePrBlob(repoId, file.path, {
          previousPath: file.old_path,
          baseSha: r.base,
          headSha: r.head,
        }),
      );
      pairs.set(file, pending);
      // A failed fetch is not cached: the next expand asks again.
      pending.catch(() => pairs.delete(file));
    }
    return pending;
  }

  function sideOf(path: string, old: boolean): Promise<ForgePrBlobSide | null> {
    const file = fileFor(path);
    if (!file) return Promise.resolve(null);
    return pairFor(file).then((pair) => (old ? pair.base : pair.head));
  }

  function makeSide(old: boolean): PreviewSource {
    const sideName = old ? "base" : "head";
    async function range(
      path: string,
      offset: number,
      length: number,
    ): Promise<Uint8Array<ArrayBuffer>> {
      const side = await sideOf(path, old);
      if (!side) throw new Error(`No ${sideName} content for ${path}`);
      if (side.content_b64 !== null) {
        return bytesFromBase64(side.content_b64).subarray(offset, offset + length);
      }
      // Lane-capped side (one MGP frame on the Host lane): the slice
      // comes from `forge_pr_blob_range`, never a whole re-read.
      const file = fileFor(path);
      if (!file) throw new Error(`No ${sideName} content for ${path}`);
      const r = await refsPromise();
      const sliced = await forgePrBlobRange(repoId, file.path, {
        previousPath: file.old_path,
        baseSha: r.base,
        headSha: r.head,
        side: sideName,
        offset,
        length,
      });
      if (!sliced) throw new Error(`No ${sideName} content for ${path}`);
      if (sliced.content_b64 === null) throw new OverCapError(sliced.size);
      return bytesFromBase64(sliced.content_b64);
    }

    async function read(path: string): Promise<Uint8Array<ArrayBuffer>> {
      const side = await sideOf(path, old);
      if (!side) throw new Error(`No ${sideName} content for ${path}`);
      if (side.content_b64 !== null) return bytesFromBase64(side.content_b64);
      if (side.size > PREVIEW_MAX_BYTES) throw new OverCapError(side.size);
      // Above the lane's single-answer cap but within the preview cap:
      // assemble the whole content from range slices.
      const parts: Uint8Array[] = [];
      let total = 0;
      while (total < side.size) {
        const slice = await range(path, total, RANGE_CHUNK_BYTES);
        if (slice.length === 0) break;
        parts.push(slice);
        total += slice.length;
      }
      if (total !== side.size) {
        throw new Error(`The file changed while it was read (${total} of ${side.size} bytes)`);
      }
      if (parts.length === 1) return parts[0] as Uint8Array<ArrayBuffer>;
      const out = new Uint8Array(total);
      let at = 0;
      for (const part of parts) {
        out.set(part, at);
        at += part.length;
      }
      return out;
    }

    return {
      info: async (path) => {
        const side = await sideOf(path, old);
        if (!side) return null;
        const kind = normalizeKind(side.kind);
        return {
          kind,
          mime: side.mime,
          size: side.size,
          // A symlink side's content is its stored target text.
          linkTarget:
            kind === "symlink" && side.content_b64 !== null
              ? decodeTextLossy(bytesFromBase64(side.content_b64), "")
              : "",
        };
      },
      read,
      range,
    };
  }

  return { old: makeSide(true), new: makeSide(false) };
}

