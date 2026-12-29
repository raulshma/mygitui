/**
 * CloneOnTargetDialog (ADR 0009 Phase 3): the clone call carries the
 * cache-sourced URL + relayed env files, success refreshes the Host
 * cache and switches the tab, cancel rides `host.cloneCancel` by run
 * id, and a cancelled clone surfaces as info (never error text).
 *
 * IPC seams: `$lib/ipc/hosts` is mocked (deferred clone), the tab
 * store/toast are mocked, and `repo_status`/`repo_read_file` ride the
 * client transport seam (same pattern as CloneDialog's suite).
 */
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { resetTransport, setTransport } from "$lib/ipc/client";

const switchTabHostMock = vi.hoisted(() => vi.fn(async () => undefined));
const toastMock = vi.hoisted(() => vi.fn());
const hostCloneCheckoutMock = vi.hoisted(() => vi.fn());
const hostCloneCancelMock = vi.hoisted(() => vi.fn(async () => true));

vi.mock("$lib/stores/tabs.svelte", () => ({
  switchTabHost: switchTabHostMock,
  tabStore: { tabs: [{ id: "tab-1" }] },
}));
vi.mock("$lib/toast", () => ({ toast: toastMock }));
vi.mock("$lib/ipc/hosts", async (importOriginal) => {
  const actual = await importOriginal<typeof import("$lib/ipc/hosts")>();
  return {
    ...actual,
    hostCloneCheckout: hostCloneCheckoutMock,
    hostCloneCancel: hostCloneCancelMock,
    protocolRequest: vi.fn(async () => ({ contentB64: "" })),
  };
});

import CloneOnTargetDialog from "./CloneOnTargetDialog.svelte";

const SOURCE = {
  id: "tab-1",
  root: "/home/u/jellyplay",
  hostId: null,
  checkoutId: null,
  sessionId: null,
  checkoutPath: "/home/u/jellyplay",
  repositoryKey: "github.com/acme/jellyplay",
};

let settleClone: {
  resolve: (value: unknown) => void;
  reject: (err: unknown) => void;
} | null = null;

function installTransport(): void {
  setTransport(async (command) => {
    if (command === "repo_status") {
      return {
        entries: [
          { path: ".env", old_path: null, index: "ignored", worktree: "ignored" },
          { path: "debug.log", old_path: null, index: "ignored", worktree: "ignored" },
        ],
      };
    }
    if (command === "repo_read_file") {
      return new TextEncoder().encode("SECRET=1\n").buffer;
    }
    return undefined;
  });
}

function renderDialog(): void {
  render(CloneOnTargetDialog, {
    open: true,
    source: SOURCE,
    sourceName: "acme/jellyplay",
    sourceUrl: "git@github.com:acme/jellyplay.git",
    targetHostId: "host_b",
    targetLabel: "laptop",
    suggestedDestination: "/home/u/jellyplay",
    repositoryKey: "github.com/acme/jellyplay",
  });
}

beforeEach(() => {
  switchTabHostMock.mockClear();
  toastMock.mockClear();
  hostCloneCancelMock.mockClear();
  hostCloneCheckoutMock.mockReset();
  hostCloneCheckoutMock.mockImplementation(
    () =>
      new Promise((resolve, reject) => {
        settleClone = { resolve, reject };
      }),
  );
  settleClone = null;
  installTransport();
});

afterEach(() => {
  cleanup();
  resetTransport();
});

describe("CloneOnTargetDialog", () => {
  it("clones with the relayed env file, refreshes cache and switches the tab", async () => {
    renderDialog();
    await tick();

    // Detection lists only the env candidate (debug.log filtered out).
    await waitFor(() => expect(screen.getByText(".env")).toBeTruthy());
    expect(screen.queryByText("debug.log")).toBeNull();

    await fireEvent.click(screen.getByRole("button", { name: "Add to laptop" }));

    await waitFor(() => expect(hostCloneCheckoutMock).toHaveBeenCalledTimes(1));
    const args = hostCloneCheckoutMock.mock.calls[0]!;
    expect(args[0]).toBe("host_b");
    expect(args[1].url).toBe("git@github.com:acme/jellyplay.git");
    expect(args[1].destination).toBe("/home/u/jellyplay");
    expect(args[1].repositoryKey).toBe("github.com/acme/jellyplay");
    expect(typeof args[1].runId).toBe("string");
    expect(args[1].files).toHaveLength(1);
    expect(args[1].files[0].path).toBe(".env");
    expect(atob(args[1].files[0].contentB64)).toBe("SECRET=1\n");

    settleClone?.resolve({
      path: "/home/u/jellyplay",
      adopted: false,
      checkout: { checkout_id: "co-b" },
      relayed: [".env"],
      relaySkipped: [],
    });

    await waitFor(() => expect(switchTabHostMock).toHaveBeenCalledTimes(1));
    expect(switchTabHostMock).toHaveBeenCalledWith("tab-1", {
      hostId: "host_b",
      deviceId: null,
      path: "/home/u/jellyplay",
    });
    await waitFor(() =>
      expect(toastMock).toHaveBeenCalledWith(
        expect.stringContaining("Cloned to laptop"),
        { kind: "success" },
      ),
    );
  });

  it("cancel calls hostCloneCancel with the active run id; cancelled rejection toasts info", async () => {
    renderDialog();
    await tick();
    await waitFor(() => expect(screen.getByText(".env")).toBeTruthy());

    await fireEvent.click(screen.getByRole("button", { name: "Add to laptop" }));
    await waitFor(() => expect(hostCloneCheckoutMock).toHaveBeenCalledTimes(1));
    const runId = hostCloneCheckoutMock.mock.calls[0]![1].runId as string;

    await fireEvent.click(screen.getByRole("button", { name: "Cancel clone" }));
    await waitFor(() => expect(hostCloneCancelMock).toHaveBeenCalledTimes(1));
    expect(hostCloneCancelMock).toHaveBeenCalledWith("host_b", runId);

    settleClone?.reject(new Error("cancelled"));
    await waitFor(() =>
      expect(toastMock).toHaveBeenCalledWith("Clone cancelled", { kind: "info" }),
    );
    expect(toastMock).not.toHaveBeenCalledWith(
      expect.stringContaining("Clone failed"),
      expect.anything(),
    );
    expect(switchTabHostMock).not.toHaveBeenCalled();
  });

  it("passes a pasted checkout path unchanged for identity verification", async () => {
    renderDialog();
    await fireEvent.input(await screen.findByLabelText("Destination on laptop"), {
      target: { value: " /srv/custom checkout " },
    });
    await fireEvent.click(screen.getByRole("button", { name: "Add to laptop" }));
    await waitFor(() => expect(hostCloneCheckoutMock).toHaveBeenCalledWith(
      "host_b", expect.objectContaining({
        destination: "/srv/custom checkout",
        repositoryKey: SOURCE.repositoryKey,
      }),
    ));
    settleClone?.reject(new Error("different repository"));
    expect(await screen.findByRole("alert")).toBeTruthy();
    expect(switchTabHostMock).not.toHaveBeenCalled();
  });

  it("adopted replies are reported as adopted, not cloned", async () => {
    renderDialog();
    await tick();
    await waitFor(() => expect(screen.getByText(".env")).toBeTruthy());

    await fireEvent.click(screen.getByRole("button", { name: "Add to laptop" }));
    await waitFor(() => expect(hostCloneCheckoutMock).toHaveBeenCalledTimes(1));
    settleClone?.resolve({
      path: "/home/u/jellyplay",
      adopted: true,
      checkout: { checkout_id: "co-b" },
      relayed: [],
      relaySkipped: [".env"],
    });

    await waitFor(() =>
      expect(toastMock).toHaveBeenCalledWith(
        expect.stringContaining("Already on laptop"),
        { kind: "success" },
      ),
    );
  });

  it("device targets clone via device_clone_checkout and switch onto the Device", async () => {
    const cloneArgs: Record<string, unknown>[] = [];
    setTransport(async (command, args) => {
      if (command === "device_clone_checkout") {
        cloneArgs.push(args ?? {});
        return {
          path: "/srv/jellyplay",
          adopted: false,
          relayed: [".env"],
          relaySkipped: [],
          relayError: null,
        };
      }
      if (command === "repo_status") {
        return {
          entries: [
            { path: ".env", old_path: null, index: "ignored", worktree: "ignored" },
          ],
        };
      }
      if (command === "repo_read_file") {
        return new TextEncoder().encode("SECRET=1\n").buffer;
      }
      return undefined;
    });

    render(CloneOnTargetDialog, {
      open: true,
      source: SOURCE,
      sourceName: "acme/jellyplay",
      sourceUrl: "git@github.com:acme/jellyplay.git",
      targetDeviceId: "dev-1",
      targetLabel: "oldserver",
      suggestedDestination: "/srv/jellyplay",
      repositoryKey: "github.com/acme/jellyplay",
    });
    await tick();
    await waitFor(() => expect(screen.getByText(".env")).toBeTruthy());

    await fireEvent.click(screen.getByRole("button", { name: "Add to oldserver" }));

    await waitFor(() => expect(cloneArgs.length).toBe(1));
    const args = cloneArgs[0]!;
    expect(args.device_id).toBe("dev-1");
    expect(args.url).toBe("git@github.com:acme/jellyplay.git");
    expect(args.destination).toBe("/srv/jellyplay");
    expect(args.repository_key).toBe("github.com/acme/jellyplay");
    expect(args.files).toEqual([
      expect.objectContaining({ path: ".env" }),
    ]);
    // The daemon lane stays untouched in Device mode.
    expect(hostCloneCheckoutMock).not.toHaveBeenCalled();

    await waitFor(() =>
      expect(switchTabHostMock).toHaveBeenCalledWith("tab-1", {
        hostId: null,
        deviceId: "dev-1",
        path: "/srv/jellyplay",
      }),
    );
    await waitFor(() =>
      expect(toastMock).toHaveBeenCalledWith(
        expect.stringContaining("Cloned to oldserver"),
        { kind: "success" },
      ),
    );
  });
});
