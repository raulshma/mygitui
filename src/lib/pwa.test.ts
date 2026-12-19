import { afterEach, describe, expect, it, vi } from "vitest";

/**
 * PWA wiring (Milestone 3): registration guards, the deferred install
 * prompt, and the waiting-worker update flow. Each test imports a
 * fresh module instance (module-level state) with a fake
 * `navigator.serviceWorker`.
 */

type Listener = () => void;

class FakeWorker {
  state = "installing";
  postMessage = vi.fn();
  private listeners = new Map<string, Listener[]>();

  addEventListener(type: string, cb: Listener): void {
    const list = this.listeners.get(type) ?? [];
    list.push(cb);
    this.listeners.set(type, list);
  }

  setState(state: string): void {
    this.state = state;
    for (const cb of this.listeners.get("statechange") ?? []) cb();
  }
}

class FakeRegistration {
  waiting: FakeWorker | null = null;
  installing: FakeWorker | null = null;
  update = vi.fn(async () => undefined);
  private listeners = new Map<string, Listener[]>();

  addEventListener(type: string, cb: Listener): void {
    const list = this.listeners.get(type) ?? [];
    list.push(cb);
    this.listeners.set(type, list);
  }

  fireUpdateFound(): void {
    for (const cb of this.listeners.get("updatefound") ?? []) cb();
  }
}

interface FakeServiceWorkerContainer {
  register: ReturnType<typeof vi.fn>;
  controller: FakeWorker | null;
  listeners: Map<string, Listener[]>;
}

function installFakeServiceWorker(controller: FakeWorker | null) {
  const registration = new FakeRegistration();
  const listeners = new Map<string, Listener[]>();
  const container: FakeServiceWorkerContainer = {
    register: vi.fn(async () => registration),
    controller,
    listeners,
  };
  Object.defineProperty(navigator, "serviceWorker", {
    configurable: true,
    value: {
      register: container.register,
      get controller() {
        return container.controller;
      },
      addEventListener(type: string, cb: Listener) {
        const list = listeners.get(type) ?? [];
        list.push(cb);
        listeners.set(type, list);
      },
    },
  });
  return { container, registration };
}

function removeServiceWorker(): void {
  Reflect.deleteProperty(navigator, "serviceWorker");
}

async function flush(): Promise<void> {
  await new Promise((r) => setTimeout(r, 0));
  await new Promise((r) => setTimeout(r, 0));
}

afterEach(() => {
  vi.resetModules();
  removeServiceWorker();
  delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__;
});

describe("pwa support guards", () => {
  it("is unsupported without a service worker container", async () => {
    removeServiceWorker();
    const pwa = await import("./pwa.svelte");
    pwa.initPwa(true);
    expect(pwa.pwaState.supported).toBe(false);
  });

  it("is unsupported inside the Tauri webview", async () => {
    installFakeServiceWorker(null);
    (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {};
    const pwa = await import("./pwa.svelte");
    pwa.initPwa(true);
    await flush();
    expect(pwa.pwaState.supported).toBe(false);
  });
});

describe("pwa install prompt", () => {
  it("surfaces beforeinstallprompt and fires the deferred prompt once", async () => {
    installFakeServiceWorker(null);
    const pwa = await import("./pwa.svelte");
    pwa.initPwa(true);

    const promptFn = vi.fn(async () => undefined);
    const event = new Event("beforeinstallprompt", { cancelable: true });
    Object.assign(event, {
      prompt: promptFn,
      userChoice: Promise.resolve({ outcome: "accepted" }),
    });
    window.dispatchEvent(event);
    expect(pwa.pwaState.installable).toBe(true);

    await expect(pwa.promptInstall()).resolves.toBe(true);
    expect(promptFn).toHaveBeenCalledTimes(1);
    expect(pwa.pwaState.installable).toBe(false);
    // Single-use: a second attempt has nothing left to fire.
    await expect(pwa.promptInstall()).resolves.toBe(false);
    expect(promptFn).toHaveBeenCalledTimes(1);
  });
});

describe("pwa update flow", () => {
  it("marks a waiting worker and applies it via SKIP_WAITING", async () => {
    const { container, registration } = installFakeServiceWorker(new FakeWorker());
    const pwa = await import("./pwa.svelte");
    pwa.initPwa(true);
    await flush();
    expect(container.register).toHaveBeenCalledWith("/sw.js");

    const incoming = new FakeWorker();
    registration.installing = incoming as unknown as FakeWorker;
    registration.fireUpdateFound();
    incoming.setState("installed");

    expect(pwa.pwaState.updateAvailable).toBe(true);
    pwa.applyUpdate();
    expect(incoming.postMessage).toHaveBeenCalledWith({ type: "SKIP_WAITING" });

    // controllerchange triggers the reload path (no-throw in jsdom).
    for (const cb of container.listeners.get("controllerchange") ?? []) cb();
  });

  it("does not flag the first install (no existing controller) as an update", async () => {
    const { registration } = installFakeServiceWorker(null);
    const pwa = await import("./pwa.svelte");
    pwa.initPwa(true);
    await flush();

    const incoming = new FakeWorker();
    registration.installing = incoming as unknown as FakeWorker;
    registration.fireUpdateFound();
    incoming.setState("installed");
    expect(pwa.pwaState.updateAvailable).toBe(false);
  });
});
