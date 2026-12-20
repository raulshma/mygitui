/**
 * AI tunnel — the assistant on a chosen machine.
 *
 * The opencode SDKs take a `fetch`, so a Host's opencode is reached by
 * giving them a synthetic base URL under a reserved, never-resolvable
 * origin (`http://mygitui-ai.invalid/<hostId>`) and a `fetch` that
 * recognises it: each request is replayed as one `ai.http` Host stream
 * (daemon side: `host/ai_proxy.rs`), which proxies it to that Host's
 * daemon-managed opencode and streams the response back chunk by chunk.
 * The Host adds its own serve password; this side never sees it.
 *
 * Everything else (the machine-serving opencode on this device, OpenRouter)
 * keeps going through the native `fetch`.
 *
 * Requires a Host running the `streams.aihttp.v1` capability and a Full
 * access grant — an agentic server executes with the Host user's
 * privileges (ADR 0015).
 */

import {
  hostOp,
  openHostStream,
  type HostStreamClose,
  type HostStreamHandle,
} from "$lib/ipc/hosts";
import type { FetchLike, ManagedServe, ManagedServeState } from "./opencode";

/** Reserved TLD (RFC 2606): no real request can ever land here. */
const TUNNEL_ORIGIN = "http://mygitui-ai.invalid";

/** Synthetic opencode base URL for the opencode on `hostId`. */
export function tunnelBaseUrl(hostId: string): string {
  return `${TUNNEL_ORIGIN}/${encodeURIComponent(hostId)}`;
}

/** The Host id a tunnel URL addresses (`null` when it is not one). */
export function hostIdForTunnelUrl(url: string | URL): string | null {
  let parsed: URL;
  try {
    parsed = new URL(url instanceof URL ? url.href : url);
  } catch {
    return null;
  }
  if (parsed.origin !== TUNNEL_ORIGIN) return null;
  const id = parsed.pathname.slice(1).split("/")[0] ?? "";
  if (id.length === 0) return null;
  try {
    return decodeURIComponent(id);
  } catch {
    return null;
  }
}

// ---------------------------------------------------------------------------
// base64 (bytes ↔ text) without a dependency; bodies are JSON-sized
// ---------------------------------------------------------------------------

function bytesToBase64(bytes: Uint8Array): string {
  let binary = "";
  const chunk = 0x8000;
  for (let i = 0; i < bytes.length; i += chunk) {
    binary += String.fromCharCode(...bytes.subarray(i, i + chunk));
  }
  return btoa(binary);
}

function base64ToBytes(text: string): Uint8Array {
  const binary = atob(text);
  const out = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) out[i] = binary.charCodeAt(i);
  return out;
}

// ---------------------------------------------------------------------------
// Stream payloads (mirror of the daemon's `ai.http` frames)
// ---------------------------------------------------------------------------

interface HeadFrame {
  head: { status?: unknown; statusText?: unknown; headers?: unknown };
}

interface ChunkFrame {
  chunk: string;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function isHead(value: unknown): value is HeadFrame {
  return isRecord(value) && isRecord(value.head);
}

function isChunk(value: unknown): value is ChunkFrame {
  return isRecord(value) && typeof value.chunk === "string";
}

function abortError(): DOMException {
  return new DOMException("The AI tunnel request was aborted", "AbortError");
}

/**
 * `fetch` for one Host's opencode. Accepts only tunnel URLs for `hostId`
 * (anything else rejects); resolves once the response head arrived, with
 * the body as a live stream. An `AbortSignal` cancels the Host stream.
 * Exported for tests — callers want {@link createTunnelDispatcher}.
 */
export function tunnelFetch(
  hostId: string,
  input: RequestInfo | URL,
  init?: RequestInit,
): Promise<Response> {
  return new Promise<Response>((resolve, reject) => {
    void (async () => {
      const base = tunnelBaseUrl(hostId);
      // `new Request` normalizes string/URL/Request inputs and merges init.
      const request = new Request(input, init);
      const href = request.url;
      if (href !== base && !href.startsWith(`${base}/`)) {
        reject(new Error(`not an AI tunnel URL for this Host: ${href}`));
        return;
      }
      const path = href.slice(base.length) || "/";
      const headers: [string, string][] = [];
      request.headers.forEach((value, name) => {
        headers.push([name, value]);
      });
      const body = request.body ? await request.arrayBuffer() : new ArrayBuffer(0);
      const bodyB64 =
        body.byteLength > 0 ? bytesToBase64(new Uint8Array(body)) : null;

      let settled = false;
      let aborted = request.signal.aborted;
      let handle: HostStreamHandle | null = null;
      let controller: ReadableStreamDefaultController<Uint8Array> | null = null;
      const bodyStream = new ReadableStream<Uint8Array>({
        start(c) {
          controller = c;
        },
        cancel() {
          handle?.cancel();
        },
      });
      const fail = (err: unknown): void => {
        if (settled) {
          controller?.error(err);
        } else {
          settled = true;
          reject(err instanceof Error ? err : new Error(String(err)));
        }
      };
      const onAbort = (): void => {
        aborted = true;
        handle?.cancel();
        fail(abortError());
      };
      if (aborted) {
        fail(abortError());
        return;
      }
      request.signal.addEventListener("abort", onAbort, { once: true });

      handle = openHostStream(
        hostId,
        "ai.http",
        { method: request.method, path, headers, bodyB64 },
        (data) => {
          if (isHead(data)) {
            if (settled) return;
            settled = true;
            const status =
              typeof data.head.status === "number" ? data.head.status : 502;
            const statusText =
              typeof data.head.statusText === "string" ? data.head.statusText : "";
            const responseHeaders = new Headers();
            if (Array.isArray(data.head.headers)) {
              for (const pair of data.head.headers) {
                if (
                  Array.isArray(pair) &&
                  typeof pair[0] === "string" &&
                  typeof pair[1] === "string"
                ) {
                  // Content length was computed before decoding; the
                  // streamed body has its own framing.
                  if (pair[0].toLowerCase() === "content-length") continue;
                  responseHeaders.append(pair[0], pair[1]);
                }
              }
            }
            // Bodies on these statuses are forbidden on a constructed
            // Response; the daemon sends none.
            const bodiless = status === 204 || status === 205 || status === 304;
            resolve(
              new Response(bodiless ? null : bodyStream, {
                status,
                statusText,
                headers: responseHeaders,
              }),
            );
            if (bodiless) handle?.cancel();
            return;
          }
          if (isChunk(data) && !aborted) {
            controller?.enqueue(base64ToBytes(data.chunk));
          }
        },
      );
      const settle = (outcome: HostStreamClose | "failed", err?: unknown): void => {
        request.signal.removeEventListener("abort", onAbort);
        if (aborted) return;
        if (outcome === "failed") {
          fail(err ?? new Error("the AI tunnel connection dropped"));
          return;
        }
        if (outcome.reason === "error") {
          fail(new Error(outcome.message ?? "the AI tunnel stream failed"));
          return;
        }
        if (!settled) {
          fail(new Error("the AI tunnel closed before a response arrived"));
          return;
        }
        controller?.close();
      };
      void handle.done.then(
        (close) => settle(close),
        (err: unknown) => settle("failed", err),
      );
    })().catch((err: unknown) => {
      reject(err instanceof Error ? err : new Error(String(err)));
    });
  });
}

/**
 * The opencode `fetch`: tunnel URLs go to their Host's opencode, every
 * other URL through the native `fetch` (this device's server). Installed
 * as the OpenCode provider's `fetchImpl`.
 */
export const tunnelDispatcher: FetchLike = async (input, init) => {
  const raw =
    typeof input === "string"
      ? input
      : input instanceof URL
        ? input.href
        : input.url;
  const hostId = hostIdForTunnelUrl(raw);
  if (hostId === null) return fetch(input, init);
  return tunnelFetch(hostId, input, init);
};

/** Daemon `opencode_detect` reply as served to a Client. */
interface HostOpencodeDetection {
  installed?: boolean;
  version?: string | null;
  major?: number | null;
}

/** Daemon `opencode_serve_status` reply (password stripped by the daemon's Client here). */
interface HostServeState {
  running?: boolean;
  url?: string | null;
  port?: number | null;
  error?: string | null;
  password?: string | null;
}

function tunnelError(err: unknown, fallback: string): string {
  return err instanceof Error && err.message.length > 0 ? err.message : fallback;
}

/**
 * Is opencode installed on `hostId`? A remote read (`opencode_detect`,
 * any grant); never throws.
 */
export async function hostOpencodeDetect(
  hostId: string,
): Promise<{ installed: boolean; version: string | null }> {
  try {
    const result = (await hostOp(hostId, "opencode_detect", {})) as HostOpencodeDetection;
    return {
      installed: result?.installed === true,
      version: typeof result?.version === "string" ? result.version : null,
    };
  } catch {
    return { installed: false, version: null };
  }
}

/**
 * The managed-serve bridge for the opencode on `hostId`: the daemon owns
 * the server (start/status are MGP ops), requests travel through the
 * tunnel. The serve password stays on the Host — the tunnel authenticates
 * itself — so the state reports `null`. Failures come back as an
 * `error` state naming the machine (the provider shows it verbatim).
 */
export function hostManagedServe(hostId: string, label = "the machine"): ManagedServe {
  const describe = (state: HostServeState | null): ManagedServeState => ({
    running: state?.running === true,
    url: state?.running === true ? tunnelBaseUrl(hostId) : null,
    error: state?.error ?? null,
    password: null,
  });
  const failed = (err: unknown, fallback: string): ManagedServeState => ({
    running: false,
    url: null,
    error: `AI on ${label}: ${tunnelError(err, fallback)}`,
    password: null,
  });
  return {
    status: async () => {
      try {
        return describe((await hostOp(hostId, "opencode_serve_status", {})) as HostServeState);
      } catch (err) {
        return failed(err, "Host unreachable");
      }
    },
    start: async () => {
      // Blocks until the Host's server accepts connections (Full access).
      try {
        const state = describe(
          (await hostOp(hostId, "opencode_serve_start", {})) as HostServeState,
        );
        // The registry reports a failed start as a stopped state with
        // its reason; name the machine there too.
        if (!state.running && state.error) {
          state.error = `AI on ${label}: ${state.error}`;
        }
        return state;
      } catch (err) {
        return failed(err, "could not start opencode");
      }
    },
  };
}
