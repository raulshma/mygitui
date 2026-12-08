import { describe, expect, it } from "vitest";
import { isMarkdownPath } from "./markdownPath";
import { buildMarkdownDiff, extractBlocks } from "./markdownDiffModel";

describe("isMarkdownPath", () => {
  it("recognizes .md, .mdx, .markdown case-insensitively", () => {
    expect(isMarkdownPath("README.md")).toBe(true);
    expect(isMarkdownPath("docs/guide.MDX")).toBe(true);
    expect(isMarkdownPath("notes.markdown")).toBe(true);
    expect(isMarkdownPath("src/App.svelte")).toBe(false);
    expect(isMarkdownPath("md/file.ts")).toBe(false);
  });
});

describe("extractBlocks", () => {
  it("splits top-level markdown blocks cleanly", () => {
    const src = [
      "# Title",
      "",
      "First paragraph with **bold**.",
      "",
      "- item 1",
      "- item 2",
      "",
      "```ts",
      "const x = 1;",
      "```",
    ].join("\n");

    const blocks = extractBlocks(src);
    expect(blocks.map((b) => b.kind)).toEqual([
      "heading",
      "paragraph",
      "list",
      "fence",
    ]);
  });
});

describe("buildMarkdownDiff", () => {
  it("produces inline word diff for modified paragraphs in unified and paired left/right in split", () => {
    const oldMd = "# Hello\n\nThis is the old sentence here.\n";
    const newMd = "# Hello\n\nThis is the new sentence here.\n";

    const diff = buildMarkdownDiff(oldMd, newMd);
    expect(diff.hasChanges).toBe(true);
    expect(diff.stats).toEqual({ added: 0, deleted: 0, modified: 1 });

    expect(diff.unified).toHaveLength(2);
    expect(diff.unified[0]).toMatchObject({ kind: "block", status: "equal" });
    expect(diff.unified[1]).toMatchObject({ kind: "block", status: "modified" });
    if (diff.unified[1].kind === "block") {
      expect(diff.unified[1].html).toContain('<del class="md-diff-del">old</del>');
      expect(diff.unified[1].html).toContain('<ins class="md-diff-ins">new</ins>');
    }

    expect(diff.split).toHaveLength(2);
    expect(diff.split[1]).toMatchObject({ kind: "pair", status: "modified" });
    if (diff.split[1].kind === "pair") {
      expect(diff.split[1].leftHtml).toContain("old");
      expect(diff.split[1].rightHtml).toContain("new");
    }
  });

  it("handles added and deleted documents", () => {
    const added = buildMarkdownDiff("", "# New Doc\n\nBody text.\n");
    expect(added.hasChanges).toBe(true);
    expect(added.stats.added).toBe(2);
    expect(added.unified.every((i) => i.kind === "block" && i.status === "added")).toBe(true);
    expect(added.split.every((i) => i.kind === "pair" && i.leftHtml === null)).toBe(true);

    const deleted = buildMarkdownDiff("# Old Doc\n\nBody text.\n", "");
    expect(deleted.hasChanges).toBe(true);
    expect(deleted.stats.deleted).toBe(2);
    expect(deleted.unified.every((i) => i.kind === "block" && i.status === "deleted")).toBe(true);
    expect(deleted.split.every((i) => i.kind === "pair" && i.rightHtml === null)).toBe(true);
  });

  it("stacks modified code fences in unified mode and pairs them in split mode", () => {
    const oldMd = "```ts\nconst a = 1;\n```\n";
    const newMd = "```ts\nconst a = 2;\n```\n";
    const diff = buildMarkdownDiff(oldMd, newMd);

    expect(diff.fences).toHaveLength(2);
    expect(diff.unified.map((i) => (i.kind === "block" ? i.status : "collapsed"))).toEqual([
      "deleted",
      "added",
    ]);
    expect(diff.split).toHaveLength(1);
    expect(diff.split[0]).toMatchObject({ kind: "pair", status: "modified" });
  });

  it("diffs simple list items inline", () => {
    const oldMd = "- keep item\n- old item value\n- removed item\n";
    const newMd = "- keep item\n- new item value\n- added item\n";
    const diff = buildMarkdownDiff(oldMd, newMd);

    expect(diff.stats.modified).toBe(1);
    const mod = diff.unified[0];
    expect(mod.kind).toBe("block");
    if (mod.kind === "block") {
      expect(mod.html).toContain('<del class="md-diff-del">old</del>');
      expect(mod.html).toContain('<ins class="md-diff-ins">new</ins>');
    }
  });

  it("collapses long unchanged runs around changes", () => {
    const unchanged = Array.from({ length: 12 }, (_, i) => `Paragraph ${i + 1}.`).join("\n\n");
    const oldMd = `# Top\n\n${unchanged}\n\nOld tail.`;
    const newMd = `# Top\n\n${unchanged}\n\nNew tail.`;
    const diff = buildMarkdownDiff(oldMd, newMd);

    const collapsed = diff.unified.find((i) => i.kind === "collapsed");
    expect(collapsed).toBeDefined();
    if (collapsed && collapsed.kind === "collapsed") {
      expect(collapsed.count).toBeGreaterThanOrEqual(5);
      expect(collapsed.html).toContain("Paragraph");
    }
  });

  it("sanitizes XSS payloads in markdown content", () => {
    const diff = buildMarkdownDiff(
      "",
      '<script>alert(1)</script>\n\n<a href="javascript:alert(1)">x</a>\n\n<img src="x" onerror="alert(1)">\n',
    );
    const html = diff.unified.map((i) => i.html).join("");
    expect(html).not.toContain("<script");
    expect(html).not.toContain("javascript:");
    expect(html).not.toContain("onerror");
  });
});
