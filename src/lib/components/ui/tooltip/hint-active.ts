/**
 * App-wide open-pill registry for `Hint`.
 *
 * Every `Hint` is self-contained (own `Provider`), so bits-ui cannot
 * coordinate them — nested hints (a whole-row trigger wrapping
 * path/dir/badge triggers) could otherwise hold several pills open at
 * once. This registry enforces the tooltip invariant instead: opening
 * one pill closes whoever held the slot before it.
 *
 * Per-JS-context state, so popout windows coordinate among themselves.
 */

let activeCloser: (() => void) | null = null;

/**
 * Take the open slot, closing the pill that currently holds it (if any).
 * `close` must be idempotent — it can be invoked here and again by the
 * caller's own teardown.
 */
export function claimActiveHint(close: () => void): void {
	if (activeCloser !== null && activeCloser !== close) activeCloser();
	activeCloser = close;
}

/** Give the slot back. No-op when someone else already claimed it. */
export function releaseActiveHint(close: () => void): void {
	if (activeCloser === close) activeCloser = null;
}

/**
 * Nested-hint arbitration: a Hint whose trigger sits INSIDE another Hint's
 * trigger (a status row's outer hint wrapping a path-segment hint, say).
 * A `pointermove` bubbles through both, so both dwell timers arm in the
 * same event — the inner one, armed microseconds earlier, fires first and
 * mounts a pill that the outer hint's claim closes moments later: a
 * visible flash of the inner pill. The inner pill could never survive
 * anyway (the single-pill slot above always hands it to the outer), so
 * the inner hint stands down instead: while an ANCESTOR hint is a
 * candidate (dwelling or already dwelled), the inner dwell timer does
 * not mount. Candidates register their trigger element from arm time
 * until disarm/unmount; containment is strict (an element never
 * suppresses itself, and a descendant candidate never suppresses its
 * ancestor).
 */
const hintCandidates = new Map<object, Element | null>();

/** Registers a hint as a dwell candidate (arm time → disarm/unmount). */
export function registerHintCandidate(token: object, el: Element | null): void {
	hintCandidates.set(token, el);
}

/** Drops a hint's candidate registration. */
export function unregisterHintCandidate(token: object): void {
	hintCandidates.delete(token);
}

/**
 * True when a DIFFERENT registered candidate's element strictly contains
 * `el` (the candidate is an ancestor hint still in play).
 */
export function hasAncestorHintCandidate(token: object, el: Element | null): boolean {
	if (el === null) return false;
	for (const [otherToken, otherEl] of hintCandidates) {
		if (otherToken === token || otherEl === null || otherEl === el) continue;
		if (otherEl.contains(el)) return true;
	}
	return false;
}

/**
 * Arming grace after a scroll, covering the browser's hover recompute
 * waves: when a scroll (or the virtualizer's follow-up row replacement)
 * moves elements under a stationary pointer, the browser re-sends
 * `pointerenter` to bits-ui's trigger — which would re-open the very pill
 * the scroll dismissal just closed. The waves land within ~0-350ms of the
 * scroll; a real hover after a scroll re-arms through the ungated
 * `pointermove` path instead (pointer movement always accompanies it).
 */
const SCROLL_GRACE_MS = 600;

let lastScrollAt = 0;

/** True when a scroll happened within the arming grace window. */
export function recentlyScrolled(): boolean {
	return performance.now() - lastScrollAt < SCROLL_GRACE_MS;
}

if (typeof window !== "undefined") {
	window.addEventListener(
		"scroll",
		() => {
			lastScrollAt = performance.now();
		},
		{ capture: true, passive: true },
	);
}

/**
 * Press guard for the idle→armed trigger swap.
 *
 * Arming (and un-arming) replaces the trigger element — the idle trigger is
 * swapped for the real one and back. A browser only dispatches `click` when
 * `mousedown` and `mouseup` land on the same element, so a swap that fires
 * while a press is in flight deletes the click: the user's first press does
 * nothing and they must click again. The dwell timer fires ~300ms after the
 * pointer lands — exactly when an aiming user presses.
 *
 * `deferWhilePressed` runs `flip` immediately when no press is in flight,
 * and otherwise parks it until the current press ends — flushed from a
 * `setTimeout(0)` so the queued `mouseup`/`click` dispatch on the stable
 * element completes first. A press that resumes before the timeout fires
 * keeps the flip parked (it flushes on the next release).
 */
let pressed = false;
let parked: (() => void) | null = null;

export function deferWhilePressed(flip: () => void): void {
	if (!pressed) {
		flip();
		return;
	}
	parked = flip;
}

function flushParked(): void {
	if (parked === null) return;
	setTimeout(() => {
		if (pressed || parked === null) return;
		const flip = parked;
		parked = null;
		flip();
	}, 0);
}

if (typeof window !== "undefined") {
	window.addEventListener(
		"pointerdown",
		() => {
			pressed = true;
		},
		{ capture: true, passive: true },
	);
	const release = (): void => {
		pressed = false;
		flushParked();
	};
	window.addEventListener("pointerup", release, {
		capture: true,
		passive: true,
	});
	// A cancelled or abandoned press dispatches no click, so the flip can
	// run right away; a window that loses focus mid-press never sends one.
	window.addEventListener("pointercancel", release, {
		capture: true,
		passive: true,
	});
	window.addEventListener("blur", release);
}

/** True while a pointer press is in flight anywhere in the window. */
export function isPressInFlight(): boolean {
	return pressed;
}
