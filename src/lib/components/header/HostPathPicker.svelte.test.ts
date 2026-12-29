/**
 * HostPathPicker: starts at the start path's parent, navigates
 * directories over `hostListDir`, walks up past missing levels, and
 * resolves the picked directory + leaf into the clone destination.
 */
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const hostListDirMock = vi.hoisted(() => vi.fn());
const hostCreateDirMock = vi.hoisted(() => vi.fn());

vi.mock("$lib/ipc/hosts", () => ({
  hostListDir: hostListDirMock,
  hostCreateDir: hostCreateDirMock,
  protocolRequest: vi.fn(async () => null),
  hostSessions: vi.fn(async () => ({ sessions: [], checkouts: [], host_id: "h" })),
}));

import HostPathPicker from "./HostPathPicker.svelte";

const LISTINGS: Record<string, Array<{ path: string; isDir: boolean }>> = {
  "/home/u": [
    { path: "/home/u/jellyplay", isDir: true },
    { path: "/home/u/projects", isDir: true },
    { path: "/home/u/notes.txt", isDir: false },
  ],
  "/home/u/projects": [{ path: "/home/u/projects/web", isDir: true }],
  "/home/u/new-work": [{ path: "/home/u/new-work/inner", isDir: true }],
  "/": [{ path: "/home", isDir: true }],
};

function installListings(): void {
  hostCreateDirMock.mockReset();
  hostCreateDirMock.mockImplementation(
    async (_hostId: string, path: string) => ({ path }),
  );
  hostListDirMock.mockReset();
  hostListDirMock.mockImplementation(async (_hostId: string, path: string) => {
    const entries = LISTINGS[path];
    if (!entries) throw new Error(`stat ${path}: No such file or directory`);
    return { path, entries };
  });
}

beforeEach(() => {
  installListings();
});

afterEach(() => {
  cleanup();
});

function renderPicker(onPick = vi.fn(), startPath = "/home/u/jellyplay") {
  render(HostPathPicker, {
    hostId: "host_b",
    targetLabel: "laptop",
    startPath,
    leafName: "jellyplay",
    onPick,
    onCancel: vi.fn(),
  });
  return onPick;
}

describe("HostPathPicker", () => {
  it("starts at the parent of the start path and lists its folders", async () => {
    renderPicker();
    await tick();

    await waitFor(() => expect(screen.getByText("projects")).toBeTruthy());
    expect(hostListDirMock).toHaveBeenCalledWith("host_b", "/home/u");
    // Parent is the start folder itself; leaf already present → used as-is.
    expect((screen.getByLabelText("Folder path on laptop") as HTMLInputElement).value).toBe(
      "/home/u",
    );
    expect(screen.getByText("/home/u/jellyplay")).toBeTruthy();
  });

  it("navigates into a folder and picks the joined destination", async () => {
    const onPick = renderPicker();
    await tick();
    await waitFor(() => expect(screen.getByText("projects")).toBeTruthy());

    await fireEvent.click(screen.getByText("projects"));
    await waitFor(() => expect(screen.getByText("web")).toBeTruthy());
    expect(hostListDirMock).toHaveBeenCalledWith("host_b", "/home/u/projects");
    await waitFor(() =>
      expect(screen.getByText("/home/u/projects/jellyplay")).toBeTruthy(),
    );

    await fireEvent.click(screen.getByRole("button", { name: "Use this folder" }));
    expect(onPick).toHaveBeenCalledWith("/home/u/projects/jellyplay");
  });

  it.each([true, false])("uses the exact checkout root for .git (directory=%s)", async (isDir) => {
    const onPick = vi.fn();
    render(HostPathPicker, {
      hostId: "host_b", targetLabel: "laptop", startPath: "/home/u/jellyplay",
      leafName: "jellyplay", detectCheckout: true, onPick, onCancel: vi.fn(),
    });
    const projects = await screen.findByText("projects");
    hostListDirMock.mockResolvedValueOnce({
      path: "/home/u/projects", entries: [{ path: "/home/u/projects/.git", isDir }],
    });
    await fireEvent.click(projects);
    await screen.findByText(/Git checkout found/);
    await fireEvent.click(screen.getByRole("button", { name: "Use this folder" }));
    expect(onPick).toHaveBeenCalledWith("/home/u/projects");
  });

  it("multi-segment suffix resolves under the picked folder", async () => {
    const onPick = renderPicker();
    await tick();
    await waitFor(() => expect(screen.getByText("projects")).toBeTruthy());

    await fireEvent.click(screen.getByText("projects"));
    await waitFor(() => expect(screen.getByText("web")).toBeTruthy());

    const suffixInput = screen.getByLabelText("Relative folder path");
    await fireEvent.input(suffixInput, {
      target: { value: "new/nested/jellyplay" },
    });
    await waitFor(() =>
      expect(
        screen.getByText("/home/u/projects/new/nested/jellyplay"),
      ).toBeTruthy(),
    );

    await fireEvent.click(screen.getByRole("button", { name: "Use this folder" }));
    expect(onPick).toHaveBeenCalledWith(
      "/home/u/projects/new/nested/jellyplay",
    );
  });

  it("invalid suffix disables picking with an explanation", async () => {
    const onPick = renderPicker();
    await tick();
    await waitFor(() => expect(screen.getByText("projects")).toBeTruthy());

    const suffixInput = screen.getByLabelText("Relative folder path");
    await fireEvent.input(suffixInput, { target: { value: "../escape" } });

    const useButton = await screen.findByRole("button", {
      name: "Use this folder",
    });
    await waitFor(() =>
      expect((useButton as HTMLButtonElement).disabled).toBe(true),
    );
    expect(screen.getByText(/without/)).toBeTruthy();
    await fireEvent.click(useButton);
    expect(onPick).not.toHaveBeenCalled();
  });

  it("walks up past missing start levels to a listable ancestor", async () => {
    renderPicker(vi.fn(), "/missing/deep/jellyplay");
    await tick();

    await waitFor(() =>
      expect(
        (screen.getByLabelText("Folder path on laptop") as HTMLInputElement).value,
      ).toBe("/"),
    );
    expect(screen.getByText("home")).toBeTruthy();
  });

  it("typed-path Go surfaces daemon errors at the root", async () => {
    renderPicker();
    await tick();
    await waitFor(() => expect(screen.getByText("projects")).toBeTruthy());

    const input = screen.getByLabelText("Folder path on laptop");
    await fireEvent.input(input, { target: { value: "/nope" } });
    await fireEvent.click(screen.getByRole("button", { name: "Go" }));

    // /nope fails, walks up to / which lists fine (no dead end, no alert).
    await waitFor(() =>
      expect((input as HTMLInputElement).value).toBe("/"),
    );
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("existing-folder mode opens inside the start folder and resolves it without a suffix row", async () => {
    const onPick = vi.fn();
    render(HostPathPicker, {
      hostId: "host_b",
      targetLabel: "laptop",
      startPath: "/home/u/projects",
      leafName: "projects",
      suffixMode: "existing-folder",
      onPick,
      onCancel: vi.fn(),
    });
    await tick();

    // Opens INSIDE the start folder (not its parent) and offers no
    // suffix: the picked directory itself is the destination.
    await waitFor(() => expect(screen.getByText("web")).toBeTruthy());
    expect(hostListDirMock).toHaveBeenCalledWith("host_b", "/home/u/projects");
    expect(screen.queryByLabelText("Relative folder path")).toBeNull();
    await waitFor(() => expect(screen.getByText("/home/u/projects")).toBeTruthy());

    await fireEvent.click(screen.getByRole("button", { name: "Use this folder" }));
    expect(onPick).toHaveBeenCalledWith("/home/u/projects");
  });

  it("creates a new folder on the Host and navigates into it", async () => {
    const onPick = renderPicker();
    await tick();
    await waitFor(() => expect(screen.getByText("projects")).toBeTruthy());

    const nameInput = screen.getByLabelText("New folder name");
    await fireEvent.input(nameInput, { target: { value: "new-work" } });
    await fireEvent.click(screen.getByRole("button", { name: "Create folder" }));

    await waitFor(() =>
      expect(hostCreateDirMock).toHaveBeenCalledWith(
        "host_b",
        "/home/u/new-work",
      ),
    );
    // Navigated into the created folder: its listing shows and the
    // destination preview resolves under it.
    await waitFor(() => expect(screen.getByText("inner")).toBeTruthy());
    await waitFor(() =>
      expect(screen.getByText("/home/u/new-work/jellyplay")).toBeTruthy(),
    );

    await fireEvent.click(screen.getByRole("button", { name: "Use this folder" }));
    expect(onPick).toHaveBeenCalledWith("/home/u/new-work/jellyplay");
  });

  it("rejects multi-segment new-folder names without calling the daemon", async () => {
    renderPicker();
    await tick();
    await waitFor(() => expect(screen.getByText("projects")).toBeTruthy());

    const nameInput = screen.getByLabelText("New folder name");
    await fireEvent.input(nameInput, { target: { value: "a/b" } });

    const createButton = await screen.findByRole("button", {
      name: "Create folder",
    });
    await waitFor(() =>
      expect((createButton as HTMLButtonElement).disabled).toBe(true),
    );
    expect(screen.getByText(/plain folder name/)).toBeTruthy();
    expect(hostCreateDirMock).not.toHaveBeenCalled();
  });

  it("custom listDir override replaces the Host listing and hides folder creation", async () => {
    const onPick = vi.fn();
    const customListDir = vi.fn(async (path: string) => ({
      path,
      entries:
        path === "/srv"
          ? [{ path: "/srv/code", isDir: true }]
          : [{ path: "/srv/code/app", isDir: true }],
    }));
    render(HostPathPicker, {
      targetLabel: "oldserver",
      startPath: "/srv/code",
      leafName: "code",
      listDir: customListDir,
      onPick,
      onCancel: vi.fn(),
    });
    await tick();

    // Parent of the start path listed via the override (no hostId →
    // the daemon ops are never touched), and no "New folder" row.
    await waitFor(() => expect(screen.getByText("code")).toBeTruthy());
    expect(customListDir).toHaveBeenCalledWith("/srv");
    expect(hostListDirMock).not.toHaveBeenCalled();
    expect(screen.queryByLabelText("New folder name")).toBeNull();

    await fireEvent.click(screen.getByText("code"));
    await waitFor(() => expect(screen.getByText("/srv/code")).toBeTruthy());
    await fireEvent.click(screen.getByRole("button", { name: "Use this folder" }));
    expect(onPick).toHaveBeenCalledWith("/srv/code");
  });
});
