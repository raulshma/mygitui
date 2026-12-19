import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

import { invoke } from "@tauri-apps/api/core";
import { canUseWidgets, updateWidgetState } from "./widgets";

const mockInvoke = vi.mocked(invoke);

afterEach(() => {
  mockInvoke.mockReset();
  delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
});

describe("widget state gate (Q44)", () => {
  it("stays inert outside Tauri-Android", async () => {
    expect(canUseWidgets()).toBe(false);
    await updateWidgetState({ hostName: "H", connected: true, pendingApprovals: 2 });
    expect(mockInvoke).not.toHaveBeenCalled();
  });

  it("invokes update_state on Tauri-Android with the snapshot", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    const ua = Object.getOwnPropertyDescriptor(navigator, "userAgent");
    Object.defineProperty(navigator, "userAgent", {
      value: "Mozilla/5.0 (Linux; Android 14) AppleWebKit/537.36",
      configurable: true,
    });
    try {
      expect(canUseWidgets()).toBe(true);
      await updateWidgetState({
        hostName: "Desk",
        connected: true,
        pendingApprovals: -1,
      });
      expect(mockInvoke).toHaveBeenCalledWith("plugin:widgets|update_state", {
        hostName: "Desk",
        connected: true,
        pendingApprovals: -1,
      });
    } finally {
      if (ua) Object.defineProperty(navigator, "userAgent", ua);
      else delete (navigator as { userAgent?: unknown }).userAgent;
    }
  });
});
