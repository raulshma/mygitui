import { describe, expect, it } from "vitest";
import {
  PINCH_DEFAULT_SCALE,
  PINCH_MAX_SCALE,
  PINCH_MIN_SCALE,
  clampPinchScale,
  loadCodeTextScale,
  pinchDistance,
  pinchScaleAt,
  saveCodeTextScale,
  type ScaleStorage,
} from "./pinch";

describe("pinchDistance", () => {
  it("measures euclidean distance between the two pointers", () => {
    expect(pinchDistance({ x: 0, y: 0 }, { x: 3, y: 4 })).toBe(5);
    expect(pinchDistance({ x: 10, y: 10 }, { x: 10, y: 10 })).toBe(0);
  });
});

describe("pinchScaleAt", () => {
  it("scales the base by the distance ratio", () => {
    expect(pinchScaleAt(100, 150, 1)).toBe(1.5);
    expect(pinchScaleAt(100, 75, 1.2)).toBeCloseTo(0.9);
    expect(pinchScaleAt(100, 100, 1.3)).toBe(1.3);
  });

  it("clamps to the supported range", () => {
    expect(pinchScaleAt(10, 1000, 1)).toBe(PINCH_MAX_SCALE);
    expect(pinchScaleAt(1000, 10, 1)).toBe(PINCH_MIN_SCALE);
  });

  it("keeps the (clamped) base for degenerate samples", () => {
    expect(pinchScaleAt(0, 100, 1.4)).toBe(1.4);
    expect(pinchScaleAt(100, Number.NaN, 1.4)).toBe(1.4);
    expect(pinchScaleAt(100, 100, Number.POSITIVE_INFINITY)).toBe(
      PINCH_DEFAULT_SCALE,
    );
  });
});

describe("clampPinchScale", () => {
  it("bounds finite values and defaults non-finite ones", () => {
    expect(clampPinchScale(1)).toBe(1);
    expect(clampPinchScale(99)).toBe(PINCH_MAX_SCALE);
    expect(clampPinchScale(0)).toBe(PINCH_MIN_SCALE);
    expect(clampPinchScale(Number.NaN)).toBe(PINCH_DEFAULT_SCALE);
  });
});

function memoryStorage(initial: Record<string, string> = {}): ScaleStorage {
  const data = { ...initial };
  return {
    getItem: (k) => (k in data ? data[k] : null),
    setItem: (k, v) => {
      data[k] = v;
    },
  };
}

describe("code text scale persistence", () => {
  it("defaults to 1 with empty or invalid storage", () => {
    expect(loadCodeTextScale(memoryStorage())).toBe(1);
    expect(loadCodeTextScale(memoryStorage({ "mygitui-code-text-scale": "junk" }))).toBe(1);
    expect(loadCodeTextScale(null)).toBe(1);
  });

  it("round-trips a saved scale, clamped", () => {
    const storage = memoryStorage();
    saveCodeTextScale(1.6, storage);
    expect(loadCodeTextScale(storage)).toBe(1.6);
    saveCodeTextScale(99, storage);
    expect(loadCodeTextScale(storage)).toBe(PINCH_MAX_SCALE);
  });

  it("survives throwing storage", () => {
    const throwing: ScaleStorage = {
      getItem: () => {
        throw new Error("denied");
      },
      setItem: () => {
        throw new Error("denied");
      },
    };
    expect(loadCodeTextScale(throwing)).toBe(1);
    expect(() => saveCodeTextScale(1.5, throwing)).not.toThrow();
  });
});
