import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/svelte";
import { fileTransferStore } from "$lib/stores/fileTransfer.svelte";
import TransfersStatusChip from "./TransfersStatusChip.svelte";

const cancelFileTransferMock = vi.fn(async (_id: string): Promise<boolean> => true);

vi.mock("$lib/ipc/client", () => ({
  clipboardReadFiles: vi.fn(async (): Promise<string[]> => []),
  clipboardWriteFiles: vi.fn(async (_paths: string[]): Promise<boolean> => true),
  cancelFileTransfer: (id: string) => cancelFileTransferMock(id),
}));

vi.mock("$lib/events/repoEvents", () => ({
  onFileTransferProgress: () => () => {},
}));

describe("TransfersStatusChip", () => {
  beforeEach(() => {
    fileTransferStore.reset();
    cancelFileTransferMock.mockClear();
  });

  afterEach(() => {
    cleanup();
    fileTransferStore.reset();
  });

  it("is hidden when nothing is transferring", () => {
    const { container } = render(TransfersStatusChip, { props: { open: false } });
    expect(container.querySelector(".sb-transfers-chip")).toBeNull();
  });

  it("shows aggregate progress and lists active transfers with cancel", async () => {
    fileTransferStore.beginTransfer("tx-1", "repo-1", "to_repo", "big.iso", {
      destDir: "",
    });
    fileTransferStore.applyProgress({
      transfer_id: "tx-1",
      repo_id: "repo-1",
      direction: "to_repo",
      phase: "transferring",
      current_file: "big.iso",
      bytes_transferred: 25,
      total_bytes: 100,
      files_completed: 0,
      total_files: 1,
      pct: 25,
      done: false,
      error: null,
      dest_dir: "",
      created_paths: ["big.iso"],
    });

    render(TransfersStatusChip, { props: { open: false } });
    const chip = await screen.findByRole("button", { name: /1 transfer · 25%/ });
    expect(chip).toBeTruthy();

    await fireEvent.click(chip);
    const popover = await screen.findByRole("dialog", { name: "File transfers" });
    expect(popover.textContent).toContain("big.iso");
    expect(popover.textContent).toContain("25%");

    // Cancel routes through the store's cooperative cancel.
    const cancelBtn = screen.getByRole("button", { name: "Cancel transfer" });
    await fireEvent.click(cancelBtn);
    expect(cancelFileTransferMock).toHaveBeenCalledWith("tx-1");
  });

  it("finished transfers move to history with Reveal in Files", async () => {
    fileTransferStore.beginTransfer("tx-2", "repo-1", "to_repo", "done.txt");
    fileTransferStore.applyProgress({
      transfer_id: "tx-2",
      repo_id: "repo-1",
      direction: "to_repo",
      phase: "done",
      current_file: "done.txt",
      bytes_transferred: 10,
      total_bytes: 10,
      files_completed: 1,
      total_files: 1,
      pct: 100,
      done: true,
      error: null,
      dest_dir: "",
      created_paths: ["done.txt"],
    });
    expect(fileTransferStore.allTransfers()).toHaveLength(0);
    expect(fileTransferStore.history).toHaveLength(1);

    // Chip hides when idle, so history is asserted through the store +
    // a fresh active transfer opening the popover (which lists Recent).
    fileTransferStore.beginTransfer("tx-3", "repo-1", "to_repo", "next.bin");
    render(TransfersStatusChip, { props: { open: true } });
    const popover = await screen.findByRole("dialog", { name: "File transfers" });
    expect(popover.textContent).toContain("Recent");
    expect(popover.textContent).toContain("Done");
    expect(screen.getByRole("button", { name: "Reveal in Files" })).toBeTruthy();
  });
});
