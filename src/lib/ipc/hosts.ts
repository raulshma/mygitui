/**
 * Multi-machine Hosts client (spec 01.4/03.9): paired-Host records, Local
 * Host supervision, pairing over direct TCP, Session open/list/close on
 * remote Hosts. All commands flow through the injectable transport in
 * `client.ts` (Tauri on desktop; the browser WS transport drives the same
 * op names over MGP).
 */

import { isTauri } from "$lib/entry/dragdrop";
import { callTauriCommand } from "./client";
import { degradationLabel } from "./wsTransport";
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
} from "./types";

// Wire shapes are single-sourced from Rust via ts-rs (see ./types.ts);
// snake_case field names end to end (docs/contracts.md).
export type { PairedHost, SessionSummary, CheckoutRecord, Role };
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

export function hostPairBeginTcp(address: string, port?: number): Promise<{
  started: unknown;
  host_id: string;
  fingerprint: string;
  display_name: string;
  tls_pin: string | null;
}> {
  return call("host_pair_begin_tcp", { address, port });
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

/** Parity-matrix label for a feature in the current Client (spec 04):
 * desktop gets full parity; browser gets labelled degradations. */
export function parityLabel(feature: string): string | null {
  if (isTauri()) return null;
  // Browser: everything Host-executed is D; only Client-local surfaces
  // degrade — single-sourced label map lives with the browser transport.
  return degradationLabel(feature);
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

export function hostAssistedProbe(deviceId: string): Promise<AssistedProbe> {
  return call("host_assisted_probe", { device_id: deviceId });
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
