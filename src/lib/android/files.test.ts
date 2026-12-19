import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

import { invoke } from "@tauri-apps/api/core";
import { canPickFiles, pickFiles } from "./files";

const mockInvoke = vi.mocked(invoke);

afterEach(() => {
  mockInvoke.mockReset();
  delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
});

describe("SAF file picker gate (Q40/Q46)", () => {
  it("stays inert outside Tauri-Android", async () => {
    expect(canPickFiles()).toBe(false);
    await pickFiles();
    expect(mockInvoke).not.toHaveBeenCalled();
  });

  it("invokes the files plugin command on Tauri-Android", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    const ua = Object.getOwnPropertyDescriptor(navigator, "userAgent");
    Object.defineProperty(navigator, "userAgent", {
      value: "Mozilla/5.0 (Linux; Android 14) AppleWebKit/537.36",
      configurable: true,
    });
    try {
      expect(canPickFiles()).toBe(true);
      await pickFiles();
      expect(mockInvoke).toHaveBeenCalledWith("plugin:files|pick_files");
    } finally {
      if (ua) Object.defineProperty(navigator, "userAgent", ua);
      else delete (navigator as { userAgent?: unknown }).userAgent;
    }
  });
});
