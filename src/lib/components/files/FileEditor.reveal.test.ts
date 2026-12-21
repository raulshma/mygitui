import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, render } from "@testing-library/svelte";
import { tick } from "svelte";
import type { FileMeta } from "$lib/ipc/types";
import FileEditor from "./FileEditor.svelte";

const meta: FileMeta = {
  path: "a.ts",
  size: 10,
  kind: "text",
  readonly: false,
  mtime_ms: 1,
};

afterEach(() => {
  cleanup();
});

describe("FileEditor reveal acknowledgement", () => {
  it("acknowledges a pending reveal when the file load fails", async () => {
    const onRevealApplied = vi.fn();
    render(FileEditor, {
      props: {
        repoId: "repo-1",
        path: "a.ts",
        meta,
        io: {
          read: () => Promise.reject(new Error("read blew up")),
          write: () => Promise.resolve({ mtime_ms: 2 }),
          stat: () => Promise.resolve({ mtime_ms: 1 }),
        },
        reveal: { path: "a.ts", line: 3, column: 6, length: 6, nonce: 7 },
        onRevealApplied,
      },
    });

    await vi.waitFor(() => {
      expect(onRevealApplied).toHaveBeenCalledWith(7);
    });
    await tick();
    expect(onRevealApplied).toHaveBeenCalledTimes(1);
  });
});
