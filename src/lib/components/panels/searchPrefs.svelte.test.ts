import { beforeEach, describe, expect, it, vi } from "vitest";
import { MAX_SEARCH_HISTORY } from "./searchModel";
import {
  SEARCH_PREFS_KEY,
  SearchPrefs,
  type StorageLike,
} from "./searchPrefs.svelte";

function memoryStorage(initial: Record<string, string> = {}): StorageLike & {
  values: Record<string, string>;
} {
  const values = { ...initial };
  return {
    values,
    getItem: (key) => (key in values ? values[key]! : null),
    setItem: (key, value) => {
      values[key] = value;
    },
    removeItem: (key) => {
      delete values[key];
    },
  };
}

describe("SearchPrefs", () => {
  beforeEach(() => {
    localStorage.clear();
  });

  it("defaults to off/false/empty with no stored payload", () => {
    const prefs = new SearchPrefs({ storage: memoryStorage() });
    expect(prefs.caseSensitive).toBe(false);
    expect(prefs.wholeWord).toBe(false);
    expect(prefs.regex).toBe(false);
    expect(prefs.include).toBe("");
    expect(prefs.exclude).toBe("");
    expect(prefs.showInclude).toBe(false);
    expect(prefs.showExclude).toBe(false);
    expect(prefs.history).toEqual([]);
    expect(prefs.includeCount).toBe(0);
    expect(prefs.excludeCount).toBe(0);
  });

  it("persists setters and round-trips into a fresh instance", () => {
    const storage = memoryStorage();
    const prefs = new SearchPrefs({ storage });
    prefs.setCaseSensitive(true);
    prefs.setWholeWord(true);
    prefs.setRegex(true);
    prefs.setInclude("src/**, *.ts");
    prefs.setExclude("dist/**");
    prefs.setShowInclude(true);
    prefs.setShowExclude(true);
    prefs.recordHistory("needle");
    prefs.recordHistory("other");

    const raw = storage.values[SEARCH_PREFS_KEY]!;
    expect(JSON.parse(raw)).toMatchObject({
      caseSensitive: true,
      wholeWord: true,
      regex: true,
      include: "src/**, *.ts",
      exclude: "dist/**",
      showInclude: true,
      showExclude: true,
      history: ["other", "needle"],
    });

    const restored = new SearchPrefs({ storage });
    expect(restored.caseSensitive).toBe(true);
    expect(restored.wholeWord).toBe(true);
    expect(restored.regex).toBe(true);
    expect(restored.include).toBe("src/**, *.ts");
    expect(restored.exclude).toBe("dist/**");
    expect(restored.showInclude).toBe(true);
    expect(restored.showExclude).toBe(true);
    expect(restored.history).toEqual(["other", "needle"]);
  });

  it("recovers from corrupt, non-object, or wrongly typed storage", () => {
    expect(new SearchPrefs({ storage: memoryStorage({ [SEARCH_PREFS_KEY]: "{bad" }) }).history).toEqual(
      [],
    );
    expect(
      new SearchPrefs({ storage: memoryStorage({ [SEARCH_PREFS_KEY]: "[]" }) }).caseSensitive,
    ).toBe(false);
    expect(
      new SearchPrefs({ storage: memoryStorage({ [SEARCH_PREFS_KEY]: "null" }) }).include,
    ).toBe("");

    const mixed = new SearchPrefs({
      storage: memoryStorage({
        [SEARCH_PREFS_KEY]: JSON.stringify({
          caseSensitive: "yes",
          wholeWord: true,
          regex: 1,
          include: 42,
          exclude: "dist/**",
          showInclude: null,
          showExclude: true,
          history: ["ok", "", 7, "ok", "two", new Array(30).fill("x").join("")],
        }),
      }),
    });
    expect(mixed.caseSensitive).toBe(false);
    expect(mixed.wholeWord).toBe(true);
    expect(mixed.regex).toBe(false);
    expect(mixed.include).toBe("");
    expect(mixed.exclude).toBe("dist/**");
    expect(mixed.showInclude).toBe(false);
    expect(mixed.showExclude).toBe(true);
    expect(mixed.history).toEqual(["ok", "two", new Array(30).fill("x").join("")]);
  });

  it("caps restored history at MAX_SEARCH_HISTORY and dedupes", () => {
    const many = Array.from({ length: MAX_SEARCH_HISTORY + 5 }, (_, i) => `term-${i}`);
    const prefs = new SearchPrefs({
      storage: memoryStorage({
        [SEARCH_PREFS_KEY]: JSON.stringify({ history: ["dup", ...many, "dup"] }),
      }),
    });
    expect(prefs.history).toHaveLength(MAX_SEARCH_HISTORY);
    expect(prefs.history[0]).toBe("dup");
    expect(new Set(prefs.history).size).toBe(MAX_SEARCH_HISTORY);
  });

  it("records history deduped, most recent first, ignoring empty terms", () => {
    const prefs = new SearchPrefs({ storage: memoryStorage() });
    prefs.recordHistory("");
    prefs.recordHistory("one");
    prefs.recordHistory("two");
    expect(prefs.history).toEqual(["two", "one"]);

    prefs.recordHistory("two");
    expect(prefs.history).toEqual(["two", "one"]);

    prefs.recordHistory("one");
    expect(prefs.history).toEqual(["one", "two"]);
  });

  it("caps recorded history at MAX_SEARCH_HISTORY", () => {
    const prefs = new SearchPrefs({ storage: memoryStorage() });
    for (let i = 0; i < MAX_SEARCH_HISTORY + 4; i += 1) {
      prefs.recordHistory(`term-${i}`);
    }
    expect(prefs.history).toHaveLength(MAX_SEARCH_HISTORY);
    expect(prefs.history[0]).toBe(`term-${MAX_SEARCH_HISTORY + 3}`);
    expect(prefs.history.at(-1)).toBe("term-4");
  });

  it("clears history and persists the empty list", () => {
    const storage = memoryStorage();
    const prefs = new SearchPrefs({ storage });
    prefs.recordHistory("needle");
    prefs.clearHistory();
    expect(prefs.history).toEqual([]);
    expect(JSON.parse(storage.values[SEARCH_PREFS_KEY]!).history).toEqual([]);
  });

  it("counts parsed include/exclude globs for collapsed hints", () => {
    const prefs = new SearchPrefs({ storage: memoryStorage() });
    prefs.setInclude("src/**, *.{ts,tsx}, src/**");
    prefs.setExclude("dist/**\n*.lock");
    expect(prefs.includeCount).toBe(2);
    expect(prefs.excludeCount).toBe(2);
  });

  it("never throws when storage reads or writes fail", () => {
    const failing: StorageLike = {
      getItem: vi.fn(() => {
        throw new Error("denied");
      }),
      setItem: vi.fn(() => {
        throw new Error("quota");
      }),
    };
    const prefs = new SearchPrefs({ storage: failing });
    expect(prefs.history).toEqual([]);
    expect(() => prefs.setCaseSensitive(true)).not.toThrow();
    expect(prefs.caseSensitive).toBe(true);
    expect(() => prefs.recordHistory("needle")).not.toThrow();
    expect(prefs.history).toEqual(["needle"]);
  });

  it("uses localStorage by default when available", () => {
    const prefs = new SearchPrefs();
    prefs.setRegex(true);
    const stored = JSON.parse(localStorage.getItem(SEARCH_PREFS_KEY)!);
    expect(stored.regex).toBe(true);
  });
});
