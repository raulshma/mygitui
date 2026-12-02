/**
 * Tests for async Shiki diff syntax highlighting (`src/lib/diff/highlight.ts`).
 *
 * Verifies extension lookup + memoization, insertion-order eviction without
 * array copies, and real `shiki/core` + Oniguruma WASM tokenization across
 * light/dark themes and multiple languages.
 */
import { describe, expect, it, vi } from "vitest";

import {
  cachedTokens,
  evictOldest,
  languageFor,
  onTokensLanded,
  requestTokens,
  setScheme,
  syntaxVersion,
} from "./highlight";

describe("languageFor", () => {
  it("maps supported extensions case-insensitively across POSIX and Windows paths", () => {
    expect(languageFor("src/app.ts")).toBe("typescript");
    expect(languageFor("src\\components\\Button.TSX")).toBe("tsx");
    expect(languageFor("scripts/run.mjs")).toBe("javascript");
    expect(languageFor("scripts/run.cjs")).toBe("javascript");
    expect(languageFor("src-tauri/src/lib.rs")).toBe("rust");
    expect(languageFor("include/header.h")).toBe("c");
    expect(languageFor("src/main.hpp")).toBe("cpp");
    expect(languageFor("deploy.bash")).toBe("shellscript");
    expect(languageFor("config.yml")).toBe("yaml");
    expect(languageFor("config.yaml")).toBe("yaml");
  });

  it("returns null for dotfiles, extensionless names, trailing slashes, and unknown extensions", () => {
    expect(languageFor("")).toBeNull();
    expect(languageFor("Makefile")).toBeNull();
    expect(languageFor(".gitignore")).toBeNull();
    expect(languageFor("src/.env")).toBeNull();
    expect(languageFor("dir.ts/Makefile")).toBeNull();
    expect(languageFor("dir.ts\\Makefile")).toBeNull();
    expect(languageFor("src/foo/")).toBeNull();
    expect(languageFor("src/foo.")).toBeNull();
    expect(languageFor("src/data.bin")).toBeNull();
  });

  it("ignores Object.prototype property names used as extensions", () => {
    expect(languageFor("foo.constructor")).toBeNull();
    expect(languageFor("foo.__proto__")).toBeNull();
    expect(languageFor("foo.toString")).toBeNull();
  });

  it("handles repeated lookups and stays accurate past the memo cap", () => {
    expect(languageFor("src/repeated.rs")).toBe("rust");
    expect(languageFor("src/repeated.rs")).toBe("rust");
    expect(languageFor("src/noext")).toBeNull();
    expect(languageFor("src/noext")).toBeNull();

    // Exceed the 4096-entry memo cap to exercise bounded eviction.
    for (let i = 0; i < 4_200; i++) {
      expect(languageFor(`dir/file-${i}.py`)).toBe("python");
    }
    expect(languageFor("dir/file-0.py")).toBe("python");
    expect(languageFor("dir/file-4199.py")).toBe("python");
  });
});

describe("evictOldest", () => {
  it("removes exactly the first N entries in insertion order", () => {
    const map = new Map<string, number>([
      ["a", 1],
      ["b", 2],
      ["c", 3],
      ["d", 4],
      ["e", 5],
    ]);
    evictOldest(map, 2);
    expect([...map.keys()]).toEqual(["c", "d", "e"]);
  });

  it("handles zero and oversized counts safely", () => {
    const map = new Map<string, number>([
      ["a", 1],
      ["b", 2],
    ]);
    evictOldest(map, 0);
    expect(map.size).toBe(2);

    evictOldest(map, 10);
    expect(map.size).toBe(0);
  });
});

describe("shiki/core tokenization", () => {
  it("highlights supported languages on demand and notifies subscribers", async () => {
    setScheme("dark");
    const samples: Array<{ path: string; line: string }> = [
      { path: "a.ts", line: "const answer: number = 42;" },
      { path: "b.rs", line: "pub fn add(a: i32, b: i32) -> i32 { a + b }" },
      { path: "c.py", line: "def greet(name: str) -> str: return name" },
      { path: "d.cpp", line: "std::vector<int> values = {1, 2, 3};" },
      { path: "e.rb", line: "def hello(name); puts name; end" },
      { path: "f.php", line: "<?php echo strlen('hi'); ?>" },
      { path: "g.sh", line: 'export PATH="/usr/local/bin:$PATH"' },
      { path: "h.json", line: '{"enabled": true, "count": 7}' },
      { path: "i.sql", line: "SELECT id, name FROM repos WHERE active = 1;" },
    ];

    const startVersion = syntaxVersion();
    let notifications = 0;
    const unlisten = onTokensLanded(() => {
      notifications++;
    });

    try {
      for (const sample of samples) {
        requestTokens(sample.path, [sample.line]);
      }

      await vi.waitFor(
        () => {
          for (const sample of samples) {
            expect(cachedTokens(sample.line, sample.path)).not.toBeNull();
          }
          expect(notifications).toBeGreaterThan(0);
        },
        { timeout: 15_000 },
      );

      expect(syntaxVersion()).toBeGreaterThan(startVersion);
      for (const sample of samples) {
        const tokens = cachedTokens(sample.line, sample.path)!;
        expect(tokens.map((t) => t.text).join("")).toBe(sample.line);
        expect(tokens.some((t) => t.color !== null)).toBe(true);
      }
    } finally {
      unlisten();
    }
  });

  it("clears cached tokens and switches palette colors when setScheme changes", async () => {
    const path = "theme-check.ts";
    const line = "export const flag = true;";

    setScheme("dark");
    requestTokens(path, [line]);
    await vi.waitFor(
      () => {
        expect(cachedTokens(line, path)).not.toBeNull();
      },
      { timeout: 15_000 },
    );
    const darkColors = cachedTokens(line, path)!.map((t) => t.color);

    setScheme("light");
    expect(cachedTokens(line, path)).toBeNull();

    requestTokens(path, [line]);
    await vi.waitFor(
      () => {
        expect(cachedTokens(line, path)).not.toBeNull();
      },
      { timeout: 15_000 },
    );
    const lightColors = cachedTokens(line, path)!.map((t) => t.color);

    expect(lightColors).not.toEqual(darkColors);
  });

  it("skips oversize lines and unknown extensions", () => {
    const longLine = "a".repeat(801);
    requestTokens("oversize.ts", [longLine]);
    expect(cachedTokens(longLine, "oversize.ts")).toBeNull();

    requestTokens("README.unknown", ["hello world"]);
    expect(cachedTokens("hello world", "README.unknown")).toBeNull();
  });
});
