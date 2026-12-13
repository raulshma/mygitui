/**
 * Forge routing to paired Hosts (ADR 0009 Phase 3 follow-up):
 * `callForge` now takes the same `protocol_request` remote branch as
 * `call`, so GitHub surfaces execute on the repo's own machine, and
 * forge failures reconstruct into structured {@link ForgeIpcError}s
 * — full metadata from the envelope `detail`, kind/message from the
 * legacy Display form for older daemons.
 *
 * The remote branch requires a real Tauri runtime marker (the
 * transport seam disables routing), so this suite mocks
 * `@tauri-apps/api/core` invoke and sets `__TAURI_INTERNALS__`.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import {
  ForgeIpcError,
  forgeContext,
  prList,
  setRemoteRoutingResolver,
} from "$lib/ipc/client";
import { appSettings } from "$lib/state/appSettings.svelte";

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

const HOST_TARGET = { hostId: "host_a", sessionId: "sess-1", repoId: "repo-host" };

beforeEach(() => {
  (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
  appSettings.update({ githubEnabled: true, githubPullRequests: true });
  mockInvoke.mockReset();
  setRemoteRoutingResolver((_command, args) =>
    args?.repo_id === "repo-host" ? HOST_TARGET : null,
  );
});

afterEach(() => {
  setRemoteRoutingResolver(null);
  delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
});

describe("callForge paired-Host routing", () => {
  it("routes forge_context through protocol_request with the session frame", async () => {
    const context = { owner: "acme", repo: "jellyplay", branch: "main", remote_url: "https://github.com/acme/jellyplay.git" };
    mockInvoke.mockResolvedValue(context as never);

    await expect(forgeContext("repo-host")).resolves.toEqual(context);
    expect(mockInvoke).toHaveBeenCalledWith("protocol_request", {
      host_id: "host_a",
      op: "forge_context",
      session_id: "sess-1",
      params: { repo_id: "repo-host", remote: null },
    });
  });

  it("reconstructs ForgeIpcError kind from the legacy daemon Display string", async () => {
    // Pre-envelope daemons: the transport prefixes "{code}: " onto the
    // daemon's Display-flattened "{kind}: {message}".
    mockInvoke.mockRejectedValueOnce(
      "engine: NotRepo: `origin` is not a GitHub remote: git@gitlab.com:o/r.git",
    );

    const failure = await forgeContext("repo-host").catch((err: unknown) => err);
    expect(failure).toBeInstanceOf(ForgeIpcError);
    expect(failure).toMatchObject({
      kind: "NotRepo",
      message: "`origin` is not a GitHub remote: git@gitlab.com:o/r.git",
      url: null,
    });

    // Bare Display (no transport prefix) reconstructs the same way.
    mockInvoke.mockRejectedValueOnce(
      "NotRepo: `origin` is not a GitHub remote: git@gitlab.com:o/r.git",
    );
    const bare = await forgeContext("repo-host").catch((err: unknown) => err);
    expect(bare).toBeInstanceOf(ForgeIpcError);
    expect(bare).toMatchObject({ kind: "NotRepo" });
  });

  it("preserves full forge metadata from the envelope detail (paired-Host lane)", async () => {
    // The Rust client crosses detail-bearing daemon errors as the
    // mygitui_error envelope; the serialized ForgeError rides in
    // `detail` as a JSON string.
    const detail = JSON.stringify({
      kind: "RateLimited",
      message: "API rate limit exceeded",
      url: null,
      http_status: 403,
      request_id: "req-9",
      retry_after_seconds: 30,
      rate_limit_reset_at: 1750000000,
    });
    mockInvoke.mockRejectedValue(
      JSON.stringify({
        mygitui_error: 1,
        code: "forge",
        message: "RateLimited: API rate limit exceeded",
        detail,
      }),
    );

    const failure = await forgeContext("repo-host").catch((err: unknown) => err);
    expect(failure).toBeInstanceOf(ForgeIpcError);
    expect(failure).toMatchObject({
      kind: "RateLimited",
      http_status: 403,
      request_id: "req-9",
      retry_after_seconds: 30,
      rate_limit_reset_at: 1750000000,
    });
  });

  it("preserves structured forge failures arriving as objects", async () => {
    mockInvoke.mockRejectedValue({
      kind: "RateLimited",
      message: "API rate limit exceeded",
      url: null,
      http_status: 403,
      request_id: "req-1",
      retry_after_seconds: null,
      rate_limit_reset_at: null,
    });

    const failure = await forgeContext("repo-host").catch((err: unknown) => err);
    expect(failure).toBeInstanceOf(ForgeIpcError);
    expect(failure).toMatchObject({
      kind: "RateLimited",
      http_status: 403,
      request_id: "req-1",
    });
  });

  it("preserves structured forge failures arriving as JSON strings", async () => {
    mockInvoke.mockRejectedValue(
      JSON.stringify({
        kind: "AlreadyExists",
        message: "a pull request already exists",
        url: "https://github.com/o/r/pull/7",
        http_status: null,
        request_id: null,
        retry_after_seconds: null,
        rate_limit_reset_at: null,
      }),
    );

    const failure = await forgeContext("repo-host").catch((err: unknown) => err);
    expect(failure).toBeInstanceOf(ForgeIpcError);
    expect(failure).toMatchObject({
      kind: "AlreadyExists",
      url: "https://github.com/o/r/pull/7",
    });
  });

  it("non-forge daemon errors stay plain IpcErrors with the daemon text", async () => {
    mockInvoke.mockRejectedValue("engine exploded");
    const failure = await forgeContext("repo-host").catch((err: unknown) => err);
    expect(failure).not.toBeInstanceOf(ForgeIpcError);
    expect(failure).toMatchObject({ message: "engine exploded" });
  });

  it("local repos (resolver null) skip protocol_request (proxy/direct lanes)", async () => {
    mockInvoke.mockResolvedValue({ owner: "o", repo: "r", branch: "main", remote_url: "u" } as never);

    await forgeContext("repo-local");
    // Local lane is the Local-Host proxy (mgp_local_request) when proxy
    // routing is on, else the direct forge_context invoke — never the
    // paired-Host protocol_request.
    expect(mockInvoke).not.toHaveBeenCalledWith(
      "protocol_request",
      expect.anything(),
    );
    const firstCommand = mockInvoke.mock.calls[0]?.[0] as string;
    expect(["mgp_local_request", "forge_context"]).toContain(firstCommand);
  });

  it("pr_list (callForge) routes the same way", async () => {
    mockInvoke.mockResolvedValue([] as never);
    await expect(prList("repo-host")).resolves.toEqual([]);
    expect(mockInvoke).toHaveBeenCalledWith("protocol_request", {
      host_id: "host_a",
      op: "pr_list",
      session_id: "sess-1",
      params: expect.objectContaining({ repo_id: "repo-host" }),
    });
  });
});
