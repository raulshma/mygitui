import { describe, expect, it, vi } from "vitest";
import {
  DEFAULT_HOST_PORT,
  PairingRefused,
  beginPairing,
  confirmPairing,
  dialError,
  normalizeAddress,
  pairWithQr,
  pairingPayloadFrom,
  parsePort,
  type PairingIpc,
} from "./pairingFlow";

const FP = "A4486B2215A4515D8E0C3A9B7F6D2E10";

/** An IPC double that records the order it was called in. */
function ipc(overrides: Partial<PairingIpc> = {}): PairingIpc & { calls: string[] } {
  const calls: string[] = [];
  return {
    calls,
    ensureLanAccess: vi.fn(async () => {
      calls.push("lan");
      return true;
    }),
    begin: vi.fn(async (_address, _port, challenge) => {
      calls.push(`begin:${challenge ?? "code"}`);
      return { fingerprint: FP, display_name: "studio", tls_pin: "pin-1" };
    }),
    confirm: vi.fn(async (args) => {
      calls.push(`confirm:${args.code}`);
      return { paired: true };
    }),
    ...overrides,
  };
}

describe("beginPairing", () => {
  it("asks for local-network access before dialing", async () => {
    const mock = ipc();
    const begun = await beginPairing(mock, "192.168.1.20", 9410);
    expect(mock.calls).toEqual(["lan", "begin:code"]);
    expect(begun).toEqual({
      address: "192.168.1.20",
      port: 9410,
      fingerprint: FP,
      tlsPin: "pin-1",
      displayName: "studio",
    });
  });

  it("refuses without the local-network permission and never dials", async () => {
    const mock = ipc({
      ensureLanAccess: vi.fn(async () => false),
    });
    await expect(beginPairing(mock, "192.168.1.20", undefined)).rejects.toMatchObject({
      name: "PairingRefused",
      kind: "lan-access",
    });
    expect(mock.begin).not.toHaveBeenCalled();
  });

  it("passes a dial failure through", async () => {
    const mock = ipc({
      begin: vi.fn(async () => {
        throw new Error("connection refused");
      }),
    });
    await expect(beginPairing(mock, "10.0.0.5", 9410)).rejects.toThrow("connection refused");
  });
});

describe("confirmPairing", () => {
  it("presents the code with the fingerprint and pin the Host answered with", async () => {
    const mock = ipc();
    const begun = await beginPairing(mock, "10.0.0.5", undefined);
    await confirmPairing(mock, begun, "123456");
    expect(mock.confirm).toHaveBeenCalledWith({
      address: "10.0.0.5",
      port: undefined,
      code: "123456",
      expectedFingerprint: FP,
      tlsPin: "pin-1",
    });
  });

  it("omits the pin when the Host presented none", async () => {
    const mock = ipc({
      begin: vi.fn(async () => ({ fingerprint: FP, display_name: "studio", tls_pin: null })),
    });
    const begun = await beginPairing(mock, "10.0.0.5", 9411);
    await confirmPairing(mock, begun, "000000");
    expect(mock.confirm).toHaveBeenCalledWith(
      expect.objectContaining({ port: 9411, tlsPin: undefined }),
    );
  });
});

describe("pairWithQr", () => {
  const payload = {
    address: "192.168.1.20",
    port: 9410,
    fingerprint: "A448-6B22-15A4-515D-8E0C-3A9B-7F6D-2E10",
    challenge: "654321",
  };

  it("pairs in one round trip with the QR's challenge", async () => {
    const mock = ipc();
    const begun = await pairWithQr(mock, payload);
    expect(mock.calls).toEqual(["lan", "begin:654321", "confirm:654321"]);
    expect(begun.fingerprint).toBe(FP);
  });

  it("refuses a QR whose fingerprint is not the one the machine presented", async () => {
    const mock = ipc({
      begin: vi.fn(async () => ({
        fingerprint: "00000000000000000000000000000000",
        display_name: "studio",
        tls_pin: "pin-1",
      })),
    });
    await expect(pairWithQr(mock, payload)).rejects.toBeInstanceOf(PairingRefused);
    await expect(pairWithQr(mock, payload)).rejects.toMatchObject({ kind: "fingerprint" });
    expect(mock.confirm).not.toHaveBeenCalled();
  });

  it("hands the QR's fingerprint and pin to the Host-side check before the challenge is sent", async () => {
    const pin = "ab12".repeat(16);
    const mock = ipc();
    await pairWithQr(mock, { ...payload, tlsPin: pin });
    expect(mock.begin).toHaveBeenCalledWith(
      payload.address,
      payload.port,
      payload.challenge,
      // As the QR spells it: the Host side compares loosely.
      { fingerprint: payload.fingerprint, tlsPin: pin },
    );
  });

  it("reports the Host-side refusal as a fingerprint refusal without confirming", async () => {
    // The Host side checks the presented fingerprint before it sends
    // the challenge, so a mismatch comes back from the dial itself.
    const mock = ipc({
      begin: vi.fn(async () => {
        throw new Error(
          "fingerprint mismatch: expected A448-6B22-…, host presented 0000-0000-…",
        );
      }),
    });
    await expect(pairWithQr(mock, payload)).rejects.toMatchObject({ kind: "fingerprint" });
    expect(mock.confirm).not.toHaveBeenCalled();
  });

  it("passes other dial failures through untouched", async () => {
    const mock = ipc({
      begin: vi.fn(async () => {
        throw new Error("connection refused");
      }),
    });
    await expect(pairWithQr(mock, payload)).rejects.toThrow("connection refused");
  });
});

describe("normalizeAddress", () => {
  it("strips whitespace, a scheme and a path", () => {
    expect(normalizeAddress(" 192.168.1.20 ")).toBe("192.168.1.20");
    expect(normalizeAddress("host://192.168.1.20/repo")).toBe("192.168.1.20");
    expect(normalizeAddress("http://studio.local:9410/")).toBe("studio.local:9410");
  });

  it("returns null for an empty field", () => {
    expect(normalizeAddress("")).toBeNull();
    expect(normalizeAddress("   ")).toBeNull();
    expect(normalizeAddress("host://")).toBeNull();
  });
});

describe("parsePort", () => {
  it("reads a port, defaults a blank field and rejects the rest", () => {
    expect(parsePort("9410")).toBe(9410);
    expect(parsePort("")).toBeNull();
    expect(parsePort("  ")).toBeNull();
    expect(Number.isNaN(parsePort("abc"))).toBe(true);
    expect(Number.isNaN(parsePort("0"))).toBe(true);
    expect(Number.isNaN(parsePort("70000"))).toBe(true);
    expect(Number.isNaN(parsePort("80.5"))).toBe(true);
  });
});

describe("dialError", () => {
  it("spells out the firewall and network causes", () => {
    const message = dialError(new Error("connection refused"), 9410);
    expect(message).toContain("connection refused");
    expect(message).toContain("TCP 9410");
    expect(message).toContain("same network");
    expect(dialError(new Error("timed out"), null)).toContain(`TCP ${DEFAULT_HOST_PORT}`);
  });

  it("passes other errors through", () => {
    expect(dialError(new Error("bad code"), 9410)).toBe("bad code");
  });
});

describe("pairingPayloadFrom", () => {
  it("accepts a pairing link and nothing else", () => {
    expect(
      pairingPayloadFrom(`mygitui://pair?host=10.0.0.5&port=9410&fp=${FP}&challenge=123456`),
    ).toEqual({ address: "10.0.0.5", port: 9410, fingerprint: FP, challenge: "123456" });
    expect(pairingPayloadFrom("https://example.com")).toBeNull();
    expect(pairingPayloadFrom("mygitui://pair?host=10.0.0.5")).toBeNull();
  });
});
