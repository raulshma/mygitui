import { cleanup, render, screen, fireEvent, waitFor } from "@testing-library/svelte";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import DiffViewer from "$lib/components/diff/DiffViewer.svelte";
import type { FileDiff } from "$lib/ipc/types";

beforeAll(() => {
  if (!Element.prototype.scrollTo) {
    Element.prototype.scrollTo = () => {};
  }
});

afterEach(() => {
  cleanup();
});

function makeMdFile(path = "README.md"): FileDiff {
  return {
    path,
    old_path: null,
    binary: false,
    is_image: false,
    additions: 1,
    deletions: 1,
    hunks: [
      {
        old_start: 1,
        new_start: 1,
        lines: [
          { origin: " ", old_no: 1, new_no: 1, text: "# Title", highlights: [] },
          { origin: "-", old_no: 2, new_no: null, text: "Old text here.", highlights: [] },
          { origin: "+", old_no: null, new_no: 2, text: "New text here.", highlights: [] },
        ],
      },
    ],
  };
}

describe("DiffViewer markdown preview diff", () => {
  it("shows Source | Preview toggle on markdown files only when onLoadText is provided", () => {
    const mdFile = makeMdFile("docs/guide.md");
    const tsFile = makeMdFile("src/app.ts");

    const withoutLoader = render(DiffViewer, {
      props: { files: [mdFile, tsFile] },
    });
    expect(screen.queryByRole("button", { name: "Preview" })).toBeNull();
    withoutLoader.unmount();

    render(DiffViewer, {
      props: {
        files: [mdFile, tsFile],
        onLoadText: vi.fn().mockResolvedValue(""),
      },
    });
    const previewButtons = screen.getAllByRole("button", { name: "Preview" });
    expect(previewButtons).toHaveLength(1);
    expect(screen.getByRole("group", { name: "Diff view for docs/guide.md" })).toBeTruthy();
  });

  it("renders unified inline diff and split side-by-side diff when toggled to Preview", async () => {
    const loader = vi.fn(async (_path: string, old: boolean) =>
      old ? "# Title\n\nOld text here.\n" : "# Title\n\nNew text here.\n",
    );

    const { container } = render(DiffViewer, {
      props: {
        files: [makeMdFile()],
        mode: "unified",
        onLoadText: loader,
      },
    });

    await fireEvent.click(screen.getByRole("button", { name: "Preview" }));

    // Explicit generous timeout: the default 1s budget flakes under
    // full-suite load / slower containers (QA2-#12).
    await waitFor(
      () => {
        expect(container.querySelector("del.md-diff-del")?.textContent).toBe("Old");
        expect(container.querySelector("ins.md-diff-ins")?.textContent).toBe("New");
      },
      { timeout: 10_000 },
    );

    await fireEvent.click(screen.getByRole("button", { name: "Split" }));
    await waitFor(
      () => {
        expect(container.querySelector(".md-diff-split")).toBeTruthy();
        expect(screen.getByText("Old")).toBeTruthy();
        expect(screen.getByText("New")).toBeTruthy();
      },
      { timeout: 10_000 },
    );
  });

  it("shows fallback with Show source diff button when loading fails", async () => {
    const loader = vi.fn().mockRejectedValue(new Error("Markdown file is too large"));

    render(DiffViewer, {
      props: {
        files: [makeMdFile()],
        mode: "unified",
        onLoadText: loader,
      },
    });

    await fireEvent.click(screen.getByRole("button", { name: "Preview" }));

    const fallbackBtn = await screen.findByRole(
      "button",
      { name: "Show source diff" },
      { timeout: 10_000 },
    );
    expect(fallbackBtn).toBeTruthy();

    await fireEvent.click(fallbackBtn);
    await waitFor(
      () => {
        expect(screen.getByRole("button", { name: "Source" }).getAttribute("aria-pressed")).toBe("true");
      },
      { timeout: 10_000 },
    );
  });

  it("preserves markdown preview height and does not remount on wrap invalidation or scroll", async () => {
    const observers: Array<{ el: Element; cb: ResizeObserverCallback }> = [];
    const OrigRO = globalThis.ResizeObserver;
    globalThis.ResizeObserver = class MockRO {
      private cb: ResizeObserverCallback;
      constructor(cb: ResizeObserverCallback) {
        this.cb = cb;
      }
      observe(el: Element) {
        observers.push({ el, cb: this.cb });
      }
      unobserve() {}
      disconnect() {}
    } as unknown as typeof ResizeObserver;

    try {
      const longMd = Array.from({ length: 40 }, (_, i) => `Paragraph ${i + 1} content.`).join("\n\n");
      const loader = vi.fn(async (_path: string, old: boolean) =>
        old ? longMd : `${longMd}\n\nAdded tail paragraph.`,
      );

      const { container } = render(DiffViewer, {
        props: {
          files: [makeMdFile()],
          mode: "unified",
          wrap: true,
          onLoadText: loader,
        },
      });

      const viewport = container.querySelector(".viewport") as HTMLElement;
      Object.defineProperty(viewport, "clientHeight", { configurable: true, value: 500 });
      Object.defineProperty(viewport, "clientWidth", { configurable: true, value: 820 });
      for (const obs of observers) {
        if (obs.el === viewport) {
          obs.cb(
            [{ target: viewport, contentRect: { width: 820, height: 500 } as DOMRectReadOnly } as unknown as ResizeObserverEntry],
            {} as ResizeObserver,
          );
        }
      }

      await fireEvent.click(screen.getByRole("button", { name: "Preview" }));

      await waitFor(
        () => {
          expect(container.querySelector(".md-diff-added")).toBeTruthy();
        },
        { timeout: 10_000 },
      );

      const mdEl = container.querySelector(".md-diff") as HTMLElement;
      Object.defineProperty(mdEl, "offsetHeight", { configurable: true, value: 1600 });
      for (const obs of observers) {
        if (obs.el === mdEl) {
          obs.cb(
            [{ target: mdEl, contentRect: { width: 820, height: 1600 } as DOMRectReadOnly } as unknown as ResizeObserverEntry],
            {} as ResizeObserver,
          );
        }
      }

      // Simulate vertical scrollbar appearing (viewport width shrinks 820 -> 805, triggering wrapCtx invalidation).
      Object.defineProperty(viewport, "clientWidth", { configurable: true, value: 805 });
      for (const obs of observers) {
        if (obs.el === viewport) {
          obs.cb(
            [{ target: viewport, contentRect: { width: 805, height: 500 } as DOMRectReadOnly } as unknown as ResizeObserverEntry],
            {} as ResizeObserver,
          );
        }
      }
      await new Promise((r) => requestAnimationFrame(r));

      // Content height must stay 40 + 1600 = 1640px (not revert to 280px).
      const content = container.querySelector(".content") as HTMLElement;
      expect(content.style.height).toBe("1640px");

      // Scroll down past the old 240px estimate + 400px overscan (640px).
      viewport.scrollTop = 900;
      await fireEvent.scroll(viewport);
      await new Promise((r) => requestAnimationFrame(r));

      expect(screen.queryByText("Rendering markdown diff…")).toBeNull();
      expect(container.querySelector(".md-diff-added")).toBeTruthy();
      expect(loader).toHaveBeenCalledTimes(2);
    } finally {
      globalThis.ResizeObserver = OrigRO;
    }
  });
});
