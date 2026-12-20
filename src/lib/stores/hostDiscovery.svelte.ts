/**
 * LAN Host discovery — the live "Nearby Hosts" list (Svelte 5 runes).
 *
 * One app-wide client of the Rust long-lived mDNS browse
 * (`host_discovery_start` / `host_discovery_stop`; events
 * `host-discovered`, `host-lost`, `host-endpoint-refreshed`,
 * `host-discovery-stopped`). The browse runs while the "Find Hosts on
 * this network" setting is on and the app is visible, and stops
 * otherwise — a phone in a pocket holds neither a multicast lock nor a
 * socket for nothing. A browse that ends on its own is stopped like any
 * other (that is what releases the lock) and retried with backoff for as
 * long as it is still wanted.
 *
 * Discovery never pairs (spec Q9): these are candidates whose identity
 * the pairing ceremony still verifies. The only thing it does to an
 * existing record is re-point a paired Host's TCP endpoint when the
 * announced fingerprint matches the paired one (Rust side);
 * `refreshedFor` lets the Hosts UI say so.
 *
 * Android 17 gates LAN access behind a runtime permission: `blocked`
 * is `"permission"` until it is granted, and `requestAccess` asks in
 * context.
 */

import {
  LAN_ACCESS_OPEN,
  lanAccess,
  openAppSettings,
  requestLanAccess,
  type LanAccess,
} from "$lib/android/lan";
import { isTauri } from "$lib/entry/dragdrop";
import {
  onDiscoveryStopped,
  onHostDiscovered,
  onHostEndpointRefreshed,
  onHostLost,
  type DiscoveredHost,
  type DiscoveryLost,
  type DiscoverySnapshot,
  type DiscoveryStopped,
  type HostEndpointRefreshedEvent,
} from "$lib/ipc/client";
import { hostDiscoveryStart, hostDiscoveryStop } from "$lib/ipc/hosts";

/**
 * Waits before restarting a browse that ended on its own (mDNS socket
 * gone, daemon died). The first attempts come soon — a flaky socket is
 * the common case — then it settles on a slow keep-trying.
 */
export const DISCOVERY_RETRY_DELAYS_MS: readonly number[] = [5_000, 15_000, 60_000];

/** The platform's local-network permission stands between wanted and running. */
export type DiscoveryBlock = "permission";

/** Injected so tests drive the store without Tauri. */
export interface HostDiscoveryDeps {
  /** The Host commands exist (Tauri desktop/Android). */
  available: boolean;
  start(): Promise<DiscoverySnapshot>;
  stop(): Promise<void>;
  onDiscovered(cb: (host: DiscoveredHost) => void): Promise<() => void>;
  onLost(cb: (event: DiscoveryLost) => void): Promise<() => void>;
  onEndpointRefreshed(cb: (event: HostEndpointRefreshedEvent) => void): Promise<() => void>;
  onStopped(cb: (event: DiscoveryStopped) => void): Promise<() => void>;
  lanAccess(): Promise<LanAccess>;
  requestLanAccess(): Promise<LanAccess>;
  openAppSettings(): Promise<boolean>;
  /** True while the document is hidden (`document.hidden`). */
  isHidden?(): boolean;
  /** Registers a visibility listener; returns its disposer. */
  onVisibilityChange?(cb: () => void): () => void;
}

function documentHidden(): boolean {
  return typeof document !== "undefined" && document.hidden;
}

function onDocumentVisibility(cb: () => void): () => void {
  document.addEventListener("visibilitychange", cb);
  return () => document.removeEventListener("visibilitychange", cb);
}

function tauriDeps(): HostDiscoveryDeps {
  return {
    available: isTauri(),
    start: hostDiscoveryStart,
    stop: hostDiscoveryStop,
    onDiscovered: onHostDiscovered,
    onLost: onHostLost,
    onEndpointRefreshed: onHostEndpointRefreshed,
    onStopped: onDiscoveryStopped,
    lanAccess,
    requestLanAccess,
    openAppSettings,
    isHidden: documentHidden,
    onVisibilityChange: onDocumentVisibility,
  };
}

function compareHosts(a: DiscoveredHost, b: DiscoveredHost): number {
  return (
    a.display_name.localeCompare(b.display_name) || a.host_id.localeCompare(b.host_id)
  );
}

/** Inserts or replaces by host id, keeping display-name order (pure). */
export function upsertDiscovered(
  hosts: readonly DiscoveredHost[],
  host: DiscoveredHost,
): DiscoveredHost[] {
  const next = hosts.filter((h) => h.host_id !== host.host_id);
  next.push(host);
  next.sort(compareHosts);
  return next;
}

function errorMessage(err: unknown, fallback: string): string {
  return err instanceof Error && err.message ? err.message : fallback;
}

export class HostDiscoveryStore {
  #deps: HostDiscoveryDeps;
  #hosts = $state<DiscoveredHost[]>([]);
  #watching = $state(false);
  #access = $state<LanAccess>({ ...LAN_ACCESS_OPEN });
  #error = $state<string | null>(null);
  #refreshed = $state<Record<string, { address: string; port: number }>>({});
  #wanted = false;
  #hidden: boolean;
  /** The Rust browse was asked to run and not yet asked to stop. */
  #engaged = false;
  #restart = false;
  #listening = false;
  #unlisten: Array<() => void> = [];
  /** Serializes start/stop passes; each pass reads the current intent. */
  #queue: Promise<unknown> = Promise.resolve();
  #retries = 0;
  #retryTimer: ReturnType<typeof setTimeout> | null = null;
  /** The stop behind a browse that ended on its own, while it is in flight. */
  #releasing: Promise<void> = Promise.resolve();
  #disposeVisibility: (() => void) | null = null;

  constructor(deps: HostDiscoveryDeps = tauriDeps()) {
    this.#deps = deps;
    this.#hidden = deps.isHidden?.() ?? false;
    this.#disposeVisibility =
      deps.onVisibilityChange?.(() => this.setHidden(this.#deps.isHidden?.() ?? false)) ?? null;
  }

  /** Hosts answered so far, by display name. */
  get hosts(): readonly DiscoveredHost[] {
    return this.#hosts;
  }

  /** A browse is running. */
  get watching(): boolean {
    return this.#watching;
  }

  /** A browse is running but nothing answered yet. */
  get looking(): boolean {
    return this.#watching && this.#hosts.length === 0;
  }

  /** The "Find Hosts on this network" setting (what the app wants). */
  get enabled(): boolean {
    return this.#wanted;
  }

  /** Latest known local-network access state. */
  get access(): LanAccess {
    return this.#access;
  }

  /** Why a wanted browse is not running, when a platform gate is the cause. */
  get blocked(): DiscoveryBlock | null {
    const denied = this.#access.required && !this.#access.granted;
    return this.#wanted && !this.#hidden && denied ? "permission" : null;
  }

  /** Why the last browse is not running (a failed start or an end not asked for). */
  get error(): string | null {
    return this.#error;
  }

  /** The endpoint a paired Host was re-pointed at this session, if any. */
  refreshedFor(hostId: string): { address: string; port: number } | undefined {
    return this.#refreshed[hostId];
  }

  /** The app wants nearby Hosts (the setting); idempotent. */
  setWanted(on: boolean): void {
    if (this.#wanted === on) return;
    this.#wanted = on;
    this.#enqueue();
  }

  /** The app went to the background or came back; idempotent. */
  setHidden(hidden: boolean): void {
    if (this.#hidden === hidden) return;
    this.#hidden = hidden;
    this.#enqueue();
  }

  /**
   * Shows the platform's local-network prompt (Android 17). Resolves
   * `true` once access is granted — the browse starts on its own.
   */
  async requestAccess(): Promise<boolean> {
    this.#access = await this.#deps.requestLanAccess();
    if (this.#access.granted) this.#enqueue();
    return this.#access.granted;
  }

  /** Opens the system settings page, for a denial the prompt no longer covers. */
  openSettings(): Promise<boolean> {
    return this.#deps.openAppSettings();
  }

  /** Stops and restarts the browse: fresh mDNS queries for "Scan again". */
  rescan(): void {
    this.#restart = true;
    this.#enqueue();
  }

  /** Drops the subscriptions and any pending retry (tests, teardown). */
  dispose(): void {
    this.#clearRetry();
    this.#disposeVisibility?.();
    this.#disposeVisibility = null;
    for (const unlisten of this.#unlisten) unlisten();
    this.#unlisten = [];
    this.#listening = false;
  }

  #enqueue(): void {
    this.#queue = this.#queue.then(() => this.#pass()).catch(() => {
      // A pass reports its own failures into `error`; nothing else to do.
    });
  }

  /**
   * One reconcile step: brings the Rust browse in line with the current
   * intent (setting, visibility, access).
   */
  async #pass(): Promise<void> {
    const run = this.#deps.available && this.#wanted && !this.#hidden;
    if (!run) {
      await this.#halt();
      return;
    }
    this.#access = await this.#deps.lanAccess();
    if (!this.#access.granted) {
      // Browsing behind a denied permission only burns a socket: wait
      // for the prompt instead.
      await this.#halt();
      return;
    }
    if (this.#restart) {
      this.#restart = false;
      await this.#halt();
    }
    if (this.#engaged) return;
    // A browse that ended on its own is being stopped behind (the stop
    // is what releases what it held on the platform): let that land
    // first, or it would stop the browse started here.
    await this.#releasing;
    await this.#listen();
    this.#hosts = [];
    this.#refreshed = {};
    this.#error = null;
    this.#engaged = true;
    try {
      const snapshot = await this.#deps.start();
      this.#watching = snapshot.watching;
      this.#error = snapshot.error;
      // The list is event-driven; a browse that was already running
      // hands over what it has, which arrives here rather than as events.
      if (snapshot.hosts.length > 0 && this.#hosts.length === 0) {
        this.#hosts = [...snapshot.hosts].sort(compareHosts);
      }
      if (snapshot.watching) {
        this.#clearRetry();
      } else {
        this.#fail();
        await this.#release();
      }
    } catch (err) {
      this.#fail(errorMessage(err, "Discovery could not start"));
      await this.#release();
    }
  }

  /** Brings the Rust browse to a stop and clears what it found. */
  async #halt(): Promise<void> {
    this.#clearRetry();
    this.#hosts = [];
    this.#watching = false;
    this.#refreshed = {};
    // Not running by request is not a failure, whatever came before.
    this.#error = null;
    if (!this.#engaged) return;
    this.#engaged = false;
    await this.#release();
  }

  /**
   * Asks the Rust side to stop. Idempotent, and what the browse holds
   * on the platform (Android's multicast lock) is released by.
   */
  async #release(): Promise<void> {
    try {
      await this.#deps.stop();
    } catch {
      // The browse is over either way; nothing is left running for us.
    }
  }

  /** A browse that should be running is not: say why, try again later. */
  #fail(message?: string): void {
    this.#engaged = false;
    this.#watching = false;
    this.#hosts = [];
    this.#error = message ?? "Discovery stopped unexpectedly";
    // The counter only resets on a browse that came up, so each attempt
    // in a row waits longer than the last.
    this.#scheduleRetry();
  }

  #scheduleRetry(): void {
    if (this.#retryTimer !== null) return;
    const delay =
      DISCOVERY_RETRY_DELAYS_MS[Math.min(this.#retries, DISCOVERY_RETRY_DELAYS_MS.length - 1)];
    this.#retries += 1;
    this.#retryTimer = setTimeout(() => {
      this.#retryTimer = null;
      this.#enqueue();
    }, delay);
  }

  /** Drops any pending retry and starts the backoff over. */
  #clearRetry(): void {
    if (this.#retryTimer !== null) clearTimeout(this.#retryTimer);
    this.#retryTimer = null;
    this.#retries = 0;
  }

  async #listen(): Promise<void> {
    if (this.#listening) return;
    this.#listening = true;
    const unlisten = await Promise.all([
      this.#deps.onDiscovered((host) => {
        // Only a browse we believe is running owns the list; a session
        // that was stopped may still have its last events in flight.
        if (this.#engaged) this.#hosts = upsertDiscovered(this.#hosts, host);
      }),
      this.#deps.onLost(({ host_id }) => {
        if (!this.#engaged) return;
        this.#hosts = this.#hosts.filter((h) => h.host_id !== host_id);
      }),
      this.#deps.onEndpointRefreshed(({ host_id, address, port }) => {
        if (!this.#engaged) return;
        this.#refreshed = { ...this.#refreshed, [host_id]: { address, port } };
      }),
      this.#deps.onStopped((event) => {
        if (!this.#engaged) return;
        this.#fail(typeof event.error === "string" && event.error ? event.error : undefined);
        // The browse is over on its own, but what it held on the platform
        // is released by `stop`: ask now, and let the next start wait for it.
        this.#releasing = this.#release();
      }),
    ]);
    this.#unlisten = unlisten.filter((fn): fn is () => void => typeof fn === "function");
  }
}

/** App-wide discovery singleton. */
export const hostDiscovery = new HostDiscoveryStore();
