/**
 * Browser MGP transport (spec 01.5): the same Svelte frontend speaking
 * MGP/1 directly over WSS to the daemon that served this bundle. This is
 * the ONLY browser transport — Relay and SSH are labelled exclusions
 * (ADR 0003 consequence, spec 04.6).
 *
 * Framing over WebSocket: each binary message is one frame body
 * (`kind‖u64le id‖payload`, no length prefix) — mirrors `mgp.rs`.
 */

export const FRAME = {
  HELLO: 0x01,
  REQUEST: 0x02,
  RESPONSE: 0x03,
  EVENT: 0x04,
  STREAM_OPEN: 0x05,
  STREAM_DATA: 0x06,
  STREAM_CLOSE: 0x07,
  PING: 0x08,
  PONG: 0x09,
  RESUME: 0x0a,
} as const;

/** MGP frame kind (mirrors `mgp.rs::kind`); the wire byte stays a
 * number, the typed union keeps call sites honest. */
export type MgpFrameKind = (typeof FRAME)[keyof typeof FRAME];

export interface MgpFrame {
  kind: MgpFrameKind;
  id: number;
  payload: Uint8Array;
}

export function encodeFrame(kind: MgpFrameKind, id: number, payload: Uint8Array): Uint8Array<ArrayBuffer> {
  const out = new Uint8Array(9 + payload.length);
  out[0] = kind;
  const view = new DataView(out.buffer);
  view.setBigUint64(1, BigInt(id), true);
  out.set(payload, 9);
  return out;
}

export function decodeFrame(body: Uint8Array): MgpFrame {
  if (body.length < 9) throw new Error("truncated mgp frame");
  const view = new DataView(body.buffer, body.byteOffset, body.byteLength);
  const id = Number(view.getBigUint64(1, true));
  return { kind: body[0] as MgpFrameKind, id, payload: body.slice(9) };
}

export interface HelloAck {
  protocol: { major: number; minor: number };
  hostId: string;
  fingerprint: string;
  daemonVersion: string;
  displayName: string;
  capabilities: string[];
  auth_challenge?: string;
}

export interface MgpEvent {
  seq: number;
  ts: string;
  kind: string;
  sessionId?: string;
  data: unknown;
}

/** Browser-degraded capabilities (spec 04.6): unavailable in browser, each
 * labelled at point of use. */
export const BROWSER_DEGRADED: Record<string, string> = {
  popout: "Popout windows are desktop-only (browser-degraded).",
  externalEditor: "External editors/mergetool launch on the desktop Client; the built-in editor is used here.",
  mergetool: "External mergetool streams to the desktop Client; use the built-in merge editor here.",
  osFileDialog: "OS file dialogs are desktop-only; use the in-app Host path picker.",
  clipboardFiles: "OS clipboard file lists are desktop-only; use in-app transfers.",
  deepLink: "mygitui:// deep links are desktop-only.",
  updater: "Updates arrive with the next daemon bundle (no in-browser updater).",
  relayTransport: "Relay transport requires the desktop Client (browser × Relay excluded).",
  sshTransport: "SSH transport requires the desktop Client (browser × SSH excluded).",
};

export function degradationLabel(feature: string): string | null {
  return BROWSER_DEGRADED[feature] ?? null;
}

export interface BrowserIdentity {
  clientId: string;
  clientName: string;
  /** base64 raw Ed25519 public key (for pair.begin). */
  pubkeyB64?: string;
  /** Ed25519 sign over the host nonce (hex). Absent when WebCrypto
   * Ed25519 is unavailable — pairing-mode fallback stays available. */
  signHex?: (nonce: Uint8Array) => Promise<string>;
}

function hex(bytes: Uint8Array): string {
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

function unhex(s: string): Uint8Array {
  const out = new Uint8Array(s.length / 2);
  for (let i = 0; i < out.length; i++) {
    out[i] = parseInt(s.slice(2 * i, 2 * i + 2), 16);
  }
  return out;
}

/**
 * Loads (or mints) the browser Client identity. Key material lives in
 * IndexedDB as a non-extractable WebCrypto key (spec 07.2.2); clearing
 * site data = new ClientId = re-pair (labelled).
 */
interface StoredIdentity {
  clientId: string;
  pubkeyB64: string;
  keyPair: CryptoKeyPair;
}

function idbOpen(): Promise<IDBDatabase> {
  return new Promise((resolve, reject) => {
    const req = indexedDB.open("mygitui-browser-identity", 1);
    req.onupgradeneeded = () => {
      req.result.createObjectStore("keys");
    };
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => reject(req.error);
  });
}

function idbGet(db: IDBDatabase): Promise<StoredIdentity | undefined> {
  return new Promise((resolve, reject) => {
    const req = db.transaction("keys", "readonly").objectStore("keys").get("identity");
    req.onsuccess = () => resolve(req.result as StoredIdentity | undefined);
    req.onerror = () => reject(req.error);
  });
}

function idbPut(db: IDBDatabase, value: StoredIdentity): Promise<void> {
  return new Promise((resolve, reject) => {
    const req = db.transaction("keys", "readwrite").objectStore("keys").put(value, "identity");
    req.onsuccess = () => resolve();
    req.onerror = () => reject(req.error);
  });
}

function b64(bytes: Uint8Array): string {
  let bin = "";
  for (const b of bytes) bin += String.fromCharCode(b);
  return btoa(bin);
}

/**
 * Loads (or mints) the browser Client identity, persisted in IndexedDB
 * as a non-extractable WebCrypto keypair (structured-cloneable into IDB;
 * spec 07.2.2) so the pairing record survives reloads. Clearing site
 * data = new ClientId = re-pair (labelled).
 */
export async function loadBrowserIdentity(): Promise<BrowserIdentity> {
  const subtle = globalThis.crypto?.subtle;
  try {
    const db = await idbOpen();
    const stored = await idbGet(db);
    if (stored) {
      return identityFromStored(stored);
    }
    if (subtle && "generateKey" in subtle) {
      const keyPair = (await subtle.generateKey({ name: "Ed25519" }, false, [
        "sign",
        "verify",
      ])) as CryptoKeyPair;
      const rawPub = new Uint8Array(
        await subtle.exportKey("raw", keyPair.publicKey),
      );
      const fresh: StoredIdentity = {
        clientId: `client_${crypto.randomUUID()}`,
        pubkeyB64: b64(rawPub),
        keyPair,
      };
      await idbPut(db, fresh);
      return identityFromStored(fresh);
    }
  } catch {
    // IndexedDB unavailable (private mode): fall through to ephemeral.
  }
  const identity: BrowserIdentity = {
    clientId: await getOrMintClientId(),
    clientName: `browser-${navigator.userAgent.slice(0, 24)}`,
  };
  try {
    if (subtle && "generateKey" in subtle) {
      const keyPair = (await subtle.generateKey({ name: "Ed25519" }, false, [
        "sign",
        "verify",
      ])) as CryptoKeyPair;
      const rawPub = new Uint8Array(await subtle.exportKey("raw", keyPair.publicKey));
      identity.pubkeyB64 = b64(rawPub);
      identity.signHex = async (nonce: Uint8Array): Promise<string> => {
        const sig = await subtle.sign(
          { name: "Ed25519" },
          keyPair.privateKey,
          nonce as BufferSource,
        );
        return hex(new Uint8Array(sig));
      };
    }
  } catch {
    // WebCrypto Ed25519 unavailable: pairing-mode only, labelled.
  }
  return identity;
}

function identityFromStored(stored: StoredIdentity): BrowserIdentity {
  const subtle = globalThis.crypto!.subtle;
  return {
    clientId: stored.clientId,
    clientName: `browser-${navigator.userAgent.slice(0, 24)}`,
    pubkeyB64: stored.pubkeyB64,
    signHex: async (nonce: Uint8Array): Promise<string> => {
      const sig = await subtle.sign(
        { name: "Ed25519" },
        stored.keyPair.privateKey,
        nonce as BufferSource,
      );
      return hex(new Uint8Array(sig));
    },
  };
}

/** localStorage fallback key when IndexedDB is unavailable. */
const BROWSER_CLIENT_ID_KEY = "mygitui.browser.clientId";

async function getOrMintClientId(): Promise<string> {
  try {
    const existing = localStorage.getItem(BROWSER_CLIENT_ID_KEY);
    if (existing) return existing;
    const minted = `client_${crypto.randomUUID()}`;
    localStorage.setItem(BROWSER_CLIENT_ID_KEY, minted);
    return minted;
  } catch {
    return `client_${crypto.randomUUID()}`;
  }
}

/**
 * Forgets this browser's pairing identity (Milestone 6, spec Q63
 * unpair): deletes the IndexedDB keypair record and the localStorage
 * fallback ClientId. The next load mints a fresh identity and goes
 * through the pairing prompt again. The Host-side pairing record
 * survives until the owner revokes it there. Never throws — storage
 * failures leave forget best-effort, matching the load path.
 */
export async function forgetBrowserIdentity(): Promise<void> {
  try {
    const db = await idbOpen();
    await new Promise<void>((resolve) => {
      const req = db
        .transaction("keys", "readwrite")
        .objectStore("keys")
        .delete("identity");
      req.onsuccess = () => resolve();
      req.onerror = () => resolve();
    });
    db.close();
  } catch {
    // IndexedDB unavailable — the localStorage fallback below still runs.
  }
  try {
    localStorage.removeItem(BROWSER_CLIENT_ID_KEY);
  } catch {
    // Storage unavailable; nothing persisted to forget.
  }
}

type Pending = {
  resolve: (v: unknown) => void;
  reject: (e: Error) => void;
};

/** Outcome of one `log.pages`-style stream (StreamOpen/Data/Close). */
export interface MgpStreamClose {
  reason: "eof" | "cancelled" | "error";
  message?: string;
}

/** Handle returned by {@link MgpWsClient.openStream}. */
export interface MgpStreamHandle {
  /** Frame id the stream runs under. */
  id: number;
  /** Ask the Host to stop the walk (STREAM_CLOSE); `done` resolves
   * `{reason: "cancelled"}` without waiting for the Host's own close. */
  cancel: () => void;
  /** Resolves on eof/cancelled close; rejects on error close or when
   * the socket drops mid-stream. */
  done: Promise<MgpStreamClose>;
}

export interface MgpWsClientOptions {
  /** First reconnect delay after an unexpected drop (ms); doubles per
   * failed attempt up to `reconnectMaxDelayMs` (with jitter). */
  reconnectBaseDelayMs?: number;
  reconnectMaxDelayMs?: number;
  /** How long a socket may take to open before the attempt counts as
   * unreachable (ms). A refused connection reports itself at once; this
   * bounds the one that is accepted and never answered. */
  connectTimeoutMs?: number;
}

/** How long the Host has to ack a HELLO before the handshake counts as
 * failed (ms). */
const HELLO_TIMEOUT_MS = 10_000;

/**
 * The socket never opened: the Host was not reached, so it said
 * nothing. A refused connection raises this from its `error` event; one
 * that is accepted and never completed — a listener holding the upgrade
 * request, a black-holed route — fires no event at all, and the client
 * stops waiting for it at `connectTimeoutMs`. Distinct from a refused
 * handshake, which is a Host that was reached.
 */
export class MgpUnreachableError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "MgpUnreachableError";
  }
}

export class MgpWsClient {
  private ws: WebSocket | null = null;
  private nextId = 1;
  private pending = new Map<number, Pending>();
  private streams = new Map<
    number,
    {
      onData: (data: unknown) => void;
      resolve: (v: MgpStreamClose) => void;
      reject: (e: Error) => void;
    }
  >();
  private eventHandlers = new Set<(event: MgpEvent) => void>();
  private connectionHandlers = new Set<(connected: boolean) => void>();
  ack: HelloAck | null = null;
  readonly url: string;
  private readonly reconnectBaseDelayMs: number;
  private readonly reconnectMaxDelayMs: number;
  private readonly connectTimeoutMs: number;
  /** Identity/auth mode from the last explicit `connect` — reconnects
   * replay the same handshake (paired auth re-signs the challenge). */
  private identity: BrowserIdentity | null = null;
  private authMode: "paired" | "pairing" = "paired";
  private intentionalClose = false;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private reconnectAttempt = 0;
  private reconnectInFlight = false;

  constructor(url: string, options: MgpWsClientOptions = {}) {
    this.url = url;
    this.reconnectBaseDelayMs = options.reconnectBaseDelayMs ?? 500;
    this.reconnectMaxDelayMs = options.reconnectMaxDelayMs ?? 30_000;
    this.connectTimeoutMs = options.connectTimeoutMs ?? 10_000;
    // A regained network retries immediately instead of waiting out
    // the backoff (the Host may be back before the timer fires).
    if (typeof window !== "undefined") {
      window.addEventListener("online", this.onOnline);
    }
  }

  private onOnline = (): void => {
    if (this.intentionalClose || !this.identity || this.isConnected()) return;
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    void this.tryReconnect();
  };

  /** True when a live socket + completed handshake are in hand. */
  isConnected(): boolean {
    return (
      typeof WebSocket !== "undefined" &&
      this.ws?.readyState === WebSocket.OPEN &&
      this.ack !== null
    );
  }

  /** Subscribe to transport up/down transitions (reconnect included). */
  onConnectionChange(handler: (connected: boolean) => void): () => void {
    this.connectionHandlers.add(handler);
    return () => this.connectionHandlers.delete(handler);
  }

  private notifyConnection(connected: boolean): void {
    for (const h of this.connectionHandlers) {
      try {
        h(connected);
      } catch {
        // A faulty listener must not break the transport.
      }
    }
  }

  hasCapability(cap: string): boolean {
    return this.ack?.capabilities.includes(cap) ?? false;
  }

  onEvent(handler: (event: MgpEvent) => void): () => void {
    this.eventHandlers.add(handler);
    return () => this.eventHandlers.delete(handler);
  }

  async connect(identity: BrowserIdentity, authMode: "paired" | "pairing" = "paired"): Promise<HelloAck> {
    this.identity = identity;
    this.authMode = authMode;
    this.intentionalClose = false;
    const ack = await this.openAndHandshake();
    this.reconnectAttempt = 0;
    this.notifyConnection(true);
    return ack;
  }

  /** One socket + HELLO exchange (no reconnect bookkeeping): used by
   * the initial `connect` and by every reconnect attempt. A failed
   * attempt leaves no socket behind (see `discardSocket`). */
  private async openAndHandshake(): Promise<HelloAck> {
    const identity = this.identity!;
    const ws = new WebSocket(this.url);
    ws.binaryType = "arraybuffer";
    this.ws = ws;
    try {
      await this.openSocket(ws);
      ws.onmessage = (ev) => this.onMessage(ev);
      ws.onclose = () => {
        if (this.ws === ws) {
          this.ws = null;
          this.ack = null;
        }
        this.drain();
        if (!this.intentionalClose) {
          this.notifyConnection(false);
          this.scheduleReconnect();
        }
      };
      const hello = {
        protocol: { major: 1, minor: 0 },
        client_id: identity.clientId,
        client_name: identity.clientName,
        auth_mode: this.authMode,
        ...(identity.pubkeyB64 ? { pubkey_ed25519: identity.pubkeyB64 } : {}),
      };
      const ack = await this.sendHello(hello);
      const finalAck =
        ack.auth_challenge && identity.signHex
          ? await this.sendHello({
              ...hello,
              signature: await identity.signHex(unhex(ack.auth_challenge)),
            })
          : ack;
      // Closed while the handshake was in flight: this connection is
      // not the client's to announce any more.
      if (this.intentionalClose) throw new Error("connection closed");
      this.ack = finalAck;
      return finalAck;
    } catch (err) {
      this.discardSocket(ws);
      throw err;
    }
  }

  /**
   * The socket-open step, bounded by `connectTimeoutMs`. Unbounded, a
   * socket that never answers holds the bundle's boot for good
   * (`main.ts` awaits the first connect), and a reconnect attempt
   * hanging here keeps `reconnectInFlight` set — one such attempt and
   * the client never reconnects again.
   */
  private openSocket(ws: WebSocket): Promise<void> {
    return new Promise<void>((resolve, reject) => {
      let settled = false;
      const settle = (err: MgpUnreachableError | null): void => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        if (err) reject(err);
        else resolve();
      };
      const timer = setTimeout(
        () => settle(new MgpUnreachableError(`websocket connect timeout: ${this.url}`)),
        this.connectTimeoutMs,
      );
      ws.onopen = () => settle(null);
      ws.onerror = () =>
        settle(new MgpUnreachableError(`websocket connect failed: ${this.url}`));
    });
  }

  /**
   * Releases a socket whose handshake did not complete. The handlers go
   * first: `close()` on a connecting socket raises an `error` and a
   * `close` event of its own, and neither is news about the connection
   * this client may be holding by then. What went out on this socket
   * while it was open ends here — its `close` handler, which would
   * otherwise do it, is gone.
   */
  private discardSocket(ws: WebSocket): void {
    ws.onopen = ws.onerror = null;
    ws.onmessage = ws.onclose = null;
    if (this.ws === ws) {
      this.ws = null;
      this.ack = null;
      this.drain();
    }
    try {
      ws.close();
    } catch {
      // Already closing: nothing holds the socket either way.
    }
  }

  /**
   * Ends everything in flight: no answer can arrive on a closed socket,
   * so each pending request, open stream and unfinished handshake
   * rejects. Nothing else would end them — `request` has no timeout of
   * its own, a slow op being a legitimate answer — so a socket that
   * goes away must call this.
   */
  private drain(): void {
    const closed = new Error("connection closed");
    for (const [, p] of this.pending) p.reject(closed);
    this.pending.clear();
    for (const [, s] of this.streams) s.reject(closed);
    this.streams.clear();
    this.helloWaiters.clear();
    for (const reject of this.helloRejects) reject(closed);
    this.helloRejects.clear();
  }

  /** Schedule the next reconnect attempt with capped exponential
   * backoff (jittered). No-ops after an intentional `close()` or when
   * no identity was ever connected (nothing to reconnect as). */
  private scheduleReconnect(): void {
    if (this.intentionalClose || !this.identity || this.reconnectInFlight) return;
    if (this.reconnectTimer) clearTimeout(this.reconnectTimer);
    const backoff = Math.min(
      this.reconnectMaxDelayMs,
      this.reconnectBaseDelayMs * 2 ** this.reconnectAttempt,
    );
    this.reconnectAttempt += 1;
    const delay = backoff * (0.75 + Math.random() * 0.5);
    this.reconnectTimer = setTimeout(() => {
      this.reconnectTimer = null;
      void this.tryReconnect();
    }, delay);
  }

  private async tryReconnect(): Promise<void> {
    if (this.intentionalClose || !this.identity || this.reconnectInFlight) return;
    if (this.isConnected()) return;
    this.reconnectInFlight = true;
    try {
      await this.openAndHandshake();
      this.reconnectAttempt = 0;
      this.notifyConnection(true);
    } catch {
      // Clear the guard first: scheduleReconnect refuses to arm a
      // timer while an attempt is in flight.
      this.reconnectInFlight = false;
      this.scheduleReconnect();
    } finally {
      this.reconnectInFlight = false;
    }
  }

  private sendHello(hello: Record<string, unknown>): Promise<HelloAck> {
    const payload = new TextEncoder().encode(JSON.stringify(hello));
    this.ws?.send(encodeFrame(FRAME.HELLO, 0, payload));
    return new Promise((resolve, reject) => {
      const settle = (): void => {
        clearTimeout(timer);
        this.helloWaiters.delete(onAck);
        this.helloRejects.delete(reject);
      };
      const onAck = (frame: MgpFrame) => {
        if (frame.kind === FRAME.HELLO) {
          settle();
          resolve(JSON.parse(new TextDecoder().decode(frame.payload)) as HelloAck);
        } else if (frame.kind === FRAME.RESPONSE) {
          settle();
          const err = JSON.parse(new TextDecoder().decode(frame.payload)) as {
            error?: { message?: string };
          };
          reject(new Error(err.error?.message ?? "hello refused"));
        }
      };
      const timer = setTimeout(() => {
        settle();
        reject(new Error("handshake timeout"));
      }, HELLO_TIMEOUT_MS);
      this.helloWaiters.add(onAck);
      // A socket that closes before the ack ends the wait in `drain`
      // rather than at the timer.
      this.helloRejects.add(reject);
    });
  }

  private helloWaiters = new Set<(frame: MgpFrame) => void>();
  private helloRejects = new Set<(err: Error) => void>();

  private onMessage(ev: MessageEvent): void {
    if (!(ev.data instanceof ArrayBuffer)) return;
    let frame: MgpFrame;
    try {
      frame = decodeFrame(new Uint8Array(ev.data));
    } catch {
      return;
    }
    for (const waiter of [...this.helloWaiters]) waiter(frame);
    if (frame.kind === FRAME.RESPONSE) {
      const pending = this.pending.get(frame.id);
      if (!pending) return;
      this.pending.delete(frame.id);
      const body = JSON.parse(new TextDecoder().decode(frame.payload)) as {
        ok: boolean;
        result?: unknown;
        error?: { code: string; message: string; detail?: { mygitui_error?: number; recovery?: unknown } };
      };
      if (body.ok) pending.resolve(body.result);
      else if (body.error?.detail?.mygitui_error === 1 && body.error.detail.recovery) {
        pending.reject(new Error(JSON.stringify(body.error.detail)));
      } else pending.reject(new Error(`${body.error?.code ?? "engine"}: ${body.error?.message ?? "error"}`));
    } else if (frame.kind === FRAME.STREAM_DATA) {
      const stream = this.streams.get(frame.id);
      if (stream) {
        let data: unknown;
        try {
          data = JSON.parse(new TextDecoder().decode(frame.payload));
        } catch {
          return; // malformed stream payload: skip, keep the walk alive
        }
        stream.onData(data);
      }
    } else if (frame.kind === FRAME.STREAM_CLOSE) {
      const stream = this.streams.get(frame.id);
      if (stream) {
        this.streams.delete(frame.id);
        let body: { reason?: string; message?: string } = {};
        try {
          body = JSON.parse(new TextDecoder().decode(frame.payload));
        } catch {
          // An unparseable close still ends the stream as eof below.
        }
        if (body.reason === "error") {
          stream.reject(new Error(body.message ?? "stream error"));
        } else {
          stream.resolve({
            reason: body.reason === "cancelled" ? "cancelled" : "eof",
          });
        }
      }
    } else if (frame.kind === FRAME.EVENT) {
      const raw = JSON.parse(new TextDecoder().decode(frame.payload)) as MgpEvent & {
        session_id?: string;
      };
      // Rust peers serialize the frame field as `session_id` (spec 02.1
      // spells it `sessionId`); normalize so handlers see one name.
      const event: MgpEvent =
        raw.sessionId === undefined && raw.session_id !== undefined
          ? { ...raw, sessionId: raw.session_id }
          : raw;
      for (const h of this.eventHandlers) h(event);
    }
  }

  /** repo_id -> SessionId, captured on repo_open (mirrors the desktop
   * Local-Host proxy): later ops for that repo carry their Session so
   * the daemon's Driver gate + event routing apply in the browser too. */
  private repoSessions = new Map<string, string>();

  async request(op: string, params: unknown = {}, sessionId?: string): Promise<unknown> {
    if (!this.ws || this.ws.readyState !== WebSocket.OPEN) {
      throw new Error("mgp websocket not connected");
    }
    const p = (params ?? {}) as Record<string, unknown>;
    let effectiveSessionId = sessionId;
    if (
      op === "repo_open" &&
      effectiveSessionId === undefined &&
      typeof p.path === "string"
    ) {
      // Paired connections attach as Observer until a Session exists,
      // and repo_open is mutating-classified — attaching afterwards
      // (the post-step below) is too late for this op. Open the
      // Session FIRST (session.open also opens the repo daemon-side
      // and returns its repoInfo), then repo_open rides Driver with
      // the session injected. Best-effort: on failure fall through
      // sessionless (local-trusted daemons accept repo_open directly).
      try {
        const sess = (await this.request("session.open", { path: p.path })) as {
          sessionId?: unknown;
          repoInfo?: { repo_id?: unknown };
        };
        if (typeof sess?.sessionId === "string") {
          effectiveSessionId = sess.sessionId;
          const rid = sess.repoInfo?.repo_id;
          if (typeof rid === "string") {
            this.repoSessions.set(rid, sess.sessionId);
          }
        }
      } catch {
        // Session attach is best-effort; see above.
      }
    }
    const injected =
      effectiveSessionId ??
      (typeof p.repo_id === "string" ? this.repoSessions.get(p.repo_id) : undefined);
    const id = this.nextId++;
    const payload = new TextEncoder().encode(
      JSON.stringify(injected ? { op, sessionId: injected, params } : { op, params }),
    );
    const result = new Promise<unknown>((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
    });
    this.ws.send(encodeFrame(FRAME.REQUEST, id, payload));
    const value = await result;
    if (op === "repo_open" && value && typeof value === "object") {
      const repoId = (value as { repo_id?: unknown }).repo_id;
      const path = p.path;
      if (
        typeof repoId === "string" &&
        typeof path === "string" &&
        !this.repoSessions.has(repoId)
      ) {
        try {
          const sess = (await this.request("session.open", { path })) as {
            sessionId?: unknown;
          };
          if (typeof sess?.sessionId === "string") {
            this.repoSessions.set(repoId, sess.sessionId);
          }
        } catch {
          // Session attach is best-effort here; ops still work via the
          // daemon's repo mapping, just without Driver-gated routing.
        }
      }
    }
    return value;
  }

  /** Open a Host stream (`log.pages`): STREAM_OPEN with
   * `{streamKind, ...params}`, one `onData` per STREAM_DATA payload
   * (parsed JSON), settled by `done` on STREAM_CLOSE. Throws when the
   * socket is not open (callers fall back to the collect path). */
  openStream(
    streamKind: string,
    params: Record<string, unknown>,
    onData: (data: unknown) => void,
  ): MgpStreamHandle {
    if (!this.ws || this.ws.readyState !== WebSocket.OPEN) {
      throw new Error("mgp websocket not connected");
    }
    const id = this.nextId++;
    let resolveDone!: (v: MgpStreamClose) => void;
    let rejectDone!: (e: Error) => void;
    const done = new Promise<MgpStreamClose>((resolve, reject) => {
      resolveDone = resolve;
      rejectDone = reject;
    });
    // Superseded streams are cancelled without anyone awaiting `done`;
    // keep that from surfacing as an unhandled rejection. Awaiters
    // still observe the rejection.
    done.catch(() => {});
    this.streams.set(id, { onData, resolve: resolveDone, reject: rejectDone });
    const payload = new TextEncoder().encode(
      JSON.stringify({ streamKind, ...params }),
    );
    this.ws.send(encodeFrame(FRAME.STREAM_OPEN, id, payload));
    return {
      id,
      done,
      cancel: () => {
        if (!this.streams.delete(id)) return;
        try {
          this.ws?.send(encodeFrame(FRAME.STREAM_CLOSE, id, new Uint8Array()));
        } catch {
          // Socket already gone; the local settle below is enough.
        }
        resolveDone({ reason: "cancelled" });
      },
    };
  }

  /** Resume a Session event stream after `afterSeq` (spec 03.4). Resolves
   * with replayed events, or rejects with code `resume_gap` when the
   * cursor was pruned (caller then requests a fresh snapshot). */
  async resume(sessionId: string, afterSeq: number): Promise<MgpEvent[]> {
    const result = (await this.request("session.resume", { sessionId, afterSeq })) as {
      events?: MgpEvent[];
    };
    return result.events ?? [];
  }

  /** Intentional shutdown: never reconnects after this. */
  close(): void {
    this.intentionalClose = true;
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    if (typeof window !== "undefined") {
      window.removeEventListener("online", this.onOnline);
    }
    this.ws?.close();
    this.ws = null;
    this.ack = null;
    // Ends what is in flight now; the socket's own `close` would do it
    // a moment later, and a client between reconnects has no socket.
    this.drain();
  }
}

/**
 * Connect paired, falling back to the pairing ceremony (spec 07.3):
 * pair.begin → user-supplied code (via `promptCode`) → pair.confirm →
 * reconnect paired. Returns the connected client, or null when the Host
 * is unreachable / pairing is declined.
 *
 * The ceremony is the answer to a Host that refuses paired auth, not to
 * one that cannot be reached: an unreachable Host resolves null at
 * once, without a second wait on the same route (or a pairing prompt
 * nobody could answer).
 */
export async function connectWithPairing(
  url: string,
  identity: BrowserIdentity,
  promptCode: () => Promise<string | null>,
): Promise<MgpWsClient | null> {
  const first = new MgpWsClient(url);
  try {
    await first.connect(identity, "paired");
    await first.request("host.info", {});
    return first;
  } catch (err) {
    first.close();
    if (err instanceof MgpUnreachableError) return null;
  }
  if (!identity.pubkeyB64) return null;
  const pairing = new MgpWsClient(url);
  try {
    await pairing.connect(identity, "pairing");
    await pairing.request("pair.begin", {
      clientId: identity.clientId,
      clientName: identity.clientName,
      pubkeyEd25519: identity.pubkeyB64,
      transport: "tcp",
    });
    const code = await promptCode();
    if (!code) {
      pairing.close();
      return null;
    }
    await pairing.request("pair.confirm", { code });
  } catch {
    pairing.close();
    return null;
  }
  pairing.close();
  const paired = new MgpWsClient(url);
  try {
    await paired.connect(identity, "paired");
    return paired;
  } catch {
    paired.close();
    return null;
  }
}

/** Default daemon endpoint for a bundle served by the daemon itself. */
export function defaultWsUrl(): string {
  const { protocol, host } = globalThis.location;
  const scheme = protocol === "https:" ? "wss:" : "ws:";
  return `${scheme}//${host}/mgp`;
}
