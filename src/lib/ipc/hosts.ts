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
