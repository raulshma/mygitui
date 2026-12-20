/**
 * FloatingAssistant host tests (ADR 0012): the FAB opens the floating
 * panel (lazy-loaded AssistantPanel), outside-click and Escape collapse
 * it, a running chat turn transforms the button into a status pill, and
 * the master switch hides the affordance entirely. A REAL AiStore
 * backs the mock, mirroring AssistantPanel.svelte.test.ts.
 */

import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("$lib/components/ai/AiMarkdown.svelte", () => ({
  default: ({ text }: { text: string }) => `<div>${text}</div>`,
}));

vi.mock("$lib/ai/ai.svelte", async () => {
  const { AiStore } = await import("../../ai/ai.svelte");
  const store = new AiStore({
    storage: null,
    providers: {},
    events: false,
    isTauri: () => false,
  });
  return { ai: store };
});

import { ai } from "../../ai/ai.svelte";
import type { AiStore } from "../../ai/ai.svelte";
import { AgenticRunController } from "$lib/ai/agenticRun.svelte";
import { tabStore, type Tab } from "$lib/stores/tabs.svelte";
import { overlayStack, OverlayLayer } from "$lib/state/overlays.svelte";
import { contextMenu } from "$lib/components/menu/contextMenuStore.svelte";
import { emitUiEvent, onUiEvent } from "$lib/palette/events";
import { phoneNav } from "$lib/layout/phoneNav.svelte";
import ContextMenu from "$lib/components/menu/ContextMenu.svelte";
import { floatingAssistant } from "./floatingAssistantStore.svelte";
import FloatingAssistant from "./FloatingAssistant.svelte";

const store = ai as AiStore;

function tab(patch: Partial<Tab> = {}): Tab {
  return {
    id: "r1",
    name: "repo",
    root: "/repo",
    status: null,
    statusError: null,
    generation: 0,
    deviceId: null,
    openError: null,
    ...patch,
  } as Tab;
}

function resetFloating(): void {
  floatingAssistant.open = false;
  floatingAssistant.override = null;
  floatingAssistant.contextTarget = null;
  floatingAssistant.overviewTarget = null;
  floatingAssistant.lastWorkspace = null;
  floatingAssistant.mounted = {};
  floatingAssistant.highlights = {};
  floatingAssistant.diffPaths = {};
  floatingAssistant.seenJobIds = {};
  floatingAssistant.pillDeadlines = {};
  floatingAssistant.request = null;
  floatingAssistant.toastMode = "hidden";
}

beforeEach(() => {
  resetFloating();
  overlayStack.close("floating-assistant");
  overlayStack.close("context-menu");
  phoneNav.setTab("home");
  store.jobs.cancelAll();
  store.jobs.clearHistory();
  store.chat.clear("/repo");
  store.setEnabled(true);
  store.setFeatureMode("chat", "auto");
  store.setOptIn("r1", true, "/repo");
  tabStore.tabs = [tab()];
  tabStore.activeId = "r1";
});

afterEach(() => {
  cleanup();
  store.jobs.cancelAll();
  tabStore.tabs = [];
  tabStore.activeId = null;
  resetFloating();
  overlayStack.close("floating-assistant");
  overlayStack.close("context-menu");
  contextMenu.hide();
  phoneNav.setTab("home");
});

describe("FloatingAssistant", () => {
  it("renders the FAB and opens the floating panel on click", async () => {
    render(FloatingAssistant);
    const fab = await screen.findByRole("button", { name: "Open AI assistant" });
    await fireEvent.click(fab);
    // Header (repo binding) + the lazy-loaded panel's composer.
    expect(await screen.findByLabelText("Ask the assistant", undefined, { timeout: 15_000 })).toBeTruthy();
    expect(screen.getByRole("dialog", { name: "AI assistant" })).toBeTruthy();
    expect(screen.getAllByText("repo").length).toBeGreaterThan(0);
  });

  it("collapses on outside pointerdown without stealing focus", async () => {
    render(FloatingAssistant);
    await fireEvent.click(await screen.findByRole("button", { name: "Open AI assistant" }));
    expect(await screen.findByLabelText("Ask the assistant", undefined, { timeout: 15_000 })).toBeTruthy();
    await fireEvent.pointerDown(document.body);
    await tick();
    expect(screen.queryByRole("dialog", { name: "AI assistant" })).toBeNull();
    expect(await screen.findByRole("button", { name: "Open AI assistant" })).toBeTruthy();
  });

  it("Escape inside the panel collapses and refocuses the FAB", async () => {
    render(FloatingAssistant);
    await fireEvent.click(await screen.findByRole("button", { name: "Open AI assistant" }));
    const composer = await screen.findByLabelText("Ask the assistant", undefined, { timeout: 15_000 });
    composer.focus();
    await fireEvent.keyDown(composer, { key: "Escape" });
    await tick();
    expect(screen.queryByRole("dialog", { name: "AI assistant" })).toBeNull();
    const fab = await screen.findByRole("button", { name: "Open AI assistant" });
    expect(document.activeElement).toBe(fab);
  });

  it("Escape outside the panel collapses via the document backstop", async () => {
    render(FloatingAssistant);
    await fireEvent.click(await screen.findByRole("button", { name: "Open AI assistant" }));
    expect(await screen.findByLabelText("Ask the assistant", undefined, { timeout: 15_000 })).toBeTruthy();
    // Focus never entered the panel (target = body): the backstop owns it.
    await fireEvent.keyDown(document.body, { key: "Escape" });
    await tick();
    expect(screen.queryByRole("dialog", { name: "AI assistant" })).toBeNull();
    const fab = await screen.findByRole("button", { name: "Open AI assistant" });
    expect(document.activeElement).toBe(fab);
  });

  it("Escape defers to a higher registered overlay, then collapses once it closes", async () => {
    render(FloatingAssistant);
    await fireEvent.click(await screen.findByRole("button", { name: "Open AI assistant" }));
    expect(await screen.findByLabelText("Ask the assistant", undefined, { timeout: 15_000 })).toBeTruthy();
    overlayStack.open("context-menu", OverlayLayer.contextMenu);
    try {
      await fireEvent.keyDown(document.body, { key: "Escape" });
      await tick();
      expect(screen.getByRole("dialog", { name: "AI assistant" })).toBeTruthy();
    } finally {
      overlayStack.close("context-menu");
    }
    await fireEvent.keyDown(document.body, { key: "Escape" });
    await tick();
    expect(screen.queryByRole("dialog", { name: "AI assistant" })).toBeNull();
  });

  it("Escape in an outside input does not collapse the panel", async () => {
    render(FloatingAssistant);
    await fireEvent.click(await screen.findByRole("button", { name: "Open AI assistant" }));
    expect(await screen.findByLabelText("Ask the assistant", undefined, { timeout: 15_000 })).toBeTruthy();
    const input = document.createElement("input");
    document.body.appendChild(input);
    try {
      await fireEvent.keyDown(input, { key: "Escape" });
      await tick();
      expect(screen.getByRole("dialog", { name: "AI assistant" })).toBeTruthy();
    } finally {
      input.remove();
    }
  });

  it("an in-panel Escape already claimed by a child does not collapse", async () => {
    render(FloatingAssistant);
    await fireEvent.click(await screen.findByRole("button", { name: "Open AI assistant" }));
    const composer = await screen.findByLabelText("Ask the assistant", undefined, { timeout: 15_000 });
    // A child handler (e.g. model-picker cancel) preventDefaults Escape
    // and lets it bubble: the panel must not also collapse.
    const ev = new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true });
    ev.preventDefault();
    composer.dispatchEvent(ev);
    await tick();
    expect(screen.getByRole("dialog", { name: "AI assistant" })).toBeTruthy();
  });

  it("with per-repo AI disabled, open focuses the Chat tab and Escape collapses", async () => {
    store.setOptIn("r1", false, "/repo");
    render(FloatingAssistant);
    await fireEvent.click(await screen.findByRole("button", { name: "Open AI assistant" }));
    expect(await screen.findByText("AI is not enabled for repo.", undefined, { timeout: 15_000 })).toBeTruthy();
    const chatTab = screen.getByRole("tab", { name: "Chat" });
    // No composer exists to focus: the host falls back to the Chat tab.
    await vi.waitFor(() => expect(document.activeElement).toBe(chatTab), { timeout: 15_000, interval: 50 });
    await fireEvent.keyDown(chatTab, { key: "Escape" });
    await tick();
    expect(screen.queryByRole("dialog", { name: "AI assistant" })).toBeNull();
  });

  it("a running chat turn transforms the button into a status pill", async () => {
    const ticket = store.jobs.begin({
      repoId: "r1",
      root: "/repo",
      repoName: "repo",
      feature: "chat",
    });
    ticket.phase("generating");
    try {
      render(FloatingAssistant);
      const pill = await screen.findByRole("button", { name: /AI assistant running/ });
      expect(pill.textContent).toContain("generating");
      // No plain FAB while the pill shows.
      expect(screen.queryByRole("button", { name: "Open AI assistant" })).toBeNull();
      // Pill click opens the panel on Chat.
      await fireEvent.click(pill);
      expect(await screen.findByLabelText("Ask the assistant", undefined, { timeout: 15_000 })).toBeTruthy();
    } finally {
      ticket.cancelled();
    }
  });

  it("a running pill with a tool segment does not loop the rotation effect (QA2-#19)", async () => {
    const ticket = store.jobs.begin({
      repoId: "r1",
      root: "/repo",
      repoName: "repo",
      feature: "chat",
    });
    ticket.phase("generating");
    const controller = new AgenticRunController({
      sessionID: "sess-1",
      reply: async () => undefined,
      interrupt: async () => undefined,
    });
    store.jobs.bindAgentic(ticket.id, controller);
    // Second pill segment (phase + tool) arms the rotation ticker whose
    // subscribe-time synchronous tick used to re-trigger its own effect
    // forever (`effect_update_depth_exceeded`).
    controller.handleToolInputStarted({ id: "t1", name: "shell" });
    try {
      render(FloatingAssistant);
      const pill = await screen.findByRole("button", { name: /AI assistant running/ });
      expect(pill).toBeTruthy();
      // Flush effects: pre-fix this throws the update-depth error.
      await tick();
      await tick();
      expect(screen.getByRole("button", { name: /AI assistant running/ })).toBeTruthy();
    } finally {
      ticket.cancelled();
    }
  });

  it("a pending diagnose approval pills and opens the Activity cards", async () => {
    const ticket = store.jobs.begin({
      repoId: "r1",
      root: "/repo",
      repoName: "repo",
      feature: "diagnose-workflow",
    });
    const controller = new AgenticRunController({
      sessionID: "sess-diag",
      reply: async () => undefined,
      interrupt: async () => undefined,
    });
    store.jobs.bindAgentic(ticket.id, controller);
    controller.handlePermissionAsk({ id: "diag-1", action: "shell", resources: ["npm test"] });
    try {
      render(FloatingAssistant);
      const pill = await screen.findByRole("button", { name: /approval.*needed/i });
      expect(pill.textContent).toContain("Diagnose failed workflow");
      expect(pill.textContent).toContain("expires");
      await fireEvent.click(pill);
      // Landed on Activity with the actionable card (not Chat).
      const card = await screen.findByRole(
        "group",
        { name: "Approval needed: Run command" },
        { timeout: 15_000 },
      );
      expect(card.textContent).toContain("npm test");
      expect(
        screen.getByRole("tab", { name: "Activity" }).getAttribute("aria-selected"),
      ).toBe("true");
    } finally {
      controller.dispose();
      ticket.cancelled();
    }
  });

  it("hides entirely when the AI master switch is off", async () => {
    store.setEnabled(false);
    render(FloatingAssistant);
    await tick();
    expect(screen.queryByRole("button", { name: /AI assistant/ })).toBeNull();
  });

  it("hides with no repo context", async () => {
    tabStore.tabs = [];
    tabStore.activeId = null;
    render(FloatingAssistant);
    await tick();
    expect(screen.queryByRole("button", { name: /AI assistant/ })).toBeNull();
  });

  // Regression (Poco, 2026-12-21): activating the AI-location menu's
  // "Where AI runs…" item collapsed the panel but left
  // "floating-assistant" in the overlay stack, so every Android Back
  // press was consumed by a synthetic Escape to nowhere.
  it("settings menu item collapse unregisters the panel (click)", async () => {
    const off = onUiEvent("open-ai-settings", () => phoneNav.setTab("settings"));
    try {
      render(FloatingAssistant);
      render(ContextMenu);
      await fireEvent.click(await screen.findByRole("button", { name: "Open AI assistant" }));
      expect(await screen.findByLabelText("Ask the assistant", undefined, { timeout: 15_000 })).toBeTruthy();
      expect(overlayStack.isOpen("floating-assistant")).toBe(true);
      contextMenu.show(20, 20, [
        { id: "machine-settings", label: "Where AI runs…", run: () => emitUiEvent("open-ai-settings") },
      ]);
      await screen.findByRole("menuitem", { name: "Where AI runs…" });
      await new Promise((r) => setTimeout(r, 50));
      await fireEvent.click(screen.getByRole("menuitem", { name: "Where AI runs…" }));
      await tick();
      await tick();
      expect(floatingAssistant.open).toBe(false);
      expect(overlayStack.top).toBeNull();
    } finally {
      off();
    }
  });

  it("settings menu item collapse unregisters the panel (Enter)", async () => {
    const off = onUiEvent("open-ai-settings", () => phoneNav.setTab("settings"));
    try {
      render(FloatingAssistant);
      render(ContextMenu);
      await fireEvent.click(await screen.findByRole("button", { name: "Open AI assistant" }));
      expect(await screen.findByLabelText("Ask the assistant", undefined, { timeout: 15_000 })).toBeTruthy();
      contextMenu.show(20, 20, [
        { id: "machine-settings", label: "Where AI runs…", run: () => emitUiEvent("open-ai-settings") },
      ]);
      const item = await screen.findByRole("menuitem", { name: "Where AI runs…" });
      await new Promise((r) => setTimeout(r, 50));
      item.focus();
      await fireEvent.keyDown(item, { key: "Enter" });
      await waitFor(() => expect(floatingAssistant.open).toBe(false));
      await tick();
      await tick();
      expect(overlayStack.top).toBeNull();
    } finally {
      off();
    }
  });
});
