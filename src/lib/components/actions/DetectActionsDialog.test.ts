/**
 * Component tests for `DetectActionsDialog.svelte`: the review gate between
 * AI proposals and saved custom actions. Duplicate proposals start
 * unchecked with a badge; saving writes selected rows through the real
 * `actionsStore` (in-memory defs asserted) with their per-row scope.
 */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/svelte";
import { tick } from "svelte";

vi.mock("$lib/ipc/client", () => ({
  actionRun: vi.fn(() => Promise.resolve("run-1")),
  actionCancel: vi.fn(() => Promise.resolve(true)),
  onActionOutput: vi.fn(() => Promise.resolve(() => {})),
  onActionOutputBatch: vi.fn(() => Promise.resolve(() => {})),
  onRepoChanged: vi.fn(() => Promise.resolve(() => {})),
  onCloneProgress: vi.fn(() => Promise.resolve(() => {})),
  onOpProgress: vi.fn(() => Promise.resolve(() => {})),
  onOpLog: vi.fn(() => Promise.resolve(() => {})),
  onAuthRequest: vi.fn(() => Promise.resolve(() => {})),
  onPtyOutput: vi.fn(() => Promise.resolve(() => {})),
  onPtyExit: vi.fn(() => Promise.resolve(() => {})),
}));

import { actionsStore } from "$lib/stores/actions.svelte";
import { resetRepoEvents } from "$lib/events/repoEvents";
import type { DetectedAction } from "$lib/ai/features";
import DetectActionsDialog from "./DetectActionsDialog.svelte";

const FRESH: DetectedAction = {
  name: "Seed DB",
  command: "make seed",
  kind: "run",
  watch: false,
  why: "Makefile target seed",
};
const DUPLICATE: DetectedAction = {
  name: "Test",
  command: "npm test",
  kind: "test",
  watch: false,
  why: "package.json script test",
};

beforeEach(() => {
  actionsStore.stop();
  actionsStore.defs = [];
  localStorage.clear();
  resetRepoEvents();
});

afterEach(() => {
  cleanup();
  actionsStore.stop();
  actionsStore.defs = [];
  resetRepoEvents();
  vi.restoreAllMocks();
});

describe("DetectActionsDialog", () => {
  it("renders proposals, pre-unchecks duplicates, and saves selected rows as repo actions", async () => {
    render(DetectActionsDialog, {
      props: {
        open: true,
        actions: [FRESH, DUPLICATE],
        repoRoot: "/repo",
        savedCommands: [],
        detectedCommands: ["npm test"],
      },
    });
    await tick();

    expect(screen.getByText("AI-detected actions")).toBeTruthy();
    expect(screen.getByText("Already detected")).toBeTruthy();
    // Only the fresh proposal is selected by default.
    const saveButton = screen.getByRole("button", { name: /Save 1 custom action/ });
    expect(saveButton).toBeTruthy();

    await fireEvent.click(saveButton);
    await tick();

    expect(actionsStore.defs).toHaveLength(1);
    expect(actionsStore.defs[0]).toMatchObject({
      name: "Seed DB",
      command: "make seed",
      scope: "repo",
      repoRoot: "/repo",
    });
  });

  it("honors a per-row global scope choice", async () => {
    render(DetectActionsDialog, {
      props: {
        open: true,
        actions: [FRESH],
        repoRoot: "/repo",
        savedCommands: [],
        detectedCommands: [],
      },
    });
    await tick();

    const scopeSelect = screen.getByLabelText("Action scope") as HTMLSelectElement;
    await fireEvent.change(scopeSelect, { target: { value: "global" } });
    await fireEvent.click(screen.getByRole("button", { name: /Save 1 custom action/ }));
    await tick();

    expect(actionsStore.defs).toHaveLength(1);
    expect(actionsStore.defs[0]?.scope).toBe("global");
    expect(actionsStore.defs[0]?.repoRoot).toBeUndefined();
  });

  it("flags proposals duplicating a saved custom action", async () => {
    render(DetectActionsDialog, {
      props: {
        open: true,
        actions: [FRESH],
        repoRoot: "/repo",
        savedCommands: ["make seed"],
        detectedCommands: [],
      },
    });
    await tick();

    expect(screen.getByText("Already saved")).toBeTruthy();
    const saveButton = screen.getByRole("button", { name: /^Save custom actions$/ });
    expect((saveButton as HTMLButtonElement).disabled).toBe(true);
  });
});
