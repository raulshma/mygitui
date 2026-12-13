/**
 * ExportDestinationDialog: settles the pending store request with the
 * picked Host path (single-segment file name only), or null on cancel.
 * The Host listing rides a mocked `hostListDir`.
 */
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const hostListDirMock = vi.hoisted(() => vi.fn());

vi.mock("$lib/ipc/hosts", () => ({
  hostListDir: hostListDirMock,
  protocolRequest: vi.fn(async () => null),
  hostSessions: vi.fn(async () => ({ sessions: [], checkouts: [], host_id: "h" })),
}));

import ExportDestinationDialog from "./ExportDestinationDialog.svelte";
import { exportDestination } from "$lib/stores/exportDestination.svelte";

const REQUEST = {
  hostId: "host_a",
  label: "minipc",
  suggestedPath: "/home/u/archive.zip",
  title: "Export archive",
};

beforeEach(() => {
  exportDestination.settle(null);
  hostListDirMock.mockReset();
  hostListDirMock.mockImplementation(async (_hostId: string, path: string) => {
    if (path === "/home/u") {
      return {
        path,
        entries: [
          { path: "/home/u/projects", isDir: true },
          { path: "/home/u/notes.txt", isDir: false },
        ],
      };
    }
    if (path === "/home/u/projects") {
      return { path, entries: [{ path: "/home/u/projects/web", isDir: true }] };
    }
    throw new Error(`stat ${path}: No such file or directory`);
  });
});

afterEach(() => {
  cleanup();
  exportDestination.settle(null);
});

describe("ExportDestinationDialog", () => {
  it("resolves with the picked destination path", async () => {
    const pending = exportDestination.pick(REQUEST);
    render(ExportDestinationDialog);
    await tick();

    await waitFor(() => expect(screen.getByText("projects")).toBeTruthy());
    expect(screen.getByText(/Export archive on minipc/)).toBeTruthy();

    await fireEvent.click(screen.getByText("projects"));
    await waitFor(() =>
      expect(hostListDirMock).toHaveBeenCalledWith("host_a", "/home/u/projects"),
    );
    await waitFor(() =>
      expect(screen.getByText("/home/u/projects/archive.zip")).toBeTruthy(),
    );

    await fireEvent.click(screen.getByRole("button", { name: "Use this folder" }));
    await expect(pending).resolves.toBe("/home/u/projects/archive.zip");
    expect(exportDestination.request).toBeNull();
  });

  it("rejects multi-segment suffixes (plain file name only)", async () => {
    const pending = exportDestination.pick(REQUEST);
    render(ExportDestinationDialog);
    await tick();
    await waitFor(() => expect(screen.getByText("projects")).toBeTruthy());

    const suffixInput = screen.getByLabelText("Relative folder path");
    await fireEvent.input(suffixInput, { target: { value: "sub/archive.zip" } });

    const useButton = await screen.findByRole("button", {
      name: "Use this folder",
    });
    await waitFor(() =>
      expect((useButton as HTMLButtonElement).disabled).toBe(true),
    );
    expect(screen.getByText(/plain file name/)).toBeTruthy();

    exportDestination.settle(null);
    await expect(pending).resolves.toBeNull();
  });

  it("folder mode accepts multi-segment suffixes (worktree destinations)", async () => {
    const pending = exportDestination.pick({
      hostId: "host_a",
      label: "minipc",
      suggestedPath: "/home/u/feature-wt",
      title: "Worktree folder",
      suffixMode: "folder-path",
    });
    render(ExportDestinationDialog);
    await tick();
    await waitFor(() => expect(screen.getByText("projects")).toBeTruthy());
    expect(screen.getByText(/Worktree folder on minipc/)).toBeTruthy();

    const suffixInput = screen.getByLabelText("Relative folder path");
    await fireEvent.input(suffixInput, { target: { value: "deep/feature" } });

    await waitFor(() =>
      expect(screen.getByText("/home/u/deep/feature")).toBeTruthy(),
    );
    expect(screen.queryByText(/plain file name/)).toBeNull();

    await fireEvent.click(screen.getByRole("button", { name: "Use this folder" }));
    await expect(pending).resolves.toBe("/home/u/deep/feature");
    expect(exportDestination.request).toBeNull();
  });

  it("existing-folder mode opens inside the suggested folder and resolves it as-is", async () => {
    const pending = exportDestination.pick({
      hostId: "host_a",
      label: "minipc",
      suggestedPath: "/home/u/projects",
      title: "Choose destination folder",
      suffixMode: "existing-folder",
    });
    render(ExportDestinationDialog);
    await tick();

    // Opens inside /home/u/projects (not its parent) and shows no
    // suffix row — the picked directory itself is the destination.
    await waitFor(() => expect(screen.getByText("web")).toBeTruthy());
    expect(hostListDirMock).toHaveBeenCalledWith("host_a", "/home/u/projects");
    expect(screen.queryByLabelText("Relative folder path")).toBeNull();
    expect(screen.getByText("/home/u/projects")).toBeTruthy();

    await fireEvent.click(screen.getByRole("button", { name: "Use this folder" }));
    await expect(pending).resolves.toBe("/home/u/projects");
    expect(exportDestination.request).toBeNull();
  });

  it("cancel resolves null", async () => {
    const pending = exportDestination.pick(REQUEST);
    render(ExportDestinationDialog);
    await tick();
    await waitFor(() => expect(screen.getByText("projects")).toBeTruthy());

    await fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    await expect(pending).resolves.toBeNull();
    expect(exportDestination.request).toBeNull();
  });
});
