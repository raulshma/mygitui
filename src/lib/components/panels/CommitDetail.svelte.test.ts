/**
 * CommitDetail's Workstream C structure (plan §7): ONE meta summary row
 * (sha chip + signature + summary), the Details popover holding the rest of
 * the metadata (committer, parents, describe, trailer-stripped message,
 * structured trailers, notes), the demoted action set (Cherry-pick/Revert
 * visible; rebase/checkout/copy-sha in the overflow), and file rows whose
 * Blame/History actions surface only on hover/focus (never always-visible
 * button pairs) with the `b`/`h` keyboard actions.
 */
import { cleanup, fireEvent, render, screen } from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Transport } from "$lib/ipc/client";
import { resetTransport, setTransport } from "$lib/ipc/client";
import type { DiffHunk, DiffLine, FileDiff } from "$lib/ipc/types";
import CommitDetail from "./CommitDetail.svelte";
import type { CommitInfo } from "$lib/ipc/types";
import { setContextLines, setWsMode } from "$lib/diff/diffPrefs.svelte";

// Keep the (lazy) Shiki pipeline out of the test entirely.
vi.mock("$lib/diff/highlight", () => ({
	cachedTokens: () => null,
	fileShebangLanguage: () => null,
	requestTokens: () => {},
	onTokensLanded: () => () => {},
	syntaxVersion: () => 0,
	setScheme: () => {},
}));

const PARENT = "1111111111111111111111111111111111111111";
const SHA = "2222222222222222222222222222222222222222";
const PARENT2 = "3333333333333333333333333333333333333333";
/** Well-known empty-tree oid a root commit diffs against. */
const EMPTY_TREE_OID = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

function info(): CommitInfo {
	return {
		sha: SHA,
		parents: [PARENT],
		author: { name: "A U Thor", email: "a@t.co", time: 1700000000, offset_minutes: 0 },
		committer: { name: "Committer C", email: "c@t.co", time: 1700000100, offset_minutes: 0 },
		summary: "the summary line",
		refs: [],
	};
}

function line(
	origin: DiffLine["origin"],
	text: string,
	oldNo: number | null,
	newNo: number | null,
): DiffLine {
	return { old_no: oldNo, new_no: newNo, origin, text, highlights: [] };
}

function files(): FileDiff[] {
	const hunk: DiffHunk = {
		old_start: 1,
		new_start: 1,
		lines: [line("+", "added", null, 1)],
	};
	return [
		{
			path: "src/changed.ts",
			old_path: null,
			binary: false,
			is_image: false,
			additions: 1,
			deletions: 0,
			hunks: [hunk],
		},
	];
}

/** Full message with a trailer block (must never render inline). */
const FULL_MESSAGE = "the summary line\n\nBody prose.\n\nSigned-off-by: A U Thor <a@t.co>\nT3-Head-Moved-At: 2026-01-01T00:00:00Z\n";

const streams: Array<{ onmessage: (files: FileDiff[]) => void }> = [];
/** `repo_diff_stream` call args, in call order (old/new sides under test). */
const streamCalls: Array<Record<string, unknown>> = [];

beforeEach(() => {
	streams.length = 0;
	streamCalls.length = 0;
	if (typeof Element.prototype.scrollTo !== "function") {
		Element.prototype.scrollTo = () => {};
	}
	setTransport(((command: string, args?: Record<string, unknown>) => {
		if (command === "repo_diff_stream") {
			const channel = args?.on_page as { onmessage: (files: FileDiff[]) => void };
			streams.push(channel);
			streamCalls.push(args ?? {});
			return Promise.resolve();
		}
		if (command === "repo_commit_message") return Promise.resolve(FULL_MESSAGE);
		if (command === "repo_commit_notes") return Promise.resolve([]);
		if (command === "repo_commit_signature") {
			return Promise.resolve({ signed: false, valid: null, kind: null, detail: null });
		}
		return Promise.resolve(null);
	}) as unknown as Transport);
});

afterEach(() => {
	cleanup();
	resetTransport();
	// The shared diff prefs module state must not leak between tests.
	setWsMode("all");
	setContextLines(3);
});

interface MountProps {
	info?: CommitInfo | null;
	onCherryPick?: () => void;
	onRevert?: () => void;
	onRebaseFromHere?: () => void;
	onCheckout?: () => void;
}

function mountDetail(props: MountProps = {}) {
	return render(CommitDetail, {
		repoId: "r1",
		info: props.info ?? info(),
		onCherryPick: props.onCherryPick ?? (() => {}),
		onRevert: props.onRevert ?? (() => {}),
		onRebaseFromHere: props.onRebaseFromHere,
		onCheckout: props.onCheckout,
	});
}

describe("CommitDetail meta summary row", () => {
	it("keeps the summary + sha chip in one header row", async () => {
		mountDetail();
		streams[0]?.onmessage(files());
		await tick();

		// The `.dsummary` DOM contract (e2e history_click/filehistory).
		const summary = document.querySelector(".dsummary");
		expect(summary?.textContent).toContain("the summary line");
		// The sha chip offers copy-on-click.
		expect(screen.getByRole("button", { name: `Copy sha ${SHA}` }).textContent).toBe(
			SHA.slice(0, 7),
		);
	});

	it("renders the raw sha NOT as text next to the summary", async () => {
		mountDetail();
		streams[0]?.onmessage(files());
		await tick();
		// The full sha lives only in aria labels/clipboard flows; the header
		// shows the 7-char chip.
		expect(document.querySelector(".dhead")?.textContent).not.toContain(SHA);
	});
});

describe("CommitDetail action row", () => {
	it("shows Cherry-pick/Revert and the overflow holds the rest", async () => {
		const onCherryPick = vi.fn();
		const onRebaseFromHere = vi.fn();
		mountDetail({ onCherryPick, onRebaseFromHere });
		streams[0]?.onmessage(files());
		await tick();

		expect(screen.getByRole("button", { name: "Cherry-pick" })).toBeTruthy();
		expect(screen.getByRole("button", { name: "Revert" })).toBeTruthy();
		// Demoted commands live in the ⋯ overflow (reachable, not visible).
		expect(screen.queryByText("Rebase from here")).toBeNull();
		await fireEvent.click(screen.getByRole("button", { name: "More commit actions" }));
		await tick();
		const rebase = screen.getByText("Rebase from here");
		await fireEvent.click(rebase);
		expect(onRebaseFromHere).toHaveBeenCalledOnce();
	});
});

describe("CommitDetail Details popover", () => {
	it("holds committer, parents, message and structured trailers", async () => {
		mountDetail();
		streams[0]?.onmessage(files());
		await tick();

		const trigger = screen.getByRole("button", { name: "Commit details" });
		await fireEvent.click(trigger);
		// bits-ui portals the content on the frame after the open toggle.
		await new Promise((resolve) => requestAnimationFrame(resolve));
		await tick();
		await tick();


		// Committer + clickable parent (the dd also carries the timestamps,
		// so the name needs a substring match).
		expect(screen.getByText("Committer C", { exact: false })).toBeTruthy();
		const content = document.querySelector('[data-slot="popover-content"]')!;
		const parent = [...content.querySelectorAll("button")].find((b) =>
			(b.textContent ?? "").trim() === PARENT.slice(0, 7),
		);
		expect(parent).toBeTruthy();
		// The body renders; the raw trailer lines do NOT render inline.
		expect(screen.getByText("Body prose.", { exact: false })).toBeTruthy();
		expect(screen.getByText("T3-Head-Moved-At")).toBeTruthy();
		expect(screen.getByText("A U Thor <a@t.co>")).toBeTruthy();
		expect(content.textContent).not.toContain("T3-Head-Moved-At: 2026");
	});
});

describe("CommitDetail root + merge diff sides", () => {
	it("diffs a root commit against the empty tree and renders its files", async () => {
		mountDetail({ info: { ...info(), parents: [] } });

		// Streamed with the empty tree as the old side — no dead end.
		expect(streamCalls).toHaveLength(1);
		expect(streamCalls[0]?.old).toEqual({ commit: EMPTY_TREE_OID });
		expect(streamCalls[0]?.new).toEqual({ commit: SHA });
		// No parent selector for a root commit.
		expect(screen.queryByRole("button", { name: /vs parent/ })).toBeNull();

		streams[0]?.onmessage(files());
		await tick();

		expect(document.querySelector(".dstate")?.textContent ?? "").not.toContain(
			"nothing to diff against",
		);
		const list = document.querySelector(".filelist")!;
		// Status-style row: basename primary, dir as the muted label.
		expect(list.querySelector(".base")?.textContent).toBe("changed.ts");
		expect(list.querySelector(".dir")?.textContent).toBe("src");
	});

	it("names the empty tree when a root commit's diff is empty", async () => {
		mountDetail({ info: { ...info(), parents: [] } });
		await tick();
		await tick();

		expect(document.querySelector(".dstate")?.textContent).toContain(
			"No changes against the empty tree.",
		);
	});

	it("merge selector switches the streamed side to the chosen parent", async () => {
		mountDetail({ info: { ...info(), parents: [PARENT, PARENT2] } });

		// Default: first parent (the pre-selector behaviour).
		expect(streamCalls).toHaveLength(1);
		expect(streamCalls[0]?.old).toEqual({ commit: PARENT });
		const vsParent1 = screen.getByRole("button", { name: /vs parent 1/ });
		const vsParent2 = screen.getByRole("button", { name: /vs parent 2/ });
		expect(vsParent1.getAttribute("aria-pressed")).toBe("true");
		expect(vsParent2.getAttribute("aria-pressed")).toBe("false");

		await fireEvent.click(vsParent2);
		await tick();
		await tick();

		// Re-streamed against parent 2, pressed state follows.
		expect(streamCalls).toHaveLength(2);
		expect(streamCalls[1]?.old).toEqual({ commit: PARENT2 });
		expect(streamCalls[1]?.new).toEqual({ commit: SHA });
		expect(screen.getByRole("button", { name: /vs parent 1/ }).getAttribute("aria-pressed")).toBe(
			"false",
		);
		expect(screen.getByRole("button", { name: /vs parent 2/ }).getAttribute("aria-pressed")).toBe(
			"true",
		);
		// The empty-diff copy names the selected parent.
		expect(document.querySelector(".dstate")?.textContent).toContain(
			"No changes against parent 2.",
		);

		// The new stream's pages render in the file list.
		streams[1]?.onmessage(files());
		await tick();
		expect(document.querySelector(".filelist")?.textContent).toContain("changed.ts");
	});

	it("single-parent commits render no parent selector", async () => {
		mountDetail();
		await tick();

		expect(screen.queryByRole("button", { name: /vs parent/ })).toBeNull();
		expect(streamCalls[0]?.old).toEqual({ commit: PARENT });
	});
});

describe("CommitDetail file rows", () => {
	it("shows letter/path/stats and hides Blame/History until hover/focus", async () => {
		mountDetail();
		streams[0]?.onmessage(files());
		await tick();

		// The changed-files list (DOM contract: `.filelist`) carries the
		// status letter, the path and the ± stats. (The path text also
		// occurs inside the diff's own file-header row — query the list.)
		const list = document.querySelector(".filelist")!;
		expect(list.querySelector(".fstat")?.textContent).toBe("A");
		// Status-style row: basename primary, dir as the muted label.
		expect(list.querySelector(".base")?.textContent).toBe("changed.ts");
		expect(list.querySelector(".dir")?.textContent).toBe("src");
		expect(list.querySelector(".counts")?.textContent).toContain("+1");
		// The row actions exist but are hover/focus-revealed only (the
		// class-driven reveal: hidden until the row is hovered/focused).
		const blame = screen.getByRole("button", { name: "Blame src/changed.ts" });
		expect(blame).toBeTruthy();
		// Reveal is class-driven on the row's action span: hidden until the
		// row is hovered/focused (group-hover/group-focus-within).
		const actions = document.querySelector(".filelist li .factions")!;
		expect(actions.className).toContain("opacity-0");
		expect(actions.className).toContain("group-hover:opacity-100");
		expect(actions.className).toContain("group-focus-within:opacity-100");
	});

		it("blames via the keyboard `b` on a focused row", async () => {
			mountDetail();
			streams[0]?.onmessage(files());
			await tick();

			const row = document.querySelector(".filelist li")!;
			await fireEvent.keyDown(row, { key: "b" });
			await tick();
			expect(document.querySelector(".dtab")?.textContent).toContain("Blame: src/changed.ts");
		});

		it("virtualizes the wide changed-files column for large commits", async () => {
			mountDetail();
			const manyFiles: FileDiff[] = Array.from({ length: 500 }, (_, i) => ({
				path: `src/file-${String(i).padStart(3, "0")}.ts`,
				old_path: null,
				binary: false,
				is_image: false,
				additions: 1,
				deletions: 0,
				hunks: [],
			}));
			streams[0]?.onmessage(manyFiles);
			await tick();

			// VirtualList mounts only the visible window + overscan (far fewer than 500),
			// while sizing the inner spacer to all 500 rows (500 * 26px = 13000px).
			const rows = document.querySelectorAll(".filelist li.frow");
			expect(rows.length).toBeGreaterThan(0);
			expect(rows.length).toBeLessThan(50);
			const spacer = document.querySelector(".filelist .vl-rows") as HTMLElement | null;
			expect(spacer?.style.height).toBe(`${500 * 26}px`);
		});

		it("flushes page 1 immediately and coalesces subsequent streamed pages per rAF", async () => {
			const pendingRafs: FrameRequestCallback[] = [];
			const cancelledIds = new Set<number>();
			let nextRafId = 1;
			const rafSpy = vi
				.spyOn(window, "requestAnimationFrame")
				.mockImplementation((cb) => {
					const id = nextRafId++;
					pendingRafs.push((ts) => {
						if (!cancelledIds.has(id)) cb(ts);
					});
					return id;
				});
			const cancelSpy = vi
				.spyOn(window, "cancelAnimationFrame")
				.mockImplementation((id) => {
					cancelledIds.add(id);
				});

			try {
				const { unmount } = mountDetail();
				const f1: FileDiff = {
					path: "src/p1.ts",
					old_path: null,
					binary: false,
					is_image: false,
					additions: 1,
					deletions: 0,
					hunks: [],
				};
				const f2: FileDiff = {
					path: "src/p2.ts",
					old_path: null,
					binary: false,
					is_image: false,
					additions: 2,
					deletions: 0,
					hunks: [],
				};
				const f3: FileDiff = {
					path: "src/p3.ts",
					old_path: null,
					binary: false,
					is_image: false,
					additions: 3,
					deletions: 0,
					hunks: [],
				};

				// Page 1 paints immediately (no rAF wait).
				streams[0]?.onmessage([f1]);
				await tick();
				expect(document.querySelector(".filelist")?.textContent).toContain("p1.ts");

				// Pages 2 and 3 coalesce into a single rAF flush.
				const rafCountBefore = pendingRafs.length;
				streams[0]?.onmessage([f2]);
				streams[0]?.onmessage([f3]);
				await tick();
				expect(pendingRafs.length - rafCountBefore).toBe(1);
				expect(document.querySelector(".filelist")?.textContent).not.toContain("p2.ts");

				// Run the queued animation frame -> both p2 and p3 land together.
				for (const cb of pendingRafs.splice(0)) cb(16);
				await tick();
				const listText = document.querySelector(".filelist")?.textContent ?? "";
				expect(listText).toContain("p1.ts");
				expect(listText).toContain("p2.ts");
				expect(listText).toContain("p3.ts");

				// Queuing another page and unmounting cancels the pending rAF.
				streams[0]?.onmessage([
					{ ...f3, path: "src/p4.ts" },
				]);
				const cancelCountBefore = cancelSpy.mock.calls.length;
				unmount();
				expect(cancelSpy.mock.calls.length).toBeGreaterThan(cancelCountBefore);
			} finally {
				rafSpy.mockRestore();
				cancelSpy.mockRestore();
			}
		});
	});

describe("CommitDetail partial diff stream (task 2.16)", () => {
	/** Transport whose FIRST `repo_diff_stream` stays pending until the test rejects it; later streams resolve. */
	function installFailingFirstStream(): { rejectFirst: (err: unknown) => void } {
		let rejectFirst: (err: unknown) => void = () => {};
		setTransport(((command: string, args?: Record<string, unknown>) => {
			if (command === "repo_diff_stream") {
				const channel = args?.on_page as { onmessage: (files: FileDiff[]) => void };
				streams.push(channel);
				streamCalls.push(args ?? {});
				if (streams.length === 1) {
					return new Promise((_resolve, reject) => {
						rejectFirst = reject;
					});
				}
				return Promise.resolve();
			}
			if (command === "repo_commit_message") return Promise.resolve(FULL_MESSAGE);
			if (command === "repo_commit_notes") return Promise.resolve([]);
			if (command === "repo_commit_signature") {
				return Promise.resolve({ signed: false, valid: null, kind: null, detail: null });
			}
			return Promise.resolve(null);
		}) as unknown as Transport);
		return { rejectFirst: (err) => rejectFirst(err) };
	}

	function secondFile(): FileDiff {
		return {
			path: "src/second.ts",
			old_path: null,
			binary: false,
			is_image: false,
			additions: 2,
			deletions: 0,
			hunks: [],
		};
	}

	it("keeps landed (and rAF-buffered) pages on a late stream error, with a retry notice", async () => {
		const { rejectFirst } = installFailingFirstStream();
		mountDetail();

		// Page 1 paints immediately; page 2 sits in the rAF buffer.
		streams[0]?.onmessage(files());
		streams[0]?.onmessage([secondFile()]);
		await tick();
		expect(document.querySelector(".filelist")?.textContent).toContain("changed.ts");

		// The stream dies late: rendered files must NOT blank.
		rejectFirst(new Error("late file exploded"));
		await tick();
		await tick();

		const listText = document.querySelector(".filelist")?.textContent ?? "";
		expect(listText).toContain("changed.ts");
		expect(listText).toContain("second.ts"); // buffered page flushed, not dropped
		expect(screen.getByText(/Stream incomplete — showing 2 files loaded so far/)).toBeTruthy();
		expect(screen.getByText(/late file exploded/)).toBeTruthy();
		// No full-surface error state while files are on screen.
		expect(document.body.textContent).not.toContain("Diff failed:");

		// Retry re-runs the stream and clears the notice.
		await fireEvent.click(screen.getByRole("button", { name: "Retry" }));
		await tick();
		await tick();
		expect(streamCalls).toHaveLength(2);
		expect(screen.queryByText(/Stream incomplete/)).toBeNull();

		streams[1]?.onmessage(files());
		await tick();
		expect(document.querySelector(".filelist")?.textContent).toContain("changed.ts");
	});

	it("keeps the full error state when the stream fails before any page lands", async () => {
		const { rejectFirst } = installFailingFirstStream();
		mountDetail();
		await tick();

		rejectFirst(new Error("boom zero pages"));
		await tick();
		await tick();

		expect(document.querySelector(".dstate")?.textContent).toContain(
			"Diff failed: boom zero pages",
		);
		expect(screen.queryByText(/Stream incomplete/)).toBeNull();
		expect(document.querySelector(".filelist")).toBeNull();
	});
});

describe("CommitDetail diff prefs (tasks 1.8/1.9)", () => {
	it("threads ws mode + context into the stream and re-streams on pref flips", async () => {
		setWsMode("all");
		setContextLines(3);
		mountDetail();
		await tick();
		expect(streamCalls).toHaveLength(1);
		expect(streamCalls[0]?.query).toEqual({
			paths: [],
			ignore_whitespace: false,
			whitespace: "all",
			context_lines: 3,
		});

		// Flipping the shared prefs re-runs the streaming effect with the new
		// backend options (no bus hop needed on this surface).
		setWsMode("ignore_at_eol");
		await tick();
		expect(streamCalls).toHaveLength(2);
		expect(streamCalls[1]?.query).toEqual({
			paths: [],
			ignore_whitespace: false,
			whitespace: "ignore_at_eol",
			context_lines: 3,
		});

		setContextLines(5);
		await tick();
		expect(streamCalls).toHaveLength(3);
		expect(streamCalls[2]?.query).toEqual(
			expect.objectContaining({ whitespace: "ignore_at_eol", context_lines: 5 }),
		);
	});
});
