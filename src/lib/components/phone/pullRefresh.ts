/**
 * Pull-to-refresh (Material): drag a list down from its top and release
 * to refresh. Touch only — a mouse has no gesture to give up, and the
 * desktop shell has other refresh affordances.
 *
 * The action attaches to the scroll container, which holds two children
 * it addresses by attribute:
 *
 * - `[data-pull-content]` — everything that scrolls; it is translated
 *   down while the finger pulls (at half its speed, resisting further
 *   past the threshold, as the platform does);
 * - `[data-pull-indicator]` — the spinner, parked just above the content
 *   (`position: absolute; bottom: 100%`), so it rides into view.
 *
 * A pull starts only at the very top of the scroll. While the refresh
 * runs the content rests at {@link RESTING_PX} with the spinner turning;
 * it eases back once the promise settles.
 */

export const RESTING_PX = 64;
/** Finger travel that arms the refresh (px). */
export const THRESHOLD_PX = 72;
/** The most the content is dragged past the threshold (px). */
export const MAX_DRAG_PX = 128;

/**
 * How far the content moves for a finger travel of `distance` px: half
 * the finger's travel up to the threshold, a quarter of what is beyond
 * (the platform's resistance), and never more than {@link MAX_DRAG_PX}.
 * Continuous from zero, so the content never jumps as the pull starts.
 */
export function dragOffset(distance: number): number {
  if (distance <= 0) return 0;
  const past = Math.max(distance - THRESHOLD_PX, 0);
  return Math.min((distance - past) / 2 + past / 4, MAX_DRAG_PX);
}

export function pullArmed(distance: number): boolean {
  return distance >= THRESHOLD_PX;
}

export interface PullRefreshOptions {
  /** Runs on release after an armed pull; the spinner rests until it settles. */
  refresh: () => unknown | Promise<unknown>;
  /** Skips the gesture (a refresh is already running elsewhere). */
  disabled?: boolean;
}

export function pullRefresh(scroller: HTMLElement, options: PullRefreshOptions) {
  let opts = options;
  const content = scroller.querySelector<HTMLElement>("[data-pull-content]");
  const indicator = scroller.querySelector<HTMLElement>("[data-pull-indicator]");
  let startY = 0;
  let pulling = false;
  let armed = false;
  let refreshing = false;

  function rest(offset: number, animate: boolean): void {
    if (!content) return;
    content.style.transition = animate ? "transform 240ms ease-out" : "none";
    content.style.transform = `translateY(${offset}px)`;
  }

  function setArmed(value: boolean): void {
    if (armed === value) return;
    armed = value;
    indicator?.toggleAttribute("data-armed", value);
  }

  function onStart(event: TouchEvent): void {
    if (refreshing || opts.disabled || scroller.scrollTop > 0 || event.touches.length !== 1) {
      return;
    }
    startY = event.touches[0].clientY;
    pulling = true;
    setArmed(false);
    rest(0, false);
  }

  function onMove(event: TouchEvent): void {
    if (!pulling) return;
    const distance = event.touches[0].clientY - startY;
    if (distance <= 0 || scroller.scrollTop > 0) {
      setArmed(false);
      rest(0, false);
      return;
    }
    // The content no longer scrolls once the pull owns the gesture.
    event.preventDefault();
    setArmed(pullArmed(distance));
    rest(dragOffset(distance), false);
  }

  function onEnd(): void {
    if (!pulling) return;
    pulling = false;
    const fire = armed;
    setArmed(false);
    if (!fire) {
      rest(0, true);
      return;
    }
    refreshing = true;
    indicator?.setAttribute("data-refreshing", "");
    rest(RESTING_PX, true);
    // The handler must not await, and a failed refresh must still put the
    // list back — never an unhandled rejection.
    void (async () => {
      try {
        await opts.refresh();
      } catch (err) {
        console.warn("[mygitui] pull-to-refresh failed:", err);
      } finally {
        refreshing = false;
        indicator?.removeAttribute("data-refreshing");
        rest(0, true);
      }
    })();
  }

  scroller.addEventListener("touchstart", onStart, { passive: true });
  scroller.addEventListener("touchmove", onMove, { passive: false });
  scroller.addEventListener("touchend", onEnd);
  scroller.addEventListener("touchcancel", onEnd);

  return {
    update(next: PullRefreshOptions): void {
      opts = next;
    },
    destroy(): void {
      scroller.removeEventListener("touchstart", onStart);
      scroller.removeEventListener("touchmove", onMove);
      scroller.removeEventListener("touchend", onEnd);
      scroller.removeEventListener("touchcancel", onEnd);
    },
  };
}
