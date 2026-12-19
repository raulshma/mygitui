/**
 * Svelte actions for the Q30 touch set (Milestone 4): `swipeRow`
 * (swipe-right / swipe-left / long-press on a row) and
 * `pullRefresh` (pull-down-to-refresh on a scroller). Touch and pen
 * pointers only — mouse users keep right-click menus, buttons, and
 * HTML5 drag-and-drop exactly as before. Intent thresholds live in
 * the pure `swipe.ts` recognizers; this module is the DOM plumbing:
 * pointer capture, long-press timer, and click suppression after a
 * recognized gesture so the row's click handler does not also fire.
 */
import {
  LONG_PRESS_MAX_MOVE_PX,
  LONG_PRESS_MS,
  longPressFired,
  pullIntent,
  swipeIntent,
} from "./swipe";

export interface SwipeRowOptions {
  /** Swipe right (e.g. stage/unstage the row). */
  onSwipeRight?: () => void;
  /** Swipe left with release point (e.g. open the row's actions menu). */
  onSwipeLeft?: (x: number, y: number) => void;
  /** Long press at the touch point (e.g. open the row's context menu). */
  onLongPress?: (x: number, y: number) => void;
}

interface PointerStart {
  id: number;
  x: number;
  y: number;
  t: number;
}

export function swipeRow(node: HTMLElement, initial: SwipeRowOptions) {
  let opts = initial;
  const prevTouchAction = node.style.touchAction;
  // pan-y: vertical scrolling still works; the browser hands us
  // horizontal movement via pointer events.
  node.style.touchAction = "pan-y";

  let start: PointerStart | null = null;
  let longFired = false;
  let suppressClick = false;
  let timer: number | undefined;

  function clearTimer(): void {
    if (timer !== undefined) {
      window.clearTimeout(timer);
      timer = undefined;
    }
  }

  function onDown(event: PointerEvent): void {
    if (event.pointerType === "mouse") return;
    start = { id: event.pointerId, x: event.clientX, y: event.clientY, t: performance.now() };
    longFired = false;
    try {
      node.setPointerCapture(event.pointerId);
    } catch {
      // Capture is best-effort (some webviews throw for synthetic pointers).
    }
    clearTimer();
    if (opts.onLongPress) {
      timer = window.setTimeout(() => {
        timer = undefined;
        if (!start) return;
        const moved = 0; // movement cancels the timer in onMove
        if (longPressFired(moved, LONG_PRESS_MS)) {
          longFired = true;
          suppressClick = true;
          opts.onLongPress?.(start.x, start.y);
        }
      }, LONG_PRESS_MS);
    }
  }

  function onMove(event: PointerEvent): void {
    if (!start || event.pointerId !== start.id) return;
    const moved = Math.hypot(event.clientX - start.x, event.clientY - start.y);
    if (moved > LONG_PRESS_MAX_MOVE_PX) clearTimer();
  }

  function onUp(event: PointerEvent): void {
    if (!start || event.pointerId !== start.id) return;
    clearTimer();
    const from = start;
    start = null;
    if (longFired) return; // handled as long press; click suppressed
    const intent = swipeIntent(
      event.clientX - from.x,
      event.clientY - from.y,
      performance.now() - from.t,
    );
    if (intent === "right" && opts.onSwipeRight) {
      suppressClick = true;
      opts.onSwipeRight();
    } else if (intent === "left" && opts.onSwipeLeft) {
      suppressClick = true;
      opts.onSwipeLeft(event.clientX, event.clientY);
    }
  }

  function onCancel(event: PointerEvent): void {
    if (start && event.pointerId !== start.id) return;
    clearTimer();
    start = null;
  }

  function onClickCapture(event: Event): void {
    if (!suppressClick) return;
    suppressClick = false;
    event.stopPropagation();
    event.preventDefault();
  }

  node.addEventListener("pointerdown", onDown);
  node.addEventListener("pointermove", onMove);
  node.addEventListener("pointerup", onUp);
  node.addEventListener("pointercancel", onCancel);
  node.addEventListener("click", onClickCapture, true);

  return {
    update(next: SwipeRowOptions): void {
      opts = next;
    },
    destroy(): void {
      clearTimer();
      node.removeEventListener("pointerdown", onDown);
      node.removeEventListener("pointermove", onMove);
      node.removeEventListener("pointerup", onUp);
      node.removeEventListener("pointercancel", onCancel);
      node.removeEventListener("click", onClickCapture, true);
      node.style.touchAction = prevTouchAction;
    },
  };
}

export interface PullRefreshOptions {
  onRefresh: () => void;
}

/**
 * Pull-down-to-refresh for a scroll container: a touch drag starting
 * at scrollTop 0 that travels past the threshold refreshes on
 * release. Mouse pointers are ignored (buttons/keys refresh there).
 */
export function pullRefresh(node: HTMLElement, initial: PullRefreshOptions) {
  let opts = initial;
  let startY: number | null = null;
  let pointerId: number | null = null;

  function onDown(event: PointerEvent): void {
    if (event.pointerType === "mouse") return;
    if (node.scrollTop > 0) return;
    startY = event.clientY;
    pointerId = event.pointerId;
  }

  function onUp(event: PointerEvent): void {
    if (startY === null || event.pointerId !== pointerId) return;
    const dy = event.clientY - startY;
    startY = null;
    pointerId = null;
    if (pullIntent(dy, node.scrollTop <= 0)) opts.onRefresh();
  }

  function onCancel(): void {
    startY = null;
    pointerId = null;
  }

  node.addEventListener("pointerdown", onDown);
  node.addEventListener("pointerup", onUp);
  node.addEventListener("pointercancel", onCancel);

  return {
    update(next: PullRefreshOptions): void {
      opts = next;
    },
    destroy(): void {
      node.removeEventListener("pointerdown", onDown);
      node.removeEventListener("pointerup", onUp);
      node.removeEventListener("pointercancel", onCancel);
    },
  };
}
