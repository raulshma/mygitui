/**
 * AI tunnel (`hostTunnel.ts`): every request to a Host's opencode becomes
 * one `ai.http` Host stream, the reply is rebuilt as a `Response` whose
 * body streams chunk by chunk, and the managed-serve bridge reports what
 * the daemon said (password never included).
 */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Mock } from "vitest";

vi.mock("$lib/ipc/hosts", () => ({
  openHostStream: vi.fn(),
  hostOp: vi.fn(),
}));

import { hostOp, openHostStream } from "$lib/ipc/hosts";
import type { HostStreamClose } from "$lib/ipc/hosts";
import {
  hostIdForTunnelUrl,
  hostManagedServe,
  hostOpencodeDetect,
  tunnelBaseUrl,
  tunnelDispatcher,
  tunnelFetch,
} from "./hostTunnel";

/** One stream the mocked `openHostStream` handed out, steered by the test. */
interface FakeStream {
  hostId: string;
  kind: string;
  params: Record<string, unknown>;
  onData: (data: unknown) => void;
  cancel: Mock<() => void>;
  close(close: HostStreamClose): void;
  fail(err: unknown): void;
}

const streams: FakeStream[] = [];

beforeEach(() => {
  streams.length = 0;
  vi.mocked(openHostStream).mockImplementation((hostId, kind, params, onData) => {
    let close!: (close: HostStreamClose) => void;
    let fail!: (err: unknown) => void;
    const done = new Promise<HostStreamClose>((resolve, reject) => {
      close = resolve;
      fail = reject;
    });
    const stream: FakeStream = { hostId, kind, params, onData, cancel: vi.fn<() => void>(), close, fail };
    streams.push(stream);
    return { id: streams.length, cancel: stream.cancel, done };
  });
});

afterEach(() => {
  vi.mocked(hostOp).mockReset();
  vi.unstubAllGlobals();
});

/** Lets the request body read + stream open settle before the test steers it. */
async function opened(): Promise<void> {
  for (let i = 0; i < 200 && streams.length === 0; i += 1) {
    await new Promise<void>((resolve) => setTimeout(resolve, 0));
  }
}

function textOf(body: ReadableStream<Uint8Array>): Promise<string> {
  return new Response(body).text();
}

function decode(base64: string): string {
  return new TextDecoder().decode(Uint8Array.from(atob(base64), (c) => c.charCodeAt(0)));
}

describe("tunnel URLs", () => {
  it("builds a reserved-origin URL per Host and reads the Host back", () => {
    const url = tunnelBaseUrl("host id/with specials");
    expect(url.startsWith("http://mygitui-ai.invalid/")).toBe(true);
    expect(hostIdForTunnelUrl(url)).toBe("host id/with specials");
    expect(hostIdForTunnelUrl(new URL(`${url}/session`))).toBe("host id/with specials");
  });

  it("recognises only URLs under the reserved origin", () => {
    expect(hostIdForTunnelUrl("http://127.0.0.1:4096/session")).toBeNull();
    expect(hostIdForTunnelUrl("https://mygitui-ai.invalid/h1")).toBeNull();
    expect(hostIdForTunnelUrl("http://mygitui-ai.invalid")).toBeNull();
    expect(hostIdForTunnelUrl("http://mygitui-ai.invalid/")).toBeNull();
    expect(hostIdForTunnelUrl("http://mygitui-ai.invalid/%E0%A4%A")).toBeNull();
    expect(hostIdForTunnelUrl("not a url")).toBeNull();
  });
});

describe("tunnelFetch", () => {
  it("replays the request as one ai.http stream and streams the reply", async () => {
    const pending = tunnelFetch(
      "h1",
      `${tunnelBaseUrl("h1")}/session`,
      {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ text: "héllo" }),
      },
    );
    await opened();
    expect(streams).toHaveLength(1);
    const stream = streams[0]!;
    expect(stream.hostId).toBe("h1");
    expect(stream.kind).toBe("ai.http");
    expect(stream.params.method).toBe("POST");
    expect(stream.params.path).toBe("/session");
    expect(stream.params.headers).toEqual([["content-type", "application/json"]]);
    // The body travels as the request's exact UTF-8 bytes.
    expect(decode(stream.params.bodyB64 as string)).toBe(JSON.stringify({ text: "héllo" }));

    stream.onData({
      head: {
        status: 200,
        statusText: "OK",
        headers: [
          ["content-type", "text/event-stream"],
          ["content-length", "999"],
        ],
      },
    });
    const response = await pending;
    expect(response.status).toBe(200);
    expect(response.headers.get("content-type")).toBe("text/event-stream");
    // The streamed body has its own framing.
    expect(response.headers.has("content-length")).toBe(false);

    stream.onData({ chunk: btoa("hel") });
    stream.onData({ chunk: btoa("lo") });
    stream.close({ reason: "eof" });
    expect(await textOf(response.body!)).toBe("hello");
    expect(stream.cancel).not.toHaveBeenCalled();
  });

  it("refuses a request that is not for this Host's tunnel", async () => {
    await expect(tunnelFetch("h1", "http://127.0.0.1:4096/x")).rejects.toThrow(
      /not an AI tunnel URL/,
    );
    expect(streams).toHaveLength(0);
  });

  it("rejects when the tunnel closes before a response arrived", async () => {
    const pending = tunnelFetch("h1", `${tunnelBaseUrl("h1")}/global/health`);
    await opened();
    streams[0]!.close({ reason: "error", message: "running AI on this machine requires a full access grant" });
    await expect(pending).rejects.toThrow("running AI on this machine requires a full access grant");
  });

  it("rejects with the Host's reason when no message came", async () => {
    const pending = tunnelFetch("h1", `${tunnelBaseUrl("h1")}/global/health`);
    await opened();
    streams[0]!.close({ reason: "cancelled" });
    await expect(pending).rejects.toThrow("the AI tunnel closed before a response arrived");
  });

  it("errors the body when the Host dies mid-response", async () => {
    const pending = tunnelFetch("h1", `${tunnelBaseUrl("h1")}/event`);
    await opened();
    const stream = streams[0]!;
    stream.onData({ head: { status: 200, statusText: "", headers: [] } });
    const response = await pending;
    stream.onData({ chunk: btoa("partial") });
    stream.close({ reason: "error", message: "opencode connection closed mid-response" });
    await expect(textOf(response.body!)).rejects.toThrow(
      "opencode connection closed mid-response",
    );
  });

  it("errors the body when the connection drops mid-response", async () => {
    const pending = tunnelFetch("h1", `${tunnelBaseUrl("h1")}/event`);
    await opened();
    const stream = streams[0]!;
    stream.onData({ head: { status: 200, statusText: "", headers: [] } });
    const response = await pending;
    stream.fail(new Error("connection closed"));
    await expect(textOf(response.body!)).rejects.toThrow("connection closed");
  });

  it("an abort cancels the Host stream and rejects with an AbortError", async () => {
    const controller = new AbortController();
    const pending = tunnelFetch("h1", `${tunnelBaseUrl("h1")}/event`, {
      signal: controller.signal,
    });
    await opened();
    const stream = streams[0]!;
    stream.onData({ head: { status: 200, statusText: "", headers: [] } });
    const response = await pending;
    controller.abort();
    await expect(textOf(response.body!)).rejects.toMatchObject({ name: "AbortError" });
    expect(stream.cancel).toHaveBeenCalledTimes(1);
  });

  it("a bodiless status resolves without a body and releases the stream", async () => {
    const pending = tunnelFetch("h1", `${tunnelBaseUrl("h1")}/session`, { method: "DELETE" });
    await opened();
    const stream = streams[0]!;
    stream.onData({ head: { status: 204, statusText: "No Content", headers: [] } });
    const response = await pending;
    expect(response.status).toBe(204);
    expect(response.body).toBeNull();
    expect(stream.cancel).toHaveBeenCalledTimes(1);
  });

  it("cancelling the body read stops the Host stream", async () => {
    const pending = tunnelFetch("h1", `${tunnelBaseUrl("h1")}/event`);
    await opened();
    const stream = streams[0]!;
    stream.onData({ head: { status: 200, statusText: "", headers: [] } });
    const response = await pending;
    stream.onData({ chunk: btoa("first") });
    const reader = response.body!.getReader();
    expect(new TextDecoder().decode((await reader.read()).value)).toBe("first");
    await reader.cancel();
    expect(stream.cancel).toHaveBeenCalledTimes(1);
  });
});

describe("tunnelDispatcher", () => {
  it("sends tunnel URLs through the tunnel and everything else to fetch", async () => {
    const native = vi.fn(async () => new Response("direct"));
    vi.stubGlobal("fetch", native);

    const direct = await tunnelDispatcher("http://127.0.0.1:4096/config", { method: "GET" });
    expect(await direct.text()).toBe("direct");
    expect(native).toHaveBeenCalledTimes(1);
    expect(streams).toHaveLength(0);

    const tunneled = tunnelDispatcher(`${tunnelBaseUrl("h9")}/session`);
    await opened();
    expect(native).toHaveBeenCalledTimes(1);
    expect(streams[0]!.hostId).toBe("h9");
    streams[0]!.onData({ head: { status: 200, statusText: "", headers: [] } });
    streams[0]!.onData({ chunk: btoa("via host") });
    streams[0]!.close({ reason: "eof" });
    expect(await (await tunneled).text()).toBe("via host");
  });
});

describe("hostManagedServe", () => {
  it("reports the daemon's state over the tunnel URL and never a password", async () => {
    vi.mocked(hostOp).mockResolvedValue({ running: true, port: 4096, password: "secret" });
    const serve = hostManagedServe("h1", "Workstation");
    expect(await serve.status()).toEqual({
      running: true,
      url: tunnelBaseUrl("h1"),
      error: null,
      password: null,
    });
    expect(hostOp).toHaveBeenLastCalledWith("h1", "opencode_serve_status", {});
    vi.mocked(hostOp).mockResolvedValue({ running: true, password: "rotated" });
    expect(await serve.start()).toMatchObject({ running: true, password: null });
    expect(hostOp).toHaveBeenLastCalledWith("h1", "opencode_serve_start", {});
  });

  it("names the machine in failures", async () => {
    vi.mocked(hostOp).mockRejectedValue(new Error("Host unreachable"));
    const serve = hostManagedServe("h1", "Workstation");
    expect(await serve.status()).toEqual({
      running: false,
      url: null,
      error: "AI on Workstation: Host unreachable",
      password: null,
    });
    vi.mocked(hostOp).mockRejectedValue("");
    expect((await serve.start()).error).toBe("AI on Workstation: could not start opencode");
    vi.mocked(hostOp).mockResolvedValue({ running: false, error: "opencode is not installed" });
    expect((await serve.start()).error).toBe(
      "AI on Workstation: opencode is not installed",
    );
  });
});

describe("hostOpencodeDetect", () => {
  it("reads the daemon's detection and never throws", async () => {
    vi.mocked(hostOp).mockResolvedValue({ installed: true, version: "2.2.1" });
    expect(await hostOpencodeDetect("h1")).toEqual({ installed: true, version: "2.2.1" });
    vi.mocked(hostOp).mockResolvedValue({ installed: false });
    expect(await hostOpencodeDetect("h1")).toEqual({ installed: false, version: null });
    vi.mocked(hostOp).mockRejectedValue(new Error("offline"));
    expect(await hostOpencodeDetect("h1")).toEqual({ installed: false, version: null });
  });
});
