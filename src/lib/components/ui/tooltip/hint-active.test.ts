import { afterEach, describe, expect, vi } from "vitest";
import { test } from "vitest";
import {
	claimActiveHint,
	hasAncestorHintCandidate,
	registerHintCandidate,
	releaseActiveHint,
	unregisterHintCandidate,
} from "./hint-active.js";

/** Registry semantics: one open slot app-wide, idempotent close/release. */
describe("hint-active", () => {
	afterEach(() => {
		vi.restoreAllMocks();
	});

	test("claiming closes the previous holder", () => {
		const closes = { a: vi.fn(), b: vi.fn() };
		claimActiveHint(closes.a);
		claimActiveHint(closes.b);
		expect(closes.a).toHaveBeenCalledTimes(1);
		expect(closes.b).not.toHaveBeenCalled();
		releaseActiveHint(closes.b);
	});

	test("re-claiming the same closer does not close itself", () => {
		const close = vi.fn();
		claimActiveHint(close);
		claimActiveHint(close);
		expect(close).not.toHaveBeenCalled();
		releaseActiveHint(close);
	});

	test("a registered ancestor candidate suppresses only its descendants", () => {
		const outer = document.createElement("div");
		const inner = document.createElement("span");
		const sibling = document.createElement("span");
		outer.append(inner, sibling);
		document.body.append(outer);
		const outerToken = {};
		const innerToken = {};
		try {
			registerHintCandidate(outerToken, outer);
			// Descendant of a registered ancestor → suppressed.
			expect(hasAncestorHintCandidate(innerToken, inner)).toBe(true);
			// The ancestor itself is never suppressed by its own entry,
			// and a descendant candidate never suppresses the ancestor.
			registerHintCandidate(innerToken, inner);
			expect(hasAncestorHintCandidate(outerToken, outer)).toBe(false);
			// Null element (focus path) is never suppressed.
			expect(hasAncestorHintCandidate(innerToken, null)).toBe(false);
			// Unregistering the ancestor lifts the suppression.
			unregisterHintCandidate(outerToken);
			expect(hasAncestorHintCandidate(innerToken, inner)).toBe(false);
		} finally {
			unregisterHintCandidate(outerToken);
			unregisterHintCandidate(innerToken);
			outer.remove();
		}
	});

	test("release is a no-op when someone else holds the slot", () => {
		const closes = { a: vi.fn(), b: vi.fn() };
		claimActiveHint(closes.a);
		claimActiveHint(closes.b);
		// `a`'s teardown runs after `b` already claimed the slot — it must
		// not release `b`'s claim.
		releaseActiveHint(closes.a);
		const c = vi.fn();
		claimActiveHint(c);
		expect(closes.b).toHaveBeenCalledTimes(1);
		releaseActiveHint(c);
	});
});
