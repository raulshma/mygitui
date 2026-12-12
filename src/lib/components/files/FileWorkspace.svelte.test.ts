/**
 * FileWorkspace tab middle-click: with enough open files the tab strip
 * overflows its scroll container, and a middle-button mousedown there
 * starts the webview's native autoscroll (the circular scroll cursor)
 * unless `preventDefault`ed — an autoscroll session swallows the
 * `auxclick` the close depends on, so the tab stayed open. The tab must
 * suppress autoscroll on the middle button only, and close on the
 * middle `auxclick` (mirrors the TabStrip / TabGroup / EditorPane tabs).
 *
 * Files are passed with `meta: null` (stat still in flight), so the tab
 * strip renders without mounting the CodeMirror editor; FileEditor /
 * FilePreview are mocked regardless to keep the import graph light.
 */
import { cleanup, render } from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, describe, expect, it, vi } from "vitest";
import FileWorkspace, { type OpenFileInfo } from "./FileWorkspace.svelte";

vi.mock("./FileEditor.svelte", () => ({ default: () => "" }));
vi.mock("./FilePreview.svelte", () => ({ default: () => "" }));

afterEach(cleanup);

const FILES: OpenFileInfo[] = [
  { path: "docs/lyrics-music-player.md", dirty: false, meta: null },
  { path: "README.md", dirty: false, meta: null },
];

function renderWorkspace(onClose = vi.fn()) {
  const onActivate = vi.fn();
  const utils = render(FileWorkspace, {
    props: {
      repoId: "repo-1",
      root: "/tmp/repo",
      openFiles: FILES,
      active: FILES[0]!.path,
      onActivate,
      onClose,
    },
  });
  return { ...utils, onActivate, onClose };
}

function tabAt(container: HTMLElement, index: number): HTMLElement {
  const tab = container.querySelector<HTMLElement>(`[data-tab-index="${index}"]`);
  if (tab === null) throw new Error(`tab ${index} not rendered`);
  return tab;
}

function dispatch(target: Element, type: string, button: number): MouseEvent {
  const event = new MouseEvent(type, { button, bubbles: true, cancelable: true });
  target.dispatchEvent(event);
  return event;
}

describe("FileWorkspace tab middle-click", () => {
  it("preventDefaults the middle-button mousedown so autoscroll never starts", async () => {
    const { container } = renderWorkspace();
    await tick();

    // Button 1 (middle): suppressed — this is what stops the webview's
    // autoscroll cursor and keeps the following auxclick alive.
    expect(dispatch(tabAt(container, 1), "mousedown", 1).defaultPrevented).toBe(true);
    // Primary button keeps its default (focus / activation flow untouched).
    expect(dispatch(tabAt(container, 1), "mousedown", 0).defaultPrevented).toBe(false);
    expect(dispatch(tabAt(container, 1), "mousedown", 2).defaultPrevented).toBe(false);
  });

  it("closes the tab whose strip cell is middle-clicked", async () => {
    const onClose = vi.fn();
    const { container } = renderWorkspace(onClose);
    await tick();

    dispatch(tabAt(container, 1), "auxclick", 1);
    expect(onClose).toHaveBeenCalledWith("README.md");

    // Right-button auxclick is the context menu's, not a close.
    dispatch(tabAt(container, 0), "auxclick", 2);
    expect(onClose).toHaveBeenCalledTimes(1);
  });
});
