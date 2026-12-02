import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { BlameLine, LogPage } from "$lib/ipc/types";
import { contextMenu, isSeparator } from "$lib/components/menu/contextMenuStore.svelte";
import { ai } from "$lib/ai/ai.svelte";

const mockRepoBlame = vi.fn();
const mockStatFile = vi.fn();
const mockStreamLog = vi.fn();
const mockReadFile = vi.fn();

vi.mock("$lib/ipc/client", async (importOriginal) => ({
  ...(await importOriginal<typeof import("$lib/ipc/client")>()),
  repoBlame: (...args: unknown[]) => mockRepoBlame(...args),
  statFile: (...args: unknown[]) => mockStatFile(...args),
  readFile: (...args: unknown[]) => mockReadFile(...args),
  streamLog: (
    repoId: string,
    filter: unknown,
    onPage: (p: LogPage) => void,
    consumerId?: string,
  ) => mockStreamLog(repoId, filter, onPage, consumerId),
}));

import BlameView from "./BlameView.svelte";

const SHA = "1111222233334444555566667777888899990000";
const PARENT_SHA = "aaaa222233334444555566667777888899990000";

function makeLine(lineNo: number, text: string): BlameLine {
  const sig = {
    name: "Alice",
    email: "alice@example.com",
    time: 1700000000,
    offset_minutes: 0,
  };
  return {
    line_no: lineNo,
    sha: SHA,
    signature: sig,
    final_sha: SHA,
    final_signature: sig,
    text,
    ignored: false,
  };
}

describe("BlameView", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockStatFile.mockRejectedValue(new Error("missing"));
    mockRepoBlame.mockResolvedValue([makeLine(1, "const x = 1;")]);
    mockStreamLog.mockImplementation(
      async (_repoId: string, _filter: unknown, onPage: (page: LogPage) => void) => {
        onPage({
          commits: [
            {
              sha: SHA,
              parents: [PARENT_SHA],
              author: { name: "Alice", email: "alice@example.com", time: 1700000000, offset_minutes: 0 },
              committer: { name: "Alice", email: "alice@example.com", time: 1700000000, offset_minutes: 0 },
              summary: "feat: line",
              refs: [],
            },
          ],
          rows: [],
          next_cursor: null,
          generation: 1,
        });
      },
    );
  });

  afterEach(() => {
    cleanup();
  });

  it("requests parent lookup with limit: 1 and a dedicated consumerId", async () => {
    render(BlameView, {
      props: {
        repoId: "repo-1",
        path: "src/app.ts",
      },
    });

    const lineRow = await screen.findByText("const x = 1;");
    await fireEvent.click(lineRow);

    await waitFor(() => {
      expect(mockStreamLog).toHaveBeenCalledWith(
        "repo-1",
        expect.objectContaining({
          refs: [SHA],
          limit: 1,
        }),
        expect.any(Function),
        "blame-parent",
      );
    });
    expect(await screen.findByText(`Blame from ${PARENT_SHA.slice(0, 8)}`)).toBeTruthy();
  });

  it("does not poison parentsCache when a stream resolves with zero pages", async () => {
    let calls = 0;
    mockStreamLog.mockImplementation(
      async (_repoId: string, _filter: unknown, onPage: (page: LogPage) => void) => {
        calls++;
        if (calls === 1) {
          // Cancelled/superseded stream: resolves without delivering any page.
          return;
        }
        onPage({
          commits: [
            {
              sha: SHA,
              parents: [PARENT_SHA],
              author: { name: "Alice", email: "alice@example.com", time: 1700000000, offset_minutes: 0 },
              committer: { name: "Alice", email: "alice@example.com", time: 1700000000, offset_minutes: 0 },
              summary: "feat: line",
              refs: [],
            },
          ],
          rows: [],
          next_cursor: null,
          generation: 2,
        });
      },
    );

    render(BlameView, {
      props: {
        repoId: "repo-1",
        path: "src/app.ts",
      },
    });

    const lineRow = await screen.findByText("const x = 1;");
    await fireEvent.click(lineRow);

    await waitFor(() => {
      expect(mockStreamLog).toHaveBeenCalledTimes(1);
    });
    expect(screen.queryByText(`Blame from ${PARENT_SHA.slice(0, 8)}`)).toBeNull();

    // A second click retries the stream because the zero-page result was not cached.
    await fireEvent.click(lineRow);
    expect(await screen.findByText(`Blame from ${PARENT_SHA.slice(0, 8)}`)).toBeTruthy();
    expect(mockStreamLog).toHaveBeenCalledTimes(2);
  });

  it("does not poison summaryCache when a stream resolves with zero pages", async () => {
    const enabledSpy = vi.spyOn(ai, "isEnabled").mockReturnValue(true);
    const featureSpy = vi.spyOn(ai, "isFeatureEnabled").mockReturnValue(true);
    const runSpy = vi.spyOn(ai, "run").mockResolvedValue({
      kind: "explain-blame",
      text: "Explanation",
      result: { text: "Explanation", backend: "opencode", model: "test", elapsedMs: 10 },
    } as Awaited<ReturnType<typeof ai.run>>);
    mockReadFile.mockResolvedValue(new TextEncoder().encode("const x = 1;\n"));

    let summaryCalls = 0;
    mockStreamLog.mockImplementation(
      async (
        _repoId: string,
        _filter: unknown,
        onPage: (page: LogPage) => void,
        consumerId?: string,
      ) => {
        if (consumerId !== "blame-summary") return;
        summaryCalls++;
        if (summaryCalls === 1) return; // cancelled zero-page stream
        onPage({
          commits: [
            {
              sha: SHA,
              parents: [PARENT_SHA],
              author: { name: "Alice", email: "alice@example.com", time: 1700000000, offset_minutes: 0 },
              committer: { name: "Alice", email: "alice@example.com", time: 1700000000, offset_minutes: 0 },
              summary: "feat: real summary",
              refs: [],
            },
          ],
          rows: [],
          next_cursor: null,
          generation: 2,
        });
      },
    );

    try {
      render(BlameView, {
        props: {
          repoId: "repo-1",
          path: "src/app.ts",
        },
      });

      const lineRow = await screen.findByText("const x = 1;");
      const triggerExplain = async () => {
        await fireEvent.contextMenu(lineRow);
        const item = contextMenu.entries.find(
          (entry) => !isSeparator(entry) && entry.id === "ai-explain-line",
        );
        expect(item && !isSeparator(item)).toBe(true);
        if (item && !isSeparator(item)) item.run();
      };

      await triggerExplain();
      await waitFor(() => {
        expect(runSpy).toHaveBeenCalledTimes(1);
      });
      expect(runSpy.mock.calls[0]?.[1]).toEqual(
        expect.objectContaining({ commitSummary: undefined }),
      );

      // Second explain retries streamLog instead of reusing a poisoned null entry.
      await triggerExplain();
      await waitFor(() => {
        expect(runSpy).toHaveBeenCalledTimes(2);
      });
      expect(summaryCalls).toBe(2);
      expect(runSpy.mock.calls[1]?.[1]).toEqual(
        expect.objectContaining({ commitSummary: "feat: real summary" }),
      );
    } finally {
      enabledSpy.mockRestore();
      featureSpy.mockRestore();
      runSpy.mockRestore();
      contextMenu.hide();
    }
  });
});
