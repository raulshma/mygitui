import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

import { invoke } from "@tauri-apps/api/core";
import { canScanQr, scanPairingQr } from "./qrscan";

const mockInvoke = vi.mocked(invoke);

afterEach(() => {
  mockInvoke.mockReset();
  delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
});

describe("QR pairing scan gate (Q9/Q52)", () => {
  it("stays inert outside Tauri-Android", async () => {
    expect(canScanQr()).toBe(false);
    await scanPairingQr();
    expect(mockInvoke).not.toHaveBeenCalled();
  });

  it("invokes the qrscan plugin command on Tauri-Android", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    const ua = Object.getOwnPropertyDescriptor(navigator, "userAgent");
    Object.defineProperty(navigator, "userAgent", {
      value: "Mozilla/5.0 (Linux; Android 14) AppleWebKit/537.36",
      configurable: true,
    });
    try {
      expect(canScanQr()).toBe(true);
      await scanPairingQr();
      expect(mockInvoke).toHaveBeenCalledWith("plugin:qrscan|scan_qr");
    } finally {
      if (ua) Object.defineProperty(navigator, "userAgent", ua);
      else delete (navigator as { userAgent?: unknown }).userAgent;
    }
  });
});
