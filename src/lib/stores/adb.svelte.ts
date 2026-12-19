/**
 * ADB store — the native mini-mode engine session for the footer Android
 * menu (adb_helper mini parity on mygitui seams).
 *
 * Resource posture (the load-bearing design constraint):
 * - The backend snapshot is wire-first (warm polls spawn nothing; see
 *   `src-tauri/src/adb.rs`), and this store polls it through a
 *   PollScheduler lane ONLY while the menu is open (`startPolling` /
 *   `stopPolling` from the chip's open effect, 2 s cadence — hidden
 *   pause + backoff are the scheduler's, manual scans bypass hidden
 *   via `scheduler.refresh`; adb_helper polls its whole-app engine at
 *   500 ms, a popover here polls only while visible, and the footer
 *   chip shows the last snapshot for free).
 * - Logcat and deploy stream through the EXISTING action runner
 *   (coalesced output, 5k-line cap, cancel, run history) instead of a
 *   second streaming lane: logcat is `adb -s <serial> logcat -v
 *   threadtime` as a long-running action in a local tab's repo, deploy
 *   is the detected Android `installDebug` script with `ANDROID_SERIAL`
 *   pinned to the selected target.
 * - The selected target persists (plain localStorage, the HostsPanel
 *   proxy-flag precedent) so reopening the menu lands on the same device.
 *
 * Backend access goes through the injectable client surface below
 * (mocked in tests). Every op records a backend history entry; the
 * store refetches history after ops (on-demand, never polled).
 */

import {
  adbConnect,
  adbDaemonKill,
  adbDaemonRestart,
  adbDaemonStart,
  adbHistory,
  adbPair,
  adbPromptRsa,
  adbReboot,
  adbScrcpyStart,
  adbScrcpyStop,
  adbSnapshot,
  adbTcpip,
} from "$lib/ipc/client";
import type {
  AdbCommandResult,
  AdbHistoryEntry,
  AdbSnapshot,
  AdbTarget,
  ProjectInfo,
  ProjectScript,
} from "$lib/ipc/types";
import { hostAdbClient } from "$lib/ipc/hosts";
import { actionsStore, type ActionDef } from "$lib/stores/actions.svelte";
import { projectsStore } from "$lib/stores/projects.svelte";
import { tabStore } from "$lib/stores/tabs.svelte";
import { emitUiEvent } from "$lib/palette/events";
import { describeError } from "$lib/errors";
import { toast } from "$lib/toast";
import {
  loadVersioned,
  writeEnvelope,
  type StorageLike,
} from "$lib/state/persist";
import { pollScheduler, type PollScheduler } from "./pollScheduler.svelte";

/** Poll cadence while the menu is open (closed = zero adb traffic). */
export const ADB_POLL_MS = 2_000;

/** PollScheduler lane key for the open-menu snapshot poll. */
export const ADB_LANE_KEY = "adb:menu";

/**
 * Backstop bounds on backend calls. The Rust lanes are internally
 * timeout-capped (snapshot wire+getprop < ~5 s; ops ≤ the 20 s pair
 * cap), so these only fire if a backend call itself wedges — without
 * them a hung call would pin its busy flag and stall the poll lane's
 * serial runner forever (the menu stayed dead until an app reload).
 */
export const ADB_SNAPSHOT_TIMEOUT_MS = 10_000;
export const ADB_OP_TIMEOUT_MS = 30_000;

/** Rejects `promise` when `ms` elapses first; timer cleared on settle. */
function withTimeout<T>(promise: Promise<T>, ms: number, label: string): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const timer = setTimeout(
      () => reject(new Error(`${label} timed out after ${ms}ms`)),
      ms,
    );
    promise.then(
      (value) => {
        clearTimeout(timer);
        resolve(value);
      },
      (err) => {
        clearTimeout(timer);
        reject(err);
      },
    );
  });
}

/** localStorage key for the persisted selected serial (versioned envelope). */
export const ADB_SELECTED_KEY = "mygitui.adbSelectedSerial";

/**
 * localStorage key for the persisted ADB target Host (Milestone 5/7,
 * spec Q47): `null` = this device's adb; a Host id = drive that
 * paired Host's adb via `host.adb*` ops.
 */
export const ADB_TARGET_HOST_KEY = "mygitui.adbTargetHost";

/** The backend surface the store needs (tests inject fakes). */
export interface AdbClientLike {
  snapshot(): Promise<AdbSnapshot>;
  history(): Promise<AdbHistoryEntry[]>;
  daemonStart(): Promise<AdbCommandResult>;
  daemonRestart(): Promise<AdbCommandResult>;
  daemonKill(): Promise<AdbCommandResult>;
  connect(address: string): Promise<AdbCommandResult>;
  pair(address: string, code: string): Promise<AdbCommandResult>;
  tcpip(serial: string): Promise<AdbCommandResult>;
  reboot(serial: string): Promise<AdbCommandResult>;
  promptRsa(serial: string): Promise<AdbCommandResult>;
  scrcpyStart(serial: string): Promise<AdbCommandResult>;
  scrcpyStop(serial: string): Promise<AdbCommandResult>;
}

function defaultClient(): AdbClientLike {
  return {
    snapshot: adbSnapshot,
    history: adbHistory,
    daemonStart: adbDaemonStart,
    daemonRestart: adbDaemonRestart,
    daemonKill: adbDaemonKill,
    connect: adbConnect,
    pair: adbPair,
    tcpip: adbTcpip,
    reboot: adbReboot,
    promptRsa: adbPromptRsa,
    scrcpyStart: adbScrcpyStart,
    scrcpyStop: adbScrcpyStop,
  };
}

// ---------------------------------------------------------------------------
// Pure helpers (exported for tests; the dialog renders from these)
// ---------------------------------------------------------------------------

/** Serial validity for shell embedding (mirrors the Rust validator). */
export function adbSerialValid(serial: string): boolean {
  return (
    serial.length > 0 &&
    serial.length <= 160 &&
    !serial.startsWith("-") &&
    [...serial].every((c) => /[A-Za-z0-9._:-]/.test(c))
  );
}

/** `adb -s <serial> logcat -v threadtime` (mini's stream arguments). */
export function buildLogcatCommand(serial: string): string | null {
  return adbSerialValid(serial) ? `adb -s ${serial} logcat -v threadtime` : null;
}

/**
 * Pins a gradle install script to one target via `ANDROID_SERIAL`
 * (which both `adb` and Gradle's device selection honor). POSIX shells
 * take the env-assignment prefix; cmd.exe takes `set …&&` with NO space
 * before `&&` (a space would become part of the value).
 */
export function buildDeployCommand(
  scriptCommand: string,
  serial: string,
  platform: "windows" | "posix",
): string | null {
  if (!adbSerialValid(serial) || scriptCommand.trim().length === 0) return null;
  return platform === "windows"
    ? `set ANDROID_SERIAL=${serial}&& ${scriptCommand}`
    : `ANDROID_SERIAL=${serial} ${scriptCommand}`;
}

/** Whether the browser running this Client is on Windows (deploy syntax). */
export function defaultIsWindows(): boolean {
  try {
    return /win/i.test(globalThis.navigator?.userAgent ?? "");
  } catch {
    return false;
  }
}

/** The detected Android install script of a project list, if any. */
export function androidInstallScript(
  projects: readonly ProjectInfo[],
): { project: ProjectInfo; script: ProjectScript } | null {
  for (const project of projects) {
    if (project.kind !== "android") continue;
    const script =
      project.scripts.find((s) => s.label.toLowerCase().startsWith("install")) ?? null;
    if (script !== null) return { project, script };
  }
  return null;
}

/** Header tallies (`N online · M unauth`, mini's counts line). */
export function adbDeviceCounts(snapshot: AdbSnapshot | null): {
  online: number;
  unauthorized: number;
  total: number;
} {
  if (snapshot === null) return { online: 0, unauthorized: 0, total: 0 };
  let online = 0;
  let unauthorized = 0;
  for (const device of snapshot.devices) {
    if (device.state === "online") online += 1;
    else if (device.state === "unauthorized") unauthorized += 1;
  }
  return { online, unauthorized, total: snapshot.devices.length };
}

/** `3.2 ms` daemon-latency rendering (`—` while stopped/unknown). */
export function adbLatencyLabel(latencyMs: number | null): string {
  return latencyMs === null ? "—" : `${latencyMs.toFixed(1)} ms`;
}

/** Short serial for run titles (full serials are long mono strings). */
function shortSerial(serial: string): string {
  return serial.length > 18 ? `${serial.slice(0, 18)}…` : serial;
}

/** Returns `localStorage` when available, else `null` (never throws). */
function defaultAdbStorage(): StorageLike | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

/**
 * Reads the persisted selected serial through the versioned envelope
 * (the plain-string legacy shape also parses — `readEnvelope` treats
 * unversioned payloads as v1 data — but new writes are enveloped).
 */
function loadSelectedSerial(storage: StorageLike | null): string | null {
  return loadVersioned<string>({
    storage,
    key: ADB_SELECTED_KEY,
    parse: (data) =>
      typeof data === "string" && adbSerialValid(data) ? data : null,
  });
}

/** Reads the persisted ADB target Host (`null` = this device). */
function loadTargetHost(storage: StorageLike | null): string | null {
  return loadVersioned<string>({
    storage,
    key: ADB_TARGET_HOST_KEY,
    parse: (data) =>
      typeof data === "string" && data.length > 0 && data.length <= 256
        ? data
        : null,
  });
}

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

export class AdbStore {
  /** Latest poll snapshot (`null` until the first fetch). */
  snapshot = $state<AdbSnapshot | null>(null);
  /** Recorded operations, oldest first (backend order). */
  history = $state<AdbHistoryEntry[]>([]);
  /** Last snapshot error (cleared on success). */
  error = $state<string | null>(null);
  /** Busy op keys (`daemon-start`, `scrcpy:<serial>`, …) → true. */
  busyOps = $state<Record<string, boolean>>({});
  /** Persisted selected target serial (`null` = dialog default). */
  selectedSerial = $state<string | null>(null);
  /**
   * ADB target Host (Q47): `null` = this device's adb (local lane);
   * a paired Host id = drive that Host's adb via `host.adb*` ops.
   * Deploy/logcat stay local-only (see their guards).
   */
  targetHostId = $state<string | null>(null);
  /** Logcat action-run id per serial (the stream the runner owns). */
  logcatRuns = $state<Record<string, string>>({});

  readonly #client: AdbClientLike;
  readonly #remoteFactory: (hostId: string) => AdbClientLike;
  readonly #remoteClients = new Map<string, AdbClientLike>();
  readonly #scheduler: PollScheduler;
  readonly #storage: StorageLike | null;

  constructor(
    client: AdbClientLike = defaultClient(),
    scheduler: PollScheduler = pollScheduler,
    storage: StorageLike | null = defaultAdbStorage(),
    remoteClientFactory: (hostId: string) => AdbClientLike = hostAdbClient,
  ) {
    this.#client = client;
    this.#remoteFactory = remoteClientFactory;
    this.#scheduler = scheduler;
    this.#storage = storage;
    this.selectedSerial = loadSelectedSerial(storage);
    this.targetHostId = loadTargetHost(storage);
  }

  /** The client for the current target (local lane or remote Host). */
  #activeClient(): AdbClientLike {
    const hostId = this.targetHostId;
    if (hostId === null) return this.#client;
    let client = this.#remoteClients.get(hostId);
    if (client === undefined) {
      client = this.#remoteFactory(hostId);
      this.#remoteClients.set(hostId, client);
    }
    return client;
  }

  /**
   * Switches the ADB target (`null` = this device). Persists the
   * choice, drops the previous target's snapshot/history/selection,
   * and refetches against the new target.
   */
  setTargetHost(hostId: string | null): void {
    this.targetHostId = hostId;
    writeEnvelope(this.#storage, ADB_TARGET_HOST_KEY, hostId);
    this.snapshot = null;
    this.history = [];
    this.error = null;
    this.select(null);
    void this.refresh();
    void this.refreshHistory();
  }

  // -- selection -------------------------------------------------------------

  /**
   * Selects the active target and persists it (versioned envelope;
   * `null` clears — the parse side reads a null payload as no pick).
   */
  select(serial: string | null): void {
    this.selectedSerial = serial;
    writeEnvelope(this.#storage, ADB_SELECTED_KEY, serial);
  }

  /**
   * The target the dialog should treat as active: the persisted pick if
   * still present, else the first online device, else the first device.
   */
  activeTarget(): AdbTarget | null {
    const devices = this.snapshot?.devices ?? [];
    if (this.selectedSerial !== null) {
      const picked = devices.find((d) => d.serial === this.selectedSerial);
      if (picked !== undefined) return picked;
    }
    return devices.find((d) => d.state === "online") ?? devices[0] ?? null;
  }

  /** True while `adb_scrcpy_start` tracks a live child for `serial`. */
  scrcpyRunning(serial: string): boolean {
    return this.snapshot?.scrcpy_running.includes(serial) ?? false;
  }

  // -- polling (open-menu only) ------------------------------------------------

  /**
   * Starts the 2 s PollScheduler lane (immediate first fetch); idempotent.
   * The scheduler owns hidden-pause/backoff/serialization for the lane.
   */
  startPolling(): void {
    if (this.#scheduler.intervalOf(ADB_LANE_KEY) > 0) return;
    this.#scheduler.register(ADB_LANE_KEY, {
      intervalMs: ADB_POLL_MS,
      work: async () => {
        if (!(await this.#fetchSnapshot())) {
          throw new Error(this.error ?? "adb snapshot failed");
        }
      },
    });
    void this.#scheduler.refresh(ADB_LANE_KEY);
  }

  /** Stops polling; the last snapshot stays for the footer chip. */
  stopPolling(): void {
    this.#scheduler.unregister(ADB_LANE_KEY);
  }

  /**
   * One snapshot fetch. While the lane is registered this delegates to
   * `scheduler.refresh` (serial, hidden-bypassing manual refresh);
   * unregistered (chip mount fetch, tests) it fetches directly.
   */
  async refresh(): Promise<void> {
    if (this.#scheduler.intervalOf(ADB_LANE_KEY) > 0) {
      await this.#scheduler.refresh(ADB_LANE_KEY);
      return;
    }
    await this.#fetchSnapshot();
  }

  /** The actual fetch; resolves false (with `error` set) on failure. */
  async #fetchSnapshot(): Promise<boolean> {
    try {
      this.snapshot = await withTimeout(
        this.#activeClient().snapshot(),
        ADB_SNAPSHOT_TIMEOUT_MS,
        "adb snapshot",
      );
      this.error = null;
      return true;
    } catch (err) {
      this.error = describeError(err);
      return false;
    }
  }

  /** Refetches the recorded history (after ops / on open; never polled). */
  async refreshHistory(): Promise<void> {
    try {
      this.history = await withTimeout(
        this.#activeClient().history(),
        ADB_SNAPSHOT_TIMEOUT_MS,
        "adb history",
      );
    } catch {
      // History is decorative until opened; keep the last known list.
    }
  }

  // -- op plumbing -------------------------------------------------------------

  #withBusy<T>(key: string, fn: () => Promise<T>): Promise<T | null> {
    this.busyOps = { ...this.busyOps, [key]: true };
    // The timeout is the backstop that always releases the busy flag
    // (and unblocks the post-op refresh) even if the backend wedges.
    return withTimeout(fn(), ADB_OP_TIMEOUT_MS, "adb operation")
      .catch((err: unknown) => {
        toast(describeError(err), { kind: "error" });
        return null;
      })
      .finally(() => {
        const next = { ...this.busyOps };
        delete next[key];
        this.busyOps = next;
      });
  }

  /** Toasts a failed backend result (first output line, capped). */
  #resultToast(result: AdbCommandResult): void {
    if (!result.failed) return;
    const detail = result.output.split("\n")[0]?.slice(0, 300) ?? "";
    toast(`${result.label} failed${detail ? `: ${detail}` : ""}`, { kind: "error" });
  }

  /** Runs a backend op, then refreshes snapshot+history (state changed). */
  async #runResult(
    key: string,
    fn: () => Promise<AdbCommandResult>,
    opts?: { refreshAfter?: boolean },
  ): Promise<AdbCommandResult | null> {
    const result = await this.#withBusy(key, fn);
    if (result === null) return null;
    this.#resultToast(result);
    if (opts?.refreshAfter ?? true) {
      await Promise.all([this.refresh(), this.refreshHistory()]);
    } else {
      await this.refreshHistory();
    }
    return result;
  }

  // -- daemon lifecycle ----------------------------------------------------------

  daemonStart(): Promise<AdbCommandResult | null> {
    return this.#runResult("daemon-start", () => this.#activeClient().daemonStart());
  }

  daemonRestart(): Promise<AdbCommandResult | null> {
    return this.#runResult("daemon-restart", () => this.#activeClient().daemonRestart());
  }

  daemonKill(): Promise<AdbCommandResult | null> {
    return this.#runResult("daemon-kill", () => this.#activeClient().daemonKill());
  }

  // -- wireless --------------------------------------------------------------------

  connect(address: string): Promise<AdbCommandResult | null> {
    return this.#runResult("connect", () => this.#activeClient().connect(address));
  }

  pair(address: string, code: string): Promise<AdbCommandResult | null> {
    return this.#runResult("pair", () => this.#activeClient().pair(address, code));
  }

  tcpip(serial: string): Promise<AdbCommandResult | null> {
    return this.#runResult(`tcpip:${serial}`, () => this.#activeClient().tcpip(serial));
  }

  reboot(serial: string): Promise<AdbCommandResult | null> {
    return this.#runResult(`reboot:${serial}`, () => this.#activeClient().reboot(serial));
  }

  /** Re-triggers the RSA dialog; an `unauthorized` failure IS the trigger. */
  async promptRsa(serial: string): Promise<AdbCommandResult | null> {
    const result = await this.#runResult(`rsa:${serial}`, () =>
      this.#activeClient().promptRsa(serial),
    );
    if (result !== null && !result.failed) {
      toast("RSA prompt sent — check the device and allow debugging.", {
        kind: "success",
      });
    }
    return result;
  }

  // -- scrcpy ------------------------------------------------------------------------

  async scrcpyToggle(serial: string): Promise<void> {
    const running = this.scrcpyRunning(serial);
    const result = running
      ? await this.#runResult(`scrcpy:${serial}`, () => this.#activeClient().scrcpyStop(serial))
      : await this.#runResult(`scrcpy:${serial}`, () => this.#activeClient().scrcpyStart(serial));
    if (result !== null && !result.failed) {
      toast(result.output || result.label, { kind: "success" });
    }
  }

  // -- logcat (action-runner lane) -----------------------------------------------------

  /** Live logcat run id for a serial, if its run has not finished. */
  logcatRunId(serial: string): string | null {
    const runId = this.logcatRuns[serial];
    if (runId === undefined) return null;
    const run = actionsStore.runFor(runId);
    return run !== null && !run.done ? runId : null;
  }

  isLogcatRunning(serial: string): boolean {
    return this.logcatRunId(serial) !== null;
  }

  /** First LOCAL tab (logcat/deploy execute on this machine only). */
  #localTab(): (typeof tabStore.tabs)[number] | null {
    return tabStore.tabs.find((t) => !t.deviceId && !t.hostId) ?? null;
  }

  /**
   * Toggles the logcat stream for a target: starts an action-runner run
   * in a local tab's repo (output lands in the run view, capped and
   * cancellable like every action) or cancels the live one.
   */
  async logcatToggle(serial: string): Promise<void> {
    if (this.targetHostId !== null) {
      toast(
        "Logcat streams through this device's action runner — switch the ADB target to This device.",
        { kind: "error" },
      );
      return;
    }
    const runningId = this.logcatRunId(serial);
    if (runningId !== null) {
      await actionsStore.cancel(runningId);
      const next = { ...this.logcatRuns };
      delete next[serial];
      this.logcatRuns = next;
      return;
    }
    const command = buildLogcatCommand(serial);
    const tab = this.#localTab();
    if (command === null || tab === null) {
      toast(
        command === null
          ? `Invalid device serial: ${serial}`
          : "Logcat needs a local repository open — it streams through the action runner on this machine.",
        { kind: "error" },
      );
      return;
    }
    const def: ActionDef = {
      id: `adb-logcat:${serial}`,
      name: `adb logcat · ${shortSerial(serial)}`,
      command,
      scope: "repo",
      repoRoot: tab.root,
    };
    const runId = await actionsStore.run(tab.id, def);
    if (runId !== null) {
      this.logcatRuns = { ...this.logcatRuns, [serial]: runId };
      emitUiEvent("action-run-open", { repoId: tab.id, runId });
    }
  }

  // -- deploy (detected Android install script, action-runner lane) -------------------

  /**
   * Install & launch the ACTIVE local repository's Android project on
   * the selected target (Gradle `installDebug` with `ANDROID_SERIAL`
   * pinned — the mini pipeline's build→install→launch outcome through
   * the repo's own detected script). Returns false with a toast when no
   * local Android project is available.
   */
  async deploy(serial: string): Promise<boolean> {
    if (this.targetHostId !== null) {
      toast(
        "Install & launch builds and installs from this device's repositories — switch the ADB target to This device.",
        { kind: "error" },
      );
      return false;
    }
    const tab = tabStore.active;
    if (tab === null || tab.deviceId || tab.hostId) {
      toast(
        "Install & launch needs an open local Android repository (the active tab).",
        { kind: "error" },
      );
      return false;
    }
    await projectsStore.ensure(tab.id);
    const found = androidInstallScript(projectsStore.projectsFor(tab.id));
    if (found === null) {
      toast(
        "No Android project detected in the active repository — installDebug is unavailable.",
        { kind: "info" },
      );
      return false;
    }
    const command = buildDeployCommand(
      found.script.command,
      serial,
      defaultIsWindows() ? "windows" : "posix",
    );
    if (command === null) {
      toast(`Invalid device serial: ${serial}`, { kind: "error" });
      return false;
    }
    const scope = found.project.path === "." ? "" : ` (${found.project.path})`;
    const def: ActionDef = {
      id: `adb-deploy:${serial}`,
      name: `${found.project.name}${scope}: ${found.script.label}`,
      command,
      scope: "repo",
      repoRoot: tab.root,
    };
    const runId = await actionsStore.run(tab.id, def);
    if (runId === null) return false;
    emitUiEvent("action-run-open", { repoId: tab.id, runId });
    return true;
  }
}

/** The application-wide ADB store. */
export const adbStore = new AdbStore();
