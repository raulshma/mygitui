/**
 * Svelte action for Q30 pinch-to-text-size: tracks two simultaneous
 * touch/pen pointers on the node, converts their distance ratio
 * (relative to gesture start) into a clamped scale via the pure
 * recognizer in `pinch.ts`, and reports it through callbacks.
 * `onScale` fires on every move (live preview); `onCommit` fires
 * once when the gesture ends (persist the preference). Mouse
 * pointers are ignored — desktop keeps its existing zoom controls.
 *
 * While two pointers are down the node claims the gesture
 * (`touch-action: none` while pinching) and a click after release
 * is suppressed, mirroring `swipeRow`'s tap handling.
 */
import { pinchDistance, pinchScaleAt, type PinchPoint } from "./pinch";

export interface PinchScaleOptions {
  /** Current scale at gesture start (the ratio multiplies this). */
  getBaseScale: () => number;
  /** Live scale while pinching (1 = designed size). */
  onScale: (scale: number) => void;
  /** Final scale when the gesture ends (persist here). */
  onCommit?: (scale: number) => void;
}

export function pinchScale(node: HTMLElement, initial: PinchScaleOptions) {
  let opts = initial;
  const pointers = new Map<number, PinchPoint>();
  let startDistance = 0;
  let baseScale = 1;
  let pinching = false;
  let suppressClick = false;
  const prevTouchAction = node.style.touchAction;

  function distance(): number {
    const [a, b] = [...pointers.values()];
    if (!a || !b) return 0;
    return pinchDistance(a, b);
  }

  function onDown(event: PointerEvent): void {
    if (event.pointerType === "mouse") return;
    pointers.set(event.pointerId, { x: event.clientX, y: event.clientY });
    try {
      node.setPointerCapture(event.pointerId);
    } catch {
      // Capture is an optimization; tracking still works without it.
    }
    if (pointers.size === 2) {
      pinching = true;
      startDistance = distance();
      baseScale = opts.getBaseScale();
      node.style.touchAction = "none";
    }
  }

  function onMove(event: PointerEvent): void {
    if (!pointers.has(event.pointerId)) return;
    pointers.set(event.pointerId, { x: event.clientX, y: event.clientY });
    if (pinching && pointers.size === 2) {
      opts.onScale(pinchScaleAt(startDistance, distance(), baseScale));
    }
  }

  function onUp(event: PointerEvent): void {
    if (!pointers.has(event.pointerId)) return;
    if (pinching && pointers.size === 2) {
      // Capture the final scale BEFORE deleting: with one pointer
      // left distance() is 0, which would clamp every commit to the
      // minimum (device-verified: each pinch persisted 0.7).
      const final = pinchScaleAt(startDistance, distance(), baseScale);
      pinching = false;
      suppressClick = true;
      node.style.touchAction = prevTouchAction;
      pointers.delete(event.pointerId);
      opts.onCommit?.(final);
      return;
    }
    pointers.delete(event.pointerId);
  }

  function onClick(event: MouseEvent): void {
    if (!suppressClick) return;
    suppressClick = false;
    event.preventDefault();
    event.stopPropagation();
  }

  node.addEventListener("pointerdown", onDown);
  node.addEventListener("pointermove", onMove);
  node.addEventListener("pointerup", onUp);
  node.addEventListener("pointercancel", onUp);
  node.addEventListener("click", onClick, true);

  return {
    update(next: PinchScaleOptions) {
      opts = next;
    },
    destroy() {
      node.removeEventListener("pointerdown", onDown);
      node.removeEventListener("pointermove", onMove);
      node.removeEventListener("pointerup", onUp);
      node.removeEventListener("pointercancel", onUp);
      node.removeEventListener("click", onClick, true);
      node.style.touchAction = prevTouchAction;
    },
  };
}
