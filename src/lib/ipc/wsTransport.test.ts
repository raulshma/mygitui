import { describe, expect, it, vi } from "vitest";
import {
  BROWSER_DEGRADED,
  connectWithPairing,
  decodeFrame,
  degradationLabel,
  encodeFrame,
  forgetBrowserIdentity,
  FRAME,
  MgpUnreachableError,
  MgpWsClient,
  type BrowserIdentity,
  type MgpFrameKind,
} from "./wsTransport";

describe("mgp ws framing", () => {
  it("round-trips kind/id/payload (incl. >255 id)", () => {
    const payload = new TextEncoder().encode('{"op":"repo_status"}');
    const frame = encodeFrame(FRAME.REQUEST, 70000, payload);
    const decoded = decodeFrame(frame);
    expect(decoded.kind).toBe(FRAME.REQUEST);
    expect(decoded.id).toBe(70000);
    expect(new TextDecoder().decode(decoded.payload)).toBe('{"op":"repo_status"}');
  });

  it("all spec frame kinds are defined", () => {
    expect(FRAME.HELLO).toBe(0x01);
    expect(FRAME.EVENT).toBe(0x04);
    expect(FRAME.RESUME).toBe(0x0a);
  });
});

describe("browser degradations are labelled (spec 04.6)", () => {
  it("every degraded feature has a user-facing label", () => {
    for (const [feature, label] of Object.entries(BROWSER_DEGRADED)) {
      expect(label.length, feature).toBeGreaterThan(10);
      expect(degradationLabel(feature)).toBe(label);
    }
    expect(degradationLabel("repo_status")).toBeNull();
  });

  it("relay and ssh transports are explicitly excluded for browser", () => {
    expect(degradationLabel("relayTransport")).toContain("desktop");
    expect(degradationLabel("sshTransport")).toContain("desktop");
  });
});

describe("session injection after repo_open (mirrors desktop proxy)", () => {
  class FakeWebSocket {
    static OPEN = 1;
    static requests: Array<Record<string, unknown>> = [];
    readyState = 1;
    binaryType = "";
    onopen: (() => void) | null = null;
    onmessage: ((ev: { data: ArrayBuffer }) => void) | null = null;
    onclose: (() => void) | null = null;
    onerror: (() => void) | null = null;

    constructor(public url: string) {
      queueMicrotask(() => this.onopen?.());
    }

    send(data: Uint8Array): void {
      const frame = decodeFrame(data);
      if (frame.kind === FRAME.HELLO) {
        this.deliver(
          FRAME.HELLO,
          frame.id,
          JSON.stringify({
            protocol: { major: 1, minor: 0 },
            hostId: "host-1",
            fingerprint: "FP",
            daemonVersion: "test",
            displayName: "host",
            capabilities: [],
          }),
        );
        return;
      }
      if (frame.kind === FRAME.REQUEST) {
        const req = JSON.parse(new TextDecoder().decode(frame.payload)) as Record<
          string,
          unknown
        >;
        FakeWebSocket.requests.push(req);
        const params = (req.params ?? {}) as Record<string, unknown>;
        let result: unknown = {};
        if (req.op === "repo_open") result = { repo_id: "repo-1", root: params.path };
        else if (req.op === "session.open")
          result = { sessionId: "session-1", repoInfo: { repo_id: "repo-1" } };
        this.deliver(FRAME.RESPONSE, frame.id, JSON.stringify({ ok: true, result }));
      }
    }

    private deliver(kind: MgpFrameKind, id: number, body: string): void {
      const frame = encodeFrame(kind, id, new TextEncoder().encode(body));
      queueMicrotask(() => this.onmessage?.({ data: frame.buffer }));
    }

    close(): void {
      this.readyState = 3;
    }
  }

  it("opens a session on repo_open and injects its id into later ops", async () => {
    const g = globalThis as unknown as { WebSocket: unknown };
    const prev = g.WebSocket;
    FakeWebSocket.requests = [];
    g.WebSocket = FakeWebSocket;
    try {
      const client = new MgpWsClient("wss://host.invalid/mgp");
      await client.connect({ clientId: "c1", clientName: "test" }, "paired");
      const info = (await client.request("repo_open", { path: "/repo" })) as {
        repo_id: string;
      };
      expect(info.repo_id).toBe("repo-1");
      await client.request("repo_status", { repo_id: "repo-1" });
      const status = FakeWebSocket.requests.find((r) => r.op === "repo_status");
      expect(status?.sessionId).toBe("session-1");
      expect(
        FakeWebSocket.requests.some((r) => r.op === "session.open"),
      ).toBe(true);
      // The Session must open BEFORE repo_open (paired connections
      // attach as Observer until a Session exists, and repo_open is
      // mutating-classified), and repo_open itself carries it.
      expect(FakeWebSocket.requests.map((r) => r.op)).toEqual([
        "session.open",
        "repo_open",
        "repo_status",
      ]);
      const open = FakeWebSocket.requests.find((r) => r.op === "repo_open");
      expect(open?.sessionId).toBe("session-1");
      client.close();
    } finally {
      g.WebSocket = prev;
    }
  });
});

describe("event session_id normalization (Rust wire spelling)", () => {
  it("maps a daemon session_id event field to sessionId for handlers", async () => {
    class EventFakeWebSocket {
      static OPEN = 1;
      static instances: EventFakeWebSocket[] = [];
      readyState = 1;
      binaryType = "";
      onopen: (() => void) | null = null;
      onmessage: ((ev: { data: ArrayBuffer }) => void) | null = null;
      onclose: (() => void) | null = null;
      onerror: (() => void) | null = null;

      constructor(public url: string) {
        EventFakeWebSocket.instances.push(this);
        queueMicrotask(() => this.onopen?.());
      }

      send(data: Uint8Array): void {
        // Ack handshake/request frames like the suite's main fake so
        // connect() completes; the test drives events directly.
        const frame = decodeFrame(data);
        if (frame.kind === FRAME.HELLO) {
          const ack = encodeFrame(
            FRAME.HELLO,
            frame.id,
            new TextEncoder().encode(
              JSON.stringify({
                protocol: { major: 1, minor: 0 },
                hostId: "host-1",
                fingerprint: "FP",
                daemonVersion: "test",
                displayName: "host",
                capabilities: [],
              }),
            ),
          );
          queueMicrotask(() => this.onmessage?.({ data: ack.buffer }));
          return;
        }
        if (frame.kind === FRAME.REQUEST) {
          const body = JSON.stringify({
            ok: true,
            result: { host_id: "host-1", fingerprint: "fp-1" },
          });
          const resp = encodeFrame(
            FRAME.RESPONSE,
            frame.id,
            new TextEncoder().encode(body),
          );
          queueMicrotask(() => this.onmessage?.({ data: resp.buffer }));
        }
      }

      pushEvent(body: string): void {
        const frame = encodeFrame(
          FRAME.EVENT,
          0,
          new TextEncoder().encode(body),
        );
        queueMicrotask(() => this.onmessage?.({ data: frame.buffer }));
      }

      close(): void {
        this.readyState = 3;
      }
    }

    const g = globalThis as unknown as { WebSocket: unknown };
    const prev = g.WebSocket;
    g.WebSocket = EventFakeWebSocket;
    try {
      const client = new MgpWsClient("wss://host.invalid/mgp");
      const seen: Array<{ sessionId?: string; kind: string }> = [];
      client.onEvent((e) => seen.push({ sessionId: e.sessionId, kind: e.kind }));
      await client.connect({ clientId: "c1", clientName: "test" }, "paired");
      const sock = EventFakeWebSocket.instances[0]!;
      // Daemon (Rust) spelling:
      sock.pushEvent(
        JSON.stringify({
          seq: 1,
          ts: "t",
          kind: "git.changed",
          session_id: "s-9",
          data: {},
        }),
      );
      // Spec spelling passes through untouched:
      sock.pushEvent(
        JSON.stringify({
          seq: 2,
          ts: "t",
          kind: "git.changed",
          sessionId: "s-10",
          data: {},
        }),
      );
      await vi.waitFor(() => expect(seen).toHaveLength(2));
      expect(seen[0]!.sessionId).toBe("s-9");
      expect(seen[1]!.sessionId).toBe("s-10");
      client.close();
    } finally {
      g.WebSocket = prev;
    }
  });
});

describe("browser transport reconnection (Milestone 3)", () => {
  class DropFakeWebSocket {
    static OPEN = 1;
    static instances: DropFakeWebSocket[] = [];
    readyState = 1;
    binaryType = "";
    onopen: (() => void) | null = null;
    onmessage: ((ev: { data: ArrayBuffer }) => void) | null = null;
    onclose: (() => void) | null = null;
    onerror: (() => void) | null = null;

    constructor(public url: string) {
      DropFakeWebSocket.instances.push(this);
      queueMicrotask(() => this.onopen?.());
    }

    send(data: Uint8Array): void {
      const frame = decodeFrame(data);
      if (frame.kind === FRAME.HELLO) {
        this.deliver(
          FRAME.HELLO,
          frame.id,
          JSON.stringify({
            protocol: { major: 1, minor: 0 },
            hostId: "host-1",
            fingerprint: "FP",
            daemonVersion: "test",
            displayName: "host",
            capabilities: [],
          }),
        );
        return;
      }
      if (frame.kind === FRAME.REQUEST) {
        this.deliver(
          FRAME.RESPONSE,
          frame.id,
          JSON.stringify({ ok: true, result: { pong: true } }),
        );
      }
    }

    private deliver(kind: MgpFrameKind, id: number, body: string): void {
      const frame = encodeFrame(kind, id, new TextEncoder().encode(body));
      queueMicrotask(() => this.onmessage?.({ data: frame.buffer }));
    }

    /** Simulate the Host going away mid-connection. */
    serverDrop(): void {
      this.readyState = 3;
      this.onclose?.();
    }

    close(): void {
      this.readyState = 3;
    }
  }

  it("reconnects with the same identity after an unexpected drop", async () => {
    const g = globalThis as unknown as { WebSocket: unknown };
    const prev = g.WebSocket;
    DropFakeWebSocket.instances = [];
    g.WebSocket = DropFakeWebSocket;
    try {
      const client = new MgpWsClient("wss://host.invalid/mgp", {
        reconnectBaseDelayMs: 10,
        reconnectMaxDelayMs: 20,
      });
      const transitions: boolean[] = [];
      client.onConnectionChange((up) => transitions.push(up));
      await client.connect({ clientId: "c1", clientName: "test" }, "paired");
      expect(client.ack?.hostId).toBe("host-1");
      expect(DropFakeWebSocket.instances).toHaveLength(1);

      DropFakeWebSocket.instances[0]!.serverDrop();
      expect(client.ack).toBeNull();
      expect(client.isConnected()).toBe(false);

      await vi.waitFor(() => expect(client.isConnected()).toBe(true), {
        timeout: 3_000,
        interval: 10,
      });
      expect(DropFakeWebSocket.instances.length).toBeGreaterThanOrEqual(2);
      await expect(client.request("host.info", {})).resolves.toEqual({ pong: true });
      expect(transitions).toContain(false);
      expect(transitions[transitions.length - 1]).toBe(true);

      // Intentional close never reconnects.
      const before = DropFakeWebSocket.instances.length;
      client.close();
      await new Promise((r) => setTimeout(r, 80));
      expect(DropFakeWebSocket.instances).toHaveLength(before);
    } finally {
      g.WebSocket = prev;
    }
  });
});

describe("a connect attempt is bounded (socket-open timeout)", () => {
  /** The Host answers: the socket opens and acks every HELLO. */
  class OpeningSocket {
    static OPEN = 1;
    static instances: OpeningSocket[] = [];
    readyState = 0;
    binaryType = "";
    onopen: (() => void) | null = null;
    onmessage: ((ev: { data: ArrayBuffer }) => void) | null = null;
    onclose: (() => void) | null = null;
    onerror: (() => void) | null = null;

    constructor(public url: string) {
      OpeningSocket.instances.push(this);
      queueMicrotask(() => {
        this.readyState = 1;
        this.onopen?.();
      });
    }

    send(data: Uint8Array): void {
      const frame = decodeFrame(data);
      if (frame.kind !== FRAME.HELLO) return;
      const ack = encodeFrame(
        FRAME.HELLO,
        frame.id,
        new TextEncoder().encode(
          JSON.stringify({
            protocol: { major: 1, minor: 0 },
            hostId: "host-1",
            fingerprint: "FP",
            daemonVersion: "test",
            displayName: "host",
            capabilities: [],
          }),
        ),
      );
      queueMicrotask(() => this.onmessage?.({ data: ack.buffer }));
    }

    /** The Host goes away mid-connection. */
    serverDrop(): void {
      this.readyState = 3;
      this.onclose?.();
    }

    close(): void {
      this.readyState = 3;
    }
  }

  /**
   * A route that black-holes the upgrade: the request is neither
   * accepted nor refused, so the socket fires no `open`, no `error`.
   * (A dev server's listener holds a non-HMR upgrade exactly like
   * this.)
   */
  class SilentSocket {
    static OPEN = 1;
    static instances: SilentSocket[] = [];
    readyState = 0;
    binaryType = "";
    onopen: (() => void) | null = null;
    onmessage: ((ev: { data: ArrayBuffer }) => void) | null = null;
    onclose: (() => void) | null = null;
    onerror: (() => void) | null = null;

    constructor(public url: string) {
      SilentSocket.instances.push(this);
    }

    send(): void {}

    /** What a browser does to a connecting socket: an `error`, then a
     * `close`, on later tasks. */
    close(): void {
      this.readyState = 3;
      queueMicrotask(() => {
        this.onerror?.();
        this.onclose?.();
      });
    }
  }

  /**
   * Opens, but leaves the HELLO unanswered until the test refuses it:
   * the socket is open and not yet handshaked, where a client that
   * stays the page's transport can already be sending.
   */
  class UnhandshakedSocket {
    static OPEN = 1;
    static instances: UnhandshakedSocket[] = [];
    readyState = 0;
    binaryType = "";
    onopen: (() => void) | null = null;
    onmessage: ((ev: { data: ArrayBuffer }) => void) | null = null;
    onclose: (() => void) | null = null;
    onerror: (() => void) | null = null;

    constructor(public url: string) {
      UnhandshakedSocket.instances.push(this);
      queueMicrotask(() => {
        this.readyState = 1;
        this.onopen?.();
      });
    }

    send(): void {}

    /** The Host refuses the pending HELLO (`hello refused`). */
    refuse(): void {
      const frame = encodeFrame(
        FRAME.RESPONSE,
        0,
        new TextEncoder().encode(
          JSON.stringify({ ok: false, error: { code: "unauthenticated", message: "hello refused" } }),
        ),
      );
      queueMicrotask(() => this.onmessage?.({ data: frame.buffer }));
    }

    close(): void {
      this.readyState = 3;
      queueMicrotask(() => this.onclose?.());
    }
  }

  /**
   * What the daemon does for a key it does not know on a `paired`
   * Hello: an ack with no challenge, then `hello refused` and the
   * connection closed. On a `pairing` Hello it acks and answers.
   */
  class UnpairedHostSocket {
    static OPEN = 1;
    static modes: string[] = [];
    readyState = 0;
    binaryType = "";
    onopen: (() => void) | null = null;
    onmessage: ((ev: { data: ArrayBuffer }) => void) | null = null;
    onclose: (() => void) | null = null;
    onerror: (() => void) | null = null;

    constructor(public url: string) {
      queueMicrotask(() => {
        this.readyState = 1;
        this.onopen?.();
      });
    }

    send(data: Uint8Array): void {
      const frame = decodeFrame(data);
      const reply = (
        kind: MgpFrameKind,
        body: string,
      ): Uint8Array<ArrayBuffer> =>
        encodeFrame(kind, frame.id, new TextEncoder().encode(body));
      if (frame.kind === FRAME.REQUEST) {
        queueMicrotask(() =>
          this.onmessage?.({
            data: reply(FRAME.RESPONSE, JSON.stringify({ ok: true, result: {} })).buffer,
          }),
        );
        return;
      }
      if (frame.kind !== FRAME.HELLO) return;
      const hello = JSON.parse(new TextDecoder().decode(frame.payload)) as {
        auth_mode?: string;
      };
      UnpairedHostSocket.modes.push(hello.auth_mode ?? "");
      queueMicrotask(() =>
        this.onmessage?.({
          data: reply(
            FRAME.HELLO,
            JSON.stringify({
              protocol: { major: 1, minor: 0 },
              hostId: "host-1",
              fingerprint: "FP",
              daemonVersion: "test",
              displayName: "host",
              capabilities: [],
            }),
          ).buffer,
        }),
      );
      if (hello.auth_mode === "paired") {
        // ...and the connection is closed right after.
        queueMicrotask(() => {
          this.readyState = 3;
          this.onclose?.();
        });
      }
    }

    close(): void {
      this.readyState = 3;
      queueMicrotask(() => this.onclose?.());
    }
  }

  const IDENTITY: BrowserIdentity = { clientId: "c1", clientName: "test" };
  const HOST = "wss://host.invalid/mgp";
  const POLL = { timeout: 3_000, interval: 10 } as const;

  /** Swaps the page's `WebSocket`; returns the restore fn. */
  function serveWith<T>(socket: { new (url: string): T }): () => void {
    const g = globalThis as unknown as { WebSocket: unknown };
    const prev = g.WebSocket;
    g.WebSocket = socket;
    return () => {
      g.WebSocket = prev;
    };
  }

  it("gives up on a socket that never opens, and holds nothing against the next attempt", async () => {
    OpeningSocket.instances = [];
    SilentSocket.instances = [];
    const restore = serveWith(SilentSocket);
    try {
      const client = new MgpWsClient("wss://host.invalid/mgp", {
        connectTimeoutMs: 20,
      });
      await expect(
        client.connect(IDENTITY, "paired"),
      ).rejects.toBeInstanceOf(MgpUnreachableError);

      // The attempt released its socket: it is closed, and nothing
      // listens for a late `open` or the `close` that follows.
      const silent = SilentSocket.instances[0]!;
      expect(silent.readyState).toBe(3);
      expect(silent.onopen).toBeNull();
      expect(silent.onclose).toBeNull();
      expect(client.isConnected()).toBe(false);

      // The same client reaches a Host that answers.
      restore();
      OpeningSocket.instances = [];
      const restoreOpening = serveWith(OpeningSocket);
      try {
        await expect(client.connect(IDENTITY, "paired")).resolves.toMatchObject({
          hostId: "host-1",
        });
        expect(client.isConnected()).toBe(true);
        client.close();
      } finally {
        restoreOpening();
      }
    } finally {
      restore();
    }
  });

  it("a hung reconnect attempt does not wedge the reconnect loop", async () => {
    OpeningSocket.instances = [];
    const restore = serveWith(OpeningSocket);
    const client = new MgpWsClient("wss://host.invalid/mgp", {
      reconnectBaseDelayMs: 10,
      reconnectMaxDelayMs: 20,
      connectTimeoutMs: 20,
    });
    try {
      const transitions: boolean[] = [];
      client.onConnectionChange((up) => transitions.push(up));
      await client.connect(IDENTITY, "paired");

      // The Host drops, and its address now black-holes the retry.
      OpeningSocket.instances[0]!.serverDrop();
      const restoreSilent = serveWith(SilentSocket);
      try {
        SilentSocket.instances = [];
        // Every attempt gives up, and the loop keeps going: a second
        // socket goes out without anyone nudging the client.
        await vi.waitFor(
          () => expect(SilentSocket.instances.length).toBeGreaterThanOrEqual(2),
          POLL,
        );
        // Each socket it gave up on is closed; only the newest can
        // still be waiting.
        expect(
          SilentSocket.instances.filter((s) => s.readyState !== 3).length,
        ).toBeLessThanOrEqual(1);
        expect(client.isConnected()).toBe(false);
        // Giving up on a socket that never opened is not a "Host went
        // away" transition.
        expect(transitions).toEqual([true, false]);
      } finally {
        restoreSilent();
      }

      // The Host is back: the loop is still alive and reaches it.
      await vi.waitFor(() => expect(client.isConnected()).toBe(true), POLL);
      expect(transitions[transitions.length - 1]).toBe(true);
    } finally {
      // A failed assertion must not leave this loop running into the
      // next test.
      client.close();
      restore();
    }
  });

  it("an unreachable Host resolves null without the pairing ceremony", async () => {
    /** The connection is refused outright: unreachable, reported at once. */
    class RefusedSocket {
      static OPEN = 1;
      static instances: RefusedSocket[] = [];
      readyState = 0;
      binaryType = "";
      onopen: (() => void) | null = null;
      onmessage: ((ev: { data: ArrayBuffer }) => void) | null = null;
      onclose: (() => void) | null = null;
      onerror: (() => void) | null = null;

      constructor(public url: string) {
        RefusedSocket.instances.push(this);
        queueMicrotask(() => this.onerror?.());
      }

      send(): void {}

      close(): void {
        this.readyState = 3;
      }
    }

    // A paired identity: left to itself, the failed first connect would
    // fall through to pair.begin and prompt for a code.
    RefusedSocket.instances = [];
    const restore = serveWith(RefusedSocket);
    try {
      const promptCode = vi.fn(async () => "123456");
      const client = await connectWithPairing(
        "wss://host.invalid/mgp",
        { ...IDENTITY, pubkeyB64: "pk", signHex: async () => "ff" },
        promptCode,
      );
      expect(client).toBeNull();
      // One socket, not a pairing one too.
      expect(RefusedSocket.instances).toHaveLength(1);
      expect(promptCode).not.toHaveBeenCalled();
    } finally {
      restore();
    }
  });

  it("a refused paired handshake still leads into the pairing ceremony", async () => {
    /** Opens; refuses paired auth for this key, accepts pairing mode. */
    class RefusingSocket {
      static OPEN = 1;
      static instances: RefusingSocket[] = [];
      static modes: string[] = [];
      readyState = 0;
      binaryType = "";
      onopen: (() => void) | null = null;
      onmessage: ((ev: { data: ArrayBuffer }) => void) | null = null;
      onclose: (() => void) | null = null;
      onerror: (() => void) | null = null;

      constructor(public url: string) {
        RefusingSocket.instances.push(this);
        queueMicrotask(() => {
          this.readyState = 1;
          this.onopen?.();
        });
      }

      send(data: Uint8Array): void {
        const frame = decodeFrame(data);
        const reply = (
          kind: MgpFrameKind,
          body: string,
        ): Uint8Array<ArrayBuffer> => encodeFrame(kind, frame.id, new TextEncoder().encode(body));
        if (frame.kind === FRAME.REQUEST) {
          // pair.begin is accepted; the test's prompt then declines.
          queueMicrotask(() =>
            this.onmessage?.({
              data: reply(FRAME.RESPONSE, JSON.stringify({ ok: true, result: {} })).buffer,
            }),
          );
          return;
        }
        if (frame.kind !== FRAME.HELLO) return;
        const hello = JSON.parse(
          new TextDecoder().decode(frame.payload),
        ) as { auth_mode?: string };
        RefusingSocket.modes.push(hello.auth_mode ?? "");
        const ack =
          hello.auth_mode === "paired"
            ? reply(
                FRAME.RESPONSE,
                JSON.stringify({
                  ok: false,
                  error: { code: "unknown_client", message: "not paired" },
                }),
              )
            : reply(
                FRAME.HELLO,
                JSON.stringify({
                  protocol: { major: 1, minor: 0 },
                  hostId: "host-1",
                  fingerprint: "FP",
                  daemonVersion: "test",
                  displayName: "host",
                  capabilities: [],
                }),
              );
        queueMicrotask(() => this.onmessage?.({ data: ack.buffer }));
      }

      close(): void {
        this.readyState = 3;
      }
    }

    RefusingSocket.instances = [];
    RefusingSocket.modes = [];
    const restore = serveWith(RefusingSocket);
    try {
      // The user declines the code: the ceremony ran, and that is the
      // reason the result is null.
      const promptCode = vi.fn(async () => null);
      const client = await connectWithPairing(
        "wss://host.invalid/mgp",
        { ...IDENTITY, pubkeyB64: "pk", signHex: async () => "ff" },
        promptCode,
      );
      expect(client).toBeNull();
      expect(RefusingSocket.modes[0]).toBe("paired");
      expect(RefusingSocket.modes[1]).toBe("pairing");
      expect(promptCode).toHaveBeenCalledTimes(1);
    } finally {
      restore();
    }
  });

  it("a Host that acks an unpaired client, then closes, still leads into the pairing ceremony", async () => {
    // `connect` resolves on that ack (it carries no challenge): only
    // the `host.info` probe finds the socket gone. A boot that skipped
    // the probe would mount on a dead connection and never pair.
    UnpairedHostSocket.modes = [];
    const restore = serveWith(UnpairedHostSocket);
    try {
      const promptCode = vi.fn(async () => null);
      const client = await connectWithPairing(
        HOST,
        { ...IDENTITY, pubkeyB64: "pk", signHex: async () => "ff" },
        promptCode,
      );
      expect(client).toBeNull();
      expect(UnpairedHostSocket.modes).toEqual(["paired", "pairing"]);
      expect(promptCode).toHaveBeenCalledTimes(1);
    } finally {
      restore();
    }
  });

  it("a request sent on a reconnecting socket that then fails its handshake is rejected, not stranded", async () => {
    OpeningSocket.instances = [];
    const restore = serveWith(OpeningSocket);
    const client = new MgpWsClient(HOST, {
      reconnectBaseDelayMs: 10,
      reconnectMaxDelayMs: 20,
      connectTimeoutMs: 20,
    });
    try {
      await client.connect(IDENTITY, "paired");

      // The Host drops; its replacement opens but does not ack the
      // HELLO. The client is still the page's transport, so a request
      // goes out on the open, unhandshaked socket.
      OpeningSocket.instances[0]!.serverDrop();
      const restoreUnhandshaked = serveWith(UnhandshakedSocket);
      try {
        UnhandshakedSocket.instances = [];
        await vi.waitFor(
          () => expect(UnhandshakedSocket.instances[0]?.readyState).toBe(1),
          POLL,
        );
        let settled = false;
        const request = client.request("host.info");
        void request.then(
          () => {
            settled = true;
          },
          () => {
            settled = true;
          },
        );
        await Promise.resolve();
        expect(settled, "the request is waiting for its answer").toBe(false);

        // The handshake fails: the socket is released, and with it the
        // request — nothing else would ever end it.
        UnhandshakedSocket.instances[0]!.refuse();
        await expect(request).rejects.toThrow("connection closed");
        expect(UnhandshakedSocket.instances[0]!.readyState).toBe(3);
      } finally {
        restoreUnhandshaked();
      }
    } finally {
      client.close();
      restore();
    }
  });

  it("an intentional close during the socket-open wait ends the attempt and reconnects nothing", async () => {
    SilentSocket.instances = [];
    const restore = serveWith(SilentSocket);
    const client = new MgpWsClient(HOST, { connectTimeoutMs: 20 });
    try {
      const connecting = client.connect(IDENTITY, "paired");
      await vi.waitFor(() => expect(SilentSocket.instances).toHaveLength(1), POLL);
      client.close();
      await expect(connecting).rejects.toBeInstanceOf(MgpUnreachableError);
      // The browser's `error`/`close` pair lands on nobody, and no
      // further socket goes out.
      await new Promise((r) => setTimeout(r, 80));
      expect(SilentSocket.instances).toHaveLength(1);
      const socket = SilentSocket.instances[0]!;
      expect(socket.onerror).toBeNull();
      expect(socket.onclose).toBeNull();
    } finally {
      client.close();
      restore();
    }
  });
});

describe("browser identity forget (M6, Q63)", () => {
  it("removes the localStorage fallback id and never throws without IndexedDB", async () => {
    const KEY = "mygitui.browser.clientId";
    globalThis.localStorage.setItem(KEY, "client_seed");
    // jsdom has no IndexedDB: the IDB leg must fail soft, the
    // localStorage leg must still clear.
    await expect(forgetBrowserIdentity()).resolves.toBeUndefined();
    expect(globalThis.localStorage.getItem(KEY)).toBeNull();
  });

  it("deletes the IndexedDB identity record when IDB is present", async () => {
    const deleted: string[] = [];
    const fakeDb = {
      transaction: () => ({
        objectStore: () => ({
          delete: (key: string) => {
            deleted.push(key);
            return { set onsuccess(fn: () => void) { fn(); }, set onerror(_fn: () => void) {} } as unknown as IDBRequest<IDBValidKey>;
          },
        }),
      }),
      close: () => {},
    };
    const fakeIdb = {
      open: () => {
        const req = {} as IDBOpenDBRequest;
        queueMicrotask(() => {
          (req as unknown as { result: unknown }).result = fakeDb;
          req.onsuccess?.(new Event("success"));
        });
        return req;
      },
    };
    const g = globalThis as unknown as { indexedDB?: unknown };
    const prev = g.indexedDB;
    g.indexedDB = fakeIdb;
    try {
      await forgetBrowserIdentity();
      expect(deleted).toEqual(["identity"]);
    } finally {
      g.indexedDB = prev;
    }
  });
});

describe("log.pages streams over StreamOpen/Data/Close", () => {
  class FakeStreamSocket {
    static OPEN = 1;
    static instances: FakeStreamSocket[] = [];
    readyState = 1;
    binaryType = "";
    onopen: (() => void) | null = null;
    onmessage: ((ev: { data: ArrayBuffer }) => void) | null = null;
    onclose: (() => void) | null = null;
    onerror: (() => void) | null = null;
    sent: Array<{ kind: number; id: number; body: string }> = [];

    constructor(public url: string) {
      FakeStreamSocket.instances.push(this);
      queueMicrotask(() => this.onopen?.());
    }

    send(data: Uint8Array): void {
      const frame = decodeFrame(data);
      this.sent.push({
        kind: frame.kind,
        id: frame.id,
        body: new TextDecoder().decode(frame.payload),
      });
      if (frame.kind === FRAME.HELLO) {
        this.deliver(
          FRAME.HELLO,
          frame.id,
          JSON.stringify({
            protocol: { major: 1, minor: 0 },
            hostId: "host-1",
            fingerprint: "FP",
            daemonVersion: "test",
            displayName: "host",
            capabilities: [],
          }),
        );
      }
    }

    deliver(kind: MgpFrameKind, id: number, body: string): void {
      const frame = encodeFrame(kind, id, new TextEncoder().encode(body));
      // Defer like a real socket: sendHello registers its waiter
      // after send() returns, so a synchronous ack would be lost.
      queueMicrotask(() => this.onmessage?.({ data: frame.buffer }));
    }

    drop(): void {
      this.readyState = 3;
      this.onclose?.();
    }

    close(): void {
      this.drop();
    }
  }

  async function connectedClient(): Promise<{
    client: MgpWsClient;
    socket: FakeStreamSocket;
  }> {
    const g = globalThis as unknown as { WebSocket: unknown };
    FakeStreamSocket.instances = [];
    g.WebSocket = FakeStreamSocket;
    const client = new MgpWsClient("wss://host.invalid/mgp");
    await client.connect({ clientId: "c1", clientName: "test" }, "paired");
    const socket = FakeStreamSocket.instances[0]!;
    return { client, socket };
  }

  it("sends STREAM_OPEN, routes STREAM_DATA, resolves done on eof close", async () => {
    const { client, socket } = await connectedClient();
    const pages: unknown[] = [];
    const handle = client.openStream(
      "log.pages",
      { repo_id: "repo-1", filter: {} },
      (data) => pages.push(data),
    );
    const open = socket.sent.find((f) => f.kind === FRAME.STREAM_OPEN);
    expect(open?.id).toBe(handle.id);
    expect(JSON.parse(open!.body)).toEqual({
      streamKind: "log.pages",
      repo_id: "repo-1",
      filter: {},
    });

    socket.deliver(
      FRAME.STREAM_DATA,
      handle.id,
      JSON.stringify({ page: { commits: [], next_cursor: "c1" } }),
    );
    socket.deliver(
      FRAME.STREAM_DATA,
      handle.id,
      JSON.stringify({ page: { commits: [], next_cursor: null } }),
    );
    // Deliveries land on microtasks (see FakeStreamSocket.deliver).
    await Promise.resolve();
    expect(pages).toEqual([
      { page: { commits: [], next_cursor: "c1" } },
      { page: { commits: [], next_cursor: null } },
    ]);

    socket.deliver(
      FRAME.STREAM_CLOSE,
      handle.id,
      JSON.stringify({ reason: "eof" }),
    );
    await expect(handle.done).resolves.toEqual({ reason: "eof" });
    client.close();
  });

  it("cancel sends STREAM_CLOSE, resolves cancelled, ignores late data", async () => {
    const { client, socket } = await connectedClient();
    const pages: unknown[] = [];
    const handle = client.openStream("log.pages", { repo_id: "r" }, (data) =>
      pages.push(data),
    );
    handle.cancel();
    const close = socket.sent.find((f) => f.kind === FRAME.STREAM_CLOSE);
    expect(close?.id).toBe(handle.id);
    await expect(handle.done).resolves.toEqual({ reason: "cancelled" });

    socket.deliver(
      FRAME.STREAM_DATA,
      handle.id,
      JSON.stringify({ page: { commits: [1] } }),
    );
    await Promise.resolve();
    expect(pages).toEqual([]);
    client.close();
  });

  it("error close rejects done with the Host message", async () => {
    const { client, socket } = await connectedClient();
    const handle = client.openStream("log.pages", { repo_id: "r" }, () => {});
    socket.deliver(
      FRAME.STREAM_CLOSE,
      handle.id,
      JSON.stringify({ reason: "error", message: "access revoked" }),
    );
    await expect(handle.done).rejects.toThrowError("access revoked");
    client.close();
  });

  it("socket drop rejects a pending stream", async () => {
    const { client, socket } = await connectedClient();
    const handle = client.openStream("log.pages", { repo_id: "r" }, () => {});
    socket.drop();
    await expect(handle.done).rejects.toThrowError("connection closed");
  });
});
