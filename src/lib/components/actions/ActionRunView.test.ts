/**
 * Component tests for `ActionRunView.svelte` (U12):
 * - Virtualizes large runs via `VirtualList` (bounded DOM row count).
 * - Preserves monotonic `run.dropped + i` identity so shifting past the
 *   5,000-line cap does not re-parse already-parsed visible lines.
 * - Keeps Copy log, truncation notice on row 0, `follow` auto-scroll pause
 *   (`distance >= 24`), live tail indicator, and single guarded `scrollRaf`.
 */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/svelte";
import { tick } from "svelte";

vi.mock("$lib/ipc/client", () => ({
  actionRun: vi.fn(() => Promise.resolve("run-1")),
  actionCancel: vi.fn(() => Promise.resolve(true)),
  onActionOutput: vi.fn(() => Promise.resolve(() => {})),
  onActionOutputBatch: vi.fn(() => Promise.resolve(() => {})),
  onRepoChanged: vi.fn(() => Promise.resolve(() => {})),
  onCloneProgress: vi.fn(() => Promise.resolve(() => {})),
  onOpProgress: vi.fn(() => Promise.resolve(() => {})),
  onOpLog: vi.fn(() => Promise.resolve(() => {})),
  onAuthRequest: vi.fn(() => Promise.resolve(() => {})),
  onPtyOutput: vi.fn(() => Promise.resolve(() => {})),
  onPtyExit: vi.fn(() => Promise.resolve(() => {})),
}));

import { actionsStore } from "$lib/stores/actions.svelte";
import { resetRepoEvents } from "$lib/events/repoEvents";
import { RUN_LINE_CAP } from "./actionsModel";
import * as actionLog from "./actionLog";
import ActionRunView from "./ActionRunView.svelte";

function makeRun(
  runId: string,
  lines: string[],
  opts: { dropped?: number; done?: boolean; exitCode?: number | null } = {},
) {
  return {
    run_id: runId,
    repo_id: "repo-1",
    name: "Build",
    command: "npm run build",
    lines,
    dropped: opts.dropped ?? 0,
    done: opts.done ?? false,
    exit_code: opts.exitCode ?? null,
    order: 1,
    status: opts.done ? ("success" as const) : ("running" as const),
  };
}

beforeEach(() => {
  actionsStore.stop();
  resetRepoEvents();
});

afterEach(() => {
  cleanup();
  actionsStore.stop();
  resetRepoEvents();
  vi.restoreAllMocks();
});

describe("ActionRunView virtualization and invariants", () => {
  it("virtualizes 5,000 lines instead of mounting all rows and copies the full log", async () => {
    const lines = Array.from({ length: RUN_LINE_CAP }, (_, i) => `line-${i}`);
    actionsStore.hydrateRun(makeRun("run-big", lines, { dropped: 12, done: true, exitCode: 0 }));

    const writeText = vi.fn<(text: string) => Promise<void>>(() => Promise.resolve());
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText },
    });

    const { container } = render(ActionRunView, {
      props: { repoId: "repo-1", runId: "run-big" },
    });
    await tick();

    // VirtualList renders only the visible slice + overscan (far fewer than 5,000).
    const renderedRows = container.querySelectorAll(".log-line:not(.log-live)");
    expect(renderedRows.length).toBeGreaterThan(0);
    expect(renderedRows.length).toBeLessThan(100);

    // Row 0 is the truncation notice with .notice class.
    expect(renderedRows[0]?.classList.contains("notice")).toBe(true);
    expect(renderedRows[0]?.textContent).toContain("12 earlier lines truncated");

    // Finished run does not show the live tail indicator.
    expect(container.querySelector(".log-live")).toBeNull();

    // Copy log copies the entire 5,000-line output + notice, not just visible rows.
    await fireEvent.click(screen.getByRole("button", { name: "Copy log" }));
    expect(writeText).toHaveBeenCalledTimes(1);
    const copied = writeText.mock.calls[0]?.[0] as string;
    const copiedLines = copied.split("\n");
    expect(copiedLines).toHaveLength(RUN_LINE_CAP + 1);
    expect(copiedLines[0]).toContain("12 earlier lines truncated");
    expect(copiedLines[copiedLines.length - 1]).toBe(`line-${RUN_LINE_CAP - 1}`);
  });

  it("keeps monotonic keys and avoids re-parsing existing lines when capped output shifts", async () => {
    const parseSpy = vi.spyOn(actionLog, "actionLogSegments");
    const initialLines = Array.from({ length: RUN_LINE_CAP }, (_, i) => `row-${i}`);
    actionsStore.hydrateRun(makeRun("run-cap", initialLines, { dropped: 0, done: false }));

    const { container } = render(ActionRunView, {
      props: { repoId: "repo-1", runId: "run-cap" },
    });
    await tick();

    // Live indicator renders while running with output.
    expect(container.querySelector(".log-live")).not.toBeNull();

    // Scroll to the top window (rows 0..N), clear spy, then append 1 line past the cap.
    parseSpy.mockClear();
    actionsStore.applyOutput({
      run_id: "run-cap",
      repo_id: "repo-1",
      name: "Build",
      line: `row-${RUN_LINE_CAP}`,
      done: false,
      exit_code: null,
      outcome: null,
    });
    await tick();

    // Row 0 is now the truncation notice; row 1 is `row-1` with monotonic key 1.
    const rows = container.querySelectorAll(".log-line:not(.log-live)");
    expect(rows[0]?.classList.contains("notice")).toBe(true);
    expect(rows[0]?.getAttribute("data-line-key")).toBe("-1");
    expect(rows[1]?.textContent).toBe("row-1");
    expect(rows[1]?.getAttribute("data-line-key")).toBe("1");

    // Already-parsed visible lines hit the monotonic-key cache; only newly visible/changed
    // rows (the notice + any row entering the window edge) were parsed — never all 5,000.
    expect(parseSpy.mock.calls.length).toBeLessThanOrEqual(4);
  });

  it("pauses follow on scroll up (distance >= 24) and guards scrollToBottom with a single cancellable rAF", async () => {
    const rafCallbacks: Array<FrameRequestCallback> = [];
    const cancelledIds: number[] = [];
    let nextRafId = 1;
    vi.spyOn(globalThis, "requestAnimationFrame").mockImplementation((cb) => {
      rafCallbacks.push(cb);
      return nextRafId++;
    });
    vi.spyOn(globalThis, "cancelAnimationFrame").mockImplementation((id) => {
      cancelledIds.push(id);
    });

    actionsStore.hydrateRun(
      makeRun("run-scroll", ["line-a", "line-b", "line-c"], { done: false }),
    );
    const view = render(ActionRunView, {
      props: { repoId: "repo-1", runId: "run-scroll" },
    });
    await tick();

    // Multiple reactive triggers before a frame elapses schedule at most 1 scroll rAF.
    actionsStore.applyOutput({
      run_id: "run-scroll",
      repo_id: "repo-1",
      name: "Build",
      line: "line-d",
      done: false,
      exit_code: null,
      outcome: null,
    });
    await tick();
    expect(rafCallbacks.length).toBe(1);

    // Scrolling up with distance >= 24 pauses follow and cancels the pending scroll rAF.
    const scroller = view.container.querySelector(".log-body") as HTMLDivElement;
    Object.defineProperty(scroller, "scrollHeight", { configurable: true, value: 500 });
    Object.defineProperty(scroller, "clientHeight", { configurable: true, value: 200 });
    Object.defineProperty(scroller, "scrollTop", { configurable: true, writable: true, value: 100 });
    await fireEvent.scroll(scroller);
    await tick();

    expect(screen.getByRole("button", { name: "Follow" })).toBeTruthy();
    expect(cancelledIds).toContain(1);

    // Re-enabling follow schedules a single rAF, and unmount cancels it cleanly.
    const beforeResume = rafCallbacks.length;
    await fireEvent.click(screen.getByRole("button", { name: "Follow" }));
    await tick();
    expect(rafCallbacks.length).toBe(beforeResume + 1);
    const resumeRafId = rafCallbacks.length;
    view.unmount();
    expect(cancelledIds).toContain(resumeRafId);
  });

  it("keeps follow enabled across programmatic rAF scroll + content growth before the queued scroll event, while user scroll-up still pauses", async () => {
    const queued = new Map<number, FrameRequestCallback>();
    let nextRafId = 1;
    vi.spyOn(globalThis, "requestAnimationFrame").mockImplementation((cb) => {
      const id = nextRafId++;
      queued.set(id, cb);
      return id;
    });
    const cancelSpy = vi
      .spyOn(globalThis, "cancelAnimationFrame")
      .mockImplementation((id) => {
        queued.delete(id);
      });

    actionsStore.hydrateRun(
      makeRun("run-race", ["line-1", "line-2"], { done: false }),
    );
    const view = render(ActionRunView, {
      props: { repoId: "repo-1", runId: "run-race" },
    });
    await tick();

    const scroller = view.container.querySelector(".log-body") as HTMLDivElement;
    let scrollHeight = 500;
    let currentScrollTop = 0;
    Object.defineProperty(scroller, "scrollHeight", {
      configurable: true,
      get: () => scrollHeight,
    });
    Object.defineProperty(scroller, "clientHeight", {
      configurable: true,
      value: 200,
    });
    // Simulate real browser clamping of scrollTop to maxScrollTop = scrollHeight - clientHeight.
    Object.defineProperty(scroller, "scrollTop", {
      configurable: true,
      get: () => currentScrollTop,
      set: (value: number) => {
        currentScrollTop = Math.max(0, Math.min(value, Math.max(0, scrollHeight - 200)));
      },
    });

    // Frame N rAF writes scrollTop = scrollHeight (clamped to 300).
    for (const [id, cb] of [...queued]) {
      queued.delete(id);
      cb(16);
    }
    expect(scroller.scrollTop).toBe(300);

    // Before Frame N+1's queued scroll event fires, new output arrives and grows scrollHeight.
    scrollHeight = 700;
    actionsStore.applyOutput({
      run_id: "run-race",
      repo_id: "repo-1",
      name: "Build",
      line: "line-3",
      done: false,
      exit_code: null,
      outcome: null,
    });
    await tick();
    expect(queued.size).toBe(1);

    // Frame N+1's queued scroll event arrives with unchanged scrollTop (300),
    // while distance = 700 - 300 - 200 = 200 >= 24. Follow must stay active
    // and ActionRunView must not cancel its pending scrollToBottom rAF.
    await fireEvent.scroll(scroller);
    await tick();
    expect(screen.queryByRole("button", { name: "Follow" })).toBeNull();
    expect(cancelSpy).not.toHaveBeenCalled();

    // Frame N+1's rAF scrolls to the new bottom (700 - 200 = 500).
    for (const [id, cb] of [...queued]) {
      queued.delete(id);
      cb(32);
    }
    expect(scroller.scrollTop).toBe(500);

    // A real user scroll upward (scrollTop < 500) pauses follow immediately.
    scroller.scrollTop = 100;
    await fireEvent.scroll(scroller);
    await tick();
    expect(screen.getByRole("button", { name: "Follow" })).toBeTruthy();
  });
});
