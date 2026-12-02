/**
 * Tests for the overview inline diff (`OverviewFileDiff.svelte`): the
 * per-repo stream slot, page landing / empty / error states, and the
 * stale-stream guard — a late page of a superseded (or torn-down) stream
 * never lands (the cleanup bumps the guard, not just the re-run).
 */

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/svelte";
import { flushSync } from "svelte";
import OverviewFileDiff from "./OverviewFileDiff.svelte";
import type { DiffSide } from "$lib/ipc/types";

interface StreamCall {
  onPage: (files: unknown[]) => void;
  finish: () => void;
  reject: (err: unknown) => void;
}

const calls: StreamCall[] = [];

const streamDiffMock = vi.fn(
  (
    _repoId: string,
    _old: DiffSide,
    _new: DiffSide,
    onPage: (files: unknown[]) => void,
    _paths?: string[],
    _consumerId?: string,
    _ignoreWs?: boolean,
  ) => {
    let finish!: () => void;
    let reject!: (err: unknown) => void;
    const promise = new Promise<void>((res, rej) => {
      finish = res;
      reject = rej;
    });
    calls.push({ onPage, finish, reject });
    return promise;
  },
);

vi.mock("$lib/ipc/client", () => ({
  streamDiff: (...args: Parameters<typeof streamDiffMock>) => streamDiffMock(...args),
  // `imageLoad` imports these transitively; never called in this suite.
  readBlob: vi.fn(),
  readFile: vi.fn(),
}));

// The viewer itself has its own suite; stubbed so this test exercises the
// stream wiring + stale guards only.
vi.mock("$lib/components/diff/DiffViewer.svelte", () => ({
  default: () => "",
}));

function file(path: string): unknown {
  return {
    path,
    old_path: null,
    binary: false,
    is_image: false,
    additions: 1,
    deletions: 0,
    hunks: [],
  };
}

afterEach(() => {
  cleanup();
  calls.length = 0;
  streamDiffMock.mockClear();
});

describe("OverviewFileDiff", () => {
  it("streams one file's diff over the per-repo slot and lands pages", async () => {
    render(OverviewFileDiff, { repoId: "r1", path: "src/a.ts", side: "worktree" });
    await flushMicro();

    expect(calls).toHaveLength(1);
    // The stream is scoped: only this file, one slot per repo (two expanded
    // rows must not supersede each other backend-side).
    expect(streamDiffMock.mock.calls[0]![0]).toBe("r1");
    expect(streamDiffMock.mock.calls[0]![4]).toEqual(["src/a.ts"]);
    expect(streamDiffMock.mock.calls[0]![5]).toBe("overview-diff-r1");
    expect(screen.getByText("Loading diff…")).toBeTruthy();

    calls[0]!.onPage([file("src/a.ts")]);
    await flushMicro();
    // The viewer (stubbed) replaced the loading row.
    expect(screen.queryByText("Loading diff…")).toBeNull();
    expect(screen.queryByText("No differences")).toBeNull();

    calls[0]!.finish();
    await flushMicro();
  });

  it("an exhausted empty stream renders the empty state, not a spinner", async () => {
    render(OverviewFileDiff, { repoId: "r1", path: "src/b.ts", side: "index" });
    await flushMicro();
    calls[0]!.finish();
    await flushMicro();
    expect(screen.getByText("No differences")).toBeTruthy();
  });

  it("a failed stream renders the error state with a working Retry", async () => {
    render(OverviewFileDiff, { repoId: "r1", path: "src/c.ts", side: "worktree" });
    await flushMicro();
    calls[0]!.reject(new Error("backend dropped the handle"));
    await flushMicro();

    expect(screen.getByText("Diff failed")).toBeTruthy();
    expect(screen.getByText("backend dropped the handle")).toBeTruthy();

    // Retry re-runs the stream: a fresh call, loading state again.
    fireEvent.click(screen.getByRole("button", { name: "Retry loading the diff" }));
    await flushMicro();
    expect(calls).toHaveLength(2);
    expect(screen.getByText("Loading diff…")).toBeTruthy();

    calls[1]!.onPage([file("src/c.ts")]);
    await flushMicro();
    expect(screen.queryByText("Loading diff…")).toBeNull();
  });

  it("drops a late page of a superseded stream (stale guard)", async () => {
    render(OverviewFileDiff, { repoId: "r1", path: "src/d.ts", side: "worktree" });
    await flushMicro();

    // The first stream fails; Retry opens a fresh one.
    calls[0]!.reject(new Error("gone"));
    await flushMicro();
    fireEvent.click(screen.getByRole("button", { name: "Retry loading the diff" }));
    await flushMicro();
    expect(screen.getByText("Loading diff…")).toBeTruthy();

    // A page of the SUPERSEDED stream arriving now must not land: the
    // guard drops it and the loading row stands until the fresh stream's
    // own page swaps in.
    calls[0]!.onPage([file("src/d.ts")]);
    await flushMicro();
    expect(screen.getByText("Loading diff…")).toBeTruthy();

    calls[1]!.onPage([file("src/d.ts")]);
    await flushMicro();
    expect(screen.queryByText("Loading diff…")).toBeNull();
  });

  it("a page arriving after teardown finds the guard closed", async () => {
    const { unmount } = render(OverviewFileDiff, {
      repoId: "r1",
      path: "src/e.ts",
      side: "worktree",
    });
    await flushMicro();
    unmount();

    // The stream keeps running backend-side; its late page must be a no-op
    // against dead component state (no throw, no resurrection).
    expect(() => calls[0]!.onPage([file("src/e.ts")])).not.toThrow();
  });
});

/** Drains the microtask queue + one effect flush (stream callbacks land). */
async function flushMicro(): Promise<void> {
  await Promise.resolve();
  await flushSync();
  await Promise.resolve();
}
