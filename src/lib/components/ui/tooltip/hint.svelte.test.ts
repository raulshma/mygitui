/**
 * Hint defensive label handling: dynamic labels backed by nullable reactive
 * state (e.g. `tabStore.restoreRoot` clearing to `null` while a surface is
 * still tearing down) must never throw `Cannot read properties of null
 * (reading 'trim')` on mount, reactive update, hover, or focus.
 */
import { cleanup, fireEvent, render } from "@testing-library/svelte";
import { createRawSnippet, tick } from "svelte";
import { afterEach, describe, expect, it } from "vitest";
import Hint from "./hint.svelte";

function triggerSnippet(text = "") {
  return createRawSnippet<[{ props: Record<string, unknown> }]>((getArg) => ({
    render: () => `<button type="button">${text}</button>`,
    setup: (el) => {
      const apply = () => {
        const { props } = getArg();
        for (const [k, v] of Object.entries(props)) {
          if (k.startsWith("on") && typeof v === "function") {
            (el as unknown as Record<string, unknown>)[k] = v;
          }
        }
      };
      apply();
    },
  }));
}

afterEach(() => {
  cleanup();
});

describe("Hint null/empty label safety", () => {
  it("handles null and undefined labels without throwing on hover or focus", async () => {
    const { container } = render(Hint, {
      label: null,
      child: triggerSnippet("×"),
    });
    await tick();
    const btn = container.querySelector("button")!;
    expect(btn.getAttribute("aria-label")).toBeNull();
    expect(() => fireEvent.pointerMove(btn)).not.toThrow();
    expect(() => fireEvent.focus(btn)).not.toThrow();
  });

  it("clears injected aria-label and stays safe when label transitions from string to null", async () => {
    const { container, rerender } = render(Hint, {
      label: "/tmp/repo",
      child: triggerSnippet("×"),
    });
    await tick();
    const btn = container.querySelector("button")!;
    expect(btn.getAttribute("aria-label")).toBe("/tmp/repo");

    await rerender({
      label: null,
      child: triggerSnippet("×"),
    });
    await tick();

    expect(btn.getAttribute("aria-label")).toBeNull();
    expect(() => fireEvent.pointerMove(btn)).not.toThrow();
    expect(() => fireEvent.focus(btn)).not.toThrow();
  });
});
