/**
 * MediaCompare chrome gating: the metadata strip (status / modes /
 * sizes / oids) is content chrome, so it renders only once a side's
 * content branch is actually on screen — never over the loading state
 * at init, and never over the both-sides-unavailable error.
 */

import { cleanup, render, screen, waitFor } from "@testing-library/svelte";
import { afterEach, describe, expect, it, vi } from "vitest";
import MediaCompare from "$lib/components/diff/MediaCompare.svelte";
import type { FileDiff } from "$lib/ipc/types";
import type { DiffSources, PreviewSource, SideInfo } from "$lib/preview/sources";

afterEach(() => cleanup());

function mediaFile(overrides: Partial<FileDiff> = {}): FileDiff {
  return {
    path: "data.bin",
    old_path: null,
    binary: true,
    is_image: false,
    additions: 0,
    deletions: 0,
    hunks: [],
    status: "modified",
    old_mode: 0o100644,
    new_mode: 0o100644,
    old_size: 4,
    new_size: 4,
    ...overrides,
  };
}

function pendingSource(): PreviewSource {
  return {
    info: vi.fn(() => new Promise<SideInfo | null>(() => {})),
    read: vi.fn(() => new Promise<Uint8Array<ArrayBuffer>>(() => {})),
    range: vi.fn(() => new Promise<Uint8Array<ArrayBuffer>>(() => {})),
  };
}

function nullSource(): PreviewSource {
  return {
    info: vi.fn().mockResolvedValue(null),
    read: vi.fn().mockRejectedValue(new Error("no such path")),
    range: vi.fn().mockRejectedValue(new Error("no such path")),
  };
}

function fakeSource(bytes: readonly number[]): PreviewSource {
  const all = Uint8Array.from(bytes);
  return {
    info: vi.fn().mockResolvedValue({
      kind: "binary",
      mime: "application/octet-stream",
      size: all.length,
      linkTarget: "",
    }),
    read: vi.fn().mockResolvedValue(all),
    range: vi.fn().mockImplementation((_path: string, offset: number, length: number) =>
      Promise.resolve(all.subarray(offset, offset + length)),
    ),
  };
}

describe("MediaCompare metadata strip gating", () => {
  it("hides the meta strip while side info is still loading (init)", async () => {
    const sources: DiffSources = { old: pendingSource(), new: pendingSource() };
    const { container } = render(MediaCompare, {
      props: { file: mediaFile(), sources },
    });

    expect(await screen.findByText("Loading preview…")).toBeTruthy();
    expect(container.querySelector(".meta")).toBeNull();
    expect(screen.queryByText("Modified")).toBeNull();
    expect(container.textContent).not.toContain("100644");
  });

  it("hides the meta strip when both sides are unavailable (load failure)", async () => {
    const sources: DiffSources = { old: nullSource(), new: nullSource() };
    const { container } = render(MediaCompare, {
      props: { file: mediaFile(), sources },
    });

    expect(await screen.findByText(/Preview unavailable on this lane/)).toBeTruthy();
    expect(container.querySelector(".meta")).toBeNull();
    expect(container.textContent).not.toContain("100644");
  });

  it("shows the meta strip once the compare content renders", async () => {
    const sources: DiffSources = {
      old: fakeSource([0xde, 0xad, 0x00, 0x01]),
      new: fakeSource([0xde, 0xbe, 0x00, 0x02]),
    };
    const { container } = render(MediaCompare, {
      props: { file: mediaFile(), sources },
    });

    await waitFor(() => {
      expect(screen.getByText("Old — data.bin")).toBeTruthy();
    });
    expect(container.querySelector(".meta")).toBeTruthy();
    expect(screen.getByText("Modified")).toBeTruthy();
  });
});
