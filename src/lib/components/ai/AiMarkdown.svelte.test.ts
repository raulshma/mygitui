import { cleanup, render, waitFor } from "@testing-library/svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import * as markdownModel from "$lib/components/files/markdownModel";

const renderSpy = vi.spyOn(markdownModel, "renderMarkdown");

import AiMarkdown, {
  AI_MARKDOWN_CACHE_MAX,
  __resetAiMarkdownCacheForTests,
} from "./AiMarkdown.svelte";

describe("AiMarkdown LRU cache & module hoisting", () => {
  beforeEach(() => {
    renderSpy.mockClear();
    __resetAiMarkdownCacheForTests(true);
  });

  afterEach(() => {
    cleanup();
  });

  it("renders cached markdown synchronously on remount without re-parsing", async () => {
    const { container } = render(AiMarkdown, {
      props: { text: "**hello** world" },
    });

    await waitFor(() => {
      expect(container.querySelector(".ai-md strong")?.textContent).toBe("hello");
    });
    expect(renderSpy).toHaveBeenCalledTimes(1);

    cleanup();
    renderSpy.mockClear();

    // Remounting with the same source paints sanitized HTML synchronously
    // (no microtask/async wait and zero calls to renderMarkdown).
    const remount = render(AiMarkdown, {
      props: { text: "**hello** world" },
    });
    expect(remount.container.querySelector(".ai-md strong")?.textContent).toBe("hello");
    expect(renderSpy).not.toHaveBeenCalled();
  });

  it("evicts the least-recently-used entry past the 128-entry cap", async () => {
    const first = render(AiMarkdown, { props: { text: "**m0**" } });
    await waitFor(() => {
      expect(first.container.querySelector(".ai-md strong")?.textContent).toBe("m0");
    });
    cleanup();

    // Populate the remaining 127 slots so m0..m127 fill the 128-entry LRU.
    for (let i = 1; i < AI_MARKDOWN_CACHE_MAX; i++) {
      render(AiMarkdown, { props: { text: `**m${i}**` } });
      cleanup();
    }
    expect(renderSpy).toHaveBeenCalledTimes(AI_MARKDOWN_CACHE_MAX);
    renderSpy.mockClear();

    // Touch m0 (cache hit) so m1 becomes the oldest entry.
    render(AiMarkdown, { props: { text: "**m0**" } });
    cleanup();
    expect(renderSpy).not.toHaveBeenCalled();

    // Insert one more distinct message: evicts m1, keeps m0.
    render(AiMarkdown, { props: { text: "**m128**" } });
    cleanup();
    expect(renderSpy).toHaveBeenCalledTimes(1);
    renderSpy.mockClear();

    // m0 is still a cache hit; m1 was evicted and re-parses.
    render(AiMarkdown, { props: { text: "**m0**" } });
    cleanup();
    expect(renderSpy).not.toHaveBeenCalled();

    render(AiMarkdown, { props: { text: "**m1**" } });
    cleanup();
    expect(renderSpy).toHaveBeenCalledTimes(1);
  });

  it("renders plain text with streaming cursor while streaming=true", () => {
    const { container } = render(AiMarkdown, {
      props: { text: "**streaming**", streaming: true },
    });
    expect(container.querySelector(".ai-md")).toBeNull();
    expect(container.textContent).toContain("**streaming**");
    expect(renderSpy).not.toHaveBeenCalled();
  });

  it("handles async markdown load/render failures without unhandled rejections and keeps plain text fallback", async () => {
    const unhandled: unknown[] = [];
    const onUnhandled = (reason: unknown) => {
      unhandled.push(reason);
    };
    process.on("unhandledRejection", onUnhandled);
    renderSpy.mockImplementationOnce(() => {
      throw new Error("chunk render failure");
    });

    try {
      const { container } = render(AiMarkdown, {
        props: { text: "**fallback text**" },
      });

      await waitFor(() => {
        expect(renderSpy).toHaveBeenCalledTimes(1);
      });
      await new Promise((resolve) => setTimeout(resolve, 0));

      expect(unhandled).toEqual([]);
      expect(container.querySelector(".ai-md")).toBeNull();
      expect(container.textContent).toContain("**fallback text**");
    } finally {
      process.off("unhandledRejection", onUnhandled);
    }
  });
});
