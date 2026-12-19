/**
 * First-launch argv + deep-link entry (M12).
 *
 * Two open paths converge on the same `openPath` callback (App.svelte passes
 * its `openRepoTab` — the same function the single-instance `cli-args`
 * listener uses):
 *
 *   1. First-launch argv — `cliArgsInitial` serves the args captured by the
 *      backend at process start (`mygitui <path>`); the FIRST path that
 *      opens successfully wins (later candidates are fallbacks, not extra
 *      tabs).
 *   2. Deep links — `mygitui://open?path=<abs>` via the tauri deep-link
 *      plugin's `onOpenUrl` (URL-decoded; every URL's path opens).
 *
 * Everything is wrapped in try/catch and no-ops outside a Tauri webview:
 * the module never throws, and a failed open (missing folder, bad URL) is
 * swallowed after reporting through the normal open-path error handling.
 *
 * A module-level `opened` set guards double-opens of the same path per
 * session (deep links can repeat; `openTab` itself dedupes by root, but the
 * guard also keeps duplicate argv/deep-link races quiet).
 */

import { isTauri } from "$lib/entry/dragdrop";
import { cliArgsInitial } from "$lib/ipc/client";

/** Paths already opened (or being opened) this session — dedupe guard. */
const opened = new Set<string>();

/** Opens a session-guarded path through `openPath`; false when rejected. */
async function openOnce(
  path: string,
  openPath: (p: string) => Promise<void> | void,
): Promise<boolean> {
  if (path === "" || opened.has(path)) return false;
  opened.add(path);
  try {
    await openPath(path);
    return true;
  } catch (err) {
    // Let the owner's open-path handling surface the failure (App.svelte
    // toasts it), then release the guard so a corrected retry can pass.
    opened.delete(path);
    throw err;
  }
}

/**
 * Parses a deep-link URL (`mygitui://open?path=<abs>`) into the path, or
 * `null` for anything else (wrong scheme, missing/blank path, bad URL).
 */
export function pathFromDeepLink(url: string): string | null {
  try {
    const parsed = new URL(url);
    if (parsed.protocol !== "mygitui:") return null;
    // searchParams decodes percent-encoding (URL-encoded Windows paths).
    const path = parsed.searchParams.get("path");
    return path !== null && path.trim() !== "" ? path : null;
  } catch {
    return null;
  }
}

/** A routed `mygitui://` URL (Milestone 5 native surfaces). */
export type DeepLinkRoute =
  | { kind: "open"; path: string }
  | { kind: "pair"; url: string }
  | { kind: "shortcut"; name: "resume" | "terminal" | "ai" }
  | { kind: "share"; text: string; files: string[] };

/** Side-effect handlers for non-`open` routes (provided by App.svelte). */
export interface DeepLinkHandlers {
  /** `mygitui://pair?…` QR-pairing payload (validated again on use). */
  onPair?: (url: string) => void;
  /** Launcher shortcut intents (`mygitui://shortcut/<name>`). */
  onShortcut?: (name: "resume" | "terminal" | "ai") => void;
  /**
   * System share-sheet payloads, forwarded by MainActivity as
   * `mygitui://share` (`files` are absolute cache paths the Kotlin
   * side already copied the shared URIs into).
   */
  onShare?: (share: { text: string; files: string[] }) => void;
}

/**
 * Routes a deep-link URL by host: `open` (path param), `pair` (QR
 * payload, passed through verbatim), `shortcut/<name>` (launcher
 * shortcuts), `share` (text + repeated `file` cache paths from the
 * Android share sheet). Anything else — wrong scheme, unknown
 * host/shortcut, blank open path — is `null`.
 */
export function routeFromDeepLink(url: string): DeepLinkRoute | null {
  try {
    const parsed = new URL(url);
    if (parsed.protocol !== "mygitui:") return null;
    switch (parsed.host) {
      case "open": {
        const path = parsed.searchParams.get("path");
        return path !== null && path.trim() !== "" ? { kind: "open", path } : null;
      }
      case "pair":
        return { kind: "pair", url };
      case "shortcut": {
        const name = parsed.pathname.replace(/^\//, "");
        return name === "resume" || name === "terminal" || name === "ai"
          ? { kind: "shortcut", name }
          : null;
      }
      case "share": {
        const text = parsed.searchParams.get("text") ?? "";
        const files = parsed.searchParams.getAll("file").filter((f) => f !== "");
        return text !== "" || files.length > 0 ? { kind: "share", text, files } : null;
      }
      default:
        return null;
    }
  } catch {
    return null;
  }
}

/**
 * Installs the first-launch argv consumer and (inside Tauri) the deep-link
 * listener. Call once from App.svelte's `onMount`, next to the existing
 * `cli-args` (second-launch) listener.
 */
export async function initDeepLinks(
  openPath: (p: string) => Promise<void> | void,
  handlers: DeepLinkHandlers = {},
): Promise<void> {
  // (a) First-launch argv: open the first path that opens successfully.
  try {
    const args = await cliArgsInitial();
    for (const arg of args) {
      try {
        if (await openOnce(arg, openPath)) break;
      } catch {
        // Unopenable candidate — try the next one.
      }
    }
  } catch {
    // cli args are best-effort (non-Tauri resolves [] anyway).
  }

  // (b) Deep links: mygitui://open?path=<abs> plus the Milestone 5
  // pair/shortcut/share routes. Non-open routes dedupe on the exact
  // URL (the plugin replays the cold-start intent via getCurrent()
  // below AND may also deliver it live; opens dedupe via `opened`).
  if (!isTauri()) return;
  const routedNonOpen = new Set<string>();
  const route = (url: string): void => {
    const parsed = routeFromDeepLink(url);
    if (parsed === null) return;
    if (parsed.kind === "open") {
      void openOnce(parsed.path, openPath).catch(() => {
        // Surface via the owner's error path only; never crash the handler.
      });
      return;
    }
    if (routedNonOpen.has(url)) return;
    routedNonOpen.add(url);
    try {
      if (parsed.kind === "pair") handlers.onPair?.(parsed.url);
      else if (parsed.kind === "shortcut") handlers.onShortcut?.(parsed.name);
      else handlers.onShare?.({ text: parsed.text, files: parsed.files });
    } catch {
      // A handler failure must never take the listener down.
    }
  };
  try {
    const { onOpenUrl, getCurrent } = await import("@tauri-apps/plugin-deep-link");
    await onOpenUrl((urls) => {
      for (const url of urls) route(url);
    });
    // Cold start (Android shortcut/share/pair intents): the launch URL
    // predates the listener, so replay it via getCurrent().
    try {
      const current = await getCurrent();
      if (current) for (const url of current) route(url);
    } catch {
      // No cold-start URL (or an older plugin build) — live events remain.
    }
  } catch {
    // Plugin missing / registration failed — deep links stay off.
  }
}
