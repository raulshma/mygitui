/**
 * Focused component tests for HistoryView performance & interaction invariants:
 * - `.row-actions` mounts on demand only for hovered or focused rows (U6)
 * - `onScroll` coalesces bursts into one rAF and cancels on destroy (U5)
 */

import { cleanup, fireEvent, render } from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Transport } from "$lib/ipc/client";
import { resetTransport, setTransport } from "$lib/ipc/client";
import type { CommitInfo, GraphRow, LogPage } from "$lib/ipc/types";
import HistoryView from "./HistoryView.svelte";

function makeCommit(i: number): CommitInfo {
  const sha = (i + 1).toString(16).padStart(40, "0");
  return {
    sha,
    parents: i > 0 ? [i.toString(16).padStart(40, "0")] : [],
    author: { name: `Author ${i}`, email: `a${i}@example.com`, time: 1_700_000_000 + i, offset_minutes: 0 },
    committer: { name: `Author ${i}`, email: `a${i}@example.com`, time: 1_700_000_000 + i, offset_minutes: 0 },
    summary: `commit ${i}`,
    refs: i === 1 ? ["refs/heads/feature"] : [],
  };
}

function makePage(count: number): LogPage {
  const commits = Array.from({ length: count }, (_, i) => makeCommit(i));
  const rows: GraphRow[] = commits.map((c) => ({
    sha: c.sha,
    lane: 0,
    edges: [{ from: 0, to: 0 }],
    lane_count: 1,
  }));
  return { commits, rows, next_cursor: null, generation: 0 };
}

let logStreams: Array<{ onmessage: (page: LogPage) => void }> = [];

beforeEach(() => {
  logStreams = [];
  setTransport(((command: string, args?: Record<string, unknown>) => {
    if (command === "repo_log_stream") {
      const ch = args?.on_page as { onmessage: (page: LogPage) => void } | undefined;
      if (ch) logStreams.push(ch);
      return Promise.resolve();
    }
    if (command === "branch_list") return Promise.resolve([]);
    if (command === "repo_refs") return Promise.resolve([]);
    return Promise.resolve(null);
  }) as Transport);
});

afterEach(() => {
  cleanup();
  resetTransport();
  vi.restoreAllMocks();
});

describe("HistoryView row actions & scroll coalescing", () => {
  it("mounts .row-actions only for the hovered or focused row", async () => {
    const { container } = render(HistoryView, {
      props: { repoId: "repo-1", variant: "sidebar" },
    });
    await tick();

    // Deliver 5 commits and size the scroller so rows render.
    const scroller = container.querySelector<HTMLElement>(".scroller")!;
    Object.defineProperty(scroller, "clientHeight", { value: 300, configurable: true });
    logStreams[0]?.onmessage(makePage(5));
    await tick();

    const rows = container.querySelectorAll<HTMLElement>(".row");
    expect(rows.length).toBe(5);
    // Idle list: zero .row-actions clusters mounted across all rows.
    expect(container.querySelectorAll(".row-actions")).toHaveLength(0);

    // Hovering row 1 mounts .row-actions on row 1 only.
    await fireEvent.pointerEnter(rows[1]!);
    expect(container.querySelectorAll(".row-actions")).toHaveLength(1);
    expect(rows[1]!.querySelector(".sha-copy")).toBeTruthy();
    expect(rows[1]!.querySelector(".checkout-action")).toBeTruthy();
    expect(rows[1]!.querySelector(".branch-action")).toBeTruthy();

    // Leaving row 1 unmounts .row-actions again.
    await fireEvent.pointerLeave(rows[1]!);
    expect(container.querySelectorAll(".row-actions")).toHaveLength(0);

    // Keyboard focus on row 2 mounts .row-actions and keeps it while moving within the row.
    await fireEvent.focusIn(rows[2]!);
    expect(container.querySelectorAll(".row-actions")).toHaveLength(1);
    const copyBtn = rows[2]!.querySelector<HTMLElement>(".sha-copy")!;
    await fireEvent.focusOut(rows[2]!, { relatedTarget: copyBtn });
    expect(container.querySelectorAll(".row-actions")).toHaveLength(1);

    // Focus leaving the row unmounts .row-actions.
    await fireEvent.focusOut(rows[2]!, { relatedTarget: scroller });
    expect(container.querySelectorAll(".row-actions")).toHaveLength(0);
  });

  it("coalesces scroll bursts into one rAF and cancels pending rAF on destroy", async () => {
    const callbacks: FrameRequestCallback[] = [];
    let nextId = 1;
    const rafSpy = vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      callbacks.push(cb);
      return nextId++;
    });
    const cancelSpy = vi.spyOn(window, "cancelAnimationFrame");

    const { container, unmount } = render(HistoryView, {
      props: { repoId: "repo-2", variant: "sidebar" },
    });
    await tick();

    const scroller = container.querySelector<HTMLElement>(".scroller")!;
    Object.defineProperty(scroller, "clientHeight", { value: 280, configurable: true });
    logStreams[0]?.onmessage(makePage(50));
    await tick();

    rafSpy.mockClear();
    callbacks.length = 0;

    // Rapid scroll burst schedules only a single animation frame.
    scroller.scrollTop = 28;
    await fireEvent.scroll(scroller);
    scroller.scrollTop = 56;
    await fireEvent.scroll(scroller);
    scroller.scrollTop = 84;
    await fireEvent.scroll(scroller);

    expect(rafSpy).toHaveBeenCalledTimes(1);

    // Flushing the frame runs once; a new scroll can schedule again.
    callbacks.shift()!(16);
    scroller.scrollTop = 112;
    await fireEvent.scroll(scroller);
    expect(rafSpy).toHaveBeenCalledTimes(2);

    // Unmounting cancels the pending scroll frame.
    const pendingId = rafSpy.mock.results.at(-1)?.value;
    unmount();
    expect(cancelSpy).toHaveBeenCalledWith(pendingId);
  });

  it("clears hoveredSha when pointer leaves the scroller or when the hovered row scrolls out of view", async () => {
    const callbacks: FrameRequestCallback[] = [];
    let nextId = 1;
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      callbacks.push(cb);
      return nextId++;
    });

    const { container } = render(HistoryView, {
      props: { repoId: "repo-3", variant: "sidebar" },
    });
    await tick();

    const scroller = container.querySelector<HTMLElement>(".scroller")!;
    Object.defineProperty(scroller, "clientHeight", { value: 280, configurable: true });
    logStreams[0]?.onmessage(makePage(80));
    await tick();

    // Hover row 0, then leave the scroller directly without firing row pointerleave.
    const row0 = container.querySelector<HTMLElement>("#commit-row-0")!;
    await fireEvent.pointerEnter(row0);
    expect(container.querySelectorAll(".row-actions")).toHaveLength(1);

    await fireEvent.pointerLeave(scroller);
    expect(container.querySelectorAll(".row-actions")).toHaveLength(0);

    // Hover row 0 again, then scroll far down so row 0 unmounts without pointerleave.
    await fireEvent.pointerEnter(row0);
    expect(container.querySelectorAll(".row-actions")).toHaveLength(1);

    callbacks.length = 0;
    scroller.scrollTop = 28 * 40;
    await fireEvent.scroll(scroller);
    while (callbacks.length > 0) callbacks.shift()!(16);
    await tick();
    expect(container.querySelector("#commit-row-0")).toBeNull();

    // Scrolling back to top: row 0 remounts without stale hoveredSha / .row-actions.
    scroller.scrollTop = 0;
    await fireEvent.scroll(scroller);
    while (callbacks.length > 0) callbacks.shift()!(16);
    await tick();
    expect(container.querySelector("#commit-row-0")).toBeTruthy();
    expect(container.querySelectorAll(".row-actions")).toHaveLength(0);
  });
});
