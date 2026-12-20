/**
 * Android local-network access wrapper (`lan.ts`): the Android 17
 * `ACCESS_LOCAL_NETWORK` gate as the frontend sees it — status, the
 * in-context prompt, the settings fallback — and that nothing is
 * required anywhere else.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("$lib/android/background", () => ({ isTauriAndroid: vi.fn(() => false) }));

import { invoke } from "@tauri-apps/api/core";
import { isTauriAndroid } from "$lib/android/background";
import {
  LAN_ACCESS_OPEN,
  ensureLanAccess,
  lanAccess,
  openAppSettings,
  requestLanAccess,
} from "./lan";

const mockInvoke = vi.mocked(invoke);
const mockAndroid = vi.mocked(isTauriAndroid);

beforeEach(() => {
  vi.clearAllMocks();
  mockAndroid.mockReturnValue(false);
});

afterEach(() => {
  mockAndroid.mockReturnValue(false);
});

describe("outside Android", () => {
  it("nothing is required and the bridge is never called", async () => {
    await expect(lanAccess()).resolves.toEqual(LAN_ACCESS_OPEN);
    await expect(requestLanAccess()).resolves.toEqual(LAN_ACCESS_OPEN);
    await expect(openAppSettings()).resolves.toBe(false);
    await expect(ensureLanAccess()).resolves.toBe(true);
    expect(mockInvoke).not.toHaveBeenCalled();
  });
});

describe("lanAccess", () => {
  it("reports a pending Android 17 permission with whether asking is still possible", async () => {
    mockAndroid.mockReturnValue(true);
    mockInvoke.mockResolvedValueOnce({
      required: true,
      granted: false,
      canAsk: true,
      shouldExplain: false,
    });
    expect(await lanAccess()).toEqual({
      required: true,
      granted: false,
      canAsk: true,
      shouldExplain: false,
    });
    expect(mockInvoke).toHaveBeenCalledWith("plugin:lan|status");
  });

  it("reports a granted permission without asking state", async () => {
    mockAndroid.mockReturnValue(true);
    mockInvoke.mockResolvedValueOnce({
      required: true,
      granted: true,
      canAsk: false,
      shouldExplain: false,
    });
    expect(await lanAccess()).toEqual({
      required: true,
      granted: true,
      canAsk: false,
      shouldExplain: false,
    });
  });

  it("reports open when the bridge fails, so features are not parked behind a prompt", async () => {
    mockAndroid.mockReturnValue(true);
    mockInvoke.mockRejectedValueOnce(new Error("plugin missing"));
    expect(await lanAccess()).toEqual(LAN_ACCESS_OPEN);
  });

  it("treats a missing canAsk as still askable", async () => {
    mockAndroid.mockReturnValue(true);
    mockInvoke.mockResolvedValueOnce({ required: true, granted: false });
    expect(await lanAccess()).toMatchObject({ granted: false, canAsk: true });
  });
});

describe("requestLanAccess", () => {
  it("returns the outcome of the system dialog", async () => {
    mockAndroid.mockReturnValue(true);
    mockInvoke.mockResolvedValueOnce({ required: true, granted: true });
    expect(await requestLanAccess()).toMatchObject({ required: true, granted: true });
    expect(mockInvoke).toHaveBeenCalledWith("plugin:lan|request");
  });

  it("falls back to the current state when the request fails", async () => {
    mockAndroid.mockReturnValue(true);
    mockInvoke
      .mockRejectedValueOnce(new Error("activity gone"))
      .mockResolvedValueOnce({ required: true, granted: false, canAsk: false });
    expect(await requestLanAccess()).toMatchObject({ granted: false, canAsk: false });
  });
});

describe("ensureLanAccess", () => {
  it("asks when the dialog can still be shown and reports the answer", async () => {
    mockAndroid.mockReturnValue(true);
    mockInvoke
      .mockResolvedValueOnce({ required: true, granted: false, canAsk: true })
      .mockResolvedValueOnce({ required: true, granted: true });
    await expect(ensureLanAccess()).resolves.toBe(true);
    expect(mockInvoke).toHaveBeenNthCalledWith(1, "plugin:lan|status");
    expect(mockInvoke).toHaveBeenNthCalledWith(2, "plugin:lan|request");
  });

  it("does not ask when the system will no longer show the dialog", async () => {
    mockAndroid.mockReturnValue(true);
    mockInvoke.mockResolvedValueOnce({
      required: true,
      granted: false,
      canAsk: false,
      shouldExplain: false,
    });
    await expect(ensureLanAccess()).resolves.toBe(false);
    expect(mockInvoke).toHaveBeenCalledTimes(1);
  });
});

describe("openAppSettings", () => {
  it("reports whether the settings page opened", async () => {
    mockAndroid.mockReturnValue(true);
    mockInvoke.mockResolvedValueOnce({ opened: true });
    await expect(openAppSettings()).resolves.toBe(true);
    mockInvoke.mockRejectedValueOnce(new Error("no launcher"));
    await expect(openAppSettings()).resolves.toBe(false);
  });
});
