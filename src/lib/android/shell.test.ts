import { beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("$lib/android/background", () => ({ isTauriAndroid: vi.fn(() => false) }));

import { invoke } from "@tauri-apps/api/core";
import { isTauriAndroid } from "$lib/android/background";
import { backgroundApp } from "./shell";

const mockInvoke = vi.mocked(invoke);
const mockAndroid = vi.mocked(isTauriAndroid);

beforeEach(() => {
  mockInvoke.mockReset();
  mockAndroid.mockReset();
  mockAndroid.mockReturnValue(false);
});

describe("backgroundApp", () => {
  it("does nothing outside the Android app", async () => {
    expect(await backgroundApp()).toBe(false);
    expect(mockInvoke).not.toHaveBeenCalled();
  });

  it("moves the task behind the launcher on Android", async () => {
    mockAndroid.mockReturnValue(true);
    mockInvoke.mockResolvedValue({ moved: true });
    expect(await backgroundApp()).toBe(true);
    expect(mockInvoke).toHaveBeenCalledWith("plugin:shell|move_to_back");
  });

  it("reports a refused move instead of throwing", async () => {
    mockAndroid.mockReturnValue(true);
    mockInvoke.mockResolvedValue({ moved: false, error: "no task" });
    expect(await backgroundApp()).toBe(false);
    mockInvoke.mockRejectedValue(new Error("shell plugin is android-only"));
    expect(await backgroundApp()).toBe(false);
  });
});
