import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

import { invoke } from "@tauri-apps/api/core";
import {
  APP_LOCK_PREF_KEY,
  authenticateForUnlock,
  canAppLock,
  getAppLockEnabled,
  setAppLockEnabled,
} from "./lock";

const mockInvoke = vi.mocked(invoke);

beforeEach(() => {
  mockInvoke.mockReset();
  globalThis.localStorage.removeItem(APP_LOCK_PREF_KEY);
});

afterEach(() => {
  globalThis.localStorage.removeItem(APP_LOCK_PREF_KEY);
  delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
});

describe("app lock preference (Q64)", () => {
  it("defaults off and round-trips", () => {
    expect(getAppLockEnabled()).toBe(false);
    setAppLockEnabled(true);
    expect(getAppLockEnabled()).toBe(true);
    setAppLockEnabled(false);
    expect(getAppLockEnabled()).toBe(false);
  });
});

describe("authenticateForUnlock", () => {
  it("resolves unavailable outside Tauri-Android without invoking", async () => {
    expect(canAppLock()).toBe(false);
    const result = await authenticateForUnlock();
    expect(result.authenticated).toBe(false);
    expect(result.unavailable).toBe(true);
    expect(mockInvoke).not.toHaveBeenCalled();
  });

  it("maps the plugin result on Tauri-Android", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    const ua = Object.getOwnPropertyDescriptor(navigator, "userAgent");
    Object.defineProperty(navigator, "userAgent", {
      value: "Mozilla/5.0 (Linux; Android 14) AppleWebKit/537.36",
      configurable: true,
    });
    try {
      mockInvoke.mockResolvedValue({
        authenticated: true,
        unavailable: false,
        code: 0,
        error: null,
      });
      const ok = await authenticateForUnlock();
      expect(ok.authenticated).toBe(true);
      expect(mockInvoke).toHaveBeenCalledWith("plugin:lock|authenticate");

      mockInvoke.mockResolvedValue({
        authenticated: false,
        unavailable: false,
        code: 13,
        error: "Canceled",
      });
      const canceled = await authenticateForUnlock();
      expect(canceled.authenticated).toBe(false);
      expect(canceled.code).toBe(13);
      expect(canceled.error).toBe("Canceled");

      mockInvoke.mockRejectedValue(new Error("plugin gone"));
      const gone = await authenticateForUnlock();
      expect(gone.authenticated).toBe(false);
      expect(gone.unavailable).toBe(true);
    } finally {
      if (ua) Object.defineProperty(navigator, "userAgent", ua);
      else delete (navigator as { userAgent?: unknown }).userAgent;
    }
  });
});
