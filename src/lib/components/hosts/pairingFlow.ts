/**
 * Direct-TCP pairing as one call per path, for the phone's pairing sheet
 * (the desktop Hosts panel runs the same ceremony inline). The module
 * owns the order and the refusals; the UI owns layout and copy:
 *
 * 1. the local-network permission — Android 17 denies dialing a LAN
 *    address until it is granted, so nothing is dialed before it;
 * 2. `host_pair_begin_tcp` — the Host answers with its fingerprint and
 *    TLS pin. For a QR payload the fingerprint the QR announced must be
 *    the one the machine presented, or pairing stops — and the Host
 *    checks that before the challenge leaves this device: the QR is the
 *    out-of-band identity check, and the address in it is only a hint.
 *    A QR that carries the Host's certificate pin also pins the dial,
 *    so no other machine at that address can read the challenge;
 * 3. `host_pair_confirm_tcp` — the 6-digit code read on the Host (the
 *    QR's challenge) is presented with the SAME fingerprint and pin, so
 *    the machine that confirms is the one that answered.
 *
 * The IPC is injected, so the ceremony is unit-tested without Tauri.
 */

import {
  parseQrPairingPayload,
  sameFingerprint,
  type ExpectedPairingHost,
  type QrPairingPayload,
} from "$lib/ipc/hosts";
import { describeError } from "$lib/errors";

/** The pairing calls this flow needs (the real ones live in `$lib/ipc/hosts`). */
export interface PairingIpc {
  /** Android 17 local-network permission; true everywhere else. */
  ensureLanAccess(): Promise<boolean>;
  begin(
    address: string,
    port: number | undefined,
    qrChallenge?: string,
    /** What the Host must present before a QR challenge is sent to it. */
    expected?: ExpectedPairingHost,
  ): Promise<{ fingerprint: string; display_name: string; tls_pin: string | null }>;
  confirm(args: {
    address: string;
    port?: number;
    code: string;
    expectedFingerprint: string;
    tlsPin?: string;
  }): Promise<unknown>;
}

/** What the Host answered the dial with (the "enter the code" step). */
export interface BegunPairing {
  address: string;
  port: number | undefined;
  fingerprint: string;
  tlsPin: string | null;
  displayName: string;
}

/** Default daemon TCP port (the Host's Remote Access listener). */
export const DEFAULT_HOST_PORT = 9410;

/** A pairing this flow refused before or after dialing; `kind` picks the copy. */
export class PairingRefused extends Error {
  constructor(
    message: string,
    readonly kind: "lan-access" | "fingerprint" | "payload",
  ) {
    super(message);
    this.name = "PairingRefused";
  }
}

/**
 * A typed address as the dial wants it: whitespace and a stray
 * `host://`/`http://` scheme or trailing path removed. Returns `null`
 * when nothing that could be an address is left.
 */
export function normalizeAddress(raw: string): string | null {
  let text = raw.trim();
  const scheme = /^[a-z][a-z0-9+.-]*:\/\//i.exec(text);
  if (scheme) text = text.slice(scheme[0].length);
  text = text.replace(/[/?#].*$/, "").trim();
  return text === "" ? null : text;
}

/**
 * A typed port: `null` when blank (the default), `undefined`-safe, and
 * `NaN` for something that is not a port in range (the caller keeps the
 * field in its error state rather than dialing a guess).
 */
export function parsePort(raw: string): number | null | typeof NaN {
  const text = raw.trim();
  if (text === "") return null;
  const port = Number(text);
  return Number.isInteger(port) && port >= 1 && port <= 65535 ? port : Number.NaN;
}

/**
 * Why a pairing dial failed, with the network causes spelled out: a
 * Host that does not answer on its TCP port is almost always a firewall
 * or a different network, not a pairing problem.
 */
export function dialError(err: unknown, port: number | null | undefined): string {
  const message = describeError(err);
  return /timed? ?out|unreachable|refused|no route/i.test(message)
    ? `${message} — check that the Host lets TCP ${port || DEFAULT_HOST_PORT} in (firewall) and that both devices are on the same network.`
    : message;
}

/**
 * Dials a Host at `address:port` for code pairing. Resolves with what the
 * Host presented (the code step follows); rejects with `PairingRefused`
 * when the local-network permission is missing, or the underlying dial
 * error otherwise.
 */
export async function beginPairing(
  ipc: PairingIpc,
  address: string,
  port: number | undefined,
  qrChallenge?: string,
  expected?: ExpectedPairingHost,
): Promise<BegunPairing> {
  if (!(await ipc.ensureLanAccess())) {
    throw new PairingRefused(
      "Local-network access is off for this app — allow it to reach Hosts on this network.",
      "lan-access",
    );
  }
  const begun = await ipc.begin(address, port, qrChallenge, expected);
  return {
    address,
    port,
    fingerprint: begun.fingerprint,
    tlsPin: begun.tls_pin,
    displayName: begun.display_name,
  };
}

/** Presents the code read on the Host, expecting the same fingerprint and pin. */
export function confirmPairing(
  ipc: PairingIpc,
  pairing: BegunPairing,
  code: string,
): Promise<unknown> {
  return ipc.confirm({
    address: pairing.address,
    port: pairing.port,
    code,
    expectedFingerprint: pairing.fingerprint,
    tlsPin: pairing.tlsPin ?? undefined,
  });
}

/**
 * Pairs through a QR the Host displayed: one round trip, because the QR
 * carries the challenge. The fingerprint announced in the QR must equal
 * the one the machine at that address presents — a mismatch means the
 * QR is stale or the address was redirected, and pairing is refused
 * without confirming. The Host side makes that check before the
 * challenge is sent (and pins the dial when the QR carries a pin); the
 * check here repeats it for an IPC that does not.
 */
export async function pairWithQr(
  ipc: PairingIpc,
  payload: QrPairingPayload,
): Promise<BegunPairing> {
  let begun: BegunPairing;
  try {
    begun = await beginPairing(ipc, payload.address, payload.port, payload.challenge, {
      fingerprint: payload.fingerprint,
      tlsPin: payload.tlsPin,
    });
  } catch (err) {
    if (/fingerprint mismatch/i.test(describeError(err))) {
      throw new PairingRefused(
        "Fingerprint mismatch — refusing to confirm this QR payload.",
        "fingerprint",
      );
    }
    throw err;
  }
  if (!sameFingerprint(begun.fingerprint, payload.fingerprint)) {
    throw new PairingRefused(
      "Fingerprint mismatch — refusing to confirm this QR payload.",
      "fingerprint",
    );
  }
  await confirmPairing(ipc, begun, payload.challenge);
  return begun;
}

/** The QR payload of a scanned or pasted `mygitui://pair?…` link; `null` when it is not one. */
export function pairingPayloadFrom(text: string): QrPairingPayload | null {
  return parseQrPairingPayload(text);
}
