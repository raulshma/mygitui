import { cleanup, render, screen, fireEvent, waitFor } from "@testing-library/svelte";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { resetRenderedPrefs, renderedPrefs } from "$lib/preview/renderedPref.svelte";
import DiffViewer from "$lib/components/diff/DiffViewer.svelte";
import type { FileDiff } from "$lib/ipc/types";

beforeAll(() => {
  if (!Element.prototype.scrollTo) {
    Element.prototype.scrollTo = () => {};
  }
});

afterEach(() => {
  cleanup();
  localStorage.clear();
  resetRenderedPrefs();
});

function makeHtmlFile(path = "page.html"): FileDiff {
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
          { origin: " ", old_no: 1, new_no: 1, text: "<p>keep</p>", highlights: [] },
          { origin: "-", old_no: 2, new_no: null, text: "<p>Old</p>", highlights: [] },
          { origin: "+", old_no: null, new_no: 2, text: "<p>New</p>", highlights: [] },
        ],
      },
    ],
  };
}

describe("DiffViewer html rendered preview", () => {
  it("shows Source | Rendered on html files only when onLoadText is provided", () => {
    const htmlFile = makeHtmlFile("site/page.html");

    const withoutLoader = render(DiffViewer, {
      props: { files: [htmlFile] },
    });
    expect(screen.queryByRole("button", { name: "Rendered" })).toBeNull();
    withoutLoader.unmount();

    render(DiffViewer, {
      props: {
        files: [htmlFile],
        onLoadText: vi.fn().mockResolvedValue(""),
      },
    });
    expect(screen.getByRole("button", { name: "Rendered" })).toBeTruthy();
    expect(screen.getByRole("group", { name: "Diff view for site/page.html" })).toBeTruthy();
  });

  it("the Rendered toggle flips the row kind (persisted via renderedPrefs)", async () => {
    const loader = vi.fn(async (_path: string, old: boolean) =>
      old ? "<p>Old</p>" : "<p>New</p>",
    );
    const { container } = render(DiffViewer, {
      props: {
        files: [makeHtmlFile()],
        mode: "unified",
        onLoadText: loader,
      },
    });

    // Default = source: plain text rows, no sandboxed frame.
    expect(container.querySelector(".html-preview")).toBeNull();
    expect(container.querySelector('[data-testid="html-preview-frame"]')).toBeNull();

    await fireEvent.click(screen.getByRole("button", { name: "Rendered" }));

    await waitFor(
      () => {
        expect(container.querySelector(".html-preview")).toBeTruthy();
        expect(container.querySelector('[data-testid="html-preview-frame"]')).toBeTruthy();
      },
      { timeout: 10_000 },
    );

    // The choice lives in the persisted per-path pref: another viewer for
    // the same path (a re-opened diff) starts rendered.
    cleanup();
    const second = render(DiffViewer, {
      props: {
        files: [makeHtmlFile()],
        mode: "unified",
        onLoadText: loader,
      },
    });
    await waitFor(
      () => {
        expect(second.container.querySelector(".html-preview")).toBeTruthy();
      },
      { timeout: 10_000 },
    );

    // Back to source through the same header control.
    await fireEvent.click(screen.getByRole("button", { name: "Source" }));
    await waitFor(
      () => {
        expect(second.container.querySelector(".html-preview")).toBeNull();
        expect(second.container.querySelector('[data-testid="html-preview-frame"]')).toBeNull();
      },
      { timeout: 10_000 },
    );
    expect(renderedPrefs.htmlFor("page.html")).toBe(false);
  });
});
