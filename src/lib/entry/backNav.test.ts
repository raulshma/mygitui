import { describe, expect, it } from "vitest";
import { backAction, isAndroidWebView } from "./backNav";

describe("backAction", () => {
  it("closes the open surface before anything else", () => {
    expect(
      backAction({
        hasOpenSurface: true,
        machineFilesVisible: false,
        overviewVisible: false,
      }),
    ).toBe("close-surface");
    expect(
      backAction({
        hasOpenSurface: true,
        machineFilesVisible: true,
        overviewVisible: true,
      }),
    ).toBe("close-surface");
  });

  it("leaves Machine files before the Overview fallback", () => {
    // Device trap: persisted Machine files with no repository tab —
    // overviewVisible is true (no active tab) yet the screen shows
    // Machine files, and its toggle is not reachable.
    expect(
      backAction({
        hasOpenSurface: false,
        machineFilesVisible: true,
        overviewVisible: true,
      }),
    ).toBe("close-machine-files");
    expect(
      backAction({
        hasOpenSurface: false,
        machineFilesVisible: true,
        overviewVisible: false,
      }),
    ).toBe("close-machine-files");
  });

  it("falls back to the Overview from a repository tab", () => {
    expect(
      backAction({
        hasOpenSurface: false,
        machineFilesVisible: false,
        overviewVisible: false,
      }),
    ).toBe("show-overview");
  });

  it("stays put at the Overview root", () => {
    expect(
      backAction({
        hasOpenSurface: false,
        machineFilesVisible: false,
        overviewVisible: true,
      }),
    ).toBe("stay");
  });
});

describe("isAndroidWebView", () => {
  const androidUa =
    "Mozilla/5.0 (Linux; Android 15; Pixel) AppleWebKit/537.36 Chrome/120 Mobile Safari/537.36";
  const desktopUa =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/120 Safari/537.36";

  it("matches Android UA inside Tauri only", () => {
    expect(isAndroidWebView(androidUa, true)).toBe(true);
    expect(isAndroidWebView(androidUa, false)).toBe(false);
    expect(isAndroidWebView(desktopUa, true)).toBe(false);
  });
});
