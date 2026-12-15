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

  it("decodes the daemon {contentB64} envelope and shows the conflict (QA2-#9)", async () => {
    const contentB64 = btoa(String.fromCharCode(...conflictBytes));
    setTransport(async (command) => {
      if (command === "repo_read_file") return { contentB64 };
      return undefined;
    });

    render(ConflictEditor, {
      repoId: "r1",
      files: [conflictedFile],
      onResolved: vi.fn(),
      onClose: vi.fn(),
    });

    await waitFor(() => {
      const progress = document.querySelector(".progress")?.textContent?.replace(/\s+/g, " ");
      expect(progress).toContain("0/1 conflicts in app.txt");
    });
  });

  it("treats an empty load as a load error and never writes it back (QA2-#9)", async () => {
    const commands: string[] = [];
    setTransport(async (command) => {
      commands.push(command);
      if (command === "repo_read_file") return [];
      return undefined;
    });

    render(ConflictEditor, {
      repoId: "r1",
      files: [conflictedFile],
      onResolved: vi.fn(),
      onClose: vi.fn(),
    });

    await waitFor(() => {
      expect(document.body.textContent).toContain("Could not load app.txt");
      expect(document.body.textContent).toContain("File loaded empty");
    });
    // No Mark-resolved path to the destructive empty write-back.
    expect(screen.queryByRole("button", { name: /Mark resolved/ })).toBeNull();
    expect(commands).not.toContain("repo_conflict_resolve");
  });

  it("dispatches rebase_abort (not merge_abort) for a rebase-sourced editor (QA2-#10)", async () => {
    const commands: string[] = [];
    setTransport(async (command) => {
      commands.push(command);
      if (command === "repo_read_file") return conflictBytes;
      return undefined;
    });

    render(ConflictEditor, {
      repoId: "r1",
      files: [{ ...conflictedFile, source: "rebase" }],
      onResolved: vi.fn(),
      onClose: vi.fn(),
    });

    await fireEvent.click(screen.getByRole("button", { name: "Abort rebase" }));
    await fireEvent.click(screen.getByRole("button", { name: "Confirm abort?" }));

    await waitFor(() => {
      expect(commands).toContain("rebase_abort");
    });
    expect(commands).not.toContain("merge_abort");
  });
});
