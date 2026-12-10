/**
 * DiffToolbar — the ONE diff control row (plan §7.4). Covers the component
 * contract on top of bits-ui: the segmented Split|Unified picker reports
 * `aria-pressed` and routes through `onModeChange`, the Wrap and
 * Ignore-whitespace icon toggles carry the toolbar's historical accessible
 * names ("Wrap long lines" / "Ignore whitespace") so palette/e2e targets
 * keep working, and the overflow menu hosts the demoted commands (copy
 * diff, open in editor, hide-ws, word highlights).
 */
import { cleanup, fireEvent, render, screen } from "@testing-library/svelte";
import { tick } from "svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import DiffToolbar from "./DiffToolbar.svelte";
import {
	diffPrefs,
	setContextLines,
	setWsMode,
} from "$lib/diff/diffPrefs.svelte";

// The icon resolver needs the real module (static lucide import) — no mock
// needed; Icon.svelte renders whatever appIcon returns (or nothing).

afterEach(cleanup);

beforeEach(() => {
	setWsMode("all");
	setContextLines(3);
	diffPrefs.hideWs = false;
	diffPrefs.wordHighlights = true;
});

interface Props {
	mode: "split" | "unified";
	wrap: boolean;
	fileCount: number;
	additions: number;
	deletions: number;
	onModeChange: (mode: "split" | "unified") => void;
	onWrapChange: (wrap: boolean) => void;
	onCopyDiff?: () => void;
	onOpenInEditor?: () => void;
	files?: readonly { path: string; additions: number; deletions: number }[];
	onRevealFile?: (path: string) => void;
	collapsedCount?: number;
	onExpandAll?: () => void;
	onCollapseAll?: () => void;
}

function baseProps(overrides: Partial<Props> = {}): Props {
	return {
		mode: "split",
		wrap: true,
		fileCount: 3,
		additions: 12,
		deletions: 4,
		onModeChange: () => {},
		onWrapChange: () => {},
		...overrides,
	};
}

describe("DiffToolbar segmented mode picker", () => {
	it("presses Split when mode is split and reports changes", async () => {
		const onModeChange = vi.fn();
		render(DiffToolbar, { ...baseProps(), onModeChange });
		await tick();

		const split = screen.getByRole("button", { name: "Split" });
		const unified = screen.getByRole("button", { name: "Unified" });
		expect(split.getAttribute("aria-pressed")).toBe("true");
		expect(unified.getAttribute("aria-pressed")).toBe("false");

		await fireEvent.click(unified);
		expect(onModeChange).toHaveBeenCalledWith("unified");
	});

	it("presses Unified when mode is unified", async () => {
		render(DiffToolbar, { ...baseProps({ mode: "unified" }) });
		await tick();
		expect(
			screen.getByRole("button", { name: "Unified" }).getAttribute("aria-pressed"),
		).toBe("true");
	});
});

describe("DiffToolbar icon toggles", () => {
	it("keeps the Wrap long lines name and pressed state", async () => {
		const onWrapChange = vi.fn();
		render(DiffToolbar, { ...baseProps({ wrap: true, onWrapChange }) });
		await tick();

		const wrap = screen.getByRole("button", { name: "Wrap long lines" });
		expect(wrap.getAttribute("aria-pressed")).toBe("true");
		await fireEvent.click(wrap);
		expect(onWrapChange).toHaveBeenCalledWith(false);
	});

	it("keeps the Ignore whitespace name wired to diffPrefs", async () => {
		render(DiffToolbar, { ...baseProps() });
		await tick();

		const ignore = screen.getByRole("button", { name: "Ignore whitespace" });
		expect(ignore.getAttribute("aria-pressed")).toBe("false");
		await fireEvent.click(ignore);
		await tick();
		expect(diffPrefs.ignoreWs).toBe(true);
		expect(diffPrefs.wsMode).toBe("ignore_all");
		expect(ignore.getAttribute("aria-pressed")).toBe("true");
	});

	it("offers every whitespace mode in the select and stores the choice", async () => {
		render(DiffToolbar, { ...baseProps() });
		await tick();

		const select = screen.getByRole("combobox", { name: "Whitespace mode" }) as HTMLSelectElement;
		const values = [...select.options].map((o) => o.value);
		expect(values).toEqual([
			"all",
			"ignore_all",
			"ignore_at_eol",
			"ignore_space_change",
			"ignore_blank_lines",
		]);
		expect(select.value).toBe("all");

		await fireEvent.change(select, { target: { value: "ignore_at_eol" } });
		await tick();
		expect(diffPrefs.wsMode).toBe("ignore_at_eol");
		expect(diffPrefs.ignoreWs).toBe(true);
		expect(select.value).toBe("ignore_at_eol");
		// The quick toggle reflects any non-all mode as pressed.
		expect(
			screen.getByRole("button", { name: "Ignore whitespace" }).getAttribute("aria-pressed"),
		).toBe("true");
	});

	it("offers context presets 3/5/10/All and stores the choice", async () => {
		render(DiffToolbar, { ...baseProps() });
		await tick();

		const select = screen.getByRole("combobox", { name: "Context lines" }) as HTMLSelectElement;
		expect([...select.options].map((o) => o.value)).toEqual(["3", "5", "10", "1000000"]);
		expect([...select.options].map((o) => o.textContent?.trim())).toEqual([
			"3",
			"5",
			"10",
			"All",
		]);
		expect(select.value).toBe("3");

		await fireEvent.change(select, { target: { value: "5" } });
		await tick();
		expect(diffPrefs.contextLines).toBe(5);

		// All-context preset: unbounded context merges every hunk.
		await fireEvent.change(select, { target: { value: "1000000" } });
		await tick();
		expect(diffPrefs.contextLines).toBe(1_000_000);
	});
});

describe("DiffToolbar overflow menu", () => {
	it("hides copy/open items when no callbacks are given", async () => {
		render(DiffToolbar, { ...baseProps() });
		await tick();

		await fireEvent.click(screen.getByRole("button", { name: "More diff options" }));
		await tick();

		expect(screen.getByRole("menuitemcheckbox", { name: "Hide whitespace changes" })).toBeTruthy();
		expect(screen.getByRole("menuitemcheckbox", { name: "Word highlights" })).toBeTruthy();
		expect(screen.queryByText("Copy diff")).toBeNull();
		expect(screen.queryByText("Open in editor")).toBeNull();
	});

	it("offers copy diff and open in editor when callbacks exist", async () => {
		const onCopyDiff = vi.fn();
		const onOpenInEditor = vi.fn();
		render(DiffToolbar, { ...baseProps({ onCopyDiff, onOpenInEditor }) });
		await tick();

		await fireEvent.click(screen.getByRole("button", { name: "More diff options" }));
		await tick();

		await fireEvent.click(screen.getByText("Copy diff"));
		await tick();
		expect(onCopyDiff).toHaveBeenCalledOnce();
	});

	it("flips the hide-whitespace checkbox through diffPrefs", async () => {
		render(DiffToolbar, { ...baseProps({ onCopyDiff: () => {} }) });
		await tick();

		await fireEvent.click(screen.getByRole("button", { name: "More diff options" }));
		await tick();
		await fireEvent.click(screen.getByRole("menuitemcheckbox", { name: "Hide whitespace changes" }));
		await tick();
		expect(diffPrefs.hideWs).toBe(true);
	});
});

describe("DiffToolbar expand/collapse all (task 1.11)", () => {
	it("reports callbacks and pressed state from collapsedCount", async () => {
		const onExpandAll = vi.fn();
		const onCollapseAll = vi.fn();
		const view = render(DiffToolbar, {
			...baseProps({
				fileCount: 3,
				collapsedCount: 1,
				onExpandAll,
				onCollapseAll,
			}),
		});
		await tick();

		const expand = screen.getByRole("button", { name: "Expand all files" });
		const collapse = screen.getByRole("button", { name: "Collapse all files" });
		// Mixed state: neither reads pressed.
		expect(expand.getAttribute("aria-pressed")).toBe("false");
		expect(collapse.getAttribute("aria-pressed")).toBe("false");

		await fireEvent.click(expand);
		expect(onExpandAll).toHaveBeenCalledOnce();
		await fireEvent.click(collapse);
		expect(onCollapseAll).toHaveBeenCalledOnce();

		await view.rerender(
			baseProps({ fileCount: 3, collapsedCount: 0, onExpandAll, onCollapseAll }),
		);
		await tick();
		expect(
			screen.getByRole("button", { name: "Expand all files" }).getAttribute("aria-pressed"),
		).toBe("true");

		await view.rerender(
			baseProps({ fileCount: 3, collapsedCount: 3, onExpandAll, onCollapseAll }),
		);
		await tick();
		expect(
			screen.getByRole("button", { name: "Collapse all files" }).getAttribute("aria-pressed"),
		).toBe("true");
	});

	it("hides the buttons without callbacks", async () => {
		render(DiffToolbar, { ...baseProps() });
		await tick();
		expect(screen.queryByRole("button", { name: "Expand all files" })).toBeNull();
		expect(screen.queryByRole("button", { name: "Collapse all files" })).toBeNull();
	});
});

describe("DiffToolbar file picker (task 1.11)", () => {
	it("lists rendered files with +/- totals and jumps on select", async () => {
		const onRevealFile = vi.fn();
		render(DiffToolbar, {
			...baseProps({
				fileCount: 2,
				files: [
					{ path: "src/a.txt", additions: 2, deletions: 1 },
					{ path: "src/b.txt", additions: 3, deletions: 4 },
				],
				onRevealFile,
			}),
		});
		await tick();

		await fireEvent.click(screen.getByRole("button", { name: "Jump to file" }));
		await vi.waitFor(() => {
			expect(screen.getByRole("option", { name: /src\/a\.txt/ })).toBeTruthy();
		});
		expect(screen.getByRole("option", { name: /src\/b\.txt/ })).toBeTruthy();
		expect(screen.getByText("+3")).toBeTruthy();
		// Few files: no filter input.
		expect(screen.queryByLabelText("Filter files")).toBeNull();

		await fireEvent.click(screen.getByRole("option", { name: /src\/b\.txt/ }));
		await tick();
		expect(onRevealFile).toHaveBeenCalledWith("src/b.txt");
	});

	it("filters by substring once there are more than 20 files", async () => {
		const files = Array.from({ length: 25 }, (_, i) => ({
			path: `src/file-${String(i).padStart(2, "0")}.txt`,
			additions: 1,
			deletions: 0,
		}));
		files[7] = { path: "src/needle.txt", additions: 5, deletions: 2 };
		render(DiffToolbar, {
			...baseProps({ fileCount: files.length, files, onRevealFile: () => {} }),
		});
		await tick();

		await fireEvent.click(screen.getByRole("button", { name: "Jump to file" }));
		await vi.waitFor(() => {
			expect(screen.getByLabelText("Filter files")).toBeTruthy();
		});
		const input = screen.getByLabelText("Filter files");
		await fireEvent.input(input, { target: { value: "needle" } });
		await tick();

		expect(screen.getByRole("option", { name: /needle\.txt/ })).toBeTruthy();
		expect(screen.queryByRole("option", { name: /file-00\.txt/ })).toBeNull();
	});

	it("hides the picker without a file list or reveal callback", async () => {
		render(DiffToolbar, {
			...baseProps({ files: [{ path: "src/a.txt", additions: 1, deletions: 0 }] }),
		});
		await tick();
		expect(screen.queryByRole("button", { name: "Jump to file" })).toBeNull();
	});
});

describe("DiffToolbar stats cluster", () => {
	it("renders the file/add/delete counts", async () => {
		render(DiffToolbar, { ...baseProps() });
		await tick();

		expect(screen.getByText("3 files")).toBeTruthy();
		expect(screen.getByText("+12")).toBeTruthy();
		expect(screen.getByText("−4")).toBeTruthy();
	});
});
