import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { resetTransport, setTransport } from "$lib/ipc/client";
import type { ConflictFile } from "$lib/ipc/types";

const toastMock = vi.hoisted(() => vi.fn());

vi.mock("$lib/toast", () => ({ toast: toastMock }));

import ConflictEditor from "./ConflictEditor.svelte";

const conflictedFile: ConflictFile = {
  path: "app.txt",
  has_base: true,
  has_ours: true,
  has_theirs: true,
  source: "merge",
};

const conflictBytes = [
  ...new TextEncoder().encode(
    "before\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> feature\nafter\n",
  ),
];

let readPaths: string[] = [];

function installTransport(): void {
  readPaths = [];
  setTransport(async (command, args) => {
    switch (command) {
      case "repo_read_file": {
        readPaths.push(String((args as { path?: unknown })?.path ?? ""));
        return conflictBytes;
      }
      case "repo_conflict_resolve":
        return undefined;
      default:
        return undefined;
    }
  });
}

beforeEach(() => {
  toastMock.mockClear();
  installTransport();
});

afterEach(() => {
  cleanup();
  resetTransport();
});

describe("ConflictEditor initial mount", () => {
  it("loads the first file immediately and has no unsaved badge until a choice", async () => {
    render(ConflictEditor, {
      repoId: "r1",
      files: [conflictedFile],
      onResolved: vi.fn(),
      onClose: vi.fn(),
    });
    await tick();

    await waitFor(() => {
      const progress = document.querySelector(".progress")?.textContent?.replace(/\s+/g, " ");
      expect(progress).toContain("0/1 conflicts in app.txt");
      expect(progress).not.toContain("0/0");
    });
    expect(screen.getByRole("button", { name: "Choose ours for conflict 1" })).toBeTruthy();
    expect(screen.queryByText("unsaved")).toBeNull();
    expect(readPaths).toEqual(["app.txt"]);

    await fireEvent.click(screen.getByRole("button", { name: "Choose ours for conflict 1" }));
    await tick();
    expect(screen.getByText("unsaved")).toBeTruthy();
  });
});
