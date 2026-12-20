import { afterEach, describe, expect, it, vi } from "vitest";
import { bottomDock, DOCK_BOTTOM_VAR, dockBottom } from "./bottomDock.svelte";

/** An element reporting a fixed height (jsdom lays nothing out). */
function box(height: number): HTMLElement {
  const el = document.createElement("div");
  el.getBoundingClientRect = () =>
    ({ height, width: 100, top: 0, left: 0, right: 100, bottom: height }) as DOMRect;
  document.body.append(el);
  return el;
}

/** Lets the action's deferred recompute (queued first) run. */
async function settled(): Promise<void> {
  await new Promise<void>((resolve) => queueMicrotask(resolve));
}

function published(): string {
  return document.documentElement.style.getPropertyValue(DOCK_BOTTOM_VAR);
}

/** Stands in for the engine's observer: tests deliver the resize themselves. */
const observers = new Map<Element, ResizeObserverCallback>();
class FakeResizeObserver implements ResizeObserver {
  constructor(private readonly callback: ResizeObserverCallback) {}
  observe(target: Element): void {
    observers.set(target, this.callback);
  }
  unobserve(target: Element): void {
    observers.delete(target);
  }
  disconnect(): void {}
}

function resize(target: Element, height: number): void {
  const callback = observers.get(target);
  if (!callback) throw new Error("element is not observed");
  const record = { target, contentRect: { height } } as unknown as ResizeObserverEntry;
  callback([record], {} as ResizeObserver);
}

vi.stubGlobal(
  "ResizeObserver",
  // The module creates its observer at the first registration; this file
  // owns that class for every test.
  FakeResizeObserver,
);

afterEach(() => {
  document.body.replaceChildren();
  document.documentElement.style.removeProperty(DOCK_BOTTOM_VAR);
});

describe("bottomDock", () => {
  it("sums what is docked and publishes the height on <html>", () => {
    dockBottom(box(40), true);
    dockBottom(box(30), true);
    expect(bottomDock.height).toBe(70);
    expect(published()).toBe("70px");
  });

  it("rounds a fractional layout up, so nothing is covered by a fraction", () => {
    dockBottom(box(10.4), true);
    dockBottom(box(10.4), true);
    expect(bottomDock.height).toBe(21);
  });

  it("leaves an element out until it is at the bottom edge", async () => {
    const action = dockBottom(box(44), false);
    expect(bottomDock.height).toBe(0);

    action.update(true);
    await settled();
    expect(bottomDock.height).toBe(44);

    action.update(false);
    await settled();
    expect(bottomDock.height).toBe(0);
  });

  it("follows a resize of a docked element", () => {
    const el = box(44);
    dockBottom(el, true);
    resize(el, 120);
    expect(bottomDock.height).toBe(120);
  });

  it("ignores a view that is kept alive hidden", async () => {
    const el = box(140);
    // jsdom has no checkVisibility: stand in for the engine's answer.
    let visible = false;
    el.checkVisibility = () => visible;
    const action = dockBottom(el, true);
    expect(bottomDock.height).toBe(0);

    visible = true;
    action.update(false);
    await settled();
    action.update(true);
    await settled();
    expect(bottomDock.height).toBe(140);
  });

  it("forgets an element that goes away", () => {
    const gone = box(60);
    const stays = box(20);
    dockBottom(stays, true);
    const action = dockBottom(gone, true);
    expect(bottomDock.height).toBe(80);

    action.destroy();
    expect(bottomDock.height).toBe(20);
    expect(observers.has(gone)).toBe(false);

    // Removed from the document without the action hearing of it.
    stays.remove();
    dockBottom(box(5), true);
    expect(bottomDock.height).toBe(5);
  });
});
