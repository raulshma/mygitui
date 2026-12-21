import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/svelte";
import { tick } from "svelte";
import type { SearchQuery, SearchResponse } from "$lib/ipc/types";
import { emitUiEvent, onUiEvent } from "$lib/palette/events";
import {
  contextMenu,
  type MenuEntry,
  type MenuItem,
} from "$lib/components/menu/contextMenuStore.svelte";
import SearchPanel from "./SearchPanel.svelte";
import { searchPrefs } from "./searchPrefs.svelte";

const mocks = vi.hoisted(() => ({
  searchFiles: vi.fn(),
  cancelSearch: vi.fn(),
}));

vi.mock("$lib/ipc/client", () => ({
  searchFiles: (...args: unknown[]) => mocks.searchFiles(...args),
  cancelSearch: (...args: unknown[]) => mocks.cancelSearch(...args),
}));

type SearchCall = [repoId: string, searchId: string, query: SearchQuery];

function calls(): SearchCall[] {
  return mocks.searchFiles.mock.calls as SearchCall[];
}

function deferred<T>(): {
  promise: Promise<T>;
  resolve: (value: T) => void;
  reject: (err: unknown) => void;
} {
  let resolve!: (value: T) => void;
  let reject!: (err: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function sampleResponse(
  overrides: Partial<SearchResponse> = {},
): SearchResponse {
  return {
    files: [
      {
        path: "src/app.ts",
        match_count: 2,
        matches: [
          {
            line: 3,
            text: "const needle = 1;",
            ranges: [{ start: 6, end: 12 }],
            column: 6,
            length: 6,
          },
          {
            line: 10,
            text: "return needle;",
            ranges: [{ start: 7, end: 13 }],
            column: 7,
            length: 6,
          },
        ],
      },
      {
        path: "README.md",
        match_count: 1,
        matches: [
          {
            line: 1,
            text: "needle docs",
            ranges: [{ start: 0, end: 6 }],
            column: 0,
            length: 6,
          },
        ],
      },
    ],
    total_matches: 3,
    scanned_files: 2,
    truncated: false,
    cancelled: false,
    ...overrides,
  };
}

function resetPrefs(): void {
  searchPrefs.setCaseSensitive(false);
  searchPrefs.setWholeWord(false);
  searchPrefs.setRegex(false);
  searchPrefs.setInclude("");
  searchPrefs.setExclude("");
  searchPrefs.setShowInclude(false);
  searchPrefs.setShowExclude(false);
  searchPrefs.clearHistory();
}

function renderPanel(
  props: { repoId?: string; focusNonce?: number } = {},
) {
  return render(SearchPanel, {
    props: {
      repoId: props.repoId ?? "repo-1",
      focusNonce: props.focusNonce ?? 0,
    },
  });
}

function searchBox(): HTMLInputElement {
  return screen.getByRole("searchbox", { name: "Search files" }) as HTMLInputElement;
}

async function inputPattern(value: string): Promise<HTMLInputElement> {
  const input = searchBox();
  await fireEvent.input(input, { target: { value } });
  await tick();
  return input;
}

async function settle(): Promise<void> {
  await Promise.resolve();
  await Promise.resolve();
  await tick();
  await Promise.resolve();
  await tick();
}

async function runDebounced(value: string): Promise<void> {
  await inputPattern(value);
  await vi.advanceTimersByTimeAsync(250);
  await settle();
}

function previews(): string[] {
  return Array.from(document.querySelectorAll(".search-match-row .preview")).map(
    (node) => node.textContent ?? "",
  );
}

function menuItems(): MenuItem[] {
  return contextMenu.entries.filter((entry: MenuEntry): entry is MenuItem => !("separator" in entry));
}

beforeEach(() => {
  localStorage.clear();
  resetPrefs();
  contextMenu.hide();
  mocks.searchFiles.mockReset();
  mocks.cancelSearch.mockReset();
  mocks.cancelSearch.mockResolvedValue(true);
  mocks.searchFiles.mockResolvedValue(sampleResponse());
  vi.useFakeTimers();
});

afterEach(() => {
  cleanup();
  contextMenu.hide();
  vi.useRealTimers();
});

describe("SearchPanel — query lifecycle", () => {
  it("starts idle and focuses the search box when focusNonce changes", async () => {
    const { rerender } = renderPanel();
    await tick();

    expect(screen.getByText("Search files")).toBeTruthy();
    expect(screen.queryByText("No results found")).toBeNull();
    expect(mocks.searchFiles).not.toHaveBeenCalled();
    expect(
      screen.getByRole("button", { name: "Match case" }).getAttribute("aria-pressed"),
    ).toBe("false");

    const input = searchBox();
    expect(document.activeElement).not.toBe(input);
    await rerender({ repoId: "repo-1", focusNonce: 1 });
    await tick();
    expect(document.activeElement).toBe(input);
  });

  it("debounces typing and sends the current query with a fresh id", async () => {
    renderPanel();
    await inputPattern("needle");

    await vi.advanceTimersByTimeAsync(249);
    await tick();
    expect(mocks.searchFiles).not.toHaveBeenCalled();

    await vi.advanceTimersByTimeAsync(1);
    await settle();

    expect(mocks.searchFiles).toHaveBeenCalledTimes(1);
    const [repo, id, query] = calls()[0]!;
    expect(repo).toBe("repo-1");
    expect(id).toMatch(/^search-/);
    expect(query).toEqual({
      pattern: "needle",
      case_sensitive: false,
      whole_word: false,
      regex: false,
      include: [],
      exclude: [],
    });

    expect(screen.getByText("3 results in 2 files")).toBeTruthy();
    expect(screen.getByText("app.ts")).toBeTruthy();
    expect(screen.getByText("src")).toBeTruthy();
    expect(screen.getByText("README.md")).toBeTruthy();
    expect(previews()).toEqual([
      "const needle = 1;",
      "return needle;",
      "needle docs",
    ]);
    expect(Array.from(document.querySelectorAll("mark")).map((m) => m.textContent)).toEqual([
      "needle",
      "needle",
      "needle",
    ]);
  });

  it("does not re-run when typing away and back to the completed query", async () => {
    renderPanel();
    await runDebounced("needle");
    expect(mocks.searchFiles).toHaveBeenCalledTimes(1);
    expect(screen.getByText("3 results in 2 files")).toBeTruthy();

    // Detour inside the debounce window, then back to the completed term:
    // the on-screen results already answer it, so no new request fires
    // and the panel does not stay stuck in the loading state.
    await inputPattern("needleX");
    await inputPattern("needle");
    await vi.advanceTimersByTimeAsync(500);
    await settle();

    expect(mocks.searchFiles).toHaveBeenCalledTimes(1);
    expect(screen.queryByText("Searching…")).toBeNull();
    expect(screen.getByText("3 results in 2 files")).toBeTruthy();
  });

  it("runs immediately on Enter and remembers the term in history", async () => {
    renderPanel();
    const input = await inputPattern("needle");

    await fireEvent.keyDown(input, { key: "Enter" });
    await settle();
    expect(mocks.searchFiles).toHaveBeenCalledTimes(1);
    expect(searchPrefs.history).toEqual(["needle"]);

    // The pending debounce was cleared: no duplicate request follows.
    await vi.advanceTimersByTimeAsync(500);
    await settle();
    expect(mocks.searchFiles).toHaveBeenCalledTimes(1);

    const firstId = calls()[0]![1];
    await fireEvent.keyDown(input, { key: "Enter" });
    await settle();
    expect(mocks.searchFiles).toHaveBeenCalledTimes(2);
    expect(calls()[1]![1]).not.toBe(firstId);
    expect(searchPrefs.history).toEqual(["needle"]);
  });

  it("cancels superseded searches and ignores stale responses", async () => {
    const first = deferred<SearchResponse>();
    const second = deferred<SearchResponse>();
    mocks.searchFiles
      .mockImplementationOnce(() => first.promise)
      .mockImplementationOnce(() => second.promise);

    renderPanel();
    await runDebounced("alpha");
    expect(mocks.searchFiles).toHaveBeenCalledTimes(1);
    const [, firstId] = calls()[0]!;
    expect(screen.getAllByText("Searching…").length).toBeGreaterThan(0);

    await inputPattern("beta");
    await settle();
    expect(mocks.cancelSearch).toHaveBeenCalledWith("repo-1", firstId);

    first.resolve(
      sampleResponse({
        total_matches: 1,
        files: [
          {
            path: "old.ts",
            match_count: 1,
            matches: [
              {
                line: 1,
                text: "old needle",
                ranges: [{ start: 4, end: 10 }],
                column: 4,
                length: 6,
              },
            ],
          },
        ],
      }),
    );
    await settle();
    expect(screen.queryByText("old.ts")).toBeNull();

    await vi.advanceTimersByTimeAsync(250);
    await settle();
    expect(mocks.searchFiles).toHaveBeenCalledTimes(2);
    const [, secondId] = calls()[1]!;
    expect(secondId).not.toBe(firstId);

    second.resolve(sampleResponse());
    await settle();
    expect(screen.getByText("3 results in 2 files")).toBeTruthy();
    expect(screen.getByText("README.md")).toBeTruthy();
    expect(screen.queryByText("Searching…")).toBeNull();
  });

  it("clears results and cancels an in-flight request", async () => {
    const pending = deferred<SearchResponse>();
    mocks.searchFiles.mockImplementationOnce(() => pending.promise);

    renderPanel();
    await runDebounced("needle");
    const [, id] = calls()[0]!;

    await fireEvent.click(screen.getByRole("button", { name: "Clear search" }));
    await settle();
    expect(mocks.cancelSearch).toHaveBeenCalledWith("repo-1", id);
    expect(searchBox().value).toBe("");
    expect(screen.getByText("Search files")).toBeTruthy();

    pending.resolve(sampleResponse());
    await settle();
    expect(screen.queryByText("README.md")).toBeNull();
    expect(screen.getByText("Search files")).toBeTruthy();
  });

  it("clears the query on Escape", async () => {
    renderPanel();
    const input = await inputPattern("needle");
    await fireEvent.keyDown(input, { key: "Escape" });
    await settle();
    expect(searchBox().value).toBe("");
    expect(screen.getByText("Search files")).toBeTruthy();
  });

  it("clears prior results and reruns when the repository changes", async () => {
    const view = renderPanel({ repoId: "repo-1" });
    await runDebounced("needle");
    expect(screen.getByText("README.md")).toBeTruthy();

    mocks.searchFiles.mockResolvedValueOnce(
      sampleResponse({
        total_matches: 1,
        files: [
          {
            path: "other.ts",
            match_count: 1,
            matches: [
              {
                line: 9,
                text: "needle",
                ranges: [{ start: 0, end: 6 }],
                column: 0,
                length: 6,
              },
            ],
          },
        ],
      }),
    );
    await view.rerender({ repoId: "repo-2", focusNonce: 0 });
    await tick();
    expect(screen.queryByText("README.md")).toBeNull();

    await vi.advanceTimersByTimeAsync(250);
    await settle();
    expect(mocks.searchFiles).toHaveBeenCalledTimes(2);
    const [repo, , query] = calls()[1]!;
    expect(repo).toBe("repo-2");
    expect(query.pattern).toBe("needle");
    expect(screen.getByText("1 result in 1 file")).toBeTruthy();
    expect(screen.getByText("other.ts")).toBeTruthy();
  });

  it("cancels pending debounce timers and in-flight work on unmount", async () => {
    const pendingView = renderPanel();
    await inputPattern("needle");
    pendingView.unmount();
    await vi.advanceTimersByTimeAsync(300);
    await settle();
    expect(mocks.searchFiles).not.toHaveBeenCalled();

    const inFlight = deferred<SearchResponse>();
    mocks.searchFiles.mockImplementationOnce(() => inFlight.promise);
    const inFlightView = renderPanel();
    await runDebounced("needle");
    const [, id] = calls()[0]!;
    inFlightView.unmount();
    expect(mocks.cancelSearch).toHaveBeenCalledWith("repo-1", id);
    inFlight.resolve(sampleResponse());
    await settle();
  });
});

describe("SearchPanel — options, globs, and history", () => {
  it("sends match options and parsed include/exclude globs", async () => {
    renderPanel();
    const caseBtn = screen.getByRole("button", { name: "Match case" });
    const wholeBtn = screen.getByRole("button", { name: "Match whole word" });
    const regexBtn = screen.getByRole("button", { name: "Use regular expression" });
    await fireEvent.click(caseBtn);
    await fireEvent.click(wholeBtn);
    await fireEvent.click(regexBtn);
    expect(caseBtn.getAttribute("aria-pressed")).toBe("true");
    expect(wholeBtn.getAttribute("aria-pressed")).toBe("true");
    expect(regexBtn.getAttribute("aria-pressed")).toBe("true");

    await fireEvent.click(screen.getByRole("button", { name: "Include files" }));
    const include = screen.getByLabelText("Files to include");
    await fireEvent.input(include, { target: { value: "src/**, *.{ts,tsx}" } });
    await fireEvent.click(screen.getByRole("button", { name: "Exclude files" }));
    const exclude = screen.getByLabelText("Files to exclude");
    await fireEvent.input(exclude, { target: { value: "dist/**, *.lock" } });

    await runDebounced("needle");
    expect(calls()[0]![2]).toEqual({
      pattern: "needle",
      case_sensitive: true,
      whole_word: true,
      regex: true,
      include: ["src/**", "*.{ts,tsx}"],
      exclude: ["dist/**", "*.lock"],
    });
    expect(searchPrefs.includeCount).toBe(2);
    expect(searchPrefs.excludeCount).toBe(2);
  });

  it("toggles match modes from the search box with Alt+C/W/R", async () => {
    renderPanel();
    const input = searchBox();
    await fireEvent.keyDown(input, { key: "c", code: "KeyC", altKey: true });
    await fireEvent.keyDown(input, { key: "w", code: "KeyW", altKey: true });
    await fireEvent.keyDown(input, { key: "r", code: "KeyR", altKey: true });
    expect(
      screen.getByRole("button", { name: "Match case" }).getAttribute("aria-pressed"),
    ).toBe("true");
    expect(
      screen.getByRole("button", { name: "Match whole word" }).getAttribute("aria-pressed"),
    ).toBe("true");
    expect(
      screen.getByRole("button", { name: "Use regular expression" }).getAttribute("aria-pressed"),
    ).toBe("true");
  });

  it("lists recent history and reruns a selected term immediately", async () => {
    vi.useRealTimers();
    searchPrefs.recordHistory("alpha");
    searchPrefs.recordHistory("beta");
    renderPanel();
    await tick();

    await fireEvent.click(screen.getByRole("button", { name: "Search history" }));
    await tick();
    const item = await screen.findByRole("menuitem", { name: "alpha" });
    await fireEvent.click(item);
    await tick();
    await tick();

    expect(searchBox().value).toBe("alpha");
    expect(searchPrefs.history).toEqual(["alpha", "beta"]);
    expect(mocks.searchFiles).toHaveBeenCalledTimes(1);
    expect(calls()[0]![2].pattern).toBe("alpha");
  });
});

describe("SearchPanel — results, keyboard, and actions", () => {
  it("shows a searching state and then truncation/cancellation notes", async () => {
    const pending = deferred<SearchResponse>();
    mocks.searchFiles.mockImplementationOnce(() => pending.promise);
    renderPanel();
    await runDebounced("needle");
    expect(screen.getAllByText("Searching…").length).toBeGreaterThan(0);

    pending.resolve(sampleResponse({ truncated: true, cancelled: true }));
    await settle();
    expect(screen.getByText("3 results in 2 files")).toBeTruthy();
    expect(
      screen.getByText("Result limit reached — showing the first matches only."),
    ).toBeTruthy();
    expect(
      screen.getByText("Search was cancelled — showing partial results."),
    ).toBeTruthy();
  });

  it("shows an empty state when the search finishes with no files", async () => {
    mocks.searchFiles.mockResolvedValueOnce({
      files: [],
      total_matches: 0,
      scanned_files: 4,
      truncated: false,
      cancelled: false,
    });
    renderPanel();
    await runDebounced("zzz");
    expect(screen.getByText("0 results in 0 files")).toBeTruthy();
    expect(screen.getByText("No results found")).toBeTruthy();
    expect(screen.getByText(/No matches for "zzz"/)).toBeTruthy();
  });

  it("groups matches under collapsible file headers", async () => {
    renderPanel();
    await runDebounced("needle");
    expect(previews()).toEqual([
      "const needle = 1;",
      "return needle;",
      "needle docs",
    ]);

    const header = screen.getByText("app.ts").closest('[role="treeitem"]')!;
    expect(header.getAttribute("aria-expanded")).toBe("true");
    await fireEvent.click(header);
    await tick();
    const collapsed = screen.getByText("app.ts").closest('[role="treeitem"]')!;
    expect(collapsed.getAttribute("aria-expanded")).toBe("false");
    expect(previews()).toEqual(["needle docs"]);

    await fireEvent.click(collapsed);
    await tick();
    expect(previews()).toEqual([
      "const needle = 1;",
      "return needle;",
      "needle docs",
    ]);
  });

  it("navigates results by keyboard and opens a match at its exact location", async () => {
    const opened: Array<{
      repoId: string;
      path: string;
      line?: number;
      column?: number;
      length?: number;
    }> = [];
    const unlisten = onUiEvent("files-open-path", (detail) => opened.push(detail));
    renderPanel();
    await runDebounced("needle");

    const tree = screen.getByRole("tree", { name: "Search results" });
    await fireEvent.keyDown(tree, { key: "ArrowDown" });
    await fireEvent.keyDown(tree, { key: "ArrowDown" });
    await settle();
    const selected = document.querySelector('[role="treeitem"][aria-selected="true"]');
    expect(selected?.textContent).toContain("const needle = 1;");

    await fireEvent.keyDown(tree, { key: "Enter" });
    expect(opened).toEqual([
      {
        repoId: "repo-1",
        path: "src/app.ts",
        line: 3,
        column: 6,
        length: 6,
      },
    ]);
    expect(searchPrefs.history).toEqual(["needle"]);

    // Left on a match jumps to its file header; Left again collapses it.
    await fireEvent.keyDown(tree, { key: "ArrowLeft" });
    await settle();
    expect(
      document.querySelector('[role="treeitem"][aria-selected="true"]')?.textContent,
    ).toContain("app.ts");
    await fireEvent.keyDown(tree, { key: "ArrowLeft" });
    await settle();
    expect(
      screen.getByText("app.ts").closest('[role="treeitem"]')?.getAttribute("aria-expanded"),
    ).toBe("false");
    unlisten();
  });

  it("opens a clicked match with line/column/length", async () => {
    const opened = vi.fn();
    const unlisten = onUiEvent("files-open-path", opened);
    renderPanel();
    await runDebounced("needle");
    const rows = document.querySelectorAll<HTMLElement>(".search-match-row");
    expect(rows).toHaveLength(3);
    await fireEvent.click(rows[1]!);
    expect(opened).toHaveBeenCalledWith({
      repoId: "repo-1",
      path: "src/app.ts",
      line: 10,
      column: 7,
      length: 6,
    });
    unlisten();
  });

  it("exposes file and match context menus", async () => {
    renderPanel();
    await runDebounced("needle");

    const matchRow = document.querySelector<HTMLElement>(".search-match-row")!;
    await fireEvent.contextMenu(matchRow);
    expect(contextMenu.open).toBe(true);
    expect(menuItems().map((entry) => entry.label)).toEqual([
      "Open match",
      "Copy line text",
      "Copy path",
      "Copy path:line",
      "Reveal in Files",
    ]);

    const revealed = vi.fn();
    const unlisten = onUiEvent("files-reveal-path", revealed);
    menuItems()
      .find((entry) => entry.label === "Reveal in Files")!
      .run();
    expect(revealed).toHaveBeenCalledWith({ repoId: "repo-1", path: "src/app.ts" });
    unlisten();
    contextMenu.hide();

    const header = screen.getByText("README.md").closest<HTMLElement>('[role="treeitem"]')!;
    await fireEvent.contextMenu(header);
    expect(menuItems().map((entry) => entry.label)).toEqual([
      "Collapse",
      "Copy path",
      "Reveal in Files",
    ]);
    menuItems()
      .find((entry) => entry.label === "Collapse")!
      .run();
    await tick();
    expect(
      screen.getByText("README.md").closest('[role="treeitem"]')?.getAttribute("aria-expanded"),
    ).toBe("false");
    contextMenu.hide();
  });

  it("shows backend errors with a Retry action that reruns the query", async () => {
    mocks.searchFiles.mockRejectedValueOnce(new Error("invalid regex: unclosed group"));
    renderPanel();
    await runDebounced("(");
    expect(screen.getByRole("alert").textContent).toContain("Search failed");
    expect(screen.getByText("invalid regex: unclosed group")).toBeTruthy();

    mocks.searchFiles.mockResolvedValueOnce(sampleResponse());
    await fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await settle();
    expect(mocks.searchFiles).toHaveBeenCalledTimes(2);
    expect(calls()[1]![2].pattern).toBe("(");
    expect(screen.getByText("3 results in 2 files")).toBeTruthy();
  });

  it("focuses the input on the search-focus event only when the panel holds focus", async () => {
    renderPanel();
    await tick();
    const input = searchBox();
    input.blur();
    emitUiEvent("search-focus");
    await tick();
    expect(document.activeElement).not.toBe(input);

    input.focus();
    emitUiEvent("search-focus");
    await tick();
    expect(document.activeElement).toBe(input);
  });
});
