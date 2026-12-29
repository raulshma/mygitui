/**
 * Component tests for DiffViewer's keyboard line staging + multi-hunk
 * stage (tasks 1.10/1.11):
 *   - roving tabindex: exactly ONE gutter Tab stop (the active line's),
 *   - Arrow/j/k move the active line across hunks (focus follows),
 *   - Shift+Arrow extends the line selection (same controller as
 *     shift-click),
 *   - Space/'s' stage the selection or the whole hunk through the SAME
 *     stage() IPC as the buttons — fingerprint + renderPrefs asserted,
 *     Space on a hunk header targets THAT hunk,
 *   - keys stay inert while the find bar is open and on real buttons,
 *   - "Stage all hunks" sends every hunk target in ONE stage call.
 */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render } from "@testing-library/svelte";
import { tick } from "svelte";
import type { Transport } from "$lib/ipc/client";
import { resetTransport, setTransport } from "$lib/ipc/client";
import { emitUiEvent } from "$lib/palette/events";
import type { DiffHunk, DiffLine, FileDiff } from "$lib/ipc/types";
import { hunkFingerprint } from "$lib/components/diff/hunkFingerprint";
import DiffViewer from "$lib/components/diff/DiffViewer.svelte";

// svelte must resolve to its CLIENT build under vitest (see
// DiffViewer.selection.test.ts).
vi.mock("svelte", async () => {
  const client = await import(
    // @ts-expect-error runtime-only redirect into svelte's client build (no d.ts).
    "../../../../node_modules/svelte/src/index-client.js"
  );
  return { ...client, tick: client.tick };
});

// Keep the (lazy) Shiki pipeline out of the test entirely.
vi.mock("$lib/diff/highlight", () => ({
  cachedTokens: () => null,
  fileShebangLanguage: () => null,
  requestTokens: () => {},
  onTokensLanded: () => () => {},
  syntaxVersion: () => 0,
  setScheme: () => {},
}));

// ---------------------------------------------------------------------------
// Fixtures: file with TWO hunks. Hunk 0 is the selection suite's pinned
// fingerprint vector; hunk 1 follows after it. Unified rows:
//   0 file-header | 1 hunk-header | 2 ctx | 3 - | 4 + | 5 + | 6 ctx
//   7 hunk-header | 8 ctx | 9 + | 10 ctx
// ---------------------------------------------------------------------------

function line(
  origin: DiffLine["origin"],
  text: string,
  oldNo: number | null,
  newNo: number | null,
): DiffLine {
  return { old_no: oldNo, new_no: newNo, origin, text, highlights: [] };
}

function hunk0(): DiffHunk {
  return {
    old_start: 1,
    new_start: 1,
    lines: [
      line(" ", "keep", 1, 1),
      line("-", "old", 2, null),
      line("+", "new", null, 2),
      line("+", "new2", null, 3),
      line(" ", "tail", 4, 4),
    ],
  };
}

function hunk1(): DiffHunk {
  return {
    old_start: 10,
    new_start: 10,
    lines: [
      line(" ", "h1keep", 10, 10),
      line("+", "h1new", null, 11),
      line(" ", "h1tail", 11, 12),
    ],
  };
}

function fixture(): FileDiff[] {
  return [
    {
      path: "src/a.txt",
      old_path: null,
      binary: false,
      is_image: false,
      additions: 3,
      deletions: 1,
      hunks: [hunk0(), hunk1()],
    },
  ];
}

/** Pinned hunkFingerprint vector for hunk0 (hunkFingerprint.test.ts). */
const HUNK0_FINGERPRINT = "e601e3266c754f02";

function recordingTransport(): Transport {
  return () => Promise.resolve();
}

class ResizeObserverStub implements ResizeObserver {
  static instances: ResizeObserverStub[] = [];
  constructor(readonly callback: ResizeObserverCallback) {
    ResizeObserverStub.instances.push(this);
  }
  observe(): void {}
  unobserve(): void {}
  disconnect(): void {}
  fire(): void {
    this.callback([], this);
  }
}

interface ViewerProps {
  files: FileDiff[];
  repoId?: string;
  hunkStaging?: "stage" | "unstage";
  hunkDiscard?: boolean;
  mode?: "unified" | "split";
  onMutated?: () => void;
}

function mountViewer(props: Partial<ViewerProps> = {}) {
  const all: ViewerProps = {
    files: fixture(),
    repoId: "r1",
    hunkStaging: "stage",
    hunkDiscard: true,
    mode: "unified",
    ...props,
  };
  return render(DiffViewer, { props: all });
}

function viewport(container: HTMLElement): HTMLElement {
  const el = container.querySelector<HTMLElement>(".viewport");
  if (!el) throw new Error("no viewport");
  return el;
}

/** The ONE roving gutter Tab stop. */
function activeGutter(container: HTMLElement): HTMLButtonElement {
  const el = container.querySelector<HTMLButtonElement>('button.no[tabindex="0"]');
  if (!el) throw new Error("no active gutter");
  return el;
}

function activeRowIndex(container: HTMLElement): number {
  const row = activeGutter(container).closest("[data-row-index]");
  return Number(row?.getAttribute("data-row-index"));
}

async function press(container: HTMLElement, key: string, extra: object = {}): Promise<void> {
  fireEvent.keyDown(viewport(container), { key, ...extra });
  await tick();
}

function stageRequests(transport: ReturnType<typeof vi.fn>): Record<string, unknown>[] {
  return transport.mock.calls
    .filter((c) => c[0] === "stage")
    .map((c) => (c[1] as { request: Record<string, unknown> }).request);
}

beforeEach(() => {
  ResizeObserverStub.instances = [];
  vi.stubGlobal("ResizeObserver", ResizeObserverStub);
  if (typeof Element.prototype.scrollTo !== "function") {
    Element.prototype.scrollTo = () => {};
  }
  resetTransport();
});

afterEach(() => {
  resetTransport();
  cleanup();
  vi.unstubAllGlobals();
});

// ---------------------------------------------------------------------------

describe("DiffViewer keyboard active line (task 1.10)", () => {
  it("exposes exactly one gutter Tab stop, on the first line row", async () => {
    const { container } = mountViewer();
    await tick();
    expect(container.querySelectorAll('button.no[tabindex="0"]')).toHaveLength(1);
    expect(activeRowIndex(container)).toBe(2);
    // The designated stop is the NEW-side gutter.
    expect(activeGutter(container).getAttribute("data-gutter-side")).toBe("new");
  });

  it("ArrowDown/ArrowUp move the active line and focus follows", async () => {
    const { container } = mountViewer();
    await tick();

    await press(container, "ArrowDown");
    expect(activeRowIndex(container)).toBe(3);
    await vi.waitFor(() => {
      expect(document.activeElement).toBe(activeGutter(container));
    });

    await press(container, "ArrowDown");
    expect(activeRowIndex(container)).toBe(4);

    await press(container, "ArrowUp");
    expect(activeRowIndex(container)).toBe(3);
  });

  it("j/k move like the arrows", async () => {
    const { container } = mountViewer();
    await press(container, "j");
    expect(activeRowIndex(container)).toBe(3);
    await press(container, "k");
    expect(activeRowIndex(container)).toBe(2);
  });

  it("movement crosses into the second hunk", async () => {
    const { container } = mountViewer();
    // 2 -> 3 -> 4 -> 5 -> 6 -> 8 (skipping the hunk header at 7)
    for (let i = 0; i < 5; i++) await press(container, "ArrowDown");
    expect(activeRowIndex(container)).toBe(8);
  });

  it("clamps at the ends", async () => {
    const { container } = mountViewer();
    await press(container, "k");
    expect(activeRowIndex(container)).toBe(2);
  });

  it("a gutter click makes that line the active one", async () => {
    const { container } = mountViewer();
    const gutters = [...container.querySelectorAll<HTMLButtonElement>("button.no")];
    const target = gutters.find((b) => b.textContent === "2");
    if (!target) throw new Error("no gutter 2");
    fireEvent.click(target);
    await tick();
    expect(activeRowIndex(container)).toBe(3);
  });

  it("Shift+Arrow extends the line selection from the active line", async () => {
    const { container } = mountViewer();
    await press(container, "ArrowDown", { shiftKey: true }); // begin at new 1, extend to new 2
    expect(container.querySelector(".sel-count")?.textContent).toContain("2 selected");
    await press(container, "ArrowDown", { shiftKey: true }); // '+' new 2 — same span end
    await press(container, "ArrowDown", { shiftKey: true }); // '+' new 3
    expect(container.querySelector(".sel-count")?.textContent).toContain("3 selected");
    expect(activeRowIndex(container)).toBe(5);
  });

  it("moves the active highlight across mounted hits when stepping through search", async () => {
    const { container } = mountViewer();
    await tick();
    emitUiEvent("diff-find");
    await tick();
    const input = container.querySelector<HTMLInputElement>(".findbar input")!;
    await fireEvent.input(input, { target: { value: "new" } });
    const active = () => container.querySelectorAll('.hl[class*="diff-find-active-bg"]');
    expect(active()).toHaveLength(1);
    expect(active()[0].closest("[data-row-index]")?.getAttribute("data-row-index")).toBe("4");
    await fireEvent.keyDown(input, { key: "Enter" });
    expect(active()).toHaveLength(1);
    expect(active()[0].closest("[data-row-index]")?.getAttribute("data-row-index")).toBe("5");
  });

  it("keys are inert while the find bar is open", async () => {
    const { container } = mountViewer();
    await tick();
    emitUiEvent("diff-find");
    await tick();
    expect(container.querySelector(".findbar")).toBeTruthy();
    await press(container, "ArrowDown");
    expect(activeRowIndex(container)).toBe(2);
  });
});

describe("DiffViewer keyboard staging (task 1.10)", () => {
  it("Space stages the whole active hunk with fingerprint + renderPrefs", async () => {
    const transport = vi.fn(recordingTransport());
    setTransport(transport);
    const { container } = mountViewer();
    await press(container, " ");
    expect(stageRequests(transport)).toEqual([
      expect.objectContaining({
        targets: [
          { hunk: { path: "src/a.txt", hunk: 0, fingerprint: HUNK0_FINGERPRINT } },
        ],
        unstage: false,
        whitespace: "all",
        context_lines: 3,
      }),
    ]);
  });

  it("Space after crossing hunks stages the SECOND hunk", async () => {
    const transport = vi.fn(recordingTransport());
    setTransport(transport);
    const { container } = mountViewer();
    for (let i = 0; i < 5; i++) await press(container, "ArrowDown");
    await press(container, " ");
    const requests = stageRequests(transport);
    expect(requests).toHaveLength(1);
    const target = (requests[0].targets as [{ hunk: { hunk: number; fingerprint: string } }])[0];
    expect(target.hunk.hunk).toBe(1);
    expect(target.hunk.fingerprint).toBe(hunkFingerprint(hunk1()));
  });

  it("Space stages the selection when one covers the active hunk", async () => {
    const transport = vi.fn(recordingTransport());
    setTransport(transport);
    const { container } = mountViewer();
    await press(container, "ArrowDown", { shiftKey: true });
    await press(container, "ArrowDown", { shiftKey: true });
    await press(container, "ArrowDown", { shiftKey: true }); // selection new 1..3
    await press(container, " ");
    expect(stageRequests(transport)).toEqual([
      expect.objectContaining({
        targets: [
          {
            lines: {
              path: "src/a.txt",
              hunk: 0,
              ranges: [{ start: 1, end: 3 }],
              fingerprint: HUNK0_FINGERPRINT,
            },
          },
        ],
        unstage: false,
        whitespace: "all",
        context_lines: 3,
      }),
    ]);
  });

  it("'s' is a stage alias", async () => {
    const transport = vi.fn(recordingTransport());
    setTransport(transport);
    const { container } = mountViewer();
    await press(container, "s");
    expect(stageRequests(transport)).toHaveLength(1);
  });

  it("Space on a hunk header stages THAT hunk, not the active line's", async () => {
    const transport = vi.fn(recordingTransport());
    setTransport(transport);
    const { container } = mountViewer();
    for (let i = 0; i < 5; i++) await press(container, "ArrowDown"); // active in hunk 1
    const header = container.querySelectorAll(".hunk-header")[0];
    if (!header) throw new Error("no hunk header");
    fireEvent.keyDown(header, { key: " " });
    await tick();
    const requests = stageRequests(transport);
    expect(requests).toHaveLength(1);
    const target = (requests[0].targets as [{ hunk: { hunk: number } }])[0];
    expect(target.hunk.hunk).toBe(0);
  });

  it("Space on a real button keeps native behavior (no double stage)", async () => {
    const transport = vi.fn(recordingTransport());
    setTransport(transport);
    const { container } = mountViewer();
    // The hunk header's own Stage button: our handler must not intercept.
    const stageBtn = [...container.querySelectorAll("button")].find(
      (b) => b.textContent === "Stage hunk",
    );
    if (!stageBtn) throw new Error("no Stage hunk button");
    fireEvent.keyDown(stageBtn, { key: " " });
    await tick();
    expect(stageRequests(transport)).toHaveLength(0);
    expect(container).toBeTruthy();
  });

  it("advertises the shortcut on the hunk stage buttons", async () => {
    const { container } = mountViewer();
    await tick();
    const stageBtn = [...container.querySelectorAll("button")].find(
      (b) => b.textContent === "Stage hunk",
    );
    expect(stageBtn?.getAttribute("aria-keyshortcuts")).toBe("S");
  });
});

describe("DiffViewer stage-all-hunks (task 1.10 multi-hunk)", () => {
  it("sends every hunk target in ONE stage call", async () => {
    const transport = vi.fn(recordingTransport());
    setTransport(transport);
    const onMutated = vi.fn();
    const { getByRole } = mountViewer({ onMutated });

    fireEvent.click(getByRole("button", { name: /Stage all hunks in src\/a\.txt/ }));
    await vi.waitFor(() => {
      expect(stageRequests(transport)).toEqual([
        expect.objectContaining({
          targets: [
            { hunk: { path: "src/a.txt", hunk: 0, fingerprint: HUNK0_FINGERPRINT } },
            {
              hunk: {
                path: "src/a.txt",
                hunk: 1,
                fingerprint: hunkFingerprint(hunk1()),
              },
            },
          ],
          unstage: false,
          whitespace: "all",
          context_lines: 3,
        }),
      ]);
    });
    await vi.waitFor(() => {
      expect(onMutated).toHaveBeenCalled();
    });
  });

  it("unstage mode relabels and sends unstage: true for all hunks", async () => {
    const transport = vi.fn(recordingTransport());
    setTransport(transport);
    const { getByRole, queryByRole } = mountViewer({ hunkStaging: "unstage" });
    expect(queryByRole("button", { name: /Stage all hunks/ })).toBeNull();
    fireEvent.click(getByRole("button", { name: /Unstage all hunks in src\/a\.txt/ }));
    await vi.waitFor(() => {
      const requests = stageRequests(transport);
      expect(requests).toHaveLength(1);
      expect(requests[0].unstage).toBe(true);
      expect(requests[0].targets).toHaveLength(2);
    });
  });

  it("toolbar Collapse/Expand all flips every file section", async () => {
    const { container, getByRole } = mountViewer();
    await tick();
    expect(container.querySelectorAll(".row.line").length).toBeGreaterThan(0);

    fireEvent.click(getByRole("button", { name: "Collapse all files" }));
    await tick();
    expect(container.querySelectorAll(".row.line")).toHaveLength(0);
    expect(container.querySelectorAll(".row.file-header")).toHaveLength(1);

    fireEvent.click(getByRole("button", { name: "Expand all files" }));
    await tick();
    expect(container.querySelectorAll(".row.line").length).toBeGreaterThan(0);
  });

  it("is hidden in read-only viewers", async () => {
    const { queryByRole } = render(DiffViewer, {
      props: { files: fixture(), mode: "unified" },
    });
    await tick();
    expect(queryByRole("button", { name: /Stage all hunks/ })).toBeNull();
  });
});
