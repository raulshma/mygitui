import { describe, expect, it } from "vitest";
import {
  BROWSER_DEGRADED,
  decodeFrame,
  degradationLabel,
  encodeFrame,
  FRAME,
} from "./wsTransport";

describe("mgp ws framing", () => {
  it("round-trips kind/id/payload (incl. >255 id)", () => {
    const payload = new TextEncoder().encode('{"op":"repo_status"}');
    const frame = encodeFrame(FRAME.REQUEST, 70000, payload);
    const decoded = decodeFrame(frame);
    expect(decoded.kind).toBe(FRAME.REQUEST);
    expect(decoded.id).toBe(70000);
    expect(new TextDecoder().decode(decoded.payload)).toBe('{"op":"repo_status"}');
  });

  it("all spec frame kinds are defined", () => {
    expect(FRAME.HELLO).toBe(0x01);
    expect(FRAME.EVENT).toBe(0x04);
    expect(FRAME.RESUME).toBe(0x0a);
  });
});

describe("browser degradations are labelled (spec 04.6)", () => {
  it("every degraded feature has a user-facing label", () => {
    for (const [feature, label] of Object.entries(BROWSER_DEGRADED)) {
      expect(label.length, feature).toBeGreaterThan(10);
      expect(degradationLabel(feature)).toBe(label);
    }
    expect(degradationLabel("repo_status")).toBeNull();
  });

  it("relay and ssh transports are explicitly excluded for browser", () => {
    expect(degradationLabel("relayTransport")).toContain("desktop");
    expect(degradationLabel("sshTransport")).toContain("desktop");
  });
});
