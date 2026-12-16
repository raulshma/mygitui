/**
 * Device-repo proxy exclusion (QA-ALIGN-4): repositories opened on
 * legacy Devices via `remote_repo_open` live in the Client process's
 * in-process RepoManager, so the Local-Host proxy (on by default) must
 * never carry their commands to the daemon — the daemon answers
 * "repo not open" and the op never falls back. `remoteRepoOpen*`
 * register minted ids; commands targeting them stay on the direct
 * in-process lane, and `closeRepo` unregisters.
 *
 * Like the forge-routing suite, this needs a real Tauri marker (the
 * transport seam disables proxy routing), so `@tauri-apps/api/core`
 * invoke is mocked and `__TAURI_INTERNALS__` is set.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import {
  closeRepo,
  isDeviceRepoId,
  remoteRepoOpen,
  repoStatus,
} from "$lib/ipc/client";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(),
  Channel: class {
    onmessage: unknown = null;
  },
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async () => () => {}),
}));

const mockInvoke = vi.mocked(invoke);

const DEVICE_REPO = "dev-repo-1";
const STATUS = { branch: "main", entries: [], ahead: 0, behind: 0 };

beforeEach(() => {
  (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
  localStorage.removeItem("mygitui.localHostProxy");
  mockInvoke.mockReset();
  mockInvoke.mockImplementation(async (cmd: string) => {
    if (cmd === "remote_repo_open") {
      return { repo_id: DEVICE_REPO, name: "repo-a", root: "/home/qa/repos/repo-a" } as never;
    }
    if (cmd === "repo_status") return STATUS as never;
    if (cmd === "repo_close") return undefined as never;
    // Any proxied call resolves a sentinel the assertions reject.
    return { proxied: true } as never;
  });
});

afterEach(() => {
  delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  localStorage.removeItem("mygitui.localHostProxy");
});

describe("device repos skip the Local-Host proxy (QA-ALIGN-4)", () => {
  it("remoteRepoOpen registers the minted id and repo_status goes direct", async () => {
    await remoteRepoOpen("dev-1", "/home/qa/repos/repo-a");
    expect(isDeviceRepoId(DEVICE_REPO)).toBe(true);

    mockInvoke.mockClear();
    await expect(repoStatus(DEVICE_REPO)).resolves.toEqual(STATUS);
    expect(mockInvoke).toHaveBeenCalledWith(
      "repo_status",
      expect.objectContaining({ repo_id: DEVICE_REPO }),
    );
    expect(mockInvoke).not.toHaveBeenCalledWith("mgp_local_request", expect.anything());
  });

  it("unregistered (local) repo ids still take the proxy lane", async () => {
    await expect(repoStatus("local-repo-9")).resolves.toEqual({ proxied: true });
    expect(mockInvoke).toHaveBeenCalledWith(
      "mgp_local_request",
      expect.objectContaining({ op: "repo_status" }),
    );
  });

  it("closeRepo unregisters the id (later ops proxy again)", async () => {
    await remoteRepoOpen("dev-1", "/home/qa/repos/repo-a");
    expect(isDeviceRepoId(DEVICE_REPO)).toBe(true);

    await closeRepo(DEVICE_REPO);
    expect(isDeviceRepoId(DEVICE_REPO)).toBe(false);
  });
});
