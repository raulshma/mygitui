/**
 * Multi-machine Hosts client (spec 01.4/03.9): paired-Host records, Local
 * Host supervision, pairing over direct TCP, Session open/list/close on
 * remote Hosts. All commands flow through the injectable transport in
 * `client.ts` (Tauri on desktop; the browser WS transport drives the same
 * op names over MGP).
 */

import { isTauri } from "$lib/entry/dragdrop";
import { callTauriCommand, makeStreamChannel, type DiscoveredHost, type DiscoverySnapshot, type HostSetupProgress, type HostSetupStep } from "./client";
import { degradationLabel, forgetBrowserIdentity } from "./wsTransport";
import type { HelloAck, MgpStreamClose } from "./wsTransport";
import { createOfflineCacheFromPrefs } from "$lib/offline/cache";
import type {
  PairedHost,
  Endpoint,
  HostStatusInfo,
  RepoInfo,
  SessionSummary,
  CheckoutRecord,
  Role,
  HostResources,
  HostPressure,
  PressureLevel,
  DiskResource,
  StorageResource,
  AdbSnapshot,
  AdbCommandResult,
  AdbHistoryEntry,
} from "./types";

// Wire shapes are single-sourced from Rust via ts-rs (see ./types.ts);
// snake_case field names end to end (docs/contracts.md).
export type { PairedHost, SessionSummary, CheckoutRecord, Role };
export type { DiscoveredHost, DiscoverySnapshot, HostSetupProgress, HostSetupStep } from "./client";
export type HostEndpoint = Endpoint;
export type HostLocalStatus = HostStatusInfo;
export type CheckoutSummary = CheckoutRecord;
/** Role in a Session (spec 03.5). */
export type SessionRole = Role;

export interface HostsListResult {
  hosts: PairedHost[];
}

export interface HostSessionsResult {
  sessions: SessionSummary[];
  checkouts: CheckoutRecord[];
  host_id: string;
}

function call<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  if (!isTauri()) {
    return Promise.reject(new Error("Hosts require the desktop Client or a daemon-served browser bundle"));
  }
  return callTauriCommand<T>(command, args);
}

export function hostsList(): Promise<HostsListResult> {
  return call<HostsListResult>("hosts_list");
}

/**
 * Forgets a paired Host Client-side (M6, Q63 unpair): removes the
 * local record and drops the live connection. Resolves `{removed}`
 * (false when the Host was not paired locally).
 */
export function hostsForget(hostId: string): Promise<{ removed: boolean }> {
  return call<{ removed: boolean }>("hosts_forget", { host_id: hostId });
}

/**
 * Forgets the serving Host in a browser Client (M6, Q63 unpair):
 * closes the MGP connection, deletes the browser pairing identity
 * (next load re-pairs), and crypto-shreds the offline cache. The
 * Host-side pairing record survives until the owner revokes it there.
 * No-op apart from the cache shred when no browser client exists.
 */
/** The daemon-served browser bundle's live MGP client, if any. */
export function servingWsClient(): BrowserMgpClient | null {
  return (
    globalThis as unknown as { __mygituiWsClient?: BrowserMgpClient }
  ).__mygituiWsClient ?? null;
}

/**
 * Lists an absolute directory on the SERVING Host over the browser
 * bundle's own MGP connection (sessionless `host.listDir`) — the
 * browser folder picker's backing op (desktop rides the paired-Host
 * `protocol_request` lane via `hostListDir` instead). Throws when no
 * serving connection exists (plain web dev / tests without a Host).
 */
export async function servingHostListDir(
  path: string,
): Promise<{ path: string; entries: HostListDirEntry[] }> {
  const client = servingWsClient();
  if (!client) {
    throw new Error("No serving Host connection in this browser session");
  }
  const result = (await client.request("host.listDir", {
    path,
  })) as { path: string; entries: HostListDirEntry[] } | null;
  return {
    path: result?.path ?? path,
    entries: Array.isArray(result?.entries) ? result.entries : [],
  };
}

export async function hostForgetBrowser(): Promise<void> {
  const client = (
    globalThis as unknown as { __mygituiWsClient?: BrowserMgpClient }
  ).__mygituiWsClient;
  try {
    client?.close?.();
  } catch {
    // Best effort: identity deletion below is the durable part.
  }
  await forgetBrowserIdentity();
  await createOfflineCacheFromPrefs()
    .clearAll()
    .catch(() => {});
}

export function hostLocalStatus(): Promise<HostLocalStatus> {
  return call<HostLocalStatus>("host_local_status");
}

export function hostEnsureLocal(autoRegister: boolean): Promise<{
  socket_path: string;
  host: PairedHost;
  autostart: string;
}> {
  return call("host_ensure_local", { auto_register: autoRegister });
}

/** What a Host must present before a QR challenge is sent to it (all optional). */
export interface ExpectedPairingHost {
  /** Fingerprint the QR announced; the dial is refused for any other. */
  fingerprint?: string;
  /** TLS certificate pin the QR carried: pins the dial itself. */
  tlsPin?: string;
}

export function hostPairBeginTcp(
  address: string,
  port?: number,
  qrChallenge?: string,
  expected?: ExpectedPairingHost,
): Promise<{
  started: unknown;
  host_id: string;
  fingerprint: string;
  display_name: string;
  tls_pin: string | null;
}> {
  return call("host_pair_begin_tcp", {
    address,
    port,
    qr_challenge: qrChallenge,
    expected_fingerprint: expected?.fingerprint,
    expected_tls_pin: expected?.tlsPin,
  });
}

/** Access grant of a paired Client as served by the daemon (ADR 0015). */
export interface RemoteAccessGrant {
  level: "viewer" | "developer" | "full";
  repo_paths?: string[];
  expires_at_unix?: number;
  unattended?: boolean;
}

export interface RemoteAccessClient {
  clientId: string;
  name: string;
  mode: string;
  pairedAt: string;
  lastSeenAt: string | null;
  grant: RemoteAccessGrant | null;
  suspended: boolean;
}

/** `remoteAccess.status` reply from the Local Host daemon (Milestone 2). */
export interface RemoteAccessStatus {
  enabled: boolean;
  configuredPort: number;
  effectivePort: number;
  announceMdns: boolean;
  /** Remote ADB opt-in (Q47); absent from older daemons = off. */
  adbRemoteEnabled?: boolean;
  envPortOverride: boolean;
  requiresRestart: boolean;
  addresses: string[];
  hostId: string;
  displayName: string;
  fingerprint: string;
  daemonVersion: string;
  clients: RemoteAccessClient[];
}

export function hostRemoteAccessStatus(): Promise<RemoteAccessStatus> {
  return call<RemoteAccessStatus>("host_remote_access_status");
}

export function hostRemoteAccessSetEnabled(
  enabled: boolean,
  port?: number,
): Promise<RemoteAccessStatus> {
  return call<RemoteAccessStatus>("host_remote_access_set_enabled", { enabled, port });
}

/** Toggles the Remote ADB opt-in on the Local Host (spec Q47). */
export function hostRemoteAccessSetAdbEnabled(
  enabled: boolean,
): Promise<RemoteAccessStatus> {
  return call<RemoteAccessStatus>("host_remote_access_set_adb_enabled", {
    enabled,
  });
}

/**
 * Starts the long-lived LAN browse (idempotent) and returns its state.
 * From then on Hosts arrive as `host-discovered` / `host-lost` events
 * and the browse's end as `host-discovery-stopped` (`$lib/ipc/client`).
 * Rejects when the mDNS socket cannot be opened.
 */
export async function hostDiscoveryStart(): Promise<DiscoverySnapshot> {
  return normalizeSnapshot(
    await call<Partial<DiscoverySnapshot>>("host_discovery_start", {}),
  );
}

/** Stops the LAN browse and clears the list (idempotent). */
export async function hostDiscoveryStop(): Promise<void> {
  await call<unknown>("host_discovery_stop", {});
}

function normalizeSnapshot(raw: Partial<DiscoverySnapshot> | null | undefined): DiscoverySnapshot {
  return {
    watching: raw?.watching === true,
    hosts: Array.isArray(raw?.hosts) ? raw.hosts : [],
    error: typeof raw?.error === "string" ? raw.error : null,
  };
}

/**
 * Whether two fingerprints name the same key: the paired record stores
 * the grouped form (`AB12-CD34-…`), an announcement the bare hex. An
 * empty side never matches.
 */
export function sameFingerprint(a: string, b: string): boolean {
  const bare = (fp: string): string => fp.replace(/-/g, "").toLowerCase();
  return a !== "" && b !== "" && bare(a) === bare(b);
}

/** Assign a paired Client's Access grant level on its Host (owner op). */
export function hostSetClientGrant(
  hostId: string,
  clientId: string,
  level: RemoteAccessGrant["level"],
): Promise<unknown> {
  return protocolRequest(hostId, "pair.setGrant", { clientId, level });
}

export function hostRevokeClient(hostId: string, clientId: string): Promise<unknown> {
  return protocolRequest(hostId, "pair.revoke", { clientId });
}

export function hostRevokeAllClients(hostId: string): Promise<unknown> {
  return protocolRequest(hostId, "pair.revokeAll", {});
}

/** Mint a one-time QR pairing challenge on the Local Host (owner op). */
export async function hostMintQrChallenge(
  hostId: string,
): Promise<{ challenge: string; expiresInSecs: number; tlsPin: string }> {
  const result = (await protocolRequest(hostId, "pair.mintQrChallenge", {})) as {
    challenge: string;
    expiresInSecs: number;
    tlsPin?: string;
  } | null;
  return {
    challenge: result?.challenge ?? "",
    expiresInSecs: result?.expiresInSecs ?? 300,
    tlsPin: result?.tlsPin ?? "",
  };
}

/** Parsed `mygitui://pair?...` QR payload (see Rust `qr_pairing_payload`). */
export interface QrPairingPayload {
  address: string;
  port: number;
  fingerprint: string;
  challenge: string;
  /** The Host's TLS certificate pin; absent for a Host that reports none. */
  tlsPin?: string;
}

const CERTIFICATE_PIN = /^[0-9a-fA-F]{64}$/;

export function parseQrPairingPayload(text: string): QrPairingPayload | null {
  const trimmed = text.trim();
  if (!trimmed.startsWith("mygitui://pair?")) return null;
  const params = new URLSearchParams(trimmed.slice("mygitui://pair?".length));
  const address = params.get("host") ?? "";
  const fingerprint = params.get("fp") ?? "";
  const challenge = params.get("challenge") ?? "";
  const tlsPin = params.get("pin") ?? "";
  if (!address || !fingerprint || !challenge) return null;
  // A `pin` that is not a certificate pin refuses the whole payload,
  // rather than being dropped in favour of an unpinned dial.
  if (tlsPin && !CERTIFICATE_PIN.test(tlsPin)) return null;
  const port = Number(params.get("port") ?? 9410);
  return {
    address,
    port: Number.isFinite(port) && port > 0 ? port : 9410,
    fingerprint,
    challenge,
    ...(tlsPin ? { tlsPin } : {}),
  };
}

export function qrPairingPayload(
  address: string,
  port: number,
  fingerprint: string,
  challenge: string,
  tlsPin = "",
): string {
  const pin = tlsPin ? `&pin=${tlsPin}` : "";
  return `mygitui://pair?host=${address}&port=${port}&fp=${fingerprint}&challenge=${challenge}${pin}`;
}

export function hostPairConfirmTcp(args: {
  address: string;
  port?: number;
  code: string;
  expectedFingerprint: string;
  tlsPin?: string;
}): Promise<{ paired: boolean; host: PairedHost }> {
  return call("host_pair_confirm_tcp", {
    address: args.address,
    port: args.port,
    code: args.code,
    expected_fingerprint: args.expectedFingerprint,
    tls_pin: args.tlsPin,
  });
}

export function hostSessions(hostId: string): Promise<HostSessionsResult> {
  return call<HostSessionsResult>("host_sessions", { host_id: hostId });
}

/** `session.open` response (daemon `session_open`): the Session, its
 * Checkout record (with repository identity, ADR 0009), the Tier-1
 * snapshot, and the engine-opened repo handle info. */
export interface HostSessionOpenResult {
  sessionId: string;
  checkoutId: string;
  checkout: CheckoutRecord;
  repoInfo: RepoInfo;
  lastSeq?: number;
  presence?: unknown;
}

export function hostOpenSession(hostId: string, path: string): Promise<HostSessionOpenResult> {
  return call<HostSessionOpenResult>("host_open_session", { host_id: hostId, path });
}

export function hostCloseSession(hostId: string, sessionId: string, force: boolean): Promise<unknown> {
  return call("host_close_session", { host_id: hostId, session_id: sessionId, force });
}

/** Generic MGP op against a Host Session (editor locks, approvals, …). */
export function protocolRequest(
  hostId: string,
  op: string,
  params: Record<string, unknown>,
  sessionId?: string,
): Promise<unknown> {
  return call("protocol_request", { host_id: hostId, op, session_id: sessionId, params });
}

/** How a Host stream ended (the daemon's STREAM_CLOSE payload). */
export interface HostStreamClose {
  reason: "eof" | "cancelled" | "error";
  message?: string;
}

/** Handle for one Host stream opened by {@link openHostStream}. */
export interface HostStreamHandle {
  /** Frame id the stream runs under. */
  id: number;
  /** Asks the Host to stop (STREAM_CLOSE); `done` settles `cancelled`. */
  cancel: () => void;
  /**
   * Settles `eof`/`cancelled` on the Host's close; rejects on an error
   * close and when the connection drops mid-stream (never a silent stall).
   */
  done: Promise<HostStreamClose>;
}

/**
 * Opens a Host stream on this Client's connection to `hostId`:
 * `ai.http` (the assistant's tunnel to that Host's opencode) today, but
 * any kind the daemon serves works. `onData` receives each parsed
 * STREAM_DATA payload. Browser Clients ride the serving Host's own MGP
 * socket; Tauri Clients open a per-stream channel on the pooled
 * connection (`protocol_stream_open`).
 */
export function openHostStream(
  hostId: string,
  kind: string,
  params: Record<string, unknown>,
  onData: (data: unknown) => void,
): HostStreamHandle {
  const ws = servingWsClient();
  if (ws?.openStream) {
    const stream = ws.openStream(kind, params, onData);
    return { id: stream.id, cancel: stream.cancel, done: stream.done };
  }
  let id = 0;
  let cancelled = false;
  let resolveDone!: (value: HostStreamClose) => void;
  let rejectDone!: (reason: Error) => void;
  const done = new Promise<HostStreamClose>((resolve, reject) => {
    resolveDone = resolve;
    rejectDone = reject;
  });
  // Superseded streams are cancelled without anyone awaiting `done`;
  // keep that from surfacing as an unhandled rejection.
  done.catch(() => {});
  const channel = makeStreamChannel<Record<string, unknown>>((message) => {
    if (message?.type === "close") {
      const reason = message.reason === "error" ? "error" : message.reason === "cancelled" ? "cancelled" : "eof";
      if (reason === "error") {
        rejectDone(
          new Error(typeof message.message === "string" ? message.message : "stream error"),
        );
      } else {
        resolveDone({ reason });
      }
      return;
    }
    if (message?.type !== "data") return;
    const { type: _type, ...payload } = message;
    onData(payload);
  });
  const closeRemote = (): void => {
    if (id !== 0) {
      void call("protocol_stream_close", { host_id: hostId, stream_id: id }).catch(
        () => {},
      );
    }
  };
  void call<{ stream_id: number }>("protocol_stream_open", {
    host_id: hostId,
    stream_kind: kind,
    params,
    on_event: channel,
  })
    .then((opened) => {
      id = opened.stream_id;
      // Cancelled before the open resolved: end it now that the id is known.
      if (cancelled) closeRemote();
    })
    .catch((err: unknown) => {
      rejectDone(err instanceof Error ? err : new Error(String(err)));
    });
  return {
    get id() {
      return id;
    },
    cancel: () => {
      if (cancelled) return;
      cancelled = true;
      closeRemote();
      resolveDone({ reason: "cancelled" });
    },
    done,
  };
}

/** One ignored-env file relayed alongside a clone-on-target clone
 * (ADR 0009 Phase 3): workdir-relative path + base64 contents. */
export interface CloneRelayFile {
  path: string;
  contentB64: string;
}

/** `host.cloneCheckout` result (daemon): the cloned/adopted Checkout
 * plus relay outcome. Relay failure is non-fatal (`relayError`). */
export interface HostCloneResult {
  path: string;
  adopted: boolean;
  checkout: CheckoutRecord;
  relayed: string[];
  relaySkipped: string[];
  relayError?: string | null;
}

/**
 * Clone-on-target (ADR 0009 Phase 3): daemon-executed `git clone` of
 * `url` into `destination` on the target Host (or adoption of an
 * existing same-Repository checkout there). Sessionless — progress
 * streams back as `clone-progress` events keyed by `runId`.
 */
export function hostCloneCheckout(
  hostId: string,
  args: {
    url: string;
    destination: string;
    repositoryKey?: string | null;
    runId?: string;
    files?: CloneRelayFile[];
  },
): Promise<HostCloneResult> {
  return protocolRequest(hostId, "host.cloneCheckout", {
    url: args.url,
    destination: args.destination,
    repositoryKey: args.repositoryKey ?? undefined,
    runId: args.runId,
    files: args.files ?? undefined,
  }) as Promise<HostCloneResult>;
}

/** Cancels an in-flight `host.cloneCheckout` by run id. */
export async function hostCloneCancel(
  hostId: string,
  runId: string,
): Promise<boolean> {
  const result = (await protocolRequest(hostId, "host.cloneCancel", {
    runId,
  })) as { cancelled: boolean } | null;
  return result?.cancelled === true;
}

/** One `host.listDir` entry (daemon absolute paths). */
export interface HostListDirEntry {
  path: string;
  isDir: boolean;
}

/**
 * Lists an absolute directory on a paired Host (spec 04 §1.1 in-app
 * Host path picker backing op; sessionless read). Entries arrive
 * directories-first from the daemon.
 */
export async function hostListDir(
  hostId: string,
  path: string,
): Promise<{ path: string; entries: HostListDirEntry[] }> {
  const result = (await protocolRequest(hostId, "host.listDir", {
    path,
  })) as { path: string; entries: HostListDirEntry[] } | null;
  return {
    path: result?.path ?? path,
    entries: Array.isArray(result?.entries) ? result.entries : [],
  };
}

/**
 * Creates an absolute directory on a paired Host (spec 04 §1.1
 * in-app Host path picker "new folder" backing op; sessionless like
 * `host.listDir`). Parents are created; an existing directory is
 * not an error.
 */
export async function hostCreateDir(
  hostId: string,
  path: string,
): Promise<{ path: string }> {
  const result = (await protocolRequest(hostId, "host.createDir", {
    path,
  })) as { path: string } | null;
  return { path: result?.path ?? path };
}

/**
 * Removes an absolute path on a paired Host (sessionless
 * `host.removePath`, `host.fileRelay.v1` capability): a file or
 * symlink, or a whole directory tree when `recursive`. Used by
 * inter-host cut/paste to delete relay-exported sources whose tab
 * is already closed. The daemon refuses filesystem roots and `.git`.
 * Resolves `false` when nothing was there.
 */
export async function hostRemovePath(
  hostId: string,
  path: string,
  recursive = false,
): Promise<boolean> {
  const result = (await protocolRequest(hostId, "host.removePath", {
    path,
    recursive,
  })) as { removed: boolean } | null;
  return result?.removed === true;
}

/**
 * Validates a `host.clipboardReadText` response (`{text}`); anything
 * else (null, non-string text) reads as empty rather than throwing —
 * the caller distinguishes "empty" from errors at the call layer.
 */
export function parseHostClipboardText(value: unknown): string {
  if (value !== null && typeof value === "object" && "text" in value) {
    const text = (value as { text?: unknown }).text;
    return typeof text === "string" ? text : "";
  }
  return "";
}

/**
 * Reads a paired Host's OS clipboard text (sessionless op, Full
 * access; explicit action only — no sync). Rejects when the Host has
 * no graphical clipboard (headless daemon) or the grant is short.
 */
export async function hostClipboardReadText(hostId: string): Promise<string> {
  return parseHostClipboardText(
    await protocolRequest(hostId, "host.clipboardReadText", {}),
  );
}

/** Sends text to a paired Host's OS clipboard (sessionless, Full). */
export async function hostClipboardWriteText(hostId: string, text: string): Promise<void> {
  const result = await protocolRequest(hostId, "host.clipboardWriteText", { text });
  if (result !== true) throw new Error("Host refused the clipboard write");
}

/**
 * `host.resources` shapes, single-sourced from Rust
 * (`host/resources.rs`, ts-rs; see `./types.ts`): raw Host resources
 * plus derived pressure (`PressureLevel`: `severe` is the only level
 * the footer warns on). `cpuPercent` is whole-machine % of total
 * capacity; `os` lets the Client label platform signal gaps (e.g.
 * Windows CPU/IO pressure parity) instead of hiding them. The
 * `device_perf_sample` command returns the same typed shape.
 */
export type { HostResources, HostPressure, PressureLevel };
export type HostDiskResource = DiskResource;
export type HostStorageResource = StorageResource;

/** Resource kinds pressure is graded per (daemon `host.resources`). */
export type PressureKind = "cpu" | "memory" | "io" | "disk";

/** Minimal shape of the browser MGP client stashed by `main.ts`. */
interface BrowserMgpClient {
  request(op: string, params?: unknown, sessionId?: string): Promise<unknown>;
  close?: () => void;
  /** Handshake reply (serving Host id, name, capabilities). */
  ack?: HelloAck | null;
  /** Host streams over the serving socket (`log.pages`, `ai.http`). */
  openStream?(
    streamKind: string,
    params: Record<string, unknown>,
    onData: (data: unknown) => void,
  ): { id: number; cancel: () => void; done: Promise<MgpStreamClose> };
}

/**
 * Sessionless op against a Host from either Client kind: desktop rides
 * `protocolRequest` on the pooled connection; a browser Client rides its
 * MGP-over-WSS connection to the daemon serving the bundle (`hostId` is
 * that daemon there, so the browser path ignores it).
 */
async function hostOp<T>(
  hostId: string,
  op: string,
  params?: Record<string, unknown>,
): Promise<T> {
  if (isTauri()) {
    return (await protocolRequest(hostId, op, params ?? {})) as T;
  }
  const client = servingWsClient();
  if (!client) {
    throw new Error("Host access requires the desktop Client or a daemon-served browser bundle");
  }
  return (await client.request(op, params ?? {})) as T;
}
export { hostOp };

/** The Host serving a browser Client, when this is one. */
export function servingHost(): { hostId: string; displayName: string } | null {
  const ack = servingWsClient()?.ack;
  if (!ack?.hostId) return null;
  return { hostId: ack.hostId, displayName: ack.displayName || ack.hostId };
}

/**
 * Live Host resources + pressure (ADR 0010): sessionless daemon read.
 * Desktop rides `protocol_request` to the Host daemon (Local Host stub
 * included); a browser Client rides its MGP-over-WSS connection to the
 * daemon serving the bundle — `hostId` is that daemon either way, so
 * the browser path ignores it. `path` is the active Checkout's path
 * **on that Host** and selects the headline storage volume.
 */
/**
 * Legacy-Device perf probe: the same `host.resources` reply shape,
 * sampled over the device's SSH session (one bounded exec; see
 * `device_perf_sample` in remote/commands.rs). `path` is the checkout
 * path on the device and selects the headline volume.
 */
export async function devicePerfSample(
  deviceId: string,
  path?: string | null,
): Promise<HostResources> {
  return call<HostResources>("device_perf_sample", {
    device_id: deviceId,
    path: path ?? null,
  });
}

export async function hostResources(
  hostId: string,
  path?: string | null,
): Promise<HostResources> {
  const params: Record<string, unknown> = path ? { path } : {};
  if (isTauri()) {
    return (await protocolRequest(hostId, "host.resources", params)) as HostResources;
  }
  const client = (
    globalThis as unknown as { __mygituiWsClient?: BrowserMgpClient }
  ).__mygituiWsClient;
  if (!client) {
    throw new Error("Host resources require the desktop Client or a daemon-served browser bundle");
  }
  return (await client.request("host.resources", params)) as HostResources;
}

/**
 * Remote ADB control of a paired Host (Milestone 5/7, spec Q47): the
 * `host.adb*` sessionless daemon ops drive the Host's own adb
 * server/devices. Privileged: Full grant required Host-side, plus
 * the owner's explicit Remote ADB opt-in (ops refuse with
 * `adb_remote_disabled` until enabled in Remote Access settings).
 * Desktop rides `protocolRequest`; browser rides its WsClient.
 */
async function adbRequest<T>(
  hostId: string,
  op: string,
  params?: Record<string, unknown>,
): Promise<T> {
  if (isTauri()) {
    return (await protocolRequest(hostId, op, params ?? {})) as T;
  }
  const client = (
    globalThis as unknown as { __mygituiWsClient?: BrowserMgpClient }
  ).__mygituiWsClient;
  if (!client) {
    throw new Error(
      "Remote ADB requires the desktop Client or a daemon-served browser bundle",
    );
  }
  return (await client.request(op, params ?? {})) as T;
}

export function hostAdbSnapshot(hostId: string): Promise<AdbSnapshot> {
  return adbRequest<AdbSnapshot>(hostId, "host.adbSnapshot");
}

export function hostAdbHistory(hostId: string): Promise<AdbHistoryEntry[]> {
  return adbRequest<AdbHistoryEntry[]>(hostId, "host.adbHistory");
}

export type HostAdbDaemonAction = "start" | "restart" | "kill";

export function hostAdbDaemon(
  hostId: string,
  action: HostAdbDaemonAction,
): Promise<AdbCommandResult> {
  return adbRequest<AdbCommandResult>(hostId, "host.adbDaemon", { action });
}

export function hostAdbConnect(
  hostId: string,
  address: string,
): Promise<AdbCommandResult> {
  return adbRequest<AdbCommandResult>(hostId, "host.adbConnect", { address });
}

export function hostAdbPair(
  hostId: string,
  address: string,
  code: string,
): Promise<AdbCommandResult> {
  return adbRequest<AdbCommandResult>(hostId, "host.adbPair", { address, code });
}

export function hostAdbTcpip(
  hostId: string,
  serial: string,
): Promise<AdbCommandResult> {
  return adbRequest<AdbCommandResult>(hostId, "host.adbTcpip", { serial });
}

export function hostAdbReboot(
  hostId: string,
  serial: string,
): Promise<AdbCommandResult> {
  return adbRequest<AdbCommandResult>(hostId, "host.adbReboot", { serial });
}

export function hostAdbPromptRsa(
  hostId: string,
  serial: string,
): Promise<AdbCommandResult> {
  return adbRequest<AdbCommandResult>(hostId, "host.adbPromptRsa", { serial });
}

export function hostAdbScrcpyStart(
  hostId: string,
  serial: string,
): Promise<AdbCommandResult> {
  return adbRequest<AdbCommandResult>(hostId, "host.adbScrcpyStart", { serial });
}

export function hostAdbScrcpyStop(
  hostId: string,
  serial: string,
): Promise<AdbCommandResult> {
  return adbRequest<AdbCommandResult>(hostId, "host.adbScrcpyStop", { serial });
}

/**
 * Builds an ADB-client-shaped surface bound to one paired Host (the
 * `AdbStore` swaps this in when its target is remote; shape mirrors
 * `AdbClientLike` in stores/adb.svelte.ts structurally).
 */
export function hostAdbClient(hostId: string) {
  return {
    snapshot: () => hostAdbSnapshot(hostId),
    history: () => hostAdbHistory(hostId),
    daemonStart: () => hostAdbDaemon(hostId, "start"),
    daemonRestart: () => hostAdbDaemon(hostId, "restart"),
    daemonKill: () => hostAdbDaemon(hostId, "kill"),
    connect: (address: string) => hostAdbConnect(hostId, address),
    pair: (address: string, code: string) => hostAdbPair(hostId, address, code),
    tcpip: (serial: string) => hostAdbTcpip(hostId, serial),
    reboot: (serial: string) => hostAdbReboot(hostId, serial),
    promptRsa: (serial: string) => hostAdbPromptRsa(hostId, serial),
    scrcpyStart: (serial: string) => hostAdbScrcpyStart(hostId, serial),
    scrcpyStop: (serial: string) => hostAdbScrcpyStop(hostId, serial),
  };
}

/** Parity-matrix label for a feature in the current Client (spec 04):
 * desktop gets full parity; browser gets labelled degradations. */
export function parityLabel(feature: string): string | null {
  if (isTauri()) return null;
  // Browser: everything Host-executed is D; only Client-local surfaces
  // degrade — single-sourced label map lives with the browser transport.
  return degradationLabel(feature);
}

/** What a machine reachable over SSH has on it, read before the setup
 * wizard changes anything (spec 05.4.1): OS/arch, this app's binary
 * checksum for confirmation, and the state of the copy already there. */
export interface HostProbe {
  os: string;
  arch: string;
  local_binary: string;
  local_sha256: string;
  /** Where the wizard installs. */
  install_path: string;
  /** Some `mygitui` is on the machine (on its PATH, or the wizard's copy). */
  already_installed: boolean;
  installed_path: string | null;
  installed_sha256: string | null;
  /** Byte-identical to this app's binary. */
  up_to_date: boolean;
  /** Present but a different build — the setup replaces it. */
  needs_upgrade: boolean;
  /** Outdated, but installed somewhere the wizard does not own. */
  unmanaged_copy: boolean;
  /** `host admin status --json` from the installed binary; null when
   * nothing is installed or it predates that command. */
  status: HostRemoteStatus | null;
}

/** `mygitui host admin status --json` on a Host, as the wizard reads it. */
export interface HostRemoteStatus {
  version: string;
  build: string;
  fingerprint: string;
  hostId: string;
  displayName: string;
  /** A daemon process is registered and alive. */
  running: boolean;
  autostart: string;
  remoteAccess: { enabled: boolean; port: number; announceMdns: boolean };
  /** Port the daemon binds with this config (0 = off). */
  effectivePort: number;
}

/** Phases of {@link hostSetupRemote}, in the order they are reported. */
export const HOST_SETUP_STEPS = [
  "probing",
  "installing",
  "upgrading",
  "remote_access",
  "autostart",
  "restarting",
  "starting",
  "pairing",
] as const satisfies readonly HostSetupStep[];

export interface HostSetupResult {
  install_path: string;
  sha256: string;
  fingerprint: string;
  host_id: string;
  display_name: string;
  /** `installed` | `upgraded` | `up-to-date`. */
  action: "installed" | "upgraded" | "up-to-date";
  /** A running daemon was replaced (its Sessions ended). */
  restarted: boolean;
  autostart: string;
  port: number;
  announce_mdns: boolean;
  version: string;
  /** The address the pairing dialed (the SSH Device's host). */
  address: string;
  /** This device is paired with the Host; the record is saved. */
  paired: boolean;
  host: PairedHost | null;
  /** Access this device was granted on the Host (`full`), or null. */
  grant: "full" | null;
  /** What did not go as planned (pairing unreachable, grant not raised). */
  warnings: string[];
}

export function hostAssistedProbe(deviceId: string): Promise<HostProbe> {
  return call("host_assisted_probe", { device_id: deviceId });
}

/**
 * Set a machine up as a Host over SSH and pair this device with it:
 * install or upgrade the approved binary, Remote Access on, daemon up,
 * pair over TCP with a challenge minted over SSH, grant Full. Progress
 * arrives through {@link onHostSetupProgress}. A Host that is set up but
 * not reachable over the network still succeeds, with `warnings`.
 */
export function hostSetupRemote(args: {
  deviceId: string;
  expectedSha256: string;
  port?: number;
  announceMdns?: boolean;
}): Promise<HostSetupResult> {
  return call("host_setup_remote", {
    device_id: args.deviceId,
    expected_sha256: args.expectedSha256,
    port: args.port,
    announce_mdns: args.announceMdns,
  });
}

// -- superseded ---------------------------------------------------------------
// The calls below stay exported only until the panels that still use them
// move to the ones above; they go in that same change.

/** One mDNS-discovered Host candidate (never auto-paired). */
export async function hostDiscoverHosts(timeoutSecs = 3): Promise<DiscoveredHost[]> {
  const result = await call<{ hosts: DiscoveredHost[] }>("host_discover_hosts", {
    timeout_secs: timeoutSecs,
  });
  return Array.isArray(result?.hosts) ? result.hosts : [];
}

/** Assisted-install probe (spec 05.4.1): OS/arch + binary SHA-256 shown
 * to the user for confirmation before any push. */
export interface AssistedProbe {
  os: string;
  arch: string;
  local_binary: string;
  local_sha256: string;
  already_installed: boolean;
  install_path: string;
}

export interface AssistedInstall {
  broker_path: string;
  fingerprint: string;
  sha256: string;
  autostart: string;
  os: string;
  arch: string;
}

export function hostAssistedInstall(
  deviceId: string,
  expectedSha256: string,
): Promise<AssistedInstall> {
  return call("host_assisted_install", {
    device_id: deviceId,
    expected_sha256: expectedSha256,
  });
}
