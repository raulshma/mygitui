import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

import { invoke } from "@tauri-apps/api/core";
import {
  BACKGROUND_MODE_PREF_KEY,
  getBackgroundMode,
  isTauriAndroid,
  setBackgroundMode,
} from "./background";

const mockInvoke = vi.mocked(invoke);

beforeEach(() => {
  mockInvoke.mockReset();
  mockInvoke.mockResolvedValue(undefined);
  globalThis.localStorage.removeItem(BACKGROUND_MODE_PREF_KEY);
});

afterEach(() => {
  globalThis.localStorage.removeItem(BACKGROUND_MODE_PREF_KEY);
  delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
});

describe("Android background mode preference (Q19)", () => {
  it("defaults to active and tolerates junk values", () => {
    expect(getBackgroundMode()).toBe("active");
    globalThis.localStorage.setItem(BACKGROUND_MODE_PREF_KEY, "nonsense");
    expect(getBackgroundMode()).toBe("active");
  });

  it("round-trips off/always and clears the key for the active default", async () => {
    await setBackgroundMode("off");
    expect(globalThis.localStorage.getItem(BACKGROUND_MODE_PREF_KEY)).toBe("off");
    expect(getBackgroundMode()).toBe("off");

    await setBackgroundMode("always");
    expect(getBackgroundMode()).toBe("always");

    await setBackgroundMode("active");
    expect(globalThis.localStorage.getItem(BACKGROUND_MODE_PREF_KEY)).toBeNull();
    expect(getBackgroundMode()).toBe("active");
  });

  it("never invokes the plugin outside Tauri-Android", async () => {
    expect(isTauriAndroid()).toBe(false);
    await setBackgroundMode("always");
    expect(mockInvoke).not.toHaveBeenCalled();
  });

  it("detects Tauri-Android from internals + UA and invokes set_mode", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    const ua = Object.getOwnPropertyDescriptor(navigator, "userAgent");
    Object.defineProperty(navigator, "userAgent", {
      value: "Mozilla/5.0 (Linux; Android 14) AppleWebKit/537.36",
      configurable: true,
    });
    try {
      expect(isTauriAndroid()).toBe(true);
      await setBackgroundMode("always");
      expect(mockInvoke).toHaveBeenCalledWith("plugin:background|set_mode", {
        mode: "always",
      });
    } finally {
      if (ua) Object.defineProperty(navigator, "userAgent", ua);
      else delete (navigator as { userAgent?: unknown }).userAgent;
    }
  });
});
