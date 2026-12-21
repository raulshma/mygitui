/**
 * SidePreview renderer selection (ADR 0020): an SVG side renders through
 * a blob-URL `<img>` (source toggle alongside), and a text side between
 * the old 512 KiB markdown-diff cap and the editor limit still renders
 * as text — the editor limit is the only text-size gate here.
 */

import { cleanup, render, screen, waitFor } from "@testing-library/svelte";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import SidePreview from "$lib/components/preview/SidePreview.svelte";
import type { PreviewSource } from "$lib/preview/sources";

const createObjectURL = vi.fn(() => "blob:svg-under-test");
const revokeObjectURL = vi.fn();

beforeAll(() => {
  URL.createObjectURL = createObjectURL;
  URL.revokeObjectURL = revokeObjectURL;
});

afterEach(() => {
  cleanup();
});

function sourceWith(bytes: Uint8Array): PreviewSource {
  return {
    info: vi.fn(),
    read: vi.fn().mockResolvedValue(bytes),
    range: vi.fn().mockResolvedValue(bytes.subarray(0, 0)),
  };
}

describe("SidePreview", () => {
  it("renders an SVG side as a blob-URL image", async () => {
    const svg = new TextEncoder().encode('<svg xmlns="http://www.w3.org/2000/svg"><rect/></svg>');
    const { container } = render(SidePreview, {
      props: {
        source: sourceWith(svg),
        path: "icon.svg",
        info: { kind: "svg", mime: "image/svg+xml", size: svg.length, linkTarget: "" },
      },
    });
    await waitFor(() => {
      expect(container.querySelector("img")).toBeTruthy();
    });
    const img = container.querySelector("img");
    expect(img?.getAttribute("src")).toBe("blob:svg-under-test");
    expect(createObjectURL).toHaveBeenCalled();
  });

  it("renders text above the markdown-diff cap as text, not the fallback", async () => {
    const body = "x".repeat(600 * 1024);
    const bytes = new TextEncoder().encode(body);
    const { container } = render(SidePreview, {
      props: {
        source: sourceWith(bytes),
        path: "big.log",
        info: { kind: "text", mime: "text/plain", size: bytes.length, linkTarget: "" },
      },
    });
    await waitFor(() => {
      expect(screen.getByLabelText("Text of big.log")).toBeTruthy();
    });
    expect(container.textContent).not.toContain("editor limit");
  });
});
