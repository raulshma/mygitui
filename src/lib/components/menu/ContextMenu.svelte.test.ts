import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { afterEach, describe, expect, it, vi } from "vitest";
import ContextMenu from "./ContextMenu.svelte";
import { contextMenu } from "./contextMenuStore.svelte";

afterEach(() => {
  cleanup();
  contextMenu.hide();
});

describe("ContextMenu keyboard activation", () => {
  it("runs the highlighted item on Enter", async () => {
    const run = vi.fn();
    render(ContextMenu);
    contextMenu.show(20, 20, [
      { id: "one", label: "Run one", run },
      { id: "two", label: "Run two", run: vi.fn() },
    ]);
    await screen.findByRole("menuitem", { name: "Run one" });
    await new Promise((r) => setTimeout(r, 50));
    await fireEvent.keyDown(document.activeElement as Element, { key: "ArrowDown" });
    await fireEvent.keyDown(document.activeElement as Element, { key: "Enter" });
    await waitFor(() => expect(run).toHaveBeenCalledTimes(1));
    expect(contextMenu.open).toBe(false);
  });
});

it("keeps machine headings out of the selectable checkout rows", async () => {
  render(ContextMenu);
  contextMenu.show(20, 20, [
    { id: "one", heading: "This machine", label: "repo", detail: "D:/repo",
      ariaLabel: "This machine — repo — D:/repo", run: vi.fn() },
    { id: "two", label: "review", detail: "C:/trees/review",
      ariaLabel: "This machine — review — C:/trees/review", run: vi.fn() },
  ]);
  await screen.findByRole("menuitem", { name: /This machine — review/ });
  expect(screen.getAllByText("This machine")).toHaveLength(1);
  expect(screen.getAllByRole("menuitem")).toHaveLength(2);
  expect(screen.getByTitle("C:/trees/review").textContent).toContain("review");
});
