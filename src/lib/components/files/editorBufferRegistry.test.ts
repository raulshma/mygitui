import { afterEach, describe, expect, it } from "vitest";
import {
  clearEditorBuffersForTests,
  deleteEditorBuffer,
  editorBufferKey,
  getEditorBuffer,
  setEditorBuffer,
} from "./editorBufferRegistry";

afterEach(() => clearEditorBuffersForTests());

describe("editorBufferRegistry", () => {
  it("canonicalizes separators so Windows and POSIX spellings collide", () => {
    const a = editorBufferKey("local", "C:\\Users\\u\\repo\\f.txt");
    const b = editorBufferKey("local", "C:/Users/u/repo/f.txt");
    expect(a).toBe(b);
    setEditorBuffer(a, { doc: "hi", dirty: true, scrollTop: 4, mtimeMs: 42 });
    expect(getEditorBuffer(b)?.doc).toBe("hi");
    expect(getEditorBuffer(b)?.mtimeMs).toBe(42);
  });

  it("keys differ per machine and path; snapshots are copies", () => {
    const k1 = editorBufferKey("host:h1", "/srv/f.txt");
    const k2 = editorBufferKey("host:h2", "/srv/f.txt");
    setEditorBuffer(k1, { doc: "one", dirty: true, scrollTop: 0, mtimeMs: 1 });
    expect(getEditorBuffer(k2)).toBeUndefined();
    const snap = getEditorBuffer(k1)!;
    snap.doc = "mutated";
    expect(getEditorBuffer(k1)?.doc).toBe("one");
    deleteEditorBuffer(k1);
    expect(getEditorBuffer(k1)).toBeUndefined();
  });
});
