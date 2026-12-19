import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("$lib/ipc/hosts", () => ({
  protocolRequest: vi.fn(async () => ({})),
}));

const eventHandlers = vi.hoisted(
  () => new Map<string, (e: { payload: unknown }) => void>(),
);
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(
    async (name: string, handler: (e: { payload: unknown }) => void) => {
      eventHandlers.set(name, handler);
      return () => {
        eventHandlers.delete(name);
      };
    },
  ),
}));

import { protocolRequest } from "$lib/ipc/hosts";
import type { MgpEvent } from "$lib/ipc/wsTransport";
import {
  FOLLOW_DEVICE_PREF_KEY,
  followDecision,
  getFollowEnabled,
  initFollowDevice,
  publishFocusedPath,
  setFollowEnabled,
  type FollowWsClient,
} from "./follow";

interface StubClient extends FollowWsClient {
  requests: Array<{ op: string; params: unknown; sessionId?: string }>;
  emit: (e: MgpEvent) => void;
}

function stubClient(): StubClient {
  const handlers = new Set<(e: MgpEvent) => void>();
  const requests: StubClient["requests"] = [];
  return {
    requests,
    request: vi.fn(async (op: string, params: unknown, sessionId?: string) => {
      requests.push({ op, params, sessionId });
      return {};
    }),
    onEvent: (h) => {
      handlers.add(h);
      return () => handlers.delete(h);
    },
    emit: (e) => handlers.forEach((h) => h(e)),
  };
}

function installClient(client: StubClient | null): void {
  const g = globalThis as { __mygituiWsClient?: unknown };
  if (client) g.__mygituiWsClient = client;
  else delete g.__mygituiWsClient;
}

beforeEach(() => {
  globalThis.localStorage.removeItem(FOLLOW_DEVICE_PREF_KEY);
  installClient(null);
});

afterEach(() => {
  vi.useRealTimers();
  installClient(null);
  eventHandlers.clear();
  vi.mocked(protocolRequest).mockClear();
  delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  globalThis.localStorage.removeItem(FOLLOW_DEVICE_PREF_KEY);
});

function enterTauri(): void {
  (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
}

const changed = (focusedPath: unknown, focusedFile?: string): MgpEvent =>
  ({
    seq: 1,
    ts: "t",
    kind: "presence.changed",
    data: {
      clientId: "other-client",
      focusedPath,
      ...(focusedFile ? { focusedFile } : {}),
    },
  }) as MgpEvent;

describe("followDecision (pure)", () => {
  const base = { enabled: true, currentPath: "/repo-a" };

  it("opens the followed path when enabled and different", () => {
    expect(followDecision(changed("/repo-b"), base)).toEqual({
      path: "/repo-b",
      file: null,
    });
  });

  it("carries the focused file across repos", () => {
    expect(followDecision(changed("/repo-b", "src/a.ts"), base)).toEqual({
      path: "/repo-b",
      file: "src/a.ts",
    });
  });

  it("mirrors a file change inside the current repo only", () => {
    // Different file than the one focused here: mirror.
    expect(
      followDecision(changed("/repo-a", "src/b.ts"), {
        ...base,
        currentFile: "src/a.ts",
      }),
    ).toEqual({ path: "/repo-a", file: "src/b.ts" });
    // Same file as focused here: nothing to do.
    expect(
      followDecision(changed("/repo-a", "src/a.ts"), {
        ...base,
        currentFile: "src/a.ts",
      }),
    ).toBeNull();
    // No file reported: repo-granularity only.
    expect(followDecision(changed("/repo-a"), base)).toBeNull();
  });

  it("ignores events while disabled", () => {
    expect(
      followDecision(changed("/repo-b"), { ...base, enabled: false }),
    ).toBeNull();
  });

  it("ignores other kinds, junk paths and the current path", () => {
    expect(
      followDecision(
        { kind: "git.changed", data: { focusedPath: "/repo-b" } },
        base,
      ),
    ).toBeNull();
    expect(followDecision(changed(""), base)).toBeNull();
    expect(followDecision(changed(42), base)).toBeNull();
    expect(followDecision(changed("/repo-a"), base)).toBeNull();
  });

  it("suppresses echoes of our own recent publish only", () => {
    const own = { ...base, lastSelfPath: "/repo-b", lastSelfAt: 1_000 };
    expect(followDecision(changed("/repo-b"), { ...own, now: 2_000 })).toBeNull();
    // After the echo window the same path is a genuine follow target.
    expect(followDecision(changed("/repo-b"), { ...own, now: 9_000 })).toEqual({
      path: "/repo-b",
      file: null,
    });
    // A different path is never suppressed.
    expect(followDecision(changed("/repo-c"), { ...own, now: 2_000 })).toEqual({
      path: "/repo-c",
      file: null,
    });
  });

  it("echo suppression is per path+file: a different file still mirrors", () => {
    const own = {
      ...base,
      lastSelfPath: "/repo-b",
      lastSelfFile: "src/a.ts",
      lastSelfAt: 1_000,
    };
    // Our exact echo (same path+file, inside the window): suppressed.
    expect(
      followDecision(changed("/repo-b", "src/a.ts"), { ...own, now: 2_000 }),
    ).toBeNull();
    // Same path, different file from the other client: mirrors.
    expect(
      followDecision(changed("/repo-b", "src/b.ts"), { ...own, now: 2_000 }),
    ).toEqual({ path: "/repo-b", file: "src/b.ts" });
  });
});

describe("follow preference", () => {
  it("defaults off and round-trips", () => {
    expect(getFollowEnabled()).toBe(false);
    setFollowEnabled(true);
    expect(getFollowEnabled()).toBe(true);
    setFollowEnabled(false);
    expect(getFollowEnabled()).toBe(false);
  });
});

describe("publishFocusedPath (throttled, deduped)", () => {
  it("sends presence.set once per path on the trailing edge", async () => {
    vi.useFakeTimers();
    const client = stubClient();
    installClient(client);

    publishFocusedPath("sess-1", "/pub-a");
    publishFocusedPath("sess-1", "/pub-a"); // deduped while pending
    await vi.advanceTimersByTimeAsync(300);
    expect(client.requests).toHaveLength(1);
    expect(client.requests[0]).toEqual({
      op: "presence.set",
      params: { sessionId: "sess-1", focusedPath: "/pub-a" },
      sessionId: "sess-1",
    });

    // Same path again after delivery: deduped outright.
    publishFocusedPath("sess-1", "/pub-a");
    await vi.advanceTimersByTimeAsync(300);
    expect(client.requests).toHaveLength(1);

    // A new path publishes on the trailing edge.
    publishFocusedPath("sess-1", "/pub-b");
    await vi.advanceTimersByTimeAsync(300);
    expect(client.requests).toHaveLength(2);
    expect(client.requests[1]!.params).toEqual({
      sessionId: "sess-1",
      focusedPath: "/pub-b",
    });

    // A focused file rides along — and re-dedupes per path+file: the
    // same path with a new file is a NEW publish, the same again is not.
    publishFocusedPath("sess-1", "/pub-b", undefined, "src/a.ts");
    await vi.advanceTimersByTimeAsync(300);
    expect(client.requests).toHaveLength(3);
    expect(client.requests[2]!.params).toEqual({
      sessionId: "sess-1",
      focusedPath: "/pub-b",
      focusedFile: "src/a.ts",
    });
    publishFocusedPath("sess-1", "/pub-b", undefined, "src/a.ts");
    await vi.advanceTimersByTimeAsync(300);
    expect(client.requests).toHaveLength(3);
    publishFocusedPath("sess-1", "/pub-b", undefined, "src/b.ts");
    await vi.advanceTimersByTimeAsync(300);
    expect(client.requests).toHaveLength(4);
    expect(client.requests[3]!.params).toEqual({
      sessionId: "sess-1",
      focusedPath: "/pub-b",
      focusedFile: "src/b.ts",
    });
  });

  it("no-ops without a WsClient or session", async () => {
    vi.useFakeTimers();
    publishFocusedPath("sess-1", "/pub-none"); // no client installed
    publishFocusedPath("", "/pub-none");
    await vi.advanceTimersByTimeAsync(300);
    // Nothing to assert against — the point is: no throw, no client call.
    expect(getFollowEnabled()).toBe(false);
  });
});

describe("initFollowDevice wiring", () => {
  it("opens followed repos while enabled; respects off + unsubscribe", () => {
    const client = stubClient();
    installClient(client);
    setFollowEnabled(true);
    const openPath = vi.fn();
    let current: string | null = "/repo-a";
    const off = initFollowDevice({
      openPath,
      currentPath: () => current,
    });

    client.emit(changed("/repo-b"));
    expect(openPath).toHaveBeenCalledTimes(1);
    expect(openPath).toHaveBeenLastCalledWith("/repo-b");

    // Now current: same-path events are ignored.
    current = "/repo-b";
    client.emit(changed("/repo-b"));
    expect(openPath).toHaveBeenCalledTimes(1);

    // Pref off: ignored even for a different path.
    setFollowEnabled(false);
    client.emit(changed("/repo-c"));
    expect(openPath).toHaveBeenCalledTimes(1);

    // Unsubscribed: nothing arrives.
    setFollowEnabled(true);
    off();
    client.emit(changed("/repo-c"));
    expect(openPath).toHaveBeenCalledTimes(1);
  });

  it("focuses the followed file after opening the repo", async () => {
    const client = stubClient();
    installClient(client);
    setFollowEnabled(true);
    const openPath = vi.fn();
    const openFile = vi.fn();
    initFollowDevice({
      openPath,
      openFile,
      currentPath: () => "/repo-a",
    });

    client.emit(changed("/repo-b", "src/deep.ts"));
    expect(openPath).toHaveBeenCalledWith("/repo-b");
    await Promise.resolve();
    await Promise.resolve();
    expect(openFile).toHaveBeenCalledWith("/repo-b", "src/deep.ts");
  });

  it("returns a noop unsubscribe without a WsClient", () => {
    const off = initFollowDevice({
      openPath: vi.fn(),
      currentPath: () => null,
    });
    expect(() => off()).not.toThrow();
  });
});

describe("Tauri transport path (desktop/Android)", () => {
  it("publishes presence.set via protocolRequest when no WsClient exists", async () => {
    vi.useFakeTimers();
    enterTauri();
    publishFocusedPath("sess-9", "/tpub-a", "host-9");
    await vi.advanceTimersByTimeAsync(300);
    expect(protocolRequest).toHaveBeenCalledTimes(1);
    expect(protocolRequest).toHaveBeenCalledWith(
      "host-9",
      "presence.set",
      { sessionId: "sess-9", focusedPath: "/tpub-a" },
      "sess-9",
    );
  });

  it("subscribes on the mgp-presence-changed bridge event", async () => {
    enterTauri();
    setFollowEnabled(true);
    const openPath = vi.fn();
    const off = initFollowDevice({
      openPath,
      currentPath: () => "/repo-a",
    });
    await vi.waitFor(() => {
      expect(eventHandlers.has("mgp-presence-changed")).toBe(true);
    });
    const handler = eventHandlers.get("mgp-presence-changed")!;
    handler({
      payload: {
        clientId: "other-client",
        focusedPath: "/repo-z",
        hostId: "host-9",
        sessionId: "sess-9",
      },
    });
    expect(openPath).toHaveBeenCalledWith("/repo-z");

    off();
    expect(eventHandlers.has("mgp-presence-changed")).toBe(false);
  });
});
