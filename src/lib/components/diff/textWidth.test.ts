import { describe, expect, it } from "vitest";
import { visualColumns } from "./textWidth";

describe("visualColumns", () => {
  it("counts ASCII characters and empty strings", () => {
    expect(visualColumns("")).toBe(0);
    expect(visualColumns("hello")).toBe(5);
    expect(visualColumns("const x = 42;")).toBe(13);
  });

  it("expands tabs to 8-column stops by default and respects custom tabSize", () => {
    expect(visualColumns("\t")).toBe(8);
    expect(visualColumns("a\tb")).toBe(9);
    expect(visualColumns("12345678\t")).toBe(16);
    expect(visualColumns("\t\t")).toBe(16);
    expect(visualColumns("a\tb", 4)).toBe(5);
    expect(visualColumns("abcd\te", 4)).toBe(9);
  });

  it("counts surrogate pairs as a single code point", () => {
    // 😀 is U+1F600 (2 UTF-16 code units, 1 code point)
    expect("😀".length).toBe(2);
    expect(visualColumns("😀")).toBe(1);
    expect(visualColumns("a😀b🚀c")).toBe(5);
    expect(visualColumns("😀\tx")).toBe(9);
  });

  it("handles CJK / wide BMP characters and lone surrogates consistently", () => {
    expect(visualColumns("日本語")).toBe(3);
    expect(visualColumns("日本\t語")).toBe(9);
    // Lone high surrogate at end of string
    expect(visualColumns("a\uD800")).toBe(2);
  });
});
