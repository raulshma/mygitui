import { describe, expect, it } from "vitest";
import { PHONE_MAX_WIDTH, resolvePhone } from "./device.svelte";

describe("resolvePhone", () => {
  it("is false without a touch-first pointer or the Android app", () => {
    expect(resolvePhone({ android: false, coarsePointer: false, width: 390 })).toBe(false);
    expect(resolvePhone({ android: false, coarsePointer: false, width: null })).toBe(false);
  });

  it("is true for a compact touch-first window", () => {
    expect(resolvePhone({ android: true, coarsePointer: true, width: 390 })).toBe(true);
    expect(resolvePhone({ android: false, coarsePointer: true, width: PHONE_MAX_WIDTH - 1 })).toBe(
      true,
    );
  });

  it("keeps the desktop shell on wide touch devices (tablets, unfolded foldables)", () => {
    expect(resolvePhone({ android: true, coarsePointer: true, width: PHONE_MAX_WIDTH })).toBe(
      false,
    );
    expect(resolvePhone({ android: false, coarsePointer: true, width: 1280 })).toBe(false);
  });

  it("fails open to the desktop shell on a broken width read", () => {
    expect(resolvePhone({ android: true, coarsePointer: true, width: null })).toBe(false);
    expect(resolvePhone({ android: true, coarsePointer: true, width: Number.NaN })).toBe(false);
    expect(resolvePhone({ android: true, coarsePointer: true, width: Number.POSITIVE_INFINITY })).toBe(
      false,
    );
  });
});
