/**
 * Component tests for `TerminalPanel.svelte`:
 * - `@xterm/addon-webgl` loads strictly after `term.open(host)`, wires
 *   `onContextLoss` to dispose, falls back cleanly when WebGL2 is absent or
 *   fails, and disposes/re-attaches cleanly across re-parenting & unmount.
 * - `ResizeObserver` bails on 0×0 hosts, coalesces rapid drags via 32 ms +
 *   rAF, keeps initial mount fit synchronous, and cancels pending work on
 *   destroy.
 */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, render } from "@testing-library/svelte";
import { tick } from "svelte";

const xtermState = vi.hoisted(() => ({
  events: [] as string[],
  instances: [] as FakeXterm[],
  webglInstances: [] as FakeWebgl[],
  webglShouldThrow: false,
  fitCalls: 0,
}));

interface FakeXterm {
  element: HTMLElement | null;
  cols: number;
  rows: number;
  options: Record<string, unknown>;
  addons: unknown[];
  open(host: HTMLElement): void;
  loadAddon(addon: unknown): void;
  write(data: string): void;
  onData(handler: (data: string) => void): { dispose(): void };
  focus(): void;
  dispose(): void;
}

interface FakeWebgl {
  disposed: boolean;
  triggerContextLoss(): void;
  dispose(): void;
}

vi.mock("@xterm/xterm/css/xterm.css", () => ({}));

vi.mock("@xterm/xterm", () => {
  class Terminal implements FakeXterm {
    element: HTMLElement | null = null;
    cols = 80;
    rows = 24;
    options: Record<string, unknown> = {};
    addons: unknown[] = [];
    constructor(opts?: Record<string, unknown>) {
      this.options = opts ?? {};
      xtermState.instances.push(this);
    }
    open(host: HTMLElement): void {
      xtermState.events.push("open");
      const el = document.createElement("div");
      el.className = "xterm";
      host.appendChild(el);
      this.element = el;
    }
    loadAddon(addon: { activate?: (term: unknown) => void }): void {
      this.addons.push(addon);
      addon.activate?.(this);
    }
    write(): void {}
    onData(): { dispose(): void } {
      return { dispose: () => {} };
    }
    focus(): void {}
    dispose(): void {
      xtermState.events.push("term.dispose");
    }
  }
  return { Terminal };
});

vi.mock("@xterm/addon-fit", () => {
  class FitAddon {
    activate(): void {}
    fit(): void {
      xtermState.fitCalls += 1;
      xtermState.events.push("fit");
    }
    dispose(): void {}
  }
  return { FitAddon };
});

vi.mock("@xterm/addon-web-links", () => {
  class WebLinksAddon {
    activate(): void {}
    dispose(): void {}
  }
  return { WebLinksAddon };
});

vi.mock("@xterm/addon-webgl", () => {
  class WebglAddon implements FakeWebgl {
    disposed = false;
    #contextLossListeners: Array<() => void> = [];
    constructor() {
      xtermState.webglInstances.push(this);
    }
    activate(): void {
      xtermState.events.push("webgl.activate");
      if (xtermState.webglShouldThrow) {
        throw new Error("WebGL2 not supported");
      }
    }
    onContextLoss(cb: () => void): { dispose(): void } {
      xtermState.events.push("webgl.onContextLoss");
      this.#contextLossListeners.push(cb);
      return { dispose: () => {} };
    }
    triggerContextLoss(): void {
      for (const cb of [...this.#contextLossListeners]) cb();
    }
    dispose(): void {
      if (this.disposed) return;
      this.disposed = true;
      xtermState.events.push("webgl.dispose");
    }
  }
  return { WebglAddon };
});

vi.mock("$lib/entry/dragdrop", () => ({
  isTauri: vi.fn(() => true),
}));

vi.mock("$lib/ipc/client", () => ({
  ptyCreate: vi.fn(() => Promise.resolve("pty-1")),
  ptyWrite: vi.fn(() => Promise.resolve()),
  ptyResize: vi.fn(() => Promise.resolve()),
  ptyKill: vi.fn(() => Promise.resolve()),
  rshellCreate: vi.fn(() => Promise.resolve("rshell-1")),
  rshellWrite: vi.fn(() => Promise.resolve()),
  rshellResize: vi.fn(() => Promise.resolve()),
  rshellKill: vi.fn(() => Promise.resolve()),
  onPtyOutput: vi.fn(() => Promise.resolve(() => {})),
  onPtyExit: vi.fn(() => Promise.resolve(() => {})),
  onRepoChanged: vi.fn(() => Promise.resolve(() => {})),
  onCloneProgress: vi.fn(() => Promise.resolve(() => {})),
  onOpProgress: vi.fn(() => Promise.resolve(() => {})),
  onOpLog: vi.fn(() => Promise.resolve(() => {})),
  onAuthRequest: vi.fn(() => Promise.resolve(() => {})),
  onActionOutput: vi.fn(() => Promise.resolve(() => {})),
  onActionOutputBatch: vi.fn(() => Promise.resolve(() => {})),
}));

import { terminals } from "$lib/terminal/terminalStore.svelte";
import TerminalPanel from "./TerminalPanel.svelte";

/** Captures ResizeObserver callbacks so tests can drive resize waves directly. */
let resizeCallbacks: Array<() => void> = [];
const OriginalResizeObserver = globalThis.ResizeObserver;
const OriginalWebGL2 = (globalThis as Record<string, unknown>).WebGL2RenderingContext;

function installFakeResizeObserver(): void {
  resizeCallbacks = [];
  class FakeResizeObserver {
    #cb: () => void;
    constructor(cb: ResizeObserverCallback) {
      this.#cb = () => cb([], this as unknown as ResizeObserver);
    }
    observe(): void {
      resizeCallbacks.push(this.#cb);
    }
    unobserve(): void {}
    disconnect(): void {
      resizeCallbacks = resizeCallbacks.filter((fn) => fn !== this.#cb);
    }
  }
  globalThis.ResizeObserver = FakeResizeObserver as unknown as typeof ResizeObserver;
}

function setHostSize(container: HTMLElement, width: number, height: number): void {
  const host = container.querySelector(".term-host");
  if (!host) throw new Error("missing .term-host");
  Object.defineProperty(host, "clientWidth", { configurable: true, value: width });
  Object.defineProperty(host, "clientHeight", { configurable: true, value: height });
}

beforeEach(() => {
  xtermState.events = [];
  xtermState.instances = [];
  xtermState.webglInstances = [];
  xtermState.webglShouldThrow = false;
  xtermState.fitCalls = 0;
  installFakeResizeObserver();
  terminals.dispose("repo-1");
});

afterEach(() => {
  cleanup();
  terminals.dispose("repo-1");
  globalThis.ResizeObserver = OriginalResizeObserver;
  if (OriginalWebGL2 === undefined) {
    delete (globalThis as Record<string, unknown>).WebGL2RenderingContext;
  } else {
    (globalThis as Record<string, unknown>).WebGL2RenderingContext = OriginalWebGL2;
  }
  vi.useRealTimers();
});

describe("TerminalPanel WebGL lifecycle", () => {
  it("loads WebGL after term.open, disposes on context loss, and cleans up on unmount", async () => {
    (globalThis as Record<string, unknown>).WebGL2RenderingContext = class {};

    const view = render(TerminalPanel, { props: { repoId: "repo-1" } });
    await tick();

    // WebGL activates strictly after term.open(host) and before initial fit.
    expect(xtermState.events.slice(0, 4)).toEqual([
      "open",
      "webgl.activate",
      "webgl.onContextLoss",
      "fit",
    ]);
    expect(xtermState.webglInstances).toHaveLength(1);
    expect(xtermState.webglInstances[0]!.disposed).toBe(false);

    // Context loss disposes WebGL automatically for DOM renderer fallback.
    xtermState.webglInstances[0]!.triggerContextLoss();
    expect(xtermState.webglInstances[0]!.disposed).toBe(true);

    // Unmount does not throw when WebGL was already disposed on context loss.
    expect(() => view.unmount()).not.toThrow();
  });

  it("disposes and cleanly re-attaches WebGL across element re-parenting", async () => {
    (globalThis as Record<string, unknown>).WebGL2RenderingContext = class {};

    const first = render(TerminalPanel, { props: { repoId: "repo-1" } });
    await tick();
    expect(xtermState.webglInstances).toHaveLength(1);
    const firstAddon = xtermState.webglInstances[0]!;

    // Panel unmount frees the WebGL context while keeping the terminal session alive.
    first.unmount();
    expect(firstAddon.disposed).toBe(true);

    // Remount re-parents term.element and attaches a fresh WebGL addon.
    const second = render(TerminalPanel, { props: { repoId: "repo-1" } });
    await tick();
    expect(xtermState.instances).toHaveLength(1);
    expect(xtermState.webglInstances).toHaveLength(2);
    expect(xtermState.webglInstances[1]!.disposed).toBe(false);

    second.unmount();
    expect(xtermState.webglInstances[1]!.disposed).toBe(true);
  });

  it("releases WebGL when hidden (0x0) and re-attaches when visible again", async () => {
    (globalThis as Record<string, unknown>).WebGL2RenderingContext = class {};

    const view = render(TerminalPanel, { props: { repoId: "repo-1" } });
    await tick();
    expect(xtermState.webglInstances).toHaveLength(1);
    expect(xtermState.webglInstances[0]!.disposed).toBe(false);

    // TabGroup hides the panel (`display: none` -> 0x0): WebGL2 context is freed.
    setHostSize(view.container, 0, 0);
    resizeCallbacks[0]!();
    expect(xtermState.webglInstances[0]!.disposed).toBe(true);

    // Switching back restores non-zero size -> fresh WebGL addon attaches.
    setHostSize(view.container, 640, 320);
    resizeCallbacks[0]!();
    expect(xtermState.webglInstances).toHaveLength(2);
    expect(xtermState.webglInstances[1]!.disposed).toBe(false);

    view.unmount();
    expect(xtermState.webglInstances[1]!.disposed).toBe(true);
  });

  it("falls back cleanly without errors when WebGL2 is unavailable or throws", async () => {
    // 1) jsdom default: WebGL2RenderingContext is undefined -> no WebGL constructed.
    delete (globalThis as Record<string, unknown>).WebGL2RenderingContext;
    const jsdomView = render(TerminalPanel, { props: { repoId: "repo-1" } });
    await tick();
    expect(xtermState.webglInstances).toHaveLength(0);
    expect(xtermState.fitCalls).toBe(1);
    jsdomView.unmount();

    // 2) Headless browser: WebGL2RenderingContext exists, WebglAddon.activate throws.
    (globalThis as Record<string, unknown>).WebGL2RenderingContext = class {};
    xtermState.webglShouldThrow = true;
    const headlessView = render(TerminalPanel, { props: { repoId: "repo-1" } });
    await tick();
    expect(xtermState.webglInstances).toHaveLength(1);
    // Partial addon registration is cleaned up via dispose().
    expect(xtermState.webglInstances[0]!.disposed).toBe(true);
    expect(xtermState.fitCalls).toBe(2);
    expect(() => headlessView.unmount()).not.toThrow();
  });
});

describe("TerminalPanel ResizeObserver coalescing", () => {
  it("bails on 0x0, coalesces rapid resizes via 32ms + rAF, and cancels on destroy", async () => {
    vi.useFakeTimers();
    const view = render(TerminalPanel, { props: { repoId: "repo-1" } });
    await tick();

    // Initial mount fit is synchronous.
    expect(xtermState.fitCalls).toBe(1);
    expect(resizeCallbacks).toHaveLength(1);

    // 0x0 hidden transition bails without scheduling a refit.
    setHostSize(view.container, 0, 0);
    resizeCallbacks[0]!();
    vi.advanceTimersByTime(100);
    expect(xtermState.fitCalls).toBe(1);

    // Non-zero rapid drag coalesces multiple notifications into one refit.
    setHostSize(view.container, 640, 320);
    resizeCallbacks[0]!();
    resizeCallbacks[0]!();
    resizeCallbacks[0]!();
    // Not yet fitted before the 32ms + rAF window completes.
    vi.advanceTimersByTime(20);
    expect(xtermState.fitCalls).toBe(1);

    vi.advanceTimersByTime(40);
    expect(xtermState.fitCalls).toBe(2);

    // Pending resize work is cancelled on destroy.
    resizeCallbacks[0]!();
    view.unmount();
    vi.advanceTimersByTime(100);
    expect(xtermState.fitCalls).toBe(2);
  });
});
