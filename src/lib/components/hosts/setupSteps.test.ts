import { describe, expect, it } from "vitest";
import {
  CURSOR_DONE,
  HOST_SETUP_ROWS,
  ROW_OF_STEP,
  ROW_BINARY,
  ROW_DAEMON,
  setupRowState,
  type SetupProgress,
} from "./setupSteps";
import type { HostSetupStep } from "$lib/ipc/client";

const fresh = { phase: "running", cursor: 0, binaryCurrent: false, daemonTouched: true } as const;

describe("remote Host setup steps", () => {
  it("gives every Rust-reported step a row in the list", () => {
    const steps: HostSetupStep[] = [
      "probing",
      "installing",
      "upgrading",
      "remote_access",
      "autostart",
      "restarting",
      "starting",
      "pairing",
    ];
    for (const step of steps) {
      const row = ROW_OF_STEP[step];
      expect(row).toBeGreaterThanOrEqual(0);
      expect(row).toBeLessThan(HOST_SETUP_ROWS.length);
    }
    // Install and upgrade are one step to the user; so are start and restart.
    expect(ROW_OF_STEP.installing).toBe(ROW_OF_STEP.upgrading);
    expect(ROW_OF_STEP.starting).toBe(ROW_OF_STEP.restarting);
  });

  it("marks the rows before the current one done and the rest pending", () => {
    const at = { ...fresh, cursor: ROW_OF_STEP.remote_access };
    expect(setupRowState(0, at)).toBe("done");
    expect(setupRowState(1, at)).toBe("done");
    expect(setupRowState(2, at)).toBe("active");
    expect(setupRowState(3, at)).toBe("pending");
    expect(setupRowState(5, at)).toBe("pending");
  });

  it("skips the install row when the machine already has this binary", () => {
    const at = { ...fresh, cursor: 0, binaryCurrent: true };
    expect(setupRowState(ROW_BINARY, at)).toBe("skipped");
    // …but not before it was known (no probe): an install is assumed.
    expect(setupRowState(ROW_BINARY, fresh)).toBe("pending");
  });

  it("shows the step a failure stopped on as failed, earlier ones done", () => {
    const at = { ...fresh, phase: "failed", cursor: ROW_OF_STEP.autostart } satisfies SetupProgress;
    expect(setupRowState(2, at)).toBe("done");
    expect(setupRowState(3, at)).toBe("failed");
    expect(setupRowState(4, at)).toBe("pending");
  });

  it("reads a finished setup as all done, except what was not needed", () => {
    const done = { ...fresh, phase: "done", cursor: CURSOR_DONE } as const;
    expect(setupRowState(0, done)).toBe("done");
    expect(setupRowState(5, done)).toBe("done");
    // A daemon that was already running the right way was left alone.
    expect(setupRowState(ROW_DAEMON, { ...done, daemonTouched: false })).toBe("skipped");
    expect(setupRowState(ROW_DAEMON, done)).toBe("done");
    expect(setupRowState(ROW_BINARY, { ...done, binaryCurrent: true })).toBe("skipped");
  });
});
