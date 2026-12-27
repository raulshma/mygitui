/**
 * DiffViewer media + change-note bodies (ADR 0020): with preview
 * sources a binary entry renders the hex compare (small sides) through
 * MediaCompare; submodule and mode-only entries render their
 * change-note from payload metadata alone.
 */

import { cleanup, render, screen, waitFor } from "@testing-library/svelte";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
// Compile the lazy renderer before waitFor starts its one-second DOM timeout.
import "./MediaCompare.svelte";
import DiffViewer from "$lib/components/diff/DiffViewer.svelte";
import type { FileDiff } from "$lib/ipc/types";
import type { DiffSources, PreviewSource } from "$lib/preview/sources";

beforeAll(() => {
  if (!Element.prototype.scrollTo) {
    Element.prototype.scrollTo = () => {};
  }
});

afterEach(() => {
  cleanup();
});

function file(overrides: Partial<FileDiff> = {}): FileDiff {
  return {
    path: "data.bin",
    old_path: null,
    binary: true,
    is_image: false,
    additions: 0,
    deletions: 0,
    hunks: [],
    ...overrides,
  };
}

function fakeSource(
  kind: string,
  mime: string,
  bytes: readonly number[],
): PreviewSource {
  const all = Uint8Array.from(bytes);
  return {
    info: vi.fn().mockResolvedValue({
      kind,
      mime,
      size: all.length,
      linkTarget: "",
    }),
    read: vi.fn().mockResolvedValue(all),
    range: vi.fn().mockImplementation((_path: string, offset: number, length: number) =>
      Promise.resolve(all.subarray(offset, offset + length)),
    ),
  };
}

describe("DiffViewer media compare (ADR 0020)", () => {
  it("renders a hex compare with differing bytes marked for small binary sides", async () => {
    const sources: DiffSources = {
      old: fakeSource("binary", "application/octet-stream", [0xde, 0xad, 0x00, 0x01]),
      new: fakeSource("binary", "application/octet-stream", [0xde, 0xbe, 0x00, 0x02]),
    };
    const { container } = render(DiffViewer, {
      props: {
        files: [
          file({
            status: "modified",
            old_mode: 0o100644,
            new_mode: 0o100644,
            old_size: 4,
            new_size: 4,
          }),
        ],
        sources,
      },
    });

    await waitFor(() => {
      expect(screen.getByText("Old — data.bin")).toBeTruthy();
    });
    expect(screen.getByText("New — data.bin")).toBeTruthy();
    // Bytes 1 and 3 differ on both sides → marked cells exist.
    const marked = container.querySelectorAll('[class*="diff-hl-bg"]');
    expect(marked.length).toBeGreaterThan(0);
    // The common byte renders on both sides.
    expect(container.textContent).toContain("de");
  });

  it("renders the metadata strip (status, modes, sizes) above the compare", async () => {
    const sources: DiffSources = {
      old: fakeSource("binary", "application/octet-stream", [1]),
      new: fakeSource("binary", "application/octet-stream", [2]),
    };
    render(DiffViewer, {
      props: {
        files: [
          file({
            path: "blob.dat",
            status: "modified",
            old_mode: 0o100644,
            new_mode: 0o100755,
            old_size: 1,
            new_size: 1,
          }),
        ],
        sources,
      },
    });
    await waitFor(() => {
      expect(screen.getByText(/100644/)).toBeTruthy();
    });
    expect(screen.getByText(/100755/)).toBeTruthy();
  });
});

describe("DiffViewer change notes (ADR 0020)", () => {
  it("renders a submodule move from the payload metadata", async () => {
    render(DiffViewer, {
      props: {
        files: [
          file({
            path: "vendor/lib",
            binary: false,
            status: "modified",
            submodule: {
              old_commit: "aaaa1111bbbb2222",
              new_commit: "cccc3333dddd4444",
            },
          }),
        ],
      },
    });
    await waitFor(() => {
      expect(screen.getByText("Submodule")).toBeTruthy();
    });
    expect(screen.getByText(/aaaa1111bbbb/)).toBeTruthy();
    expect(screen.getByText(/cccc3333dddd/)).toBeTruthy();
  });

  it("renders a mode-only change as a mode line", async () => {
    render(DiffViewer, {
      props: {
        files: [
          file({
            path: "run.sh",
            binary: false,
            status: "modified",
            old_mode: 0o100644,
            new_mode: 0o100755,
          }),
        ],
      },
    });
    await waitFor(() => {
      expect(screen.getByText(/Mode 100644/)).toBeTruthy();
    });
    expect(screen.getByText(/100755/)).toBeTruthy();
  });

  it("renders a symlink target change as a card", async () => {
    render(DiffViewer, {
      props: {
        files: [
          file({
            path: "link.txt",
            binary: false,
            status: "modified",
            old_mode: 0o120000,
            new_mode: 0o120000,
            old_link_target: "one.txt",
            link_target: "two.txt",
          }),
        ],
      },
    });
    await waitFor(() => {
      expect(screen.getByText("one.txt")).toBeTruthy();
    });
    expect(screen.getByText("two.txt")).toBeTruthy();
  });
});
