import { describe, expect, it } from "vitest";
import {
  parseHostClipboardText,
  parseQrPairingPayload,
  qrPairingPayload,
  sameFingerprint,
} from "./hosts";

describe("sameFingerprint", () => {
  it("ignores grouping and case, and never matches an empty side", () => {
    expect(sameFingerprint("AB12-CD34-EF56-0078", "ab12cd34ef560078")).toBe(true);
    expect(sameFingerprint("ab12cd34ef560078", "AB12-CD34-EF56-0078")).toBe(true);
    expect(sameFingerprint("AB12-CD34-EF56-0078", "AB12-CD34-EF56-0079")).toBe(false);
    expect(sameFingerprint("", "AB12CD34")).toBe(false);
    expect(sameFingerprint("AB12CD34", "")).toBe(false);
  });
});

describe("QR pairing payload", () => {
  it("round-trips address, port, fingerprint and challenge", () => {
    const payload = qrPairingPayload("192.168.1.10", 9411, "AB12-CD34", "tok123");
    expect(parseQrPairingPayload(payload)).toEqual({
      address: "192.168.1.10",
      port: 9411,
      fingerprint: "AB12-CD34",
      challenge: "tok123",
    });
  });

  it("defaults the port and rejects foreign or malformed text", () => {
    expect(
      parseQrPairingPayload("mygitui://pair?host=my-pc.local&fp=AB&challenge=t"),
    ).toMatchObject({ port: 9410 });
    // An unusable port (out of u16 range, zero, fractional) defaults,
    // matching the Rust twin — never dialled as-is.
    expect(
      parseQrPairingPayload("mygitui://pair?host=h&port=99999&fp=AB&challenge=t"),
    ).toMatchObject({ port: 9410 });
    expect(
      parseQrPairingPayload("mygitui://pair?host=h&port=0&fp=AB&challenge=t"),
    ).toMatchObject({ port: 9410 });
    expect(
      parseQrPairingPayload("mygitui://pair?host=h&port=9410.5&fp=AB&challenge=t"),
    ).toMatchObject({ port: 9410 });
    expect(parseQrPairingPayload("https://example.com/?host=x")).toBeNull();
    expect(parseQrPairingPayload("mygitui://pair?host=x")).toBeNull();
    expect(parseQrPairingPayload("")).toBeNull();
  });

  it("carries the Host's certificate pin when it has one", () => {
    const pin = "ab12".repeat(16);
    const payload = qrPairingPayload("192.168.1.10", 9410, "AB12-CD34", "tok123", pin);
    expect(payload).toContain(`&pin=${pin}`);
    expect(parseQrPairingPayload(payload)).toMatchObject({ tlsPin: pin });
    // A QR from a Host without a pin has no `pin` at all.
    expect(qrPairingPayload("192.168.1.10", 9410, "AB12-CD34", "tok123", "")).not.toContain(
      "pin=",
    );
    expect(
      parseQrPairingPayload("mygitui://pair?host=h&fp=AB&challenge=t")?.tlsPin,
    ).toBeUndefined();
  });

  it("refuses a QR whose pin is not a certificate pin instead of pairing unpinned", () => {
    expect(parseQrPairingPayload("mygitui://pair?host=h&fp=AB&challenge=t&pin=nope")).toBeNull();
    expect(parseQrPairingPayload(`mygitui://pair?host=h&fp=AB&challenge=t&pin=${"ab".repeat(31)}`)).toBeNull();
  });
});

describe("parseHostClipboardText (M7 clipboard lane)", () => {
  it("extracts string text and treats everything else as empty", () => {
    expect(parseHostClipboardText({ text: "hello" })).toBe("hello");
    expect(parseHostClipboardText({ text: "" })).toBe("");
    expect(parseHostClipboardText({ text: 42 })).toBe("");
    expect(parseHostClipboardText({})).toBe("");
    expect(parseHostClipboardText(null)).toBe("");
    expect(parseHostClipboardText("hello")).toBe("");
    expect(parseHostClipboardText(undefined)).toBe("");
  });
});
