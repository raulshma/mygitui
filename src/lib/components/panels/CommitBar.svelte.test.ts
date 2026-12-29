/**
 * CommitBar auto-resize tests: verifies `scrollHeight` is cached to a single
 * read per update and unchanged pixel heights skip redundant `style.height`
 * writes while growing/shrinking still updates height and `overflowY`.
 */
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { RepoStatus } from "$lib/ipc/types";

const mocks = vi.hoisted(() => ({
  commit: vi.fn(),
  hooksList: vi.fn(),
  readFile: vi.fn(),
  signingInfo: vi.fn(),
  streamLog: vi.fn(),
  repoStatusCounts: vi.fn(),
}));

vi.mock("$lib/ipc/client", () => ({ ...mocks }));

vi.mock("$lib/toast", () => ({
  toast: vi.fn(),
  dismissToast: vi.fn(),
  pauseToast: vi.fn(),
  resumeToast: vi.fn(),
  getToasts: vi.fn(() => []),
}));

import CommitBar from "./CommitBar.svelte";
import {
  ensure as ensureStatusCounts,
  resetStatusCountsCache,
} from "./statusCounts.svelte";

beforeEach(() => {
  vi.clearAllMocks();
  mocks.hooksList.mockResolvedValue([]);
  mocks.signingInfo.mockResolvedValue({ active: false, format: "openpgp", key_id: null });
  mocks.readFile.mockRejectedValue(new Error("no template"));
  mocks.repoStatusCounts.mockResolvedValue([]);
});

afterEach(() => {
  cleanup();
  resetStatusCountsCache();
});

describe("CommitBar textarea auto-resize", () => {
  it("reads scrollHeight once per resize and skips style.height writes when height is unchanged", async () => {
    render(CommitBar, { repoId: "r1", status: null });
    await tick();

    const textarea = screen.getByLabelText("Commit message") as HTMLTextAreaElement;
    let fakeScrollHeight = 40;
    let scrollHeightReads = 0;
    Object.defineProperty(textarea, "scrollHeight", {
      configurable: true,
      get() {
        scrollHeightReads += 1;
        return fakeScrollHeight;
      },
    });
    const heightSetter = vi.spyOn(textarea.style, "height", "set");

    // Typing from "" -> "a" (grows from initial 0px to 40px): single scrollHeight read.
    await fireEvent.input(textarea, { target: { value: "a" } });
    await tick();
    expect(scrollHeightReads).toBe(1);
    expect(textarea.style.height).toBe("40px");
    expect(textarea.style.overflowY).toBe("hidden");

    // Pure append with the same line height ("a" -> "ab"): reads scrollHeight once,
    // writes style.height ZERO times.
    scrollHeightReads = 0;
    heightSetter.mockClear();
    await fireEvent.input(textarea, { target: { value: "ab" } });
    await tick();
    expect(scrollHeightReads).toBe(1);
    expect(heightSetter).not.toHaveBeenCalled();

    // Growing past MAX_MESSAGE_HEIGHT (176px) clamps height and flips overflowY to auto.
    fakeScrollHeight = 220;
    scrollHeightReads = 0;
    await fireEvent.input(textarea, { target: { value: "ab\n\nmore lines" } });
    await tick();
    expect(scrollHeightReads).toBe(1);
    expect(textarea.style.height).toBe("176px");
    expect(textarea.style.overflowY).toBe("auto");

    // Shrinking (backspace) resets height to auto once, reads scrollHeight once, and shrinks.
    fakeScrollHeight = 40;
    scrollHeightReads = 0;
    await fireEvent.input(textarea, { target: { value: "a" } });
    await tick();
    expect(scrollHeightReads).toBe(1);
    expect(textarea.style.height).toBe("40px");
    expect(textarea.style.overflowY).toBe("hidden");
  });
});

// ---------------------------------------------------------------------------
// Allow-empty toggle (0.13)
// ---------------------------------------------------------------------------

function makeStatus(entries: RepoStatus["entries"]): RepoStatus {
  return {
    branch: "main",
    head: "abcdef1234567890",
    detached: false,
    ahead: 0,
    behind: 0,
    merging: false,
    rebasing: false,
    sequencer: false,
    bisecting: false,
    entries,
  };
}

const STAGED: RepoStatus["entries"] = [
  { path: "a.ts", old_path: null, index: "modified", worktree: "unmodified" },
];

describe("CommitBar allow-empty toggle", () => {
  beforeEach(() => {
    mocks.commit.mockResolvedValue("abc1234567890");
  });

  it("shows the toggle only when nothing is staged and commits empty when checked", async () => {
    render(CommitBar, { repoId: "r1", status: makeStatus([]) });
    await tick();

    const toggle = (await screen.findByLabelText(
      "Allow empty commit",
    )) as HTMLInputElement;
    expect(toggle.checked).toBe(false);

    const textarea = screen.getByLabelText("Commit message");
    await fireEvent.input(textarea, { target: { value: "marker commit" } });
    await tick();

    // Default off: nothing staged blocks the commit.
    const commitButton = screen.getByRole("button", {
      name: "Commit",
    }) as HTMLButtonElement;
    expect(commitButton.disabled).toBe(true);
    expect(mocks.commit).not.toHaveBeenCalled();

    await fireEvent.click(toggle);
    await tick();
    expect(toggle.checked).toBe(true);
    expect(commitButton.disabled).toBe(false);

    await fireEvent.click(commitButton);
    await waitFor(() => expect(mocks.commit).toHaveBeenCalledTimes(1));
    expect(mocks.commit).toHaveBeenCalledWith(
      "r1",
      expect.objectContaining({
        message: "marker commit",
        allow_empty: true,
      }),
    );
  });

  it("hides the toggle and sends allow_empty:false when changes are staged", async () => {
    render(CommitBar, { repoId: "r1", status: makeStatus(STAGED) });
    await tick();

    expect(screen.queryByLabelText("Allow empty commit")).toBeNull();

    const textarea = screen.getByLabelText("Commit message");
    await fireEvent.input(textarea, { target: { value: "real change" } });
    await tick();

    const commitButton = screen.getByRole("button", {
      name: "Commit",
    }) as HTMLButtonElement;
    expect(commitButton.disabled).toBe(false);

    await fireEvent.click(commitButton);
    await waitFor(() => expect(mocks.commit).toHaveBeenCalledTimes(1));
    expect(mocks.commit).toHaveBeenCalledWith(
      "r1",
      expect.objectContaining({ allow_empty: false }),
    );
  });
});

// ---------------------------------------------------------------------------
// Task 1.2: "Commit checked" over the Status-panel selection
// ---------------------------------------------------------------------------

describe("CommitBar commit-checked (task 1.2)", () => {
  beforeEach(() => {
    mocks.commit.mockResolvedValue("abc1234567890");
  });

  function unstagedStatus(): RepoStatus {
    return makeStatus([
      { path: "a.ts", old_path: null, index: "unmodified", worktree: "modified" },
      { path: "b.ts", old_path: null, index: "unmodified", worktree: "modified" },
    ]);
  }

  it("offers Commit checked (N) and sends paths for checked Changes rows", async () => {
    render(CommitBar, {
      repoId: "r1",
      status: unstagedStatus(),
      selectedKeys: ["changes:a.ts"],
    });
    await tick();

    const textarea = screen.getByLabelText("Commit message");
    await fireEvent.input(textarea, { target: { value: "checked a" } });
    await tick();

    // Nothing staged, but the checked path pre-stages inside the commit op.
    const commitButton = screen.getByRole("button", {
      name: "Commit checked (1)",
    }) as HTMLButtonElement;
    expect(commitButton.disabled).toBe(false);

    await fireEvent.click(commitButton);
    await waitFor(() => expect(mocks.commit).toHaveBeenCalledTimes(1));
    expect(mocks.commit).toHaveBeenCalledWith(
      "r1",
      expect.objectContaining({ message: "checked a", paths: ["a.ts"] }),
    );
  });

  it("keeps the plain Commit flow (no paths) for staged-row selections", async () => {
    render(CommitBar, {
      repoId: "r1",
      status: STAGED.length
        ? makeStatus([
            {
              path: "a.ts",
              old_path: null,
              index: "modified",
              worktree: "unmodified",
            },
          ])
        : makeStatus([]),
      selectedKeys: ["staged:a.ts"],
    });
    await tick();

    const textarea = screen.getByLabelText("Commit message");
    await fireEvent.input(textarea, { target: { value: "staged commit" } });
    await tick();

    const commitButton = screen.getByRole("button", {
      name: "Commit",
    }) as HTMLButtonElement;
    expect(commitButton.disabled).toBe(false);

    await fireEvent.click(commitButton);
    await waitFor(() => expect(mocks.commit).toHaveBeenCalledTimes(1));
    const payload = mocks.commit.mock.calls[0][1] as Record<string, unknown>;
    expect(payload).not.toHaveProperty("paths");
  });

  it("commits a partially staged new file from the index only (QA2-#4)", async () => {
    // AM entry: line-staged `beta` in the index, full file in the worktree,
    // Changes row checked. Must stay a plain Commit with NO paths so the
    // partial index content is what lands — never the whole worktree file.
    render(CommitBar, {
      repoId: "r1",
      status: makeStatus([
        {
          path: "qa-new.txt",
          old_path: null,
          index: "added",
          worktree: "modified",
        },
      ]),
      selectedKeys: ["changes:qa-new.txt"],
    });
    await tick();

    const textarea = screen.getByLabelText("Commit message");
    await fireEvent.input(textarea, { target: { value: "partial new file" } });
    await tick();

    expect(
      screen.queryByRole("button", { name: /Commit checked/ }),
    ).toBeNull();
    const commitButton = screen.getByRole("button", {
      name: "Commit",
    }) as HTMLButtonElement;
    expect(commitButton.disabled).toBe(false);

    await fireEvent.click(commitButton);
    await waitFor(() => expect(mocks.commit).toHaveBeenCalledTimes(1));
    const payload = mocks.commit.mock.calls[0][1] as Record<string, unknown>;
    expect(payload).not.toHaveProperty("paths");
  });

  it("shows staged +/- totals once lazy counts land (task 1.1)", async () => {
    mocks.repoStatusCounts.mockResolvedValue([
      {
        path: "a.ts",
        index_additions: 2,
        index_deletions: 1,
        worktree_additions: 0,
        worktree_deletions: 0,
      },
    ]);
    const status = makeStatus([
      { path: "a.ts", old_path: null, index: "modified", worktree: "unmodified" },
    ]);
    render(CommitBar, { repoId: "r1", status });
    await tick();
    // Counts are driven by StatusPanel's rendered windows now (the
    // lazy-window rule), not by CommitBar — simulate that fetch landing
    // for the staged row, which completes the totals gate.
    ensureStatusCounts("r1", status, status.entries);

    // Counts fetch is debounced (300ms) + batched inside the store.
    expect(await screen.findByText("+2 −1 staged", {}, { timeout: 3000 })).toBeTruthy();
    expect(mocks.repoStatusCounts).toHaveBeenCalledWith("r1", ["a.ts"]);
  });
});
