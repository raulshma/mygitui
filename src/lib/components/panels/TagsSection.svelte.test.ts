/**
 * TagsSection tests: pages large tag lists via `pageRows` (200 initial rows +
 * "Show all N tags" expander) and resets expansion across repo switches.
 */
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { TagInfo } from "$lib/ipc/types";

const mocks = vi.hoisted(() => ({
  tagList: vi.fn(),
  tagCreate: vi.fn(),
  tagCreateSigned: vi.fn(),
  tagDelete: vi.fn(),
  remotes: vi.fn(),
  pushRepo: vi.fn(),
  pickSaveFile: vi.fn(),
  archiveSpec: vi.fn(),
}));

vi.mock("$lib/ipc/client", () => ({ ...mocks }));

vi.mock("$lib/toast", () => ({
  toast: vi.fn(),
  dismissToast: vi.fn(),
  pauseToast: vi.fn(),
  resumeToast: vi.fn(),
  getToasts: vi.fn(() => []),
}));

import TagsSection from "./TagsSection.svelte";

function makeTags(count: number): TagInfo[] {
  return Array.from({ length: count }, (_, i) => ({
    name: `v${String(i).padStart(4, "0")}`,
    sha: "1111222233334444555566667777888899990000",
    target: "1111222233334444555566667777888899990000",
    annotated: false,
    tagger: null,
    message: null,
  }));
}

beforeEach(() => {
  vi.clearAllMocks();
  mocks.tagList.mockResolvedValue([]);
});

afterEach(() => {
  cleanup();
});

describe("TagsSection paging", () => {
  it("renders the first 200 tags behind a 'Show all' expander and expands on click", async () => {
    mocks.tagList.mockResolvedValue(makeTags(215));

    render(TagsSection, { repoId: "r1", targets: ["main"] });

    // Open the collapsible Tags section.
    await fireEvent.click(screen.getByRole("button", { name: /^Tags/ }));

    const list = await screen.findByRole("list", { name: "Tags" });
    // 200 visible tag rows + 1 expander row.
    expect(within(list).getAllByRole("listitem")).toHaveLength(201);
    const expander = within(list).getByRole("button", {
      name: "Show all 215 tags",
    });
    expect(expander).not.toBeNull();

    await fireEvent.click(expander);
    await waitFor(() =>
      expect(within(list).getAllByRole("listitem")).toHaveLength(215),
    );
    expect(within(list).queryByText(/Show all/)).toBeNull();
  });

  it("resets the 'Show all' state when switching repositories", async () => {
    mocks.tagList.mockImplementation(async (id: string) =>
      id === "r1" ? makeTags(205) : makeTags(208),
    );

    const { rerender } = render(TagsSection, { repoId: "r1" });
    await fireEvent.click(screen.getByRole("button", { name: /^Tags/ }));

    const list = await screen.findByRole("list", { name: "Tags" });
    await fireEvent.click(
      within(list).getByRole("button", { name: "Show all 205 tags" }),
    );
    await waitFor(() =>
      expect(within(list).getAllByRole("listitem")).toHaveLength(205),
    );

    await rerender({ repoId: "r2" });
    await waitFor(() =>
      expect(
        within(list).getByRole("button", { name: "Show all 208 tags" }),
      ).not.toBeNull(),
    );
    expect(within(list).getAllByRole("listitem")).toHaveLength(201);
  });

  it("pushes tags with force and lease both off (backend never leases tags)", async () => {
    mocks.tagList.mockResolvedValue(makeTags(1));
    mocks.remotes.mockResolvedValue([
      { name: "origin", url: "o", push_url: null },
    ]);
    mocks.pushRepo.mockResolvedValue({
      received_bytes: 0,
      objects: 1,
      updated_refs: [["refs/tags/v0", "1111222233334444555566667777888899990000"]],
    });

    render(TagsSection, { repoId: "r1", targets: ["main"] });
    await fireEvent.click(screen.getByRole("button", { name: /^Tags/ }));
    await fireEvent.click(
      await screen.findByRole("button", { name: "Push tags" }),
    );

    await waitFor(() => expect(mocks.pushRepo).toHaveBeenCalledTimes(1));
    expect(mocks.pushRepo).toHaveBeenCalledWith("r1", {
      remote: "origin",
      branch: "",
      force: false,
      force_with_lease: false,
      set_upstream: false,
      refs: [],
      tags: true,
      delete: false,
      atomic: false,
    });
  });
});
