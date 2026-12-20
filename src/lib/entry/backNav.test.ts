import { beforeEach, describe, expect, it, vi } from "vitest";
import { overlayStack } from "$lib/state/overlays.svelte";
import {
  hasOpenOverlay,
  isAndroidWebView,
  pressEscape,
  registerBackHandler,
  resetBackHandlers,
  routeBack,
  runBackHandlers,
  type BackHost,
} from "./backNav";

/** A host whose state the test sets per case; every step is recorded. */
function host(overrides: Partial<BackHost> = {}): BackHost & { calls: string[] } {
  const calls: string[] = [];
  return {
    calls,
    isLocked: () => false,
    detailDepth: () => 0,
    inRepo: () => false,
    machineFilesVisible: () => false,
    popDetail: () => {
      calls.push("popDetail");
    },
    leaveRepo: () => {
      calls.push("leaveRepo");
    },
    leaveMachineFiles: () => {
      calls.push("leaveMachineFiles");
    },
    finish: () => {
      calls.push("finish");
    },
    ...overrides,
  };
}

beforeEach(() => {
  resetBackHandlers();
  overlayStack.close("palette");
  overlayStack.close("assistant");
  document.body.innerHTML = "";
});

describe("routeBack", () => {
  it("stays put while locked — nothing is dismissed under the lock screen", () => {
    const handler = vi.fn(() => true);
    registerBackHandler(handler);
    document.body.innerHTML = '<div data-slot="dialog-overlay"></div>';
    const current = host({ isLocked: () => true, inRepo: () => true });
    expect(routeBack(current)).toBe("stay");
    expect(current.calls).toEqual([]);
    expect(handler).not.toHaveBeenCalled();
    expect(document.querySelector('[data-slot="dialog-overlay"]')).not.toBeNull();
  });

  it("gives the press to a registered handler before anything else", () => {
    const handler = vi.fn(() => true);
    registerBackHandler(handler);
    const current = host({ inRepo: () => true, detailDepth: () => 2 });
    expect(routeBack(current)).toBe("handled");
    expect(current.calls).toEqual([]);
    expect(handler).toHaveBeenCalledTimes(1);
  });

  it("falls through a handler that declines", () => {
    registerBackHandler(() => false);
    const current = host({ detailDepth: () => 1 });
    expect(routeBack(current)).toBe("pop-detail");
    expect(current.calls).toEqual(["popDetail"]);
  });

  it("closes whatever floats over the content before navigating", () => {
    const current = host({ inRepo: () => true, detailDepth: () => 1 });
    document.body.innerHTML =
      '<div role="dialog" data-slot="dialog-content"></div>' +
      '<div data-slot="dialog-overlay"></div>';
    const surface = document.querySelector<HTMLElement>('[role="dialog"]')!;
    const seen: string[] = [];
    surface.addEventListener("keydown", (event) => {
      seen.push(event.key);
    });
    expect(routeBack(current)).toBe("close-overlay");
    expect(current.calls).toEqual([]);
    expect(seen).toEqual(["Escape"]);
  });

  it("leaves the repository before popping a detail it renders above", () => {
    const current = host({ inRepo: () => true, detailDepth: () => 2 });
    expect(routeBack(current)).toBe("leave-repo");
    expect(current.calls).toEqual(["leaveRepo"]);
  });

  it("leaves the Machine files screen (a persisted screen with no toggle on the phone)", () => {
    const current = host({ machineFilesVisible: () => true, detailDepth: () => 1 });
    expect(routeBack(current)).toBe("leave-machine-files");
    expect(current.calls).toEqual(["leaveMachineFiles"]);
  });

  it("pops the top detail screen of the current destination", () => {
    const current = host({ detailDepth: () => 1 });
    expect(routeBack(current)).toBe("pop-detail");
    expect(current.calls).toEqual(["popDetail"]);
  });

  it("backgrounds the app on a root destination", () => {
    const current = host();
    expect(routeBack(current)).toBe("finish");
    expect(current.calls).toEqual(["finish"]);
  });
});

describe("back handlers", () => {
  it("runs the most recently registered handler only", () => {
    const order: string[] = [];
    registerBackHandler(() => {
      order.push("first");
      return true;
    });
    registerBackHandler(() => {
      order.push("second");
      return true;
    });
    expect(runBackHandlers()).toBe(true);
    expect(order).toEqual(["second"]);
  });

  it("consumes when the handler returns nothing", () => {
    registerBackHandler(() => {});
    expect(runBackHandlers()).toBe(true);
  });

  it("unregisters, and the second unregister call is harmless", () => {
    const handler = vi.fn(() => true);
    const unregister = registerBackHandler(handler);
    unregister();
    unregister();
    expect(runBackHandlers()).toBe(false);
    expect(handler).not.toHaveBeenCalled();
  });

  it("drops every handler on reset", () => {
    registerBackHandler(() => true);
    resetBackHandlers();
    expect(runBackHandlers()).toBe(false);
  });
});

describe("hasOpenOverlay", () => {
  it("is false with nothing open", () => {
    expect(hasOpenOverlay()).toBe(false);
  });

  it("counts a bits-ui scrim", () => {
    document.body.innerHTML = '<div data-slot="dialog-overlay"></div>';
    expect(hasOpenOverlay()).toBe(true);
  });

  it("counts a menu only through the registries, never by stray markup", () => {
    // bits-ui mounts portal content straight into the body, with no
    // wrapper to recognise; a Back press must not be swallowed by any.
    document.body.innerHTML = '<div data-portal=""><div role="menu"></div></div>';
    expect(hasOpenOverlay()).toBe(false);
  });

  it("never counts the toaster, mounted empty or showing a toast", () => {
    document.body.innerHTML = '<div data-floating-layer="true" class="toaster"></div>';
    expect(hasOpenOverlay()).toBe(false);
    document.body.innerHTML =
      '<div data-floating-layer="true" class="toaster"><div role="status">Saved</div></div>';
    expect(hasOpenOverlay()).toBe(false);
  });

  it("counts the overlay stack (palette, context menu, assistant)", () => {
    overlayStack.open("palette", 3);
    expect(hasOpenOverlay()).toBe(true);
    overlayStack.close("palette");
    expect(hasOpenOverlay()).toBe(false);
  });
});

describe("pressEscape", () => {
  it("sends Escape to the focused element inside the overlay", () => {
    document.body.innerHTML =
      '<div data-slot="dialog-overlay"></div><div role="dialog"><input id="field" /></div>';
    const field = document.querySelector<HTMLInputElement>("#field")!;
    field.focus();
    const seen: KeyboardEvent[] = [];
    field.addEventListener("keydown", (event) => {
      seen.push(event);
    });
    expect(pressEscape()).toBe(true);
    expect(seen).toHaveLength(1);
    expect(seen[0].key).toBe("Escape");
    expect(seen[0].bubbles).toBe(true);
    expect(seen[0].cancelable).toBe(true);
  });

  it("targets the topmost surface when focus is on the body", () => {
    document.body.innerHTML =
      '<div data-slot="dialog-overlay"></div>' +
      '<div role="menu" id="menu"></div><div role="dialog" id="dialog"></div>';
    const onMenu = vi.fn();
    const onDialog = vi.fn();
    document.querySelector("#menu")!.addEventListener("keydown", onMenu);
    document.querySelector("#dialog")!.addEventListener("keydown", onDialog);
    (document.activeElement as HTMLElement | null)?.blur?.();
    expect(pressEscape()).toBe(true);
    expect(onDialog).toHaveBeenCalledTimes(1);
    expect(onMenu).not.toHaveBeenCalled();
  });

  it("reaches a stack-registered overlay (the assistant) through the document", () => {
    overlayStack.open("assistant", 2);
    const onDoc = vi.fn();
    document.addEventListener("keydown", onDoc);
    expect(pressEscape()).toBe(true);
    expect(onDoc).toHaveBeenCalledTimes(1);
    overlayStack.close("assistant");
  });

  it("does nothing when nothing is open", () => {
    const onDoc = vi.fn();
    document.addEventListener("keydown", onDoc);
    expect(pressEscape()).toBe(false);
    expect(onDoc).not.toHaveBeenCalled();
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
