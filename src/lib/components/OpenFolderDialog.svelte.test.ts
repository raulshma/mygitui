/**
 * Browser-bundle folder picker: the dialog browses the serving
 * Host's filesystem through the mocked `servingHostListDir` seam
 * (`host.listDir` over the browser MGP connection) and resolves the
 * picked existing folder to `onOpen` — the path `openFromDisk` then
 * hands to `openRepoTab`. Covers both entry styles the embedded
 * HostPathPicker offers: clicking a listed directory, and typing a
 * path + Go.
 */
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const listDirMock = vi.hoisted(() => vi.fn());

vi.mock("$lib/ipc/hosts", () => ({ servingHostListDir: listDirMock }));

import OpenFolderDialog from "./OpenFolderDialog.svelte";

function listing(path: string): { path: string; entries: Array<{ path: string; isDir: boolean }> } {
  if (path === "/") {
    return {
      path: "/",
      entries: [
        { path: "/repo-a", isDir: true },
        { path: "/file.txt", isDir: false },
      ],
    };
  }
  return { path, entries: [] };
}

describe("OpenFolderDialog", () => {
  beforeEach(() => {
    listDirMock.mockReset();
    listDirMock.mockImplementation(async (path: string) => listing(path));
  });

  afterEach(() => cleanup());

  it("opens the picked Host folder (directory click)", async () => {
    const onOpen = vi.fn();
    render(OpenFolderDialog, { props: { open: true, onOpen } });

    const repoButton = await screen.findByRole("button", { name: /repo-a/ });
    await fireEvent.click(repoButton);

    const use = await screen.findByRole("button", { name: "Use this folder" });
    await waitFor(() =>
      expect((use as HTMLButtonElement).disabled).toBe(false),
    );
    await fireEvent.click(use);

    expect(onOpen).toHaveBeenCalledWith("/repo-a");
    expect(listDirMock).toHaveBeenCalledWith("/");
    expect(listDirMock).toHaveBeenCalledWith("/repo-a");
  });

  it("opens a typed Host path (path input + Go)", async () => {
    const onOpen = vi.fn();
    render(OpenFolderDialog, { props: { open: true, onOpen } });

    const input = await screen.findByLabelText(/Folder path on Host/);
    await fireEvent.input(input, { target: { value: "/repo-a" } });
    await fireEvent.click(screen.getByRole("button", { name: "Go" }));

    const use = await screen.findByRole("button", { name: "Use this folder" });
    await waitFor(() =>
      expect((use as HTMLButtonElement).disabled).toBe(false),
    );
    await fireEvent.click(use);

    expect(onOpen).toHaveBeenCalledWith("/repo-a");
  });
});
