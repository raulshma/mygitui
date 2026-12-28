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

// ---------------------------------------------------------------------------
// Task 1.15: visible "Go to commit" field + disjoint (Ctrl/Cmd-click) select
// ---------------------------------------------------------------------------

describe("HistoryView go-to-commit + disjoint multi-select (task 1.15)", () => {
  async function renderLoaded(count: number, extraProps: Record<string, unknown> = {}) {
    const rendered = render(HistoryView, {
      props: { repoId: "repo-jump", variant: "sidebar", ...extraProps },
    });
    await tick();
    const scroller = rendered.container.querySelector<HTMLElement>(".scroller")!;
    Object.defineProperty(scroller, "clientHeight", { value: 300, configurable: true });
    logStreams[0]?.onmessage(makePage(count));
    await tick();
    return { ...rendered, scroller };
  }

  function jumpInput(container: HTMLElement): HTMLInputElement {
    return container.querySelector<HTMLInputElement>('input[aria-label="Go to commit"]')!;
  }

  function actionCount(onActionsChange: ReturnType<typeof vi.fn>): number {
    const last = onActionsChange.mock.calls.at(-1)?.[0] as { count: number } | undefined;
    return last?.count ?? -1;
  }

  it("shows the Go to commit field in the header without any palette event, and Enter on a full sha selects the row", async () => {
    const { container } = await renderLoaded(5);
    const input = jumpInput(container);
    expect(input).toBeTruthy();
    expect(input.placeholder).toContain("Go to commit");
    expect(container.querySelector('button[aria-label="Go to commit"]')).toBeTruthy();

    input.value = makeCommit(2).sha;
    await fireEvent.keyDown(input, { key: "Enter" });
    await tick();

    expect(container.querySelector("#commit-row-2")?.classList.contains("selected")).toBe(true);
    expect(container.querySelector(".jump-error")).toBeNull();
  });

  it("resolves a branch name through repo_refs", async () => {
    setTransport(((command: string, args?: Record<string, unknown>) => {
      if (command === "repo_log_stream") {
        const ch = args?.on_page as { onmessage: (page: LogPage) => void } | undefined;
        if (ch) logStreams.push(ch);
        return Promise.resolve();
      }
      if (command === "repo_refs") {
        return Promise.resolve([["refs/heads/feature", makeCommit(1).sha]]);
      }
      if (command === "branch_list") return Promise.resolve([]);
      return Promise.resolve(null);
    }) as Transport);

    const { container } = await renderLoaded(5);
    const input = jumpInput(container);
    input.value = "feature";
    await fireEvent.click(container.querySelector('button[aria-label="Go to commit"]')!);
    await vi.waitFor(() => {
      expect(container.querySelector("#commit-row-1")?.classList.contains("selected")).toBe(true);
    });
  });

  it("surfaces unresolvable refs and empty input inline (never only a toast)", async () => {
    const { container } = await renderLoaded(5);
    const input = jumpInput(container);

    input.value = "no-such-branch";
    await fireEvent.click(container.querySelector('button[aria-label="Go to commit"]')!);
    await vi.waitFor(() => {
      expect(container.querySelector(".jump-error")?.textContent).toContain(
        "No commit, branch, or tag matches “no-such-branch”",
      );
    });

    input.value = "";
    await fireEvent.click(container.querySelector('button[aria-label="Go to commit"]')!);
    await vi.waitFor(() => {
      expect(container.querySelector(".jump-error")?.textContent).toContain(
        "Enter a sha, branch, or tag",
      );
    });
  });

  it("Ctrl/Cmd-click toggles disjoint commits into the effective selection (action count follows)", async () => {
    const onActionsChange = vi.fn();
    const { container } = await renderLoaded(5, { onActionsChange });
    const rows = container.querySelectorAll<HTMLElement>(".row");
    expect(rows).toHaveLength(5);

    await fireEvent.click(rows[0]!);
    expect(actionCount(onActionsChange)).toBe(1);

    // Ctrl-click a scattered row: both commits are in the pick set.
    await fireEvent.click(rows[2]!, { ctrlKey: true });
    expect(actionCount(onActionsChange)).toBe(2);
    expect(rows[0]!.getAttribute("aria-selected")).toBe("true");
    expect(rows[0]!.classList.contains("multisel")).toBe(true);

    // Ctrl-clicking it again toggles it back out.
    await fireEvent.click(rows[2]!, { ctrlKey: true });
    expect(actionCount(onActionsChange)).toBe(1);

    // And the plain-clicked row0 toggles off too (leaving an empty pick set).
    await fireEvent.click(rows[0]!, { metaKey: true });
    expect(actionCount(onActionsChange)).toBe(0);
    expect(rows[0]!.classList.contains("multisel")).toBe(false);
  });

  it("shift-click range REPLACES the disjoint toggled set", async () => {
    const onActionsChange = vi.fn();
    const { container } = await renderLoaded(5, { onActionsChange });
    const rows = container.querySelectorAll<HTMLElement>(".row");

    await fireEvent.click(rows[0]!); // anchor + single
    await fireEvent.click(rows[4]!, { ctrlKey: true }); // disjoint far row
    expect(actionCount(onActionsChange)).toBe(2);
    expect(rows[4]!.getAttribute("aria-selected")).toBe("true");

    // Shift-click near the anchor: range 0..1 only — row 4 drops out.
    await fireEvent.click(rows[1]!, { shiftKey: true });
    expect(actionCount(onActionsChange)).toBe(2);
    expect(rows[4]!.getAttribute("aria-selected")).toBe("false");
    expect(rows[1]!.classList.contains("selected")).toBe(true);
  });

  it("Ctrl+ArrowDown moves and toggles the landed row; Ctrl+Space toggles in place", async () => {
    const onActionsChange = vi.fn();
    const { container, scroller } = await renderLoaded(5, { onActionsChange });
    const rows = container.querySelectorAll<HTMLElement>(".row");

    await fireEvent.click(rows[0]!);
    expect(actionCount(onActionsChange)).toBe(1);

    await fireEvent.keyDown(scroller, { key: "ArrowDown", ctrlKey: true });
    await tick();
    expect(actionCount(onActionsChange)).toBe(2);
    expect(rows[1]!.classList.contains("selected")).toBe(true);

    await fireEvent.keyDown(scroller, { key: " ", ctrlKey: true });
    await tick();
    expect(actionCount(onActionsChange)).toBe(1);
  });
});

// ---------------------------------------------------------------------------
// Task 1.13: batch-1 filter popover fields + inline regex/range validation
// ---------------------------------------------------------------------------

describe("HistoryView batch-1 filter popover (task 1.13)", () => {
  async function renderWithFiltersOpen() {
    // The shared mock answers `branch_list`, but the client command is
    // `branches` — opening the popover evaluates the scope derived from it,
    // so answer `branches` with [] here (the default null would crash it).
    setTransport(((command: string, args?: Record<string, unknown>) => {
      if (command === "repo_log_stream") {
        const ch = args?.on_page as { onmessage: (page: LogPage) => void } | undefined;
        if (ch) logStreams.push(ch);
        return Promise.resolve();
      }
      if (command === "branches") return Promise.resolve([]);
      if (command === "repo_refs") return Promise.resolve([]);
      return Promise.resolve(null);
    }) as Transport);
    const rendered = render(HistoryView, {
      props: { repoId: "repo-filters", variant: "sidebar" },
    });
    await tick();
    const scroller = rendered.container.querySelector<HTMLElement>(".scroller")!;
    Object.defineProperty(scroller, "clientHeight", { value: 300, configurable: true });
    logStreams[0]?.onmessage(makePage(3));
    await tick();
    const toggle = rendered.container.querySelector<HTMLElement>(
      'button[aria-label^="Filters"]',
    )!;
    await fireEvent.click(toggle);
    await tick();
    return rendered;
  }

  it("renders the batch-1 fields and counts them in the filter badge", async () => {
    const { container } = await renderWithFiltersOpen();

    expect(document.querySelector('input[aria-label="Filter by committer"]')).toBeTruthy();
    expect(
      document.querySelector('input[aria-label="Commit range A..B or A...B (Enter applies)"]'),
    ).toBeTruthy();
    expect(document.querySelector('input[aria-label="Excluded refs (comma separated)"]')).toBeTruthy();
    expect(document.querySelector('select[aria-label="Merge commits"]')).toBeTruthy();
    expect(document.querySelector('[aria-label="First-parent only"]')).toBeTruthy();
    expect(document.querySelector('[aria-label="Invert the search match"]')).toBeTruthy();
    expect(document.querySelector('[aria-label="Compare filter dates against author dates"]')).toBeTruthy();
    expect(document.querySelector('[aria-label="Regex search ignores case"]')).toBeTruthy();

    // Toggling first-parent lights the badge (batch-1 fields count as active).
    await fireEvent.click(document.querySelector('[aria-label="First-parent only"]')!);
    await tick();
    expect(
      document.querySelector('button[aria-label="Filters — 1 active"]'),
    ).toBeTruthy();
  });

  it("shows an inline error for an invalid search regex before any stream error", async () => {
    const { container } = await renderWithFiltersOpen();
    const regexToggle = document.querySelector('[aria-label="Treat the search text as a regular expression"]')!;
    await fireEvent.click(regexToggle);
    await tick();

    const search = document.querySelector<HTMLInputElement>('input[aria-label="Search commit text"]')!;
    await fireEvent.input(search, { target: { value: "(bad" } });
    await tick();
    expect(document.querySelector(".regex-error")?.textContent).toContain("Invalid regex");
  });

  it("validates the range input on submit and reports a missing merge base inline", async () => {
    const { container } = await renderWithFiltersOpen();
    const range = document.querySelector<HTMLInputElement>(
      'input[aria-label="Commit range A..B or A...B (Enter applies)"]',
    )!;

    await fireEvent.input(range, { target: { value: "not-a-range" } });
    await fireEvent.keyDown(range, { key: "Enter" });
    await tick();
    expect(document.querySelector(".range-error")?.textContent).toContain("A..B");

    // Symmetric range: the mocked repo_merge_base resolves null (transport
    // default), so submission surfaces the no-merge-base inline error.
    await fireEvent.input(range, { target: { value: "main...feature" } });
    await fireEvent.keyDown(range, { key: "Enter" });
    await vi.waitFor(() => {
      expect(document.querySelector(".range-error")?.textContent).toContain(
        "No merge base between main and feature",
      );
    });
  });

  it("reloads stream and clears rangeError when switching repoId and root", async () => {
    const streamRepoIds: string[] = [];
    const streamsByRepo = new Map<string, { onmessage: (page: LogPage) => void }>();
    setTransport(((command: string, args?: Record<string, unknown>) => {
      if (command === "repo_log_stream") {
        const rid = String(args?.repo_id ?? "");
        const ch = args?.on_page as { onmessage: (page: LogPage) => void } | undefined;
        streamRepoIds.push(rid);
        if (ch) streamsByRepo.set(rid, ch);
        return Promise.resolve();
      }
      if (command === "branches") return Promise.resolve([]);
      if (command === "repo_refs") return Promise.resolve([]);
      return Promise.resolve(null);
    }) as Transport);

    const rendered = render(HistoryView, {
      props: { repoId: "repo-local", root: "/wt/main", variant: "sidebar" },
    });
    await tick();
    streamsByRepo.get("repo-local")?.onmessage(makePage(2));
    await tick();

    await fireEvent.click(
      rendered.container.querySelector('button[aria-label^="Filters"]')!,
    );
    await tick();
    const range = document.querySelector<HTMLInputElement>(
      'input[aria-label="Commit range A..B or A...B (Enter applies)"]',
    )!;
    await fireEvent.input(range, { target: { value: "not-a-range" } });
    await fireEvent.keyDown(range, { key: "Enter" });
    await tick();
    expect(document.querySelector(".range-error")?.textContent).toContain("A..B");

    await rendered.rerender({
      repoId: "repo-host",
      root: "host://host_1/srv/repo",
      variant: "sidebar",
    });
    await tick();
    expect(streamRepoIds).toEqual(["repo-local", "repo-host"]);
    expect(document.querySelector(".range-error")).toBeNull();
  });
});
