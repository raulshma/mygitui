/**
 * CloneDialog cancel flow: while a clone is in flight the dialog offers a
 * distinct "Cancel clone" button next to "Hide" (background semantics
 * unchanged). Clicking it must call `clone_cancel` with the run id minted
 * for that clone — on both lanes (the blobless CLI lane now takes the
 * same run id, so its progress events match the dialog's run-id filter
 * and it is cancellable too) — and the backend's bare `"cancelled"`
 * rejection must surface as an info "Clone cancelled" toast, never
 * "Clone failed: cancelled".
 *
 * IPC runs through the real client over the injected transport seam
 * (same pattern as DeviceBrowser's suite): the transport records every
 * command, holds the clone promise deferred, and answers `clone_cancel`
 * with `true`. The tab store and toast are mocked.
 */
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { resetTransport, setTransport } from "$lib/ipc/client";

const openTabMock = vi.hoisted(() => vi.fn(async () => undefined));
const toastMock = vi.hoisted(() => vi.fn());

vi.mock("$lib/stores/tabs.svelte", () => ({ openTab: openTabMock }));
vi.mock("$lib/toast", () => ({ toast: toastMock }));

import CloneDialog from "./CloneDialog.svelte";

interface RecordedCall {
  command: string;
  args: Record<string, unknown>;
}

let calls: RecordedCall[] = [];
let settleClone: {
  resolve: (path: string) => void;
  reject: (err: unknown) => void;
} | null = null;

/** Transport fake: clone commands stay in flight until the test settles them. */
function installTransport(): void {
  calls = [];
  settleClone = null;
  setTransport(async (command, args) => {
    calls.push({ command, args: args ?? {} });
    if (command === "repo_clone" || command === "clone_blobless") {
      return new Promise<string>((resolve, reject) => {
        settleClone = { resolve, reject };
      });
    }
    if (command === "clone_cancel") return true;
    return undefined;
  });
}

function findCall(command: string): RecordedCall | undefined {
  return calls.find((c) => c.command === command);
}

async function fillAndSubmit(): Promise<void> {
  render(CloneDialog, { open: true });
  await tick();
  const urlInput = await screen.findByPlaceholderText(
    "https://github.com/user/repo.git",
  );
  await fireEvent.input(urlInput, { target: { value: "https://host/x.git" } });
  const destInput = screen.getByPlaceholderText(
    "e.g. C:\\Users\\you\\Projects\\repo",
  );
  await fireEvent.input(destInput, { target: { value: "C:/repos/cloned" } });
  await fireEvent.click(screen.getByRole("button", { name: "Clone" }));
}

beforeEach(() => {
  openTabMock.mockClear();
  toastMock.mockClear();
  installTransport();
});

afterEach(() => {
  cleanup();
  resetTransport();
});

describe("CloneDialog cancel flow", () => {
  it("Cancel clone calls clone_cancel with the active run id; the cancelled rejection toasts info, not error", async () => {
    await fillAndSubmit();

    // In flight: the deferred repo_clone is the only clone call, carrying
    // a minted run id; Hide and the distinct Cancel clone both show.
    await waitFor(() => expect(findCall("repo_clone")).toBeTruthy());
    const runId = findCall("repo_clone")?.args.run_id;
    expect(typeof runId).toBe("string");
    expect(runId as string).toMatch(/^clone-/);
    expect(screen.getByRole("button", { name: "Hide" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "Cloning…" })).toBeTruthy();

    await fireEvent.click(screen.getByRole("button", { name: "Cancel clone" }));

    await waitFor(() => expect(findCall("clone_cancel")).toBeTruthy());
    expect(findCall("clone_cancel")?.args).toEqual({ run_id: runId });
    // Cancelling state: both clone buttons flip to "Cancelling…" disabled.
    const cancellingButtons = await screen.findAllByRole("button", {
      name: "Cancelling…",
    });
    for (const button of cancellingButtons) {
      expect((button as HTMLButtonElement).disabled).toBe(true);
    }

    // Backend settles the clone command with the bare "cancelled" error.
    settleClone?.reject("cancelled");

    await waitFor(() =>
      expect(toastMock).toHaveBeenCalledWith("Clone cancelled", {
        kind: "info",
      }),
    );
    expect(toastMock).not.toHaveBeenCalledWith(
      "Clone failed: cancelled",
      expect.anything(),
    );
    expect(screen.queryByRole("alert")).toBeNull();
    expect(openTabMock).not.toHaveBeenCalled();
  });

  it("blobless lane passes the minted run id (progress filtering + cancel key) and cancels by it", async () => {
    render(CloneDialog, { open: true });
    await tick();
    const urlInput = await screen.findByPlaceholderText(
      "https://github.com/user/repo.git",
    );
    await fireEvent.input(urlInput, { target: { value: "https://host/x.git" } });
    await fireEvent.input(
      screen.getByPlaceholderText("e.g. C:\\Users\\you\\Projects\\repo"),
      { target: { value: "C:/repos/cloned" } },
    );
    // Second checkbox is the blobless toggle (first is Shallow).
    const checkboxes = screen.getAllByRole("checkbox");
    await fireEvent.click(checkboxes[1]!);
    await fireEvent.click(screen.getByRole("button", { name: "Clone" }));

    await waitFor(() => expect(findCall("clone_blobless")).toBeTruthy());
    expect(findCall("repo_clone")).toBeUndefined();
    const runId = findCall("clone_blobless")?.args.run_id;
    expect(typeof runId).toBe("string");

    await fireEvent.click(screen.getByRole("button", { name: "Cancel clone" }));
    await waitFor(() => expect(findCall("clone_cancel")).toBeTruthy());
    expect(findCall("clone_cancel")?.args).toEqual({ run_id: runId });

    settleClone?.reject("cancelled");
    await waitFor(() =>
      expect(toastMock).toHaveBeenCalledWith("Clone cancelled", {
        kind: "info",
      }),
    );
  });
});
