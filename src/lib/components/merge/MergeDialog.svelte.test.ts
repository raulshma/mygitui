/**
 * MergeDialog flows (1.16): the merge message is prefilled with the
 * generated default and submitted edited; the ff-only strategy sends
 * `ff_only` (and no message); the dirty guard is collision-aware (disjoint
 * dirty files do not block, colliding files do) and is re-run fresh at
 * confirm time in both directions (new dirt blocks, cleared dirt unblocks).
 *
 * IPC runs through the real client over the injected transport seam (same
 * pattern as CloneDialog's suite); the toast is mocked.
 */
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { resetTransport, setTransport } from "$lib/ipc/client";

const toastMock = vi.hoisted(() => vi.fn());

vi.mock("$lib/toast", () => ({ toast: toastMock }));

import MergeDialog from "./MergeDialog.svelte";

interface RecordedCall {
  command: string;
  args: Record<string, unknown>;
}

let calls: RecordedCall[] = [];
/** Mutable per-test `repo_status` entries (the confirm-recheck flips them). */
let statusEntries: unknown[] = [];
let mergeBase: string | null = "base-sha";
const incomingFiles = [
  {
    path: "incoming.txt",
    old_path: null,
    binary: false,
    is_image: false,
    additions: 1,
    deletions: 0,
    hunks: [],
  },
];

function dirtyEntry(path: string): unknown {
  return { path, old_path: null, index: "unmodified", worktree: "modified" };
}

function installTransport(): void {
  calls = [];
  setTransport(async (command, args) => {
    calls.push({ command, args: args ?? {} });
    switch (command) {
      case "repo_status":
        return { entries: statusEntries };
      case "repo_merge_base":
        return mergeBase;
      case "repo_diff":
        return incomingFiles;
      case "remotes":
        return [];
      case "merge_branch":
        return { outcome: "merged", conflicts: [], new_head: "deadbeef" };
      default:
        return undefined;
    }
  });
}

function findCall(command: string): RecordedCall | undefined {
  return calls.find((c) => c.command === command);
}

async function renderDialog(): Promise<{
  onClose: ReturnType<typeof vi.fn>;
  onDone: ReturnType<typeof vi.fn>;
}> {
  const onClose = vi.fn();
  const onDone = vi.fn();
  render(MergeDialog, {
    open: true,
    repoId: "r1",
    branch: "feature",
    onClose,
    onDone,
  });
  await tick();
  return { onClose, onDone };
}

beforeEach(() => {
  toastMock.mockClear();
  statusEntries = [];
  mergeBase = "base-sha";
  installTransport();
});

afterEach(() => {
  cleanup();
  resetTransport();
});

describe("MergeDialog message + strategy", () => {
  it("prefills the generated message and submits the edited text", async () => {
    await renderDialog();
    const textarea = (await screen.findByLabelText(
      "Merge message",
    )) as HTMLTextAreaElement;
    expect(textarea.value).toBe("Merge branch 'feature'");

    await fireEvent.input(textarea, {
      target: { value: "  Custom subject  " },
    });
    await fireEvent.click(screen.getByRole("button", { name: "Merge" }));

    await waitFor(() => expect(findCall("merge_branch")).toBeTruthy());
    expect(findCall("merge_branch")?.args.opts).toEqual({
      no_ff: false,
      squash: false,
      no_commit: false,
      favor: "none",
      ff_only: false,
      message: "Custom subject",
    });
  });

  it("ff-only strategy sends ff_only, no message, and disables the field", async () => {
    await renderDialog();
    const radio = await screen.findByRole("radio", {
      name: /Fast-forward only/,
    });
    await fireEvent.click(radio);

    const textarea = screen.getByLabelText(
      "Merge message",
    ) as HTMLTextAreaElement;
    await waitFor(() => expect(textarea.disabled).toBe(true));

    await fireEvent.click(screen.getByRole("button", { name: "Merge" }));
    await waitFor(() => expect(findCall("merge_branch")).toBeTruthy());
    expect(findCall("merge_branch")?.args.opts).toEqual({
      no_ff: false,
      squash: false,
      no_commit: false,
      favor: "none",
      ff_only: true,
      message: null,
    });
  });
});

describe("MergeDialog dirty guard", () => {
  it("allows the merge when dirty files are disjoint from the incoming set", async () => {
    statusEntries = [dirtyEntry("local.txt")];
    await renderDialog();
    // Guard preflight ran (status + merge-base + diff) and found no collision.
    await waitFor(() => expect(findCall("repo_diff")).toBeTruthy());
    expect(screen.queryByRole("alert")).toBeNull();

    await fireEvent.click(screen.getByRole("button", { name: "Merge" }));
    await waitFor(() => expect(findCall("merge_branch")).toBeTruthy());
  });

  it("blocks at confirm when a colliding file got dirty after open", async () => {
    await renderDialog();
    await waitFor(() => expect(findCall("repo_status")).toBeTruthy());
    // Dirt arrives while the dialog is open; only the confirm-time recheck
    // can see it.
    statusEntries = [dirtyEntry("incoming.txt")];

    await fireEvent.click(screen.getByRole("button", { name: "Merge" }));

    await waitFor(() =>
      expect(toastMock).toHaveBeenCalledWith(
        expect.stringContaining("incoming.txt"),
        { kind: "error" },
      ),
    );
    expect(findCall("merge_branch")).toBeUndefined();
    expect(await screen.findByRole("alert")).toBeTruthy();
  });

  it("unblocks at confirm when colliding dirt was cleaned after open", async () => {
    statusEntries = [dirtyEntry("incoming.txt")];
    await renderDialog();
    expect(await screen.findByRole("alert")).toBeTruthy();

    // Cleaned externally while the dialog stayed open: the confirm click
    // rechecks fresh and proceeds (the button was never disabled).
    statusEntries = [];
    await fireEvent.click(screen.getByRole("button", { name: "Merge" }));
    await waitFor(() => expect(findCall("merge_branch")).toBeTruthy());
  });

  it("falls back to blocking on any dirt when the merge base is unknown", async () => {
    mergeBase = null;
    statusEntries = [dirtyEntry("local.txt")];
    await renderDialog();
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("local.txt");

    await fireEvent.click(screen.getByRole("button", { name: "Merge" }));
    await waitFor(() =>
      expect(toastMock).toHaveBeenCalledWith(
        expect.stringContaining("local.txt"),
        { kind: "error" },
      ),
    );
    expect(findCall("merge_branch")).toBeUndefined();
  });
});
