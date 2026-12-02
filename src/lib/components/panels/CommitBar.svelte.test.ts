/**
 * CommitBar auto-resize tests: verifies `scrollHeight` is cached to a single
 * read per update and unchanged pixel heights skip redundant `style.height`
 * writes while growing/shrinking still updates height and `overflowY`.
 */
import { cleanup, fireEvent, render, screen } from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const mocks = vi.hoisted(() => ({
  commit: vi.fn(),
  hooksList: vi.fn(),
  readFile: vi.fn(),
  signingInfo: vi.fn(),
  streamLog: vi.fn(),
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

beforeEach(() => {
  vi.clearAllMocks();
  mocks.hooksList.mockResolvedValue([]);
  mocks.signingInfo.mockResolvedValue({ active: false, format: "openpgp", key_id: null });
  mocks.readFile.mockRejectedValue(new Error("no template"));
});

afterEach(() => {
  cleanup();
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
