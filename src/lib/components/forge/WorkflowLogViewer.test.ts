/**
 * Component tests for the Actions log viewer: the render window follows the
 * tail on large logs, search resets to the first result, and an empty payload
 * shows the caller's empty text instead of a bogus "no matches" state.
 *
 * The fixture is intentionally rendered with a small `windowSize`; jsdom is
 * far slower than a browser at inserting thousands of rows, and the window
 * math is identical at any size.
 */

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/svelte";
import { tick } from "svelte";
import * as runLogModel from "./runLogModel";
import WorkflowLogViewer from "./WorkflowLogViewer.svelte";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

const WINDOW = 100;

function logOf(count: number): string {
  return Array.from(
    { length: count },
    (_, index) => `build\tBuild\talpha-${index + 1}`,
  ).join("\n");
}

/** Message text of each rendered line, in document order. */
function renderedLines(container: HTMLElement): string[] {
  return [...container.querySelectorAll(".log-line .lm")].map(
    (line) => line.textContent ?? "",
  );
}

describe("WorkflowLogViewer", () => {
  it("renders the tail of a large log instead of the first window", async () => {
    const { container } = render(WorkflowLogViewer, {
      props: { text: logOf(250), windowSize: WINDOW },
    });
    await tick();

    const lines = renderedLines(container);
    expect(lines).toHaveLength(WINDOW);
    expect(lines[0]).toBe("alpha-151");
    expect(lines[WINDOW - 1]).toBe("alpha-250");
    expect(container.querySelector(".log-more")?.textContent).toContain(
      "Showing lines 151–250 of 250",
    );
  });

  it("resets to the first search result", async () => {
    const { container } = render(WorkflowLogViewer, {
      props: { text: logOf(250), windowSize: WINDOW },
    });
    await tick();
    expect(renderedLines(container)[0]).toBe("alpha-151");

    await fireEvent.input(screen.getByRole("searchbox", { name: "Search logs" }), {
      target: { value: "alpha" },
    });
    await tick();

    const lines = renderedLines(container);
    expect(lines).toHaveLength(WINDOW);
    expect(lines[0]).toBe("alpha-1");
    expect(lines[WINDOW - 1]).toBe("alpha-100");
    expect(container.querySelector(".log-count")?.textContent).toContain("250 hits");
  });

  it("shows emptyText for an empty successful payload", () => {
    render(WorkflowLogViewer, {
      props: { text: "", emptyText: "No output for this job." },
    });

    expect(screen.getByText("No output for this job.")).toBeTruthy();
    expect(screen.queryByText(/No log lines match/)).toBeNull();
  });

  it("renders individual steps as collapsible sections and allows toggling them", async () => {
    const raw = [
      "build\tSet up job\talpha",
      "build\tCheckout\tbeta",
    ].join("\n");
    const { container } = render(WorkflowLogViewer, {
      props: { text: raw, windowSize: WINDOW },
    });
    await tick();

    const stepHeads = container.querySelectorAll(".log-step-head");
    expect(stepHeads).toHaveLength(2);
    expect(stepHeads[0]?.textContent).toContain("Set up job");
    expect(stepHeads[1]?.textContent).toContain("Checkout");

    await fireEvent.click(stepHeads[0]!);
    await tick();
    expect(stepHeads[0]?.getAttribute("aria-expanded")).toBe("false");

    const stepLines = container.querySelectorAll(".log-line .lm");
    expect([...stepLines].map((l) => l.textContent)).toEqual(["beta"]);

    await fireEvent.click(stepHeads[0]!);
    await tick();
    expect(stepHeads[0]?.getAttribute("aria-expanded")).toBe("true");
    const reExpandedLines = container.querySelectorAll(".log-line .lm");
    expect([...reExpandedLines].map((l) => l.textContent)).toEqual(["alpha", "beta"]);
  });

  it("preserves exact step-relative line numbers when slicing large plain and grouped segments", async () => {
    const raw = [
      "build\tStep A\tbefore-1",
      "build\tStep A\tbefore-2",
      "build\tStep B\t##[group]Big group",
      ...Array.from({ length: 120 }, (_, i) => `build\tStep B\tgrp-${i + 1}`),
      "build\tStep B\t##[endgroup]",
      ...Array.from({ length: 30 }, (_, i) => `build\tStep B\tafter-${i + 1}`),
    ].join("\n");
    const { container } = render(WorkflowLogViewer, {
      props: { text: raw, windowSize: 50 },
    });
    await tick();

    // Total lines = 2 (Step A) + 120 (group) + 30 (after) = 152.
    // Tail window of 50 shows global 102..151 => Step B relative lines 101..150
    // (20 lines from the end of Big group: grp-101..grp-120, plus all 30 after-* lines).
    const nums = [...container.querySelectorAll(".log-line .ln")].map(
      (el) => Number(el.textContent),
    );
    const texts = renderedLines(container);
    expect(texts).toHaveLength(50);
    expect(texts[0]).toBe("grp-101");
    expect(nums[0]).toBe(101);
    expect(texts[19]).toBe("grp-120");
    expect(nums[19]).toBe(120);
    expect(texts[20]).toBe("after-1");
    expect(nums[20]).toBe(121);
    expect(texts[49]).toBe("after-30");
    expect(nums[49]).toBe(150);
  });

  it("skips highlightText when the search query is empty", async () => {
    const highlightSpy = vi.spyOn(runLogModel, "highlightText");
    render(WorkflowLogViewer, {
      props: { text: logOf(40), windowSize: WINDOW },
    });
    await tick();

    expect(highlightSpy).not.toHaveBeenCalled();

    await fireEvent.input(screen.getByRole("searchbox", { name: "Search logs" }), {
      target: { value: "alpha-10" },
    });
    await tick();

    expect(highlightSpy).toHaveBeenCalled();
  });

  it("debounces query filtering for logs over 2,000 lines and cancels on unmount", async () => {
    vi.useFakeTimers();
    const bigLog = Array.from(
      { length: 2_050 },
      (_, i) => `build\tBuild\trow-${i + 1}`,
    ).join("\n");
    const view = render(WorkflowLogViewer, {
      props: { text: bigLog, windowSize: 50 },
    });
    await tick();

    const search = screen.getByRole("searchbox", { name: "Search logs" });
    await fireEvent.input(search, { target: { value: "row-15" } });
    await tick();

    // Still showing unfiltered tail before the 120 ms debounce elapses.
    expect(renderedLines(view.container)[0]).toBe("row-2001");

    vi.advanceTimersByTime(120);
    await tick();

    // After debounce, filtered results appear from the first match.
    expect(renderedLines(view.container)[0]).toBe("row-15");
    expect(view.container.querySelector(".log-count")?.textContent).toContain("hits");

    // Clearing search applies synchronously.
    await fireEvent.input(search, { target: { value: "" } });
    await tick();
    expect(view.container.querySelector(".log-count")?.textContent).not.toContain("hits");

    // Pending debounce timer is cancelled cleanly on unmount.
    await fireEvent.input(search, { target: { value: "row-99" } });
    view.unmount();
    expect(() => vi.advanceTimersByTime(200)).not.toThrow();
  });
});
