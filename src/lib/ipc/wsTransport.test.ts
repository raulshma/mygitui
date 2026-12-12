import { describe, expect, it } from "vitest";
import {
  BROWSER_DEGRADED,
  decodeFrame,
  degradationLabel,
  encodeFrame,
  FRAME,
  MgpWsClient,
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
        else if (req.op === "session.open") result = { sessionId: "session-1" };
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
      client.close();
    } finally {
      g.WebSocket = prev;
    }
  });
});
