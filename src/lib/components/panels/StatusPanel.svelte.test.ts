/**
 * Focused component tests for `StatusPanel.svelte`:
 * - Repo switch preserves `rowEls` entries for reused row keys (#10)
 * - Virtualized `focusRow` scrolls to the right offset in both plain and
 *   submodule-accordion modes (#29)
 */

import { cleanup, fireEvent, render, waitFor } from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { RepoStatus, StatusEntry, SubmoduleInfo } from "$lib/ipc/types";

const mocks = vi.hoisted(() => ({
  submodules: vi.fn(),
  openRepo: vi.fn(),
  remoteRepoOpen: vi.fn(),
  repoStatus: vi.fn(),
  closeRepo: vi.fn(),
  stage: vi.fn(),
  stageAll: vi.fn(),
  discard: vi.fn(),
  gitignoreAdd: vi.fn(),
  stashPush: vi.fn(),
  submoduleSync: vi.fn(),
  submoduleUpdate: vi.fn(),
  checkpoints: vi.fn(),
  openerReveal: vi.fn(),
  openerOpen: vi.fn(),
}));

vi.mock("$lib/ipc/client", async (importOriginal) => ({
  ...(await importOriginal<typeof import("$lib/ipc/client")>()),
  ...mocks,
}));

vi.mock("$lib/components/panels/CommitBar.svelte", () => ({
  default: () => {},
}));

vi.mock("@tauri-apps/plugin-opener", () => ({
  revealItemInDir: mocks.openerReveal,
  openPath: mocks.openerOpen,
  openUrl: vi.fn().mockResolvedValue(undefined),
}));

import StatusPanel from "./StatusPanel.svelte";
import { contextMenu } from "$lib/components/menu/contextMenuStore.svelte";
import {
  statusIgnoredPrefs,
  statusViewPrefs,
} from "./statusTreePrefs.svelte";

function makeEntry(
  path: string,
  opts: Partial<StatusEntry> = {},
): StatusEntry {
  return {
    path,
    old_path: null,
    index: "unmodified",
    worktree: "modified",
    ...opts,
  };
}

function makeStatus(entries: StatusEntry[], branch = "main"): RepoStatus {
  return {
    branch,
    head: "1111222233334444555566667777888899990000",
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

function makeSubmodule(path: string): SubmoduleInfo {
  return {
    path,
    name: path,
    url: `https://example.com/${path}.git`,
    head_sha: "aaaa222233334444555566667777888899990000",
    recorded_sha: "aaaa222233334444555566667777888899990000",
    initialized: true,
    status: "modified content",
  };
}

beforeEach(() => {
  vi.clearAllMocks();
  mocks.submodules.mockResolvedValue([]);
  mocks.closeRepo.mockResolvedValue(undefined);
  mocks.openerReveal.mockResolvedValue(undefined);
  mocks.openerOpen.mockResolvedValue(undefined);
  // Each test starts from the default (hidden) Ignored group, menu closed.
  statusIgnoredPrefs.setShow(false);
  // And from the default flat/path/substring view (the prefs are a shared
  // singleton — a tree test must not leak its grouping into later tests).
  statusViewPrefs.setView("list");
  statusViewPrefs.setSort("path");
  statusViewPrefs.setFilterMode("substring");
  contextMenu.hide();
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("StatusPanel", () => {
  it("retains rowEls entries for overlapping row keys across a repo switch", async () => {
    const onOpenDiff = vi.fn();
    const { container, rerender } = render(StatusPanel, {
      props: {
        repoId: "repo-1",
        root: "/repo-1",
        repoName: "repo-1",
        status: makeStatus([makeEntry("README.md"), makeEntry("a.ts")]),
        selected: [],
        onOpenDiff,
      },
    });
    await tick();

    // Switch repos while keeping an overlapping row key (`changes:README.md`).
    await rerender({
      repoId: "repo-2",
      root: "/repo-2",
      repoName: "repo-2",
      status: makeStatus([makeEntry("README.md"), makeEntry("b.ts")]),
      selected: [],
      onOpenDiff,
    });
    await tick();

    const firstRow = container.querySelector<HTMLElement>(
      '[data-row-key="changes:README.md"]',
    )!;
    const secondRow = container.querySelector<HTMLElement>(
      '[data-row-key="changes:b.ts"]',
    )!;
    expect(firstRow).toBeTruthy();
    expect(secondRow).toBeTruthy();

    // Keyboard navigation from b.ts back up to README.md relies on rowEls.get().
    secondRow.focus();
    await fireEvent.keyDown(secondRow, { key: "ArrowDown" });
    await fireEvent.keyDown(secondRow, { key: "ArrowUp" });
    await tick();

    expect(document.activeElement).toBe(firstRow);
  });

  it("follows the focused key when a refresh shifts its row index", async () => {
    const props = {
      repoId: "repo-1",
      root: "/repo-1",
      repoName: "repo-1",
      status: makeStatus([makeEntry("b.ts"), makeEntry("c.ts"), makeEntry("d.ts")]),
      selected: [],
      onOpenDiff: vi.fn(),
    };
    const { container, rerender } = render(StatusPanel, { props });
    const row = (name: string) =>
      container.querySelector<HTMLElement>(`[data-row-key="changes:${name}.ts"]`)!;
    await fireEvent.keyDown(row("b"), { key: "ArrowDown" });
    expect(document.activeElement).toBe(row("c"));

    await rerender({
      ...props,
      status: makeStatus([makeEntry("a.ts"), ...props.status.entries]),
    });
    await fireEvent.keyDown(row("c"), { key: "ArrowDown" });
    expect(document.activeElement).toBe(row("d"));
  });

  it("scrolls and focuses an unmounted virtualized row in plain mode", async () => {
    const rafCallbacks: FrameRequestCallback[] = [];
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafCallbacks.push(cb);
      return rafCallbacks.length;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {});

    const entries = Array.from({ length: 200 }, (_, i) =>
      makeEntry(`src/file-${String(i).padStart(3, "0")}.ts`),
    );

    const { container } = render(StatusPanel, {
      props: {
        repoId: "repo-large",
        root: "/repo-large",
        repoName: "repo-large",
        status: makeStatus(entries),
        selected: [],
        onOpenDiff: vi.fn(),
      },
    });
    await tick();

    const tree = container.querySelector<HTMLElement>(".tree")!;
    Object.defineProperty(tree, "clientHeight", {
      configurable: true,
      value: 240,
    });
    tree.scrollTop = 0;
    await fireEvent.scroll(tree);
    while (rafCallbacks.length > 0) rafCallbacks.shift()!(16);
    await tick();

    // Last row is beyond the initial virtualized window.
    const lastKey = "changes:src/file-199.ts";
    expect(container.querySelector(`[data-row-key="${lastKey}"]`)).toBeNull();

    const firstRow = container.querySelector<HTMLElement>(
      '[data-row-key="changes:src/file-000.ts"]',
    )!;
    expect(firstRow).toBeTruthy();
    await fireEvent.keyDown(firstRow, { key: "End" });
    await tick();

    // STATUS_SECTION_HEIGHT (24) + 199 * STATUS_ROW_HEIGHT (24) + 24 - 240 = 4584.
    expect(tree.scrollTop).toBe(24 + 199 * 24 + 24 - 240);

    // The target row is now mounted and focused on the next animation frame.
    const lastRow = container.querySelector<HTMLElement>(
      `[data-row-key="${lastKey}"]`,
    )!;
    expect(lastRow).toBeTruthy();
    while (rafCallbacks.length > 0) rafCallbacks.shift()!(16);
    expect(document.activeElement).toBe(lastRow);
  });

  it("scrolls and focuses an unmounted virtualized submodule row in accordion mode", async () => {
    const rafCallbacks: FrameRequestCallback[] = [];
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafCallbacks.push(cb);
      return rafCallbacks.length;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {});

    const subEntries = Array.from({ length: 200 }, (_, i) =>
      makeEntry(`mod/item-${String(i).padStart(3, "0")}.ts`),
    );
    mocks.submodules.mockResolvedValue([makeSubmodule("libs/sub")]);
    mocks.openRepo.mockResolvedValue({ repo_id: "sub-repo-1" });
    mocks.repoStatus.mockResolvedValue(makeStatus(subEntries, "sub-main"));

    const { container } = render(StatusPanel, {
      props: {
        repoId: "repo-super",
        root: "/repo-super",
        repoName: "repo-super",
        status: makeStatus([makeEntry("main-a.ts"), makeEntry("main-b.ts")]),
        selected: [],
        onOpenDiff: vi.fn(),
      },
    });

    await waitFor(() => {
      expect(container.querySelector(".multi-repo-tree")).toBeTruthy();
      expect(mocks.repoStatus).toHaveBeenCalledWith("sub-repo-1");
    });
    await tick();

    const tree = container.querySelector<HTMLElement>(".multi-repo-tree")!;
    Object.defineProperty(tree, "clientHeight", {
      configurable: true,
      value: 240,
    });
    tree.scrollTop = 0;
    await fireEvent.scroll(tree);
    while (rafCallbacks.length > 0) rafCallbacks.shift()!(16);
    await tick();

    await waitFor(() => {
      expect(
        container.querySelector('[data-row-key="libs/sub:changes:mod/item-000.ts"]'),
      ).toBeTruthy();
    });

    const lastSubKey = "libs/sub:changes:mod/item-199.ts";
    expect(container.querySelector(`[data-row-key="${lastSubKey}"]`)).toBeNull();

    const firstMainRow = container.querySelector<HTMLElement>(
      '[data-row-key="changes:main-a.ts"]',
    )!;
    await fireEvent.keyDown(firstMainRow, { key: "End" });
    await tick();

    // Expected offset:
    // main accordion (28) + main changes header (24) + 2 main rows (48)
    // + sub accordion (28) + sub changes header (24) + 199 * 24
    const expectedRowTop = 28 + 24 + 2 * 24 + 28 + 24 + 199 * 24;
    expect(tree.scrollTop).toBe(expectedRowTop + 24 - 240);

    const lastSubRow = container.querySelector<HTMLElement>(
      `[data-row-key="${lastSubKey}"]`,
    )!;
    expect(lastSubRow).toBeTruthy();
    while (rafCallbacks.length > 0) rafCallbacks.shift()!(16);
    expect(document.activeElement).toBe(lastSubRow);
  });

  it("clicking a submodule change routes the diff to the submodule repo and keeps the accordion", async () => {
    const onOpenDiff = vi.fn();
    mocks.submodules.mockResolvedValue([makeSubmodule("child")]);
    mocks.openRepo.mockResolvedValue({ repo_id: "sub-repo-1" });
    mocks.repoStatus.mockResolvedValue(
      makeStatus([makeEntry("src/sub.ts")], "sub-main"),
    );

    const { container } = render(StatusPanel, {
      props: {
        repoId: "repo-super",
        root: "/repo-super",
        repoName: "repo-super",
        // The superproject reports the dirty submodule gitlink itself.
        status: makeStatus([makeEntry("child")]),
        selected: [],
        onOpenDiff,
      },
    });

    await waitFor(() => {
      expect(
        container.querySelector('[data-row-key="child:changes:src/sub.ts"]'),
      ).toBeTruthy();
    });
    await tick();

    const subRow = container.querySelector<HTMLElement>(
      '[data-row-key="child:changes:src/sub.ts"]',
    )!;
    await fireEvent.click(subRow);
    await tick();

    // The diff is requested against the SUBMODULE's repo/root, unstaged scope.
    expect(onOpenDiff).toHaveBeenCalledTimes(1);
    const [entry, targetRepoId, targetRoot, , scope] =
      onOpenDiff.mock.calls[0] as [
        StatusEntry,
        string,
        string,
        string,
        string,
      ];
    expect(entry.path).toBe("src/sub.ts");
    expect(targetRepoId).toBe("sub-repo-1");
    expect(targetRoot).toBe("/repo-super/child");
    expect(scope).toBe("unstaged");

    // The submodule accordion and its rows survive the click (the reported
    // bug: the submodule changes UI vanished until a manual refresh).
    expect(container.querySelector(".multi-repo-tree")).toBeTruthy();
    expect(
      container.querySelector('[data-row-key="child:changes:src/sub.ts"]'),
    ).toBeTruthy();
    expect(container.textContent).toContain("child");
  });

  it("re-renders virtualized staged rows immediately after scroll, collapse, and expand", async () => {
    const rafCallbacks: FrameRequestCallback[] = [];
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafCallbacks.push(cb);
      return rafCallbacks.length;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {});

    const entries = Array.from({ length: 200 }, (_, i) =>
      makeEntry(`src/staged-${String(i).padStart(3, "0")}.ts`, {
        index: "modified",
        worktree: "unmodified",
      }),
    );

    const { container } = render(StatusPanel, {
      props: {
        repoId: "repo-staged-collapse",
        root: "/repo-staged-collapse",
        repoName: "repo-staged-collapse",
        status: makeStatus(entries),
        selected: [],
        onOpenDiff: vi.fn(),
      },
    });
    await tick();

    const tree = container.querySelector<HTMLElement>(".tree")!;
    Object.defineProperty(tree, "clientHeight", {
      configurable: true,
      value: 240,
    });
    tree.scrollTop = 1000;
    await fireEvent.scroll(tree);
    while (rafCallbacks.length > 0) rafCallbacks.shift()!(16);
    await tick();

    const stagedHeader = Array.from(
      container.querySelectorAll<HTMLButtonElement>("button[aria-expanded]"),
    ).find((btn) => btn.textContent?.includes("Staged Changes"))!;
    expect(stagedHeader).toBeTruthy();

    // Collapse Staged Changes; browser clamps scrollTop back to 0 and fires scroll.
    await fireEvent.click(stagedHeader);
    await tick();
    tree.scrollTop = 0;
    await fireEvent.scroll(tree);
    while (rafCallbacks.length > 0) rafCallbacks.shift()!(16);
    await tick();

    expect(
      container.querySelector('[data-row-key="staged:src/staged-000.ts"]'),
    ).toBeNull();

    // Expand Staged Changes — rows must render immediately without another scroll.
    await fireEvent.click(stagedHeader);
    await tick();

    expect(
      container.querySelector('[data-row-key="staged:src/staged-000.ts"]'),
    ).toBeTruthy();
  });

  it("sends a mixed stage+unstage selection as one stage request", async () => {
    mocks.stage.mockResolvedValue(undefined);
    const { container } = render(StatusPanel, {
      props: {
        repoId: "repo-mixed",
        root: "/repo-mixed",
        repoName: "repo-mixed",
        status: makeStatus([
          makeEntry("staged.ts", {
            index: "modified",
            worktree: "unmodified",
          }),
          makeEntry("changed.ts"),
        ]),
        selected: ["staged:staged.ts", "changes:changed.ts"],
        onOpenDiff: vi.fn(),
      },
    });
    await tick();

    const stagedRow = container.querySelector<HTMLElement>(
      '[data-row-key="staged:staged.ts"]',
    )!;
    expect(stagedRow).toBeTruthy();
    stagedRow.focus();
    await fireEvent.keyDown(stagedRow, { key: "s" });

    await waitFor(() => {
      expect(mocks.stage).toHaveBeenCalledTimes(1);
    });
    expect(mocks.stage).toHaveBeenCalledWith("repo-mixed", {
      targets: [{ file: "changed.ts" }],
      unstage: false,
      also_unstage: [{ file: "staged.ts" }],
    });
  });

  function menuItem(id: string) {
    const found = contextMenu.entries.find((e) => "id" in e && e.id === id);
    if (!found || "separator" in found)
      throw new Error(`menu entry ${id} missing`);
    return found;
  }

  it("hides the Ignored group by default; the toggle shows it collapsed", async () => {
    const { container } = render(StatusPanel, {
      props: {
        repoId: "repo-ign",
        root: "/repo-ign",
        repoName: "repo-ign",
        status: makeStatus([
          makeEntry("a.ts"),
          makeEntry("node_modules/", { worktree: "ignored" }),
        ]),
        selected: [],
        onOpenDiff: vi.fn(),
      },
    });
    await tick();

    const ignoredHeader = () =>
      Array.from(
        container.querySelectorAll<HTMLButtonElement>("button[aria-expanded]"),
      ).find((b) => b.textContent?.includes("Ignored"));
    // Default hidden: no Ignored section, just the hidden-count hint.
    expect(ignoredHeader()).toBeUndefined();
    expect(container.textContent).toContain("1 ignored file hidden");

    statusIgnoredPrefs.setShow(true);
    await tick();

    // Shown but collapsed by default: header renders, rows do not.
    const header = ignoredHeader()!;
    expect(header).toBeTruthy();
    expect(header.getAttribute("aria-expanded")).toBe("false");
    expect(
      container.querySelector('[data-row-key="ignored:node_modules/"]'),
    ).toBeNull();

    await fireEvent.click(header);
    await tick();
    const row = container.querySelector<HTMLElement>(
      '[data-row-key="ignored:node_modules/"]',
    )!;
    expect(row).toBeTruthy();
    expect(row.dataset.kind).toBe("ignored");

    // Clicking an ignored row opens the file (no diff exists for it).
    const opened: unknown[] = [];
    const handler = (e: Event) => opened.push((e as CustomEvent).detail);
    document.addEventListener("files-open-path", handler);
    await fireEvent.click(row);
    await tick();
    document.removeEventListener("files-open-path", handler);
    expect(opened).toContainEqual({ repoId: "repo-ign", path: "node_modules/" });
  });

  it("an ignored-only tree still reads as clean", async () => {
    const { container } = render(StatusPanel, {
      props: {
        repoId: "repo-ign-only",
        root: "/repo-ign-only",
        repoName: "repo-ign-only",
        status: makeStatus([
          makeEntry("debug.log", { worktree: "ignored" }),
        ]),
        selected: [],
        onOpenDiff: vi.fn(),
      },
    });
    await tick();
    expect(container.textContent).toContain("No changes");
  });

  it("renders the T letter for typechanged rows", async () => {
    const { container } = render(StatusPanel, {
      props: {
        repoId: "repo-tc",
        root: "/repo-tc",
        repoName: "repo-tc",
        status: makeStatus([makeEntry("link.ts", { worktree: "typechanged" })]),
        selected: [],
        onOpenDiff: vi.fn(),
      },
    });
    await tick();
    const row = container.querySelector<HTMLElement>(
      '[data-row-key="changes:link.ts"]',
    )!;
    expect(row).toBeTruthy();
    expect(row.dataset.kind).toBe("typechanged");
    expect(row.querySelector(".kind")?.textContent?.trim()).toBe("T");
  });

  it("staged rows offer discard with staged-aware confirm copy", async () => {
    const { container } = render(StatusPanel, {
      props: {
        repoId: "repo-staged-discard",
        root: "/repo-staged-discard",
        repoName: "repo-staged-discard",
        status: makeStatus([
          makeEntry("staged.ts", {
            index: "modified",
            worktree: "unmodified",
          }),
        ]),
        selected: [],
        onOpenDiff: vi.fn(),
      },
    });
    await tick();

    const row = container.querySelector<HTMLElement>(
      '[data-row-key="staged:staged.ts"]',
    )!;
    const discardBtn = row.querySelector<HTMLButtonElement>(
      'button[aria-label="Discard changes to staged.ts"]',
    )!;
    expect(discardBtn).toBeTruthy();
    await fireEvent.click(discardBtn);
    await tick();

    expect(document.body.textContent).toContain(
      "Discard changes to staged.ts?",
    );
    expect(document.body.textContent).toContain("including staged changes");
  });

  it("untracked row menu offers Delete / Open File / Reveal and routes them", async () => {
    const { container } = render(StatusPanel, {
      props: {
        repoId: "repo-menu",
        root: "/repo-menu",
        repoName: "repo-menu",
        status: makeStatus([
          makeEntry("new.ts", { worktree: "untracked" }),
        ]),
        selected: [],
        onOpenDiff: vi.fn(),
      },
    });
    await tick();

    const kebab = container.querySelector<HTMLButtonElement>(
      'button[aria-label="More actions for new.ts"]',
    )!;
    expect(kebab).toBeTruthy();
    await fireEvent.click(kebab);
    await tick();

    const labels = contextMenu.entries.map((e) =>
      "separator" in e ? "" : e.label,
    );
    expect(labels).toContain("Delete file…");
    expect(labels).toContain("Open File");
    expect(labels).toContain("Reveal in Explorer");

    // Open File rides the existing files-open-path UI bus.
    const opened: unknown[] = [];
    const handler = (e: Event) => opened.push((e as CustomEvent).detail);
    document.addEventListener("files-open-path", handler);
    menuItem("open-file").run();
    document.removeEventListener("files-open-path", handler);
    expect(opened).toContainEqual({ repoId: "repo-menu", path: "new.ts" });

    // Reveal goes straight to the OS opener with the absolute path.
    menuItem("reveal").run();
    await waitFor(() =>
      expect(mocks.openerReveal).toHaveBeenCalledWith("/repo-menu/new.ts"),
    );

    // Delete opens the discard confirm with delete copy (the backend
    // discard deletes untracked files checkpoint-first).
    menuItem("delete").run();
    await tick();
    expect(document.body.textContent).toContain("Delete new.ts?");
    expect(document.body.textContent).toContain(
      "deleted from the working copy",
    );
  });

  it("flat mode by default preserves snapshot row order (no folders)", async () => {
    const { container } = render(StatusPanel, {
      props: {
        repoId: "repo-flat13",
        root: "/repo-flat13",
        repoName: "repo-flat13",
        status: makeStatus([
          makeEntry("zeta.ts"),
          makeEntry("alpha.ts"),
          makeEntry("src/mid.ts"),
        ]),
        selected: [],
        onOpenDiff: vi.fn(),
      },
    });
    await tick();

    expect(container.querySelector("[data-folder-path]")).toBeNull();
    const order = Array.from(
      container.querySelectorAll<HTMLElement>("[data-row-key]"),
    ).map((el) => el.dataset.rowKey);
    // Unsnapshot-sorted input order is the rendering (byte-identical flat).
    expect(order).toEqual([
      "changes:zeta.ts",
      "changes:alpha.ts",
      "changes:src/mid.ts",
    ]);
    // The dir ghost text is part of the flat rendering.
    expect(
      container
        .querySelector('[data-row-key="changes:src/mid.ts"]')
        ?.querySelector(".dir")?.textContent,
    ).toBe("src");
  });

  it("tree toggle renders nested folder rows; collapse persists and keyboard skips folders", async () => {
    const { container } = render(StatusPanel, {
      props: {
        repoId: "repo-tree13",
        root: "/repo-tree13",
        repoName: "repo-tree13",
        status: makeStatus([
          makeEntry("src/lib/b.ts"),
          makeEntry("src/lib/a.ts"),
          makeEntry("src/z.ts"),
          makeEntry("root.ts"),
        ]),
        selected: [],
        onOpenDiff: vi.fn(),
      },
    });
    await tick();
    expect(container.querySelector("[data-folder-path]")).toBeNull();

    const toggle = container.querySelector<HTMLButtonElement>(
      'button[aria-label="Toggle folder tree grouping"]',
    )!;
    expect(toggle).toBeTruthy();
    expect(toggle.getAttribute("aria-pressed")).toBe("false");
    await fireEvent.click(toggle);
    await tick();
    expect(toggle.getAttribute("aria-pressed")).toBe("true");

    // Folders first at every level, files alphabetical within a folder,
    // root files after the root folders.
    const order = Array.from(
      container.querySelectorAll<HTMLElement>(
        "[data-folder-path], [data-row-key]",
      ),
    ).map(
      (el) =>
        el.dataset.folderPath ?? `file:${el.dataset.rowKey}`,
    );
    expect(order).toEqual([
      "src",
      "src/lib",
      "file:changes:src/lib/a.ts",
      "file:changes:src/lib/b.ts",
      "file:changes:src/z.ts",
      "file:changes:root.ts",
    ]);

    // In tree mode the dir ghost text is gone (the folder rows say it).
    expect(
      container.querySelector('[data-row-key="changes:src/lib/a.ts"] .dir'),
    ).toBeNull();

    // Keyboard navigation moves file→file, skipping the folder rows: from
    // a.ts, ArrowDown lands on b.ts and then z.ts (no folder stops).
    const aRow = container.querySelector<HTMLElement>(
      '[data-row-key="changes:src/lib/a.ts"]',
    )!;
    aRow.focus();
    await fireEvent.keyDown(aRow, { key: "ArrowDown" });
    await tick();
    expect(document.activeElement?.getAttribute("data-row-key")).toBe(
      "changes:src/lib/b.ts",
    );
    const bRow = document.activeElement as HTMLElement;
    await fireEvent.keyDown(bRow, { key: "ArrowDown" });
    await tick();
    expect(document.activeElement?.getAttribute("data-row-key")).toBe(
      "changes:src/z.ts",
    );

    // Collapsing src hides its whole subtree; the folder row stays.
    const srcFolder = container.querySelector<HTMLButtonElement>(
      '[data-folder-path="src"]',
    )!;
    expect(srcFolder.getAttribute("aria-expanded")).toBe("true");
    await fireEvent.click(srcFolder);
    await tick();
    expect(srcFolder.getAttribute("aria-expanded")).toBe("false");
    expect(
      container.querySelector('[data-row-key="changes:src/lib/a.ts"]'),
    ).toBeNull();
    expect(
      container.querySelector('[data-row-key="changes:src/z.ts"]'),
    ).toBeNull();
    expect(
      container.querySelector('[data-row-key="changes:root.ts"]'),
    ).toBeTruthy();

    // The collapse persisted per repo+section+dir (debounced write).
    await waitFor(() => {
      const raw = localStorage.getItem(
        "mygitui.status.collapsed./repo-tree13",
      );
      expect(raw).toContain("folder::changes:src");
      expect(JSON.parse(raw!).data["folder::changes:src"]).toBe(true);
    });
  });

  it("windowing still lands the last row in tree mode (folder row counts as one row)", async () => {
    statusViewPrefs.setView("tree");
    const rafCallbacks: FrameRequestCallback[] = [];
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafCallbacks.push(cb);
      return rafCallbacks.length;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {});

    const entries = Array.from({ length: 200 }, (_, i) =>
      makeEntry(`src/file-${String(i).padStart(3, "0")}.ts`),
    );
    const { container } = render(StatusPanel, {
      props: {
        repoId: "repo-tree-win",
        root: "/repo-tree-win",
        repoName: "repo-tree-win",
        status: makeStatus(entries),
        selected: [],
        onOpenDiff: vi.fn(),
      },
    });
    await tick();

    const tree = container.querySelector<HTMLElement>(".tree")!;
    Object.defineProperty(tree, "clientHeight", {
      configurable: true,
      value: 240,
    });
    tree.scrollTop = 0;
    await fireEvent.scroll(tree);
    while (rafCallbacks.length > 0) rafCallbacks.shift()!(16);
    await tick();

    // The single src folder row heads the virtualized window.
    expect(container.querySelector('[data-folder-path="src"]')).toBeTruthy();
    const lastKey = "changes:src/file-199.ts";
    expect(container.querySelector(`[data-row-key="${lastKey}"]`)).toBeNull();

    const firstRow = container.querySelector<HTMLElement>(
      '[data-row-key="changes:src/file-000.ts"]',
    )!;
    await fireEvent.keyDown(firstRow, { key: "End" });
    await tick();

    // Section header (24) + folder row (24) + 199 file rows (24) + row (24) - viewport (240).
    expect(tree.scrollTop).toBe(24 + 1 * 24 + 199 * 24 + 24 - 240);

    const lastRow = container.querySelector<HTMLElement>(
      `[data-row-key="${lastKey}"]`,
    )!;
    expect(lastRow).toBeTruthy();
    while (rafCallbacks.length > 0) rafCallbacks.shift()!(16);
    expect(document.activeElement).toBe(lastRow);
  });

  it("filter tools: fuzzy mode, invalid regex error, and kind chips", async () => {
    const { container } = render(StatusPanel, {
      props: {
        repoId: "repo-filter14",
        root: "/repo-filter14",
        repoName: "repo-filter14",
        status: makeStatus([
          makeEntry("src/added.ts", { worktree: "added" }),
          makeEntry("src/modified.ts"),
          makeEntry("docs/gone.ts", { worktree: "deleted" }),
        ]),
        selected: [],
        onOpenDiff: vi.fn(),
      },
    });
    await tick();

    await fireEvent.click(
      container.querySelector<HTMLButtonElement>(
        'button[aria-label="Show filter"]',
      )!,
    );
    await tick();
    const input = container.querySelector<HTMLInputElement>(
      'input[aria-label="Filter changed files by path"]',
    )!;
    const modeSelect = container.querySelector<HTMLSelectElement>(
      'select[aria-label="Filter match mode"]',
    )!;
    expect(input).toBeTruthy();
    expect(modeSelect).toBeTruthy();

    // Fuzzy: "smd" is a subsequence of src/modified.ts only.
    await fireEvent.change(modeSelect, { target: { value: "fuzzy" } });
    await fireEvent.input(input, { target: { value: "smd" } });
    await tick();
    expect(
      container.querySelector('[data-row-key="changes:src/modified.ts"]'),
    ).toBeTruthy();
    expect(
      container.querySelector('[data-row-key="changes:src/added.ts"]'),
    ).toBeNull();

    // Regex: an invalid pattern shows the inline error, no crash, no rows.
    await fireEvent.change(modeSelect, { target: { value: "regex" } });
    await fireEvent.input(input, { target: { value: "(" } });
    await tick();
    expect(container.querySelector('[role="alert"]')?.textContent).toContain(
      "Invalid regex",
    );
    expect(container.querySelector("[data-row-key]")).toBeNull();

    // Valid regex + kind chips compose: substring "src/" + Added chip
    // keeps only the added file.
    await fireEvent.change(modeSelect, { target: { value: "substring" } });
    await fireEvent.input(input, { target: { value: "src/" } });
    await tick();
    const addedChip = container.querySelector<HTMLButtonElement>(
      'button[aria-label="Filter by Added changes"]',
    )!;
    await fireEvent.click(addedChip);
    await tick();
    expect(addedChip.getAttribute("aria-pressed")).toBe("true");
    expect(
      container.querySelector('[data-row-key="changes:src/added.ts"]'),
    ).toBeTruthy();
    expect(
      container.querySelector('[data-row-key="changes:src/modified.ts"]'),
    ).toBeNull();

    // Chips toggle back off (session state; the filter box stays open).
    await fireEvent.click(addedChip);
    await tick();
    expect(
      container.querySelector('[data-row-key="changes:src/modified.ts"]'),
    ).toBeTruthy();
  });
});
