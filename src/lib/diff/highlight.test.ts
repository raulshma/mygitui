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
  fileShebangLanguage,
  languageFor,
  onTokensLanded,
  requestTokens,
  setScheme,
  shebangLanguage,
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
    // Shiki has no ignore-file grammar: these stay plain (task 2.15).
    expect(languageFor(".gitignore")).toBeNull();
    expect(languageFor(".gitattributes")).toBeNull();
    expect(languageFor("src/.env")).toBeNull();
    expect(languageFor("src/foo/")).toBeNull();
    expect(languageFor("src/foo.")).toBeNull();
    expect(languageFor("src/data.bin")).toBeNull();
  });

  it("detects well-known filenames regardless of extension (task 2.15)", () => {
    // Dockerfiles: bare, suffixed, nested, other-case, Windows separators.
    expect(languageFor("Dockerfile")).toBe("docker");
    expect(languageFor("docker/Dockerfile")).toBe("docker");
    expect(languageFor("Dockerfile.dev")).toBe("docker");
    expect(languageFor("deploy\\DOCKERFILE")).toBe("docker");
    expect(languageFor("app.dockerfile")).toBe("docker");
    expect(languageFor("Containerfile")).toBe("docker");
    // Makefiles.
    expect(languageFor("Makefile")).toBe("make");
    expect(languageFor("GNUmakefile")).toBe("make");
    expect(languageFor("dir.ts/Makefile")).toBe("make");
    expect(languageFor("dir.ts\\Makefile")).toBe("make");
    expect(languageFor("Makefile.am")).toBe("make");
    expect(languageFor("rules.mk")).toBe("make");
    // CMake + editorconfig.
    expect(languageFor("CMakeLists.txt")).toBe("cmake");
    expect(languageFor("src/CMakeLists.txt")).toBe("cmake");
    expect(languageFor("toolchain.cmake")).toBe("cmake");
    expect(languageFor(".editorconfig")).toBe("ini");
    expect(languageFor("config/app.ini")).toBe("ini");
    // Compose files ride the yaml extension mapping.
    expect(languageFor("docker-compose.yml")).toBe("yaml");
    expect(languageFor("compose.yaml")).toBe("yaml");
  });

  it("maps the Svelte-family and script extensions (task 2.15)", () => {
    expect(languageFor("src/App.svelte")).toBe("svelte");
    expect(languageFor("src\\Comp.VUE")).toBe("vue");
    expect(languageFor("src/pages/index.astro")).toBe("astro");
    expect(languageFor("docs/guide.mdx")).toBe("mdx");
    expect(languageFor("scripts/tool.pl")).toBe("perl");
    expect(languageFor("scripts/Tool.pm")).toBe("perl");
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

describe("shebangLanguage (task 2.15)", () => {
  it("maps direct interpreter paths, stripping versions and args", () => {
    expect(shebangLanguage("#!/usr/bin/python3")).toBe("python");
    expect(shebangLanguage("#!/usr/bin/python3.11 -u")).toBe("python");
    expect(shebangLanguage("#!/bin/bash")).toBe("shellscript");
    expect(shebangLanguage("#!/bin/sh -e")).toBe("shellscript");
    expect(shebangLanguage("#!/usr/bin/perl -w")).toBe("perl");
    expect(shebangLanguage("#!/usr/bin/php")).toBe("php");
    expect(shebangLanguage("#!/usr/local/bin/ruby3.2")).toBe("ruby");
  });

  it("resolves env indirection, -S strings, and VAR=value prefixes", () => {
    expect(shebangLanguage("#!/usr/bin/env python3")).toBe("python");
    expect(shebangLanguage("#!/usr/bin/env zsh")).toBe("shellscript");
    expect(shebangLanguage("#!/usr/bin/env node")).toBe("javascript");
    expect(shebangLanguage("#!/usr/bin/env -S node --experimental-strip-types")).toBe(
      "javascript",
    );
    expect(shebangLanguage("#!/usr/bin/env -S python3 -u")).toBe("python");
    expect(shebangLanguage("#!/usr/bin/env FOO=1 ruby")).toBe("ruby");
    expect(shebangLanguage("#!/usr/bin/env deno run")).toBe("typescript");
    expect(shebangLanguage("#!/usr/bin/env ts-node")).toBe("typescript");
    expect(shebangLanguage("#! /usr/bin/env pypy3")).toBe("python");
  });

  it("returns null for non-shebang lines and unknown interpreters", () => {
    expect(shebangLanguage("echo hello")).toBeNull();
    expect(shebangLanguage("# a comment, not a shebang")).toBeNull();
    expect(shebangLanguage("#!")).toBeNull();
    expect(shebangLanguage("#!/usr/bin/env")).toBeNull();
    expect(shebangLanguage("#!/opt/mystery/binary")).toBeNull();
    expect(shebangLanguage("#!/usr/bin/env mystery-interp")).toBeNull();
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

  it("tokenizes the filename/extension grammars added by task 2.15", async () => {
    setScheme("dark");
    const samples: Array<{ path: string; line: string }> = [
      { path: "src/App.svelte", line: "<script>let answer = 42;</script>" },
      { path: "src/Comp.vue", line: "<template><p>{{ msg }}</p></template>" },
      { path: "Dockerfile", line: "FROM alpine:3.19 AS base" },
      { path: "Makefile", line: "build: compile test" },
      { path: "CMakeLists.txt", line: "cmake_minimum_required(VERSION 3.20)" },
    ];

    for (const sample of samples) {
      requestTokens(sample.path, [sample.line]);
    }

    await vi.waitFor(
      () => {
        for (const sample of samples) {
          expect(cachedTokens(sample.line, sample.path)).not.toBeNull();
        }
      },
      { timeout: 15_000 },
    );

    for (const sample of samples) {
      const tokens = cachedTokens(sample.line, sample.path)!;
      expect(tokens.map((t) => t.text).join("")).toBe(sample.line);
      expect(tokens.some((t) => t.color !== null)).toBe(true);
    }
  });

  it("highlights only the shebang line of an extensionless script (task 2.15)", async () => {
    setScheme("dark");
    const path = "scripts/deploy-hook";
    const shebang = "#!/usr/bin/env bash";
    const body = "echo deploying the shebang-hook-marker";

    requestTokens(path, [shebang, body]);

    await vi.waitFor(
      () => {
        expect(cachedTokens(shebang, path)).not.toBeNull();
      },
      { timeout: 15_000 },
    );

    const tokens = cachedTokens(shebang, path)!;
    expect(tokens.map((t) => t.text).join("")).toBe(shebang);
    expect(tokens.some((t) => t.color !== null)).toBe(true);
    // Without a file-level hint, lines after the shebang stay plain (no
    // language to parse them with) — the hint test below lifts that.
    expect(cachedTokens(body, path)).toBeNull();
  });

  it("fileShebangLanguage resolves from the new file's first line (task 2.15 review fix)", () => {
    const hunks = [
      {
        lines: [
          { text: "#!/usr/bin/env python3", new_no: 1, old_no: 1 },
          { text: "print('hi')", new_no: 2, old_no: 2 },
        ],
      },
    ];
    expect(fileShebangLanguage(hunks)).toBe("python");
    // New file's line 1 wins over the old file's (shebang changed).
    expect(
      fileShebangLanguage([
        {
          lines: [
            { text: "#!/bin/bash", new_no: null, old_no: 1 },
            { text: "#!/usr/bin/env node", new_no: 1, old_no: null },
          ],
        },
      ]),
    ).toBe("javascript");
    // Purely deleted first line: fall back to old_no 1.
    expect(
      fileShebangLanguage([
        { lines: [{ text: "#!/usr/bin/env ruby", new_no: null, old_no: 1 }] },
      ]),
    ).toBe("ruby");
    // Non-script first lines / empty hunks resolve to null.
    expect(
      fileShebangLanguage([
        { lines: [{ text: "plain text", new_no: 1, old_no: 1 }] },
      ]),
    ).toBeNull();
    expect(fileShebangLanguage([])).toBeNull();
    expect(fileShebangLanguage([{ lines: [] }])).toBeNull();
  });

  it("highlights the whole extensionless script when given the file shebang hint", async () => {
    setScheme("dark");
    const path = "scripts/hint-hook";
    const hunks = [
      {
        lines: [
          { text: "#!/usr/bin/env bash", new_no: 1, old_no: 1 },
          { text: "echo deploying the hint-marker", new_no: 2, old_no: 2 },
        ],
      },
    ];
    const hint = fileShebangLanguage(hunks);
    expect(hint).toBe("shellscript");

    const body = "echo deploying the hint-marker";
    requestTokens(path, [body], hint);

    await vi.waitFor(
      () => {
        expect(cachedTokens(body, path, hint)).not.toBeNull();
      },
      { timeout: 15_000 },
    );
    const tokens = cachedTokens(body, path, hint)!;
    expect(tokens.map((t) => t.text).join("")).toBe(body);
    expect(tokens.some((t) => t.color !== null)).toBe(true);
  });

  it("skips oversize lines and unknown extensions", () => {
    const longLine = "a".repeat(801);
    requestTokens("oversize.ts", [longLine]);
    expect(cachedTokens(longLine, "oversize.ts")).toBeNull();

    requestTokens("README.unknown", ["hello world"]);
    expect(cachedTokens("hello world", "README.unknown")).toBeNull();
  });
});
