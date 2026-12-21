/**
 * Preview-source seams (ADR 0020): the Host-lane `too_large` → chunked
 * range assembly, the torn-read guard, and the PR lane's merge-base
 * refs + shared per-file blob fetch. The IPC client is mocked; these
 * exercise `sources.ts` logic only.
 */

import { beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("$lib/ipc/client", () => ({
  blobInfo: vi.fn(),
  readBlob: vi.fn(),
  readRange: vi.fn(),
  forgePrBlob: vi.fn(),
  forgePrBlobRange: vi.fn(),
  forgePrRefs: vi.fn(),
  isTooLargeError: (err: unknown) => err instanceof Error && err.message === "too_large",
}));

import { bytesToBase64 } from "$lib/base64";
import {
  blobInfo,
  forgePrBlob,
  forgePrBlobRange,
  forgePrRefs,
  readBlob,
  readRange,
} from "$lib/ipc/client";
import type { FileDiff } from "$lib/ipc/types";
import {
  OverCapError,
  prDiffSources,
  repoSideSource,
} from "./sources";

const mockBlobInfo = vi.mocked(blobInfo);
const mockReadBlob = vi.mocked(readBlob);
const mockReadRange = vi.mocked(readRange);
const mockForgePrBlob = vi.mocked(forgePrBlob);
const mockForgePrBlobRange = vi.mocked(forgePrBlobRange);
const mockForgePrRefs = vi.mocked(forgePrRefs);

function bytesOf(values: readonly number[]): Uint8Array<ArrayBuffer> {
  return Uint8Array.from(values);
}

beforeEach(() => {
  vi.clearAllMocks();
});

describe("repoSideSource.read", () => {
  it("returns a whole read unchanged", async () => {
    mockReadBlob.mockResolvedValue(bytesOf([1, 2, 3]));
    const source = repoSideSource("repo1", "worktree");
    expect([...(await source.read("a.bin"))]).toEqual([1, 2, 3]);
    expect(mockReadRange).not.toHaveBeenCalled();
  });

  it("assembles range chunks after a too_large answer", async () => {
    mockReadBlob.mockRejectedValue(new Error("too_large"));
    mockReadRange
      .mockResolvedValueOnce({ bytes: bytesOf([0, 1, 2, 3]), size: 10 })
      .mockResolvedValueOnce({ bytes: bytesOf([4, 5, 6, 7]), size: 10 })
      .mockResolvedValueOnce({ bytes: bytesOf([8, 9]), size: 10 });
    const source = repoSideSource("repo1", { commit: "abc" });
    const all = await source.read("big.bin");
    expect([...all]).toEqual([0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
    expect(mockReadRange).toHaveBeenCalledTimes(3);
    expect(mockReadRange.mock.calls[0]?.[3]).toBe(0);
    expect(mockReadRange.mock.calls[1]?.[3]).toBe(4);
  });

  it("rejects a torn file that shrank mid-assembly", async () => {
    mockReadBlob.mockRejectedValue(new Error("too_large"));
    mockReadRange
      .mockResolvedValueOnce({ bytes: bytesOf([0, 1, 2, 3]), size: 10 })
      .mockResolvedValueOnce({ bytes: bytesOf([]), size: 10 });
    const source = repoSideSource("repo1", "worktree");
    await expect(source.read("gone.bin")).rejects.toThrow(/changed while it was read/);
  });

  it("propagates non-too_large failures untouched", async () => {
    mockReadBlob.mockRejectedValue(new Error("boom"));
    const source = repoSideSource("repo1", "worktree");
    await expect(source.read("a.bin")).rejects.toThrow("boom");
    expect(mockReadRange).not.toHaveBeenCalled();
  });

  it("maps blobInfo onto SideInfo", async () => {
    mockBlobInfo.mockResolvedValue({
      size: 42,
      kind: "pdf",
      mime: "application/pdf",
      link_target: null,
    });
    const source = repoSideSource("repo1", "head");
    await expect(source.info("doc.pdf")).resolves.toEqual({
      kind: "pdf",
      mime: "application/pdf",
      size: 42,
      linkTarget: "",
    });
  });
});

function prFile(overrides: Partial<FileDiff> = {}): FileDiff {
  return {
    path: "img.png",
    old_path: null,
    binary: true,
    is_image: true,
    additions: 0,
    deletions: 0,
    hunks: [],
    ...overrides,
  };
}

describe("prDiffSources", () => {
  it("reads the old side at the merge base and shares one blob fetch per file", async () => {
    mockForgePrRefs.mockResolvedValue({
      base_sha: "tip-base",
      head_sha: "head1",
      merge_base_sha: "mergebase1",
    });
    mockForgePrBlob.mockResolvedValue({
      base: { oid: "o1", size: 3, kind: "image", mime: "image/png", content_b64: "AAEC" },
      head: { oid: "o2", size: 3, kind: "image", mime: "image/png", content_b64: "AQID" },
    });
    const files = [prFile({ path: "new.png", old_path: "old.png" })];
    const sources = prDiffSources("repo1", 7, files);

    const newInfo = await sources.new.info("new.png");
    const oldInfo = await sources.old.info("old.png");
    expect(newInfo?.kind).toBe("image");
    expect(oldInfo?.kind).toBe("image");
    expect([...(await sources.old.read("old.png"))]).toEqual([0, 1, 2]);
    expect([...(await sources.new.read("new.png"))]).toEqual([1, 2, 3]);

    expect(mockForgePrRefs).toHaveBeenCalledTimes(1);
    expect(mockForgePrBlob).toHaveBeenCalledTimes(1);
    expect(mockForgePrBlob).toHaveBeenCalledWith("repo1", "new.png", {
      previousPath: "old.png",
      baseSha: "mergebase1",
      headSha: "head1",
    });
  });

  it("reports an over-cap side by metadata and refusing its read", async () => {
    mockForgePrRefs.mockResolvedValue({
      base_sha: "b",
      head_sha: "h",
      merge_base_sha: "mb",
    });
    mockForgePrBlob.mockResolvedValue({
      base: null,
      head: {
        oid: "o2",
        size: 40 * 1024 * 1024,
        kind: "binary",
        mime: "application/octet-stream",
        content_b64: null,
      },
    });
    const sources = prDiffSources("repo1", 9, [prFile()]);
    await expect(sources.old.info("img.png")).resolves.toBeNull();
    const headInfo = await sources.new.info("img.png");
    expect(headInfo?.size).toBe(40 * 1024 * 1024);
    await expect(sources.new.read("img.png")).rejects.toBeInstanceOf(OverCapError);
  });

  it("assembles a lane-capped side from forge_pr_blob_range slices", async () => {
    mockForgePrRefs.mockResolvedValue({
      base_sha: "b",
      head_sha: "h",
      merge_base_sha: "mb",
    });
    // The pair answer carries no content (the Host lane's one-frame
    // budget); the range lane slices the same blob by offset.
    mockForgePrBlob.mockResolvedValue({
      base: null,
      head: {
        oid: "o2",
        size: 6,
        kind: "image",
        mime: "image/png",
        content_b64: null,
      },
    });
    mockForgePrBlobRange
      .mockResolvedValueOnce({
        oid: "o2",
        size: 6,
        kind: "image",
        mime: "image/png",
        content_b64: bytesToBase64(bytesOf([1, 2, 3])),
      })
      .mockResolvedValueOnce({
        oid: "o2",
        size: 6,
        kind: "image",
        mime: "image/png",
        content_b64: bytesToBase64(bytesOf([4, 5, 6])),
      });
    const sources = prDiffSources("repo1", 9, [prFile()]);

    expect([...(await sources.new.read("img.png"))]).toEqual([1, 2, 3, 4, 5, 6]);
    expect(mockForgePrBlobRange).toHaveBeenCalledTimes(2);
    expect(mockForgePrBlobRange.mock.calls[0]?.[2]).toMatchObject({
      side: "head",
      offset: 0,
    });
    expect(mockForgePrBlobRange.mock.calls[1]?.[2]).toMatchObject({
      side: "head",
      offset: 3,
    });

    // A bare range slice on a lane-capped side goes to the range lane,
    // not through a whole read.
    mockForgePrBlobRange.mockResolvedValueOnce({
      oid: "o2",
      size: 6,
      kind: "image",
      mime: "image/png",
      content_b64: bytesToBase64(bytesOf([2, 3])),
    });
    expect([...(await sources.new.range("img.png", 1, 2))]).toEqual([2, 3]);
    expect(mockForgePrBlobRange.mock.calls[2]?.[2]).toMatchObject({
      side: "head",
      offset: 1,
      length: 2,
    });
  });

  it("names a symlink side's stored target text", async () => {
    mockForgePrRefs.mockResolvedValue({
      base_sha: "b",
      head_sha: "h",
      merge_base_sha: "mb",
    });
    mockForgePrBlob.mockResolvedValue({
      base: null,
      head: {
        oid: "o2",
        size: 13,
        kind: "symlink",
        mime: "inode/symlink",
        content_b64: bytesToBase64(new TextEncoder().encode("../target.txt")),
      },
    });
    const sources = prDiffSources("repo1", 9, [prFile()]);
    const info = await sources.new.info("img.png");
    expect(info?.kind).toBe("symlink");
    expect(info?.linkTarget).toBe("../target.txt");
  });
});
