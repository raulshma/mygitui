/**
 * Host resources + pressure store (ADR 0010): the footer chip's single
 * data source. Polls the sessionless `host.resources` daemon op for
 * ONE Host at a time — the one serving the active Tab's Checkout, or
 * the Local Host when no Tab is active — on a 15 s PollScheduler lane
 * (the daemon samples internally every 5 s).
 *
 * Contract (grilling Q6): a failed fetch *clears* the numbers — a
 * disconnected Host's last sample is stale, never current — and the
 * previous Host's numbers are dropped the moment the target changes,
 * so one Host's figures can never render under another's name. Legacy
 * Device targets poll a bounded SSH probe instead (no daemon exists to
 * ask `host.resources`; `device_perf_sample` returns the same shape).
 *
 * Dismissals (Q5) persist per Host+kind: episode-scoped ("until it
 * clears", keyed by the daemon's `severeSince` stamp, so a new episode
 * re-warns) or timed (1 hour / until tomorrow). Dismissing suppresses
 * the severe tone + explanations only — the numbers always stay.
 */

import {
  devicePerfSample,
  hostEnsureLocal,
  hostLocalStatus,
  hostResources as fetchHostResources,
} from "$lib/ipc/hosts";
import type {
  HostResources,
  PressureKind,
  PressureLevel,
} from "$lib/ipc/hosts";
import { isTauri } from "$lib/entry/dragdrop";
import { pollScheduler, PollScheduler } from "$lib/stores/pollScheduler.svelte";
import { describeError } from "$lib/errors";

/** Client poll cadence for `host.resources` (daemon samples at 5 s). */
export const HOST_RESOURCES_INTERVAL_MS = 15_000;
/** localStorage key for pressure dismissals. */
export const HOST_PRESSURE_DISMISSALS_KEY = "mygitui.host-pressure-dismissals.v1";

export const PRESSURE_KINDS: readonly PressureKind[] = ["cpu", "memory", "io", "disk"];

/** The Host (or legacy Device) the footer chip currently describes. */
export interface HostTarget {
  /** Stable identity for lane keying (kind + host + path). */
  key: string;
  kind: "host" | "device";
  /** Paired/Local Host id; `null` while the Local Host id is unresolved. */
  hostId: string | null;
  /** Legacy Device id for `device` targets (perf is probed over SSH). */
  deviceId: string | null;
  /** Checkout path on that Host (headline storage volume selector). */
  path: string | null;
  label: string;
}

/** Minimal tab shape the resolver reads (structural, test-friendly). */
export interface HostTargetTab {
  deviceId: string | null;
  hostId?: string | null;
  checkoutPath?: string | null;
  root: string;
}

/**
 * Resolve the footer chip's Host from the active Tab (pure):
 * - legacy Device tab → device target (polled via the SSH perf probe);
 * - paired-Host tab → that Host;
 * - plain local tab / no tab → Local Host (`localHostId` once resolved).
 */
export function resolveHostTarget(input: {
  tab: HostTargetTab | null;
  localHostId: string | null;
  localLabel: string;
  labels: Record<string, string>;
  deviceLabel: string | null;
}): HostTarget {
  const { tab, localHostId, localLabel, labels, deviceLabel } = input;
  if (tab?.deviceId) {
    return {
      key: `device:${tab.deviceId}`,
      kind: "device",
      hostId: null,
      deviceId: tab.deviceId,
      path: tab.checkoutPath ?? tab.root,
      label: deviceLabel ?? tab.deviceId,
    };
  }
  const hostId = tab?.hostId ?? localHostId;
  const path = tab ? (tab.checkoutPath ?? tab.root) : null;
  let label: string;
  if (hostId !== null && labels[hostId]) {
    label = labels[hostId];
  } else if (hostId !== null && hostId === localHostId) {
    label = localLabel || "Local Host";
  } else if (hostId !== null) {
    label = hostId;
  } else {
    label = "Local Host";
  }
  return {
    key: `host:${hostId ?? "unresolved"}:${path ?? ""}`,
    kind: "host",
    hostId,
    deviceId: null,
    path,
    label,
  };
}

// -- formatting (pure) ---------------------------------------------------------

export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return "—";
  const units = ["B", "KiB", "MiB", "GiB", "TiB"] as const;
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  if (unit === 0) return `${Math.round(value)} B`;
  const text = value >= 100 ? String(Math.round(value)) : value.toFixed(1).replace(/\.0$/, "");
  return `${text} ${units[unit]}`;
}

export function formatCpuPercent(cpuPercent: number | null): string {
  if (cpuPercent === null || !Number.isFinite(cpuPercent)) return "—";
  return `${Math.round(cpuPercent)}%`;
}

export function memoryText(resources: HostResources): string {
  return `${formatBytes(resources.memoryUsedBytes)} / ${formatBytes(resources.memoryTotalBytes)}`;
}

export function storageText(resources: HostResources): string {
  return resources.storage !== null ? `${formatBytes(resources.storage.freeBytes)} free` : "—";
}

/** One-line chip summary (segments render from the same helpers). */
export function chipText(resources: HostResources, label: string): string {
  return `${label} · CPU ${formatCpuPercent(resources.cpuPercent)} · RAM ${memoryText(resources)} · Disk ${storageText(resources)}`;
}

// -- pressure helpers (pure) -----------------------------------------------------

export function levelOf(resources: HostResources, kind: PressureKind): PressureLevel {
  return resources.pressure[kind];
}

export function severeSinceOf(resources: HostResources, kind: PressureKind): number | null {
  switch (kind) {
    case "cpu":
      return resources.pressure.cpuSevereSinceMs;
    case "memory":
      return resources.pressure.memorySevereSinceMs;
    case "io":
      return resources.pressure.ioSevereSinceMs;
    case "disk":
      return resources.pressure.diskSevereSinceMs;
  }
}

/** One dismissal: episode-scoped (`episodeMs`) or timed (`untilMs`). */
export interface PressureDismissal {
  episodeMs: number | null;
  untilMs: number | null;
}

export function dismissalKey(hostKey: string, kind: PressureKind): string {
  return `${hostKey}:${kind}`;
}

export function isDismissed(
  dismissals: Record<string, PressureDismissal>,
  hostKey: string,
  kind: PressureKind,
  severeSinceMs: number | null,
  nowMs: number,
): boolean {
  const record = dismissals[dismissalKey(hostKey, kind)];
  if (!record) return false;
  if (record.episodeMs !== null && severeSinceMs !== null && record.episodeMs === severeSinceMs) {
    return true;
  }
  return record.untilMs !== null && record.untilMs > nowMs;
}

/** Severe kinds the chip should warn on (dismissals honored). */
export function visibleSevereKinds(
  resources: HostResources | null,
  hostKey: string,
  dismissals: Record<string, PressureDismissal>,
  nowMs: number,
): PressureKind[] {
  if (resources === null) return [];
  return PRESSURE_KINDS.filter(
    (kind) =>
      resources.pressure[kind] === "severe" &&
      !isDismissed(dismissals, hostKey, kind, severeSinceOf(resources, kind), nowMs),
  );
}

export function elevatedKinds(resources: HostResources | null): PressureKind[] {
  if (resources === null) return [];
  return PRESSURE_KINDS.filter((kind) => resources.pressure[kind] === "elevated");
}

// -- dismissal persistence -------------------------------------------------------

/** Minimal storage surface (injectable in tests). */
export interface DismissalStorage {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
}

function defaultStorage(): DismissalStorage | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

/** Parse persisted dismissals defensively (shape-checked loosely). */
export function parseDismissals(raw: string | null): Record<string, PressureDismissal> {
  if (!raw) return {};
  try {
    const parsed: unknown = JSON.parse(raw);
    if (typeof parsed !== "object" || parsed === null) return {};
    const out: Record<string, PressureDismissal> = {};
    for (const [key, value] of Object.entries(parsed as Record<string, unknown>)) {
      if (typeof value !== "object" || value === null) continue;
      const record = value as Partial<PressureDismissal>;
      out[key] = {
        episodeMs: typeof record.episodeMs === "number" ? record.episodeMs : null,
        untilMs: typeof record.untilMs === "number" ? record.untilMs : null,
      };
    }
    return out;
  } catch {
    return {};
  }
}

/** Next local midnight (the "Until tomorrow" horizon). */
export function untilTomorrowMs(nowMs: number): number {
  const date = new Date(nowMs);
  date.setHours(24, 0, 0, 0);
  return date.getTime();
}

// -- store -----------------------------------------------------------------------

export type HostResourcesFetcher = (
  hostId: string,
  path: string | null,
) => Promise<HostResources>;

export type DevicePerfFetcher = (
  deviceId: string,
  path: string | null,
) => Promise<HostResources>;

export interface HostResourcesDeps {
  fetcher?: HostResourcesFetcher;
  deviceFetcher?: DevicePerfFetcher;
  localStatusFetcher?: () => Promise<{ host_id: string; display_name: string }>;
  /** Ensures the Local Host daemon actually runs before the first poll. */
  ensureLocalStarter?: () => Promise<unknown>;
  scheduler?: PollScheduler;
  storage?: DismissalStorage | null;
  now?: () => number;
}

export class HostResourcesStore {
  /** Current poll target (`null` = chip hidden / feature off). */
  target: HostTarget | null = $state(null);
  /** Latest sample for `target`; cleared on switch and on failure. */
  resources: HostResources | null = $state(null);
  /** Last fetch failure text (`null` while healthy). */
  error: string | null = $state(null);
  fetching: boolean = $state(false);
  /** Resolved Local Host id/label (desktop; browser needs neither). */
  localHostId: string | null = $state(null);
  localLabel: string = $state("");
  dismissals: Record<string, PressureDismissal> = $state({});

  /** Fetch seam (tests assign; production is the `host.resources` op). */
  fetcher: HostResourcesFetcher;
  /** Legacy-Device perf seam (production: SSH probe `device_perf_sample`). */
  deviceFetcher: DevicePerfFetcher;
  readonly #localStatusFetcher: () => Promise<{ host_id: string; display_name: string }>;
  readonly #ensureLocalStarter: () => Promise<unknown>;
  readonly #scheduler: PollScheduler;
  readonly #storage: DismissalStorage | null;
  readonly #now: () => number;
  #laneKey: string | null = null;
  #localPromise: Promise<void> | null = null;

  constructor(deps: HostResourcesDeps = {}) {
    this.fetcher = deps.fetcher ?? ((hostId, path) => fetchHostResources(hostId, path));
    this.deviceFetcher =
      deps.deviceFetcher ?? ((deviceId, path) => devicePerfSample(deviceId, path));
    this.#localStatusFetcher = deps.localStatusFetcher ?? (() => hostLocalStatus());
    this.#ensureLocalStarter =
      deps.ensureLocalStarter ??
      (async () => {
        if (!isTauri()) return null;
        return hostEnsureLocal(true);
      });
    this.#scheduler = deps.scheduler ?? pollScheduler;
    this.#storage = deps.storage === undefined ? defaultStorage() : deps.storage;
    this.#now = deps.now ?? (() => Date.now());
    try {
      this.dismissals = parseDismissals(this.#storage?.getItem(HOST_PRESSURE_DISMISSALS_KEY) ?? null);
    } catch {
      this.dismissals = {};
    }
  }

  /** Host identity key for dismissals (Local Host fallback when unresolved). */
  get hostKey(): string {
    return this.target?.hostId ?? "local";
  }

  /** Resolve + cache the Local Host id/label once (desktop path). */
  ensureLocalHost(): void {
    if (this.localHostId !== null || this.#localPromise !== null) return;
    this.#localPromise = (async () => {
      try {
        // `host_local_status` only reads the identity file — without this
        // the first poll hits a daemon that may never have been started
        // (boot ensure is fire-and-forget and its failure is swallowed),
        // and the chip reads "unavailable" forever. Ensure-or-spawn the
        // daemon first; failures still surface via the poll error.
        await this.#ensureLocalStarter().catch(() => null);
        const status = await this.#localStatusFetcher();
        this.localHostId = status.host_id;
        this.localLabel = status.display_name || "Local Host";
      } catch {
        // Unresolved stays unresolved; the chip reads "Local Host" and
        // the next sync retries (promise cleared below).
      } finally {
        this.#localPromise = null;
      }
    })();
  }

  /**
   * Point the store at a target (called from the StatusBar effect on
   * every relevant change). A changed Host key drops the old Host's
   * numbers immediately and registers a fresh 15 s lane; Device
   * targets and the disabled feature register nothing.
   */
  sync(target: HostTarget | null, enabled: boolean): void {
    // Legacy Device targets poll through the SSH perf probe
    // (`device_perf_sample`) — live numbers over the device session
    // instead of a permanent "perf unavailable" (there is no daemon to
    // ask `host.resources`, but the session can run one bounded probe).
    // Desktop Host targets must have a real Host id; a browser Client's
    // single daemon connection makes the id unnecessary. Device targets
    // need their deviceId (the SSH probe's key).
    const want: HostTarget | null =
      enabled && target !== null
        ? target.kind === "device"
          ? target.deviceId !== null
            ? target
            : null
          : target.hostId !== null || !isTauri()
            ? target
            : null
        : null;
    if (want === null) {
      this.#stopLane();
      this.target = null;
      this.resources = null;
      this.error = null;
      return;
    }
    this.target = want;
    const key = `host-resources:${want.key}`;
    if (this.#laneKey === key) return;
    this.#stopLane();
    this.resources = null;
    this.error = null;
    this.#laneKey = key;
    this.#scheduler.register(key, {
      intervalMs: HOST_RESOURCES_INTERVAL_MS,
      work: () => this.#fetch(),
    });
    void this.#fetch().catch(() => {});
  }

  /** Immediate fetch (popover refresh); lane backoff applies on failure. */
  async refresh(): Promise<void> {
    if (this.#laneKey !== null) {
      await this.#scheduler.refresh(this.#laneKey);
    } else {
      await this.#fetch().catch(() => {});
    }
  }

  async #fetch(): Promise<void> {
    const target = this.target;
    if (target === null) return;
    this.fetching = true;
    try {
      const resources =
        target.kind === "device"
          ? await this.deviceFetcher(target.deviceId ?? "", target.path)
          : await this.fetcher(target.hostId ?? "", target.path);
      if (this.target?.key !== target.key) return; // switched mid-flight
      this.resources = resources;
      this.error = null;
    } catch (err) {
      if (this.target?.key !== target.key) return;
      // Offline contract: numbers removed, never stale (Q6).
      this.resources = null;
      this.error = describeError(err);
      throw err; // the PollScheduler lane backs off
    } finally {
      this.fetching = false;
    }
  }

  #stopLane(): void {
    if (this.#laneKey !== null) {
      this.#scheduler.unregister(this.#laneKey);
      this.#laneKey = null;
    }
  }

  // -- dismissals --------------------------------------------------------------

  /** Severe kinds currently warning (level severe + not dismissed). */
  severeKinds(): PressureKind[] {
    return visibleSevereKinds(this.resources, this.hostKey, this.dismissals, this.#now());
  }

  /** Whether `kind`'s current severe episode is dismissed. */
  isKindDismissed(kind: PressureKind): boolean {
    if (this.resources === null) return false;
    return isDismissed(
      this.dismissals,
      this.hostKey,
      kind,
      severeSinceOf(this.resources, kind),
      this.#now(),
    );
  }

  /**
   * Dismiss every currently-severe kind (the popover's single row):
   * `episode` = until it clears, `hour` = +1 h, `tomorrow` = midnight.
   */
  dismissSevere(mode: "episode" | "hour" | "tomorrow"): void {
    if (this.resources === null) return;
    const now = this.#now();
    const next: Record<string, PressureDismissal> = { ...this.dismissals };
    for (const kind of PRESSURE_KINDS) {
      if (this.resources.pressure[kind] !== "severe") continue;
      const key = dismissalKey(this.hostKey, kind);
      if (mode === "episode") {
        next[key] = { episodeMs: severeSinceOf(this.resources, kind), untilMs: null };
      } else if (mode === "hour") {
        next[key] = { episodeMs: null, untilMs: now + 3_600_000 };
      } else {
        next[key] = { episodeMs: null, untilMs: untilTomorrowMs(now) };
      }
    }
    this.dismissals = next;
    try {
      this.#storage?.setItem(HOST_PRESSURE_DISMISSALS_KEY, JSON.stringify(next));
    } catch {
      // Storage unavailable: in-memory dismissals still apply.
    }
  }
}

/** The application-wide Host resources store (StatusBar-owned). */
export const hostResources = new HostResourcesStore();
