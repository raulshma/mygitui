/**
 * Tests for the panel width tracker (`containerWidth.svelte`): synchronous
 * first measurement, detach resets to unmeasured, and `narrow` acting as a
 * `$derived` — consumers re-run only when the boolean flips, not on every
 * resize pixel.
 */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync } from "svelte";
import { createWidthTracker } from "./containerWidth.svelte";

/** Capturing ResizeObserver: the tests drive resizes by hand. */
class FakeResizeObserver {
  static instances: FakeResizeObserver[] = [];
  readonly callback: ResizeObserverCallback;
  constructor(callback: ResizeObserverCallback) {
    this.callback = callback;
    FakeResizeObserver.instances.push(this);
  }
  observe(): void {}
  unobserve(): void {}
  disconnect(): void {}
  resize(width: number): void {
    this.callback(
      [{ contentRect: { width } } as ResizeObserverEntry],
      this as unknown as ResizeObserver,
    );
  }
}

beforeEach(() => {
  FakeResizeObserver.instances = [];
  vi.stubGlobal("ResizeObserver", FakeResizeObserver);
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("createWidthTracker", () => {
  it("reads the width synchronously on attach and resets on detach", () => {
    // The tracker's attach effect needs an effect root (component init).
    let tracker: ReturnType<typeof createWidthTracker>;
    const dispose = $effect.root(() => {
      tracker = createWidthTracker(700);
    });
    try {
      expect(tracker!.width).toBe(0);
      expect(tracker!.narrow).toBe(false); // unmeasured renders the wide layout

      const node = document.createElement("div");
      Object.defineProperty(node, "clientWidth", { value: 420, configurable: true });
      tracker!.el = node;
      flushSync();

      expect(tracker!.width).toBe(420);
      expect(tracker!.narrow).toBe(true);

      tracker!.el = undefined;
      flushSync();
      expect(tracker!.width).toBe(0);
      expect(tracker!.narrow).toBe(false);
    } finally {
      dispose();
    }
  });

  it("narrow is derived: consumers re-run on flips, not on resize pixels", () => {
    let tracker: ReturnType<typeof createWidthTracker>;
    let narrowReads = 0;
    let widthReads = 0;
    const dispose = $effect.root(() => {
      tracker = createWidthTracker(700);
      $effect(() => {
        void tracker.narrow;
        narrowReads += 1;
      });
      $effect(() => {
        void tracker.width;
        widthReads += 1;
      });
    });
    try {
      flushSync();
      expect(tracker!.narrow).toBe(false);
      expect(narrowReads).toBe(1); // initial unmeasured → false

      const node = document.createElement("div");
      document.body.appendChild(node);
      tracker!.el = node;
      flushSync();
      const observer = FakeResizeObserver.instances.at(-1)!;

      // Wide (800): the width reader moves, the narrow reader does NOT —
      // false → false is no flip.
      observer.resize(800);
      flushSync();
      expect(tracker!.width).toBe(800);
      expect(tracker!.narrow).toBe(false);
      expect(narrowReads).toBe(1);

      // Narrow (500): the flip lands exactly once.
      observer.resize(500);
      flushSync();
      expect(tracker!.narrow).toBe(true);
      expect(narrowReads).toBe(2);

      // Deeper into the narrow band: width moves, narrow stays quiet.
      observer.resize(400);
      flushSync();
      expect(tracker!.narrow).toBe(true);
      expect(narrowReads).toBe(2);

      // Back out of the band: one more flip.
      observer.resize(900);
      flushSync();
      expect(tracker!.narrow).toBe(false);
      expect(narrowReads).toBe(3);
    } finally {
      dispose();
    }
  });

  it("holds the narrow state through the hysteresis dead band", () => {
    let tracker: ReturnType<typeof createWidthTracker>;
    const dispose = $effect.root(() => {
      tracker = createWidthTracker(560, 48);
    });
    try {
      const node = document.createElement("div");
      document.body.appendChild(node);
      tracker!.el = node;
      flushSync();
      const observer = FakeResizeObserver.instances.at(-1)!;

      observer.resize(800);
      flushSync();
      expect(tracker!.narrow).toBe(false);

      // Below the floor: narrow sets immediately.
      observer.resize(559);
      flushSync();
      expect(tracker!.narrow).toBe(true);

      // Inside the dead band (560–607): stays narrow — no flap.
      observer.resize(600);
      flushSync();
      expect(tracker!.narrow).toBe(true);
      observer.resize(561);
      flushSync();
      expect(tracker!.narrow).toBe(true);

      // Clearing the band re-expands.
      observer.resize(608);
      flushSync();
      expect(tracker!.narrow).toBe(false);

      // And from wide, entering the band from above does not collapse
      // early: only crossing below the floor sets narrow.
      observer.resize(590);
      flushSync();
      expect(tracker!.narrow).toBe(false);
      observer.resize(559);
      flushSync();
      expect(tracker!.narrow).toBe(true);
    } finally {
      dispose();
    }
  });
});
