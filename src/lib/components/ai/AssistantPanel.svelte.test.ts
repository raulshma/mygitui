/**
 * AssistantPanel component tests (chunk 5): the per-feature chat-mode-off
 * gate — the panel's affordances hide behind an empty state with the
 * settings path back in; a normal gate state renders the chat surface.
 * A REAL AiStore backs the mock (config is $state, so the mode flip is
 * driven by setFeatureMode).
 */

import { cleanup, fireEvent, render, screen } from "@testing-library/svelte";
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
import AssistantPanel from "./AssistantPanel.svelte";

const store = ai as AiStore;

afterEach(() => {
  cleanup();
});

beforeEach(() => {
  store.chat.clear("/repo");
  store.setOptIn("r1", true);
  store.setFeatureMode("chat", "auto");
});

const PROPS = { repoId: "r1", root: "/repo", repoName: "repo", diffPath: null };

describe("AssistantPanel chat-mode-off gate (chunk 5)", () => {
  it("auto mode renders the chat affordances (composer + tabs)", async () => {
    render(AssistantPanel, { props: PROPS });
    await tick();
    expect(screen.getByLabelText("Ask the assistant")).toBeTruthy();
  });

  it("chat mode off hides the affordances behind the off empty state", async () => {
    store.setFeatureMode("chat", "off");
    render(AssistantPanel, { props: PROPS });
    await tick();
    expect(screen.getByText(/The assistant chat is turned off/)).toBeTruthy();
    expect(screen.queryByLabelText("Ask the assistant")).toBeNull();
    // The path back in stays reachable.
    expect(screen.getByRole("button", { name: "Open AI settings" })).toBeTruthy();
  });
});

describe("AssistantPanel auto-scroll rAF coalescing", () => {
  it("coalesces rapid stream updates to one rAF and cancels on scroll-up or unmount", async () => {
    const queued = new Map<number, FrameRequestCallback>();
    let nextId = 1;
    const rafSpy = vi
      .spyOn(window, "requestAnimationFrame")
      .mockImplementation((cb: FrameRequestCallback) => {
        const id = nextId++;
        queued.set(id, cb);
        return id;
      });
    const cafSpy = vi
      .spyOn(window, "cancelAnimationFrame")
      .mockImplementation((id: number) => {
        queued.delete(id);
      });

    try {
      const { unmount } = render(AssistantPanel, { props: PROPS });
      await tick();

      const list = screen.getByRole("log", { name: "Assistant conversation" });
      let scrollHeight = 400;
      Object.defineProperty(list, "scrollHeight", {
        configurable: true,
        get: () => scrollHeight,
      });
      Object.defineProperty(list, "clientHeight", {
        configurable: true,
        value: 200,
      });
      list.scrollTop = 200;

      // Start an active job and flush any initial mount/begin rAFs.
      const handle = store.jobs.begin({
        repoId: "r1",
        repoName: "repo",
        feature: "chat",
      });
      await tick();
      for (const [id, cb] of [...queued]) {
        queued.delete(id);
        cb(0);
      }
      rafSpy.mockClear();
      cafSpy.mockClear();

      // Mutate streamedText several times before the next frame fires:
      // AssistantPanel's auto-scroll must coalesce them into a single rAF.
      const activeJob = store.jobs.active[handle.id]!;
      scrollHeight = 500;
      activeJob.streamedText = "hello";
      await tick();
      scrollHeight = 600;
      activeJob.streamedText = "hello world";
      await tick();
      scrollHeight = 700;
      activeJob.streamedText = "hello world!";
      await tick();

      expect(rafSpy).toHaveBeenCalledTimes(1);
      expect(queued.size).toBe(1);
      expect(list.scrollTop).toBe(400); // unchanged until rAF fires

      // Firing the rAF scrolls once to the latest scrollHeight.
      const [[id, cb]] = [...queued.entries()];
      queued.delete(id);
      cb(16);
      expect(list.scrollTop).toBe(700);

      // Next update schedules a new rAF; scrolling up unpins and cancels it.
      scrollHeight = 900;
      activeJob.streamedText = "hello world! more";
      await tick();
      expect(queued.size).toBe(1);

      list.scrollTop = 100; // 900 - 100 - 200 = 600 >= 80 → unpinned
      await fireEvent.scroll(list);
      expect(cafSpy).toHaveBeenCalledTimes(1);
      expect(queued.size).toBe(0);

      // Re-pin at bottom, schedule another rAF, and verify unmount cancels it.
      list.scrollTop = 700;
      await fireEvent.scroll(list);
      activeJob.streamedText = "hello world! more final";
      await tick();
      expect(queued.size).toBe(1);

      unmount();
      expect(queued.size).toBe(0);
      handle.cancelled();
    } finally {
      rafSpy.mockRestore();
      cafSpy.mockRestore();
    }
  });

  it("stays pinned when content grows between programmatic rAF scroll and its queued scroll event, while user scroll-up still unpins", async () => {
    const queued = new Map<number, FrameRequestCallback>();
    let nextId = 1;
    const rafSpy = vi
      .spyOn(window, "requestAnimationFrame")
      .mockImplementation((cb: FrameRequestCallback) => {
        const id = nextId++;
        queued.set(id, cb);
        return id;
      });
    const cafSpy = vi
      .spyOn(window, "cancelAnimationFrame")
      .mockImplementation((id: number) => {
        queued.delete(id);
      });

    try {
      render(AssistantPanel, { props: PROPS });
      await tick();

      const list = screen.getByRole("log", { name: "Assistant conversation" });
      let scrollHeight = 500;
      let currentScrollTop = 0;
      Object.defineProperty(list, "scrollHeight", {
        configurable: true,
        get: () => scrollHeight,
      });
      Object.defineProperty(list, "clientHeight", {
        configurable: true,
        value: 200,
      });
      Object.defineProperty(list, "scrollTop", {
        configurable: true,
        get: () => currentScrollTop,
        set: (value: number) => {
          currentScrollTop = Math.max(0, Math.min(value, Math.max(0, scrollHeight - 200)));
        },
      });

      const handle = store.jobs.begin({
        repoId: "r1",
        repoName: "repo",
        feature: "chat",
      });
      await tick();

      // Frame N rAF writes scrollTop = scrollHeight (clamped to 300).
      for (const [id, cb] of [...queued]) {
        queued.delete(id);
        cb(16);
      }
      expect(list.scrollTop).toBe(300);

      // Before Frame N+1's scroll event fires, streamed text grows scrollHeight.
      const activeJob = store.jobs.active[handle.id]!;
      scrollHeight = 800;
      activeJob.streamedText = "chunk 1";
      await tick();
      expect(queued.size).toBe(1);

      // Frame N+1's queued scroll event fires with unchanged scrollTop (300)
      // while distance = 800 - 300 - 200 = 300 >= 80. Must stay pinned.
      await fireEvent.scroll(list);
      expect(cafSpy).not.toHaveBeenCalled();
      expect(queued.size).toBe(1);

      // Frame N+1's rAF scrolls to the new bottom (800 - 200 = 600).
      for (const [id, cb] of [...queued]) {
        queued.delete(id);
        cb(32);
      }
      expect(list.scrollTop).toBe(600);

      // Subsequent upward scroll by the user immediately unpins and cancels pending rAF.
      scrollHeight = 1000;
      activeJob.streamedText = "chunk 2";
      await tick();
      expect(queued.size).toBe(1);

      list.scrollTop = 200;
      await fireEvent.scroll(list);
      expect(cafSpy).toHaveBeenCalledTimes(1);
      expect(queued.size).toBe(0);

      handle.cancelled();
    } finally {
      rafSpy.mockRestore();
      cafSpy.mockRestore();
    }
  });
});

describe("AssistantPanel Activity live approvals (diagnose follow-up)", () => {
  it("renders an actionable approval card for a pending diagnose job and answers it", async () => {
    const handle = store.jobs.begin({
      repoId: "r1",
      root: "/repo",
      repoName: "repo",
      feature: "diagnose-workflow",
    });
    const replies: Array<{ requestID: string; decision: string }> = [];
    const controller = new AgenticRunController({
      sessionID: "sess-diag",
      reply: async (requestID, decision) => {
        replies.push({ requestID, decision });
      },
      interrupt: async () => undefined,
    });
    store.jobs.bindAgentic(handle.id, controller);
    controller.handlePermissionAsk({ id: "diag-1", action: "shell", resources: ["npm test"] });
    try {
      render(AssistantPanel, { props: { ...PROPS, tab: "activity" } });
      await tick();

      expect(screen.getByText("Needs approval")).toBeTruthy();
      expect(screen.getByText("Diagnose failed workflow")).toBeTruthy();
      const card = screen.getByRole("group", { name: "Approval needed: Run command" });
      expect(card.textContent).toContain("npm test");

      await fireEvent.click(screen.getByRole("button", { name: "Allow once" }));
      await tick();
      expect(replies).toEqual([{ requestID: "diag-1", decision: "once" }]);
      expect(screen.queryByRole("group", { name: "Approval needed: Run command" })).toBeNull();
    } finally {
      controller.dispose();
      handle.cancelled();
    }
  });
});
