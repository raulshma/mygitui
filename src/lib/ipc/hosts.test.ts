import { describe, expect, it } from "vitest";
import { parseHostClipboardText, parseQrPairingPayload, qrPairingPayload } from "./hosts";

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
    expect(parseQrPairingPayload("https://example.com/?host=x")).toBeNull();
    expect(parseQrPairingPayload("mygitui://pair?host=x")).toBeNull();
    expect(parseQrPairingPayload("")).toBeNull();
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
