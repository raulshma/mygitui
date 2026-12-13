/**
 * TabStrip overflow behavior: the active tab is scrolled back into view,
 * vertical wheel moves the horizontal strip, and the edge fades track the
 * scroll position. jsdom has no layout, so metrics are stubbed per test.
 * Also covers the status badges (dirty dot + ahead/behind chip) derived
 * from `tab.status` via `tabBadge.ts`.
 */
import { cleanup, fireEvent, render, screen } from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { openTab, resetTabStore, setActive, tabStore, type Tab } from "$lib/stores/tabs.svelte";
import { tabBadge } from "./tabBadge";
import { resetTransport, setTransport } from "$lib/ipc/client";
import { remoteDevices } from "$lib/stores/remoteDevices.svelte";
import type { DeviceProfile, RepoStatus } from "$lib/ipc/types";
import TabStrip from "./TabStrip.svelte";

function tab(index: number): Tab {
  return {
    id: `repo-${index}`,
    name: `repo ${index}`,
    root: `/repos/${index}`,
    status: null,
    generation: 0,
    deviceId: null,
    openError: null,
  } as Tab;
}

/** A minimal status snapshot with the given shape (tests tweak counts). */
function status(init: Partial<RepoStatus>): RepoStatus {
  return {
    branch: "main",
    head: null,
    detached: false,
    ahead: 0,
    behind: 0,
    merging: false,
    rebasing: false,
    sequencer: false,
    bisecting: false,
    entries: [],
    ...init,
  };
}

/** Gives the strip a 500px viewport over 200px-wide tabs. */
function layout(strip: HTMLElement, scrollLeft = 0): { scrollTo: ReturnType<typeof vi.fn> } {
  let left = scrollLeft;
  Object.defineProperty(strip, "scrollWidth", { configurable: true, value: 2000 });
  Object.defineProperty(strip, "clientWidth", { configurable: true, value: 500 });
  Object.defineProperty(strip, "scrollLeft", {
    configurable: true,
    get: () => left,
    set: (value: number) => {
      left = value;
    },
  });
  strip.getBoundingClientRect = () => ({ left: 0, width: 500 }) as DOMRect;
  const scrollTo = vi.fn((options: ScrollToOptions) => {
    left = options.left ?? 0;
  });
  strip.scrollTo = scrollTo as unknown as HTMLElement["scrollTo"];
  for (const [index, button] of tabButtons(strip).entries()) {
    // Viewport-relative, so it must track the strip's current scroll.
    button.getBoundingClientRect = () =>
      ({ left: index * 200 - left, width: 200 }) as DOMRect;
  }
  return { scrollTo };
}

function tabButtons(strip: HTMLElement): HTMLButtonElement[] {
  return [...strip.querySelectorAll<HTMLButtonElement>("button[role='tab']")];
}

function stripEl(): HTMLElement {
  const node = document.querySelector<HTMLElement>(".tabstrip");
  if (node === null) throw new Error("tabstrip not rendered");
  return node;
}

beforeEach(() => {
  setTransport(async () => null);
  resetTabStore();
  tabStore.tabs = [tab(1), tab(2), tab(3), tab(4)];
  tabStore.activeId = "repo-1";
});

afterEach(() => {
  cleanup();
  resetTabStore();
  resetTransport();
  remoteDevices.devices = [];
});

describe("TabStrip overflow", () => {
  it("leaves the strip alone when the active tab is already in view", async () => {
    render(TabStrip);
    await tick();
    const { scrollTo } = layout(stripEl());
    setActive("repo-2");
    await tick();
    expect(scrollTo).not.toHaveBeenCalled();
  });

  it("scrolls a newly activated off-screen tab into view", async () => {
    render(TabStrip);
    await tick();
    const { scrollTo } = layout(stripEl());
    setActive("repo-4");
    await tick();
    // Tab 4 spans 600–800px; the 500px viewport must reach 800 - 500 + 8.
    expect(scrollTo).toHaveBeenCalledWith({ left: 308, behavior: "smooth" });
  });

  it("scrolls back to a tab left of the viewport", async () => {
    tabStore.activeId = "repo-4";
    render(TabStrip);
    await tick();
    const { scrollTo } = layout(stripEl(), 600);
    setActive("repo-1");
    await tick();
    expect(scrollTo).toHaveBeenCalledWith({ left: 0, behavior: "smooth" });
  });

  it("translates vertical wheel into horizontal scroll and cancels the page scroll", async () => {
    render(TabStrip);
    await tick();
    const strip = stripEl();
    layout(strip);
    const event = new WheelEvent("wheel", { deltaY: 120, cancelable: true });
    strip.dispatchEvent(event);
    expect(strip.scrollLeft).toBe(120);
    expect(event.defaultPrevented).toBe(true);
  });

  it("leaves horizontal trackpad gestures and non-overflowing strips alone", async () => {
    render(TabStrip);
    await tick();
    const strip = stripEl();
    layout(strip);
    const horizontal = new WheelEvent("wheel", { deltaX: 90, deltaY: 10, cancelable: true });
    strip.dispatchEvent(horizontal);
    expect(strip.scrollLeft).toBe(0);
    expect(horizontal.defaultPrevented).toBe(false);

    Object.defineProperty(strip, "scrollWidth", { configurable: true, value: 500 });
    const vertical = new WheelEvent("wheel", { deltaY: 120, cancelable: true });
    strip.dispatchEvent(vertical);
    expect(strip.scrollLeft).toBe(0);
    expect(vertical.defaultPrevented).toBe(false);
  });

  it("fades only the edge with more content", async () => {
    render(TabStrip);
    await tick();
    const strip = stripEl();
    layout(strip);
    strip.dispatchEvent(new Event("scroll"));
    await tick();
    // At rest only the right edge hides content; the fade points back left.
    expect(strip.style.maskImage).toBe("linear-gradient(to left, transparent, black 1.25rem)");

    strip.scrollLeft = 1500;
    strip.dispatchEvent(new Event("scroll"));
    await tick();
    expect(strip.style.maskImage).toBe("linear-gradient(to right, transparent, black 1.25rem)");
  });

  it("keeps roving tabindex on the active tab and moves focus with arrows", async () => {
    render(TabStrip);
    await tick();
    const buttons = tabButtons(stripEl());
    expect(buttons.map((button) => button.tabIndex)).toEqual([0, -1, -1, -1]);
    buttons[0]!.focus();
    await fireEvent.keyDown(stripEl(), { key: "ArrowRight" });
    expect(document.activeElement).toBe(buttons[1]);
    await fireEvent.keyDown(stripEl(), { key: "End" });
    expect(document.activeElement).toBe(buttons[3]);
  });

  it("closes a tab from its close button", async () => {
    render(TabStrip);
    await tick();
    await fireEvent.click(screen.getByLabelText("Close repo 2"));
    expect(tabStore.tabs.map((entry) => entry.id)).toEqual(["repo-1", "repo-3", "repo-4"]);
  });
});

describe("TabStrip status badges", () => {
  it("renders no badge space for tabs without a status or a clean one", async () => {
    tabStore.tabs = [
      tab(1),
      { ...tab(2), status: status({ entries: [] }) },
    ];
    render(TabStrip);
    await tick();
    // Badges render only when they have something to show: a tab with no
    // status or a clean, in-sync one gets neither the dirty dot nor the
    // ahead/behind chip, so its cell hugs the name and more tabs fit.
    expect(document.querySelectorAll(".dirty-mark").length).toBe(0);
    expect(document.querySelectorAll(".ab-chip").length).toBe(0);
    // The accessible name keeps its original shape.
    expect(screen.getByLabelText("repo 2 — /repos/2")).toBeTruthy();
  });

  it("shows a dirty dot with the change count and extends the name", async () => {
    tabStore.tabs = [
      {
        ...tab(1),
        status: status({
          entries: [
            { path: "a.ts", old_path: null, index: "modified", worktree: "unmodified" },
            // Same path on both sides counts once (unique-paths rule).
            { path: "a.ts", old_path: null, index: "unmodified", worktree: "modified" },
            { path: "b.ts", old_path: null, index: "untracked", worktree: "untracked" },
          ],
        }),
      },
    ];
    render(TabStrip);
    await tick();
    const dot = document.querySelector<HTMLElement>(".dirty-mark");
    expect(dot).not.toBeNull();
    expect(dot!.title).toBe("2 changed");
    expect(screen.getByLabelText("2 changed")).toBeTruthy();
    expect(screen.getByLabelText("repo 1 — /repos/1, 2 changed")).toBeTruthy();
    // No ahead/behind yet: no chip at all (and no space reserved for one).
    expect(document.querySelector(".ab-chip")).toBeNull();
  });

  it("renders the ahead/behind chip with only the non-zero halves", async () => {
    tabStore.tabs = [
      { ...tab(1), status: status({ ahead: 2 }) },
      { ...tab(2), status: status({ behind: 3 }) },
      { ...tab(3), status: status({ ahead: 1, behind: 4 }) },
      { ...tab(4), status: status({ ahead: 120, behind: 0 }) },
    ];
    render(TabStrip);
    await tick();
    const chips = [...document.querySelectorAll<HTMLElement>(".ab-chip")];
    expect(chips.length).toBe(4);
    expect(chips[0]!.textContent!.replace(/\s/g, "")).toBe("↑2");
    expect(chips[0]!.title).toBe("2 ahead");
    expect(chips[1]!.textContent!.replace(/\s/g, "")).toBe("↓3");
    expect(chips[1]!.title).toBe("3 behind");
    expect(chips[2]!.textContent!.replace(/\s/g, "")).toBe("↑1↓4");
    expect(chips[2]!.title).toBe("1 ahead / 4 behind");
    // Counts cap at "99+"; the tooltip carries the real number.
    expect(chips[3]!.textContent!.replace(/\s/g, "")).toBe("↑99+");
    expect(chips[3]!.title).toBe("120 ahead");
    expect(screen.getByLabelText("repo 3 — /repos/3, 1 ahead / 4 behind")).toBeTruthy();
  });
});

describe("TabStrip two-row titles", () => {
  it("stacks owner over repo in a capped column, keeping the full name accessible", async () => {
    tabStore.tabs = [{ ...tab(1), name: "acme/jellyplay" }];
    render(TabStrip);
    await tick();

    // Row one is the owner (small + muted, no trailing slash), row two
    // the project at full size — the tab pays the widest row only.
    const owner = document.querySelector<HTMLElement>(".tab-owner");
    const repo = document.querySelector<HTMLElement>(".tab-repo");
    expect(owner?.textContent).toBe("acme");
    expect(repo?.textContent).toBe("jellyplay");
    expect(owner?.parentElement?.className).toContain("flex-col");
    expect(owner?.parentElement?.className).toContain("max-w-32");
    expect(repo?.className).toContain("truncate");
    // The full `owner/repo` stays the accessible name.
    expect(screen.getByLabelText("acme/jellyplay — /repos/1")).toBeTruthy();
  });

  it("wraps a bare long name onto a second row instead of stretching the tab", async () => {
    tabStore.tabs = [{ ...tab(1), name: "a-very-long-bare-repository-name" }];
    render(TabStrip);
    await tick();

    expect(document.querySelector(".tab-owner")).toBeNull();
    const repo = document.querySelector<HTMLElement>(".tab-repo")!;
    // Two rows max (the title bar's existing height), breaking anywhere
    // an unbroken name needs it; the DOM text itself stays whole.
    expect(repo.className).toContain("line-clamp-2");
    expect(repo.textContent).toBe("a-very-long-bare-repository-name");
    expect(
      screen.getByLabelText("a-very-long-bare-repository-name — /repos/1"),
    ).toBeTruthy();
  });
});

describe("TabStrip remote-device identity", () => {
  const piProfile: DeviceProfile = {
    id: "dev-1",
    name: "Pi server",
    host: "192.168.1.42",
    port: 22,
    username: "raul",
    auth: { kind: "password", key_path: null, has_passphrase: false },
    poll_secs: 5,
    auto_connect: false,
    color: "#38bdf8",
  };

  function remoteTab(): Tab {
    return {
      ...tab(5),
      name: "widget",
      root: "ssh://dev-1/home/raul/widget",
      deviceId: "dev-1",
    };
  }

  it("prints no device name/host in the tab row, but colors the icon and names the device in the accessible name", async () => {
    remoteDevices.devices = [{ profile: piProfile, status: "connected" }];
    tabStore.tabs = [remoteTab()];
    tabStore.activeId = "repo-5";
    render(TabStrip);
    await tick();

    // No visible device text in the row: identity lives in the tooltip /
    // accessible name / context menu, the header info popover, and the
    // status-bar footer — not printed on the tab.
    expect(document.querySelector(".remote-device")).toBeNull();
    const tabText = document.querySelector<HTMLElement>(".tab-main")!.textContent ?? "";
    expect(tabText).not.toContain("Pi server");
    expect(tabText).not.toContain("192.168.1.42");

    // The cloud takes the device's custom color (inline style wins over
    // the theme tint classes).
    const mark = document.querySelector<HTMLElement>(".remote-mark");
    expect(mark).not.toBeNull();
    expect(mark!.style.color).toBe("rgb(56, 189, 248)");
    expect(mark!.dataset.remoteColor).toBe("#38bdf8");

    // Accessible name carries device name + user@host:port + root.
    expect(
      screen.getByLabelText(
        "widget — Pi server (raul@192.168.1.42:22) — ssh://dev-1/home/raul/widget",
      ),
    ).toBeTruthy();
  });

  it("falls back to the theme tint (no inline color) when the device has no custom color", async () => {
    remoteDevices.devices = [
      { profile: { ...piProfile, color: null }, status: "connected" },
    ];
    tabStore.tabs = [remoteTab()];
    tabStore.activeId = "repo-5";
    render(TabStrip);
    await tick();

    const mark = document.querySelector<HTMLElement>(".remote-mark");
    expect(mark).not.toBeNull();
    expect(mark!.style.color).toBe("");
    expect(mark!.dataset.remoteColor).toBeUndefined();
    // Still no device text printed in the row.
    expect(document.querySelector(".remote-device")).toBeNull();
  });

  it("keeps the cloud and root accessible name when the device profile is unknown", async () => {
    remoteDevices.devices = [];
    tabStore.tabs = [remoteTab()];
    tabStore.activeId = "repo-5";
    render(TabStrip);
    await tick();

    expect(document.querySelector(".remote-mark")).not.toBeNull();
    expect(document.querySelector(".remote-device")).toBeNull();
    expect(
      screen.getByLabelText("widget — ssh://dev-1/home/raul/widget"),
    ).toBeTruthy();
  });
});

describe("TabStrip drag-to-reorder", () => {
  /**
   * jsdom has no DragEvent/DataTransfer, and @testing-library's fireEvent
   * re-creates events from init objects (dropping non-enumerable assigned
   * fields like a defineProperty dataTransfer). So every drag event here is
   * hand-rolled and dispatched directly.
   */

  /** jsdom has no DataTransfer — hand-roll the payload. */
  function dataTransfer(): DataTransfer {
    const data = new Map<string, string>();
    return {
      setData(type: string, value: string): void {
        data.set(type, value);
      },
      getData(type: string): string {
        return data.get(type) ?? "";
      },
      get types(): string[] {
        return [...data.keys()];
      },
      effectAllowed: "none",
      dropEffect: "none",
    } as unknown as DataTransfer;
  }

  function dragEvent(type: string, dt: DataTransfer, clientX = 0): DragEvent {
    const event = new Event(type, { bubbles: true, cancelable: true });
    Object.defineProperty(event, "dataTransfer", { value: dt });
    Object.defineProperty(event, "clientX", { value: clientX });
    return event as DragEvent;
  }

  /** Dispatches a synthetic drag event; returns !defaultPrevented. */
  function fire(node: Element, type: string, dt: DataTransfer, clientX = 0): boolean {
    return node.dispatchEvent(dragEvent(type, dt, clientX));
  }

  /** The `.tab` cell divs (dragover/drop targets), in strip order. */
  function tabCells(strip: HTMLElement): HTMLElement[] {
    return [...strip.querySelectorAll<HTMLElement>("div.tab")];
  }

  /** The draggable tab button inside a cell — where dragstart originates. */
  function tabButton(cell: HTMLElement): HTMLElement {
    const button = cell.querySelector<HTMLElement>("button[role='tab']");
    if (button === null) throw new Error("tab button not rendered");
    return button;
  }

  function indicator(strip: HTMLElement): HTMLElement | null {
    // The insertion bar is the only aria-hidden span inside a tab cell.
    return strip.querySelector<HTMLElement>("div.tab > span[aria-hidden='true']");
  }

  /**
   * Cells are laid out left to right, 200px each; the insertion side is
   * measured against the tab LABEL's rect (160px — the rest of the cell is
   * the close button), so stub both.
   */
  function grid(cells: HTMLElement[]): void {
    cells.forEach((cell, index) => {
      cell.getBoundingClientRect = () => ({ left: index * 200, width: 200 }) as DOMRect;
      const label = cell.querySelector<HTMLElement>("button[role='tab']");
      if (label !== null) {
        label.getBoundingClientRect = () =>
          ({ left: index * 200, width: 160 }) as DOMRect;
      }
    });
  }

  it("reorders on drop, before or after the hovered tab label's midpoint", async () => {
    render(TabStrip);
    await tick();
    const strip = stripEl();
    const cells = tabCells(strip);
    grid(cells);
    const dt = dataTransfer();

    // Drag the last tab over the first: pointer on the left half of the
    // label (midpoint 80) → before.
    fire(tabButton(cells[3]!), "dragstart", dt);
    await tick();
    fire(cells[0]!, "dragover", dt, 50);
    // Accepted drops are preventDefaulted → dispatchEvent reports false.
    expect(fire(cells[0]!, "drop", dt, 50)).toBe(false);
    await tick();
    expect(tabStore.tabs.map((entry) => entry.id)).toEqual(["repo-4", "repo-1", "repo-2", "repo-3"]);

    // Again: drag repo-4 (now first) over repo-1, pointer on the right
    // half of its label (midpoint 280) → after.
    const cells2 = tabCells(strip);
    grid(cells2);
    const dt2 = dataTransfer();
    fire(tabButton(cells2[0]!), "dragstart", dt2);
    fire(cells2[1]!, "dragover", dt2, 350);
    fire(cells2[1]!, "drop", dt2, 350);
    await tick();
    expect(tabStore.tabs.map((entry) => entry.id)).toEqual(["repo-1", "repo-4", "repo-2", "repo-3"]);
  });

  it("shows the insertion indicator while dragging and cleans up on dragend", async () => {
    render(TabStrip);
    await tick();
    const strip = stripEl();
    const cells = tabCells(strip);
    grid(cells);
    const dt = dataTransfer();

    expect(indicator(strip)).toBeNull();

    fire(tabButton(cells[1]!), "dragstart", dt);
    await tick();
    // The dragged tab itself dims; no indicator until it hovers another.
    expect(cells[1]!.className).toContain("opacity-45");
    expect(indicator(strip)).toBeNull();

    fire(cells[2]!, "dragover", dt, 0); // well left of the label's midpoint
    await tick();
    const bar = indicator(strip);
    expect(bar).not.toBeNull();
    expect(bar!.className).toContain("-left-px"); // before the hovered tab

    fire(cells[0]!, "dragover", dt, 300); // right half of repo-1's label
    await tick();
    expect(indicator(strip)!.className).toContain("-right-px"); // after repo-1

    fire(tabButton(cells[1]!), "dragend", dt);
    await tick();
    expect(indicator(strip)).toBeNull();
    expect(cells[1]!.className).not.toContain("opacity-45");
    expect(tabStore.tabs.map((entry) => entry.id)).toEqual(["repo-1", "repo-2", "repo-3", "repo-4"]);
  });

  it("ignores drags the strip did not start (external file drops untouched)", async () => {
    render(TabStrip);
    await tick();
    const strip = stripEl();
    const cells = tabCells(strip);
    // No dragstart on the strip: an incoming dragover/drop (e.g. a file
    // from the OS) must not be preventDefaulted nor reorder anything.
    expect(fire(cells[0]!, "dragover", dataTransfer(), 0)).toBe(true);
    expect(indicator(strip)).toBeNull();

    fire(cells[0]!, "drop", dataTransfer(), 0);
    await tick();
    expect(tabStore.tabs.map((entry) => entry.id)).toEqual(["repo-1", "repo-2", "repo-3", "repo-4"]);
  });

  it("dropping a tab onto itself is a no-op", async () => {
    render(TabStrip);
    await tick();
    const strip = stripEl();
    const cells = tabCells(strip);
    grid(cells);
    const dt = dataTransfer();

    fire(tabButton(cells[0]!), "dragstart", dt);
    fire(cells[0]!, "dragover", dt, 0);
    await tick();
    // Hovering the dragged tab shows no indicator and accepts no drop.
    expect(indicator(strip)).toBeNull();
    fire(cells[0]!, "drop", dt, 0);
    await tick();
    expect(tabStore.tabs.map((entry) => entry.id)).toEqual(["repo-1", "repo-2", "repo-3", "repo-4"]);
  });
});

describe("TabStrip with TabEntry class instances", () => {
  it("renders badges for tabs opened via openTab without dropping status during spread", async () => {
    const repoStatusPayload = status({
      ahead: 2,
      entries: [
        { path: "a.ts", old_path: null, index: "modified", worktree: "unmodified" },
      ],
    });
    setTransport(async (cmd) => {
      if (cmd === "repo_open") {
        return { repo_id: "real-1", name: "real-repo", root: "/repos/real", device_id: null };
      }
      if (cmd === "repo_status") return repoStatusPayload;
      return null;
    });
    resetTabStore();
    await openTab("/repos/real");
    render(TabStrip);
    await tick();
    // Flush the background refreshStatus microtask so the live badge appears.
    await Promise.resolve();
    await tick();

    const tabBtn = screen.getByRole("tab", { name: /real-repo — \/repos\/real/ });
    expect(tabBtn.getAttribute("aria-label")).toContain("1 changed");
    expect(tabBtn.getAttribute("aria-label")).toContain("2 ahead");
    expect(tabBadge(undefined)).toEqual({ changed: 0, ahead: 0, behind: 0 });
  });
});
