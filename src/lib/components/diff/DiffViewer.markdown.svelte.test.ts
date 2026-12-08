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

    await waitFor(() => {
      expect(container.querySelector("del.md-diff-del")?.textContent).toBe("Old");
      expect(container.querySelector("ins.md-diff-ins")?.textContent).toBe("New");
    });

    await fireEvent.click(screen.getByRole("button", { name: "Split" }));
    await waitFor(() => {
      expect(container.querySelector(".md-diff-split")).toBeTruthy();
      expect(screen.getByText("Old")).toBeTruthy();
      expect(screen.getByText("New")).toBeTruthy();
    });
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

    const fallbackBtn = await screen.findByRole("button", { name: "Show source diff" });
    expect(fallbackBtn).toBeTruthy();

    await fireEvent.click(fallbackBtn);
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Source" }).getAttribute("aria-pressed")).toBe("true");
    });
  });
});
