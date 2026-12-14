/**
 * ADB store — the native mini-mode engine session for the footer Android
 * menu (adb_helper mini parity on mygitui seams).
 *
 * Resource posture (the load-bearing design constraint):
 * - The backend snapshot is wire-only (no process spawn; see
 *   `src-tauri/src/adb.rs`), and this store polls it ONLY while the menu
 *   is open (`startPolling`/`stopPolling` from the chip's open effect,
 *   2 s cadence — adb_helper polls its whole-app engine at 500 ms; a
 *   popover here polls only while visible, and the footer chip shows
 *   the last snapshot for free).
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
import { actionsStore, type ActionDef } from "$lib/stores/actions.svelte";
import { projectsStore } from "$lib/stores/projects.svelte";
import { tabStore } from "$lib/stores/tabs.svelte";
import { emitUiEvent } from "$lib/palette/events";
import { describeError } from "$lib/errors";
import { toast } from "$lib/toast";

/** Poll cadence while the menu is open (closed = zero adb traffic). */
export const ADB_POLL_MS = 2_000;

/** localStorage key for the persisted selected serial. */
export const ADB_SELECTED_KEY = "mygitui.adbSelectedSerial";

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

function loadSelectedSerial(): string | null {
  try {
    return globalThis.localStorage?.getItem(ADB_SELECTED_KEY) || null;
  } catch {
    return null;
  }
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
  selectedSerial = $state<string | null>(loadSelectedSerial());
  /** Logcat action-run id per serial (the stream the runner owns). */
  logcatRuns = $state<Record<string, string>>({});

  readonly #client: AdbClientLike;
  #timer: ReturnType<typeof setInterval> | null = null;
  #inFlight = false;

  constructor(client: AdbClientLike = defaultClient()) {
    this.#client = client;
  }

  // -- selection -------------------------------------------------------------

  /** Selects the active target and persists it across restarts. */
  select(serial: string | null): void {
    this.selectedSerial = serial;
    try {
      if (serial === null) globalThis.localStorage?.removeItem(ADB_SELECTED_KEY);
      else globalThis.localStorage?.setItem(ADB_SELECTED_KEY, serial);
    } catch {
      // Storage unavailable: selection stays session-local.
    }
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

  /** Starts the 2 s poll (immediate first fetch); idempotent. */
  startPolling(): void {
    if (this.#timer !== null) return;
    void this.refresh();
    this.#timer = setInterval(() => void this.refresh(), ADB_POLL_MS);
  }

  /** Stops polling; the last snapshot stays for the footer chip. */
  stopPolling(): void {
    if (this.#timer !== null) clearInterval(this.#timer);
    this.#timer = null;
  }

  /**
   * One snapshot fetch; overlapping calls collapse to one in flight.
   * While the window is hidden the poll tick skips its fetch entirely
   * (PollScheduler hidden-pause parity; a manual scan click cannot
   * happen while hidden, so this only ever defers background ticks).
   */
  async refresh(): Promise<void> {
    if (this.#inFlight) return;
    if (typeof document !== "undefined" && document.hidden) return;
    this.#inFlight = true;
    try {
      this.snapshot = await this.#client.snapshot();
      this.error = null;
    } catch (err) {
      this.error = describeError(err);
    } finally {
      this.#inFlight = false;
    }
  }

  /** Refetches the recorded history (after ops / on open; never polled). */
  async refreshHistory(): Promise<void> {
    try {
      this.history = await this.#client.history();
    } catch {
      // History is decorative until opened; keep the last known list.
    }
  }

  // -- op plumbing -------------------------------------------------------------

  #withBusy<T>(key: string, fn: () => Promise<T>): Promise<T | null> {
    this.busyOps = { ...this.busyOps, [key]: true };
    return fn()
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
    return this.#runResult("daemon-start", () => this.#client.daemonStart());
  }

  daemonRestart(): Promise<AdbCommandResult | null> {
    return this.#runResult("daemon-restart", () => this.#client.daemonRestart());
  }

  daemonKill(): Promise<AdbCommandResult | null> {
    return this.#runResult("daemon-kill", () => this.#client.daemonKill());
  }

  // -- wireless --------------------------------------------------------------------

  connect(address: string): Promise<AdbCommandResult | null> {
    return this.#runResult("connect", () => this.#client.connect(address));
  }

  pair(address: string, code: string): Promise<AdbCommandResult | null> {
    return this.#runResult("pair", () => this.#client.pair(address, code));
  }

  tcpip(serial: string): Promise<AdbCommandResult | null> {
    return this.#runResult(`tcpip:${serial}`, () => this.#client.tcpip(serial));
  }

  reboot(serial: string): Promise<AdbCommandResult | null> {
    return this.#runResult(`reboot:${serial}`, () => this.#client.reboot(serial));
  }

  /** Re-triggers the RSA dialog; an `unauthorized` failure IS the trigger. */
  async promptRsa(serial: string): Promise<AdbCommandResult | null> {
    const result = await this.#runResult(`rsa:${serial}`, () =>
      this.#client.promptRsa(serial),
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
      ? await this.#runResult(`scrcpy:${serial}`, () => this.#client.scrcpyStop(serial))
      : await this.#runResult(`scrcpy:${serial}`, () => this.#client.scrcpyStart(serial));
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
