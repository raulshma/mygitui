/**
 * The remote Host setup as a list of steps the user reads, and where each
 * step stands while Rust reports its finer-grained phases
 * (`HostSetupStep`). Rust's steps map onto these rows; a row that does
 * not apply (nothing to install, no daemon to restart) reads as skipped.
 */
import type { HostSetupStep } from "$lib/ipc/client";

export const HOST_SETUP_ROWS = [
  { label: "Check the machine" },
  { label: "Install mygitui" },
  { label: "Remote Access" },
  { label: "Start at login" },
  { label: "Start the Host" },
  { label: "Pair this device" },
] as const;

/** Row each Rust-reported step belongs to. */
export const ROW_OF_STEP: Record<HostSetupStep, number> = {
  probing: 0,
  installing: 1,
  upgrading: 1,
  remote_access: 2,
  autostart: 3,
  restarting: 4,
  starting: 4,
  pairing: 5,
};

export const ROW_BINARY = 1;
export const ROW_REMOTE_ACCESS = 2;
export const ROW_DAEMON = 4;
/** Past the last row: the whole setup answered. */
export const CURSOR_DONE = HOST_SETUP_ROWS.length;

export type SetupRowState = "pending" | "active" | "done" | "skipped" | "failed";

export interface SetupProgress {
  /** `"done"` once `host_setup_remote` resolved, `"failed"` once it rejected. */
  phase: "running" | "failed" | "done";
  /** Row Rust is on (`ROW_OF_STEP`), `-1` before the first report. */
  cursor: number;
  /** The machine already has this exact binary (nothing to install). */
  binaryCurrent: boolean;
  /** A daemon was started or restarted; false when one was already
   * running the right binary and listener settings. */
  daemonTouched: boolean;
}

export function setupRowState(index: number, progress: SetupProgress): SetupRowState {
  const { phase, cursor, binaryCurrent, daemonTouched } = progress;
  if (index === ROW_BINARY && binaryCurrent) return "skipped";
  if (phase === "done") {
    if (index === ROW_DAEMON && !daemonTouched) return "skipped";
    return "done";
  }
  if (index < cursor) return "done";
  if (index > cursor) return "pending";
  return phase === "failed" ? "failed" : "active";
}
