/**
 * StatsPanel tests: delegated heatmap tooltip on `<tbody>` (with per-`<td>`
 * aria-label preserved), pre-indexed month column headers, and contributor
 * list paging via `pageRows` (top 100 + "Show all").
 */
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Contributor, DayCount } from "$lib/ipc/client";

const mocks = vi.hoisted(() => ({
  commitActivity: vi.fn(),
  contributorStats: vi.fn(),
}));

vi.mock("$lib/entry/dragdrop", () => ({
  isTauri: () => true,
}));

vi.mock("$lib/ipc/client", () => ({
  commitActivity: mocks.commitActivity,
  contributorStats: mocks.contributorStats,
}));

import { statsStore } from "$lib/stats/statsStore.svelte";
import StatsPanel from "./StatsPanel.svelte";

function todayIso(): string {
  const now = new Date();
  const y = now.getFullYear();
  const m = String(now.getMonth() + 1).padStart(2, "0");
  const d = String(now.getDate()).padStart(2, "0");
  return `${y}-${m}-${d}`;
}

function makeContributors(count: number): Contributor[] {
  return Array.from({ length: count }, (_, i) => ({
    name: `Dev ${String(i).padStart(3, "0")}`,
    email: `dev${i}@example.com`,
    count: count - i,
    first_day: "2026-01-01",
    last_day: "2026-12-01",
  }));
}

beforeEach(() => {
  vi.clearAllMocks();
  statsStore.clearAll();
});

afterEach(() => {
  cleanup();
  statsStore.clearAll();
});

describe("StatsPanel optimizations", () => {
  it("delegates heatmap hover/focus tooltips on tbody while preserving per-cell aria-labels and month headers", async () => {
    const today = todayIso();
    const activity: DayCount[] = [{ day: today, count: 3 }];
    mocks.commitActivity.mockResolvedValue(activity);
    mocks.contributorStats.mockResolvedValue(makeContributors(2));

    render(StatsPanel, { repoId: "r-stats", root: "/tmp/stats" });

    const table = await screen.findByRole("table");
    // Month labels are rendered in thead from the pre-indexed Map.
    const monthHeaders = [...table.querySelectorAll("thead th")]
      .map((th) => th.textContent?.trim() ?? "")
      .filter((text) => text !== "");
    expect(monthHeaders.length).toBeGreaterThanOrEqual(12);

    // Every cell retains its accessible aria-label; no per-cell tooltip triggers exist.
    const activeCell = table.querySelector<HTMLTableCellElement>(
      `td[aria-label="3 commits on ${today}"]`,
    );
    expect(activeCell).not.toBeNull();
    expect(table.querySelectorAll('[data-slot="tooltip-trigger"]')).toHaveLength(0);
    expect(screen.queryByRole("tooltip")).toBeNull();

    // Hovering a cell shows a single delegated tooltip; leaving clears it.
    await fireEvent.mouseOver(activeCell!);
    const tip = await screen.findByRole("tooltip");
    expect(tip.textContent?.trim()).toBe(`3 commits on ${today}`);

    const tbody = table.querySelector("tbody")!;
    await fireEvent.mouseLeave(tbody);
    await waitFor(() => expect(screen.queryByRole("tooltip")).toBeNull());

    // Focus also reveals the delegated tooltip.
    await fireEvent.focusIn(activeCell!);
    expect((await screen.findByRole("tooltip")).textContent?.trim()).toBe(
      `3 commits on ${today}`,
    );
  });

  it("pages contributors to 100 initial rows behind a 'Show all' expander", async () => {
    const today = todayIso();
    mocks.commitActivity.mockResolvedValue([{ day: today, count: 1 }]);
    mocks.contributorStats.mockResolvedValue(makeContributors(115));

    render(StatsPanel, { repoId: "r-many", root: "/tmp/many" });

    const contributorsSection = await screen.findByRole("region", {
      name: "Contributors",
    });
    const list = contributorsSection.querySelector("ul.contributor-list")!;
    // 100 visible contributors + 1 expander row.
    expect(within(list as HTMLElement).getAllByRole("listitem")).toHaveLength(101);
    const expander = within(list as HTMLElement).getByRole("button", {
      name: "Show all 115 contributors",
    });
    await fireEvent.click(expander);
    await waitFor(() =>
      expect(within(list as HTMLElement).getAllByRole("listitem")).toHaveLength(115),
    );
    expect(within(list as HTMLElement).queryByText(/Show all/)).toBeNull();
  });
});
