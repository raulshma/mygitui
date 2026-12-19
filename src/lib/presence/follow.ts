/**
 * Follow-device navigation (Milestone 6, spec Q22 optional mode).
 *
 * Each Client normally navigates independently. With Follow enabled,
 * this Client mirrors another Client's focused repository path in the
 * same Host Session: `presence.set {focusedPath}` publishes the
 * active repo path (daemon broadcasts `presence.changed`), and a
 * subscribed follower opens that repo (`openPath`).
 *
 * Transports: browser clients ride the WsClient
 * (`__mygituiWsClient`, set by the daemon-served bundle boot in
 * `main.ts`); Tauri clients publish via `protocolRequest` and
 * subscribe on the Rust bridge's `mgp-presence-changed` event. The
 * module no-ops cleanly when neither exists. Navigation mirrors at
 * repository granularity (the active tab's checkout path), plus
 * per-file focus when the publisher reports one (`focusedFile`, the
 * active editor file).
 *
 * Loop safety: the follower ignores events naming its current path
 * and events echoing its own recent publish (the daemon broadcasts
 * presence to every attached client, including the publisher).
 */

import { listen } from "@tauri-apps/api/event";
import { isTauri } from "$lib/entry/dragdrop";
import { protocolRequest } from "$lib/ipc/hosts";
import type { MgpEvent } from "$lib/ipc/wsTransport";

/** Preference key: mirror another device's navigation when "1". */
export const FOLLOW_DEVICE_PREF_KEY = "mygitui.followDevice.enabled";

/** Minimal WsClient surface this module needs (see hosts.ts). */
export interface FollowWsClient {
  request: (
    op: string,
    params: unknown,
    sessionId?: string,
  ) => Promise<unknown>;
  onEvent: (handler: (event: MgpEvent) => void) => unknown;
}

/** The daemon-served bundle's WsClient, or null outside browser mode. */
export function getFollowWsClient(): FollowWsClient | null {
  if (typeof globalThis === "undefined") return null;
  const client = (globalThis as { __mygituiWsClient?: FollowWsClient })
    .__mygituiWsClient;
  return client ?? null;
}

function prefStorage(): Pick<Storage, "getItem" | "setItem" | "removeItem"> | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

/** Follow-device opt-in (default off — independent navigation). */
export function getFollowEnabled(): boolean {
  try {
    return prefStorage()?.getItem(FOLLOW_DEVICE_PREF_KEY) === "1";
  } catch {
    return false;
  }
}

/** Persists the follow toggle (applies to the next presence event). */
export function setFollowEnabled(on: boolean): void {
  try {
    const store = prefStorage();
    if (!store) return;
    if (on) store.setItem(FOLLOW_DEVICE_PREF_KEY, "1");
    else store.removeItem(FOLLOW_DEVICE_PREF_KEY);
  } catch {
    // Storage unavailable — the toggle simply does not persist.
  }
}

export interface FollowDecisionOpts {
  enabled: boolean;
  /** This client's current repo path (null when nothing is open). */
  currentPath: string | null;
  /** File currently focused here, when known (same-repo mirroring). */
  currentFile?: string | null;
  /** Path this client last published itself, for echo suppression. */
  lastSelfPath?: string | null;
  /** File of that publish (echo suppression is per path+file). */
  lastSelfFile?: string | null;
  /** `performance.now()`-style clock of that publish. */
  lastSelfAt?: number;
  /** Current clock reading (defaults to `performance.now()`). */
  now?: number;
}

/** What mirroring an event should do: open this repo, and focus this
 * file inside it when the publisher reported one. */
export interface FollowDecision {
  path: string;
  file: string | null;
}

/** How long after our own publish an identical echo is ignored. */
export const FOLLOW_SELF_ECHO_MS = 2_000;

/**
 * Pure decision: given a `presence.changed` event, return the repo
 * (and optional file) to open, or null to ignore it. Exported for
 * unit tests. On the current repo, only a file change mirrors.
 */
export function followDecision(
  event: Pick<MgpEvent, "kind" | "data">,
  opts: FollowDecisionOpts,
): FollowDecision | null {
  if (!opts.enabled || event.kind !== "presence.changed") return null;
  const data = event.data as
    | { focusedPath?: unknown; focusedFile?: unknown }
    | null;
  const focusedPath = data?.focusedPath;
  if (typeof focusedPath !== "string" || focusedPath === "") return null;
  const focusedFile =
    typeof data?.focusedFile === "string" && data.focusedFile !== ""
      ? data.focusedFile
      : null;
  const now = opts.now ?? performance.now();
  if (
    opts.lastSelfPath != null &&
    focusedPath === opts.lastSelfPath &&
    focusedFile === (opts.lastSelfFile ?? null) &&
    opts.lastSelfAt != null &&
    now - opts.lastSelfAt < FOLLOW_SELF_ECHO_MS
  ) {
    return null;
  }
  if (focusedPath === opts.currentPath) {
    if (focusedFile && focusedFile !== (opts.currentFile ?? null)) {
      return { path: focusedPath, file: focusedFile };
    }
    return null;
  }
  return { path: focusedPath, file: focusedFile };
}

// ---------------------------------------------------------------------------
// Publishing (throttled + deduped)
// ---------------------------------------------------------------------------

const PUBLISH_THROTTLE_MS = 250;

let lastPublishedPath: string | null = null;
let lastPublishedFile: string | null = null;
let lastPublishedHostId: string | null = null;
let lastPublishedAt = 0;
let publishTimer: ReturnType<typeof setTimeout> | null = null;
let pendingPublish: {
  sessionId: string;
  path: string;
  hostId?: string;
  file: string | null;
} | null = null;

function sendPresence(
  sessionId: string,
  path: string,
  hostId?: string,
  file?: string | null,
): void {
  lastPublishedPath = path;
  lastPublishedFile = file ?? null;
  lastPublishedHostId = hostId ?? null;
  lastPublishedAt = performance.now();
  const params = {
    sessionId,
    focusedPath: path,
    ...(file ? { focusedFile: file } : {}),
  };
  // Fire-and-forget: presence is advisory; a failed publish retries
  // naturally on the next navigation change.
  const client = getFollowWsClient();
  if (client) {
    void client.request("presence.set", params, sessionId).catch(() => {});
    return;
  }
  // Desktop/Android Tauri path: presence.set rides protocolRequest to
  // the tab's Host (the Rust event bridge delivers echoes back).
  if (isTauri() && hostId) {
    void protocolRequest(hostId, "presence.set", params, sessionId).catch(
      () => {},
    );
  }
}

/**
 * Publishes this client's focused repo path (and, when given, the
 * file focused inside it) to its Host Session (throttled 250 ms
 * trailing, identical path+file deduped). Browser clients ride the
 * WsClient; Tauri clients pass the tab's `hostId` and ride
 * `protocolRequest`. No-op without a session/transport. Safe to
 * call on every navigation change.
 */
export function publishFocusedPath(
  sessionId: string,
  path: string,
  hostId?: string,
  focusedFile?: string | null,
): void {
  if (!sessionId || !path) return;
  const file = focusedFile && focusedFile !== "" ? focusedFile : null;
  if (
    path === lastPublishedPath &&
    file === lastPublishedFile &&
    (hostId ?? null) === lastPublishedHostId &&
    pendingPublish === null
  ) {
    // Still refresh the echo-suppression clock on repeat publishes.
    lastPublishedAt = performance.now();
    return;
  }
  pendingPublish = { sessionId, path, hostId, file };
  if (publishTimer !== null) return;
  publishTimer = setTimeout(() => {
    publishTimer = null;
    const pending = pendingPublish;
    pendingPublish = null;
    if (pending) {
      sendPresence(pending.sessionId, pending.path, pending.hostId, pending.file);
    }
  }, PUBLISH_THROTTLE_MS);
}

// ---------------------------------------------------------------------------
// Subscribing
// ---------------------------------------------------------------------------

export interface FollowDeviceDeps {
  /** Opens a repo path (App.svelte's `openRepoTab`). */
  openPath: (path: string) => void | Promise<void>;
  /** This client's current repo path, read fresh per event. */
  currentPath: () => string | null;
  /** File currently focused here, when the host app knows it. */
  currentFile?: () => string | null;
  /** Focus `file` inside the repo at `repoPath` (after `openPath`). */
  openFile?: (repoPath: string, file: string) => void;
}

/**
 * Subscribes to `presence.changed` and opens the followed device's
 * repo path through `openPath` while the pref is enabled. Browser
 * clients subscribe on the WsClient; Tauri clients on the Rust event
 * bridge's `mgp-presence-changed` Tauri event. Returns an
 * unsubscribe function; no-ops when neither transport exists.
 */
export function initFollowDevice(deps: FollowDeviceDeps): () => void {
  const apply = (event: Pick<MgpEvent, "kind" | "data">): void => {
    const decision = followDecision(event, {
      enabled: getFollowEnabled(),
      currentPath: deps.currentPath(),
      currentFile: deps.currentFile?.() ?? null,
      lastSelfPath: lastPublishedPath,
      lastSelfFile: lastPublishedFile,
      lastSelfAt: lastPublishedAt,
      now: performance.now(),
    });
    if (decision === null) return;
    void deps.openPath(decision.path);
    if (decision.file) {
      // The workspace mounts async; the pending-file request queues
      // on the tab until RepoView consumes it.
      const file = decision.file;
      void Promise.resolve().then(() => deps.openFile?.(decision.path, file));
    }
  };

  const client = getFollowWsClient();
  if (client) {
    const off = client.onEvent(apply);
    return () => {
      if (typeof off === "function") off();
    };
  }

  if (isTauri()) {
    let disposed = false;
    let unlisten: (() => void) | null = null;
    void listen("mgp-presence-changed", (e) => {
      apply({
        kind: "presence.changed",
        data: e.payload as MgpEvent["data"],
      });
    })
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(() => {
        // Bridge unavailable (older Host client): follow stays inert.
      });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }

  return () => {};
}
