/**
 * Side-relative Markdown image resolution (ADR 0020): pure path math
 * against the Markdown file's directory + the DOM rewrite pass.
 */

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { resolveMarkdownImagePath, rewriteMarkdownImages } from "./markdownImages";

describe("resolveMarkdownImagePath", () => {
  it("resolves same-directory and subdirectory images", () => {
    expect(resolveMarkdownImagePath("docs/guide.md", "pic.png")).toBe("docs/pic.png");
    expect(resolveMarkdownImagePath("docs/guide.md", "img/pic.png")).toBe("docs/img/pic.png");
    expect(resolveMarkdownImagePath("README.md", "pic.png")).toBe("pic.png");
  });

  it("normalizes dot segments and parent walks inside the root", () => {
    expect(resolveMarkdownImagePath("docs/a/b.md", "../pic.png")).toBe("docs/pic.png");
    expect(resolveMarkdownImagePath("docs/guide.md", "./img/./pic.png")).toBe("docs/img/pic.png");
    expect(resolveMarkdownImagePath("docs/guide.md", "/assets/pic.png")).toBe("assets/pic.png");
  });

  it("refuses paths escaping the repo root", () => {
    expect(resolveMarkdownImagePath("guide.md", "../secret.png")).toBeNull();
    expect(resolveMarkdownImagePath("docs/guide.md", "../../secret.png")).toBeNull();
  });

  it("leaves non-relative sources alone", () => {
    for (const src of [
      "https://example.com/pic.png",
      "http://example.com/pic.png",
      "//cdn.example.com/pic.png",
      "data:image/png;base64,AAAA",
      "blob:https://x/y",
      "#fragment",
      "mailto:a@b.c",
      "",
    ]) {
      expect(resolveMarkdownImagePath("docs/guide.md", src), src).toBeNull();
    }
  });

  it("strips query/fragment suffixes and decodes escapes", () => {
    expect(resolveMarkdownImagePath("docs/guide.md", "pic.png?v=2#top")).toBe("docs/pic.png");
    expect(resolveMarkdownImagePath("docs/guide.md", "my%20pic.png")).toBe("docs/my pic.png");
  });
});

describe("rewriteMarkdownImages", () => {
  let created: string[];
  let revoked: string[];

  beforeEach(() => {
    created = [];
    revoked = [];
    const url = URL as unknown as {
      createObjectURL: unknown;
      revokeObjectURL: unknown;
    };
    url.createObjectURL = vi.fn(() => {
      const u = `blob:fake-${created.length}`;
      created.push(u);
      return u;
    });
    url.revokeObjectURL = vi.fn((u: string) => {
      revoked.push(u);
    });
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("swaps resolvable images for blob URLs and revokes them on cleanup", async () => {
    const root = document.createElement("div");
    root.innerHTML = `<img src="pic.png" alt="p"><img src="https://x/y.png" alt="remote">`;
    const load = vi.fn().mockResolvedValue(Uint8Array.from([1, 2, 3]));

    const cleanup = await rewriteMarkdownImages(root, "docs/guide.md", load);

    expect(load).toHaveBeenCalledWith("docs/pic.png");
    const imgs = root.querySelectorAll("img");
    expect(imgs[0]?.getAttribute("src")).toMatch(/^blob:fake-/);
    expect(imgs[1]?.getAttribute("src")).toBe("https://x/y.png");

    cleanup();
    expect(revoked).toEqual(created);
    expect(revoked).toHaveLength(1);
  });

  it("leaves images whose load fails or returns nothing untouched", async () => {
    const root = document.createElement("div");
    root.innerHTML = `<img src="gone.png" alt="g">`;
    const cleanup = await rewriteMarkdownImages(root, "docs/guide.md", () =>
      Promise.resolve(null),
    );
    expect(root.querySelector("img")?.getAttribute("src")).toBe("gone.png");
    cleanup();
    expect(revoked).toEqual([]);
  });
});
