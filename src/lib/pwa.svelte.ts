/**
 * Browser PWA state (Milestone 3, spec 11 "Installation and
 * updates"): service-worker registration for the Host-served Browser
 * Client, the deferred install prompt, and the "new version cached"
 * update state. Registration happens ONLY for production browser
 * bundles served over a secure context (the daemon's HTTPS origin or
 * localhost) — never in the Tauri webview (native updates own that
 * surface) and never against the Vite dev server (a caching worker
 * would fight HMR; `force` exists for tests).
 *
 * The worker (`public/sw.js`) caches only the app shell + static
 * assets; repository data stays out of it. When an updated worker is
 * waiting, the page shows a prompt (`PwaChip`) instead of silently
 * swapping code under a live Session; applying it posts
 * `SKIP_WAITING` and reloads on `controllerchange`.
 */
import { isTauri } from "$lib/entry/dragdrop";

export interface PwaState {
  /** A service worker + secure context are available here. */
  supported: boolean;
  /** The browser offered installation (`beforeinstallprompt`). */
  installable: boolean;
  /** An updated worker is installed and waiting to take over. */
  updateAvailable: boolean;
  /** The browser currently reports itself offline. */
  offline: boolean;
}

export const pwaState = $state<PwaState>({
  supported: false,
  installable: false,
  updateAvailable: false,
  offline: typeof navigator !== "undefined" ? !navigator.onLine : false,
});

/** Minimal shape of the (non-standard) install-prompt event. */
interface BeforeInstallPromptEvent extends Event {
  prompt: () => Promise<void>;
  userChoice: Promise<{ outcome: "accepted" | "dismissed" }>;
}

let deferredPrompt: BeforeInstallPromptEvent | null = null;
let waitingWorker: ServiceWorker | null = null;
let initialized = false;
let reloadOnControllerChange = false;

/** True when this Client can run (and register) the app service worker. */
export function pwaSupported(): boolean {
  if (typeof window === "undefined" || typeof navigator === "undefined") {
    return false;
  }
  if (isTauri()) return false;
  // Some environments expose the property as undefined (insecure
  // origins, embedded webviews) — `in` alone is not enough.
  if (
    !navigator.serviceWorker ||
    typeof navigator.serviceWorker.register !== "function"
  ) {
    return false;
  }
  const { hostname } = window.location;
  return (
    window.isSecureContext || hostname === "localhost" || hostname === "127.0.0.1"
  );
}

function wireRegistration(registration: ServiceWorkerRegistration): void {
  // A worker left waiting from a previous visit is an update too.
  if (registration.waiting && navigator.serviceWorker.controller) {
    waitingWorker = registration.waiting;
    pwaState.updateAvailable = true;
  }
  registration.addEventListener("updatefound", () => {
    const installing = registration.installing;
    if (!installing) return;
    installing.addEventListener("statechange", () => {
      // `installed` with an existing controller = a NEW version is
      // waiting; without a controller it is the first install.
      if (installing.state === "installed" && navigator.serviceWorker.controller) {
        waitingWorker = installing;
        pwaState.updateAvailable = true;
      }
    });
  });
  // Re-check for a newer Host bundle whenever the Client returns to
  // the foreground instead of waiting for the browser's own schedule.
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "visible") {
      void registration.update().catch(() => undefined);
    }
  });
}

/**
 * Wire install/offline listeners and (production browser bundles, or
 * `force` in tests) register `/sw.js`. Idempotent.
 */
export function initPwa(forceRegister = false): void {
  if (initialized || typeof window === "undefined") return;
  initialized = true;
  pwaState.supported = pwaSupported();

  window.addEventListener("online", () => {
    pwaState.offline = false;
  });
  window.addEventListener("offline", () => {
    pwaState.offline = true;
  });
  window.addEventListener("beforeinstallprompt", (event) => {
    event.preventDefault();
    deferredPrompt = event as BeforeInstallPromptEvent;
    pwaState.installable = true;
  });
  window.addEventListener("appinstalled", () => {
    deferredPrompt = null;
    pwaState.installable = false;
  });

  if (!pwaState.supported) return;
  if (!forceRegister && !import.meta.env.PROD) return;

  navigator.serviceWorker
    .register("/sw.js")
    .then((registration) => {
      wireRegistration(registration);
      navigator.serviceWorker.addEventListener("controllerchange", () => {
        if (!reloadOnControllerChange) return;
        reloadOnControllerChange = false;
        try {
          window.location.reload();
        } catch {
          // Navigation unavailable (embedded/test contexts): the
          // waiting worker already controls new loads.
        }
      });
    })
    .catch(() => {
      // Registration failures (older Host bundle, odd origins) leave
      // the plain browser Client untouched.
    });
}

/** Fire the deferred install prompt; resolves true when accepted. */
export async function promptInstall(): Promise<boolean> {
  const deferred = deferredPrompt;
  if (!deferred) return false;
  // The prompt event is single-use whether accepted or dismissed.
  deferredPrompt = null;
  pwaState.installable = false;
  await deferred.prompt();
  const choice = await deferred.userChoice;
  return choice.outcome === "accepted";
}

/** Activate the waiting worker, then reload under its control. */
export function applyUpdate(): void {
  if (waitingWorker) {
    reloadOnControllerChange = true;
    waitingWorker.postMessage({ type: "SKIP_WAITING" });
  } else {
    try {
      window.location.reload();
    } catch {
      // See controllerchange note above.
    }
  }
}
